pub mod cmd;
pub mod http;
pub mod icmp;
pub mod ping;
pub mod process;
pub mod tcp;

use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use tokio::sync::{mpsc, watch};

use crate::target::{Target, TargetKind};

/// Which IP family a probe is pinned to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Family {
    #[default]
    Auto,
    V4,
    V6,
}

/// How ICMP targets are probed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Backend {
    /// Shell out to the system `ping`, which is setuid/capability-enabled on
    /// virtually every install and needs no privileges of our own.
    #[default]
    SystemPing,
    /// Talk ICMP directly. Needs CAP_NET_RAW or a permissive
    /// `net.ipv4.ping_group_range`.
    Icmp,
}

#[derive(Debug, Clone)]
pub struct ProbeOptions {
    pub timeout: Duration,
    pub family: Family,
    pub payload_size: Option<usize>,
    pub ttl: Option<u32>,
    pub interface: Option<String>,
}

impl Default for ProbeOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_millis(1000),
            family: Family::Auto,
            payload_size: None,
            ttl: None,
            interface: None,
        }
    }
}

impl ProbeOptions {
    /// Backstop deadline for a probe that ignores its own timeout, e.g. a
    /// `ping` wedged in a stalled resolver. Generous enough that a backend's
    /// own timeout reports the clean "no answer" result first.
    pub fn hard_deadline(&self) -> Duration {
        self.timeout + self.timeout / 2 + Duration::from_millis(500)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Reply(f64),
    Timeout,
    Error(String),
}

impl Outcome {
    pub fn rtt_ms(&self) -> Option<f64> {
        match self {
            Outcome::Reply(ms) => Some(*ms),
            _ => None,
        }
    }

    pub fn error(&self) -> Option<String> {
        match self {
            Outcome::Error(e) => Some(e.clone()),
            Outcome::Timeout => Some("timeout".to_string()),
            Outcome::Reply(_) => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Sample {
    pub target_idx: usize,
    pub seq: u64,
    pub at: SystemTime,
    pub mono: Instant,
    pub rtt_ms: Option<f64>,
    pub error: Option<String>,
}

pub enum Prober {
    SystemPing(ping::SystemPing),
    Icmp(Box<icmp::IcmpProbe>),
    Tcp(tcp::TcpProbe),
    Http(Box<http::HttpProbe>),
    Command(cmd::CommandProbe),
}

impl Prober {
    pub fn build(target: &Target, backend: Backend) -> Result<Self> {
        Ok(match &target.kind {
            TargetKind::Ping { host } => match backend {
                Backend::SystemPing => Prober::SystemPing(ping::SystemPing::new(host.clone())),
                Backend::Icmp => Prober::Icmp(Box::new(icmp::IcmpProbe::new(host.clone()))),
            },
            TargetKind::Tcp { host, port } => Prober::Tcp(tcp::TcpProbe::new(host.clone(), *port)),
            TargetKind::Http(url) => Prober::Http(Box::new(http::HttpProbe::new(url.clone())?)),
            TargetKind::Command { command } => {
                Prober::Command(cmd::CommandProbe::new(command.clone()))
            }
        })
    }

    pub async fn probe(&mut self, opts: &ProbeOptions) -> Outcome {
        match self {
            Prober::SystemPing(p) => p.probe(opts).await,
            Prober::Icmp(p) => p.probe(opts).await,
            Prober::Tcp(p) => p.probe(opts).await,
            Prober::Http(p) => p.probe(opts).await,
            Prober::Command(p) => p.probe(opts).await,
        }
    }
}

pub struct RunConfig {
    pub interval: Duration,
    pub count: Option<u64>,
    pub options: ProbeOptions,
}

/// Probe one target until the count is reached or shutdown is signalled.
pub async fn run_target(
    target_idx: usize,
    mut prober: Prober,
    cfg: RunConfig,
    tx: mpsc::Sender<Sample>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut seq = 0u64;
    loop {
        if *shutdown.borrow() {
            return;
        }
        let started = Instant::now();

        let outcome = tokio::select! {
            biased;
            _ = shutdown.changed() => return,
            res = tokio::time::timeout(cfg.options.hard_deadline(), prober.probe(&cfg.options)) => {
                match res {
                    Ok(outcome) => outcome,
                    Err(_) => Outcome::Error("probe exceeded its deadline".to_string()),
                }
            }
        };

        seq += 1;
        let sample = Sample {
            target_idx,
            seq,
            at: SystemTime::now(),
            mono: Instant::now(),
            rtt_ms: outcome.rtt_ms(),
            error: outcome.error(),
        };
        if tx.send(sample).await.is_err() {
            return;
        }

        if let Some(limit) = cfg.count {
            if seq >= limit {
                return;
            }
        }

        let elapsed = started.elapsed();
        if elapsed < cfg.interval {
            let nap = cfg.interval - elapsed;
            tokio::select! {
                _ = tokio::time::sleep(nap) => {}
                _ = shutdown.changed() => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hard_deadline_leaves_room_for_the_backends_own_timeout() {
        let opts = ProbeOptions {
            timeout: Duration::from_millis(1000),
            ..Default::default()
        };
        assert!(opts.hard_deadline() > opts.timeout);
        assert_eq!(opts.hard_deadline(), Duration::from_millis(2000));
    }

    #[test]
    fn outcomes_map_to_rtt_and_error_text() {
        assert_eq!(Outcome::Reply(1.5).rtt_ms(), Some(1.5));
        assert_eq!(Outcome::Reply(1.5).error(), None);
        assert_eq!(Outcome::Timeout.rtt_ms(), None);
        assert_eq!(Outcome::Timeout.error().as_deref(), Some("timeout"));
        assert_eq!(
            Outcome::Error("boom".into()).error().as_deref(),
            Some("boom")
        );
    }

    #[tokio::test]
    async fn run_target_stops_after_count_and_numbers_samples_from_one() {
        let (tx, mut rx) = mpsc::channel(16);
        let (_sd_tx, sd_rx) = watch::channel(false);
        let target = crate::target::parse_spec("cmd:true").unwrap();
        let prober = Prober::build(&target, Backend::SystemPing).unwrap();

        run_target(
            0,
            prober,
            RunConfig {
                interval: Duration::from_millis(1),
                count: Some(3),
                options: ProbeOptions::default(),
            },
            tx,
            sd_rx,
        )
        .await;

        let mut seqs = Vec::new();
        while let Some(s) = rx.recv().await {
            seqs.push(s.seq);
        }
        assert_eq!(seqs, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn run_target_stops_promptly_on_shutdown() {
        let (tx, mut rx) = mpsc::channel(16);
        let (sd_tx, sd_rx) = watch::channel(false);
        let target = crate::target::parse_spec("cmd:true").unwrap();
        let prober = Prober::build(&target, Backend::SystemPing).unwrap();

        let handle = tokio::spawn(run_target(
            0,
            prober,
            RunConfig {
                interval: Duration::from_secs(3600),
                count: None,
                options: ProbeOptions::default(),
            },
            tx,
            sd_rx,
        ));

        rx.recv().await.expect("first sample");
        sd_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("loop should exit on shutdown, not sit out the interval")
            .unwrap();
    }
}
