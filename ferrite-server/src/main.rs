mod report;

use clap::{Parser, Subcommand};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

use ferrite_server::config::{AuthConfig, AuthMode};
use ferrite_server::prometheus::RequestCounters;
use ferrite_server::rate_limit::RateLimiter;
use ferrite_server::store::Store;
use ferrite_server::symbolicate::Symbolicator;
use ferrite_server::AppState;

#[derive(Parser)]
#[command(
    name = "ferrite-server",
    about = "Companion ingestion server for ferrite-sdk"
)]
struct Cli {
    /// HTTP listen address
    #[arg(long, default_value = "0.0.0.0:4000")]
    http: SocketAddr,

    /// SQLite database path
    #[arg(long, default_value = "./ferrite.db")]
    db: PathBuf,

    /// Evidence log database (append-only, hash-chained, never purged).
    /// Defaults to `evidence.db` next to `--db`. Keep it on durable storage
    /// and back it up: it's the compliance record.
    #[arg(long)]
    evidence_db: Option<PathBuf>,

    /// Device credentials and replay state (secret keys: keep it private).
    /// Defaults to `credentials.db` next to `--db`.
    #[arg(long)]
    credentials_db: Option<PathBuf>,

    /// Directory for uploaded ELF files
    #[arg(long, default_value = "./elfs")]
    elf_dir: PathBuf,

    /// Directory for firmware artifacts (OTA binaries)
    #[arg(long, default_value = "./firmware")]
    firmware_dir: PathBuf,

    /// Directory containing dashboard static files (index.html + assets/).
    /// If set, the server serves the dashboard UI and API from the same origin.
    #[arg(long)]
    static_dir: Option<PathBuf>,

    /// Path to arm-none-eabi-addr2line (auto-detect if omitted)
    #[arg(long)]
    addr2line: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Start the HTTP server (default)
    Serve,
    /// Print a summary report of all devices
    Report,
    /// List recent fault events
    Faults,
    /// List recent metrics
    Metrics,
    /// Export a database backup
    Backup {
        /// Output file path
        #[arg(long, default_value = "./ferrite-backup.db")]
        output: PathBuf,
        /// Also copy the evidence log (`--evidence-db`) to this file
        #[arg(long)]
        evidence_output: Option<PathBuf>,
        /// Also copy the device credentials (`--credentials-db`) to this file.
        /// It holds every device's key: keep it private
        #[arg(long)]
        credentials_output: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    // Load .env file if present
    let _ = dotenvy::dotenv();

    let cli = Cli::parse();

    // Ensure directories exist
    std::fs::create_dir_all(&cli.elf_dir)?;
    std::fs::create_dir_all(&cli.firmware_dir)?;

    // Load auth config from environment (leaked for 'static lifetime)
    let config: &'static AuthConfig = Box::leak(Box::new(AuthConfig::from_env()));

    // Never serve with the built-in admin/admin login: a deployment that
    // loses its BASIC_AUTH_PASS would otherwise come up wide open.
    if let (AuthMode::Basic(basic), None | Some(Command::Serve)) = (&config.mode, &cli.command) {
        if std::env::var("BASIC_AUTH_PASS").map_or(true, |v| v.is_empty()) {
            anyhow::bail!(
                "BASIC_AUTH_PASS is not set; refusing to serve with the default admin/admin \
                 login. Set BASIC_AUTH_PASS (BASIC_AUTH_PASS=admin for local development) \
                 or configure Keycloak."
            );
        }
        if basic.password == "admin" {
            tracing::warn!(
                "BASIC_AUTH_PASS is \"admin\": fine for local development, never for a \
                 server others can reach"
            );
        }
    }
    if config.ota_trusted_keys.is_empty() {
        tracing::warn!(
            "OTA_TRUSTED_KEYS not set: firmware uploads are not signature-checked \
             (devices still reject images without a valid manifest)"
        );
    } else {
        tracing::info!(
            "OTA: {} trusted signing key(s)",
            config.ota_trusted_keys.len()
        );
    }

    let store = Store::open(&cli.db)?;
    let evidence_path = cli
        .evidence_db
        .clone()
        .unwrap_or_else(|| cli.db.with_file_name("evidence.db"));
    let evidence = ferrite_server::evidence::EvidenceLog::open(&evidence_path)?;
    match evidence.verify() {
        Ok(r) if r.valid => tracing::info!(
            path = %evidence_path.display(),
            entries = r.entries,
            "Evidence log OK"
        ),
        Ok(r) => tracing::error!(
            path = %evidence_path.display(),
            first_invalid_seq = ?r.first_invalid_seq,
            "Evidence log hash chain is BROKEN — the record was modified outside ferrite"
        ),
        Err(e) => tracing::error!(error = %e, "Evidence log could not be verified"),
    }
    let credentials_path = cli
        .credentials_db
        .clone()
        .unwrap_or_else(|| cli.db.with_file_name("credentials.db"));
    let credentials = ferrite_server::credentials::CredentialStore::open(&credentials_path)?;
    if config.device_auth_required {
        tracing::info!(
            "DEVICE_AUTH_REQUIRED: only chunks sealed with a device credential are accepted"
        );
    }
    let symbolicator = Symbolicator::new(cli.addr2line.clone(), cli.elf_dir.clone());

    // SSE broadcast channel (capacity 256 — lagged receivers drop old events)
    let (event_tx, _) = tokio::sync::broadcast::channel(256);

    // Rate limiter (if configured)
    let rate_limiter = config.rate_limit_rps.and_then(|rps| {
        if rps > 0.0 {
            let burst = (rps * 10.0).max(10.0); // 10s burst window
            tracing::info!("Rate limiting: {rps} req/s per IP (burst: {burst})");
            Some(Arc::new(RateLimiter::new(rps, burst)))
        } else {
            None
        }
    });

    let state = Arc::new(AppState {
        store: Mutex::new(store),
        symbolicator: Mutex::new(symbolicator),
        elf_dir: cli.elf_dir.clone(),
        firmware_dir: cli.firmware_dir.clone(),
        config,
        event_tx,
        counters: RequestCounters::new(),
        rate_limiter: rate_limiter.clone(),
        evidence,
        credentials,
    });

    if config.ingest_api_key.is_none() {
        tracing::warn!("INGEST_API_KEY is not set — ingest endpoints are publicly accessible");
    }

    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
            // Start background retention purge task (#29)
            ferrite_server::retention::spawn_retention_task(state.clone());
            ferrite_server::evidence_anchor::spawn_anchor_task(state.clone());

            // Start alerting offline-check task (#28)
            ferrite_server::alerting::spawn_offline_check_task(state.clone());

            // Start rate limiter cleanup task (#34)
            if let Some(ref limiter) = rate_limiter {
                ferrite_server::rate_limit::spawn_cleanup_task(limiter.clone());
            }

            tracing::info!("Starting ferrite-server on {}", cli.http);
            let mut app = ferrite_server::ingest::router(state);

            // Serve dashboard static files if --static-dir is set
            if let Some(ref static_dir) = cli.static_dir {
                if static_dir.join("index.html").exists() {
                    tracing::info!("Serving dashboard from {}", static_dir.display());
                    let serve = tower_http::services::ServeDir::new(static_dir).fallback(
                        tower_http::services::ServeFile::new(static_dir.join("index.html")),
                    );
                    app = app.fallback_service(serve);
                    // Dashboard routes share paths with the API: browser
                    // navigations get the dashboard, API clients the API (#94).
                    let index = std::sync::Arc::new(std::fs::read_to_string(
                        static_dir.join("index.html"),
                    )?);
                    app = app.layer(axum::middleware::from_fn(move |req, next| {
                        ferrite_server::spa::serve_index_for_navigation(index.clone(), req, next)
                    }));
                } else {
                    tracing::warn!(
                        "Static dir {} has no index.html — dashboard not served",
                        static_dir.display()
                    );
                }
            }

            let listener = tokio::net::TcpListener::bind(cli.http).await?;
            axum::serve(listener, app).await?;
        }
        Command::Report => {
            let st = state.store.lock().await;
            report::print_report(&st)?;
        }
        Command::Faults => {
            let st = state.store.lock().await;
            report::print_faults(&st)?;
        }
        Command::Metrics => {
            let st = state.store.lock().await;
            report::print_metrics(&st)?;
        }
        Command::Backup {
            output,
            evidence_output,
            credentials_output,
        } => {
            tracing::info!("Creating database backup at {}", output.display());
            let st = state.store.lock().await;
            let bytes = st.backup_to_bytes()?;
            std::fs::write(&output, bytes)?;
            tracing::info!("Backup complete: {}", output.display());
            for (src, dest) in [
                (&evidence_path, evidence_output),
                (&credentials_path, credentials_output),
            ] {
                if let Some(dest) = dest {
                    ferrite_server::backup::backup_sqlite_file(src, &dest)?;
                    tracing::info!("Backup complete: {} -> {}", src.display(), dest.display());
                }
            }
        }
    }

    Ok(())
}
