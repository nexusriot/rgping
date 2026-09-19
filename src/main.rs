mod alert;
mod cli;
mod config;
mod headless;
mod monitor;
mod output;
mod plot;
mod probe;
mod stats;
mod summary;
mod target;
mod theme;
mod ui;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use clap::Parser;
use tokio::sync::{mpsc, watch};

use alert::AlertEngine;
use cli::{Args, Settings};
use monitor::Monitor;
use output::Recorder;
use probe::{Backend, Prober, RunConfig};
use summary::TargetReport;
use ui::Ui;

const DNS_TIMEOUT: Duration = Duration::from_secs(3);
const CHANNEL_DEPTH: usize = 1024;

/// Die quietly when a pipe closes, the way every other command-line tool does.
///
/// Rust ignores SIGPIPE at startup, which turns `rgping --no-tui host | head`
/// into a panic on the first write past the reader's exit.
#[cfg(unix)]
fn restore_sigpipe() {
    // SAFETY: setting a signal disposition to the default before any threads
    // write to stdout is the documented way to undo Rust's startup override.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn restore_sigpipe() {}

#[tokio::main]
async fn main() {
    restore_sigpipe();
    let code = match run().await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("rgping: {e:#}");
            2
        }
    };
    // Leave without waiting on probe tasks that may be mid-timeout; the log is
    // flushed per sample and the terminal is restored before we get here.
    use std::io::Write;
    let _ = std::io::stdout().flush();
    std::process::exit(code);
}

async fn run() -> Result<i32> {
    let args = Args::parse();
    let file = if args.no_config {
        config::FileConfig::default()
    } else {
        config::load(args.config.as_deref())?
    };
    let settings = cli::resolve(&args, &file)?;

    if settings.backend == Backend::Icmp {
        if let Some(err) = probe::icmp::availability_error(settings.options.family) {
            bail!(err);
        }
    }

    let (sample_tx, sample_rx) = mpsc::channel(CHANNEL_DEPTH);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let shutdown_flag = Arc::new(AtomicBool::new(false));

    let recorder = match &settings.output {
        Some((path, format)) => Some(Recorder::create(path, *format)?),
        None => None,
    };

    let (alert_tx, alert_rx) = mpsc::unbounded_channel();
    let alerts = AlertEngine::new(settings.alerts.clone(), settings.targets.len());
    let mut monitor = Monitor::new(
        &settings.targets,
        settings.window,
        settings.max_points,
        recorder,
        alerts,
        settings.alerts.command.is_some().then_some(alert_tx),
    );

    if let Some(command) = settings.alerts.command.clone() {
        tokio::spawn(run_alert_hooks(command, alert_rx));
    }

    for (idx, ip) in resolve_ips(&settings).await.into_iter().enumerate() {
        monitor.set_ip(idx, ip);
    }

    for (idx, target) in settings.targets.iter().enumerate() {
        let prober = Prober::build(target, settings.backend)?;
        let cfg = RunConfig {
            interval: settings.interval,
            count: settings.count,
            options: settings.options.clone(),
        };
        tokio::spawn(probe::run_target(
            idx,
            prober,
            cfg,
            sample_tx.clone(),
            shutdown_rx.clone(),
        ));
    }
    // Once every prober stops, the front-end sees the channel close and exits.
    drop(sample_tx);

    spawn_signal_watch(shutdown_tx.clone(), shutdown_flag.clone());
    if let Some(deadline) = settings.deadline {
        let tx = shutdown_tx.clone();
        let flag = shutdown_flag.clone();
        tokio::spawn(async move {
            tokio::time::sleep(deadline).await;
            flag.store(true, Ordering::Relaxed);
            let _ = tx.send(true);
        });
    }

    let reports = if settings.no_tui {
        headless::run(monitor, sample_rx, shutdown_rx).await?
    } else {
        ui::install_panic_hook();
        let ui = Ui::new(
            monitor,
            settings.theme.clone(),
            settings.window,
            settings.log_scale,
            settings.zero_based,
        );
        let flag = shutdown_flag.clone();
        tokio::task::spawn_blocking(move || ui.run(sample_rx, flag)).await??
    };

    let _ = shutdown_tx.send(true);
    print_summary(&reports);
    Ok(summary::exit_code(&reports))
}

fn print_summary(reports: &[TargetReport]) {
    let text = summary::render(reports);
    if !text.is_empty() {
        print!("{text}");
    }
}

/// Resolve every target at once; one slow name must not delay the others.
async fn resolve_ips(settings: &Settings) -> Vec<Option<String>> {
    let mut handles = Vec::with_capacity(settings.targets.len());
    for target in &settings.targets {
        let host = target.resolvable_host().map(str::to_string);
        let family = settings.options.family;
        handles.push(tokio::spawn(async move {
            let host = host?;
            let resolved =
                tokio::time::timeout(DNS_TIMEOUT, probe::tcp::resolve(&host, 0, family)).await;
            match resolved {
                Ok(Ok(addr)) => Some(addr.ip().to_string()),
                _ => None,
            }
        }));
    }

    let mut out = Vec::with_capacity(handles.len());
    for handle in handles {
        out.push(handle.await.unwrap_or(None));
    }
    out
}

async fn run_alert_hooks(command: String, mut rx: mpsc::UnboundedReceiver<alert::AlertEvent>) {
    while let Some(event) = rx.recv().await {
        alert::run_hook(&command, &event).await;
    }
}

/// Raise the shutdown flag on Ctrl-C or SIGTERM.
///
/// The flag is what the front-end polls: a signal handler cannot cancel the
/// blocking draw loop on its own, and a process that ignores this leaves the
/// terminal in the alternate screen.
fn spawn_signal_watch(tx: watch::Sender<bool>, flag: Arc<AtomicBool>) {
    tokio::spawn(async move {
        wait_for_signal().await;
        flag.store(true, Ordering::Relaxed);
        let _ = tx.send(true);
    });
}

#[cfg(unix)]
async fn wait_for_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

#[cfg(not(unix))]
async fn wait_for_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
