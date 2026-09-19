/// Smallest latency a logarithmic axis will show, in milliseconds.
const LOG_FLOOR: f64 = 0.001;
/// Minimum span of a linear axis so a perfectly flat trace is not magnified
/// into meaningless noise.
const MIN_SPAN_MS: f64 = 1.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bounds {
    pub min: f64,
    pub max: f64,
}

/// Vertical axis: where the data sits and how it is projected.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scale {
    pub bounds: Bounds,
    pub log: bool,
}

impl Scale {
    /// Fit an axis around the data.
    ///
    /// Autoscaling to the data is what makes a 0.2 ms LAN trace readable; a
    /// fixed zero-based axis flattens it onto the bottom row.
    pub fn fit(values: impl Iterator<Item = f64>, log: bool, zero_based: bool) -> Scale {
        let mut min = f64::INFINITY;
        let mut max = f64::NEG_INFINITY;
        for v in values.filter(|v| v.is_finite() && *v >= 0.0) {
            min = min.min(v);
            max = max.max(v);
        }

        if !min.is_finite() || !max.is_finite() {
            let bounds = if log {
                Bounds {
                    min: 0.1,
                    max: 10.0,
                }
            } else {
                Bounds {
                    min: 0.0,
                    max: 10.0,
                }
            };
            return Scale { bounds, log };
        }

        if log {
            let lo = min.max(LOG_FLOOR);
            let hi = max.max(lo * 10.0);
            return Scale {
                bounds: Bounds {
                    min: (lo / 2.0).max(LOG_FLOOR),
                    max: hi * 1.2,
                },
                log,
            };
        }

        let mut lo = if zero_based { 0.0 } else { min };
        let mut hi = max;
        if hi - lo < MIN_SPAN_MS {
            let centre = (hi + lo) / 2.0;
            lo = (centre - MIN_SPAN_MS / 2.0).max(0.0);
            hi = lo + MIN_SPAN_MS;
        }
        let pad = (hi - lo) * 0.1;
        if !zero_based {
            lo = (lo - pad).max(0.0);
        }
        hi += pad;

        Scale {
            bounds: Bounds { min: lo, max: hi },
            log,
        }
    }

    /// Project a value into the axis' own coordinate space.
    pub fn transform(&self, v: f64) -> f64 {
        if self.log {
            v.max(LOG_FLOOR).log10()
        } else {
            v
        }
    }

    fn invert(&self, v: f64) -> f64 {
        if self.log {
            10f64.powf(v)
        } else {
            v
        }
    }

    /// Axis limits in transformed space, ready for a chart widget.
    pub fn axis_bounds(&self) -> [f64; 2] {
        [
            self.transform(self.bounds.min),
            self.transform(self.bounds.max),
        ]
    }

    /// Position of a value in 0.0..=1.0, clamped to the axis.
    pub fn fraction(&self, v: f64) -> f64 {
        let [lo, hi] = self.axis_bounds();
        if (hi - lo).abs() < f64::EPSILON {
            return 0.0;
        }
        ((self.transform(v) - lo) / (hi - lo)).clamp(0.0, 1.0)
    }

    /// `n` evenly spaced tick labels, bottom first, in real milliseconds.
    pub fn labels(&self, n: usize) -> Vec<String> {
        let [lo, hi] = self.axis_bounds();
        let n = n.max(2);
        (0..n)
            .map(|i| {
                let t = lo + (hi - lo) * (i as f64 / (n - 1) as f64);
                format_ms(self.invert(t))
            })
            .collect()
    }
}

/// Latency labels need more decimals on a LAN than across an ocean.
pub fn format_ms(v: f64) -> String {
    if v >= 100.0 {
        format!("{v:.0}")
    } else if v >= 10.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.2}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellKind {
    Point,
    Line,
    Loss,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub kind: CellKind,
    pub series: usize,
}

impl Cell {
    pub fn glyph(&self) -> char {
        match self.kind {
            CellKind::Point => '*',
            CellKind::Line => '|',
            CellKind::Loss => '!',
        }
    }
}

/// One target's samples as `(x, Some(rtt) | None)`, x in the window's units.
pub type SeriesPoints = [(f64, Option<f64>)];

/// Rasterise the chart for terminals that cannot render braille.
///
/// Row 0 is the top of the plot. Later series win a contested cell, matching
/// the draw order of the unicode chart.
pub fn render_grid(
    width: usize,
    height: usize,
    series: &[&SeriesPoints],
    x_span: (f64, f64),
    scale: &Scale,
) -> Vec<Vec<Option<Cell>>> {
    let mut grid = vec![vec![None; width]; height];
    if width == 0 || height == 0 {
        return grid;
    }

    for (idx, points) in series.iter().enumerate() {
        let mut rows: Vec<Option<usize>> = vec![None; width];
        let mut losses: Vec<bool> = vec![false; width];

        for (x, y) in points.iter() {
            let Some(col) = column_of(*x, x_span, width) else {
                continue;
            };
            match y {
                Some(v) => {
                    let frac = scale.fraction(*v);
                    let row = height - 1 - ((frac * (height - 1) as f64).round() as usize);
                    rows[col] = Some(row.min(height - 1));
                }
                None => losses[col] = true,
            }
        }

        let mut prev: Option<(usize, usize)> = None;
        for col in 0..width {
            if let Some(row) = rows[col] {
                if let Some((pcol, prow)) = prev {
                    if col == pcol + 1 {
                        let (lo, hi) = if prow < row { (prow, row) } else { (row, prow) };
                        for line_row in grid.iter_mut().take(hi + 1).skip(lo) {
                            if line_row[col].is_none() {
                                line_row[col] = Some(Cell {
                                    kind: CellKind::Line,
                                    series: idx,
                                });
                            }
                        }
                    }
                }
                grid[row][col] = Some(Cell {
                    kind: CellKind::Point,
                    series: idx,
                });
                prev = Some((col, row));
            }
            // Loss is drawn last so it is never painted over by the trace.
            if losses[col] {
                grid[height - 1][col] = Some(Cell {
                    kind: CellKind::Loss,
                    series: idx,
                });
            }
        }
    }

    grid
}

fn column_of(x: f64, (x0, x1): (f64, f64), width: usize) -> Option<usize> {
    if !x.is_finite() || x < x0 || x > x1 {
        return None;
    }
    let span = x1 - x0;
    if span <= 0.0 {
        return Some(width - 1);
    }
    Some((((x - x0) / span) * (width - 1) as f64).round() as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(grid: &[Vec<Option<Cell>>]) -> Vec<String> {
        grid.iter()
            .map(|row| {
                row.iter()
                    .map(|c| c.map(|c| c.glyph()).unwrap_or(' '))
                    .collect()
            })
            .collect()
    }

    #[test]
    fn an_axis_without_data_still_has_a_usable_range() {
        let s = Scale::fit(std::iter::empty(), false, false);
        assert!(s.bounds.max > s.bounds.min);
        assert_eq!(s.fraction(0.0), 0.0);
    }

    #[test]
    fn autoscale_spreads_a_low_latency_trace_across_the_axis() {
        let s = Scale::fit([0.1, 0.2, 0.3].into_iter(), false, false);
        assert!(
            s.bounds.max < 5.0,
            "a 0.3ms trace must not use a 0..12ms axis: {s:?}"
        );
        assert!(s.fraction(0.3) > s.fraction(0.1));
    }

    #[test]
    fn zero_based_mode_pins_the_bottom_to_zero() {
        let s = Scale::fit([100.0, 110.0].into_iter(), false, true);
        assert_eq!(s.bounds.min, 0.0);
        assert!(s.fraction(0.0) == 0.0);
    }

    #[test]
    fn a_flat_trace_does_not_collapse_the_axis() {
        let s = Scale::fit(std::iter::repeat(12.0).take(10), false, false);
        assert!(s.bounds.max - s.bounds.min >= MIN_SPAN_MS);
        let f = s.fraction(12.0);
        assert!((0.0..=1.0).contains(&f) && f.is_finite());
    }

    #[test]
    fn bounds_never_go_negative() {
        let s = Scale::fit([0.05, 0.06].into_iter(), false, false);
        assert!(s.bounds.min >= 0.0);
    }

    #[test]
    fn fractions_span_the_axis_and_clamp_outside_it() {
        let s = Scale::fit([10.0, 20.0].into_iter(), false, false);
        assert_eq!(s.fraction(s.bounds.min), 0.0);
        assert_eq!(s.fraction(s.bounds.max), 1.0);
        assert_eq!(s.fraction(-5.0), 0.0);
        assert_eq!(s.fraction(1e9), 1.0);
    }

    #[test]
    fn log_mode_separates_decades_that_linear_mode_squashes() {
        let values = [1.0, 10.0, 300.0];
        let lin = Scale::fit(values.into_iter(), false, false);
        let log = Scale::fit(values.into_iter(), true, false);
        assert!(
            log.fraction(10.0) > lin.fraction(10.0) + 0.2,
            "1ms vs 10ms should be visible on a log axis: {} vs {}",
            log.fraction(10.0),
            lin.fraction(10.0)
        );
    }

    #[test]
    fn log_mode_tolerates_zero_and_tiny_values() {
        let s = Scale::fit([0.0, 5.0].into_iter(), true, false);
        assert!(s.fraction(0.0).is_finite());
        assert!(s.axis_bounds()[0].is_finite() && s.axis_bounds()[1].is_finite());
    }

    #[test]
    fn labels_run_bottom_to_top_in_real_milliseconds() {
        let s = Scale::fit([1.0, 100.0].into_iter(), true, false);
        let labels = s.labels(3);
        assert_eq!(labels.len(), 3);
        let first: f64 = labels[0].parse().unwrap();
        let last: f64 = labels[2].parse().unwrap();
        assert!(first < last, "{labels:?}");
    }

    #[test]
    fn label_precision_follows_magnitude() {
        assert_eq!(format_ms(0.25), "0.25");
        assert_eq!(format_ms(12.34), "12.3");
        assert_eq!(format_ms(250.4), "250");
    }

    #[test]
    fn a_flat_series_renders_on_a_single_row() {
        let pts: Vec<(f64, Option<f64>)> = (0..10).map(|i| (i as f64, Some(10.0))).collect();
        let scale = Scale::fit([10.0].into_iter(), false, false);
        let grid = render_grid(10, 5, &[&pts[..]], (0.0, 9.0), &scale);
        let rows_used: Vec<usize> = (0..5)
            .filter(|r| grid[*r].iter().any(|c| c.is_some()))
            .collect();
        assert_eq!(rows_used.len(), 1, "{:?}", render(&grid));
    }

    #[test]
    fn a_rising_series_climbs_the_grid() {
        let pts: Vec<(f64, Option<f64>)> =
            (0..5).map(|i| (i as f64, Some(i as f64 * 10.0))).collect();
        let scale = Scale::fit(pts.iter().filter_map(|p| p.1), false, false);
        let grid = render_grid(5, 5, &[&pts[..]], (0.0, 4.0), &scale);
        let row_of = |col: usize| (0..5).find(|r| grid[*r][col].is_some()).unwrap();
        assert!(row_of(0) > row_of(4), "later, larger samples sit higher");
    }

    #[test]
    fn loss_is_marked_on_the_bottom_row_and_not_interpolated_over() {
        let pts = [(0.0, Some(10.0)), (1.0, None), (2.0, Some(10.0))];
        let scale = Scale::fit([10.0].into_iter(), false, false);
        let grid = render_grid(3, 4, &[&pts[..]], (0.0, 2.0), &scale);
        let text = render(&grid);
        assert_eq!(grid[3][1].map(|c| c.kind), Some(CellKind::Loss), "{text:?}");
        let trace_row = (0..4).find(|r| grid[*r][0].is_some()).unwrap();
        assert!(
            grid[trace_row][1].is_none(),
            "the lost sample must leave a gap, not a bridged line: {text:?}"
        );
    }

    #[test]
    fn adjacent_samples_are_joined_so_the_trace_reads_as_a_line() {
        let pts = [(0.0, Some(1.0)), (1.0, Some(100.0))];
        let scale = Scale::fit([1.0, 100.0].into_iter(), false, false);
        let grid = render_grid(2, 8, &[&pts[..]], (0.0, 1.0), &scale);
        let filled = grid.iter().filter(|r| r[1].is_some()).count();
        assert!(
            filled > 1,
            "a steep step should be connected: {:?}",
            render(&grid)
        );
    }

    #[test]
    fn points_outside_the_window_are_dropped() {
        let pts = [(-5.0, Some(10.0)), (99.0, Some(10.0))];
        let scale = Scale::fit([10.0].into_iter(), false, false);
        let grid = render_grid(4, 4, &[&pts[..]], (0.0, 3.0), &scale);
        assert!(grid.iter().all(|r| r.iter().all(|c| c.is_none())));
    }

    #[test]
    fn a_zero_sized_plot_does_not_panic() {
        let pts = [(0.0, Some(1.0))];
        assert!(render_grid(
            0,
            0,
            &[&pts[..]],
            (0.0, 1.0),
            &Scale::fit([1.0].into_iter(), false, false)
        )
        .is_empty());
    }

    #[test]
    fn series_are_distinguishable_in_the_grid() {
        let a = [(0.0, Some(1.0))];
        let b = [(1.0, Some(1.0))];
        let scale = Scale::fit([1.0].into_iter(), false, false);
        let grid = render_grid(2, 3, &[&a[..], &b[..]], (0.0, 1.0), &scale);
        let cells: Vec<Cell> = grid.iter().flatten().flatten().copied().collect();
        assert!(cells.iter().any(|c| c.series == 0));
        assert!(cells.iter().any(|c| c.series == 1));
    }
}
