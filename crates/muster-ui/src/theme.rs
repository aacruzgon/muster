//! The two palettes of the design (docs/ui/DESIGN.md, P3): a gray base, and four
//! colours that mean something. Indigo is "waits on you", red is alarm, ochre is warn,
//! teal is an agent's voice. Nothing else on any screen has a hue.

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

/// The values of every [`Ink`] in one mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    mode: Mode,
}

impl Theme {
    /// The palette for `mode`.
    pub const fn new(mode: Mode) -> Self {
        Self { mode }
    }

    /// Which theme this is.
    pub const fn mode(self) -> Mode {
        self.mode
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
            },
        }
    }

    /// The value of `ink` as a cell colour.
    pub const fn cell(self, ink: Ink) -> Color {
        self.rgb(ink).cell()
    }
}
