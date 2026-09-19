use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

const MAX_LIST_DEPTH: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetKind {
    Ping { host: String },
    Tcp { host: String, port: u16 },
    Http(HttpUrl),
    Command { command: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub label: String,
    pub kind: TargetKind,
}

impl Target {
    /// Host to resolve for the header, where the notion applies.
    pub fn resolvable_host(&self) -> Option<&str> {
        match &self.kind {
            TargetKind::Ping { host } => Some(host),
            TargetKind::Tcp { host, .. } => Some(host),
            TargetKind::Http(url) => Some(&url.host),
            TargetKind::Command { .. } => None,
        }
    }

    /// Short kind tag shown in logs and the summary.
    pub fn kind_name(&self) -> &'static str {
        match &self.kind {
            TargetKind::Ping { .. } => "icmp",
            TargetKind::Tcp { .. } => "tcp",
            TargetKind::Http(_) => "http",
            TargetKind::Command { .. } => "cmd",
        }
    }
}

/// Parse one target spec. `@file` is handled by [`expand_specs`], not here.
pub fn parse_spec(spec: &str) -> Result<Target> {
    let s = spec.trim();
    if s.is_empty() {
        bail!("empty target");
    }

    if let Some(rest) = s.strip_prefix("cmd:") {
        let command = rest.trim().to_string();
        if command.is_empty() {
            bail!("`cmd:` needs a command to run");
        }
        return Ok(Target {
            label: command_label(&command),
            kind: TargetKind::Command { command },
        });
    }

    if let Some(rest) = s.strip_prefix("tcp://").or_else(|| s.strip_prefix("tcp:")) {
        let (host, port) = split_host_port(rest)?;
        let port = port.context("tcp target needs a port, e.g. tcp://example.com:443")?;
        return Ok(Target {
            label: format!("tcp://{}:{port}", display_host(&host)),
            kind: TargetKind::Tcp { host, port },
        });
    }

    if s.starts_with("http://") || s.starts_with("https://") {
        let url = parse_http_url(s)?;
        return Ok(Target {
            label: s.to_string(),
            kind: TargetKind::Http(url),
        });
    }

    let host = strip_brackets(s);
    if host.is_empty() || host.contains(char::is_whitespace) {
        bail!("`{spec}` is not a valid host (use cmd: to time a command)");
    }
    Ok(Target {
        label: host.clone(),
        kind: TargetKind::Ping { host },
    })
}

/// Expand specs, reading `@file` lists (one spec per line, `#` comments).
pub fn expand_specs(specs: &[String]) -> Result<Vec<Target>> {
    let mut out = Vec::new();
    let mut seen_files = Vec::new();
    for spec in specs {
        expand_one(spec, &mut out, &mut seen_files, 0)?;
    }
    if out.is_empty() {
        bail!("no targets to ping");
    }
    Ok(out)
}

fn expand_one(
    spec: &str,
    out: &mut Vec<Target>,
    seen_files: &mut Vec<PathBuf>,
    depth: usize,
) -> Result<()> {
    let s = spec.trim();
    let Some(path) = s.strip_prefix('@') else {
        out.push(parse_spec(s)?);
        return Ok(());
    };

    if depth >= MAX_LIST_DEPTH {
        bail!("target list `{path}` nests deeper than {MAX_LIST_DEPTH} levels");
    }
    let path = Path::new(path);
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if seen_files.contains(&canonical) {
        bail!("target list `{}` includes itself", path.display());
    }
    seen_files.push(canonical);

    let body = fs::read_to_string(path)
        .with_context(|| format!("failed to read target list `{}`", path.display()))?;
    for (lineno, line) in body.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        expand_one(line, out, seen_files, depth + 1)
            .with_context(|| format!("in target list `{}` line {}", path.display(), lineno + 1))?;
    }
    Ok(())
}

pub fn parse_http_url(s: &str) -> Result<HttpUrl> {
    let (https, rest) = match s.strip_prefix("https://") {
        Some(rest) => (true, rest),
        None => match s.strip_prefix("http://") {
            Some(rest) => (false, rest),
            None => bail!("`{s}` is not an http(s) URL"),
        },
    };

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    let authority = authority.split('@').next_back().unwrap_or(authority);
    let (host, port) = split_host_port(authority)?;
    if host.is_empty() {
        bail!("`{s}` has no host");
    }
    Ok(HttpUrl {
        https,
        host,
        port: port.unwrap_or(if https { 443 } else { 80 }),
        path,
    })
}

/// Split `host`, `host:port`, `[v6]` or `[v6]:port`, returning the bare host.
fn split_host_port(s: &str) -> Result<(String, Option<u16>)> {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            bail!("`{s}` is missing the closing `]`");
        };
        let host = rest[..end].to_string();
        let tail = &rest[end + 1..];
        let port = match tail.strip_prefix(':') {
            Some(p) => Some(parse_port(p)?),
            None if tail.is_empty() => None,
            None => bail!("unexpected `{tail}` after `]` in `{s}`"),
        };
        return Ok((host, port));
    }

    match s.rsplit_once(':') {
        // More than one colon and no brackets: a bare IPv6 literal.
        Some((head, _)) if head.contains(':') => Ok((s.to_string(), None)),
        Some((host, port)) => Ok((host.to_string(), Some(parse_port(port)?))),
        None => Ok((s.to_string(), None)),
    }
}

fn parse_port(s: &str) -> Result<u16> {
    let port: u16 = s
        .parse()
        .with_context(|| format!("`{s}` is not a valid port"))?;
    if port == 0 {
        bail!("port 0 is not connectable");
    }
    Ok(port)
}

fn strip_brackets(s: &str) -> String {
    s.strip_prefix('[')
        .and_then(|r| r.strip_suffix(']'))
        .unwrap_or(s)
        .to_string()
}

/// Bracket an IPv6 literal so the label round-trips as a usable spec.
fn display_host(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

fn command_label(command: &str) -> String {
    const MAX: usize = 24;
    let flat = command.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= MAX {
        format!("cmd:{flat}")
    } else {
        let cut: String = flat.chars().take(MAX - 3).collect();
        format!("cmd:{cut}...")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_file(name: &str, body: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!("rgping-test-{}-{name}", std::process::id()));
        let mut f = fs::File::create(&path).unwrap();
        f.write_all(body.as_bytes()).unwrap();
        path
    }

    #[test]
    fn a_bare_name_is_an_icmp_target() {
        let t = parse_spec("example.com").unwrap();
        assert_eq!(
            t.kind,
            TargetKind::Ping {
                host: "example.com".into()
            }
        );
        assert_eq!(t.label, "example.com");
        assert_eq!(t.kind_name(), "icmp");
    }

    #[test]
    fn bracketed_ipv6_loses_its_brackets_for_ping() {
        let t = parse_spec("[::1]").unwrap();
        assert_eq!(t.kind, TargetKind::Ping { host: "::1".into() });
    }

    #[test]
    fn bare_ipv6_is_not_mistaken_for_host_port() {
        let t = parse_spec("2001:db8::1").unwrap();
        assert_eq!(
            t.kind,
            TargetKind::Ping {
                host: "2001:db8::1".into()
            }
        );
    }

    #[test]
    fn tcp_accepts_both_scheme_spellings() {
        let a = parse_spec("tcp://example.com:443").unwrap();
        let b = parse_spec("tcp:example.com:443").unwrap();
        assert_eq!(a.kind, b.kind);
        assert_eq!(
            a.kind,
            TargetKind::Tcp {
                host: "example.com".into(),
                port: 443
            }
        );
        assert_eq!(a.label, "tcp://example.com:443");
    }

    #[test]
    fn tcp_ipv6_needs_brackets_and_keeps_them_in_the_label() {
        let t = parse_spec("tcp://[::1]:22").unwrap();
        assert_eq!(
            t.kind,
            TargetKind::Tcp {
                host: "::1".into(),
                port: 22
            }
        );
        assert_eq!(t.label, "tcp://[::1]:22");
    }

    #[test]
    fn tcp_without_a_port_is_rejected() {
        let err = parse_spec("tcp://example.com").unwrap_err().to_string();
        assert!(err.contains("needs a port"), "{err}");
    }

    #[test]
    fn port_zero_and_junk_ports_are_rejected() {
        assert!(parse_spec("tcp://example.com:0").is_err());
        assert!(parse_spec("tcp://example.com:https").is_err());
        assert!(parse_spec("tcp://example.com:99999").is_err());
    }

    #[test]
    fn http_urls_default_their_ports_and_paths() {
        let u = parse_http_url("http://example.com").unwrap();
        assert_eq!(
            u,
            HttpUrl {
                https: false,
                host: "example.com".into(),
                port: 80,
                path: "/".into()
            }
        );
        let u = parse_http_url("https://example.com/a/b?c=d").unwrap();
        assert_eq!(u.port, 443);
        assert!(u.https);
        assert_eq!(u.path, "/a/b?c=d");
    }

    #[test]
    fn http_url_keeps_an_explicit_port() {
        let u = parse_http_url("http://example.com:8080/health").unwrap();
        assert_eq!(u.port, 8080);
        assert_eq!(u.path, "/health");
    }

    #[test]
    fn http_url_handles_bracketed_ipv6_and_userinfo() {
        let u = parse_http_url("http://[::1]:8080/x").unwrap();
        assert_eq!(u.host, "::1");
        assert_eq!(u.port, 8080);
        let u = parse_http_url("https://user:pw@example.com/x").unwrap();
        assert_eq!(u.host, "example.com");
    }

    #[test]
    fn non_http_schemes_are_rejected_by_the_url_parser() {
        assert!(parse_http_url("ftp://example.com").is_err());
        assert!(parse_http_url("https://").is_err());
    }

    #[test]
    fn command_targets_keep_the_command_and_shorten_the_label() {
        let t = parse_spec("cmd:curl -sS https://example.com/very/long/path").unwrap();
        match &t.kind {
            TargetKind::Command { command } => {
                assert_eq!(command, "curl -sS https://example.com/very/long/path")
            }
            other => panic!("{other:?}"),
        }
        assert!(t.label.starts_with("cmd:"));
        assert!(t.label.chars().count() <= 28, "{}", t.label);
        assert!(t.resolvable_host().is_none());
    }

    #[test]
    fn empty_specs_are_rejected() {
        assert!(parse_spec("  ").is_err());
        assert!(parse_spec("cmd:  ").is_err());
        assert!(parse_spec("two words").is_err());
    }

    #[test]
    fn at_file_expands_skipping_blanks_and_comments() {
        let path = temp_file(
            "hosts",
            "# routers\n1.1.1.1\n\n  8.8.8.8  # dns\ntcp://example.com:443\n",
        );
        let targets = expand_specs(&[format!("@{}", path.display())]).unwrap();
        let labels: Vec<_> = targets.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, ["1.1.1.1", "8.8.8.8", "tcp://example.com:443"]);
        fs::remove_file(path).ok();
    }

    #[test]
    fn at_file_errors_name_the_file_and_line() {
        let path = temp_file("bad", "1.1.1.1\ntcp://nope\n");
        let err = expand_specs(&[format!("@{}", path.display())])
            .unwrap_err()
            .chain()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join(" / ");
        assert!(err.contains("line 2"), "{err}");
        fs::remove_file(path).ok();
    }

    #[test]
    fn a_self_including_list_is_refused() {
        let mut path = std::env::temp_dir();
        path.push(format!("rgping-test-{}-loop", std::process::id()));
        fs::write(&path, format!("@{}\n", path.display())).unwrap();
        let err = expand_specs(&[format!("@{}", path.display())])
            .unwrap_err()
            .chain()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join(" / ");
        assert!(err.contains("includes itself"), "{err}");
        fs::remove_file(path).ok();
    }

    #[test]
    fn a_missing_list_names_the_path() {
        let err = expand_specs(&["@/nonexistent/rgping-hosts".to_string()])
            .unwrap_err()
            .to_string();
        assert!(err.contains("/nonexistent/rgping-hosts"), "{err}");
    }

    #[test]
    fn no_targets_at_all_is_an_error() {
        assert!(expand_specs(&[]).is_err());
    }
}
