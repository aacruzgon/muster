//! The two palettes of the design (docs/ui/DESIGN.md, P3): a gray base, and four
//! colours that mean something. Indigo is "waits on you", red is alarm, ochre is warn,
//! teal is an agent's voice. Nothing else on the screens has a hue, except the task
//! view's text in the vivid [`Style`]: there four syntax inks (steel, blue, plum and
//! green) set apart field labels and headings, links, code and file paths. Their hues
//! are none of the four that mean something, so decoration never reads as a warning or
//! as "needs you", and each passes 4.5:1 against the pane and both panels.

use ratatui_core::style::Color;

/// Light or dark: the wireframes' two themes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// The light theme.
    #[default]
    Light,
    /// The dark theme.
    Dark,
}

impl Mode {
    /// Its name: `light` or `dark`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

/// How much colour the task view's text has: the vivid style is the default, the
/// quiet one is the gray of the first round, kept as an option (`c` in the view,
/// `--style`, and `style` in `ui.toml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Style {
    /// Field labels, headings, links, code and paths in the syntax inks.
    #[default]
    Vivid,
    /// Gray: only what means something has a hue.
    Quiet,
}

impl Style {
    /// The other style.
    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Vivid => Self::Quiet,
            Self::Quiet => Self::Vivid,
        }
    }

    /// Its name, as `--style` and `ui.toml` spell it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Vivid => "vivid",
            Self::Quiet => "quiet",
        }
    }

    /// The style named `name`, if it is one.
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "vivid" => Some(Self::Vivid),
            "quiet" => Some(Self::Quiet),
            _ => None,
        }
    }
}

/// A colour by its role. Screens name roles; only [`Theme`] knows the values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Ink {
    /// The pane's background.
    Pane,
    /// A raised panel (the key row, a selected strip).
    Panel,
    /// A second panel tone: empty rungs, bands.
    Panel2,
    /// Rules and axes.
    Line,
    /// Stronger rules.
    Line2,
    /// Body text.
    Fg,
    /// Secondary text.
    Fg2,
    /// Tertiary text: sources, labels, what is not available yet.
    Fg3,
    /// "Waits on you".
    You,
    /// The background of something that waits on you.
    YouBg,
    /// Alarm.
    Alarm,
    /// The background of an alarm.
    AlarmBg,
    /// Warn.
    Warn,
    /// The background of a warning.
    WarnBg,
    /// An agent's voice: the orchestrator, the first responder.
    Agent,
    /// The background of an agent's voice.
    AgentBg,
    /// Syntax, for decoration only: a field's label, a section's title, a heading.
    Key,
    /// Syntax, for decoration only: a link, an address, a task's id.
    Link,
    /// Syntax, for decoration only: inline code.
    Code,
    /// Syntax, for decoration only: a file's path.
    Path,
}

/// Red, green and blue, 0–255.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    /// The colour as ratatui's cell colour.
    pub const fn cell(self) -> Color {
        Color::Rgb(self.0, self.1, self.2)
    }

    /// The colour a cell carries, if it is one of ours. ratatui's named colours are
    /// never used here.
    pub const fn of(color: Color) -> Option<Self> {
        match color {
            Color::Rgb(r, g, b) => Some(Self(r, g, b)),
            _ => None,
        }
    }
}

/// The values of every [`Ink`] in one mode, and the style the task view's text is
/// set in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    mode: Mode,
    style: Style,
}

impl Theme {
    /// The palette for `mode`, in the vivid style.
    pub const fn new(mode: Mode) -> Self {
        Self {
            mode,
            style: Style::Vivid,
        }
    }

    /// The same palette, its text in `style`.
    #[must_use]
    pub const fn styled(self, style: Style) -> Self {
        Self { style, ..self }
    }

    /// Which theme this is.
    pub const fn mode(self) -> Mode {
        self.mode
    }

    /// The style of the task view's text.
    pub const fn style(self) -> Style {
        self.style
    }

    /// The value of `ink`, from the wireframes' stylesheet (`src/wf.py`'s `STYLE`).
    pub const fn rgb(self, ink: Ink) -> Rgb {
        match self.mode {
            Mode::Light => match ink {
                Ink::Pane => Rgb(0xfb, 0xfb, 0xf9),
                Ink::Panel => Rgb(0xf2, 0xf2, 0xef),
                Ink::Panel2 => Rgb(0xe8, 0xe8, 0xe4),
                Ink::Line => Rgb(0xd7, 0xd6, 0xd0),
                Ink::Line2 => Rgb(0xb4, 0xb3, 0xac),
                Ink::Fg => Rgb(0x1c, 0x1e, 0x22),
                Ink::Fg2 => Rgb(0x5a, 0x5e, 0x66),
                Ink::Fg3 => Rgb(0x99, 0x9c, 0xa3),
                Ink::You => Rgb(0x4f, 0x46, 0xe5),
                Ink::YouBg => Rgb(0xeb, 0xea, 0xff),
                Ink::Alarm => Rgb(0xc4, 0x28, 0x2a),
                Ink::AlarmBg => Rgb(0xfd, 0xe8, 0xe8),
                Ink::Warn => Rgb(0xa8, 0x74, 0x00),
                Ink::WarnBg => Rgb(0xfb, 0xf1, 0xd6),
                Ink::Agent => Rgb(0x0a, 0x7a, 0x74),
                Ink::AgentBg => Rgb(0xdf, 0xf3, 0xf1),
                Ink::Key => Rgb(0x3f, 0x64, 0x87),
                Ink::Link => Rgb(0x15, 0x65, 0xa8),
                Ink::Code => Rgb(0xa3, 0x31, 0x7c),
                Ink::Path => Rgb(0x24, 0x6f, 0x35),
            },
            Mode::Dark => match ink {
                Ink::Pane => Rgb(0x16, 0x17, 0x1b),
                Ink::Panel => Rgb(0x1d, 0x1f, 0x24),
                Ink::Panel2 => Rgb(0x24, 0x26, 0x2c),
                Ink::Line => Rgb(0x2c, 0x2f, 0x36),
                Ink::Line2 => Rgb(0x45, 0x49, 0x52),
                Ink::Fg => Rgb(0xe7, 0xe8, 0xeb),
                Ink::Fg2 => Rgb(0xa6, 0xaa, 0xb3),
                Ink::Fg3 => Rgb(0x6c, 0x71, 0x7b),
                Ink::You => Rgb(0x9b, 0x95, 0xff),
                Ink::YouBg => Rgb(0x26, 0x24, 0x4a),
                Ink::Alarm => Rgb(0xff, 0x6b, 0x6b),
                Ink::AlarmBg => Rgb(0x3a, 0x1c, 0x1e),
                Ink::Warn => Rgb(0xe7, 0xb4, 0x3f),
                Ink::WarnBg => Rgb(0x35, 0x2a, 0x12),
                Ink::Agent => Rgb(0x43, 0xc9, 0xc0),
                Ink::AgentBg => Rgb(0x12, 0x32, 0x30),
                Ink::Key => Rgb(0x93, 0xb2, 0xd3),
                Ink::Link => Rgb(0x66, 0xa6, 0xf0),
                Ink::Code => Rgb(0xe5, 0x8a, 0xc8),
                Ink::Path => Rgb(0x80, 0xc9, 0x8c),
            },
        }
    }

    /// The value of `ink` as a cell colour.
    pub const fn cell(self, ink: Ink) -> Color {
        self.rgb(ink).cell()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG's contrast ratio of two colours.
    fn contrast(a: Rgb, b: Rgb) -> f64 {
        let lum = |c: Rgb| {
            let lin = |v: u8| {
                let v = f64::from(v) / 255.0;
                if v <= 0.040_45 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.0722_f64.mul_add(lin(c.2), 0.2126_f64.mul_add(lin(c.0), 0.7152 * lin(c.1)))
        };
        let (x, y) = (lum(a), lum(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    /// The hue of a colour in degrees.
    fn hue(colour: Rgb) -> f64 {
        let red = f64::from(colour.0);
        let green = f64::from(colour.1);
        let blue = f64::from(colour.2);
        let max = red.max(green).max(blue);
        let span = max - red.min(green).min(blue);
        let sixths = if span == 0.0 {
            0.0
        } else if (max - red).abs() < f64::EPSILON {
            ((green - blue) / span).rem_euclid(6.0)
        } else if (max - green).abs() < f64::EPSILON {
            (blue - red) / span + 2.0
        } else {
            (red - green) / span + 4.0
        };
        (60.0 * sixths).rem_euclid(360.0)
    }

    const SYNTAX: [Ink; 4] = [Ink::Key, Ink::Link, Ink::Code, Ink::Path];
    const MEANING: [Ink; 4] = [Ink::You, Ink::Alarm, Ink::Warn, Ink::Agent];

    #[test]
    fn syntax_inks_are_legible_on_the_pane_and_both_panels() {
        for mode in [Mode::Light, Mode::Dark] {
            let t = Theme::new(mode);
            for ink in SYNTAX {
                for bg in [Ink::Pane, Ink::Panel, Ink::Panel2] {
                    let ratio = contrast(t.rgb(ink), t.rgb(bg));
                    assert!(ratio >= 4.5, "{mode:?} {ink:?} on {bg:?}: {ratio:.2}");
                }
            }
        }
    }

    #[test]
    fn syntax_inks_are_no_colour_that_means_something() {
        for mode in [Mode::Light, Mode::Dark] {
            let t = Theme::new(mode);
            for ink in SYNTAX {
                for meaning in MEANING {
                    let d = (hue(t.rgb(ink)) - hue(t.rgb(meaning))).abs();
                    let d = d.min(360.0 - d);
                    assert!(d >= 30.0, "{mode:?} {ink:?} is {d:.0}° from {meaning:?}");
                }
            }
        }
    }

    #[test]
    fn styles_toggle_and_are_named() {
        assert_eq!(Style::default(), Style::Vivid);
        assert_eq!(Style::Vivid.toggled(), Style::Quiet);
        for s in [Style::Vivid, Style::Quiet] {
            assert_eq!(Style::named(s.name()), Some(s));
        }
        assert_eq!(Style::named("loud"), None);
    }
}
