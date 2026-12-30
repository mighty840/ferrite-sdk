//! Database backup/export functionality.
//!
//! Provides a `GET /admin/backup` endpoint that returns the SQLite database
//! as a downloadable file, a `GET /admin/retention` endpoint for retention info,
//! and [`backup_sqlite_file`] for the CLI's copies of the evidence log and the
//! device credentials.

use anyhow::Context;
use axum::{body::Body, extract::State, http::StatusCode, response::IntoResponse, Json};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::sync::Arc;
use tokio_stream::wrappers::ReceiverStream;

use crate::AppState;

/// GET /admin/backup — download a consistent SQLite backup.
pub async fn backup_database(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let store = state.store.lock().await;

    // Use SQLite's backup API to create a consistent snapshot.
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);

    match store.backup_to_bytes() {
        Ok(bytes) => {
            let len = bytes.len();
            // Send the backup in chunks to avoid holding everything in a single allocation.
            tokio::spawn(async move {
                for chunk in bytes.chunks(64 * 1024) {
                    if tx.send(Ok(chunk.to_vec())).await.is_err() {
                        break;
                    }
                }
            });

            let stream = ReceiverStream::new(rx);
            let body = Body::from_stream(stream);

            (
                StatusCode::OK,
                [
                    ("content-type", "application/x-sqlite3"),
                    (
                        "content-disposition",
                        "attachment; filename=\"ferrite-backup.db\"",
                    ),
                    ("content-length", &len.to_string()),
                ],
                body,
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("backup failed: {e}") })),
        )
            .into_response(),
    }
}

/// GET /admin/retention — show current retention policy.
pub async fn retention_info(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let retention_days = state.config.retention_days.unwrap_or(90);

    let store = state.store.lock().await;
    let total_faults = store.count_all_faults().unwrap_or(0);
    let total_metrics = store.count_all_metrics().unwrap_or(0);
    let total_reboots = store.count_all_reboots().unwrap_or(0);

    Json(serde_json::json!({
        "retention_days": retention_days,
        "enabled": retention_days > 0,
        "counts": {
            "faults": total_faults,
            "metrics": total_metrics,
            "reboots": total_reboots,
        }
    }))
}

/// Copy the SQLite database at `src` to `dest` with SQLite's online backup API:
/// a consistent snapshot even while a running server writes to it (WAL mode).
///
/// The source is opened without the create flag and without any schema setup,
/// so a wrong path fails instead of creating an empty database. The copy is
/// written next to `dest`, gets the source's file permissions (credentials.db
/// is 0600) and is renamed into place, so `dest` is never a half-written file.
pub fn backup_sqlite_file(src: &Path, dest: &Path) -> anyhow::Result<()> {
    let source = Connection::open_with_flags(
        src,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("cannot open {}", src.display()))?;
    let name = dest
        .file_name()
        .with_context(|| format!("{} is not a file path", dest.display()))?;
    let mut tmp_name = name.to_os_string();
    tmp_name.push(format!(".tmp-{}", std::process::id()));
    let tmp = dest.with_file_name(tmp_name);
    let _ = std::fs::remove_file(&tmp);
    let result = (|| -> anyhow::Result<()> {
        {
            let mut out = Connection::open(&tmp)?;
            let backup = rusqlite::backup::Backup::new(&source, &mut out)?;
            backup.run_to_completion(100, std::time::Duration::from_millis(10), None)?;
        }
        std::fs::set_permissions(&tmp, std::fs::metadata(src)?.permissions())?;
        std::fs::rename(&tmp, dest)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::backup_sqlite_file;
    use rusqlite::Connection;

    #[test]
    fn copies_a_wal_database_that_is_open_for_writing() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("evidence.db");
        let writer = Connection::open(&src).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE t (n INTEGER);
                 INSERT INTO t VALUES (1), (2), (3);",
            )
            .unwrap();
        // The rows above are still in the WAL file, not in evidence.db itself.
        let dest = dir.path().join("copy.db");
        backup_sqlite_file(&src, &dest).unwrap();
        let copy = Connection::open(&dest).unwrap();
        let n: i64 = copy
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 3);
        drop(writer);
    }

    #[test]
    fn missing_source_is_an_error_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("credentials.db");
        let dest = dir.path().join("copy.db");
        assert!(backup_sqlite_file(&src, &dest).is_err());
        assert!(!src.exists());
        assert!(!dest.exists());
    }

    #[cfg(unix)]
    #[test]
    fn keeps_the_source_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("credentials.db");
        Connection::open(&src)
            .unwrap()
            .execute_batch("CREATE TABLE k (id INTEGER);")
            .unwrap();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o600)).unwrap();
        let dest = dir.path().join("copy.db");
        backup_sqlite_file(&src, &dest).unwrap();
        let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
