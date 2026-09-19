use crate::stats::Summary;

#[derive(Debug, Clone)]
pub struct TargetReport {
    pub label: String,
    pub kind: &'static str,
    pub summary: Summary,
    pub last_error: Option<String>,
}

impl TargetReport {
    fn never_answered(&self) -> bool {
        self.summary.sent > 0 && self.summary.received == 0
    }
}

/// Render the ping-style statistics block printed when rgping exits.
pub fn render(reports: &[TargetReport]) -> String {
    let mut out = String::new();
    for (i, r) in reports.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let s = &r.summary;
        let (unit, verb) = if r.kind == "icmp" {
            ("packets", "received")
        } else {
            ("probes", "answered")
        };
        out.push_str(&format!("--- {} statistics ---\n", r.label));
        out.push_str(&format!(
            "{} {unit} transmitted, {} {verb}, {:.1}% loss\n",
            s.sent,
            s.received,
            s.loss_pct()
        ));
        match (s.min, s.avg, s.max, s.mdev) {
            (Some(min), Some(avg), Some(max), Some(mdev)) => out.push_str(&format!(
                "rtt min/avg/max/mdev = {min:.3}/{avg:.3}/{max:.3}/{mdev:.3} ms\n"
            )),
            _ => {
                if let Some(err) = &r.last_error {
                    out.push_str(&format!("last error: {err}\n"));
                }
            }
        }
    }
    out
}

/// Exit non-zero when a target never answered, so scripts and CI can act on it.
pub fn exit_code(reports: &[TargetReport]) -> i32 {
    if reports.iter().any(TargetReport::never_answered) {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(label: &str, sent: u64, received: u64, err: Option<&str>) -> TargetReport {
        TargetReport {
            label: label.into(),
            kind: "icmp",
            summary: Summary {
                sent,
                received,
                min: (received > 0).then_some(8.1),
                avg: (received > 0).then_some(12.4),
                max: (received > 0).then_some(40.2),
                mdev: (received > 0).then_some(3.9),
                jitter: None,
                p95: None,
            },
            last_error: err.map(str::to_string),
        }
    }

    #[test]
    fn a_healthy_target_reports_counts_and_rtt() {
        let text = render(&[report("1.1.1.1", 120, 118, None)]);
        assert!(text.contains("--- 1.1.1.1 statistics ---"), "{text}");
        assert!(
            text.contains("120 packets transmitted, 118 received, 1.7% loss"),
            "{text}"
        );
        assert!(
            text.contains("rtt min/avg/max/mdev = 8.100/12.400/40.200/3.900 ms"),
            "{text}"
        );
    }

    #[test]
    fn a_dead_target_reports_its_last_error_instead_of_rtt() {
        let text = render(&[report("foo", 5, 0, Some("Name or service not known"))]);
        assert!(
            text.contains("5 packets transmitted, 0 received, 100.0% loss"),
            "{text}"
        );
        assert!(
            text.contains("last error: Name or service not known"),
            "{text}"
        );
        assert!(!text.contains("rtt min"), "{text}");
    }

    #[test]
    fn non_icmp_targets_use_probe_wording() {
        let mut r = report("tcp://h:443", 10, 10, None);
        r.kind = "tcp";
        let text = render(&[r]);
        assert!(
            text.contains("10 probes transmitted, 10 answered"),
            "{text}"
        );
    }

    #[test]
    fn every_target_gets_a_block() {
        let text = render(&[report("a", 1, 1, None), report("b", 1, 1, None)]);
        assert_eq!(text.matches("statistics ---").count(), 2);
    }

    #[test]
    fn exit_code_flags_a_target_that_never_answered() {
        assert_eq!(exit_code(&[report("a", 10, 10, None)]), 0);
        assert_eq!(exit_code(&[report("a", 10, 1, None)]), 0);
        assert_eq!(exit_code(&[report("a", 10, 0, None)]), 1);
        assert_eq!(
            exit_code(&[report("a", 10, 10, None), report("b", 10, 0, None)]),
            1
        );
    }

    #[test]
    fn a_run_with_no_samples_is_not_a_failure() {
        assert_eq!(exit_code(&[report("a", 0, 0, None)]), 0);
        assert_eq!(render(&[]), "");
    }
}
