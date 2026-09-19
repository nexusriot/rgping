use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// How long output may keep arriving after the child itself has exited.
const DRAIN_GRACE: Duration = Duration::from_secs(2);
/// After a kill there is nothing useful left to read, so wait only briefly.
const KILLED_DRAIN_GRACE: Duration = Duration::from_millis(100);

#[derive(Debug)]
pub struct ChildOutput {
    pub status: Option<ExitStatus>,
    pub stdout: String,
    pub stderr: String,
    pub elapsed: Duration,
    pub timed_out: bool,
}

impl ChildOutput {
    pub fn succeeded(&self) -> bool {
        self.status.map(|s| s.success()).unwrap_or(false)
    }
}

/// Build a command with a predictable, parseable environment.
///
/// `LC_ALL=C` matters because NLS-enabled builds of `ping` translate their
/// output, and `kill_on_drop` keeps a cancelled probe from leaking children.
pub fn base_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env("LC_ALL", "C")
        .env("LANG", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

/// Wrap a command string in the platform shell so operators can use pipes.
pub fn shell_command(command: &str) -> Command {
    if cfg!(windows) {
        let mut cmd = base_command("cmd");
        cmd.arg("/C").arg(command);
        cmd
    } else {
        let mut cmd = base_command("sh");
        cmd.arg("-c").arg(command);
        cmd
    }
}

/// Run a child to completion, killing it if it outlives `timeout`.
///
/// Output is drained concurrently with the wait so a chatty child cannot
/// deadlock on a full pipe.
pub async fn run_timed(mut cmd: Command, timeout: Duration) -> Result<ChildOutput> {
    let started = Instant::now();
    let mut child = cmd.spawn().context("failed to spawn child process")?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let mut drain = tokio::spawn(async move {
        let mut out = String::new();
        let mut err = String::new();
        if let Some(p) = stdout_pipe.as_mut() {
            let mut buf = Vec::new();
            let _ = p.read_to_end(&mut buf).await;
            out = String::from_utf8_lossy(&buf).into_owned();
        }
        if let Some(p) = stderr_pipe.as_mut() {
            let mut buf = Vec::new();
            let _ = p.read_to_end(&mut buf).await;
            err = String::from_utf8_lossy(&buf).into_owned();
        }
        (out, err)
    });

    let (status, timed_out) = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => (
            Some(status.context("failed to wait for child process")?),
            false,
        ),
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            (None, true)
        }
    };

    // The child is gone, but a grandchild it spawned may still hold the pipes;
    // waiting for EOF unconditionally would hand it control of our deadline.
    let grace = if timed_out {
        KILLED_DRAIN_GRACE
    } else {
        DRAIN_GRACE
    };
    let (stdout, stderr) = match tokio::time::timeout(grace, &mut drain).await {
        Ok(joined) => joined.unwrap_or_default(),
        Err(_) => {
            drain.abort();
            (String::new(), String::new())
        }
    };
    Ok(ChildOutput {
        status,
        stdout,
        stderr,
        elapsed: started.elapsed(),
        timed_out,
    })
}

/// Last non-empty line of a stream, which is where tools put the real reason.
pub fn last_line(s: &str) -> Option<String> {
    s.lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .map(|l| l.to_string())
}

/// Trim an error message down to something that fits one footer line.
pub fn brief(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        let cut: String = flat.chars().take(max.saturating_sub(3)).collect();
        format!("{cut}...")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn captures_stdout_and_exit_status() {
        let out = run_timed(shell_command("echo hello"), Duration::from_secs(5))
            .await
            .unwrap();
        assert!(out.succeeded());
        assert_eq!(out.stdout.trim(), "hello");
        assert!(!out.timed_out);
    }

    #[tokio::test]
    async fn captures_stderr_of_a_failing_command() {
        let out = run_timed(
            shell_command("echo bad things >&2; exit 3"),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(!out.succeeded());
        assert_eq!(out.stderr.trim(), "bad things");
        assert_eq!(out.status.unwrap().code(), Some(3));
    }

    #[tokio::test]
    async fn a_hung_child_is_killed_at_the_timeout() {
        let started = Instant::now();
        let out = run_timed(shell_command("sleep 30"), Duration::from_millis(200))
            .await
            .unwrap();
        assert!(out.timed_out);
        assert!(out.status.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "should not wait for the child: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn a_chatty_child_does_not_deadlock_on_a_full_pipe() {
        let out = run_timed(
            shell_command("head -c 400000 /dev/zero | tr '\\0' 'x'"),
            Duration::from_secs(20),
        )
        .await
        .unwrap();
        assert!(out.succeeded());
        assert_eq!(out.stdout.len(), 400_000);
    }

    #[tokio::test]
    async fn locale_is_forced_to_c_for_parseable_output() {
        let out = run_timed(shell_command("echo $LC_ALL"), Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(out.stdout.trim(), "C");
    }

    #[tokio::test]
    async fn a_missing_program_is_an_error_not_a_panic() {
        let cmd = base_command("rgping-no-such-program-xyzzy");
        assert!(run_timed(cmd, Duration::from_secs(5)).await.is_err());
    }

    #[test]
    fn last_line_skips_trailing_blanks() {
        assert_eq!(last_line("a\nb\n\n").as_deref(), Some("b"));
        assert_eq!(last_line("   \n"), None);
        assert_eq!(last_line(""), None);
    }

    #[test]
    fn brief_collapses_whitespace_and_truncates() {
        assert_eq!(brief("a   b\nc", 40), "a b c");
        assert_eq!(brief("abcdefghij", 7), "abcd...");
        assert!(brief("abcdefghij", 7).chars().count() <= 7);
        assert_eq!(brief("abc", 3), "abc");
    }
}
