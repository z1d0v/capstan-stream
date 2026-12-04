// SPDX-License-Identifier: MIT
use std::sync::OnceLock;
use std::time::Duration;

/// Default TCP/TLS connect timeout for shared HTTP requests.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Default socket read timeout for shared HTTP requests.
pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Shared User-Agent header for all Capstan Stream HTTP requests.
pub const USER_AGENT: &str = "capstan-stream/0.8";

static SHARED_AGENT: OnceLock<ureq::Agent> = OnceLock::new();

/// Return a cheaply-cloned handle to the process-wide shared `ureq::Agent`.
///
/// Reuses the underlying TLS root certificate store and HTTP keep-alive connection pool
/// across all TIDAL, Qobuz, manifest, cover-art, and stream-prefetch requests instead of
/// reloading system CA certificates and discarding TLS sessions on every RPC.
pub fn shared_agent() -> ureq::Agent {
    SHARED_AGENT
        .get_or_init(|| {
            ureq::AgentBuilder::new()
                .timeout_connect(DEFAULT_CONNECT_TIMEOUT)
                .timeout_read(DEFAULT_READ_TIMEOUT)
                .user_agent(USER_AGENT)
                .max_idle_connections(16)
                .max_idle_connections_per_host(4)
                .build()
        })
        .clone()
}

/// Construct a `ureq::Agent` with explicit connect/read timeouts for callers that
/// strictly require non-default per-phase timeouts. Prefer [`shared_agent`] otherwise.
pub fn agent_with_timeout(connect: Duration, read: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(connect)
        .timeout_read(read)
        .user_agent(USER_AGENT)
        .max_idle_connections(4)
        .max_idle_connections_per_host(2)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    #[test]
    fn shared_agent_reuses_keep_alive_connection_across_calls() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);

        let srv = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            for i in 0..2 {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                }
                let body = format!("ok-{i}");
                let conn = if i == 0 { "keep-alive" } else { "close" };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).unwrap();
                sock.flush().unwrap();
            }
        });

        let url = format!("http://{addr}/ping");
        // Two independent calls to shared_agent() must share the same underlying connection pool.
        let r1 = shared_agent()
            .get(&url)
            .call()
            .unwrap()
            .into_string()
            .unwrap();
        let r2 = shared_agent()
            .get(&url)
            .call()
            .unwrap()
            .into_string()
            .unwrap();
        assert_eq!(r1, "ok-0");
        assert_eq!(r2, "ok-1");
        srv.join().unwrap();
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "expected a single pooled TCP connection"
        );
    }

    #[test]
    fn agent_with_timeout_handles_request() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                    break;
                }
            }
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi");
        });
        let agent = agent_with_timeout(Duration::from_secs(2), Duration::from_secs(5));
        let body = agent
            .get(&format!("http://{addr}/t"))
            .call()
            .unwrap()
            .into_string()
            .unwrap();
        assert_eq!(body, "hi");
        srv.join().unwrap();
    }
}
