use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Result};
use clap::{Parser, ValueEnum, ValueHint};

use crate::alert::AlertConfig;
use crate::config::FileConfig;
use crate::output::Format;
use crate::probe::{Backend, Family, ProbeOptions};
use crate::target::{expand_specs, Target};
use crate::theme::{parse_color, Theme};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BackendArg {
    /// Shell out to the system `ping` (no privileges needed).
    System,
    /// Speak ICMP directly (needs CAP_NET_RAW or a permissive ping_group_range).
    Icmp,
}

#[derive(Parser, Debug, Default)]
#[command(
    name = "rgping",
    version,
    about = "Live latency graph in your terminal",
    after_help = "TARGETS:\n  \
        host                 ICMP ping (default)\n  \
        tcp://host:443       time a TCP handshake\n  \
        https://host/path    time an HTTP request to its status line\n  \
        cmd:<command>        time an arbitrary command\n  \
        @file                read one target per line from a file\n\n\
        KEYS: space pause  r reset  l log scale  0 zero-based  a ASCII  1-9 toggle target  ? help  q quit"
)]
pub struct Args {
    /// Targets to probe concurrently.
    #[arg(value_hint = ValueHint::Hostname)]
    pub targets: Vec<String>,

    /// Time between probes, in milliseconds.
    #[arg(short = 'i', long, value_name = "MS")]
    pub interval: Option<u64>,

    /// Per-probe timeout, in milliseconds.
    #[arg(short = 't', long, value_name = "MS")]
    pub timeout: Option<u64>,

    /// Seconds of history to keep on screen.
    #[arg(short = 'W', long, value_name = "SECONDS")]
    pub window: Option<u64>,

    /// Deprecated: number of samples to keep. Use --window instead.
    #[arg(short = 'H', long, value_name = "N", hide = true)]
    pub history: Option<u64>,

    /// Stop after this many probes per target.
    #[arg(short = 'c', long, value_name = "N")]
    pub count: Option<u64>,

    /// Stop after this many seconds.
    #[arg(short = 'w', long, value_name = "SECONDS")]
    pub deadline: Option<u64>,

    /// Resolve names to IPv4 only.
    #[arg(short = '4', conflicts_with = "ipv6")]
    pub ipv4: bool,

    /// Resolve names to IPv6 only.
    #[arg(short = '6')]
    pub ipv6: bool,

    /// ICMP payload size in bytes.
    #[arg(short = 's', long, value_name = "BYTES")]
    pub size: Option<usize>,

    /// IP time-to-live for ICMP probes.
    #[arg(long, value_name = "HOPS")]
    pub ttl: Option<u32>,

    /// Bind probes to a network interface.
    #[arg(short = 'I', long, value_name = "IFACE")]
    pub interface: Option<String>,

    /// How ICMP targets are probed.
    #[arg(long, value_enum, value_name = "KIND")]
    pub backend: Option<BackendArg>,

    /// Time a command, repeatable (same as a `cmd:` target).
    #[arg(long, value_name = "COMMAND")]
    pub cmd: Vec<String>,

    /// Draw with ASCII only, for terminals that are not UTF-8.
    #[arg(long)]
    pub ascii: bool,

    /// Use a logarithmic latency axis.
    #[arg(short = 'l', long)]
    pub log_scale: bool,

    /// Start the latency axis at zero instead of fitting the data.
    #[arg(long)]
    pub zero: bool,

    /// Print samples to stdout instead of drawing a chart.
    #[arg(long)]
    pub no_tui: bool,

    /// Append every sample to a CSV or JSONL file.
    #[arg(short = 'o', long, value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub output: Option<PathBuf>,

    /// Force the log format instead of inferring it from the extension.
    #[arg(long, value_enum, value_name = "FORMAT")]
    pub output_format: Option<Format>,

    /// Alert when latency stays above this many milliseconds.
    #[arg(long, value_name = "MS")]
    pub alert_ms: Option<f64>,

    /// Alert when recent loss stays above this percentage.
    #[arg(long, value_name = "PCT")]
    pub alert_loss: Option<f64>,

    /// Consecutive bad samples before an alert fires.
    #[arg(long, value_name = "N")]
    pub alert_after: Option<u32>,

    /// Consecutive good samples before an alert resolves.
    #[arg(long, value_name = "N")]
    pub alert_clear_after: Option<u32>,

    /// Repeat a firing alert every this many seconds.
    #[arg(long, value_name = "SECONDS")]
    pub alert_repeat: Option<u64>,

    /// Command to run on every alert transition.
    #[arg(long, value_name = "COMMAND")]
    pub on_alert: Option<String>,

    /// Read settings from this file instead of the default location.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub config: Option<PathBuf>,

    /// Ignore the config file entirely.
    #[arg(long, conflicts_with = "config")]
    pub no_config: bool,
}

#[derive(Debug)]
pub struct Settings {
    pub targets: Vec<Target>,
    pub interval: Duration,
    pub window: Duration,
    pub max_points: usize,
    pub count: Option<u64>,
    pub deadline: Option<Duration>,
    pub backend: Backend,
    pub options: ProbeOptions,
    pub theme: Theme,
    pub log_scale: bool,
    pub zero_based: bool,
    pub no_tui: bool,
    pub output: Option<(PathBuf, Format)>,
    pub alerts: AlertConfig,
}

/// Merge command line over config file over built-in defaults.
pub fn resolve(args: &Args, file: &FileConfig) -> Result<Settings> {
    let interval_ms = args.interval.or(file.interval_ms).unwrap_or(1000);
    let timeout_ms = args.timeout.or(file.timeout_ms).unwrap_or(1000);
    if interval_ms == 0 {
        bail!("--interval must be greater than zero");
    }
    if timeout_ms == 0 {
        bail!("--timeout must be greater than zero");
    }
    if args.count == Some(0) {
        bail!("--count must be greater than zero");
    }
    if args.deadline == Some(0) {
        bail!("--deadline must be greater than zero");
    }

    let interval = Duration::from_millis(interval_ms);
    let window_secs = match (args.window, args.history) {
        (Some(w), _) => w,
        // The old sample-count flag is honoured by converting to a duration.
        (None, Some(h)) => (h * interval_ms).div_ceil(1000).max(1),
        (None, None) => file.window_secs.unwrap_or(120),
    };
    if window_secs == 0 {
        bail!("--window must be greater than zero");
    }
    let window = Duration::from_secs(window_secs);

    let mut specs = args.targets.clone();
    specs.extend(args.cmd.iter().map(|c| format!("cmd:{c}")));
    if specs.is_empty() {
        bail!("no targets given; try `rgping example.com` or `rgping --help`");
    }
    let targets = expand_specs(&specs)?;

    let family = if args.ipv4 {
        Family::V4
    } else if args.ipv6 {
        Family::V6
    } else {
        Family::Auto
    };

    let mut theme = Theme {
        good_ms: file.theme.good_ms.unwrap_or(50.0),
        warn_ms: file.theme.warn_ms.unwrap_or(150.0),
        ascii: args.ascii || file.ascii.unwrap_or(false),
        ..Theme::default()
    };
    if let Some(names) = &file.theme.palette {
        let mut palette = Vec::with_capacity(names.len());
        for name in names {
            palette.push(parse_color(name)?);
        }
        if !palette.is_empty() {
            theme.palette = palette;
        }
    }
    if theme.warn_ms < theme.good_ms {
        bail!("theme.warn_ms must not be below theme.good_ms");
    }

    let alerts = AlertConfig {
        latency_ms: args.alert_ms.or(file.alerts.latency_ms),
        loss_pct: args.alert_loss.or(file.alerts.loss_pct),
        loss_samples: file.alerts.loss_samples.unwrap_or(10).max(1),
        trigger_after: args
            .alert_after
            .or(file.alerts.trigger_after)
            .unwrap_or(3)
            .max(1),
        clear_after: args
            .alert_clear_after
            .or(file.alerts.clear_after)
            .unwrap_or(3)
            .max(1),
        repeat: args
            .alert_repeat
            .or(file.alerts.repeat_secs)
            .map(Duration::from_secs),
        command: args
            .on_alert
            .clone()
            .or_else(|| file.alerts.command.clone()),
    };
    if alerts.command.is_some() && !alerts.is_active() {
        bail!("--on-alert needs --alert-ms and/or --alert-loss to trigger it");
    }

    let output = args.output.clone().map(|path| {
        let format = args
            .output_format
            .unwrap_or_else(|| Format::from_path(&path));
        (path, format)
    });

    let per_window = (window.as_secs_f64() / interval.as_secs_f64()).ceil() as usize;
    let max_points = per_window.saturating_mul(2).clamp(256, 200_000);

    Ok(Settings {
        targets,
        interval,
        window,
        max_points,
        count: args.count,
        deadline: args.deadline.map(Duration::from_secs),
        backend: match args.backend {
            Some(BackendArg::Icmp) => Backend::Icmp,
            _ => Backend::SystemPing,
        },
        options: ProbeOptions {
            timeout: Duration::from_millis(timeout_ms),
            family,
            payload_size: args.size,
            ttl: args.ttl,
            interface: args.interface.clone(),
        },
        theme,
        log_scale: args.log_scale || file.log_scale.unwrap_or(false),
        zero_based: args.zero || file.zero_based.unwrap_or(false),
        no_tui: args.no_tui,
        output,
        alerts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AlertsConfig, ThemeConfig};
    use clap::CommandFactory;

    fn args(argv: &[&str]) -> Args {
        let mut full = vec!["rgping"];
        full.extend_from_slice(argv);
        Args::parse_from(full)
    }

    fn settings(argv: &[&str]) -> Settings {
        resolve(&args(argv), &FileConfig::default()).unwrap()
    }

    #[test]
    fn the_cli_definition_is_internally_consistent() {
        Args::command().debug_assert();
    }

    #[test]
    fn defaults_match_the_documented_behaviour() {
        let s = settings(&["example.com"]);
        assert_eq!(s.interval, Duration::from_millis(1000));
        assert_eq!(s.options.timeout, Duration::from_millis(1000));
        assert_eq!(s.window, Duration::from_secs(120));
        assert_eq!(s.backend, Backend::SystemPing);
        assert_eq!(s.options.family, Family::Auto);
        assert!(!s.no_tui && !s.log_scale && !s.theme.ascii);
        assert!(s.output.is_none() && !s.alerts.is_active());
    }

    #[test]
    fn the_command_line_beats_the_config_file() {
        let file = FileConfig {
            interval_ms: Some(5000),
            window_secs: Some(30),
            ..Default::default()
        };
        let s = resolve(&args(&["h", "-i", "250"]), &file).unwrap();
        assert_eq!(s.interval, Duration::from_millis(250));
        assert_eq!(
            s.window,
            Duration::from_secs(30),
            "unset flags fall back to the file"
        );
    }

    #[test]
    fn the_config_file_beats_the_built_in_defaults() {
        let file = FileConfig {
            timeout_ms: Some(333),
            ascii: Some(true),
            log_scale: Some(true),
            ..Default::default()
        };
        let s = resolve(&args(&["h"]), &file).unwrap();
        assert_eq!(s.options.timeout, Duration::from_millis(333));
        assert!(s.theme.ascii && s.log_scale);
    }

    #[test]
    fn the_deprecated_history_flag_becomes_a_time_window() {
        let s = settings(&["h", "-i", "500", "-H", "120"]);
        assert_eq!(s.window, Duration::from_secs(60), "120 samples at 500ms");
    }

    #[test]
    fn window_wins_over_history_when_both_are_given() {
        let s = settings(&["h", "-H", "999", "-W", "42"]);
        assert_eq!(s.window, Duration::from_secs(42));
    }

    #[test]
    fn address_family_flags_are_mutually_exclusive() {
        assert_eq!(settings(&["h", "-4"]).options.family, Family::V4);
        assert_eq!(settings(&["h", "-6"]).options.family, Family::V6);
        assert!(Args::try_parse_from(["rgping", "h", "-4", "-6"]).is_err());
    }

    #[test]
    fn cmd_flags_and_target_specs_both_produce_targets() {
        let s = settings(&["1.1.1.1", "tcp://h:443", "--cmd", "sleep 1"]);
        assert_eq!(s.targets.len(), 3);
        assert_eq!(s.targets[0].kind_name(), "icmp");
        assert_eq!(s.targets[1].kind_name(), "tcp");
        assert_eq!(s.targets[2].kind_name(), "cmd");
    }

    #[test]
    fn no_targets_at_all_is_a_clear_error() {
        let err = resolve(&args(&[]), &FileConfig::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("no targets"), "{err}");
    }

    #[test]
    fn zero_valued_timings_are_rejected() {
        for argv in [
            vec!["h", "-i", "0"],
            vec!["h", "-t", "0"],
            vec!["h", "-c", "0"],
            vec!["h", "-w", "0"],
            vec!["h", "-W", "0"],
        ] {
            assert!(
                resolve(&args(&argv), &FileConfig::default()).is_err(),
                "{argv:?} should be rejected"
            );
        }
    }

    #[test]
    fn output_format_is_inferred_but_can_be_forced() {
        let s = settings(&["h", "-o", "/tmp/x.jsonl"]);
        assert_eq!(s.output.unwrap().1, Format::Jsonl);
        let s = settings(&["h", "-o", "/tmp/x.jsonl", "--output-format", "csv"]);
        assert_eq!(s.output.unwrap().1, Format::Csv);
        let s = settings(&["h", "-o", "/tmp/x.log"]);
        assert_eq!(s.output.unwrap().1, Format::Csv);
    }

    #[test]
    fn alert_settings_merge_from_both_sources() {
        let file = FileConfig {
            alerts: AlertsConfig {
                loss_pct: Some(5.0),
                trigger_after: Some(7),
                command: Some("file-hook".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let s = resolve(
            &args(&["h", "--alert-ms", "200", "--on-alert", "cli-hook"]),
            &file,
        )
        .unwrap();
        assert_eq!(s.alerts.latency_ms, Some(200.0));
        assert_eq!(s.alerts.loss_pct, Some(5.0));
        assert_eq!(s.alerts.trigger_after, 7);
        assert_eq!(s.alerts.command.as_deref(), Some("cli-hook"));
        assert!(s.alerts.is_active());
    }

    #[test]
    fn a_hook_without_a_threshold_is_refused() {
        let err = resolve(&args(&["h", "--on-alert", "true"]), &FileConfig::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("--alert-ms"), "{err}");
    }

    #[test]
    fn palette_and_thresholds_come_from_the_config() {
        let file = FileConfig {
            theme: ThemeConfig {
                good_ms: Some(5.0),
                warn_ms: Some(25.0),
                palette: Some(vec!["red".into(), "#00ff00".into()]),
            },
            ..Default::default()
        };
        let s = resolve(&args(&["h"]), &file).unwrap();
        assert_eq!(s.theme.good_ms, 5.0);
        assert_eq!(s.theme.palette.len(), 2);
    }

    #[test]
    fn an_unknown_colour_or_inverted_thresholds_are_rejected() {
        let bad_colour = FileConfig {
            theme: ThemeConfig {
                palette: Some(vec!["ultraviolet".into()]),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(resolve(&args(&["h"]), &bad_colour).is_err());

        let inverted = FileConfig {
            theme: ThemeConfig {
                good_ms: Some(100.0),
                warn_ms: Some(10.0),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(resolve(&args(&["h"]), &inverted).is_err());
    }

    #[test]
    fn the_ring_buffer_is_sized_from_window_and_interval() {
        let s = settings(&["h", "-i", "100", "-W", "600"]);
        assert!(s.max_points >= 6000, "{}", s.max_points);
        let s = settings(&["h", "-i", "10000", "-W", "10"]);
        assert!(s.max_points >= 256, "a slow probe still keeps a floor");
    }

    #[test]
    fn probe_options_carry_the_passthrough_flags() {
        let s = settings(&["h", "-s", "1000", "--ttl", "5", "-I", "eth0"]);
        assert_eq!(s.options.payload_size, Some(1000));
        assert_eq!(s.options.ttl, Some(5));
        assert_eq!(s.options.interface.as_deref(), Some("eth0"));
    }

    #[test]
    fn the_icmp_backend_is_opt_in() {
        assert_eq!(settings(&["h"]).backend, Backend::SystemPing);
        assert_eq!(settings(&["h", "--backend", "icmp"]).backend, Backend::Icmp);
        assert_eq!(
            settings(&["h", "--backend", "system"]).backend,
            Backend::SystemPing
        );
    }
}
