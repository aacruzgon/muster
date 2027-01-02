//! `muster-ui`'s command line.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

/// Muster's read-only supervisory view: in this pane, or as a PNG.
#[derive(Debug, Parser)]
#[command(name = "muster-ui", version, about)]
pub struct Cli {
    /// What to do; the live view in this pane when absent.
    #[command(subcommand)]
    pub command: Option<Command>,
    /// The first screen of the live view.
    #[arg(long, value_enum, default_value_t = ScreenArg::Overview)]
    pub screen: ScreenArg,
    /// The theme; the terminal's background decides when absent.
    #[arg(long, value_enum)]
    pub theme: Option<ThemeArg>,
    /// The task view's colours for this run; `ui.toml`'s `style` (which `c` in the view
    /// switches and keeps) when absent, else vivid.
    #[arg(long, value_enum)]
    pub style: Option<StyleArg>,
    /// Draw from this snapshot file instead of the server: a still view.
    #[arg(long)]
    pub snapshot: Option<PathBuf>,
    /// How often to read the server, as humantime text.
    #[arg(long, default_value = "10s")]
    pub every: String,
    /// Kitty images: `auto` draws them when the pane answers the graphics query.
    #[arg(long, value_enum, default_value_t = GraphicsArg::Auto)]
    pub images: GraphicsArg,
    /// How images reach the pane: a temporary file on this host, or inline (zlib)
    /// over another host's connection. Chosen by `SSH_CONNECTION` when absent.
    #[arg(long, value_enum)]
    pub medium: Option<MediumArg>,
}

/// A subcommand.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Draw one screen as a PNG, from a snapshot file or the server.
    Render(RenderArgs),
    /// Read the server once (GET requests only) and write the snapshot as JSON.
    Snapshot {
        /// Where to write it; `-` for standard output.
        #[arg(long)]
        out: PathBuf,
    },
    /// Tell this terminal what needs you, one Program Status record (OSC 7501) for each task
    /// that waits on a person and each failed check, until it is ended: leave it in a pane.
    NeedsYou {
        /// How often to read the server, as humantime text.
        #[arg(long, default_value = "30s")]
        every: String,
    },
}

/// `muster-ui render`.
#[derive(Debug, clap::Args)]
pub struct RenderArgs {
    /// The screen.
    #[arg(value_enum)]
    pub screen: ScreenArg,
    /// The pane's size in pixels, `WIDTHxHEIGHT`, such as `2400x1600`.
    #[arg(long)]
    pub size: String,
    /// One cell's size in pixels, `WIDTHxHEIGHT`.
    #[arg(long, default_value = "14x28")]
    pub cell: String,
    /// The dark theme.
    #[arg(long)]
    pub dark: bool,
    /// The task view's colours; `ui.toml`'s `style` when absent, else vivid.
    #[arg(long, value_enum)]
    pub style: Option<StyleArg>,
    /// The PNG to write.
    #[arg(long)]
    pub out: PathBuf,
    /// The snapshot to draw; the server, read once, when absent.
    #[arg(long)]
    pub snapshot: Option<PathBuf>,
    /// The time zone of clock times, such as `UTC` or `America/New_York`; this host's
    /// when absent.
    #[arg(long)]
    pub tz: Option<String>,
    /// The task: with `task`, its detail (05); with another screen, the task as `b` in
    /// its detail shows it, `muster show` with its Markdown set, over that screen.
    #[arg(long)]
    pub task: Option<String>,
    /// With `roadmap`, the project whose roadmap is opened, such as `app`; the list of them when
    /// absent, unless there is only one.
    #[arg(long)]
    pub project: Option<String>,
    /// The agent of `agent`'s detail (06), such as `mac:r4-notifier`.
    #[arg(long)]
    pub agent: Option<String>,
}

/// A screen by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ScreenArg {
    /// Does anything need me? (wireframes 01 and 02).
    Overview,
    /// Where each project is, or `--project`'s plan (13); its text form below 100 columns.
    Roadmap,
    /// The dependency graph's frontier (04); its text form below 100 columns.
    Graph,
    /// Each project's agents and who answers for it (12); its text form below 100
    /// columns.
    Agents,
    /// Checks and vitals (08).
    Health,
    /// The overview's narrow text form (11).
    Narrow,
    /// The inbox and the attention model (07); its text form below 100 columns.
    Inbox,
    /// The debrief, since you left (03); its text form below 100 columns.
    Debrief,
    /// A task's detail, what backs its close (05), of `--task`; its text form below 100
    /// columns.
    Task,
    /// An agent's detail (06), of `--agent`; its text form below 100 columns.
    Agent,
    /// Everything that needs you, each question whole.
    NeedsYou,
}

/// A theme by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ThemeArg {
    /// Light.
    Light,
    /// Dark.
    Dark,
}

/// The task view's style by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum StyleArg {
    /// Field labels, headings, links, code and paths in colour.
    Vivid,
    /// Gray, with colour only for what means something.
    Quiet,
}

/// Whether to draw images.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum GraphicsArg {
    /// When the pane supports them.
    Auto,
    /// Never.
    Off,
}

/// How images reach the pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MediumArg {
    /// A temporary file the terminal reads and deletes.
    File,
    /// Inline, zlib and base64.
    Inline,
}

/// Parses `WIDTHxHEIGHT`.
///
/// # Errors
/// When `text` isn't two positive whole numbers joined by `x`.
pub fn parse_size(text: &str) -> Result<(u16, u16), SizeError> {
    let (w, h) = text.split_once('x').ok_or(SizeError::NoSeparator)?;
    let w: u16 = w.trim().parse().map_err(|_| SizeError::NotANumber)?;
    let h: u16 = h.trim().parse().map_err(|_| SizeError::NotANumber)?;
    if w == 0 || h == 0 {
        return Err(SizeError::Zero);
    }
    Ok((w, h))
}

/// A size that isn't `WIDTHxHEIGHT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SizeError {
    /// No `x` between the two numbers.
    #[error("a size is WIDTHxHEIGHT, such as 2400x1600")]
    NoSeparator,
    /// A side isn't a whole number up to 65535.
    #[error("each side of a size is a whole number up to 65535")]
    NotANumber,
    /// A side is zero.
    #[error("neither side of a size may be zero")]
    Zero,
}

#[cfg(test)]
mod tests {
    use super::{SizeError, parse_size};

    #[test]
    fn sizes_parse_and_refuse() {
        assert_eq!(parse_size("2400x1600"), Ok((2400, 1600)));
        assert_eq!(parse_size("2400"), Err(SizeError::NoSeparator));
        assert_eq!(parse_size("0x10"), Err(SizeError::Zero));
        assert_eq!(parse_size("ax10"), Err(SizeError::NotANumber));
    }
}
