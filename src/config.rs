use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

/// `~/.config/rgping/config.toml` supplies defaults; the CLI overrides them.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    pub interval_ms: Option<u64>,
    pub timeout_ms: Option<u64>,
    pub window_secs: Option<u64>,
    pub ascii: Option<bool>,
    pub log_scale: Option<bool>,
    pub zero_based: Option<bool>,
    #[serde(default)]
    pub theme: ThemeConfig,
    #[serde(default)]
    pub alerts: AlertsConfig,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ThemeConfig {
    pub good_ms: Option<f64>,
    pub warn_ms: Option<f64>,
    pub palette: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AlertsConfig {
    pub latency_ms: Option<f64>,
    pub loss_pct: Option<f64>,
    pub loss_samples: Option<usize>,
    pub trigger_after: Option<u32>,
    pub clear_after: Option<u32>,
    pub repeat_secs: Option<u64>,
    pub command: Option<String>,
}

/// Where the config lives when `--config` is not given.
pub fn default_path() -> Option<PathBuf> {
    let base = if let Ok(dir) = std::env::var("XDG_CONFIG_HOME") {
        PathBuf::from(dir)
    } else if let Ok(dir) = std::env::var("APPDATA") {
        PathBuf::from(dir)
    } else {
        PathBuf::from(std::env::var("HOME").ok()?).join(".config")
    };
    Some(base.join("rgping").join("config.toml"))
}

pub fn parse(text: &str) -> Result<FileConfig> {
    toml::from_str(text).context("invalid config file")
}

/// Load the config. An explicit `--config` must exist; the default path is
/// optional, but a malformed file is always an error rather than a silent
/// fallback to defaults.
pub fn load(explicit: Option<&Path>) -> Result<FileConfig> {
    let (path, required) = match explicit {
        Some(p) => (p.to_path_buf(), true),
        None => match default_path() {
            Some(p) => (p, false),
            None => return Ok(FileConfig::default()),
        },
    };

    match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text).with_context(|| format!("failed to read `{}`", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required => {
            Ok(FileConfig::default())
        }
        Err(e) => Err(e).with_context(|| format!("failed to read `{}`", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_config_round_trips() {
        let cfg = parse(
            r##"
interval_ms = 250
timeout_ms = 900
window_secs = 60
ascii = true
log_scale = true
zero_based = false

[theme]
good_ms = 20.0
warn_ms = 80.0
palette = ["cyan", "#ff8800", "42"]

[alerts]
latency_ms = 200.0
loss_pct = 10.0
loss_samples = 20
trigger_after = 5
clear_after = 4
repeat_secs = 900
command = "notify-send rgping \"$RGPING_MESSAGE\""
"##,
        )
        .unwrap();

        assert_eq!(cfg.interval_ms, Some(250));
        assert_eq!(cfg.window_secs, Some(60));
        assert_eq!(cfg.ascii, Some(true));
        assert_eq!(cfg.theme.good_ms, Some(20.0));
        assert_eq!(cfg.theme.palette.as_ref().unwrap().len(), 3);
        assert_eq!(cfg.alerts.repeat_secs, Some(900));
        assert!(cfg.alerts.command.unwrap().contains("notify-send"));
    }

    #[test]
    fn an_empty_config_is_all_defaults() {
        assert_eq!(parse("").unwrap(), FileConfig::default());
    }

    #[test]
    fn a_partial_config_leaves_the_rest_unset() {
        let cfg = parse("interval_ms = 500").unwrap();
        assert_eq!(cfg.interval_ms, Some(500));
        assert_eq!(cfg.timeout_ms, None);
        assert_eq!(cfg.theme, ThemeConfig::default());
    }

    #[test]
    fn a_typo_is_reported_rather_than_ignored() {
        let err = parse("intervall_ms = 100").unwrap_err().to_string();
        assert!(err.contains("invalid config"), "{err}");
        assert!(parse("[theme]\ngood = 1").is_err());
    }

    #[test]
    fn a_wrong_type_is_reported() {
        assert!(parse("interval_ms = \"fast\"").is_err());
    }

    #[test]
    fn a_missing_default_config_is_not_an_error() {
        assert!(load(None).is_ok());
    }

    #[test]
    fn a_missing_explicit_config_is_an_error_naming_the_path() {
        let err = load(Some(Path::new("/nonexistent/rgping.toml")))
            .unwrap_err()
            .to_string();
        assert!(err.contains("/nonexistent/rgping.toml"), "{err}");
    }

    #[test]
    fn a_real_file_loads_from_disk() {
        let mut path = std::env::temp_dir();
        path.push(format!("rgping-cfg-{}.toml", std::process::id()));
        std::fs::write(&path, "interval_ms = 777\n").unwrap();
        let cfg = load(Some(&path)).unwrap();
        assert_eq!(cfg.interval_ms, Some(777));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn a_malformed_explicit_file_reports_the_path() {
        let mut path = std::env::temp_dir();
        path.push(format!("rgping-bad-{}.toml", std::process::id()));
        std::fs::write(&path, "not = = toml").unwrap();
        let err = load(Some(&path)).unwrap_err();
        let chain: Vec<String> = err.chain().map(|e| e.to_string()).collect();
        assert!(chain.iter().any(|m| m.contains("rgping-bad")), "{chain:?}");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn the_default_path_lands_under_a_config_directory() {
        let path = default_path().expect("a home or config dir in the test env");
        assert!(path.ends_with("rgping/config.toml"), "{}", path.display());
    }
}
