use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::SystemTime;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::probe::Sample;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    Csv,
    Jsonl,
}

impl Format {
    /// Guess from the file extension when `--output-format` is not given.
    pub fn from_path(path: &Path) -> Format {
        match path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref()
        {
            Some("json") | Some("jsonl") | Some("ndjson") => Format::Jsonl,
            _ => Format::Csv,
        }
    }
}

pub const CSV_HEADER: &str = "timestamp,target,kind,seq,rtt_ms,status,error";

#[derive(Serialize)]
struct JsonRecord<'a> {
    timestamp: String,
    target: &'a str,
    kind: &'a str,
    seq: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    rtt_ms: Option<f64>,
    status: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
}

/// `reply` or `loss`; the error column carries the reason for the latter.
pub fn status_of(sample: &Sample) -> &'static str {
    if sample.rtt_ms.is_some() {
        "reply"
    } else {
        "loss"
    }
}

pub fn format_timestamp(at: SystemTime) -> String {
    humantime::format_rfc3339_millis(at).to_string()
}

/// Quote a CSV field only when it needs it.
pub fn csv_escape(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

pub fn format_record(format: Format, label: &str, kind: &str, sample: &Sample) -> String {
    let timestamp = format_timestamp(sample.at);
    let status = status_of(sample);
    match format {
        Format::Csv => format!(
            "{},{},{},{},{},{},{}",
            csv_escape(&timestamp),
            csv_escape(label),
            csv_escape(kind),
            sample.seq,
            sample.rtt_ms.map(|v| format!("{v:.3}")).unwrap_or_default(),
            status,
            csv_escape(sample.error.as_deref().unwrap_or("")),
        ),
        Format::Jsonl => {
            let rec = JsonRecord {
                timestamp,
                target: label,
                kind,
                seq: sample.seq,
                rtt_ms: sample.rtt_ms,
                status,
                error: sample.error.as_deref(),
            };
            serde_json::to_string(&rec).unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}"))
        }
    }
}

/// Append-only sample log.
#[derive(Debug)]
pub struct Recorder {
    writer: BufWriter<File>,
    format: Format,
}

impl Recorder {
    pub fn create(path: &Path, format: Format) -> Result<Self> {
        let existing = path.exists() && path.metadata().map(|m| m.len() > 0).unwrap_or(false);
        let file = File::options()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("failed to open `{}` for writing", path.display()))?;
        let mut writer = BufWriter::new(file);
        if format == Format::Csv && !existing {
            writeln!(writer, "{CSV_HEADER}")?;
        }
        Ok(Self { writer, format })
    }

    pub fn record(&mut self, label: &str, kind: &str, sample: &Sample) -> Result<()> {
        writeln!(
            self.writer,
            "{}",
            format_record(self.format, label, kind, sample)
        )?;
        // A monitoring log that loses its tail on a crash is worth little, and
        // one line per second per target is nowhere near a bottleneck.
        self.writer.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant, UNIX_EPOCH};

    fn sample(rtt: Option<f64>, error: Option<&str>) -> Sample {
        Sample {
            target_idx: 0,
            seq: 3,
            at: UNIX_EPOCH + Duration::from_millis(1_700_000_000_123),
            mono: Instant::now(),
            rtt_ms: rtt,
            error: error.map(|e| e.to_string()),
        }
    }

    #[test]
    fn format_is_inferred_from_the_extension() {
        assert_eq!(Format::from_path(Path::new("a.csv")), Format::Csv);
        assert_eq!(Format::from_path(Path::new("a.jsonl")), Format::Jsonl);
        assert_eq!(Format::from_path(Path::new("a.JSON")), Format::Jsonl);
        assert_eq!(Format::from_path(Path::new("log")), Format::Csv);
    }

    #[test]
    fn csv_row_matches_the_header_column_count() {
        let row = format_record(Format::Csv, "1.1.1.1", "icmp", &sample(Some(12.3456), None));
        assert_eq!(row.split(',').count(), CSV_HEADER.split(',').count());
        assert!(row.contains("12.346"), "{row}");
        assert!(row.contains("reply"), "{row}");
        assert!(row.starts_with("2023-11-14T"), "{row}");
    }

    #[test]
    fn csv_loss_row_leaves_rtt_empty_and_keeps_the_reason() {
        let row = format_record(
            Format::Csv,
            "1.1.1.1",
            "icmp",
            &sample(None, Some("Network is unreachable")),
        );
        assert!(row.contains(",,loss,"), "{row}");
        assert!(row.ends_with("Network is unreachable"), "{row}");
    }

    #[test]
    fn csv_escapes_commas_and_quotes_in_labels() {
        assert_eq!(csv_escape("plain"), "plain");
        assert_eq!(csv_escape("a,b"), "\"a,b\"");
        assert_eq!(csv_escape("say \"hi\""), "\"say \"\"hi\"\"\"");
        let row = format_record(
            Format::Csv,
            "cmd:curl -s a,b",
            "cmd",
            &sample(Some(1.0), None),
        );
        assert_eq!(
            row.split(',').count(),
            CSV_HEADER.split(',').count() + 1,
            "the quoted field contains the extra comma"
        );
        assert!(row.contains("\"cmd:curl -s a,b\""), "{row}");
    }

    #[test]
    fn jsonl_row_is_valid_json_with_the_expected_fields() {
        let row = format_record(Format::Jsonl, "1.1.1.1", "icmp", &sample(Some(12.5), None));
        let v: serde_json::Value = serde_json::from_str(&row).unwrap();
        assert_eq!(v["target"], "1.1.1.1");
        assert_eq!(v["kind"], "icmp");
        assert_eq!(v["seq"], 3);
        assert_eq!(v["rtt_ms"], 12.5);
        assert_eq!(v["status"], "reply");
        assert!(v.get("error").is_none());
    }

    #[test]
    fn jsonl_loss_row_omits_rtt_and_carries_the_error() {
        let row = format_record(Format::Jsonl, "h", "icmp", &sample(None, Some("timeout")));
        let v: serde_json::Value = serde_json::from_str(&row).unwrap();
        assert!(v.get("rtt_ms").is_none());
        assert_eq!(v["status"], "loss");
        assert_eq!(v["error"], "timeout");
    }

    #[test]
    fn jsonl_escapes_a_label_that_would_break_json() {
        let row = format_record(
            Format::Jsonl,
            "cmd:echo \"hi\"\n",
            "cmd",
            &sample(Some(1.0), None),
        );
        let v: serde_json::Value = serde_json::from_str(&row).unwrap();
        assert_eq!(v["target"], "cmd:echo \"hi\"\n");
    }

    #[test]
    fn recorder_writes_a_header_once_and_appends_afterwards() {
        let mut path = std::env::temp_dir();
        path.push(format!("rgping-out-{}.csv", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let mut rec = Recorder::create(&path, Format::Csv).unwrap();
        rec.record("h", "icmp", &sample(Some(1.0), None)).unwrap();
        drop(rec);

        let mut rec = Recorder::create(&path, Format::Csv).unwrap();
        rec.record("h", "icmp", &sample(Some(2.0), None)).unwrap();
        drop(rec);

        let body = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = body.lines().collect();
        assert_eq!(lines.len(), 3, "{body}");
        assert_eq!(lines[0], CSV_HEADER);
        assert_eq!(lines.iter().filter(|l| **l == CSV_HEADER).count(), 1);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn jsonl_recorder_writes_no_header() {
        let mut path = std::env::temp_dir();
        path.push(format!("rgping-out-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let mut rec = Recorder::create(&path, Format::Jsonl).unwrap();
        rec.record("h", "icmp", &sample(Some(1.0), None)).unwrap();
        drop(rec);

        let body = std::fs::read_to_string(&path).unwrap();
        assert_eq!(body.lines().count(), 1);
        assert!(serde_json::from_str::<serde_json::Value>(body.trim()).is_ok());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn an_unwritable_path_fails_with_the_path_in_the_message() {
        let err = Recorder::create(Path::new("/nonexistent-dir/x.csv"), Format::Csv)
            .unwrap_err()
            .to_string();
        assert!(err.contains("/nonexistent-dir/x.csv"), "{err}");
    }
}
