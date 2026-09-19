use super::process::{brief, last_line, run_timed, shell_command};
use super::{Outcome, ProbeOptions};

/// Time an arbitrary shell command, the way `gping --cmd` does.
pub struct CommandProbe {
    command: String,
}

impl CommandProbe {
    pub fn new(command: String) -> Self {
        Self { command }
    }

    pub async fn probe(&mut self, opts: &ProbeOptions) -> Outcome {
        let cmd = shell_command(&self.command);
        match run_timed(cmd, opts.timeout).await {
            Ok(out) if out.timed_out => Outcome::Timeout,
            Ok(out) if out.succeeded() => Outcome::Reply(out.elapsed.as_secs_f64() * 1000.0),
            Ok(out) => {
                let code = out
                    .status
                    .and_then(|s| s.code())
                    .map(|c| format!("exit {c}"))
                    .unwrap_or_else(|| "killed by signal".to_string());
                match last_line(&out.stderr) {
                    Some(line) => Outcome::Error(brief(&format!("{code}: {line}"), 72)),
                    None => Outcome::Error(code),
                }
            }
            Err(e) => Outcome::Error(brief(&e.to_string(), 72)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn opts(ms: u64) -> ProbeOptions {
        ProbeOptions {
            timeout: Duration::from_millis(ms),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn times_a_successful_command() {
        let mut p = CommandProbe::new("sleep 0.05".into());
        match p.probe(&opts(5000)).await {
            Outcome::Reply(ms) => assert!(ms >= 50.0, "{ms} should be at least the sleep"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_failing_command_reports_its_code_and_stderr() {
        let mut p = CommandProbe::new("echo nope >&2; exit 7".into());
        match p.probe(&opts(5000)).await {
            Outcome::Error(e) => {
                assert!(e.contains("exit 7"), "{e}");
                assert!(e.contains("nope"), "{e}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_failing_command_without_stderr_still_reports_the_code() {
        let mut p = CommandProbe::new("exit 3".into());
        assert_eq!(p.probe(&opts(5000)).await, Outcome::Error("exit 3".into()));
    }

    #[tokio::test]
    async fn an_overrunning_command_is_a_timeout_and_gets_killed() {
        let mut p = CommandProbe::new("sleep 30".into());
        let started = std::time::Instant::now();
        assert_eq!(p.probe(&opts(200)).await, Outcome::Timeout);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
