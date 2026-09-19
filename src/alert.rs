use std::time::{Duration, Instant};

use crate::probe::process::shell_command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertKind {
    Latency,
    Loss,
}

impl AlertKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AlertKind::Latency => "latency",
            AlertKind::Loss => "loss",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    Firing,
    Reminder,
    Resolved,
}

impl Transition {
    pub fn as_str(self) -> &'static str {
        match self {
            Transition::Firing => "firing",
            Transition::Reminder => "reminder",
            Transition::Resolved => "resolved",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlertEvent {
    pub target_idx: usize,
    pub label: String,
    pub kind: AlertKind,
    pub transition: Transition,
    pub value: f64,
    pub threshold: f64,
}

impl AlertEvent {
    pub fn message(&self) -> String {
        let unit = match self.kind {
            AlertKind::Latency => "ms",
            AlertKind::Loss => "%",
        };
        match self.transition {
            Transition::Resolved => format!(
                "{} {} recovered ({:.1}{unit} <= {:.1}{unit})",
                self.label,
                self.kind.as_str(),
                self.value,
                self.threshold
            ),
            _ => format!(
                "{} {} {:.1}{unit} over {:.1}{unit}",
                self.label,
                self.kind.as_str(),
                self.value,
                self.threshold
            ),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AlertConfig {
    pub latency_ms: Option<f64>,
    pub loss_pct: Option<f64>,
    /// How many recent samples the loss check looks at.
    pub loss_samples: usize,
    /// Consecutive breaching samples before an alert fires.
    pub trigger_after: u32,
    /// Consecutive healthy samples before it resolves.
    pub clear_after: u32,
    /// Optional reminder interval while an alert stays up.
    pub repeat: Option<Duration>,
    pub command: Option<String>,
}

impl Default for AlertConfig {
    fn default() -> Self {
        Self {
            latency_ms: None,
            loss_pct: None,
            loss_samples: 10,
            trigger_after: 3,
            clear_after: 3,
            repeat: None,
            command: None,
        }
    }
}

impl AlertConfig {
    pub fn is_active(&self) -> bool {
        self.latency_ms.is_some() || self.loss_pct.is_some()
    }
}

/// Debounced view of one condition on one target.
///
/// Requiring consecutive breaches in both directions is what keeps a flapping
/// link quiet: a plain cooldown still fires on the first bad sample of every
/// cycle, which is how an overnight run turns into hundreds of notifications.
#[derive(Debug, Default, Clone)]
struct Gate {
    breach_streak: u32,
    clear_streak: u32,
    firing: bool,
    last_fired: Option<Instant>,
}

impl Gate {
    fn step(&mut self, breached: bool, now: Instant, cfg: &AlertConfig) -> Option<Transition> {
        if breached {
            self.clear_streak = 0;
            self.breach_streak = self.breach_streak.saturating_add(1);
            if !self.firing {
                if self.breach_streak >= cfg.trigger_after.max(1) {
                    self.firing = true;
                    self.last_fired = Some(now);
                    return Some(Transition::Firing);
                }
                return None;
            }
            let repeat = cfg.repeat?;
            let due = self
                .last_fired
                .map(|t| now.saturating_duration_since(t) >= repeat)
                .unwrap_or(true);
            if due {
                self.last_fired = Some(now);
                return Some(Transition::Reminder);
            }
            None
        } else {
            self.breach_streak = 0;
            self.clear_streak = self.clear_streak.saturating_add(1);
            if self.firing && self.clear_streak >= cfg.clear_after.max(1) {
                self.firing = false;
                self.last_fired = None;
                return Some(Transition::Resolved);
            }
            None
        }
    }
}

pub struct AlertEngine {
    cfg: AlertConfig,
    latency: Vec<Gate>,
    loss: Vec<Gate>,
}

impl AlertEngine {
    pub fn new(cfg: AlertConfig, targets: usize) -> Self {
        Self {
            cfg,
            latency: vec![Gate::default(); targets],
            loss: vec![Gate::default(); targets],
        }
    }

    /// Feed one target's latest reading; returns whatever changed state.
    pub fn evaluate(
        &mut self,
        target_idx: usize,
        label: &str,
        now: Instant,
        last_rtt: Option<f64>,
        recent_loss_pct: f64,
    ) -> Vec<AlertEvent> {
        let mut events = Vec::new();

        if let Some(threshold) = self.cfg.latency_ms {
            if let Some(gate) = self.latency.get_mut(target_idx) {
                // A lost packet is the loss gate's business, not the latency
                // gate's; counting it as both double-reports one outage.
                let value = last_rtt.unwrap_or(0.0);
                let breached = last_rtt.map(|v| v > threshold).unwrap_or(false);
                if let Some(transition) = gate.step(breached, now, &self.cfg) {
                    events.push(AlertEvent {
                        target_idx,
                        label: label.to_string(),
                        kind: AlertKind::Latency,
                        transition,
                        value,
                        threshold,
                    });
                }
            }
        }

        if let Some(threshold) = self.cfg.loss_pct {
            if let Some(gate) = self.loss.get_mut(target_idx) {
                let breached = recent_loss_pct > threshold;
                if let Some(transition) = gate.step(breached, now, &self.cfg) {
                    events.push(AlertEvent {
                        target_idx,
                        label: label.to_string(),
                        kind: AlertKind::Loss,
                        transition,
                        value: recent_loss_pct,
                        threshold,
                    });
                }
            }
        }

        events
    }

    pub fn loss_samples(&self) -> usize {
        self.cfg.loss_samples
    }
}

/// How long a hook may run before it is abandoned.
pub const HOOK_TIMEOUT: Duration = Duration::from_secs(30);

/// Run the `--on-alert` hook, passing the event through the environment.
pub async fn run_hook(command: &str, event: &AlertEvent) {
    run_hook_with(command, event, HOOK_TIMEOUT).await
}

async fn run_hook_with(command: &str, event: &AlertEvent, limit: Duration) {
    let mut cmd = shell_command(command);
    cmd.env("RGPING_TARGET", &event.label)
        .env("RGPING_KIND", event.kind.as_str())
        .env("RGPING_STATE", event.transition.as_str())
        .env("RGPING_VALUE", format!("{:.3}", event.value))
        .env("RGPING_THRESHOLD", format!("{:.3}", event.threshold))
        .env("RGPING_MESSAGE", event.message());
    // A hook that hangs must not wedge the alert task behind it.
    let _ = tokio::time::timeout(limit, async {
        if let Ok(mut child) = cmd.spawn() {
            let _ = child.wait().await;
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> AlertConfig {
        AlertConfig {
            latency_ms: Some(100.0),
            loss_pct: Some(20.0),
            trigger_after: 3,
            clear_after: 2,
            ..Default::default()
        }
    }

    fn engine() -> AlertEngine {
        AlertEngine::new(cfg(), 1)
    }

    fn feed(e: &mut AlertEngine, rtt: Option<f64>, loss: f64) -> Vec<AlertEvent> {
        e.evaluate(0, "host", Instant::now(), rtt, loss)
    }

    #[test]
    fn nothing_fires_before_the_trigger_streak_is_reached() {
        let mut e = engine();
        assert!(feed(&mut e, Some(500.0), 0.0).is_empty());
        assert!(feed(&mut e, Some(500.0), 0.0).is_empty());
        let events = feed(&mut e, Some(500.0), 0.0);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, AlertKind::Latency);
        assert_eq!(events[0].transition, Transition::Firing);
    }

    #[test]
    fn a_firing_alert_does_not_repeat_every_sample() {
        let mut e = engine();
        for _ in 0..3 {
            feed(&mut e, Some(500.0), 0.0);
        }
        for _ in 0..50 {
            assert!(
                feed(&mut e, Some(500.0), 0.0).is_empty(),
                "a sustained problem must notify once, not once per tick"
            );
        }
    }

    #[test]
    fn a_flapping_link_never_fires() {
        let mut e = engine();
        for i in 0..100 {
            let rtt = if i % 2 == 0 { 500.0 } else { 10.0 };
            assert!(
                feed(&mut e, Some(rtt), 0.0).is_empty(),
                "alternating samples never reach a streak of {}",
                cfg().trigger_after
            );
        }
    }

    #[test]
    fn recovery_needs_its_own_streak_and_then_resolves_once() {
        let mut e = engine();
        for _ in 0..3 {
            feed(&mut e, Some(500.0), 0.0);
        }
        assert!(
            feed(&mut e, Some(10.0), 0.0).is_empty(),
            "one good sample is not recovery"
        );
        let events = feed(&mut e, Some(10.0), 0.0);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].transition, Transition::Resolved);
        assert!(
            feed(&mut e, Some(10.0), 0.0).is_empty(),
            "resolve fires once"
        );
    }

    #[test]
    fn a_brief_dip_during_an_outage_does_not_resolve_it() {
        let mut e = engine();
        for _ in 0..3 {
            feed(&mut e, Some(500.0), 0.0);
        }
        feed(&mut e, Some(10.0), 0.0);
        assert!(feed(&mut e, Some(500.0), 0.0).is_empty());
        assert!(feed(&mut e, Some(10.0), 0.0).is_empty());
        let events = feed(&mut e, Some(10.0), 0.0);
        assert_eq!(events[0].transition, Transition::Resolved);
    }

    #[test]
    fn reminders_only_arrive_when_configured_and_only_after_the_interval() {
        let mut c = cfg();
        c.repeat = Some(Duration::from_secs(60));
        let mut e = AlertEngine::new(c, 1);
        let t0 = Instant::now();
        for _ in 0..3 {
            e.evaluate(0, "h", t0, Some(500.0), 0.0);
        }
        assert!(e
            .evaluate(0, "h", t0 + Duration::from_secs(30), Some(500.0), 0.0)
            .is_empty());
        let events = e.evaluate(0, "h", t0 + Duration::from_secs(61), Some(500.0), 0.0);
        assert_eq!(events[0].transition, Transition::Reminder);
        assert!(e
            .evaluate(0, "h", t0 + Duration::from_secs(62), Some(500.0), 0.0)
            .is_empty());
    }

    #[test]
    fn lost_packets_raise_loss_not_latency() {
        let mut e = engine();
        let mut kinds = Vec::new();
        for _ in 0..4 {
            for ev in feed(&mut e, None, 100.0) {
                kinds.push(ev.kind);
            }
        }
        assert_eq!(kinds, vec![AlertKind::Loss]);
    }

    #[test]
    fn latency_exactly_at_the_threshold_is_not_a_breach() {
        let mut e = engine();
        for _ in 0..10 {
            assert!(feed(&mut e, Some(100.0), 0.0).is_empty());
        }
    }

    #[test]
    fn the_two_conditions_are_tracked_independently() {
        let mut e = engine();
        for _ in 0..3 {
            feed(&mut e, Some(500.0), 100.0);
        }
        let mut e2 = engine();
        let mut seen = Vec::new();
        for _ in 0..3 {
            seen.extend(e2.evaluate(0, "h", Instant::now(), Some(500.0), 100.0));
        }
        assert_eq!(seen.len(), 2, "latency and loss each fire once");
        assert!(seen.iter().any(|e| e.kind == AlertKind::Latency));
        assert!(seen.iter().any(|e| e.kind == AlertKind::Loss));
    }

    #[test]
    fn trigger_after_zero_behaves_like_one() {
        let mut c = cfg();
        c.trigger_after = 0;
        let mut e = AlertEngine::new(c, 1);
        assert_eq!(feed(&mut e, Some(500.0), 0.0).len(), 1);
    }

    #[test]
    fn disabled_thresholds_produce_nothing() {
        let mut e = AlertEngine::new(AlertConfig::default(), 1);
        for _ in 0..10 {
            assert!(feed(&mut e, Some(9999.0), 100.0).is_empty());
        }
        assert!(!AlertConfig::default().is_active());
    }

    #[test]
    fn messages_read_sensibly_in_both_directions() {
        let mut e = engine();
        let mut fire = None;
        for _ in 0..3 {
            fire = feed(&mut e, Some(500.0), 0.0).into_iter().next().or(fire);
        }
        let msg = fire.unwrap().message();
        assert!(msg.contains("host"), "{msg}");
        assert!(msg.contains("500.0ms"), "{msg}");

        feed(&mut e, Some(1.0), 0.0);
        let resolved = feed(&mut e, Some(1.0), 0.0).remove(0);
        assert!(
            resolved.message().contains("recovered"),
            "{}",
            resolved.message()
        );
    }

    #[tokio::test]
    async fn the_hook_receives_the_event_in_its_environment() {
        let mut path = std::env::temp_dir();
        path.push(format!("rgping-hook-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let event = AlertEvent {
            target_idx: 0,
            label: "1.1.1.1".into(),
            kind: AlertKind::Loss,
            transition: Transition::Firing,
            value: 50.0,
            threshold: 20.0,
        };
        run_hook(
            &format!(
                "printf '%s %s %s' \"$RGPING_TARGET\" \"$RGPING_KIND\" \"$RGPING_STATE\" > {}",
                path.display()
            ),
            &event,
        )
        .await;

        let body = std::fs::read_to_string(&path).unwrap();
        assert_eq!(body, "1.1.1.1 loss firing");
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn a_hanging_hook_does_not_block_forever() {
        let started = Instant::now();
        let event = AlertEvent {
            target_idx: 0,
            label: "h".into(),
            kind: AlertKind::Latency,
            transition: Transition::Firing,
            value: 1.0,
            threshold: 0.0,
        };
        tokio::time::timeout(
            Duration::from_secs(10),
            run_hook_with("sleep 120", &event, Duration::from_millis(200)),
        )
        .await
        .expect("hook must be bounded");
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
