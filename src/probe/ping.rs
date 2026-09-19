use anyhow::{bail, Result};

use super::process::{base_command, brief, last_line, run_timed, ChildOutput};
use super::{Family, Outcome, ProbeOptions};

/// The `ping` dialects rgping knows how to drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    /// Linux iputils: `-W` is a fractional-second reply wait, `-t` is the TTL.
    Iputils,
    /// macOS and the BSDs: `-W` is in milliseconds and the TTL flag is `-m`.
    Bsd,
    /// Windows: `-n` is the count and `-w` the per-reply wait in milliseconds.
    Windows,
}

impl Flavor {
    pub fn host() -> Self {
        if cfg!(target_os = "linux") || cfg!(target_os = "android") {
            Flavor::Iputils
        } else if cfg!(windows) {
            Flavor::Windows
        } else {
            Flavor::Bsd
        }
    }
}

pub fn program(flavor: Flavor, family: Family) -> &'static str {
    match (flavor, family) {
        (Flavor::Bsd, Family::V6) => "ping6",
        _ => "ping",
    }
}

/// Build the argument list for one single-shot ping.
pub fn build_args(flavor: Flavor, host: &str, opts: &ProbeOptions) -> Result<Vec<String>> {
    let mut args: Vec<String> = Vec::new();
    let secs = opts.timeout.as_secs_f64().max(0.001);
    let millis = (opts.timeout.as_millis() as u64).max(1);

    match flavor {
        Flavor::Iputils => {
            args.extend(["-n".into(), "-c".into(), "1".into()]);
            args.push("-W".into());
            args.push(format!("{secs:.3}"));
            match opts.family {
                Family::V4 => args.push("-4".into()),
                Family::V6 => args.push("-6".into()),
                Family::Auto => {}
            }
            if let Some(size) = opts.payload_size {
                args.push("-s".into());
                args.push(size.to_string());
            }
            if let Some(ttl) = opts.ttl {
                args.push("-t".into());
                args.push(ttl.to_string());
            }
            if let Some(iface) = &opts.interface {
                args.push("-I".into());
                args.push(iface.clone());
            }
        }
        Flavor::Bsd => {
            args.extend(["-n".into(), "-c".into(), "1".into()]);
            args.push("-W".into());
            args.push(millis.to_string());
            if let Some(size) = opts.payload_size {
                args.push("-s".into());
                args.push(size.to_string());
            }
            if let Some(ttl) = opts.ttl {
                args.push("-m".into());
                args.push(ttl.to_string());
            }
            if let Some(iface) = &opts.interface {
                if !cfg!(target_os = "macos") {
                    bail!("--interface is not supported by this platform's ping");
                }
                args.push("-b".into());
                args.push(iface.clone());
            }
        }
        Flavor::Windows => {
            args.extend(["-n".into(), "1".into()]);
            args.push("-w".into());
            args.push(millis.to_string());
            match opts.family {
                Family::V4 => args.push("-4".into()),
                Family::V6 => args.push("-6".into()),
                Family::Auto => {}
            }
            if let Some(size) = opts.payload_size {
                args.push("-l".into());
                args.push(size.to_string());
            }
            if let Some(ttl) = opts.ttl {
                args.push("-i".into());
                args.push(ttl.to_string());
            }
            if opts.interface.is_some() {
                bail!("--interface is not supported by Windows ping");
            }
        }
    }

    args.push(host.to_string());
    Ok(args)
}

/// Pull the round-trip time out of a reply line.
///
/// Covers `time=1.23 ms` (iputils/BSD), `time=12ms` and `time<1ms` (Windows).
pub fn parse_rtt(stdout: &str) -> Option<f64> {
    stdout.lines().find_map(parse_rtt_line)
}

fn parse_rtt_line(line: &str) -> Option<f64> {
    let start = match line.find("time=") {
        Some(i) => i + 5,
        None => line.find("time<")? + 5,
    };
    let digits: String = line[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let value: f64 = digits.parse().ok()?;
    value.is_finite().then_some(value)
}

/// Decide what a finished `ping` run means.
///
/// Exit status is deliberately not the signal: iputils exits 0 on a 100% loss
/// run for an unroutable IPv6 address, and Windows exits 0 for "Destination
/// host unreachable".
pub fn classify(out: &ChildOutput) -> Outcome {
    if let Some(ms) = parse_rtt(&out.stdout) {
        return Outcome::Reply(ms);
    }
    if out.timed_out {
        return Outcome::Timeout;
    }
    match error_text(out) {
        Some(text) => Outcome::Error(brief(&text, 72)),
        None => Outcome::Timeout,
    }
}

fn error_text(out: &ChildOutput) -> Option<String> {
    let from_stderr = last_line(&out.stderr);
    let raw = match from_stderr {
        Some(line) => line,
        None => out
            .stdout
            .lines()
            .map(str::trim)
            .find(|l| {
                let lower = l.to_ascii_lowercase();
                lower.contains("unreachable")
                    || lower.contains("not known")
                    || lower.contains("failure")
                    || lower.contains("could not find host")
            })?
            .to_string(),
    };
    let cleaned = raw
        .trim_start_matches("ping6: ")
        .trim_start_matches("ping: ")
        .trim()
        .to_string();
    (!cleaned.is_empty()).then_some(cleaned)
}

pub struct SystemPing {
    host: String,
}

impl SystemPing {
    pub fn new(host: String) -> Self {
        Self { host }
    }

    pub async fn probe(&mut self, opts: &ProbeOptions) -> Outcome {
        let flavor = Flavor::host();
        let args = match build_args(flavor, &self.host, opts) {
            Ok(args) => args,
            Err(e) => return Outcome::Error(e.to_string()),
        };
        let mut cmd = base_command(program(flavor, opts.family));
        cmd.args(&args);

        match run_timed(cmd, opts.timeout + std::time::Duration::from_millis(300)).await {
            Ok(out) => classify(&out),
            Err(e) => Outcome::Error(brief(&e.to_string(), 72)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const IPUTILS_REPLY: &str = "PING 127.0.0.1 (127.0.0.1) 56(84) bytes of data.\n\
64 bytes from 127.0.0.1: icmp_seq=1 ttl=64 time=0.051 ms\n\
\n--- 127.0.0.1 ping statistics ---\n\
1 packets transmitted, 1 received, 0% packet loss, time 0ms\n\
rtt min/avg/max/mdev = 0.051/0.051/0.051/0.000 ms\n";

    const IPUTILS_LOSS: &str = "PING 192.0.2.1 (192.0.2.1) 56(84) bytes of data.\n\
\n--- 192.0.2.1 ping statistics ---\n\
1 packets transmitted, 0 received, 100% packet loss, time 0ms\n";

    fn out(stdout: &str, stderr: &str, timed_out: bool) -> ChildOutput {
        ChildOutput {
            status: None,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
            elapsed: Duration::from_millis(1),
            timed_out,
        }
    }

    fn opts() -> ProbeOptions {
        ProbeOptions {
            timeout: Duration::from_millis(1500),
            ..Default::default()
        }
    }

    #[test]
    fn parses_a_real_iputils_reply() {
        assert_eq!(parse_rtt(IPUTILS_REPLY), Some(0.051));
    }

    #[test]
    fn a_real_loss_run_has_no_rtt_despite_the_word_time() {
        assert_eq!(parse_rtt(IPUTILS_LOSS), None);
    }

    #[test]
    fn parses_bsd_and_windows_reply_shapes() {
        assert_eq!(
            parse_rtt("64 bytes from 1.1.1.1: icmp_seq=0 ttl=59 time=12.345 ms"),
            Some(12.345)
        );
        assert_eq!(
            parse_rtt("Reply from 1.1.1.1: bytes=32 time=12ms TTL=59"),
            Some(12.0)
        );
        assert_eq!(
            parse_rtt("Reply from 192.168.1.1: bytes=32 time<1ms TTL=64"),
            Some(1.0),
            "sub-millisecond replies report the stated upper bound"
        );
    }

    #[test]
    fn garbage_after_time_is_not_a_reply() {
        assert_eq!(parse_rtt("time="), None);
        assert_eq!(parse_rtt("time=..."), None);
        assert_eq!(parse_rtt("no timing here"), None);
    }

    #[test]
    fn classify_reports_a_reply() {
        assert_eq!(
            classify(&out(IPUTILS_REPLY, "", false)),
            Outcome::Reply(0.051)
        );
    }

    #[test]
    fn classify_reports_plain_loss_as_a_timeout() {
        assert_eq!(classify(&out(IPUTILS_LOSS, "", false)), Outcome::Timeout);
    }

    #[test]
    fn classify_surfaces_a_dns_failure_instead_of_calling_it_loss() {
        let o = out(
            "",
            "ping: no-such.invalid: Name or service not known\n",
            false,
        );
        assert_eq!(
            classify(&o),
            Outcome::Error("no-such.invalid: Name or service not known".into()),
            "a typo'd host must not look like packet loss"
        );
    }

    #[test]
    fn classify_surfaces_an_unreachable_network() {
        let o = out("", "ping: connect: Network is unreachable\n", false);
        assert_eq!(
            classify(&o),
            Outcome::Error("connect: Network is unreachable".into())
        );
    }

    #[test]
    fn classify_finds_windows_style_errors_on_stdout() {
        let o = out(
            "Reply from 10.0.0.1: Destination host unreachable.\n",
            "",
            false,
        );
        match classify(&o) {
            Outcome::Error(e) => assert!(e.contains("unreachable"), "{e}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_killed_child_is_a_timeout_not_an_error() {
        assert_eq!(classify(&out("", "", true)), Outcome::Timeout);
    }

    #[test]
    fn a_reply_wins_even_if_the_child_was_killed_afterwards() {
        assert_eq!(
            classify(&out(IPUTILS_REPLY, "", true)),
            Outcome::Reply(0.051)
        );
    }

    #[test]
    fn iputils_args_use_fractional_seconds_and_end_with_the_host() {
        let args = build_args(Flavor::Iputils, "example.com", &opts()).unwrap();
        assert_eq!(args.last().unwrap(), "example.com");
        let w = args.iter().position(|a| a == "-W").unwrap();
        assert_eq!(args[w + 1], "1.500");
    }

    #[test]
    fn bsd_args_use_milliseconds_and_m_for_ttl() {
        let o = ProbeOptions {
            ttl: Some(5),
            ..opts()
        };
        let args = build_args(Flavor::Bsd, "example.com", &o).unwrap();
        let w = args.iter().position(|a| a == "-W").unwrap();
        assert_eq!(args[w + 1], "1500", "BSD -W is milliseconds");
        let m = args.iter().position(|a| a == "-m").unwrap();
        assert_eq!(args[m + 1], "5", "BSD spells TTL -m, not -t");
        assert!(!args.contains(&"-t".to_string()));
    }

    #[test]
    fn iputils_spells_ttl_t() {
        let o = ProbeOptions {
            ttl: Some(5),
            ..opts()
        };
        let args = build_args(Flavor::Iputils, "h", &o).unwrap();
        let t = args.iter().position(|a| a == "-t").unwrap();
        assert_eq!(args[t + 1], "5");
    }

    #[test]
    fn windows_args_use_n_for_count_and_w_for_wait() {
        let args = build_args(Flavor::Windows, "example.com", &opts()).unwrap();
        let n = args.iter().position(|a| a == "-n").unwrap();
        assert_eq!(args[n + 1], "1", "on Windows -n is the count");
        let w = args.iter().position(|a| a == "-w").unwrap();
        assert_eq!(args[w + 1], "1500");
    }

    #[test]
    fn family_selects_flags_or_the_ping6_binary() {
        let o = ProbeOptions {
            family: Family::V6,
            ..opts()
        };
        assert!(build_args(Flavor::Iputils, "h", &o)
            .unwrap()
            .contains(&"-6".to_string()));
        assert_eq!(program(Flavor::Bsd, Family::V6), "ping6");
        assert_eq!(program(Flavor::Bsd, Family::V4), "ping");
        assert_eq!(program(Flavor::Iputils, Family::V6), "ping");
    }

    #[test]
    fn payload_size_flag_differs_between_windows_and_unix() {
        let o = ProbeOptions {
            payload_size: Some(1000),
            ..opts()
        };
        assert!(build_args(Flavor::Iputils, "h", &o)
            .unwrap()
            .contains(&"-s".to_string()));
        assert!(build_args(Flavor::Windows, "h", &o)
            .unwrap()
            .contains(&"-l".to_string()));
    }

    #[test]
    fn unsupported_interface_is_a_clear_error_not_a_silent_drop() {
        let o = ProbeOptions {
            interface: Some("eth0".into()),
            ..opts()
        };
        let err = build_args(Flavor::Windows, "h", &o)
            .unwrap_err()
            .to_string();
        assert!(err.contains("--interface"), "{err}");
        assert!(build_args(Flavor::Iputils, "h", &o)
            .unwrap()
            .contains(&"-I".to_string()));
    }

    #[tokio::test]
    async fn probes_loopback_for_real() {
        if Flavor::host() != Flavor::Iputils {
            return;
        }
        let mut p = SystemPing::new("127.0.0.1".to_string());
        match p.probe(&opts()).await {
            Outcome::Reply(ms) => assert!((0.0..1000.0).contains(&ms), "{ms}"),
            other => panic!("loopback should answer: {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_unknown_host_reports_the_resolver_error() {
        if Flavor::host() != Flavor::Iputils {
            return;
        }
        let mut p = SystemPing::new("no-such-host-xyzzy.invalid".to_string());
        match p.probe(&opts()).await {
            Outcome::Error(e) => assert!(e.to_lowercase().contains("known"), "{e}"),
            other => panic!("expected a named error, got {other:?}"),
        }
    }
}
