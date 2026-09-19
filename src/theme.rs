use std::str::FromStr;

use anyhow::{bail, Result};
use ratatui::style::Color;
use ratatui::symbols::{border, Marker};

pub const DEFAULT_PALETTE: [Color; 6] = [
    Color::Cyan,
    Color::Magenta,
    Color::Green,
    Color::Yellow,
    Color::Blue,
    Color::LightRed,
];

/// Box-drawing characters are not representable in a non-UTF-8 terminal, so
/// ASCII mode swaps the whole frame, not just the chart glyphs.
pub const ASCII_BORDER: border::Set = border::Set {
    top_left: "+",
    top_right: "+",
    bottom_left: "+",
    bottom_right: "+",
    vertical_left: "|",
    vertical_right: "|",
    horizontal_top: "-",
    horizontal_bottom: "-",
};

#[derive(Debug, Clone)]
pub struct Theme {
    pub palette: Vec<Color>,
    pub good_ms: f64,
    pub warn_ms: f64,
    pub ascii: bool,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            palette: DEFAULT_PALETTE.to_vec(),
            good_ms: 50.0,
            warn_ms: 150.0,
            ascii: false,
        }
    }
}

impl Theme {
    pub fn color_for(&self, idx: usize) -> Color {
        if self.palette.is_empty() {
            return Color::White;
        }
        self.palette[idx % self.palette.len()]
    }

    /// Threshold colouring for a single latency reading.
    pub fn latency_color(&self, ms: f64) -> Color {
        if ms < self.good_ms {
            Color::Green
        } else if ms < self.warn_ms {
            Color::Yellow
        } else {
            Color::Red
        }
    }

    pub fn marker(&self) -> Marker {
        if self.ascii {
            Marker::Dot
        } else {
            Marker::Braille
        }
    }

    /// Separator used in panel titles.
    pub fn dash(&self) -> &'static str {
        if self.ascii {
            "-"
        } else {
            "\u{2014}"
        }
    }

    /// Marker for elided or not-yet-known values.
    pub fn ellipsis(&self) -> &'static str {
        if self.ascii {
            "..."
        } else {
            "\u{2026}"
        }
    }

    pub fn border_set(&self) -> border::Set {
        if self.ascii {
            ASCII_BORDER
        } else {
            border::PLAIN
        }
    }
}

/// Parse a colour name, `#rrggbb` value or 0-255 palette index.
pub fn parse_color(s: &str) -> Result<Color> {
    let t = s.trim();
    if let Ok(idx) = t.parse::<u8>() {
        return Ok(Color::Indexed(idx));
    }
    match Color::from_str(t) {
        Ok(c) => Ok(c),
        Err(_) => bail!("unknown colour `{s}` (try a name, #rrggbb or 0-255)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_cycles_when_there_are_more_targets_than_colours() {
        let t = Theme::default();
        assert_eq!(t.color_for(0), t.color_for(DEFAULT_PALETTE.len()));
        assert_eq!(t.color_for(1), DEFAULT_PALETTE[1]);
    }

    #[test]
    fn empty_palette_does_not_divide_by_zero() {
        let t = Theme {
            palette: Vec::new(),
            ..Theme::default()
        };
        assert_eq!(t.color_for(3), Color::White);
    }

    #[test]
    fn latency_colour_follows_configured_thresholds() {
        let t = Theme {
            good_ms: 10.0,
            warn_ms: 20.0,
            ..Theme::default()
        };
        assert_eq!(t.latency_color(9.9), Color::Green);
        assert_eq!(t.latency_color(10.0), Color::Yellow);
        assert_eq!(t.latency_color(19.9), Color::Yellow);
        assert_eq!(t.latency_color(20.0), Color::Red);
    }

    #[test]
    fn ascii_mode_avoids_non_ascii_glyphs() {
        let t = Theme {
            ascii: true,
            ..Theme::default()
        };
        let set = t.border_set();
        for glyph in [
            set.top_left,
            set.top_right,
            set.bottom_left,
            set.bottom_right,
            set.vertical_left,
            set.vertical_right,
            set.horizontal_top,
            set.horizontal_bottom,
        ] {
            assert!(glyph.is_ascii(), "border glyph {glyph:?} is not ASCII");
        }
    }

    #[test]
    fn ascii_mode_punctuation_is_ascii_too() {
        let ascii = Theme {
            ascii: true,
            ..Theme::default()
        };
        assert!(ascii.dash().is_ascii() && ascii.ellipsis().is_ascii());
        let unicode = Theme::default();
        assert!(!unicode.dash().is_ascii() && !unicode.ellipsis().is_ascii());
    }

    #[test]
    fn unicode_mode_uses_braille_for_a_continuous_line() {
        assert_eq!(Theme::default().marker(), Marker::Braille);
    }

    #[test]
    fn colours_parse_from_names_hex_and_indices() {
        assert_eq!(parse_color("cyan").unwrap(), Color::Cyan);
        assert_eq!(parse_color("  red ").unwrap(), Color::Red);
        assert_eq!(parse_color("#ff0000").unwrap(), Color::Rgb(255, 0, 0));
        assert_eq!(parse_color("42").unwrap(), Color::Indexed(42));
        assert!(parse_color("chartreuse-ish").is_err());
    }
}
