use std::io::{self, Stdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{DateTime, Local};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Axis, Block, Borders, Chart, Clear, Dataset, GraphType, Paragraph};
use ratatui::{Frame, Terminal};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::Receiver;

use crate::monitor::Monitor;
use crate::plot::{format_ms, render_grid, CellKind, Scale};
use crate::probe::Sample;
use crate::stats::Summary;
use crate::summary::TargetReport;
use crate::theme::Theme;

const DRAW_INTERVAL: Duration = Duration::from_millis(200);
const EVENT_POLL: Duration = Duration::from_millis(20);
const Y_GUTTER: u16 = 7;

/// Put the terminal back the way we found it, once, whatever happens.
fn restore_terminal() -> io::Result<()> {
    let _ = disable_raw_mode();
    execute!(io::stdout(), LeaveAlternateScreen)
}

/// Restore the terminal before a panic message is printed, or the backtrace
/// lands in the alternate screen and vanishes with it.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = restore_terminal();
        previous(info);
    }));
}

struct TerminalSession {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalSession {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        // Mouse capture is deliberately not enabled: nothing here reacts to the
        // mouse, and capturing it takes away the terminal's own text selection.
        execute!(stdout, EnterAlternateScreen)?;
        let terminal = Terminal::new(CrosstermBackend::new(stdout))?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = restore_terminal();
        let _ = self.terminal.show_cursor();
    }
}

#[derive(Clone, Copy)]
struct Pause {
    mono: Instant,
    wall: DateTime<Local>,
}

/// How much of each target's statistics fits on one line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Detail {
    Minimal,
    Normal,
    Full,
}

impl Detail {
    fn for_width(width: u16) -> Detail {
        if width >= 100 {
            Detail::Full
        } else if width >= 78 {
            Detail::Normal
        } else {
            Detail::Minimal
        }
    }
}

enum Action {
    Continue,
    Redraw,
    Quit,
}

/// Points of one target ready for drawing: x in seconds before the anchor.
struct Series {
    target: usize,
    points: Vec<(f64, Option<f64>)>,
}

pub struct Ui {
    monitor: Monitor,
    theme: Theme,
    window: Duration,
    log_scale: bool,
    zero_based: bool,
    paused: Option<Pause>,
    show_help: bool,
    last_alert: Option<String>,
}

impl Ui {
    pub fn new(
        monitor: Monitor,
        theme: Theme,
        window: Duration,
        log_scale: bool,
        zero_based: bool,
    ) -> Self {
        Self {
            monitor,
            theme,
            window,
            log_scale,
            zero_based,
            paused: None,
            show_help: false,
            last_alert: None,
        }
    }

    /// Drive the chart until the user quits, the samples run out, or the
    /// shutdown flag is raised by a signal.
    pub fn run(
        mut self,
        mut rx: Receiver<Sample>,
        shutdown: Arc<AtomicBool>,
    ) -> Result<Vec<TargetReport>> {
        let mut session = TerminalSession::enter()?;
        let mut last_draw = Instant::now()
            .checked_sub(DRAW_INTERVAL)
            .unwrap_or_else(Instant::now);
        let mut dirty = true;

        loop {
            if shutdown.load(Ordering::Relaxed) {
                break;
            }

            while event::poll(EVENT_POLL)? {
                match event::read()? {
                    Event::Key(key) if key.kind != KeyEventKind::Release => {
                        match self.on_key(key.code, key.modifiers) {
                            Action::Quit => return self.finish(),
                            Action::Redraw => dirty = true,
                            Action::Continue => {}
                        }
                    }
                    Event::Resize(_, _) => dirty = true,
                    _ => {}
                }
            }

            let mut closed = false;
            loop {
                match rx.try_recv() {
                    Ok(sample) => {
                        for event in self.monitor.ingest(&sample) {
                            self.last_alert = Some(event.message());
                        }
                        dirty = true;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        closed = true;
                        break;
                    }
                }
            }

            if dirty || last_draw.elapsed() >= DRAW_INTERVAL {
                session.terminal.draw(|f| self.draw(f))?;
                last_draw = Instant::now();
                dirty = false;
            }

            if closed {
                break;
            }
        }

        drop(session);
        Ok(self.monitor.reports())
    }

    fn finish(self) -> Result<Vec<TargetReport>> {
        Ok(self.monitor.reports())
    }

    fn on_key(&mut self, code: KeyCode, mods: KeyModifiers) -> Action {
        match code {
            KeyCode::Char('q') | KeyCode::Esc => Action::Quit,
            KeyCode::Char('c') | KeyCode::Char('C') if mods.contains(KeyModifiers::CONTROL) => {
                Action::Quit
            }
            KeyCode::Char(' ') => {
                self.paused = match self.paused {
                    Some(_) => None,
                    None => Some(Pause {
                        mono: Instant::now(),
                        wall: Local::now(),
                    }),
                };
                Action::Redraw
            }
            KeyCode::Char('r') => {
                self.monitor.reset();
                Action::Redraw
            }
            KeyCode::Char('l') => {
                self.log_scale = !self.log_scale;
                Action::Redraw
            }
            KeyCode::Char('0') => {
                self.zero_based = !self.zero_based;
                Action::Redraw
            }
            KeyCode::Char('a') => {
                self.theme.ascii = !self.theme.ascii;
                Action::Redraw
            }
            KeyCode::Char('?') | KeyCode::Char('h') => {
                self.show_help = !self.show_help;
                Action::Redraw
            }
            KeyCode::Char(c @ '1'..='9') => {
                let idx = c as usize - '1' as usize;
                if idx < self.monitor.len() {
                    self.monitor.toggle(idx);
                }
                Action::Redraw
            }
            _ => Action::Continue,
        }
    }

    fn anchor(&self) -> (Instant, DateTime<Local>) {
        match self.paused {
            Some(p) => (p.mono, p.wall),
            None => (Instant::now(), Local::now()),
        }
    }

    /// Collect the visible window, newest sample at x = 0.
    fn series(&self, anchor: Instant) -> Vec<Series> {
        let window = self.window.as_secs_f64();
        self.monitor
            .stats
            .iter()
            .enumerate()
            .filter(|(idx, _)| self.monitor.views[*idx].visible)
            .map(|(idx, stats)| {
                let points = stats
                    .points()
                    .iter()
                    .filter_map(|p| {
                        let age = anchor.saturating_duration_since(p.mono).as_secs_f64();
                        (age <= window).then_some((-age, p.rtt_ms))
                    })
                    .collect();
                Series {
                    target: idx,
                    points,
                }
            })
            .collect()
    }

    fn scale(&self, series: &[Series]) -> Scale {
        let values = series
            .iter()
            .flat_map(|s| s.points.iter())
            .filter_map(|(_, y)| *y);
        Scale::fit(values, self.log_scale, self.zero_based)
    }

    pub fn draw(&mut self, f: &mut Frame) {
        if !self.monitor.is_empty() {
            let (mono, _) = self.anchor();
            if self.paused.is_none() {
                self.monitor.trim(mono);
            }
        }

        let footer_height = self.footer_height(f.size().height);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(5),
                Constraint::Length(footer_height),
            ])
            .split(f.size());

        self.draw_header(f, chunks[0]);
        self.draw_chart(f, chunks[1]);
        self.draw_footer(f, chunks[2]);
        if self.show_help {
            self.draw_help(f, f.size());
        }
    }

    fn footer_height(&self, total: u16) -> u16 {
        let wanted = self.monitor.len() as u16 + 2;
        let cap = (total / 2).max(4);
        wanted.min(cap)
    }

    fn block(&self, title: String) -> Block<'static> {
        Block::default()
            .borders(Borders::ALL)
            .border_set(self.theme.border_set())
            .title(title)
    }

    fn draw_header(&self, f: &mut Frame, area: Rect) {
        let mut spans = vec![Span::styled(
            "rgping  ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )];
        for (i, view) in self.monitor.views.iter().enumerate() {
            if i > 0 {
                spans.push(Span::raw("   "));
            }
            let ip = match &view.ip {
                Some(ip) if *ip != view.label => format!(" ({ip})"),
                _ => String::new(),
            };
            let mut style = Style::default().fg(self.theme.color_for(i));
            if !view.visible {
                style = Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::CROSSED_OUT);
            }
            spans.push(Span::styled(format!("{}{}", view.label, ip), style));
        }

        let dash = self.theme.dash();
        let mut title = String::from(" Targets ");
        if self.paused.is_some() {
            title.push_str(&format!("{dash} PAUSED "));
        }
        if let Some(err) = self.monitor.record_error() {
            title.push_str(&format!("{dash} log write failed: {err} "));
        } else if let Some(alert) = &self.last_alert {
            title.push_str(&format!("{dash} {alert} "));
        }

        f.render_widget(
            Paragraph::new(Line::from(spans)).block(self.block(title)),
            area,
        );
    }

    fn chart_title(&self, wall: DateTime<Local>) -> String {
        let mut title = format!(
            " Latency {} {} ",
            self.theme.dash(),
            wall.format("%H:%M:%S")
        );
        if self.log_scale {
            title.push_str("(log) ");
        }
        if self.zero_based {
            title.push_str("(0-based) ");
        }
        title
    }

    fn draw_chart(&self, f: &mut Frame, area: Rect) {
        let (mono, wall) = self.anchor();
        let series = self.series(mono);
        let scale = self.scale(&series);
        if self.theme.ascii {
            self.draw_ascii_chart(f, area, &series, &scale, wall);
        } else {
            self.draw_braille_chart(f, area, &series, &scale, wall);
        }
    }

    fn x_labels(&self, wall: DateTime<Local>) -> Vec<Span<'static>> {
        let window = chrono::Duration::from_std(self.window).unwrap_or_default();
        [window, window / 2, chrono::Duration::zero()]
            .into_iter()
            .map(|back| Span::raw((wall - back).format("%H:%M:%S").to_string()))
            .collect()
    }

    fn draw_braille_chart(
        &self,
        f: &mut Frame,
        area: Rect,
        series: &[Series],
        scale: &Scale,
        wall: DateTime<Local>,
    ) {
        // A lost packet ends the current run, so the trace shows a gap instead
        // of a straight line drawn over the outage.
        let mut runs: Vec<(usize, Vec<(f64, f64)>)> = Vec::new();
        let mut losses: Vec<(usize, Vec<(f64, f64)>)> = Vec::new();
        let floor = scale.axis_bounds()[0];

        for s in series {
            let mut current: Vec<(f64, f64)> = Vec::new();
            let mut lost: Vec<(f64, f64)> = Vec::new();
            for (x, y) in &s.points {
                match y {
                    Some(v) => current.push((*x, scale.transform(*v))),
                    None => {
                        lost.push((*x, floor));
                        if !current.is_empty() {
                            runs.push((s.target, std::mem::take(&mut current)));
                        }
                    }
                }
            }
            if !current.is_empty() {
                runs.push((s.target, current));
            }
            if !lost.is_empty() {
                losses.push((s.target, lost));
            }
        }

        let mut datasets: Vec<Dataset> = Vec::with_capacity(runs.len() + losses.len());
        for (target, points) in &runs {
            datasets.push(
                Dataset::default()
                    .marker(self.theme.marker())
                    .graph_type(GraphType::Line)
                    .style(Style::default().fg(self.theme.color_for(*target)))
                    .data(points),
            );
        }
        for (_, points) in &losses {
            datasets.push(
                Dataset::default()
                    .marker(self.theme.marker())
                    .graph_type(GraphType::Scatter)
                    .style(Style::default().fg(Color::Red))
                    .data(points),
            );
        }

        let window = self.window.as_secs_f64();
        let chart = Chart::new(datasets)
            .block(self.block(self.chart_title(wall)))
            .legend_position(None)
            .x_axis(
                Axis::default()
                    .bounds([-window, 0.0])
                    .labels(self.x_labels(wall)),
            )
            .y_axis(
                Axis::default()
                    .title("ms")
                    .bounds(scale.axis_bounds())
                    .labels(
                        scale
                            .labels(3)
                            .into_iter()
                            .map(Span::raw)
                            .collect::<Vec<_>>(),
                    ),
            );
        f.render_widget(chart, area);
    }

    fn draw_ascii_chart(
        &self,
        f: &mut Frame,
        area: Rect,
        series: &[Series],
        scale: &Scale,
        wall: DateTime<Local>,
    ) {
        let block = self.block(self.chart_title(wall));
        let inner = block.inner(area);
        f.render_widget(block, area);
        if inner.width <= Y_GUTTER + 1 || inner.height < 3 {
            return;
        }

        let plot = Rect {
            x: inner.x + Y_GUTTER,
            y: inner.y,
            width: inner.width - Y_GUTTER,
            height: inner.height - 1,
        };

        let points: Vec<&[(f64, Option<f64>)]> =
            series.iter().map(|s| s.points.as_slice()).collect();
        let window = self.window.as_secs_f64();
        let grid = render_grid(
            plot.width as usize,
            plot.height as usize,
            &points,
            (-window, 0.0),
            scale,
        );

        let buf = f.buffer_mut();
        for (row, cells) in grid.iter().enumerate() {
            for (col, cell) in cells.iter().enumerate() {
                let Some(cell) = cell else { continue };
                let color = match cell.kind {
                    CellKind::Loss => Color::Red,
                    _ => self
                        .theme
                        .color_for(series.get(cell.series).map(|s| s.target).unwrap_or(0)),
                };
                buf.get_mut(plot.x + col as u16, plot.y + row as u16)
                    .set_char(cell.glyph())
                    .set_style(Style::default().fg(color));
            }
        }

        let labels = scale.labels(3);
        let rows = [
            (plot.y, labels[2].clone()),
            (plot.y + plot.height / 2, labels[1].clone()),
            (plot.y + plot.height.saturating_sub(1), labels[0].clone()),
        ];
        for (y, label) in rows {
            let text = format!("{label:>width$} ", width = Y_GUTTER as usize - 1);
            buf.set_string(inner.x, y, text, Style::default().fg(Color::DarkGray));
        }

        let left = (wall - chrono::Duration::from_std(self.window).unwrap_or_default())
            .format("%H:%M:%S")
            .to_string();
        let right = wall.format("%H:%M:%S").to_string();
        let y = inner.y + inner.height - 1;
        buf.set_string(plot.x, y, &left, Style::default().fg(Color::DarkGray));
        let right_x = inner
            .x
            .saturating_add(inner.width)
            .saturating_sub(right.len() as u16);
        buf.set_string(right_x, y, &right, Style::default().fg(Color::DarkGray));
    }

    fn draw_footer(&self, f: &mut Frame, area: Rect) {
        let capacity = area.height.saturating_sub(2) as usize;
        let mut lines: Vec<Line> = Vec::new();
        let truncated = self.monitor.len() > capacity;
        let shown = if truncated {
            capacity.saturating_sub(1)
        } else {
            capacity
        };
        // Narrow terminals drop the least important columns rather than
        // letting the loss figure fall off the right-hand edge.
        let detail = Detail::for_width(area.width);

        for (i, (view, stats)) in self
            .monitor
            .views
            .iter()
            .zip(&self.monitor.stats)
            .enumerate()
            .take(shown)
        {
            let color = self.theme.color_for(i);
            let window: Summary = stats.window_summary();
            let label_width = if detail == Detail::Minimal { 12 } else { 18 };
            let mut spans = vec![Span::styled(
                format!("{:<width$.width$} ", view.label, width = label_width),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            )];

            if !view.visible {
                spans.push(Span::styled("hidden", Style::default().fg(Color::DarkGray)));
                lines.push(Line::from(spans));
                continue;
            }

            match stats.last() {
                Some(v) => spans.push(Span::styled(
                    format!("{:>7}", format_ms(v)),
                    Style::default().fg(self.theme.latency_color(v)),
                )),
                None if stats.is_empty() => spans.push(Span::styled(
                    format!("{:>7}", self.theme.ellipsis()),
                    Style::default().fg(Color::DarkGray),
                )),
                None => spans.push(Span::styled(
                    format!("{:>7}", "loss"),
                    Style::default().fg(Color::Red),
                )),
            }

            let mut fields = format!("  avg {:>6}", opt_ms(window.avg));
            if detail >= Detail::Normal {
                fields.push_str(&format!(
                    "  min {:>6}  max {:>6}",
                    opt_ms(window.min),
                    opt_ms(window.max)
                ));
            }
            if detail == Detail::Full {
                fields.push_str(&format!(
                    "  jit {:>6}  p95 {:>6}",
                    opt_ms(window.jitter),
                    opt_ms(window.p95)
                ));
            }
            fields.push_str("  loss ");
            spans.push(Span::raw(fields));

            let loss = stats.window_loss_pct();
            spans.push(Span::styled(
                format!("{loss:.0}%/{:.0}%", stats.lifetime_loss_pct()),
                Style::default().fg(if loss > 0.0 { Color::Red } else { Color::Green }),
            ));

            if let (Some(err), false) = (stats.last_error(), stats.ever_replied()) {
                spans.push(Span::styled(
                    format!("  {err}"),
                    Style::default().fg(Color::Red),
                ));
            }
            lines.push(Line::from(spans));
        }

        if truncated {
            lines.push(Line::from(Span::styled(
                format!(
                    "{}and {} more",
                    self.theme.ellipsis(),
                    self.monitor.len() - shown
                ),
                Style::default().fg(Color::DarkGray),
            )));
        }

        let dash = self.theme.dash();
        let title = format!(" Stats {dash} loss window/total {dash} ? keys {dash} q quit ");
        f.render_widget(Paragraph::new(lines).block(self.block(title)), area);
    }

    fn draw_help(&self, f: &mut Frame, area: Rect) {
        let help = [
            "space  pause / resume",
            "r      reset statistics",
            "l      linear / log latency axis",
            "0      fit axis to data / start at zero",
            "a      unicode / ASCII drawing",
            "1-9    show or hide one target",
            "?      close this help",
            "q      quit",
        ];
        // Size the popup to its longest line so nothing is silently clipped.
        let longest = help.iter().map(|l| l.len()).max().unwrap_or(0) as u16;
        let width = longest.saturating_add(2).min(area.width);
        let height = (help.len() as u16 + 2).min(area.height);
        let popup = Rect {
            x: area.x + (area.width.saturating_sub(width)) / 2,
            y: area.y + (area.height.saturating_sub(height)) / 2,
            width,
            height,
        };
        f.render_widget(Clear, popup);
        f.render_widget(
            Paragraph::new(help.map(Line::from).to_vec())
                .alignment(Alignment::Left)
                .block(self.block(" Keys ".to_string())),
            popup,
        );
    }
}

fn opt_ms(v: Option<f64>) -> String {
    v.map(format_ms).unwrap_or_else(|| "-".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alert::{AlertConfig, AlertEngine};
    use crate::monitor::Monitor;
    use crate::probe::Sample;
    use crate::target::parse_spec;
    use ratatui::backend::TestBackend;
    use std::time::SystemTime;

    fn ui(labels: &[&str], window_secs: u64) -> Ui {
        let targets: Vec<_> = labels.iter().map(|l| parse_spec(l).unwrap()).collect();
        let window = Duration::from_secs(window_secs);
        let monitor = Monitor::new(
            &targets,
            window,
            10_000,
            None,
            AlertEngine::new(AlertConfig::default(), targets.len()),
            None,
        );
        Ui::new(monitor, Theme::default(), window, false, false)
    }

    fn feed(ui: &mut Ui, idx: usize, values: &[Option<f64>]) {
        let now = Instant::now();
        let n = values.len();
        for (i, v) in values.iter().enumerate() {
            let mono = now - Duration::from_secs((n - i) as u64);
            ui.monitor.ingest(&Sample {
                target_idx: idx,
                seq: i as u64 + 1,
                at: SystemTime::now(),
                mono,
                rtt_ms: *v,
                error: v.is_none().then(|| "timeout".to_string()),
            });
        }
    }

    fn render(ui: &mut Ui, w: u16, h: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| ui.draw(f)).unwrap();
        let buf = terminal.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf.get(x, y).symbol().to_string())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn an_empty_chart_renders_without_panicking() {
        let mut ui = ui(&["1.1.1.1"], 60);
        let lines = render(&mut ui, 80, 20);
        assert!(lines.iter().any(|l| l.contains("rgping")));
        assert!(lines.iter().any(|l| l.contains("1.1.1.1")));
    }

    #[test]
    fn the_footer_shows_live_statistics() {
        let mut ui = ui(&["1.1.1.1"], 60);
        feed(&mut ui, 0, &[Some(10.0), Some(20.0), Some(30.0)]);
        let text = render(&mut ui, 100, 20).join("\n");
        assert!(text.contains("avg"), "{text}");
        assert!(
            text.contains("20.0"),
            "average of 10/20/30 should show: {text}"
        );
        assert!(text.contains("loss"), "{text}");
    }

    #[test]
    fn a_target_that_never_answered_shows_its_error_not_just_loss() {
        let mut ui = ui(&["1.1.1.1"], 60);
        feed(&mut ui, 0, &[None, None]);
        let text = render(&mut ui, 120, 20).join("\n");
        assert!(text.contains("timeout"), "{text}");
        assert!(text.contains("100%"), "{text}");
    }

    #[test]
    fn the_trace_reaches_the_right_edge_of_the_plot() {
        let mut ui = ui(&["1.1.1.1"], 60);
        let values: Vec<Option<f64>> = (0..10).map(|i| Some(10.0 + i as f64)).collect();
        feed(&mut ui, 0, &values);
        let lines = render(&mut ui, 80, 20);
        let plotted: Vec<&String> = lines[3..16].iter().collect();
        let rightmost = plotted
            .iter()
            .filter_map(|l| {
                l.trim_end()
                    .rfind(|c: char| c != ' ' && c != '│' && c != '|')
            })
            .max()
            .unwrap_or(0);
        assert!(
            rightmost > 60,
            "the newest sample belongs at the right edge, got column {rightmost}:\n{}",
            lines.join("\n")
        );
    }

    #[test]
    fn ascii_mode_draws_nothing_outside_ascii() {
        let mut ui = ui(&["1.1.1.1", "8.8.8.8"], 60);
        ui.theme.ascii = true;
        feed(&mut ui, 0, &[Some(10.0), None, Some(12.0)]);
        feed(&mut ui, 1, &[Some(50.0), Some(55.0)]);
        let text = render(&mut ui, 100, 24).join("\n");
        let offenders: Vec<char> = text.chars().filter(|c| !c.is_ascii()).collect();
        assert!(
            offenders.is_empty(),
            "ASCII mode emitted {offenders:?} in:\n{text}"
        );
        assert!(text.contains('*'), "the trace should be drawn: {text}");
        assert!(text.contains('!'), "loss should be marked: {text}");
    }

    #[test]
    fn unicode_mode_uses_braille_for_the_trace() {
        let mut ui = ui(&["1.1.1.1"], 60);
        feed(&mut ui, 0, &[Some(10.0), Some(40.0), Some(20.0)]);
        let text = render(&mut ui, 80, 20).join("\n");
        assert!(
            text.chars().any(|c| ('\u{2800}'..='\u{28FF}').contains(&c)),
            "expected braille glyphs in:\n{text}"
        );
    }

    #[test]
    fn hiding_a_target_removes_it_from_the_chart_but_keeps_its_row() {
        let mut ui = ui(&["1.1.1.1", "8.8.8.8"], 60);
        feed(&mut ui, 0, &[Some(10.0), Some(11.0)]);
        feed(&mut ui, 1, &[Some(90.0), Some(95.0)]);

        let before = render(&mut ui, 100, 24).join("\n");
        ui.on_key(KeyCode::Char('2'), KeyModifiers::NONE);
        let after = render(&mut ui, 100, 24).join("\n");

        assert!(!ui.monitor.views[1].visible);
        assert!(after.contains("hidden"), "{after}");
        assert!(after.contains("8.8.8.8"), "the row stays listed: {after}");
        assert_ne!(before, after);
    }

    #[test]
    fn pausing_freezes_the_view_and_says_so() {
        let mut ui = ui(&["1.1.1.1"], 60);
        feed(&mut ui, 0, &[Some(10.0)]);
        ui.on_key(KeyCode::Char(' '), KeyModifiers::NONE);
        let text = render(&mut ui, 90, 20).join("\n");
        assert!(text.contains("PAUSED"), "{text}");
        assert!(ui.paused.is_some());

        ui.on_key(KeyCode::Char(' '), KeyModifiers::NONE);
        assert!(ui.paused.is_none());
    }

    #[test]
    fn a_paused_view_keeps_samples_that_would_have_aged_out() {
        let mut ui = ui(&["1.1.1.1"], 5);
        feed(&mut ui, 0, &[Some(10.0), Some(11.0)]);
        ui.on_key(KeyCode::Char(' '), KeyModifiers::NONE);
        let kept = ui.monitor.stats[0].points().len();
        render(&mut ui, 80, 20);
        assert_eq!(
            ui.monitor.stats[0].points().len(),
            kept,
            "a frozen chart must not lose the data under the cursor"
        );
    }

    #[test]
    fn reset_clears_the_statistics() {
        let mut ui = ui(&["1.1.1.1"], 60);
        feed(&mut ui, 0, &[Some(10.0), None]);
        ui.on_key(KeyCode::Char('r'), KeyModifiers::NONE);
        assert!(ui.monitor.stats[0].is_empty());
        assert_eq!(ui.monitor.reports()[0].summary.sent, 0);
    }

    #[test]
    fn the_axis_mode_keys_change_the_chart_title() {
        let mut ui = ui(&["1.1.1.1"], 60);
        feed(&mut ui, 0, &[Some(1.0), Some(100.0)]);
        ui.on_key(KeyCode::Char('l'), KeyModifiers::NONE);
        assert!(render(&mut ui, 90, 20).join("\n").contains("(log)"));
        ui.on_key(KeyCode::Char('0'), KeyModifiers::NONE);
        assert!(render(&mut ui, 90, 20).join("\n").contains("0-based"));
    }

    #[test]
    fn help_overlays_the_key_list() {
        let mut ui = ui(&["1.1.1.1"], 60);
        assert!(!render(&mut ui, 80, 24)
            .join("\n")
            .contains("reset statistics"));
        ui.on_key(KeyCode::Char('?'), KeyModifiers::NONE);
        let text = render(&mut ui, 80, 24).join("\n");
        for line in [
            "space  pause / resume",
            "r      reset statistics",
            "l      linear / log latency axis",
            "0      fit axis to data / start at zero",
            "a      unicode / ASCII drawing",
            "1-9    show or hide one target",
            "q      quit",
        ] {
            assert!(
                text.contains(line),
                "help line clipped: {line:?} in\n{text}"
            );
        }
    }

    #[test]
    fn quit_keys_are_recognised() {
        let mut ui = ui(&["1.1.1.1"], 60);
        assert!(matches!(
            ui.on_key(KeyCode::Char('q'), KeyModifiers::NONE),
            Action::Quit
        ));
        assert!(matches!(
            ui.on_key(KeyCode::Esc, KeyModifiers::NONE),
            Action::Quit
        ));
        assert!(matches!(
            ui.on_key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Action::Quit
        ));
        assert!(matches!(
            ui.on_key(KeyCode::Char('c'), KeyModifiers::NONE),
            Action::Continue
        ));
    }

    #[test]
    fn many_targets_do_not_push_the_chart_off_screen() {
        let labels: Vec<String> = (1..=20).map(|i| format!("10.0.0.{i}")).collect();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let mut ui = ui(&refs, 60);
        let lines = render(&mut ui, 100, 24);
        assert_eq!(lines.len(), 24);
        let text = lines.join("\n");
        assert!(
            text.contains("and"),
            "truncation should be announced: {text}"
        );
        assert!(text.contains("Latency"), "the chart must survive: {text}");
    }

    #[test]
    fn narrow_terminals_keep_the_loss_column_visible() {
        let mut ui = ui(&["1.1.1.1"], 60);
        feed(&mut ui, 0, &[Some(10.0), None, Some(12.0)]);
        for width in [70u16, 80, 100, 140] {
            let lines = render(&mut ui, width, 16);
            let footer = lines[lines.len() - 2].clone();
            assert!(
                footer.contains("loss") && footer.contains('%'),
                "loss must survive at width {width}: {footer:?}"
            );
            assert!(
                footer.chars().count() <= width as usize,
                "the stats line overflowed width {width}: {footer:?}"
            );
        }
    }

    #[test]
    fn a_tiny_terminal_does_not_panic() {
        let mut ui = ui(&["1.1.1.1"], 60);
        feed(&mut ui, 0, &[Some(10.0)]);
        for (w, h) in [(20, 6), (10, 10), (40, 3), (80, 1)] {
            render(&mut ui, w, h);
            ui.theme.ascii = !ui.theme.ascii;
            render(&mut ui, w, h);
        }
    }

    #[test]
    fn an_alert_is_surfaced_in_the_header() {
        let targets = vec![parse_spec("1.1.1.1").unwrap()];
        let window = Duration::from_secs(60);
        let monitor = Monitor::new(
            &targets,
            window,
            1000,
            None,
            AlertEngine::new(
                AlertConfig {
                    latency_ms: Some(50.0),
                    trigger_after: 1,
                    ..Default::default()
                },
                1,
            ),
            None,
        );
        let mut ui = Ui::new(monitor, Theme::default(), window, false, false);
        for event in ui.monitor.ingest(&Sample {
            target_idx: 0,
            seq: 1,
            at: SystemTime::now(),
            mono: Instant::now(),
            rtt_ms: Some(900.0),
            error: None,
        }) {
            ui.last_alert = Some(event.message());
        }
        let text = render(&mut ui, 120, 20).join("\n");
        assert!(text.contains("latency"), "{text}");
    }
}
