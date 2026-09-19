use std::time::Instant;

use anyhow::Result;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::process::brief;
use super::tcp::resolve;
use super::{Outcome, ProbeOptions};
use crate::target::HttpUrl;

const MAX_STATUS_BYTES: usize = 8 * 1024;

/// Time an HTTP(S) request up to the response status line.
///
/// The clock covers connect, TLS handshake and time-to-first-byte, which is
/// what an endpoint's users actually feel; the body is never read.
pub struct HttpProbe {
    url: HttpUrl,
    #[cfg(feature = "tls")]
    tls: Option<std::sync::Arc<rustls::ClientConfig>>,
}

impl HttpProbe {
    pub fn new(url: HttpUrl) -> Result<Self> {
        #[cfg(feature = "tls")]
        {
            let tls = if url.https {
                Some(std::sync::Arc::new(tls_config()?))
            } else {
                None
            };
            Ok(Self { url, tls })
        }
        #[cfg(not(feature = "tls"))]
        {
            if url.https {
                anyhow::bail!("https targets need the `tls` feature (this build has it disabled)");
            }
            Ok(Self { url })
        }
    }

    pub async fn probe(&mut self, opts: &ProbeOptions) -> Outcome {
        match tokio::time::timeout(opts.timeout, self.request(opts)).await {
            Ok(outcome) => outcome,
            Err(_) => Outcome::Timeout,
        }
    }

    async fn request(&mut self, opts: &ProbeOptions) -> Outcome {
        let addr = match resolve(&self.url.host, self.url.port, opts.family).await {
            Ok(addr) => addr,
            Err(e) => return Outcome::Error(e),
        };

        let started = Instant::now();
        let tcp = match TcpStream::connect(addr).await {
            Ok(s) => s,
            Err(e) => return Outcome::Error(brief(&e.to_string(), 72)),
        };
        let _ = tcp.set_nodelay(true);
        let request = self.request_text();

        let status_line = if self.url.https {
            #[cfg(feature = "tls")]
            {
                let config = match self.tls.clone() {
                    Some(c) => c,
                    None => return Outcome::Error("missing TLS configuration".into()),
                };
                let name = match rustls::pki_types::ServerName::try_from(self.url.host.clone()) {
                    Ok(n) => n,
                    Err(_) => {
                        return Outcome::Error(format!(
                            "`{}` is not a valid TLS name",
                            self.url.host
                        ))
                    }
                };
                let connector = tokio_rustls::TlsConnector::from(config);
                match connector.connect(name, tcp).await {
                    Ok(mut stream) => exchange(&mut stream, &request).await,
                    Err(e) => return Outcome::Error(brief(&format!("TLS: {e}"), 72)),
                }
            }
            #[cfg(not(feature = "tls"))]
            {
                return Outcome::Error("https needs the `tls` feature".into());
            }
        } else {
            let mut stream = tcp;
            exchange(&mut stream, &request).await
        };

        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        match status_line {
            Ok(line) => match parse_status(&line) {
                Some(code) if code < 400 => Outcome::Reply(elapsed_ms),
                Some(code) => Outcome::Error(format!("HTTP {code}")),
                None => Outcome::Error("not an HTTP response".into()),
            },
            Err(e) => Outcome::Error(brief(&e, 72)),
        }
    }

    fn request_text(&self) -> String {
        let host_header = if self.url.host.contains(':') {
            format!("[{}]", self.url.host)
        } else {
            self.url.host.clone()
        };
        let default_port = if self.url.https { 443 } else { 80 };
        let host_header = if self.url.port == default_port {
            host_header
        } else {
            format!("{host_header}:{}", self.url.port)
        };
        format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: rgping/{}\r\nAccept: */*\r\nConnection: close\r\n\r\n",
            self.url.path,
            host_header,
            env!("CARGO_PKG_VERSION"),
        )
    }
}

#[cfg(feature = "tls")]
fn tls_config() -> Result<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(config)
}

/// Send the request and read just far enough to see the status line.
async fn exchange<S>(stream: &mut S, request: &str) -> Result<String, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())?;

    let mut buf = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        let n = stream.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_line_end(&buf) {
            return Ok(String::from_utf8_lossy(&buf[..pos]).into_owned());
        }
        if buf.len() >= MAX_STATUS_BYTES {
            return Err("response had no status line".to_string());
        }
    }
    if buf.is_empty() {
        Err("server closed the connection without replying".to_string())
    } else {
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }
}

fn find_line_end(buf: &[u8]) -> Option<usize> {
    buf.windows(2)
        .position(|w| w == b"\r\n")
        .or_else(|| buf.iter().position(|b| *b == b'\n'))
}

/// Pull the status code out of `HTTP/1.1 200 OK`.
pub fn parse_status(line: &str) -> Option<u16> {
    let mut parts = line.split_whitespace();
    let version = parts.next()?;
    if !version.starts_with("HTTP/") {
        return None;
    }
    parts.next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::parse_http_url;
    use std::time::Duration;
    use tokio::net::TcpListener;

    fn opts() -> ProbeOptions {
        ProbeOptions {
            timeout: Duration::from_millis(2000),
            ..Default::default()
        }
    }

    /// Serve one canned response per connection.
    async fn serve(response: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock.write_all(response.as_bytes()).await;
                    let _ = sock.flush().await;
                });
            }
        });
        port
    }

    #[test]
    fn status_codes_parse_from_a_status_line() {
        assert_eq!(parse_status("HTTP/1.1 200 OK"), Some(200));
        assert_eq!(parse_status("HTTP/1.0 404 Not Found"), Some(404));
        assert_eq!(parse_status("HTTP/2 301"), Some(301));
        assert_eq!(parse_status("SSH-2.0-OpenSSH_9.6"), None);
        assert_eq!(parse_status(""), None);
        assert_eq!(parse_status("HTTP/1.1 banana"), None);
    }

    #[tokio::test]
    async fn a_2xx_endpoint_reports_latency() {
        let port = serve("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
        let url = parse_http_url(&format!("http://127.0.0.1:{port}/health")).unwrap();
        let mut p = HttpProbe::new(url).unwrap();
        match p.probe(&opts()).await {
            Outcome::Reply(ms) => assert!((0.0..2000.0).contains(&ms), "{ms}"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_3xx_redirect_still_counts_as_reachable() {
        let port = serve("HTTP/1.1 301 Moved\r\nLocation: /x\r\n\r\n").await;
        let url = parse_http_url(&format!("http://127.0.0.1:{port}/")).unwrap();
        let mut p = HttpProbe::new(url).unwrap();
        assert!(matches!(p.probe(&opts()).await, Outcome::Reply(_)));
    }

    #[tokio::test]
    async fn a_5xx_is_an_error_carrying_the_code() {
        let port = serve("HTTP/1.1 503 Service Unavailable\r\n\r\n").await;
        let url = parse_http_url(&format!("http://127.0.0.1:{port}/")).unwrap();
        let mut p = HttpProbe::new(url).unwrap();
        assert_eq!(p.probe(&opts()).await, Outcome::Error("HTTP 503".into()));
    }

    #[tokio::test]
    async fn a_non_http_server_is_reported_as_such() {
        let port = serve("SSH-2.0-OpenSSH_9.6\r\n").await;
        let url = parse_http_url(&format!("http://127.0.0.1:{port}/")).unwrap();
        let mut p = HttpProbe::new(url).unwrap();
        assert_eq!(
            p.probe(&opts()).await,
            Outcome::Error("not an HTTP response".into())
        );
    }

    #[tokio::test]
    async fn a_refused_port_is_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let url = parse_http_url(&format!("http://127.0.0.1:{port}/")).unwrap();
        let mut p = HttpProbe::new(url).unwrap();
        assert!(matches!(p.probe(&opts()).await, Outcome::Error(_)));
    }

    #[tokio::test]
    async fn a_silent_server_times_out_rather_than_hanging() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        let url = parse_http_url(&format!("http://127.0.0.1:{port}/")).unwrap();
        let mut p = HttpProbe::new(url).unwrap();
        let o = ProbeOptions {
            timeout: Duration::from_millis(300),
            ..Default::default()
        };
        let started = Instant::now();
        assert_eq!(p.probe(&o).await, Outcome::Timeout);
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn the_request_carries_a_host_header_and_omits_default_ports() {
        let url = parse_http_url("http://example.com/x").unwrap();
        let p = HttpProbe::new(url).unwrap();
        let req = p.request_text();
        assert!(req.contains("Host: example.com\r\n"), "{req}");
        assert!(req.starts_with("GET /x HTTP/1.1\r\n"), "{req}");

        let url = parse_http_url("http://example.com:8080/x").unwrap();
        let p = HttpProbe::new(url).unwrap();
        assert!(p.request_text().contains("Host: example.com:8080\r\n"));
    }

    #[cfg(feature = "tls")]
    #[test]
    fn tls_configuration_builds_with_bundled_roots() {
        assert!(tls_config().is_ok());
    }

    #[cfg(not(feature = "tls"))]
    #[test]
    fn https_without_the_tls_feature_fails_loudly_at_startup() {
        let url = parse_http_url("https://example.com").unwrap();
        assert!(HttpProbe::new(url).is_err());
    }
}
