//! Minimal HTTP server for health checks (/health) and Prometheus metrics (/metrics).

use prometheus::Encoder;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const HEALTH_IO_TIMEOUT: Duration = Duration::from_secs(5);

static HEALTHY: AtomicBool = AtomicBool::new(false);
static READY: AtomicBool = AtomicBool::new(false);

pub fn mark_healthy() {
    HEALTHY.store(true, Ordering::SeqCst);
}

pub fn mark_ready() {
    READY.store(true, Ordering::SeqCst);
}

pub fn is_healthy() -> bool {
    HEALTHY.load(Ordering::SeqCst)
}

pub fn is_ready() -> bool {
    READY.load(Ordering::SeqCst)
}

async fn handle_connection(mut stream: TcpStream) {
    let mut buf = [0u8; 1024];
    let n = match tokio::time::timeout(HEALTH_IO_TIMEOUT, stream.read(&mut buf)).await {
        Ok(Ok(n)) if n > 0 => n,
        _ => return,
    };
    let req_str = String::from_utf8_lossy(&buf[..n]);

    if req_str.contains("GET /metrics") {
        let encoder = prometheus::TextEncoder::new();
        let metric_families = prometheus::gather();
        let mut buffer = vec![];
        let _ = encoder.encode(&metric_families, &mut buffer);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            buffer.len()
        );
        let _ = tokio::time::timeout(HEALTH_IO_TIMEOUT, async {
            stream.write_all(resp.as_bytes()).await?;
            stream.write_all(&buffer).await
        })
        .await;
    } else {
        let healthy = is_healthy();
        let ready = is_ready();
        let status = if ready && healthy {
            "200 OK"
        } else {
            "503 Service Unavailable"
        };
        let body = serde_json::json!({
            "healthy": healthy,
            "ready": ready,
        })
        .to_string();

        let resp = format!(
            "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            status,
            body.len(),
            body
        );

        let _ = tokio::time::timeout(HEALTH_IO_TIMEOUT, stream.write_all(resp.as_bytes())).await;
    }
}

/// Minimal HTTP health check server.
/// Listens on 127.0.0.1:port and serves /health and /metrics.
pub async fn serve(port: u16) {
    let addr = ("127.0.0.1", port);
    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(event = "health_bind_failed", err = %e, port = port);
            return;
        }
    };

    tracing::info!(event = "health_server_started", port = port);

    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                tokio::spawn(handle_connection(stream));
            }
            Err(e) => {
                tracing::warn!(event = "health_accept_failed", err = %e);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mark_healthy_and_ready() {
        mark_healthy();
        assert!(is_healthy());
        mark_ready();
        assert!(is_ready());
    }

    #[test]
    fn test_health_json_serialization() {
        let healthy = true;
        let ready = true;
        let body = serde_json::json!({
            "healthy": healthy,
            "ready": ready,
        })
        .to_string();
        assert!(body.contains("\"healthy\":true"));
        assert!(body.contains("\"ready\":true"));
    }

    #[test]
    fn test_metrics_gather() {
        let metric_families = prometheus::gather();
        let _ = metric_families;
    }

    #[tokio::test]
    async fn stalled_client_does_not_block_health_check() {
        mark_healthy();
        mark_ready();

        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        let accept_task = tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(handle_connection(stream));
                }
            }
        });

        // Client 1 opens a TCP socket and sends nothing (stalls).
        let _stalled = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connect stalled");

        // Client 2 must still get an immediate HTTP 200 response.
        let mut client2 = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connect client2");
        client2
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("write req");
        let mut resp = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), client2.read_to_end(&mut resp))
            .await
            .expect("client2 timed out while client1 stalled")
            .expect("read resp");
        let text = String::from_utf8_lossy(&resp);
        assert!(text.contains("200 OK"), "unexpected response: {text}");
        assert!(text.contains("\"healthy\":true"));

        let _ = accept_task.await;
    }
}
