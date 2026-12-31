//! ferrite-gateway — edge gateway daemon that bridges BLE/USB/LoRa devices
//! to a ferrite-server instance over HTTP.

#[cfg(feature = "usb")]
mod backoff;
mod ble_scanner;
mod buffer;
mod config;
mod connections;
mod forwarder;
mod framing;
mod http_ingest;
mod ota_relay;
mod usb_reader;

use anyhow::Result;
use clap::Parser;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use buffer::ChunkBuffer;
use config::GatewayConfig;
use forwarder::Forwarder;
use framing::DecodedChunk;

#[derive(Parser)]
#[command(
    name = "ferrite-gateway",
    about = "Edge gateway for ferrite IoT devices"
)]
struct Cli {
    /// Server URL (overrides FERRITE_SERVER_URL env var)
    #[arg(long)]
    server: Option<String>,

    /// USB serial port path(s) — can be specified multiple times
    #[cfg(feature = "usb")]
    #[arg(long = "usb-port")]
    usb_ports: Vec<String>,

    /// USB baud rate (overrides USB_BAUD env var; default 115200)
    #[cfg(feature = "usb")]
    #[arg(long)]
    usb_baud: Option<u32>,

    /// Enable BLE scanning
    #[cfg(feature = "ble")]
    #[arg(long)]
    ble: bool,

    /// Reconnect a BLE device after this many seconds without notifications
    #[cfg(feature = "ble")]
    #[arg(long, default_value = "120")]
    ble_idle_timeout: u64,

    /// HTTP ingest port for Ethernet/WiFi devices (0 = disabled)
    #[arg(long, default_value = "4001")]
    http_ingest_port: u16,

    /// Buffer database path (overrides GATEWAY_BUFFER_DB env var;
    /// default ferrite-gateway.db)
    #[arg(long)]
    buffer_db: Option<String>,

    /// Maximum size of the buffer database in MiB; when it is full, the oldest
    /// entries are dropped (overrides GATEWAY_BUFFER_MAX_MB env var; default 64)
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    buffer_max_mb: Option<u32>,
}

/// A batch is sent once it has this many bytes, so a flood cannot grow it in
/// memory. Far more than one upload, and it fits the smallest buffer.
const MAX_BATCH: usize = 256 * 1024;

impl Cli {
    /// Flags given on the command line win over the environment; flags left
    /// out keep the value from the environment (or the built-in default).
    fn apply(&self, config: &mut GatewayConfig) {
        if let Some(server) = &self.server {
            config.server_url = server.clone();
        }
        #[cfg(feature = "usb")]
        {
            if !self.usb_ports.is_empty() {
                config.usb_ports = self.usb_ports.clone();
            }
            if let Some(baud) = self.usb_baud {
                config.usb_baud = baud;
            }
        }
        if let Some(path) = &self.buffer_db {
            config.buffer_db = path.clone();
        }
        if let Some(max) = self.buffer_max_mb {
            config.buffer_max_mb = max;
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let mut config = GatewayConfig::from_env();
    cli.apply(&mut config);

    info!("ferrite-gateway starting");
    info!("Server: {}", config.server_url);

    let forwarder = Forwarder::new(&config);

    // Check server health
    if forwarder.health_check().await {
        info!("Server is reachable");
    } else {
        warn!("Server is not reachable — chunks will be buffered");
    }

    let buffer = ChunkBuffer::open(
        &config.buffer_db,
        u64::from(config.buffer_max_mb) * 1024 * 1024,
    )?;
    let buffered_count = buffer.count()?;
    if buffered_count > 0 {
        info!("{} chunks buffered from previous session", buffered_count);
    }

    // Channel for all receivers to send decoded chunks
    let (chunk_tx, mut chunk_rx) = mpsc::channel::<DecodedChunk>(256);

    // Start USB readers — one task per configured port
    #[cfg(feature = "usb")]
    for port in &config.usb_ports {
        let port = port.clone();
        let baud = config.usb_baud;
        let tx = chunk_tx.clone();
        tokio::spawn(async move {
            if let Err(e) = usb_reader::usb_reader_task(port.clone(), baud, tx).await {
                error!("USB reader for {} failed: {}", port, e);
            }
        });
    }

    // Start BLE scanner if enabled
    #[cfg(feature = "ble")]
    if cli.ble {
        let tx = chunk_tx.clone();
        let idle_timeout = std::time::Duration::from_secs(cli.ble_idle_timeout);
        tokio::spawn(async move {
            if let Err(e) = ble_scanner::ble_scanner_task(tx, idle_timeout).await {
                error!("BLE scanner failed: {}", e);
            }
        });
    }

    // Start HTTP ingest listener for Ethernet/WiFi devices
    if cli.http_ingest_port > 0 {
        let tx = chunk_tx.clone();
        let port = cli.http_ingest_port;
        let relay = std::sync::Arc::new(ota_relay::OtaRelay::new(&config));
        tokio::spawn(async move {
            if let Err(e) = http_ingest::http_ingest_task(port, tx, Some(relay)).await {
                error!("HTTP ingest listener failed: {}", e);
            }
        });
    }

    // Drop our copy of the sender so the channel closes when all receivers stop
    drop(chunk_tx);

    // Main forwarding loop
    info!("Gateway ready — waiting for chunks");

    // First, drain any buffered chunks
    drain_buffer(&buffer, &forwarder).await;

    while let Some(chunk) = chunk_rx.recv().await {
        // Batch chunks that arrive within a short window (same upload session).
        // The server parses multiple concatenated chunks from one POST body,
        // and uses the DeviceInfo chunk to associate all chunks with the right device.
        let mut batch = chunk.raw.clone();
        let batch_start = tokio::time::Instant::now();
        // Stops on timeout or channel close.
        while let Ok(Some(next)) =
            tokio::time::timeout(std::time::Duration::from_millis(200), chunk_rx.recv()).await
        {
            batch.extend_from_slice(&next.raw);
            // Cap batch time and size to avoid holding chunks too long or too many
            if batch_start.elapsed() > std::time::Duration::from_secs(2) || batch.len() >= MAX_BATCH
            {
                break;
            }
        }

        debug!("Forwarding batch of {} bytes", batch.len());
        match forwarder.forward_chunk(&batch).await {
            Ok(true) => {
                // Successfully forwarded
            }
            Ok(false) => {
                warn!("Server rejected batch");
            }
            Err(_) => {
                info!("Buffering batch (server unreachable)");
                if let Err(e) = buffer.enqueue(None, &batch) {
                    error!("Failed to buffer batch: {}", e);
                }
            }
        }
    }

    info!("All receivers stopped, gateway shutting down");
    Ok(())
}

/// Attempt to forward all buffered chunks to the server.
async fn drain_buffer(buffer: &ChunkBuffer, forwarder: &Forwarder) {
    loop {
        let items = match buffer.peek(50) {
            Ok(items) if items.is_empty() => break,
            Ok(items) => items,
            Err(e) => {
                error!("Failed to read buffer: {}", e);
                break;
            }
        };

        for (id, data) in &items {
            match forwarder.forward_chunk(data).await {
                Ok(_) => {
                    let _ = buffer.remove(*id);
                }
                Err(_) => {
                    warn!("Server still unreachable, stopping buffer drain");
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_env_file() -> GatewayConfig {
        GatewayConfig {
            buffer_db: "/var/lib/ferrite/from-env.db".into(),
            buffer_max_mb: 5,
            #[cfg(feature = "usb")]
            usb_baud: 230400,
            ..GatewayConfig::default()
        }
    }

    #[test]
    fn flags_left_out_keep_the_environment() {
        let mut config = from_env_file();
        Cli::parse_from(["ferrite-gateway"]).apply(&mut config);
        assert_eq!(config.buffer_db, "/var/lib/ferrite/from-env.db");
        assert_eq!(config.buffer_max_mb, 5);
        #[cfg(feature = "usb")]
        assert_eq!(config.usb_baud, 230400);
    }

    #[test]
    fn flags_given_override_the_environment() {
        let mut config = from_env_file();
        let mut args = vec![
            "ferrite-gateway",
            "--buffer-db",
            "cli.db",
            "--buffer-max-mb",
            "9",
        ];
        if cfg!(feature = "usb") {
            args.extend(["--usb-baud", "9600"]);
        }
        Cli::parse_from(args).apply(&mut config);
        assert_eq!(config.buffer_db, "cli.db");
        assert_eq!(config.buffer_max_mb, 9);
        #[cfg(feature = "usb")]
        assert_eq!(config.usb_baud, 9600);
    }
}
