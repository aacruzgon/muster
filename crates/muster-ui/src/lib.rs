//! `muster-ui`: Muster's supervisory view (docs/ui/DESIGN.md), the first slice of the
//! Phase 4 UI built early (roadmap U1).
//!
//! - [`snapshot`] reads the API (GET only) into one value, or a file, and [`metrics`]
//!   parses `/metrics`.
//! - [`model`] works out what the screens show; [`screens`] lays them out on a
//!   [`canvas`]: terminal cells, and [`graphic`] marks where position carries meaning.
//! - [`needs_you`] tells the terminal what waits on you, with no screen of its own.
//! - [`raster`] draws a frame as a PNG; `live` draws it in a pane with kitty images.
//!
//! It reads the server with the CLI's own client and configuration (`muster::client`,
//! `muster::config`), as its own agent (`<machine>:muster-ui`, [`VIEWER`]). Your push
//! target and inbox, which the API gives only to their own agent, are read as you
//! (`<machine>:human`) on every poll, passively (`Muster-Agent-Passive`), so the server
//! doesn't record you ([`snapshot::ForYou`]). It writes one thing, and only when you ask it
//! to: your own inbox's read position, as you.

pub mod agent_detail;
pub mod attention;
pub mod canvas;
pub mod cli;
pub mod config;
pub mod debrief;
pub mod focus;
pub mod frontier;
pub mod graphic;
mod keys;
pub mod live;
pub mod markdown;
pub mod metrics;
pub mod model;
pub mod needs_you;
pub mod provenance;
pub mod raster;
pub mod roadmaps;
pub mod runs;
pub mod screens;
pub mod snapshot;
pub mod state;
pub mod theme;
pub mod words;

use std::io::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use clap::Parser as _;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use muster::client::{Client, Policy, Reads};
use muster::config::{Environment, Settings, agent_id};
use muster_core::{AgentKind, ProjectKey, TaskId};

use crate::canvas::{Canvas, Pixels};
use crate::cli::{Cli, Command, GraphicsArg, MediumArg, RenderArgs, ScreenArg, StyleArg, ThemeArg};
use crate::focus::Focus;
use crate::graphic::CellSize;
use crate::model::Model;
use crate::screens::Screen;
use crate::snapshot::{ForYou, History, Snapshot};
use crate::theme::{Mode, Style, Theme};

/// What to draw a PNG of.
#[derive(Debug, Clone)]
pub struct Render {
    /// The screen.
    pub screen: Screen,
    /// The pane's size in cells.
    pub cols: u16,
    /// The pane's size in cells.
    pub rows: u16,
    /// One cell in pixels.
    pub cell: CellSize,
    /// The theme.
    pub mode: Mode,
    /// The task view's style.
    pub style: Style,
    /// The time zone of clock times.
    pub tz: TimeZone,
    /// A task to draw as `b` in its detail shows it (`muster show`), over the screen.
    pub task: Option<TaskId>,
    /// A detail screen to draw over the screen: a task's (05) or an agent's (06).
    pub focus: Option<Focus>,
}

/// Draws what `r` names of `model` on `canvas`: a detail screen, the task as `muster
/// show` prints it, or the screen.
pub fn draw(r: &Render, model: &Model<'_>, canvas: &mut Canvas) {
    match (&r.focus, &r.task) {
        (Some(Focus::Task(id)), _) => {
            screens::task::draw(model, canvas, r.screen, id, false, 0);
        }
        (Some(Focus::Agent(agent)), _) => {
            screens::agent::draw(model, canvas, r.screen, agent, false, 0);
        }
        (Some(Focus::NeedsYou), _) => {
            screens::queue::draw(model, canvas, r.screen, false, 0);
        }
        // A snapshot has no such text, so a drawing of one says how you read it.
        (Some(Focus::Outside(id)), _) => {
            let nobody = screens::outside::Reading::Nobody;
            screens::outside::draw(model, canvas, r.screen, id, false, 0, nobody);
        }
        (None, Some(id)) => {
            screens::detail::draw(model, canvas, r.screen, id, 0);
        }
        (None, None) => screens::draw(r.screen, model, canvas),
    }
}

/// Draws `snapshot` as a PNG, as of the snapshot's own time.
///
/// # Errors
/// When the image is too large to draw, or the encoder fails.
pub fn render_png(snapshot: &Snapshot, r: &Render) -> Result<Vec<u8>, raster::RasterError> {
    render_png_with(snapshot, r, |model, canvas| draw(r, model, canvas))
}

/// [`render_png`] of what `draw` draws on `r`'s pane, for a screen as its keys have set it.
///
/// # Errors
/// As [`render_png`].
pub fn render_png_with(
    snapshot: &Snapshot,
    r: &Render,
    draw: impl FnOnce(&Model<'_>, &mut Canvas),
) -> Result<Vec<u8>, raster::RasterError> {
    let model = Model::new(snapshot, snapshot.taken_at, r.tz.clone());
    let pixels = if r.screen.is_text() || r.cols < 60 {
        Pixels::TextOnly
    } else {
        Pixels::Drawn
    };
    let theme = Theme::new(r.mode).styled(r.style);
    let mut canvas = Canvas::new(r.cols, r.rows, theme, pixels);
    draw(&model, &mut canvas);
    raster::png(&canvas.finish(), r.cell)
}

/// Runs `muster-ui` with the process's arguments and environment.
///
/// # Errors
/// What went wrong, with its context, for `main` to print.
pub fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match &cli.command {
        Some(Command::Render(args)) => render(args),
        Some(Command::Snapshot { out }) => {
            let snapshot = read_once(None, &Also::Everything)?;
            let json = serde_json::to_string_pretty(&snapshot)?;
            write_out(out, json.as_bytes())
        }
        Some(Command::NeedsYou { every }) => {
            let every = poll_every(every)?;
            let (client, _) = clients()?;
            needs_you::run(&client, every)
        }
        None => live(&cli),
    }
}

/// `--every`: at least a second.
fn poll_every(text: &str) -> anyhow::Result<Duration> {
    let every: SignedDuration = text
        .parse()
        .with_context(|| format!("--every {text} isn't a duration such as 10s"))?;
    Duration::try_from(every)
        .ok()
        .filter(|d| *d >= Duration::from_secs(1))
        .context("--every is at least 1s")
}

/// The name the view reads under: `<machine>:muster-ui`, its own agent, so its polling
/// doesn't keep `<machine>:human` looking present (PR #178's audit). It names no kind:
/// it is neither a person at a terminal nor a coding agent.
pub const VIEWER: &str = muster_core::VIEWER;

/// The pause between a request's tries while the server can't be reached, jittered by
/// half either way: longer than the CLI's, which answers a person or an agent waiting,
/// where the view just polls again.
const RETRY_PAUSE: Duration = Duration::from_millis(500);

/// The CLI's clients, from its configuration: one reading as this machine's viewer,
/// and one acting as you, `<machine>:human`, for your push target and inbox, and for what people
/// from outside wrote when you ask to read it. Its reads are passive; marking the inbox read is
/// something you did, and records you.
fn clients() -> anyhow::Result<(Client, Client)> {
    let env = Environment::from_process();
    let settings = Settings::load(&env).context("reading muster's config.toml")?;
    let identity = agent_id(settings.machine.clone(), Some(VIEWER)).context("naming the viewer")?;
    let you = agent_id(settings.machine, None).context("naming you")?;
    let policy = Policy {
        backoff: RETRY_PAUSE,
        ..Policy::default()
    };
    let viewer = Client::with_policy(
        settings.server.clone(),
        settings.token.clone(),
        identity,
        None,
        policy,
    );
    // Passive: the server doesn't record you for these reads, so polling them doesn't make
    // you look present (GitHub #218).
    let you = Client::with_policy(
        settings.server,
        settings.token,
        you,
        Some(AgentKind::Human),
        policy,
    )
    .with_reads(Reads::Passive);
    Ok((viewer, you))
}

/// What [`read_once`] reads beside what every screen shows.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Also {
    Nothing,
    /// The dependency graph's edges, and the plans that order its bands.
    Graph,
    /// The roadmaps, this project's whole.
    Roadmap(Option<ProjectKey>),
    /// What a snapshot file holds: all of these, each plan whole, and the procedures that the
    /// by-step view draws, which `render` has no form of.
    Everything,
}

/// One snapshot of the server, with what it holds for you, what `focus`'s detail screen
/// reads in full, and what `also` says.
fn read_once(focus: Option<&Focus>, also: &Also) -> anyhow::Result<Snapshot> {
    let (client, you) = clients()?;
    let now = Timestamp::now();
    let mut snapshot =
        Snapshot::fetch(&client, now, &Snapshot::empty(now)).context("reading the server")?;
    snapshot.you = Some(ForYou::fetch(&you, now));
    snapshot.history = Some(History::answer(&client, &snapshot, None));
    let wanted = match also {
        Also::Nothing => Vec::new(),
        Also::Graph => roadmaps::wanted_by_graph(&snapshot),
        Also::Everything => roadmaps::wanted_by_file(&snapshot),
        Also::Roadmap(project) => {
            let options = screens::roadmap::Options {
                open: project.clone(),
                ..screens::roadmap::Options::default()
            };
            roadmaps::wanted(&snapshot, &options.shown(&snapshot))
        }
    };
    if *also != Also::Nothing {
        let board = roadmaps::Board::of(&snapshot);
        snapshot.roadmaps = Some(roadmaps::read(&client, &board, &wanted, now, None));
    }
    if matches!(also, Also::Graph | Also::Everything) {
        let procedures_of = if *also == Also::Everything {
            runs::without_runs(&snapshot)
        } else {
            Vec::new()
        };
        let hops = frontier::HOPS;
        let read = frontier::read_all(&client, &snapshot, hops, &procedures_of, Instant::now);
        snapshot.graph = Some(read);
    }
    if let Some(focus) = focus {
        let wanted = focus::wanted(&snapshot, focus, now);
        snapshot.dossiers = Some(focus::read(&client, focus, &wanted, None, now));
    }
    Ok(snapshot)
}

fn read_snapshot(path: &Path) -> anyhow::Result<Snapshot> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

fn write_out(out: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    if out == Path::new("-") {
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(bytes)?;
        return Ok(stdout.flush()?);
    }
    std::fs::write(out, bytes).with_context(|| format!("writing {}", out.display()))
}

const fn screen(arg: ScreenArg) -> Screen {
    match arg {
        // A detail screen is drawn over the overview's tab row.
        ScreenArg::Overview | ScreenArg::Task | ScreenArg::Agent | ScreenArg::NeedsYou => {
            Screen::Overview
        }
        ScreenArg::Roadmap => Screen::Roadmap,
        ScreenArg::Graph => Screen::Graph,
        ScreenArg::Agents => Screen::Agents,
        ScreenArg::Health => Screen::Health,
        ScreenArg::Narrow => Screen::Narrow,
        ScreenArg::Inbox => Screen::Inbox,
        ScreenArg::Debrief => Screen::Debrief,
    }
}

/// The task view's style: `--style`, else `ui.toml`'s, else vivid; and where `c`
/// keeps it, when a configuration directory can be named.
///
/// A broken `ui.toml` gives vivid and its error on one line, for the caller to show.
fn style(arg: Option<StyleArg>) -> (Style, Option<std::path::PathBuf>, Option<String>) {
    let path = config::path(&Environment::from_process());
    let given = arg.map(|a| match a {
        StyleArg::Vivid => Style::Vivid,
        StyleArg::Quiet => Style::Quiet,
    });
    let (style, error) = config::chosen(given, path.as_deref());
    (style, path, error.map(|e| e.one_line()))
}

fn time_zone(name: Option<&str>) -> anyhow::Result<TimeZone> {
    match name {
        None => Ok(TimeZone::system()),
        Some("UTC") => Ok(TimeZone::UTC),
        Some(name) => TimeZone::get(name).with_context(|| format!("no time zone {name}")),
    }
}

fn render(args: &RenderArgs) -> anyhow::Result<()> {
    let (w, h) = cli::parse_size(&args.size).context("--size")?;
    let (cw, ch) = cli::parse_size(&args.cell).context("--cell")?;
    let task: Option<TaskId> = args
        .task
        .as_deref()
        .map(str::parse)
        .transpose()
        .context("--task")?;
    let focus = match args.screen {
        ScreenArg::Task => Some(Focus::Task(
            task.clone().context("render task needs --task <id>")?,
        )),
        ScreenArg::Agent => Some(Focus::Agent(
            args.agent
                .as_deref()
                .context("render agent needs --agent <machine:name>")?
                .parse()
                .context("--agent")?,
        )),
        ScreenArg::NeedsYou => Some(Focus::NeedsYou),
        _ => None,
    };
    let project: Option<ProjectKey> = args
        .project
        .as_deref()
        .map(str::parse)
        .transpose()
        .context("--project")?;
    let also = match args.screen {
        ScreenArg::Graph => Also::Graph,
        ScreenArg::Roadmap => Also::Roadmap(project.clone()),
        _ => Also::Nothing,
    };
    let snapshot = match &args.snapshot {
        Some(path) => read_snapshot(path)?,
        None => read_once(focus.as_ref(), &also)?,
    };
    let r = Render {
        screen: screen(args.screen),
        cols: w / cw,
        rows: h / ch,
        cell: CellSize {
            width: cw,
            height: ch,
        },
        mode: if args.dark { Mode::Dark } else { Mode::Light },
        style: {
            let (style, _, warning) = style(args.style);
            if let Some(warning) = warning {
                eprintln!("muster-ui: {warning}; drawing in the vivid style");
            }
            style
        },
        tz: time_zone(args.tz.as_deref())?,
        task: if focus.is_some() { None } else { task },
        focus,
    };
    let png = render_png_with(&snapshot, &r, |model, canvas| {
        if args.screen == ScreenArg::Roadmap && r.task.is_none() {
            let mut options = screens::roadmap::Options {
                open: project,
                ..screens::roadmap::Options::default()
            };
            screens::roadmap::draw_with(model, canvas, r.screen, &mut options);
        } else {
            draw(&r, model, canvas);
        }
    })?;
    write_out(&args.out, &png)
}

fn live(cli: &Cli) -> anyhow::Result<()> {
    let every = poll_every(&cli.every)?;
    let source = if let Some(path) = &cli.snapshot {
        live::Source::File(Box::new(read_snapshot(path)?))
    } else {
        let (client, you) = clients()?;
        let (focus, _) = clients()?;
        let (graph, _) = clients()?;
        let (roadmaps, _) = clients()?;
        let (_, act) = clients()?;
        // As the CLI's guard: a worker's environment is never given what strangers wrote.
        let outside = if Environment::from_process().claim.is_set() {
            None
        } else {
            Some(Box::new(clients()?.1))
        };
        live::Source::Server {
            client: Box::new(client),
            you: Box::new(you),
            every,
            focus: Box::new(focus),
            graph: Box::new(graph),
            roadmaps: Box::new(roadmaps),
            act: Box::new(act),
            outside,
        }
    };
    let (style, config, warning) = style(cli.style);
    let options = live::Options {
        screen: screen(cli.screen),
        style,
        config,
        warning,
        mode: cli.theme.map(|t| match t {
            ThemeArg::Light => Mode::Light,
            ThemeArg::Dark => Mode::Dark,
        }),
        images: match cli.images {
            GraphicsArg::Auto => live::Graphics::Auto,
            GraphicsArg::Off => live::Graphics::Off,
        },
        medium: cli.medium.map(|m| match m {
            MediumArg::File => live::Medium::TempFile,
            MediumArg::Inline => live::Medium::Inline,
        }),
        tz: TimeZone::system(),
        reads: state::path_from_process(),
    };
    live::run(source, options)
}
