use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;

use crate::alert::{AlertEngine, AlertEvent};
use crate::output::Recorder;
use crate::probe::Sample;
use crate::stats::TargetStats;
use crate::summary::TargetReport;
use crate::target::Target;

pub struct TargetView {
    pub label: String,
    pub kind: &'static str,
    pub ip: Option<String>,
    pub visible: bool,
}

/// Everything that happens to a sample regardless of the front-end: it lands
/// in the rolling statistics, goes to the log, and is weighed against alerts.
pub struct Monitor {
    pub views: Vec<TargetView>,
    pub stats: Vec<TargetStats>,
    recorder: Option<Recorder>,
    record_error: Option<String>,
    alerts: AlertEngine,
    alert_tx: Option<UnboundedSender<AlertEvent>>,
}

impl Monitor {
    pub fn new(
        targets: &[Target],
        window: Duration,
        max_points: usize,
        recorder: Option<Recorder>,
        alerts: AlertEngine,
        alert_tx: Option<UnboundedSender<AlertEvent>>,
    ) -> Self {
        Self {
            views: targets
                .iter()
                .map(|t| TargetView {
                    label: t.label.clone(),
                    kind: t.kind_name(),
                    ip: None,
                    visible: true,
                })
                .collect(),
            stats: targets
                .iter()
                .map(|_| TargetStats::new(window, max_points))
                .collect(),
            recorder,
            record_error: None,
            alerts,
            alert_tx,
        }
    }

    pub fn set_ip(&mut self, idx: usize, ip: Option<String>) {
        if let Some(v) = self.views.get_mut(idx) {
            v.ip = ip;
        }
    }

    pub fn len(&self) -> usize {
        self.views.len()
    }

    pub fn is_empty(&self) -> bool {
        self.views.is_empty()
    }

    /// Record one sample and report any alert transitions it caused.
    pub fn ingest(&mut self, sample: &Sample) -> Vec<AlertEvent> {
        let Some(stats) = self.stats.get_mut(sample.target_idx) else {
            return Vec::new();
        };
        stats.push(sample.mono, sample.rtt_ms, sample.error.clone());

        let view = &self.views[sample.target_idx];
        if let Some(rec) = self.recorder.as_mut() {
            if let Err(e) = rec.record(&view.label, view.kind, sample) {
                // Keep monitoring even if the log becomes unwritable, but say so
                // once rather than failing on every sample from here on.
                self.record_error = Some(e.to_string());
                self.recorder = None;
            }
        }

        let loss = stats.recent_loss_pct(self.alerts.loss_samples());
        let events = self.alerts.evaluate(
            sample.target_idx,
            &view.label,
            sample.mono,
            sample.rtt_ms,
            loss,
        );
        if let Some(tx) = &self.alert_tx {
            for event in &events {
                let _ = tx.send(event.clone());
            }
        }
        events
    }

    pub fn trim(&mut self, now: Instant) {
        for s in &mut self.stats {
            s.trim(now);
        }
    }

    pub fn reset(&mut self) {
        for s in &mut self.stats {
            s.reset();
        }
    }

    pub fn toggle(&mut self, idx: usize) {
        if let Some(v) = self.views.get_mut(idx) {
            v.visible = !v.visible;
        }
    }

    pub fn record_error(&self) -> Option<&str> {
        self.record_error.as_deref()
    }

    pub fn reports(&self) -> Vec<TargetReport> {
        self.views
            .iter()
            .zip(&self.stats)
            .map(|(v, s)| TargetReport {
                label: v.label.clone(),
                kind: v.kind,
                summary: s.lifetime_summary(),
                last_error: s.last_error().map(str::to_string),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alert::{AlertConfig, AlertKind};
    use crate::output::Format;
    use crate::target::parse_spec;
    use std::time::SystemTime;

    fn targets() -> Vec<Target> {
        vec![
            parse_spec("1.1.1.1").unwrap(),
            parse_spec("tcp://h:443").unwrap(),
        ]
    }

    fn monitor(alerts: AlertConfig, recorder: Option<Recorder>) -> Monitor {
        Monitor::new(
            &targets(),
            Duration::from_secs(60),
            1000,
            recorder,
            AlertEngine::new(alerts, 2),
            None,
        )
    }

    fn sample(idx: usize, seq: u64, rtt: Option<f64>) -> Sample {
        Sample {
            target_idx: idx,
            seq,
            at: SystemTime::now(),
            mono: Instant::now(),
            rtt_ms: rtt,
            error: rtt.is_none().then(|| "timeout".to_string()),
        }
    }

    #[test]
    fn samples_land_in_the_right_target() {
        let mut m = monitor(AlertConfig::default(), None);
        m.ingest(&sample(0, 1, Some(10.0)));
        m.ingest(&sample(1, 1, Some(20.0)));
        m.ingest(&sample(1, 2, Some(30.0)));
        assert_eq!(m.stats[0].points().len(), 1);
        assert_eq!(m.stats[1].points().len(), 2);
    }

    #[test]
    fn a_sample_for_an_unknown_target_is_ignored() {
        let mut m = monitor(AlertConfig::default(), None);
        assert!(m.ingest(&sample(99, 1, Some(1.0))).is_empty());
    }

    #[test]
    fn reports_cover_every_target_with_its_kind() {
        let mut m = monitor(AlertConfig::default(), None);
        m.ingest(&sample(0, 1, Some(10.0)));
        let reports = m.reports();
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].kind, "icmp");
        assert_eq!(reports[1].kind, "tcp");
        assert_eq!(reports[0].summary.received, 1);
        assert_eq!(reports[1].summary.sent, 0);
    }

    #[test]
    fn alerts_are_raised_through_the_monitor() {
        let cfg = AlertConfig {
            latency_ms: Some(50.0),
            trigger_after: 2,
            ..Default::default()
        };
        let mut m = monitor(cfg, None);
        assert!(m.ingest(&sample(0, 1, Some(500.0))).is_empty());
        let events = m.ingest(&sample(0, 2, Some(500.0)));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, AlertKind::Latency);
        assert_eq!(events[0].label, "1.1.1.1");
    }

    #[test]
    fn samples_reach_the_log_file() {
        let mut path = std::env::temp_dir();
        path.push(format!("rgping-mon-{}.csv", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let mut m = monitor(
            AlertConfig::default(),
            Some(Recorder::create(&path, Format::Csv).unwrap()),
        );
        m.ingest(&sample(0, 1, Some(10.0)));
        m.ingest(&sample(1, 1, None));

        let body = std::fs::read_to_string(&path).unwrap();
        assert_eq!(body.lines().count(), 3);
        assert!(body.contains("1.1.1.1,icmp,1,10.000,reply"), "{body}");
        assert!(body.contains("tcp://h:443,tcp,1,,loss,timeout"), "{body}");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn reset_clears_every_targets_history() {
        let mut m = monitor(AlertConfig::default(), None);
        m.ingest(&sample(0, 1, Some(10.0)));
        m.reset();
        assert!(m.stats.iter().all(|s| s.is_empty()));
        assert_eq!(m.reports()[0].summary.sent, 0);
    }

    #[test]
    fn visibility_toggles_without_losing_data() {
        let mut m = monitor(AlertConfig::default(), None);
        m.ingest(&sample(0, 1, Some(10.0)));
        m.toggle(0);
        assert!(!m.views[0].visible);
        assert_eq!(m.stats[0].points().len(), 1);
        m.toggle(0);
        assert!(m.views[0].visible);
        m.toggle(99);
    }
}
