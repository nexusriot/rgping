use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// One recorded probe result kept in the rolling window.
#[derive(Debug, Clone, Copy)]
pub struct Point {
    pub mono: Instant,
    pub rtt_ms: Option<f64>,
}

/// Aggregated view over a set of samples, either the rolling window or the
/// whole run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    pub sent: u64,
    pub received: u64,
    pub min: Option<f64>,
    pub avg: Option<f64>,
    pub max: Option<f64>,
    pub mdev: Option<f64>,
    pub jitter: Option<f64>,
    pub p95: Option<f64>,
}

impl Summary {
    pub fn lost(&self) -> u64 {
        self.sent.saturating_sub(self.received)
    }

    pub fn loss_pct(&self) -> f64 {
        if self.sent == 0 {
            0.0
        } else {
            self.lost() as f64 * 100.0 / self.sent as f64
        }
    }
}

/// Rolling statistics for a single target.
///
/// The rolling window backs the chart and the live footer; separate lifetime
/// counters back the on-exit summary, so a loss burst that has scrolled off the
/// chart no longer inflates the live loss figure while still being reported at
/// the end of the run.
pub struct TargetStats {
    window: Duration,
    max_points: usize,
    points: VecDeque<Point>,
    life_sent: u64,
    life_received: u64,
    life_sum: f64,
    life_sum_sq: f64,
    life_min: Option<f64>,
    life_max: Option<f64>,
    life_prev: Option<f64>,
    life_jitter_sum: f64,
    life_jitter_count: u64,
    last: Option<f64>,
    last_error: Option<String>,
}

impl TargetStats {
    pub fn new(window: Duration, max_points: usize) -> Self {
        Self {
            window,
            max_points: max_points.max(1),
            points: VecDeque::new(),
            life_sent: 0,
            life_received: 0,
            life_sum: 0.0,
            life_sum_sq: 0.0,
            life_min: None,
            life_max: None,
            life_prev: None,
            life_jitter_sum: 0.0,
            life_jitter_count: 0,
            last: None,
            last_error: None,
        }
    }

    pub fn push(&mut self, mono: Instant, rtt_ms: Option<f64>, error: Option<String>) {
        self.life_sent += 1;
        self.last = rtt_ms;
        if let Some(v) = rtt_ms {
            self.life_received += 1;
            self.life_sum += v;
            self.life_sum_sq += v * v;
            self.life_min = Some(self.life_min.map_or(v, |m: f64| m.min(v)));
            self.life_max = Some(self.life_max.map_or(v, |m: f64| m.max(v)));
            if let Some(p) = self.life_prev {
                self.life_jitter_sum += (v - p).abs();
                self.life_jitter_count += 1;
            }
            self.life_prev = Some(v);
            self.last_error = None;
        } else if error.is_some() {
            self.last_error = error;
        }
        self.points.push_back(Point { mono, rtt_ms });
        while self.points.len() > self.max_points {
            self.points.pop_front();
        }
    }

    /// Drop points that have aged out of the window. Callers skip this while
    /// the view is paused so the frozen chart keeps its data.
    pub fn trim(&mut self, now: Instant) {
        while let Some(front) = self.points.front() {
            if now.saturating_duration_since(front.mono) > self.window {
                self.points.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn points(&self) -> &VecDeque<Point> {
        &self.points
    }

    pub fn last(&self) -> Option<f64> {
        self.last
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    /// True once the target has answered at least once during the whole run.
    pub fn ever_replied(&self) -> bool {
        self.life_received > 0
    }

    pub fn window_summary(&self) -> Summary {
        summarize(self.points.iter().map(|p| p.rtt_ms))
    }

    pub fn lifetime_summary(&self) -> Summary {
        let received = self.life_received;
        let (avg, mdev) = if received > 0 {
            let n = received as f64;
            let mean = self.life_sum / n;
            let var = (self.life_sum_sq / n) - (mean * mean);
            (Some(mean), Some(var.max(0.0).sqrt()))
        } else {
            (None, None)
        };
        Summary {
            sent: self.life_sent,
            received,
            min: self.life_min,
            avg,
            max: self.life_max,
            mdev,
            jitter: (self.life_jitter_count > 0)
                .then(|| self.life_jitter_sum / self.life_jitter_count as f64),
            p95: self.window_summary().p95,
        }
    }

    /// Loss over the rolling window, which is what the live footer shows.
    pub fn window_loss_pct(&self) -> f64 {
        self.window_summary().loss_pct()
    }

    pub fn lifetime_loss_pct(&self) -> f64 {
        self.lifetime_summary().loss_pct()
    }

    /// Loss over the last `n` samples, used by the alert engine so a short
    /// outage is noticed without waiting for the whole window to degrade.
    pub fn recent_loss_pct(&self, n: usize) -> f64 {
        let n = n.min(self.points.len());
        if n == 0 {
            return 0.0;
        }
        let lost = self
            .points
            .iter()
            .rev()
            .take(n)
            .filter(|p| p.rtt_ms.is_none())
            .count();
        lost as f64 * 100.0 / n as f64
    }

    pub fn reset(&mut self) {
        self.points.clear();
        self.life_sent = 0;
        self.life_received = 0;
        self.life_sum = 0.0;
        self.life_sum_sq = 0.0;
        self.life_min = None;
        self.life_max = None;
        self.life_prev = None;
        self.life_jitter_sum = 0.0;
        self.life_jitter_count = 0;
        self.last = None;
        self.last_error = None;
    }
}

/// Aggregate an iterator of optional RTTs; `None` entries count as loss.
pub fn summarize(samples: impl Iterator<Item = Option<f64>>) -> Summary {
    let mut out = Summary::default();
    let mut sum = 0.0;
    let mut sum_sq = 0.0;
    let mut prev: Option<f64> = None;
    let mut jitter_sum = 0.0;
    let mut jitter_count = 0u64;
    let mut values: Vec<f64> = Vec::new();

    for s in samples {
        out.sent += 1;
        let Some(v) = s else {
            continue;
        };
        out.received += 1;
        sum += v;
        sum_sq += v * v;
        out.min = Some(out.min.map_or(v, |m: f64| m.min(v)));
        out.max = Some(out.max.map_or(v, |m: f64| m.max(v)));
        if let Some(p) = prev {
            jitter_sum += (v - p).abs();
            jitter_count += 1;
        }
        prev = Some(v);
        values.push(v);
    }

    if out.received > 0 {
        let n = out.received as f64;
        let mean = sum / n;
        out.avg = Some(mean);
        out.mdev = Some(((sum_sq / n) - (mean * mean)).max(0.0).sqrt());
        out.p95 = Some(percentile(&mut values, 0.95));
    }
    if jitter_count > 0 {
        out.jitter = Some(jitter_sum / jitter_count as f64);
    }
    out
}

/// Nearest-rank percentile over an unsorted slice; sorts in place.
pub fn percentile(values: &mut [f64], q: f64) -> f64 {
    debug_assert!(!values.is_empty());
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let idx = ((q * (values.len() as f64 - 1.0)).round() as usize).min(values.len() - 1);
    values[idx]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: Option<f64>, b: f64) {
        let a = a.expect("value");
        assert!((a - b).abs() < 1e-6, "{a} != {b}");
    }

    #[test]
    fn summarize_counts_loss_and_ignores_it_in_averages() {
        let s = summarize([Some(10.0), None, Some(20.0), None].into_iter());
        assert_eq!(s.sent, 4);
        assert_eq!(s.received, 2);
        assert_eq!(s.lost(), 2);
        approx(s.avg, 15.0);
        approx(s.min, 10.0);
        approx(s.max, 20.0);
        assert!((s.loss_pct() - 50.0).abs() < 1e-9);
    }

    #[test]
    fn summarize_of_nothing_is_empty_not_zero() {
        let s = summarize(std::iter::empty());
        assert_eq!(s, Summary::default());
        assert!(s.avg.is_none());
        assert_eq!(s.loss_pct(), 0.0);
    }

    #[test]
    fn all_lost_reports_full_loss_without_stats() {
        let s = summarize([None, None].into_iter());
        assert_eq!(s.loss_pct(), 100.0);
        assert!(s.avg.is_none() && s.min.is_none() && s.p95.is_none());
    }

    #[test]
    fn jitter_is_mean_absolute_delta_between_replies() {
        let s = summarize([Some(10.0), Some(14.0), Some(11.0)].into_iter());
        approx(s.jitter, (4.0 + 3.0) / 2.0);
    }

    #[test]
    fn jitter_bridges_across_a_lost_sample() {
        let s = summarize([Some(10.0), None, Some(14.0)].into_iter());
        approx(s.jitter, 4.0);
    }

    #[test]
    fn mdev_matches_population_standard_deviation() {
        let s = summarize([Some(10.0), Some(20.0)].into_iter());
        approx(s.mdev, 5.0);
    }

    #[test]
    fn percentile_picks_nearest_rank() {
        let mut v = vec![1.0, 2.0, 3.0, 4.0, 5.0];
        assert_eq!(percentile(&mut v, 0.95), 5.0);
        assert_eq!(percentile(&mut v, 0.0), 1.0);
        assert_eq!(percentile(&mut v, 0.5), 3.0);
    }

    #[test]
    fn percentile_of_single_value() {
        let mut v = vec![7.0];
        assert_eq!(percentile(&mut v, 0.95), 7.0);
    }

    #[test]
    fn window_trims_by_age_but_lifetime_counters_persist() {
        let mut st = TargetStats::new(Duration::from_secs(10), 1000);
        let t0 = Instant::now();
        st.push(t0, None, Some("timeout".into()));
        st.push(t0 + Duration::from_secs(1), Some(10.0), None);
        st.push(t0 + Duration::from_secs(20), Some(12.0), None);
        st.trim(t0 + Duration::from_secs(20));

        assert_eq!(st.points().len(), 1, "only the fresh point stays");
        assert_eq!(st.window_loss_pct(), 0.0, "the old loss left the window");

        let life = st.lifetime_summary();
        assert_eq!(life.sent, 3);
        assert_eq!(life.received, 2);
        assert!((life.loss_pct() - 100.0 / 3.0).abs() < 1e-9);
        approx(life.min, 10.0);
        approx(life.max, 12.0);
    }

    #[test]
    fn window_is_capped_by_max_points() {
        let mut st = TargetStats::new(Duration::from_secs(3600), 3);
        let t0 = Instant::now();
        for i in 0..10 {
            st.push(t0 + Duration::from_millis(i), Some(i as f64), None);
        }
        assert_eq!(st.points().len(), 3);
        approx(st.window_summary().min, 7.0);
        assert_eq!(st.lifetime_summary().sent, 10);
    }

    #[test]
    fn last_error_is_cleared_by_a_successful_reply() {
        let mut st = TargetStats::new(Duration::from_secs(10), 10);
        let t0 = Instant::now();
        st.push(t0, None, Some("Network is unreachable".into()));
        assert_eq!(st.last_error(), Some("Network is unreachable"));
        st.push(t0, Some(1.0), None);
        assert_eq!(st.last_error(), None);
    }

    #[test]
    fn recent_loss_looks_only_at_the_tail() {
        let mut st = TargetStats::new(Duration::from_secs(3600), 100);
        let t0 = Instant::now();
        for _ in 0..10 {
            st.push(t0, Some(5.0), None);
        }
        for _ in 0..3 {
            st.push(t0, None, None);
        }
        assert_eq!(st.recent_loss_pct(3), 100.0);
        assert!((st.recent_loss_pct(13) - 300.0 / 13.0).abs() < 1e-9);
        assert_eq!(st.recent_loss_pct(0), 0.0);
    }

    #[test]
    fn ever_replied_tracks_the_whole_run_not_the_window() {
        let mut st = TargetStats::new(Duration::from_secs(1), 100);
        let t0 = Instant::now();
        assert!(!st.ever_replied());
        st.push(t0, Some(1.0), None);
        st.push(t0 + Duration::from_secs(30), None, None);
        st.trim(t0 + Duration::from_secs(30));
        assert!(st.points().len() == 1 && st.ever_replied());
    }

    #[test]
    fn reset_clears_window_and_lifetime() {
        let mut st = TargetStats::new(Duration::from_secs(10), 10);
        st.push(Instant::now(), Some(5.0), None);
        st.reset();
        assert!(st.is_empty());
        assert_eq!(st.lifetime_summary(), Summary::default());
        assert!(!st.ever_replied());
    }
}
