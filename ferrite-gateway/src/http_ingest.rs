//! HTTP ingest listener — accepts chunk POSTs from Ethernet/WiFi devices.
//!
//! Devices on the local network POST raw chunks to the gateway's HTTP endpoint,
//! which then forwards them to the upstream ferrite-server. This is the
//! industrial pattern: all devices route through the edge gateway.
//!
//! The same listener relays the device-facing OTA reads to the server (see
//! [`crate::ota_relay`]), so devices behind the gateway can update.

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tracing::{debug, error, info, warn};

use crate::connections::Connections;
use crate::framing::{ChunkFramer, DecodedChunk};
use crate::ota_relay::{relay_path, OtaRelay};

const MAX_BODY: usize = 8192;

/// Open connections, in total and from one address.
const MAX_CONNECTIONS: usize = 128;
const MAX_PER_ADDRESS: usize = 16;
/// The time a device has to send its request.
const REQUEST_TIME: Duration = Duration::from_secs(10);
/// The time a whole connection may take: long enough for a slow firmware
/// download.
const CONNECTION_TIME: Duration = Duration::from_secs(600);

/// Start an HTTP ingest server on the given port.
/// Accepts POST /ingest/chunks with raw chunk bytes in the body, and relays
/// device OTA reads when `ota_relay` is set.
pub async fn http_ingest_task(
    port: u16,
    tx: mpsc::Sender<DecodedChunk>,
    ota_relay: Option<Arc<OtaRelay>>,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind(("0.0.0.0", port)).await?;
    info!("HTTP ingest listening on 0.0.0.0:{}", port);
    serve(listener, tx, ota_relay, REQUEST_TIME).await
}

async fn serve(
    listener: TcpListener,
    tx: mpsc::Sender<DecodedChunk>,
    ota_relay: Option<Arc<OtaRelay>>,
    request_time: Duration,
) -> anyhow::Result<()> {
    let connections = Connections::new(MAX_CONNECTIONS, MAX_PER_ADDRESS);
    loop {
        let (mut stream, addr) = match listener.accept().await {
            Ok(accepted) => accepted,
            // For example too many open files, which passes.
            Err(e) => {
                warn!("HTTP ingest: cannot accept a connection: {}", e);
                sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Some(slot) = connections.admit(addr.ip()) else {
            debug!("Connection from {} refused: too many are open", addr);
            // Without waiting. A device that does not read it sees the end.
            let _ = stream.try_write(b"HTTP/1.0 503 Service Unavailable\r\n\r\n");
            continue;
        };
        let tx = tx.clone();
        let ota_relay = ota_relay.clone();

        tokio::spawn(async move {
            let _slot = slot;
            let handled = handle_connection(&mut stream, &tx, ota_relay.as_deref(), request_time);
            match timeout(CONNECTION_TIME, handled).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => debug!("Connection from {} error: {}", addr, e),
                Err(_) => debug!("Connection from {} took too long", addr),
            }
        });
    }
}

async fn handle_connection(
    stream: &mut tokio::net::TcpStream,
    tx: &mpsc::Sender<DecodedChunk>,
    ota_relay: Option<&OtaRelay>,
    request_time: Duration,
) -> anyhow::Result<()> {
    let mut buf = vec![0u8; MAX_BODY + 1024]; // extra for headers
    let total = timeout(request_time, read_request(stream, &mut buf)).await??;

    // Parse the request
    let header_end = find_header_end(&buf[..total]).unwrap_or(total);
    let headers = std::str::from_utf8(&buf[..header_end]).unwrap_or("");
    let first_line = headers.lines().next().unwrap_or("");

    let body_start = if header_end + 4 <= total {
        header_end + 4
    } else {
        total
    };
    let body = &buf[body_start..total];

    // Route
    let relayed = match (ota_relay, first_line.strip_prefix("GET ")) {
        (Some(relay), Some(rest)) => rest
            .split_whitespace()
            .next()
            .and_then(relay_path)
            .map(|path| (relay, path)),
        _ => None,
    };

    if let Some((relay, path)) = relayed {
        relay.relay(path, stream).await?;
    } else if first_line.starts_with("GET /health") {
        let resp = "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"status\":\"ok\"}";
        stream.write_all(resp.as_bytes()).await?;
    } else if first_line.starts_with("POST /ingest") {
        let mut framer = ChunkFramer::new();
        let chunks = framer.feed(body);
        let count = chunks.len();

        for chunk in chunks {
            debug!(
                "HTTP ingest: chunk type=0x{:02X} len={}",
                chunk.chunk_type, chunk.payload_len
            );
            if tx.send(chunk).await.is_err() {
                error!("Chunk channel closed");
                break;
            }
        }

        if count > 0 {
            debug!(
                "HTTP ingest: received {} chunks ({} bytes)",
                count,
                body.len()
            );
        } else if !body.is_empty() {
            warn!("HTTP ingest: {} bytes but no valid chunks", body.len());
        }

        let resp_body = format!("{{\"ok\":true,\"chunks_received\":{}}}", count);
        let resp = format!(
            "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            resp_body.len(),
            resp_body
        );
        stream.write_all(resp.as_bytes()).await?;
    } else {
        let resp = "HTTP/1.0 404 Not Found\r\n\r\nnot found";
        stream.write_all(resp.as_bytes()).await?;
    }

    Ok(())
}

/// Read the full request (headers + body), as far as it fits. Returns its length.
async fn read_request(
    stream: &mut tokio::net::TcpStream,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    let mut total = 0;
    loop {
        let n = stream.read(&mut buf[total..]).await?;
        if n == 0 {
            break;
        }
        total += n;
        if total >= buf.len() {
            break;
        }
        // Check if we have the full headers
        if let Some(header_end) = find_header_end(&buf[..total]) {
            let content_length = parse_content_length(&buf[..header_end]);
            let body_start = header_end + 4; // skip \r\n\r\n
            let body_needed = content_length.unwrap_or(0);

            if total >= body_start + body_needed {
                break;
            }
        }
    }
    Ok(total)
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_content_length(headers: &[u8]) -> Option<usize> {
    let s = std::str::from_utf8(headers).ok()?;
    for line in s.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("content-length:") {
            return lower
                .trim_start_matches("content-length:")
                .trim()
                .parse()
                .ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpStream;

    async fn ask(address: std::net::SocketAddr) -> String {
        let mut stream = TcpStream::connect(address).await.unwrap();
        // A refused connection may already be gone.
        let _ = stream.write_all(b"GET /health HTTP/1.0\r\n\r\n").await;
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer).await;
        String::from_utf8(answer).unwrap()
    }

    #[tokio::test]
    async fn silent_connections_are_limited_and_end() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, _rx) = mpsc::channel(1);
        let time = Duration::from_millis(500);
        tokio::spawn(serve(listener, tx, None, time));

        // As many as one address may have, and none says anything.
        let mut silent = Vec::new();
        for _ in 0..MAX_PER_ADDRESS {
            silent.push(TcpStream::connect(address).await.unwrap());
        }
        assert!(!ask(address).await.contains("200 OK"));

        // The gateway closes them, and then answers again.
        for stream in &mut silent {
            assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
        }
        assert!(ask(address).await.contains("200 OK"));
    }
}
