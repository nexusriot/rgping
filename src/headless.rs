use std::io::Write;

use anyhow::Result;
use tokio::sync::mpsc::Receiver;
use tokio::sync::watch;

use crate::monitor::Monitor;
use crate::output::format_timestamp;
use crate::plot::format_ms;
use crate::probe::Sample;
use crate::summary::TargetReport;

/// One line per sample, for logging to a file or piping into another tool.
pub fn format_line(label: &str, sample: &Sample) -> String {
    let ts = format_timestamp(sample.at);
    match sample.rtt_ms {
        Some(ms) => format!("{ts} {label} {} ms", format_ms(ms)),
        None => {
            let reason = sample.error.as_deref().unwrap_or("timeout");
            format!("{ts} {label} loss ({reason})")
        }
    }
}

/// Run without a chart, printing samples as they arrive.
pub async fn run(
    mut monitor: Monitor,
    mut rx: Receiver<Sample>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<Vec<TargetReport>> {
    let mut out = std::io::stdout();
    loop {
        let sample = tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            sample = rx.recv() => match sample {
                Some(s) => s,
                None => break,
            },
        };

        let label = monitor
            .views
            .get(sample.target_idx)
            .map(|v| v.label.clone())
            .unwrap_or_default();
        writeln!(out, "{}", format_line(&label, &sample))?;
        for event in monitor.ingest(&sample) {
            writeln!(out, "!! {} {}", event.transition.as_str(), event.message())?;
        }
        out.flush()?;
    }
    Ok(monitor.reports())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alert::{AlertConfig, AlertEngine};
    use crate::target::parse_spec;
    use std::time::{Duration, Instant, UNIX_EPOCH};
    use tokio::sync::mpsc;

    fn sample(rtt: Option<f64>, error: Option<&str>) -> Sample {
        Sample {
            target_idx: 0,
            seq: 1,
            at: UNIX_EPOCH + Duration::from_millis(1_700_000_000_000),
            mono: Instant::now(),
            rtt_ms: rtt,
            error: error.map(str::to_string),
        }
    }

    fn monitor() -> Monitor {
        let targets = vec![parse_spec("1.1.1.1").unwrap()];
        Monitor::new(
            &targets,
            Duration::from_secs(60),
            100,
            None,
            AlertEngine::new(AlertConfig::default(), 1),
            None,
        )
    }

    #[test]
    fn a_reply_line_carries_time_target_and_rtt() {
        let line = format_line("1.1.1.1", &sample(Some(12.34), None));
        assert!(line.starts_with("2023-11-14T"), "{line}");
        assert!(line.contains("1.1.1.1"), "{line}");
        assert!(line.ends_with("12.3 ms"), "{line}");
    }

    #[test]
    fn a_loss_line_says_why() {
        let line = format_line("h", &sample(None, Some("Network is unreachable")));
        assert!(line.contains("loss (Network is unreachable)"), "{line}");
        let line = format_line("h", &sample(None, None));
        assert!(line.contains("loss (timeout)"), "{line}");
    }

    #[tokio::test]
    async fn it_consumes_until_the_channel_closes_and_reports() {
        let (tx, rx) = mpsc::channel(8);
        let (_sd_tx, sd_rx) = watch::channel(false);
        tx.send(sample(Some(1.0), None)).await.unwrap();
        tx.send(sample(None, None)).await.unwrap();
        drop(tx);

        let reports = run(monitor(), rx, sd_rx).await.unwrap();
        assert_eq!(reports[0].summary.sent, 2);
        assert_eq!(reports[0].summary.received, 1);
    }

    #[tokio::test]
    async fn it_stops_when_shutdown_is_signalled() {
        let (tx, rx) = mpsc::channel(8);
        let (sd_tx, sd_rx) = watch::channel(false);
        let handle = tokio::spawn(run(monitor(), rx, sd_rx));
        tx.send(sample(Some(1.0), None)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        sd_tx.send(true).unwrap();

        let reports = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("headless loop must observe shutdown")
            .unwrap()
            .unwrap();
        assert!(reports[0].summary.sent >= 1);
    }
}
