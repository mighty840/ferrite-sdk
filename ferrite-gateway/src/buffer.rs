//! Offline chunk buffer backed by SQLite.
//!
//! When the server is unreachable, chunks are stored locally and forwarded
//! when connectivity is restored. The file has a maximum size: when it is full,
//! the oldest entries make room for new ones, so neither a long outage nor a
//! device that floods the gateway can fill the disk.

use anyhow::{ensure, Result};
use rusqlite::{Connection, ErrorCode};
use tracing::warn;

/// SQLite-backed offline chunk buffer.
pub struct ChunkBuffer {
    conn: Connection,
}

impl ChunkBuffer {
    /// Open (or create) the buffer database at the given path. The file grows
    /// to at most `max_bytes`; SQLite's write-ahead log beside it takes a few
    /// megabytes more. A file that is already larger does not grow further.
    pub fn open(path: &str, max_bytes: u64) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS buffered_chunks (
                 id         INTEGER PRIMARY KEY AUTOINCREMENT,
                 device_id  TEXT,
                 chunk_data BLOB NOT NULL,
                 received_at TEXT NOT NULL DEFAULT (datetime('now'))
             );",
        )?;
        // Holds for this connection only, so it is set at every start.
        let page: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
        let pages = (max_bytes / page as u64).max(1);
        conn.query_row(&format!("PRAGMA max_page_count = {pages}"), [], |_| Ok(()))?;
        Ok(Self { conn })
    }

    /// Open an in-memory buffer (for testing).
    #[allow(dead_code)]
    pub fn open_in_memory() -> Result<Self> {
        Self::open(":memory:", 1024 * 1024)
    }

    /// Store a chunk for later forwarding. When the buffer is full, the oldest
    /// entries are dropped until it fits.
    pub fn enqueue(&self, device_id: Option<&str>, chunk: &[u8]) -> Result<()> {
        let mut dropped = 0;
        loop {
            let stored = self.conn.execute(
                "INSERT INTO buffered_chunks (device_id, chunk_data) VALUES (?1, ?2)",
                rusqlite::params![device_id, chunk],
            );
            match stored {
                Err(e) if e.sqlite_error_code() == Some(ErrorCode::DiskFull) => {
                    let oldest = self.conn.execute(
                        "DELETE FROM buffered_chunks
                         WHERE id = (SELECT MIN(id) FROM buffered_chunks)",
                        [],
                    )?;
                    ensure!(oldest > 0, "{} bytes do not fit the buffer", chunk.len());
                    dropped += oldest;
                }
                stored => {
                    if dropped > 0 {
                        warn!("Buffer full, oldest entries dropped: {dropped}");
                    }
                    stored?;
                    return Ok(());
                }
            }
        }
    }

    /// Retrieve the oldest N buffered chunks (id, data).
    pub fn peek(&self, limit: usize) -> Result<Vec<(i64, Vec<u8>)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, chunk_data FROM buffered_chunks ORDER BY id ASC LIMIT ?1")?;
        let rows = stmt.query_map([limit as i64], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        let mut result = Vec::new();
        for row in rows {
            result.push(row?);
        }
        Ok(result)
    }

    /// Delete a successfully forwarded chunk by id.
    pub fn remove(&self, id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM buffered_chunks WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Number of chunks currently buffered.
    pub fn count(&self) -> Result<usize> {
        let count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM buffered_chunks", [], |row| row.get(0))?;
        Ok(count as usize)
    }

    /// Delete all buffered chunks.
    #[allow(dead_code)]
    pub fn clear(&self) -> Result<()> {
        self.conn.execute("DELETE FROM buffered_chunks", [])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enqueue_peek_remove() {
        let buf = ChunkBuffer::open_in_memory().unwrap();
        assert_eq!(buf.count().unwrap(), 0);

        buf.enqueue(Some("dev-1"), &[0xEC, 0x01, 0x02]).unwrap();
        buf.enqueue(Some("dev-1"), &[0xEC, 0x03, 0x04]).unwrap();
        assert_eq!(buf.count().unwrap(), 2);

        let items = buf.peek(10).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].1, vec![0xEC, 0x01, 0x02]);

        buf.remove(items[0].0).unwrap();
        assert_eq!(buf.count().unwrap(), 1);
    }

    #[test]
    fn peek_respects_limit() {
        let buf = ChunkBuffer::open_in_memory().unwrap();
        for i in 0..10 {
            buf.enqueue(None, &[i]).unwrap();
        }
        let items = buf.peek(3).unwrap();
        assert_eq!(items.len(), 3);
    }

    #[test]
    fn a_full_buffer_drops_the_oldest_and_stays_small() {
        const LIMIT: u64 = 256 * 1024;
        let dir = std::env::temp_dir().join(format!("ferrite-buffer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("buffer.db");
        // Entries of one byte and of many pages, each several times the limit,
        // and the limit holds after a restart as well.
        for (size, entries) in [(1, 60_000u32), (50_000, 60)] {
            for part in 0..2 {
                let buf = ChunkBuffer::open(path.to_str().unwrap(), LIMIT).unwrap();
                buf.conn.execute_batch("PRAGMA synchronous = OFF").unwrap();
                for i in 0..entries / 2 {
                    let i = (part * entries / 2 + i) as u8;
                    buf.enqueue(None, &vec![i; size]).unwrap();
                }
                assert!(std::fs::metadata(&path).unwrap().len() <= LIMIT);
                let kept = buf.peek(usize::MAX >> 1).unwrap();
                assert!(kept.len() > 1);
                // The newest are there, in order, without a gap.
                let last = kept.last().unwrap();
                assert_eq!(last.1, vec![((part + 1) * entries / 2 - 1) as u8; size]);
                assert_eq!(last.0 - kept[0].0 + 1, kept.len() as i64);
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_entry_larger_than_the_buffer_is_refused() {
        let buf = ChunkBuffer::open_in_memory().unwrap();
        assert!(buf.enqueue(None, &vec![0; 2 * 1024 * 1024]).is_err());
        buf.enqueue(None, &[1]).unwrap();
        assert_eq!(buf.count().unwrap(), 1);
    }

    #[test]
    fn clear_removes_all() {
        let buf = ChunkBuffer::open_in_memory().unwrap();
        buf.enqueue(None, &[1]).unwrap();
        buf.enqueue(None, &[2]).unwrap();
        buf.clear().unwrap();
        assert_eq!(buf.count().unwrap(), 0);
    }
}
