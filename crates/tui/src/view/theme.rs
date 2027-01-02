use ratatui::{buffer::Buffer, style::Color};

// The view draws in the terminal's own palette, so by default Socium has the
// colors the user gave their terminal. One accent marks Socium's own marks,
// focus, and the current choice. A named theme replaces these colors once a
// frame is drawn (`Theme::apply`), so widgets use only the constants below.
pub(crate) const BG: Color = Color::Reset;
pub(crate) const TEXT: Color = Color::Reset;
pub(crate) const MUTED: Color = Color::DarkGray;
pub(crate) const BORDER: Color = Color::DarkGray;
pub(crate) const ACCENT: Color = Color::Yellow;
/// Failures: a failed tool call or turn, and destructive confirmations.
pub(crate) const ERROR: Color = Color::Red;
/// The frame of the focused pane or open dialog; others use `BORDER`.
pub(crate) const FOCUS_BORDER: Color = Color::Reset;
/// Added and removed lines in an edit's diff preview.
pub(crate) const DIFF_ADDED: Color = Color::Green;
pub(crate) const DIFF_REMOVED: Color = Color::Red;

/// What a named theme shows in place of the terminal's colors.
struct Palette {
    background: Color,
    text: Color,
    muted: Color,
    accent: Color,
    error: Color,
    ok: Color,
}

pub(crate) struct Theme {
    pub(crate) name: &'static str,
    pub(crate) description: &'static str,
    /// `None` leaves the colors to the terminal.
    palette: Option<Palette>,
}

const fn rgb(hex: u32) -> Color {
    Color::from_u32(hex)
}

/// The themes of `/theme`; the first is the default.
pub(crate) static THEMES: [Theme; 8] = [
    Theme {
        name: "terminal",
        description: "The color scheme of your terminal",
        palette: None,
    },
    Theme {
        name: "solarized-dark",
        description: "Solarized on its dark blue-green",
        palette: Some(Palette {
            background: rgb(0x002b36),
            text: rgb(0x839496),
            muted: rgb(0x586e75),
            accent: rgb(0xb58900),
            error: rgb(0xdc322f),
            ok: rgb(0x859900),
        }),
    },
    Theme {
        name: "solarized-light",
        description: "Solarized on its cream",
        palette: Some(Palette {
            background: rgb(0xfdf6e3),
            text: rgb(0x657b83),
            muted: rgb(0x93a1a1),
            accent: rgb(0xb58900),
            error: rgb(0xdc322f),
            ok: rgb(0x859900),
        }),
    },
    Theme {
        name: "gruvbox-dark",
        description: "Gruvbox, warm on dark gray",
        palette: Some(Palette {
            background: rgb(0x282828),
            text: rgb(0xebdbb2),
            muted: rgb(0x928374),
            accent: rgb(0xfabd2f),
            error: rgb(0xfb4934),
            ok: rgb(0xb8bb26),
        }),
    },
    Theme {
        name: "everforest-dark",
        description: "Everforest, soft green on dark gray",
        palette: Some(Palette {
            background: rgb(0x2d353b),
            text: rgb(0xd3c6aa),
            muted: rgb(0x859289),
            accent: rgb(0xdbbc7f),
            error: rgb(0xe67e80),
            ok: rgb(0xa7c080),
        }),
    },
    Theme {
        name: "nord",
        description: "Nord, cool blue-gray",
        palette: Some(Palette {
            background: rgb(0x2e3440),
            text: rgb(0xd8dee9),
            // Lighter than Nord's comment gray, which is hard to read here.
            muted: rgb(0x7b88a1),
            accent: rgb(0xebcb8b),
            error: rgb(0xbf616a),
            ok: rgb(0xa3be8c),
        }),
    },
    Theme {
        name: "dracula",
        description: "Dracula, vivid on dark purple-gray",
        palette: Some(Palette {
            background: rgb(0x282a36),
            text: rgb(0xf8f8f2),
            muted: rgb(0x6272a4),
            accent: rgb(0xffb86c),
            error: rgb(0xff5555),
            ok: rgb(0x50fa7b),
        }),
    },
    Theme {
        name: "catppuccin-mocha",
        description: "Catppuccin Mocha, pastel on dark",
        palette: Some(Palette {
            background: rgb(0x1e1e2e),
            text: rgb(0xcdd6f4),
            muted: rgb(0x6c7086),
            accent: rgb(0xfab387),
            error: rgb(0xf38ba8),
            ok: rgb(0xa6e3a1),
        }),
    },
];

impl Theme {
    pub(crate) fn named(name: &str) -> Option<&'static Self> {
        THEMES.iter().find(|theme| theme.name == name)
    }

    /// Gives every cell drawn in the terminal's colors this theme's.
    pub(crate) fn apply(&self, buffer: &mut Buffer) {
        let Some(palette) = &self.palette else {
            return;
        };
        for cell in &mut buffer.content {
            cell.fg = match cell.fg {
                TEXT => palette.text,
                MUTED => palette.muted,
                ACCENT => palette.accent,
                ERROR => palette.error,
                DIFF_ADDED => palette.ok,
                other => other,
            };
            if cell.bg == BG {
                cell.bg = palette.background;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(color: Color) -> f64 {
        let Color::Rgb(r, g, b) = color else {
            panic!("{color:?} is not an RGB color");
        };
        let [r, g, b] = [r, g, b].map(|channel| {
            let value = f64::from(channel) / 255.0;
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        });
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    fn contrast(a: Color, b: Color) -> f64 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn every_named_theme_can_be_read_on_its_background() {
        for theme in &THEMES {
            let Some(palette) = &theme.palette else {
                continue;
            };
            let on_background = |color| contrast(color, palette.background);
            assert!(on_background(palette.text) >= 4.0, "{} text", theme.name);
            // Solarized's own secondary gray is the faintest, at 2.5 on cream.
            for color in [palette.muted, palette.accent, palette.error, palette.ok] {
                assert!(on_background(color) >= 2.4, "{} {color}", theme.name);
            }
        }
    }
}
