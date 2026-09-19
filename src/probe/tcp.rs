use std::net::SocketAddr;
use std::time::Instant;

use tokio::net::TcpStream;

use super::{Family, Outcome, ProbeOptions};

/// Time a TCP handshake against `host:port`.
///
/// Only the connect is timed; name resolution is excluded so the number stays
/// comparable with an ICMP round trip.
pub struct TcpProbe {
    host: String,
    port: u16,
}

impl TcpProbe {
    pub fn new(host: String, port: u16) -> Self {
        Self { host, port }
    }

    pub async fn probe(&mut self, opts: &ProbeOptions) -> Outcome {
        let addr = match resolve(&self.host, self.port, opts.family).await {
            Ok(addr) => addr,
            Err(e) => return Outcome::Error(e),
        };

        let started = Instant::now();
        match tokio::time::timeout(opts.timeout, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                let ms = started.elapsed().as_secs_f64() * 1000.0;
                drop(stream);
                Outcome::Reply(ms)
            }
            Ok(Err(e)) => Outcome::Error(super::process::brief(&e.to_string(), 72)),
            Err(_) => Outcome::Timeout,
        }
    }
}

/// Resolve to a single address, honouring an explicit family selection.
pub async fn resolve(host: &str, port: u16, family: Family) -> Result<SocketAddr, String> {
    let addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| super::process::brief(&e.to_string(), 72))?;

    let mut first = None;
    for addr in addrs {
        let matches = match family {
            Family::Auto => true,
            Family::V4 => addr.is_ipv4(),
            Family::V6 => addr.is_ipv6(),
        };
        if matches {
            return Ok(addr);
        }
        first.get_or_insert(addr);
    }

    Err(match family {
        Family::V4 => format!("{host} has no IPv4 address"),
        Family::V6 => format!("{host} has no IPv6 address"),
        Family::Auto => format!("{host} did not resolve"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::net::TcpListener;

    fn opts() -> ProbeOptions {
        ProbeOptions {
            timeout: Duration::from_millis(1500),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn measures_a_real_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                if listener.accept().await.is_err() {
                    break;
                }
            }
        });

        let mut p = TcpProbe::new("127.0.0.1".into(), port);
        match p.probe(&opts()).await {
            Outcome::Reply(ms) => assert!((0.0..1000.0).contains(&ms), "{ms}"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_closed_port_is_an_error_not_a_latency_reading() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let mut p = TcpProbe::new("127.0.0.1".into(), port);
        match p.probe(&opts()).await {
            Outcome::Error(e) => assert!(e.to_lowercase().contains("refused"), "{e}"),
            other => panic!("a refused connection must not graph as latency: {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_unresolvable_host_names_the_problem() {
        let mut p = TcpProbe::new("no-such-host-xyzzy.invalid".into(), 80);
        assert!(matches!(p.probe(&opts()).await, Outcome::Error(_)));
    }

    #[tokio::test]
    async fn family_filter_rejects_a_host_without_that_family() {
        let err = resolve("127.0.0.1", 80, Family::V6).await.unwrap_err();
        assert!(err.contains("no IPv6"), "{err}");
        let addr = resolve("127.0.0.1", 80, Family::V4).await.unwrap();
        assert!(addr.is_ipv4());
    }

    #[tokio::test]
    async fn auto_family_takes_whatever_resolves() {
        let addr = resolve("127.0.0.1", 443, Family::Auto).await.unwrap();
        assert_eq!(addr.port(), 443);
    }
}
