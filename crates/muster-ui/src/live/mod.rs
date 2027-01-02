//! The live view in a pane: the screens drawn as terminal text with kitty images for
//! the marks, redrawn only on change, at most one frame in flight
//! (docs/spikes/ui-kitty-pane.md, "The chosen design").
//!
//! It follows the pane: a resize is seen at once (SIGWINCH and the in-band size report,
//! mode 2048) and a drag's sizes are drawn once they settle; the theme follows the
//! terminal's colour scheme (mode 2031), or its background asked again on focus and
//! every few seconds where the terminal doesn't report its scheme; the mouse (SGR in
//! pixels, mode 1016) clicks tabs, keys, cards and strips and highlights what it is
//! over. SIGTERM, SIGHUP and SIGINT leave as a quit does, and so does a panic on any
//! thread of its readers, which then ends the process as a failure.
//!
//! The server is read, and your read position written (`marks`), on threads of their own,
//! so no key waits on it; while it doesn't
//! answer, it is asked less often. However long the loop is held, in a write the pane
//! doesn't take say, one polled snapshot waits for it, the newest (`Waiting`).

mod cells;
mod kitty;
mod marks;
mod out;
mod outside;
mod pace;
mod paint;
mod term;

use std::collections::hash_map::DefaultHasher;
use std::fmt::Write as _;
use std::hash::{Hash as _, Hasher as _};
use std::io::Write as _;
use std::iter;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use muster::client::Client;
use muster_api::TaskView;
use muster_core::{AgentId, NoticeNumber, ProjectKey, TaskId};
use ratatui_core::buffer::Buffer;
use ratatui_core::layout::Rect;

pub use self::kitty::Medium;
use self::kitty::{Files, Images, Slot};
use self::marks::Marks;
use self::outside::Outside;
use self::pace::{ACK_WAIT, Cell, Pace};
use self::paint::{Job, Painter};
use self::term::{Asked, Input, Pane, PaneSize, Quit};
use crate::attention::Subject;
use crate::canvas::{Canvas, Frame, List, Pixels, Plan, Target};
use crate::focus::Focus;
use crate::frontier::{GraphRead, MOST_HOPS};
use crate::graphic::CellSize;
use crate::keys::{self, Does, On, QUIT};
use crate::model::{DrawnAt, Model, STALE_AFTER, stale_after};
use crate::roadmaps::{self, Board, Roadmaps, Want};
use crate::screens::roadmap::{Alone, Row, Seek};
use crate::screens::{self, Screen};
use crate::snapshot::{Answer, Dossiers, ForYou, History, Snapshot};
use crate::state::Reads;
use crate::theme::{Ink, Mode, Style, Theme};

/// Where the live view's answers come from.
#[derive(Debug)]
pub enum Source {
    /// A running `musterd`, read every `every`.
    Server {
        /// The client, reading as the viewer (`<machine>:muster-ui`).
        client: Box<Client>,
        /// The client reading as you (`<machine>:human`), passively: your push target
        /// and inbox, with every read.
        you: Box<Client>,
        /// How often to read.
        every: Duration,
        /// A third client, reading as the viewer: the detail screens' full reads, on
        /// their own thread, so a long one never holds up the poll.
        focus: Box<Client>,
        /// A fourth, reading as the viewer: the dependency graph's edges, on their own
        /// thread, only while the graph is open.
        graph: Box<Client>,
        /// Another, reading as the viewer: the roadmaps, on their own thread, only while the
        /// Roadmap tab or the graph is open.
        roadmaps: Box<Client>,
        /// A fifth, acting as you: it moves your read position when you mark notices
        /// read, the one thing the UI writes.
        act: Box<Client>,
        /// A sixth, reading as you what people from outside wrote, and only when you press its
        /// key; none in a worker's environment, where no person is.
        outside: Option<Box<Client>>,
    },
    /// A snapshot file: a still view, for review.
    File(Box<Snapshot>),
}

/// Whether to draw images.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Graphics {
    /// When the terminal answers the graphics query.
    Auto,
    /// Never: the text forms only.
    Off,
}

/// How the live view starts.
#[derive(Debug)]
pub struct Options {
    /// The first screen.
    pub screen: Screen,
    /// The theme, pinned, or none to follow the terminal's colour scheme.
    pub mode: Option<Mode>,
    /// The task view's style at start.
    pub style: Style,
    /// Where `c` keeps the style it switches to (`ui.toml`), if anywhere.
    pub config: Option<PathBuf>,
    /// Why `ui.toml` couldn't give the style, on one line: shown as a note at start.
    pub warning: Option<String>,
    /// Whether to draw images.
    pub images: Graphics,
    /// How image bytes reach the terminal, or none to choose by host.
    pub medium: Option<Medium>,
    /// The time zone of the clock.
    pub tz: TimeZone,
    /// Where the read positions are kept (`ui-read.toml`), if anywhere.
    pub reads: Option<PathBuf>,
}

/// How long to wait for the pane's replies to the start-up queries.
const PROBE_WAIT: Duration = Duration::from_millis(500);

/// How long a new pane may keep the server's default size before it is believed.
const FIRST_SIZE_WAIT: Duration = Duration::from_secs(1);

/// How long a frame waits for its images, so that they come with its text. Making a whole
/// screen's takes less unless the disk is busy; then the text is shown first, and each
/// image once it is made.
const IMAGES_WAIT: Duration = Duration::from_millis(40);

/// How often the loop looks for images that came too late for their frame.
const IMAGES_TICK: Duration = Duration::from_millis(5);

/// How often the loop looks for the server's answer to what was marked read.
const MARKS_TICK: Duration = Duration::from_millis(10);

/// How often the loop wakes with nothing to do: the clock and the ages tick each second.
const TICK: Duration = Duration::from_millis(250);

/// A drag-resize sends many sizes; one is drawn once no other has come for this long.
const SETTLE: Duration = Duration::from_millis(40);

/// ... or once this long has passed since the first undrawn one, so a slow, steady drag
/// still follows the pointer.
const HOLD: Duration = Duration::from_millis(150);

/// Where the terminal doesn't report its colour scheme, its background is asked for
/// again this often (and on focus), so the theme still follows the system's.
const BACKGROUND_POLL: Duration = Duration::from_secs(5);

/// How long a note in the key row stays.
const NOTE_FOR: Duration = Duration::from_secs(3);

/// How long the note that `ui.toml` is broken, or that a write failed, stays: long enough
/// to read why.
const WARNING_FOR: Duration = Duration::from_secs(15);

/// How many lines the wheel scrolls.
const WHEEL_LINES: i32 = 3;

/// The longest the reader waits between polls of a server that doesn't answer, unless
/// `--every` is longer.
const MOST_PAUSE: Duration = Duration::from_secs(30);

/// The most queued inputs one turn of the loop takes before it draws and reads the
/// server's answers.
const BATCH: usize = 256;

/// Asks for the background colour (OSC 11).
const ASK_BACKGROUND: &str = "\x1b]11;?\x1b\\";

/// Asks for the colour scheme (mode 2031's query, answered `CSI ? 997 ; 1|2 n`).
const ASK_SCHEME: &str = "\x1b[?996n";

/// Asks whether mouse reports come in pixels (DECRQM for mode 1016).
const ASK_PIXEL_MOUSE: &str = "\x1b[?1016$p";

/// Runs the live view until `q`, Ctrl-C or a signal. Escape never quits: it steps
/// back one level (`View::back`).
///
/// # Errors
/// When the pane can't be taken or written.
pub fn run(source: Source, options: Options) -> anyhow::Result<()> {
    let pane = Pane::enter()?;
    // The temporary image files, which a forced exit must remove: it drops nothing.
    let files = Files::default();
    let kept = files.clone();
    let quit = pane.quit(move || {
        kept.remove_all();
        // The next such report says why: the view's own trace is its main thread's.
        if let Some(mut trace) = trace_file() {
            let _ = writeln!(trace, "end: asked, but held up: left without the view");
        }
    });
    let inputs = term::reader(quit.clone());
    let mut signal = None;
    let mut reads = None;
    let mut marks = None;
    let mut result = View::start(source, options, &inputs, files).and_then(|mut view| {
        let result = view.run(&inputs, &quit);
        signal = view.signal;
        match (&result, signal) {
            _ if out::stuck() => {
                view.trace(format_args!("end: asked, but the pane takes nothing"));
            }
            _ if quit.asked() == Some(Asked::Panic) => {
                view.trace(format_args!("end: a thread panicked"));
            }
            (Err(e), _) => view.trace(format_args!("end: {e:#}")),
            (Ok(()), Some(signal)) => view.trace(format_args!("end: signal {signal}")),
            (Ok(()), None) => view.trace(format_args!("end: quit")),
        }
        // An error or a signal leaves the same way a quit does: our images deleted, then
        // the pane given back. The temporary files go when `view` drops, on a panic too.
        view.close();
        reads = Some(std::mem::take(&mut view.reads));
        marks = Some(std::mem::take(&mut view.inbox.marks));
        result
    });
    drop(pane);
    // Waits until the read positions are on the disk, and what was marked read is with the
    // server, which the pane needn't.
    drop(reads);
    drop(marks);
    // A pane given up on is the end that was asked for, not a failure; the signal that
    // asked may have come while the view was still writing.
    if out::stuck() {
        result = Ok(());
    }
    // What a thread's panic said, after the pane's last reset, where it stays.
    let panicked = quit.said_at_last();
    if let Some(said) = &panicked {
        let _ = out::write(said);
    }
    if let Some(Asked::Signal(asked)) = quit.asked() {
        signal = Some(asked);
    }
    if let Some(signal) = signal {
        // Ends the process as the signal would have, now the pane is back: whoever
        // sent it sees the status it expects. It returns only if that fails.
        let _ = signal_hook::low_level::emulate_default_handler(signal);
    }
    if panicked.is_some() && result.is_ok() {
        // A failure, ended here: `main`'s words for one would wait on a pane that reads
        // nothing.
        signal_hook::low_level::exit(1);
    }
    result
}

/// What an input asks of the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Nothing changes on screen.
    Stay,
    /// The screen changes.
    Redraw,
    /// The view ends.
    Quit,
}

/// How the theme follows the terminal.
#[derive(Debug)]
struct Follow {
    /// `--theme` was given: the theme never follows the terminal.
    pinned: bool,
    /// The terminal reports its colour scheme (mode 2031).
    scheme_reports: bool,
    /// The terminal answers OSC 11.
    background_answers: bool,
    /// When the background was last asked for.
    asked: Instant,
}

impl Follow {
    /// Whether the background is asked for on focus and every few seconds: the theme
    /// follows, but no scheme report will say when it changed.
    const fn polls(&self) -> bool {
        !self.pinned && !self.scheme_reports && self.background_answers
    }
}

/// What the loop keeps between frames.
#[derive(Debug)]
struct View {
    screen: Screen,
    text_form: bool,
    graphics: bool,
    theme: Theme,
    follow: Follow,
    tz: TimeZone,
    snapshot: Snapshot,
    /// How old an answer may be before the view stops vouching for it.
    stale_after: SignedDuration,
    /// What the poll has read since the loop last took it; none for a snapshot file.
    fresh: Option<Waiting>,
    read_now: Option<mpsc::Sender<()>>,
    size: PaneSize,
    /// When the first and the last undrawn resize came.
    resizing: Option<(Instant, Instant)>,
    shown: Option<Buffer>,
    /// The regions of the frame on screen, for the mouse.
    hot: Vec<(Rect, Target)>,
    /// The cell under the pointer.
    hover: Option<(u16, u16)>,
    /// Mouse reports come in pixels (mode 1016 is set).
    pixel_mouse: bool,
    /// The task shown as `muster show` prints it (`b` on a task's detail), and how far
    /// it is scrolled.
    opened: Option<(TaskId, u16)>,
    /// The detail screens a click or a key opened (05, 06), the last on top, each with
    /// how far its text form is scrolled; Escape closes the top one.
    details: Vec<(Focus, u16)>,
    /// Asks the focus reader to read what a detail screen shows in full.
    focus_ask: Option<mpsc::Sender<FocusAsk>>,
    /// What the focus reader read.
    focus_read: Option<Receiver<Dossiers>>,
    /// What people from outside wrote on the task whose sheet is open.
    outside: Outside,
    /// The dependency graph: what is asked of it and its reader.
    graph: GraphPane,
    /// The Roadmap tab: what is open in it, its folds, scroll and selection, and its reader.
    roadmap: RoadmapPane,
    /// The Agents tab: its grouping, folds, scroll and selection.
    team: TeamPane,
    /// The inbox: its selection, folds and scroll, and what marks it read.
    inbox: InboxPane,
    /// The first strip the agents' list shows, kept while the screen is elsewhere.
    agents_from: u16,
    /// The agents' list in the frame on screen, for the keys and the wheel.
    agents: Option<List>,
    /// The opened task's lines as last laid out.
    layout: screens::detail::Layout,
    /// What needs you, in full, as last laid out.
    queue: screens::queue::Layout,
    /// The most the sheet on top scrolls, as last drawn; no limit until it is.
    most: u16,
    /// Where the style is kept.
    config: Option<PathBuf>,
    /// When each agent was last read here.
    reads: Kept,
    images: Images,
    /// Makes the images the frame on screen is still to get.
    painter: Painter,
    pace: Pace,
    /// Writes to the pane.
    write: fn(&str) -> std::io::Result<()>,
    /// Says what time it is, for a live view.
    clock: fn() -> Timestamp,
    /// A note in the key row, and until when it shows.
    note: Option<(String, Instant)>,
    drawn_second: i64,
    signal: Option<i32>,
    trace: Option<std::fs::File>,
    /// Why the next frame is drawn in full, for the trace; none at the first.
    redraw: Option<&'static str>,
    /// The last background the pane answered, so the trace notes a change once.
    background: Option<f64>,
}

/// The Agents tab as the view keeps it.
#[derive(Debug, Default)]
struct TeamPane {
    /// Its grouping, folds, scroll and selection.
    options: screens::agents::Options,
    /// What the frame on screen holds: how far it scrolls and its rows.
    drawn: screens::agents::Drawn,
}

impl TeamPane {
    /// Moves the selection `way` rows; past either end, the lines scroll by one.
    fn select(&mut self, way: i32) -> bool {
        match beside(self.options.selected, self.drawn.rows.len(), way) {
            Some(next) => {
                self.options.selected = Some(next);
                self.options.follow = true;
                true
            }
            // The columns have lines with no row to select: past the last row the
            // right one goes on, then the left one; before the first, the reverse.
            None if way > 0 => self.scroll(way) || self.scroll_left(way),
            None => self.scroll_left(way) || self.scroll(way),
        }
    }

    /// Scrolls the lines by `lines`; whether they moved.
    fn scroll(&mut self, lines: i32) -> bool {
        scrolled(&mut self.options.from, self.drawn.most, lines)
    }

    /// Scrolls the wide form's left column by `lines`; whether it moved.
    fn scroll_left(&mut self, lines: i32) -> bool {
        let most = self.drawn.left.map_or(0, |left| left.most);
        scrolled(&mut self.options.left_from, most, lines)
    }

    /// The selected row's agent.
    fn selected(&self) -> Option<&AgentId> {
        self.drawn.rows.get(self.options.selected?)
    }
}

/// The row `way` from the `selected` one of `rows`; with none selected, down goes to the first.
/// None past either end.
fn beside(selected: Option<usize>, rows: usize, way: i32) -> Option<usize> {
    match selected {
        _ if rows == 0 => None,
        None => (way > 0).then_some(0),
        Some(at) if way > 0 => (at + 1 < rows).then_some(at + 1),
        Some(at) => at.checked_sub(1),
    }
}

/// Moves `from` by `lines`, within 0 and `most`; whether it moved.
fn scrolled(from: &mut u16, most: u16, lines: i32) -> bool {
    let next = i32::from(*from)
        .saturating_add(lines)
        .clamp(0, i32::from(most));
    let next = u16::try_from(next).unwrap_or(0);
    next != std::mem::replace(from, next)
}

/// The Roadmap tab as the view keeps it.
#[derive(Debug, Default)]
struct RoadmapPane {
    /// What is open, its folds, scroll and selection.
    options: screens::roadmap::Options,
    /// What the frame on screen holds: how far it scrolls and its rows.
    drawn: screens::roadmap::Drawn,
    /// Asks the reader for the roadmaps the screen shows.
    ask: Option<mpsc::Sender<RoadmapAsk>>,
    /// What the reader read.
    read: Option<Receiver<Answer<Roadmaps>>>,
}

impl RoadmapPane {
    fn new(
        ask: Option<mpsc::Sender<RoadmapAsk>>,
        read: Option<Receiver<Answer<Roadmaps>>>,
    ) -> Self {
        Self {
            ask,
            read,
            ..Self::default()
        }
    }

    /// Moves the selection `way` rows; past either end, the lines scroll by one.
    fn select(&mut self, way: i32) -> bool {
        match beside(self.options.selected, self.drawn.rows.len(), way) {
            Some(next) => {
                self.options.selected = Some(next);
                self.options.follow = true;
                true
            }
            None => self.scroll(way),
        }
    }

    /// Scrolls the lines by `lines`; whether they moved.
    fn scroll(&mut self, lines: i32) -> bool {
        scrolled(&mut self.options.from, self.drawn.most, lines)
    }

    /// Scrolls an open plan's left column by `lines`; whether it moved.
    fn scroll_left(&mut self, lines: i32) -> bool {
        let most = self.drawn.left.map_or(0, |left| left.most);
        scrolled(&mut self.options.left_from, most, lines)
    }

    /// Steps back a level: to the whole plan, to the plan as it is now, to the list. False where
    /// there is none.
    fn back(&mut self, several: bool) -> bool {
        let options = &mut self.options;
        if options.alone != Alone::Nothing {
            options.show_alone(Alone::Nothing);
        } else if options.at.take().is_none() {
            if options.open.is_none() || !several {
                return false;
            }
            options.leave();
        }
        true
    }
}

/// The inbox as the view keeps it.
#[derive(Debug, Default)]
struct InboxPane {
    /// Its selection, folds and scroll.
    options: screens::inbox::Options,
    /// What the frame on screen holds: its items and how far it scrolls.
    drawn: screens::inbox::Drawn,
    /// What the frame on screen asks: up to where to mark all read, if it does.
    asked: Option<NoticeNumber>,
    /// Marks it read.
    marks: Marks,
    /// The check health points at, which a notice led to, and the screen Escape goes back to
    /// from there.
    check: Option<(String, Screen)>,
}

impl InboxPane {
    fn new(marks: Marks) -> Self {
        Self {
            marks,
            ..Self::default()
        }
    }

    /// Where the selected item is among those listed, newest first. One you can't see is no
    /// selection: scrolled away, or on a pane with no room for it.
    fn at(&self) -> Option<usize> {
        let selected = self.options.selected?;
        let shown = &self.drawn.shown;
        let at = self.drawn.items.iter().position(|i| i.number == selected)?;
        // One the keys have just moved to is shown by the next frame.
        (shown.contains(&at) || (self.options.follow && !shown.is_empty())).then_some(at)
    }

    /// Selects the item at `at`, if there is one, and scrolls to it.
    fn choose(&mut self, at: Option<usize>) -> bool {
        let listed = at.filter(|_| !self.drawn.shown.is_empty());
        let Some(item) = listed.and_then(|at| self.drawn.items.get(at)) else {
            return false;
        };
        self.options.selected = Some(item.number);
        self.options.follow = true;
        self.options.landed = false;
        true
    }

    /// Moves the selection an item down, to an older one, or up; with none, down selects the
    /// first one shown, and up the last where the selection was scrolled away.
    fn select(&mut self, way: i32) -> bool {
        let next = match self.at() {
            Some(at) if way > 0 => at.checked_add(1),
            Some(at) => at.checked_sub(1),
            None if way > 0 => Some(self.drawn.shown.start),
            None => {
                let last = self.drawn.shown.end.checked_sub(1);
                last.filter(|_| self.options.selected.is_some())
            }
        };
        self.choose(next)
    }

    /// Selects the next notice to read: the oldest, then each newer one. Right after a mark
    /// the selection is on it already, and stays.
    fn next_unread(&mut self) -> bool {
        let next = match self.at() {
            Some(at) if self.options.landed => Some(at),
            Some(at) => at.checked_sub(1),
            None => self.drawn.items.len().checked_sub(1),
        };
        self.choose(next)
    }

    /// Scrolls the list by `items`; whether it moved.
    fn scroll(&mut self, items: i32) -> bool {
        let next = i32::from(self.options.from)
            .saturating_add(items)
            .clamp(0, i32::from(self.drawn.most));
        let next = u16::try_from(next).unwrap_or(0);
        self.options.follow = false;
        next != std::mem::replace(&mut self.options.from, next)
    }
}

/// The graph as the view keeps it.
#[derive(Debug, Default)]
struct GraphPane {
    /// Its hops, folds, critical path and scroll.
    options: screens::graph::Options,
    /// Asks the reader for the edges of the tasks as they are now.
    ask: Option<mpsc::Sender<GraphAsk>>,
    /// What the reader read.
    read: Option<Receiver<Answer<GraphRead>>>,
    /// The furthest the graph on screen scrolls.
    most: u16,
    /// A roadmap opened it, which Escape goes back to.
    from_plan: bool,
}

impl GraphPane {
    fn new(ask: Option<mpsc::Sender<GraphAsk>>, read: Option<Receiver<Answer<GraphRead>>>) -> Self {
        Self {
            ask,
            read,
            ..Self::default()
        }
    }
}

/// One frame's escapes and what the trace says of it.
struct Composed {
    out: String,
    /// Where it leaves the cursor, which names it ([`Pace`]).
    cell: Cell,
    size: PaneSize,
    /// Why it is drawn in full, when it is.
    full: Option<&'static str>,
    sent: usize,
    marks: usize,
    /// How long each part of it took.
    took: Took,
}

/// Where a frame's time goes, for the trace.
#[derive(Debug, Clone, Copy, Default)]
struct Took {
    /// From the snapshot to the frame's cells and marks.
    draw: Duration,
    /// What the frame waited for its images ([`IMAGES_WAIT`]).
    images: Duration,
    /// The pixels of those sent with it, on the painter's thread.
    render: Duration,
    /// Their packing there: compressing them, or writing their files.
    pack: Duration,
}

/// The terminal's identity variables the trace names: these and no others, so it never
/// holds a secret.
const TERMINAL_VARIABLES: [&str; 4] = [
    "TERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "VTE_VERSION",
];

/// The terminal's identity, as `NAME=value` for each of [`TERMINAL_VARIABLES`], `-` when
/// unset, with control characters dropped and each value cut to 64 characters.
fn terminal_identity(get: impl Fn(&str) -> Option<String>) -> String {
    TERMINAL_VARIABLES
        .iter()
        .map(|name| {
            let value = get(name).map_or_else(
                || "-".to_owned(),
                |v| v.chars().filter(|c| !c.is_control()).take(64).collect(),
            );
            format!("{name}={value}")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// How image bytes reach the terminal, `chosen` or by host, and what decided it.
fn medium(chosen: Option<Medium>) -> (Medium, &'static str) {
    let remote = std::env::var_os("SSH_CONNECTION").is_some();
    match chosen {
        Some(m) => (m, "--medium"),
        None if remote => (Medium::Inline, "SSH_CONNECTION"),
        None => (Medium::TempFile, "default"),
    }
}

impl View {
    fn start(
        source: Source,
        options: Options,
        inputs: &Receiver<(Instant, Input)>,
        files: Files,
    ) -> anyhow::Result<Self> {
        let pinned = options.mode.is_some();
        let mut probe = String::new();
        if !pinned {
            probe.push_str(ASK_BACKGROUND);
            probe.push_str(ASK_SCHEME);
        }
        probe.push_str(ASK_PIXEL_MOUSE);
        // The graphics query ends with DA1, which every terminal answers last.
        probe.push_str(kitty::PROBE);
        out::write(&probe)?;
        let mut graphics = false;
        let mut background = None;
        let mut scheme = None;
        let mut pixel_mouse = false;
        let deadline = Instant::now() + PROBE_WAIT;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match inputs.recv_timeout(left) {
                Ok((_, Input::Graphics { ok, .. })) => graphics = ok,
                Ok((_, Input::Background(l))) => background = Some(l),
                Ok((_, Input::Scheme { dark })) => scheme = Some(dark),
                Ok((_, Input::Mode { mode: 1016, set })) => pixel_mouse = set,
                Ok((_, Input::Attributes)) | Err(_) => break,
                Ok(_) => {}
            }
        }
        let (mode, chose) = options
            .mode
            .map(|m| (m, "--theme"))
            .or_else(|| background.map(|l| (luminance_mode(l), "background")))
            .or_else(|| scheme.map(|dark| (scheme_mode(dark), "scheme")))
            .unwrap_or((Mode::Light, "default"));
        // A new pane reports the server's default size until its first resize.
        let started = Instant::now();
        let mut size = term::size()?;
        while size.is_default() && started.elapsed() < FIRST_SIZE_WAIT {
            thread::sleep(Duration::from_millis(50));
            size = term::size()?;
        }
        let (medium, why) = medium(options.medium);
        let r = readers(source, Timestamp::now());
        let mut view = Self {
            screen: options.screen,
            text_form: false,
            graphics: graphics && options.images == Graphics::Auto,
            theme: Theme::new(mode).styled(options.style),
            follow: Follow {
                pinned,
                scheme_reports: scheme.is_some(),
                background_answers: background.is_some(),
                asked: Instant::now(),
            },
            tz: options.tz,
            snapshot: r.snapshot,
            stale_after: r.stale_after,
            fresh: r.fresh,
            read_now: r.read_now,
            size,
            resizing: None,
            shown: None,
            hot: Vec::new(),
            hover: None,
            pixel_mouse,
            opened: None,
            details: Vec::new(),
            focus_ask: r.focus_ask,
            focus_read: r.focus_read,
            outside: r.outside,
            graph: GraphPane::new(r.graph_ask, r.graph_read),
            roadmap: RoadmapPane::new(r.roadmap_ask, r.roadmap_read),
            team: TeamPane::default(),
            inbox: InboxPane::new(r.marks),
            agents_from: 0,
            agents: None,
            layout: screens::detail::Layout::default(),
            queue: screens::queue::Layout::default(),
            most: u16::MAX,
            config: options.config,
            reads: Kept::open(options.reads),
            images: Images::new(medium, files.clone()),
            painter: Painter::new(files),
            pace: Pace::default(),
            write: out::write,
            clock: Timestamp::now,
            note: options.warning.as_deref().map(warning_note),
            drawn_second: 0,
            signal: None,
            // A debugging aid: what the view decided and why, appended to this file.
            trace: trace_file(),
            redraw: None,
            background,
        };
        view.trace(format_args!(
            "start  graphics {graphics}  background {background:?}  scheme reports {}  pixel mouse {pixel_mouse}  {}x{} cells {}x{} px  medium {} ({why})  theme {} ({chose})  {}",
            scheme.is_some(),
            size.cols,
            size.rows,
            size.width_px,
            size.height_px,
            medium.name(),
            mode.name(),
            terminal_identity(|name| std::env::var(name).ok()),
        ));
        Ok(view)
    }

    /// Appends one line to the trace, if there is one.
    fn trace(&mut self, line: std::fmt::Arguments<'_>) {
        if let Some(trace) = &mut self.trace {
            let _ = writeln!(trace, "{line}");
        }
    }

    /// Draws the next frame in full, for `why`: every cell written, every image placed.
    fn redraw_all(&mut self, why: &'static str) {
        self.shown = None;
        self.redraw = Some(why);
    }

    fn run(&mut self, inputs: &Receiver<(Instant, Input)>, quit: &Quit) -> anyhow::Result<()> {
        let mut dirty = true;
        loop {
            if let Some(asked) = quit.asked() {
                if let Asked::Signal(signal) = asked {
                    self.signal = Some(signal);
                }
                break;
            }
            match inputs.recv_timeout(self.wait()) {
                Ok(first) => match self.take_inputs(first, inputs)? {
                    Step::Quit => break,
                    Step::Redraw => dirty = true,
                    Step::Stay => {}
                },
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            dirty |= self.take_polls();
            dirty |= self.take_marks();
            dirty |= self.outside.take();
            if let Some(rx) = &self.graph.read {
                while let Ok(read) = rx.try_recv() {
                    self.snapshot.graph = Some(read);
                    dirty = true;
                }
            }
            if let Some(rx) = &self.roadmap.read {
                while let Ok(read) = rx.try_recv() {
                    self.snapshot.roadmaps = Some(read);
                    dirty = true;
                }
            }
            if let Some(rx) = &self.focus_read {
                while let Ok(read) = rx.try_recv() {
                    self.snapshot.dossiers = Some(read);
                    dirty = true;
                }
            }
            // The size is also read each tick, for a terminal that sends neither the
            // signal nor the report.
            dirty |= self.resized(None, "tick")?;
            let second = Timestamp::now().as_second();
            if second != self.drawn_second {
                dirty = true;
            }
            if self
                .note
                .as_ref()
                .is_some_and(|(_, until)| Instant::now() >= *until)
            {
                self.note = None;
                dirty = true;
            }
            dirty |= self.say_what_was_not_kept();
            if self.follow.polls() && self.follow.asked.elapsed() >= BACKGROUND_POLL {
                self.ask_background()?;
            }
            dirty = self.send(dirty)?;
            if !dirty {
                self.drawn_second = second;
            }
        }
        Ok(())
    }

    /// Takes `first` and what has queued up behind it, up to [`BATCH`], together: a flood
    /// of reports then costs one turn's reads and one frame, not one each.
    fn take_inputs(
        &mut self,
        first: (Instant, Input),
        rest: &Receiver<(Instant, Input)>,
    ) -> anyhow::Result<Step> {
        let mut step = Step::Stay;
        for (at, input) in iter::once(first).chain(rest.try_iter()).take(BATCH) {
            match self.input(input)? {
                Step::Quit => return Ok(Step::Quit),
                Step::Redraw => {
                    self.pace.asked.get_or_insert(at);
                    step = Step::Redraw;
                }
                Step::Stay => {}
            }
        }
        Ok(step)
    }

    /// Takes what the poll has read since the last turn; true when it had read anything.
    fn take_polls(&mut self) -> bool {
        let next = self.fresh.as_ref().and_then(|waiting| take(waiting));
        let polled = next.is_some();
        if let Some(next) = next {
            self.snapshot = self.snapshot.followed_by(next);
            // A poll begun before the server moved your read position has the old one.
            if let Some(you) = &mut self.snapshot.you
                && let Some(read) = self.inbox.marks.unknown_to(you.at)
            {
                you.read_to(read);
            }
        }
        // Not of a server that just didn't answer: each read would be tried in vain.
        if polled && self.snapshot.failure.is_none() {
            // A detail screen's tasks are read again; those whose revision hasn't
            // moved are kept, so this costs nothing on a still board.
            self.ask_focus();
            self.ask_graph();
            self.ask_roadmaps();
        }
        polled
    }

    /// Takes the server's answers to what was marked read: your inbox follows each at once,
    /// not with the next poll, and one that failed is said and changes nothing. True when
    /// there was any.
    fn take_marks(&mut self) -> bool {
        let mut answered = false;
        while let Some(marked) = self.inbox.marks.answer(Timestamp::now()) {
            answered = true;
            let (said, stays) = match marked {
                Ok(read) => {
                    let count = self.snapshot.you.as_mut().map_or(0, |y| y.read_to(read));
                    // The rest of a long inbox, and what follows from the position (the
                    // debrief's events), are the next poll's to read.
                    if let Some(tx) = &self.read_now {
                        let _ = tx.send(());
                    }
                    let notices = crate::words::counted(count, "notice");
                    let said = format!("{notices} marked read, to #{read}");
                    (said, NOTE_FOR)
                }
                Err(why) => (format!("nothing marked read: {why}"), WARNING_FOR),
            };
            self.note = Some((said, Instant::now() + stays));
        }
        answered
    }

    /// Sends what may go to the pane now: the next frame when the screen is `dirty`, or the
    /// images its last one went without; or asks again whether it has parsed them. Returns
    /// whether the screen still is.
    fn send(&mut self, dirty: bool) -> anyhow::Result<bool> {
        if dirty && self.may_draw() && self.settled() {
            self.frame()?;
            return Ok(false);
        }
        // Not when everything is to be drawn again, which sends them too: after a refusal,
        // by another medium than these were made for.
        if self.painter.busy()
            && self.shown.is_some()
            && self.pace.left(false, Instant::now()).is_zero()
        {
            self.late_images()?;
        }
        if self.pace.ask_again_in(Instant::now()) == Some(Duration::ZERO) {
            let (row, col) = self.pace.cell(self.size.cols, self.size.rows);
            (self.write)(&format!("\x1b[{row};{col}H\x1b[6n"))?;
            self.pace.sent_again((row, col), Instant::now());
        }
        Ok(dirty)
    }

    /// Whether the next frame may be sent, by the pane ([`Pace::left`]) and by the images:
    /// one that answers no input waits for those still to come to the last, which it might
    /// ask for again from the first, unless everything is to be drawn again anyway.
    fn may_draw(&self) -> bool {
        self.may_draw_at(Instant::now())
    }

    /// [`Self::may_draw`], were it `now`.
    fn may_draw_at(&self, now: Instant) -> bool {
        let answers = self.pace.asked.is_some();
        let complete = self
            .painter
            .since()
            .is_none_or(|since| answers || now.saturating_duration_since(since) >= ACK_WAIT)
            || self.shown.is_none();
        complete && self.pace.left(answers, now).is_zero()
    }

    /// How long the loop may sleep: a tick, or less while a resize settles, images are
    /// being made, or a late reply is about to be asked for again or gone ahead of.
    fn wait(&self) -> Duration {
        let mut wait = self.settling();
        if self.painter.busy() {
            wait = wait.min(IMAGES_TICK);
        }
        if self.inbox.marks.waiting() || self.outside.waiting() {
            wait = wait.min(MARKS_TICK);
        }
        let now = Instant::now();
        if let Some(again) = self.pace.ask_again_in(now) {
            wait = wait.min(again.max(Duration::from_millis(1)));
            if self.pace.asked.is_some() {
                let left = self.pace.left(true, now);
                wait = wait.min(left.max(Duration::from_millis(1)));
            }
        }
        wait
    }

    /// How long until a resize has settled; a tick when there is none.
    fn settling(&self) -> Duration {
        match self.resizing {
            Some((first, last)) => {
                let settle = SETTLE.saturating_sub(last.elapsed());
                let hold = HOLD.saturating_sub(first.elapsed());
                settle.min(hold).max(Duration::from_millis(1))
            }
            None => TICK,
        }
    }

    /// Whether no resize waits to settle.
    fn settled(&self) -> bool {
        self.resizing
            .is_none_or(|(first, last)| last.elapsed() >= SETTLE || first.elapsed() >= HOLD)
    }

    /// Reads the pane's size (or takes the one reported, if it can't be read), and
    /// when it changed starts a full redraw once it settles; true when it changed.
    /// `how` says what brought it, for the trace: `signal`, `report` or `tick`.
    fn resized(&mut self, reported: Option<PaneSize>, how: &str) -> anyhow::Result<bool> {
        let size = match (term::size(), reported) {
            (Ok(size), _) | (Err(_), Some(size)) => size,
            (Err(e), None) => return Err(e.into()),
        };
        if size == self.size {
            return Ok(false);
        }
        self.size = size;
        self.trace(format_args!(
            "size {}x{} cells {}x{} px ({how})",
            size.cols, size.rows, size.width_px, size.height_px
        ));
        // Every cell is written again at the new size, and every image is placed
        // again: the old ones sit where the old layout put them.
        self.redraw_all("resize");
        let now = Instant::now();
        self.resizing = Some(self.resizing.map_or((now, now), |(first, _)| (first, now)));
        Ok(true)
    }

    fn input(&mut self, input: Input) -> anyhow::Result<Step> {
        Ok(match input {
            Input::Interrupt => Step::Quit,
            Input::Escape => self.back(),
            Input::Signal(signal) => {
                self.signal = Some(signal);
                Step::Quit
            }
            Input::CursorReport { row, col } => {
                self.pace.parsed((row, col), Instant::now());
                Step::Stay
            }
            Input::Key(k) => self.key(k),
            Input::Up => self.scroll(-1),
            Input::Down => self.scroll(1),
            Input::PageUp => self.named(Does::PageUp),
            Input::PageDown => self.named(Does::PageDown),
            Input::Home => self.named(Does::First),
            Input::End => self.named(Does::Last),
            Input::Graphics {
                ok: false,
                id,
                message,
            } => self.refused(id, &message),
            Input::Mouse { code, x, y, down } => self.mouse(code, x, y, down),
            Input::Focus(true) => {
                if self.follow.polls() {
                    self.ask_background()?;
                }
                Step::Stay
            }
            Input::Focus(false) => {
                // The pointer has left with the focus: no highlight is left behind.
                if self.hover.take().is_some() {
                    Step::Redraw
                } else {
                    Step::Stay
                }
            }
            Input::Scheme { dark } => {
                self.follow.scheme_reports = true;
                let scheme = scheme_mode(dark).name();
                if self.follow.pinned {
                    self.trace(format_args!("scheme {scheme} (theme pinned)"));
                    Step::Stay
                } else if self.follow.background_answers {
                    // The scheme changed; the background says which palette fits it.
                    self.trace(format_args!("scheme {scheme} -> asks the background"));
                    self.ask_background()?;
                    Step::Stay
                } else {
                    self.trace(format_args!("scheme {scheme} -> {scheme}"));
                    self.set_mode(scheme_mode(dark))
                }
            }
            Input::Background(l) => {
                // Polled every few seconds: only a change is worth a line.
                if self.background.is_none_or(|b| (b - l).abs() > 0.001) {
                    let chose = if self.follow.pinned {
                        "theme pinned"
                    } else {
                        luminance_mode(l).name()
                    };
                    self.trace(format_args!("background {l:.2} -> {chose}"));
                }
                self.background = Some(l);
                if self.follow.pinned {
                    Step::Stay
                } else {
                    self.set_mode(luminance_mode(l))
                }
            }
            Input::Mode { mode: 1016, set } => {
                self.pixel_mouse = set;
                Step::Stay
            }
            Input::Resized(reported) => {
                let how = if reported.is_some() {
                    "report"
                } else {
                    "signal"
                };
                if self.resized(reported, how)? {
                    Step::Redraw
                } else {
                    Step::Stay
                }
            }
            Input::Graphics { .. } | Input::Attributes | Input::Mode { .. } => Step::Stay,
        })
    }

    /// The pane refused image `id` with `message`. A refused temporary file is often
    /// on another host than the terminal's parser (a Flatpak's own `/tmp`, a container,
    /// `sudo -i` over ssh), so the images are sent inline from then on, all of them
    /// again; a refusal of an inline image leaves the text forms, so it never loops. A
    /// refusal of an image sent before the switch is one of the same frame's, and
    /// changes nothing more.
    fn refused(&mut self, id: Option<u32>, message: &str) -> Step {
        let id_text = id.map_or_else(|| "-".to_owned(), |i| i.to_string());
        if !self.graphics {
            self.trace(format_args!(
                "refused: i={id_text} {message} (text forms already)"
            ));
            return Step::Stay;
        }
        if id.is_some_and(|i| !self.images.sent_now(i)) {
            self.trace(format_args!(
                "refused: i={id_text} {message} (sent before the switch)"
            ));
            return Step::Stay;
        }
        let medium = self.images.medium();
        if medium == Medium::TempFile {
            self.images.switch(Medium::Inline);
            self.trace(format_args!(
                "refused: i={id_text} {message} -> medium temp-file -> inline"
            ));
            self.redraw_all("medium");
            return Step::Redraw;
        }
        self.trace(format_args!(
            "refused: i={id_text} {message} -> text forms ({})",
            medium.name()
        ));
        self.graphics = false;
        self.redraw_all("refusal");
        self.note = Some((
            "the pane refused an image: text forms".to_owned(),
            Instant::now() + NOTE_FOR,
        ));
        Step::Redraw
    }

    /// Escape: a no to a question, else back one level. An opened task closes; health opened
    /// from a notice returns to the inbox, a graph opened from a roadmap to that, and a roadmap to
    /// the list of them; another screen goes back to the overview; on the
    /// overview, in either form, nothing happens. It never quits, so a stray Escape (after
    /// `t`, say) can't end the view: only `q` and Ctrl-C do.
    fn back(&mut self) -> Step {
        if self.inbox.options.asks.take().is_some() || self.opened.take().is_some() {
            self.most = u16::MAX;
            Step::Redraw
        } else if self.details.pop().is_some() {
            self.most = u16::MAX;
            self.ask_focus();
            Step::Redraw
        } else if let Some((_, from)) = self.inbox.check.take() {
            self.screen = from;
            Step::Redraw
        } else if self.screen.view() == Screen::Graph && self.graph.from_plan {
            self.leave_plans_graph();
            self.screen = Screen::Roadmap;
            self.ask_roadmaps();
            Step::Redraw
        } else if self.screen.view() == Screen::Roadmap
            && self.roadmap.back(self.snapshot.projects.len() > 1)
        {
            self.ask_roadmaps();
            Step::Redraw
        } else if self.screen == Screen::Overview {
            Step::Stay
        } else {
            self.screen = Screen::Overview;
            Step::Redraw
        }
    }

    /// Asks the pane for its background; the answer comes as an input.
    fn ask_background(&mut self) -> anyhow::Result<()> {
        self.follow.asked = Instant::now();
        (self.write)(ASK_BACKGROUND)?;
        Ok(())
    }

    /// Takes `mode`'s palette; everything is drawn again, images included.
    fn set_mode(&mut self, mode: Mode) -> Step {
        if mode == self.theme.mode() {
            return Step::Stay;
        }
        self.trace(format_args!(
            "theme {} -> {}",
            self.theme.mode().name(),
            mode.name()
        ));
        self.theme = Theme::new(mode).styled(self.theme.style());
        self.redraw_all("theme");
        Step::Redraw
    }

    /// Notes what the savers couldn't keep, if they have said so since: the read positions,
    /// or the style that is still the one in use (a later `c` has made an earlier one's
    /// failure moot). Returns whether it did.
    fn say_what_was_not_kept(&mut self) -> bool {
        let note = if let Some(why) = self.reads.failure() {
            format!("read positions not kept: {why}")
        } else if let Some((style, note)) = self.reads.style_failure() {
            if style != self.theme.style() {
                return false;
            }
            note
        } else {
            return false;
        };
        self.note = Some((note, Instant::now() + NOTE_FOR));
        true
    }

    /// Switches the task view's style and keeps it in `ui.toml`, which the disk takes its
    /// time over: the note says so when it couldn't be kept, when it knows. The task stays
    /// open.
    fn toggle_style(&mut self) -> Step {
        let style = self.theme.style().toggled();
        self.theme = self.theme.styled(style);
        let note = match &self.config {
            Some(path) => {
                self.reads.keep_style(path, style);
                format!("colour: {}", style.name())
            }
            None => format!(
                "colour: {} (not kept: no configuration directory)",
                style.name()
            ),
        };
        self.note = Some((note, Instant::now() + NOTE_FOR));
        Step::Redraw
    }

    /// Acts on a mouse report.
    fn mouse(&mut self, code: u16, x: u16, y: u16, down: bool) -> Step {
        let (col, row) = self.cell_at(x, y);
        // The low bits are the button, 32 a motion; 4, 8 and 16 are Shift, Alt and
        // Ctrl, which change nothing here.
        let button = code & !(4 | 8 | 16 | 32);
        let motion = code & 32 != 0;
        match (button, motion, down) {
            (64, ..) => self.wheel(-1, col, row),
            (65, ..) => self.wheel(1, col, row),
            (_, true, _) => {
                let before = self.hovered();
                self.hover = Some((col, row));
                if self.hovered() == before {
                    Step::Stay
                } else {
                    Step::Redraw
                }
            }
            (0, false, true) => {
                let target = self
                    .hot
                    .iter()
                    .rev()
                    .find(|(area, _)| area.contains((col, row).into()))
                    .map(|(_, t)| t.clone());
                // The regions are the last frame's. Where that doesn't show the question asked
                // now, or shows one answered since, a click on it was meant for something else.
                let current = self.inbox.asked == self.inbox.options.asks;
                let target =
                    target.filter(|t| current || matches!(t, Target::Key(QUIT) | Target::Wheel(_)));
                match target {
                    Some(Target::Key(k)) => self.key(k),
                    Some(Target::Task(id)) => {
                        if self.on_roadmap() {
                            // What a click opened is where Escape comes back to.
                            self.roadmap.options.row = Some(Row::Task(id.clone()));
                            self.roadmap.options.seek = Seek::Row;
                        }
                        self.open(Focus::Task(id))
                    }
                    Some(Target::Plan(plan)) => self.plan_click(plan),
                    Some(Target::Agent(agent)) => self.open(Focus::Agent(agent)),
                    Some(Target::Notice(number)) => {
                        self.inbox.options.selected = Some(number);
                        self.inbox.options.landed = false;
                        // One that opens nothing is still what `m` marks now.
                        match self.open_notice() {
                            Step::Stay => Step::Redraw,
                            step => step,
                        }
                    }
                    Some(Target::ReadThrough(number)) => self.mark_read(number),
                    Some(Target::Wheel(way)) => self.wheel(way, col, row),
                    Some(Target::Back) => self.back(),
                    None => Step::Stay,
                }
            }
            _ => Step::Stay,
        }
    }

    /// The cell a mouse report names, 0-based: reports come in pixels when the pane
    /// said so (mode 1016), else in cells; both are 1-based.
    fn cell_at(&self, x: u16, y: u16) -> (u16, u16) {
        let (x, y) = (x.saturating_sub(1), y.saturating_sub(1));
        match self.cell() {
            Some(cell) if self.pixel_mouse => (x / cell.width.max(1), y / cell.height.max(1)),
            _ => (x, y),
        }
    }

    /// The region under the pointer.
    fn hovered(&self) -> Option<Rect> {
        let (x, y) = self.hover?;
        self.hot
            .iter()
            .rev()
            .find(|(area, _)| area.contains((x, y).into()))
            .map(|(area, _)| *area)
    }

    /// A turn of the wheel over `(col, row)`, `way` -1 up and 1 down: an opened task
    /// scrolls wherever the pointer is, the agents' list and the inbox only under it; on the
    /// Agents tab, the column under it that has more.
    fn wheel(&mut self, way: i32, col: u16, row: u16) -> Step {
        if self.on_team() {
            let over_left = self
                .team
                .drawn
                .left
                .is_some_and(|left| left.most > 0 && left.area.contains((col, row).into()));
            let moved = if over_left {
                self.team.scroll_left(way * WHEEL_LINES)
            } else {
                self.team.scroll(way * WHEEL_LINES)
            };
            return if moved { Step::Redraw } else { Step::Stay };
        }
        if self.on_roadmap() {
            let left = self.roadmap.drawn.left;
            let over_left = left.is_some_and(|l| l.most > 0 && l.area.contains((col, row).into()));
            let lines = way * WHEEL_LINES;
            let moved = if over_left {
                self.roadmap.scroll_left(lines)
            } else {
                self.roadmap.scroll(lines)
            };
            return if moved { Step::Redraw } else { Step::Stay };
        }
        if self.on_inbox() {
            let over = self.inbox.drawn.area.contains((col, row).into());
            return if over && self.inbox.scroll(way * WHEEL_LINES) {
                Step::Redraw
            } else {
                Step::Stay
            };
        }
        if self.opened.is_some() || !self.details.is_empty() || self.screen.view() == Screen::Graph
        {
            self.scroll(way * WHEEL_LINES)
        } else if self
            .agents
            .is_some_and(|list| list.area.contains((col, row).into()))
        {
            self.scroll(way)
        } else {
            Step::Stay
        }
    }

    /// Scrolls the opened task by `lines`; with none open, the agents' list, which
    /// then has the keys, by that many strips.
    fn scroll(&mut self, lines: i32) -> Step {
        let most = self.most;
        let top = match &mut self.opened {
            Some((_, scroll)) => Some(scroll),
            None => self.details.last_mut().map(|(_, scroll)| scroll),
        };
        let Some(scroll) = top else {
            if self.screen.view() == Screen::Agents {
                return if self.team.select(lines) {
                    Step::Redraw
                } else {
                    Step::Stay
                };
            }
            if self.screen.view() == Screen::Roadmap {
                return if self.roadmap.select(lines) {
                    Step::Redraw
                } else {
                    Step::Stay
                };
            }
            if self.screen.view() == Screen::Inbox {
                return if self.inbox.select(lines) {
                    Step::Redraw
                } else {
                    Step::Stay
                };
            }
            if self.screen.view() == Screen::Graph {
                let next = i32::from(self.graph.options.from)
                    .saturating_add(lines)
                    .clamp(0, i32::from(self.graph.most));
                let next = u16::try_from(next).unwrap_or(0);
                let moved = next != self.graph.options.from;
                self.graph.options.from = next;
                return if moved { Step::Redraw } else { Step::Stay };
            }
            let Some(list) = self.agents else {
                return Step::Stay;
            };
            let next = i32::from(self.agents_from)
                .saturating_add(lines)
                .clamp(0, i32::from(list.most));
            let next = u16::try_from(next).unwrap_or(0);
            if next == self.agents_from {
                return Step::Stay;
            }
            self.agents_from = next;
            return Step::Redraw;
        };
        let next = i32::from((*scroll).min(most))
            .saturating_add(lines)
            .clamp(0, i32::from(most));
        let next = u16::try_from(next).unwrap_or(0);
        if next == *scroll {
            return Step::Stay;
        }
        *scroll = next;
        Step::Redraw
    }

    /// Deletes our images from the pane. A pane that can't be written any more has
    /// nothing left to delete them from.
    fn close(&mut self) {
        let mut out = String::new();
        self.images.clear(&mut out);
        let _ = (self.write)(&out);
    }

    /// The lines a page is: what a sheet shows between its head and its key row, less the
    /// last line or two, which stay in sight.
    fn page(&self) -> i32 {
        i32::from(self.size.rows.saturating_sub(5).max(1))
    }

    /// What the keys act on: what is on top.
    fn on(&self) -> On {
        if self.inbox.options.asks.is_some() {
            On::Question
        } else if self.opened.is_some() {
            On::Brief
        } else {
            match self.details.last() {
                Some((Focus::Task(_), _)) => On::Task,
                Some((Focus::Agent(_), _)) => On::Agent,
                Some((Focus::NeedsYou, _)) => On::Queue,
                Some((Focus::Outside(_), _)) => On::Outside,
                None => On::view(self.screen),
            }
        }
    }

    /// Acts on a key, as the table the key rows are built from says ([`keys::does`]).
    fn key(&mut self, k: char) -> Step {
        match keys::does(self.on(), k) {
            Some(does) => self.act(does),
            None => Step::Stay,
        }
    }

    /// Acts on a key with a name of its own, Page Down say: where a letter does the same.
    fn named(&mut self, does: Does) -> Step {
        if keys::acts(self.on(), does) {
            self.act(does)
        } else {
            Step::Stay
        }
    }

    /// Does what a key here `does`.
    fn act(&mut self, does: Does) -> Step {
        let on = self.on();
        if let Some(through) = self.inbox.options.asks {
            return self.answer(does, through);
        }
        match does {
            Does::Quit => return Step::Quit,
            Does::Back => return self.back(),
            Does::Down => return self.scroll(1),
            Does::Up => return self.scroll(-1),
            Does::PageDown => return self.scroll(self.page()),
            Does::PageUp => return self.scroll(-self.page()),
            // As far as there is: the frame stops at the last line.
            Does::Last => return self.scroll(i32::MAX),
            Does::First => return self.scroll(i32::MIN),
            Does::Brief | Does::ItsAgent | Does::ItsTask | Does::Outside => {
                return self.detail_key(does);
            }
            // Only the task view shows the style, so only there does a key change it.
            Does::Style => return self.toggle_style(),
            Does::ByStep
            | Does::MoreHops
            | Does::FewerHops
            | Does::Critical
            | Does::Panel
            | Does::WholeGraph => return self.graph_key(does),
            Does::InGraph
            | Does::InSteps
            | Does::Drift
            | Does::Changed
            | Does::Earlier
            | Does::Later => return self.roadmap_key(does),
            Does::Expand | Does::Open if on == On::Roadmap => return self.roadmap_key(does),
            Does::Expand if on == On::Graph => return self.graph_key(does),
            Does::Expand if on == On::Overview => {
                let any = self.snapshot.tasks.iter().any(crate::runs::needs_you);
                return if any {
                    self.open(Focus::NeedsYou)
                } else {
                    Step::Stay
                };
            }
            Does::Group => return self.team_key(does),
            Does::Expand | Does::Open if on == On::Agents => return self.team_key(does),
            Does::Expand | Does::Open | Does::NextUnread | Does::ReadToHere | Does::ReadAll => {
                return self.inbox_key(does);
            }
            Does::View(screen) => {
                self.leave_plans_graph();
                self.screen = screen;
            }
            Does::ReadNow => {
                if let Some(tx) = &self.read_now {
                    // The reader is gone only when the loop is ending.
                    let _ = tx.send(());
                }
                self.ask_focus();
                self.ask_outside();
                self.ask_graph();
                self.ask_for_roadmaps(true);
                self.note = Some(("reading now".to_owned(), Instant::now() + NOTE_FOR));
                // A terminal can drop images without a word, and only you see it.
                self.redraw_all("key");
                // Reading again leaves what is open as it is.
                return Step::Redraw;
            }
            Does::TextForm => {
                self.text_form = !self.text_form;
                return Step::Redraw;
            }
            // Labels of two keys, and the question's answers, which it takes above.
            Does::Move | Does::Pages | Does::Ends | Does::Days | Does::Yes | Does::No => {
                return Step::Stay;
            }
        }
        // A view's key leaves the task and the details a click opened.
        self.opened = None;
        self.most = u16::MAX;
        self.details.clear();
        self.inbox.check = None;
        self.ask_graph();
        self.ask_roadmaps();
        Step::Redraw
    }

    /// A detail's own keys: a task as `muster show` prints it, its agent, or an agent's task.
    fn detail_key(&mut self, does: Does) -> Step {
        let next = match self.details.last().map(|(focus, _)| focus.clone()) {
            Some(Focus::Task(id)) if does == Does::Brief => {
                self.opened = Some((id, 0));
                self.most = u16::MAX;
                return Step::Redraw;
            }
            Some(Focus::Task(id)) if does == Does::Outside => Some(Focus::Outside(id)),
            Some(Focus::Task(id)) => {
                let task = self.snapshot.tasks.iter().find(|t| t.id == id);
                let holder = task.and_then(|t| crate::focus::holder(t).cloned());
                holder.map(Focus::Agent)
            }
            Some(Focus::Agent(agent)) => crate::focus::claims(&self.snapshot, &agent)
                .first()
                .map(|t| Focus::Task(t.id.clone())),
            Some(Focus::NeedsYou | Focus::Outside(_)) | None => None,
        };
        next.map_or(Step::Stay, |focus| self.open(focus))
    }

    /// Whether the inbox is what the keys act on: nothing is opened over it.
    fn on_inbox(&self) -> bool {
        self.screen.view() == Screen::Inbox && self.opened.is_none() && self.details.is_empty()
    }

    /// A key while the inbox asks whether to mark all read, up to `through`: yes, no, or a
    /// scroll through what would be marked. No other key does anything until it is answered.
    fn answer(&mut self, does: Does, through: NoticeNumber) -> Step {
        match does {
            Does::Yes | Does::Open => {
                self.inbox.options.asks = None;
                self.mark_read(through)
            }
            Does::No => self.back(),
            Does::Down => self.scroll(1),
            Does::Up => self.scroll(-1),
            Does::Quit => Step::Quit,
            _ => Step::Stay,
        }
    }

    /// The inbox's own keys: the next unread notice, what the selected one opens, how far to
    /// mark it read, and the floods.
    fn inbox_key(&mut self, does: Does) -> Step {
        let drawn = &self.inbox.drawn;
        let on_one = !matches!(does, Does::Expand | Does::ReadAll);
        if on_one && drawn.shown.is_empty() && !drawn.items.is_empty() {
            let why = "no room to list a notice: a taller pane does";
            self.note = Some((why.to_owned(), Instant::now() + NOTE_FOR));
            return Step::Redraw;
        }
        match does {
            Does::NextUnread if self.inbox.next_unread() => Step::Redraw,
            Does::NextUnread => Step::Stay,
            Does::Expand => {
                let options = &mut self.inbox.options;
                options.expand = !options.expand;
                options.follow = true;
                Step::Redraw
            }
            Does::ReadAll => match self.inbox.drawn.items.first() {
                // The position can't be moved back, so all of it waits for a yes.
                Some(newest) => {
                    self.inbox.options.asks = Some(newest.through);
                    Step::Redraw
                }
                None => Step::Stay,
            },
            _ if self.inbox.drawn.items.is_empty() => Step::Stay,
            _ => match self.inbox.at() {
                Some(at) if does == Does::ReadToHere => {
                    self.mark_read(self.inbox.drawn.items[at].through)
                }
                Some(_) => self.open_notice(),
                None => {
                    let how = "select a notice first: n, j or k, or click it";
                    self.note = Some((how.to_owned(), Instant::now() + NOTE_FOR));
                    Step::Redraw
                }
            },
        }
    }

    /// Opens what the selected notice concerns: its task's detail, health at its check, or
    /// the notices of a flood on their own.
    fn open_notice(&mut self) -> Step {
        let subject = self
            .inbox
            .at()
            .and_then(|at| self.inbox.drawn.items.get(at));
        match subject.and_then(|item| item.subject.clone()) {
            Some(Subject::Task(id)) => self.open(Focus::Task(id)),
            Some(Subject::Check(name)) => {
                self.inbox.check = Some((name, self.screen));
                self.screen = Screen::Health;
                Step::Redraw
            }
            Some(Subject::Group) => {
                self.inbox.options.expand = true;
                self.inbox.options.follow = true;
                Step::Redraw
            }
            None => Step::Stay,
        }
    }

    /// Marks your inbox read through `through`, the one thing the UI writes. The screen
    /// changes when the server has answered ([`View::take_marks`]).
    fn mark_read(&mut self, through: NoticeNumber) -> Step {
        let said = if self.inbox.marks.ask(through) {
            format!("marking read to #{through}")
        } else {
            "a snapshot file: there is no server to mark it read on".to_owned()
        };
        self.note = Some((said, Instant::now() + NOTE_FOR));
        Step::Redraw
    }

    /// Whether the Agents tab is what the keys act on: nothing is opened over it.
    fn on_team(&self) -> bool {
        self.screen.view() == Screen::Agents && self.opened.is_none() && self.details.is_empty()
    }

    /// The Agents tab's own keys: the grouping, the folds, and the selected row's agent.
    fn team_key(&mut self, does: Does) -> Step {
        let options = &mut self.team.options;
        match does {
            Does::Group => options.group = options.group.next(),
            Does::Expand => options.expand = !options.expand,
            _ => {
                return match self.team.selected().cloned() {
                    Some(agent) => self.open(Focus::Agent(agent)),
                    None => Step::Stay,
                };
            }
        }
        // The rows are others now: none stays selected, from the top.
        options.selected = None;
        options.from = 0;
        options.left_from = 0;
        Step::Redraw
    }

    /// The graph's own keys: the runs by step in its place, the hops drawn, the critical path, the panel where it isn't
    /// always there, closed work.
    fn graph_key(&mut self, does: Does) -> Step {
        use screens::graph::LaidOut;

        if does == Does::Panel && !screens::graph::panel_toggles(self.size.cols, self.pixels()) {
            return Step::Stay;
        }
        let options = &mut self.graph.options;
        if does == Does::WholeGraph {
            // The rows are others now: from the top.
            options.from = 0;
            return match options.focus.take() {
                Some(_) => Step::Redraw,
                None => Step::Stay,
            };
        }
        if does == Does::ByStep {
            options.laid_out = match options.laid_out {
                LaidOut::Links => LaidOut::Steps,
                LaidOut::Steps => LaidOut::Links,
            };
            // The rows are others now: from the top.
            options.from = 0;
            // The procedures, which only this view asks for, may not have been read.
            self.ask_graph();
            return Step::Redraw;
        }
        // The rest change the graph, which the runs by step stand in for.
        if options.laid_out == LaidOut::Steps {
            return Step::Stay;
        }
        let hops = options.hops;
        match does {
            Does::MoreHops => options.hops = hops.saturating_add(1).min(MOST_HOPS),
            Does::FewerHops => options.hops = hops.saturating_sub(1),
            Does::Critical => options.critical = !options.critical,
            Does::Panel => options.panel = !options.panel,
            _ => options.expand = !options.expand,
        }
        if options.hops > hops {
            // The closed work that far off may not have been read.
            self.ask_graph();
        }
        Step::Redraw
    }

    /// Whether the Roadmap tab is what the keys act on: nothing is opened over it.
    fn on_roadmap(&self) -> bool {
        self.screen.view() == Screen::Roadmap && self.opened.is_none() && self.details.is_empty()
    }

    /// The graph is the whole graph again, by its links, where a roadmap had opened it on a part.
    fn leave_plans_graph(&mut self) {
        if std::mem::take(&mut self.graph.from_plan) {
            self.graph.options.focus = None;
            self.graph.options.laid_out = screens::graph::LaidOut::Links;
            self.graph.options.from = 0;
        }
    }

    /// What a click on a roadmap does, and `↵` on a row of it.
    fn plan_click(&mut self, plan: Plan) -> Step {
        let options = &mut self.roadmap.options;
        match plan {
            Plan::Open(project) => options.enter(project),
            Plan::OnYou(project) => {
                options.enter(project);
                options.seek = Seek::OnYou;
            }
            Plan::Drift(project) => {
                options.enter(project);
                options.show_alone(Alone::Drift);
            }
            Plan::List => options.leave(),
            Plan::Fold(phase) => options.flip(&phase),
            Plan::All(epic) => options.show_all(&epic),
        }
        self.ask_roadmaps();
        Step::Redraw
    }

    /// The Roadmap tab's own keys: what the selected row opens and what is folded in it, the graph
    /// or the runs of its phase, the drift and the changes alone, and the days.
    fn roadmap_key(&mut self, does: Does) -> Step {
        use screens::graph::LaidOut;

        let now = if self.fresh.is_some() {
            (self.clock)()
        } else {
            self.snapshot.taken_at
        };
        let options = &mut self.roadmap.options;
        let is_open = options.project(&self.snapshot).is_some();
        let row = options.row.clone();
        match does {
            Does::Open => {
                return match row.map(|row| row.target()) {
                    Some(Target::Task(id)) => self.open(Focus::Task(id)),
                    Some(Target::Plan(plan)) => self.plan_click(plan),
                    Some(Target::Key(key)) => self.key(key),
                    _ => Step::Stay,
                };
            }
            Does::Expand => options.expand(&self.snapshot),
            // From the list, the selected project's.
            Does::Drift if !is_open => {
                return match row {
                    Some(Row::Project(project)) => self.plan_click(Plan::Drift(project)),
                    _ => Step::Stay,
                };
            }
            _ if !is_open => return Step::Stay,
            Does::Drift => options.show_alone(Alone::Drift),
            Does::Changed => {
                // The changes are of the plan as it is.
                options.at = None;
                options.show_alone(Alone::Changed);
            }
            Does::Earlier | Does::Later => {
                let way = if does == Does::Later { 1 } else { -1 };
                match options.step(&self.snapshot, now, way) {
                    Ok(true) => {}
                    Ok(false) => return Step::Stay,
                    Err(why) => {
                        self.note = Some((why, Instant::now() + NOTE_FOR));
                        return Step::Redraw;
                    }
                }
            }
            _ => {
                let Some(scope) = options.scope(&self.snapshot) else {
                    return Step::Stay;
                };
                if let Some(why) = scope.instead {
                    self.note = Some((why, Instant::now() + NOTE_FOR));
                }
                self.graph.options.focus = Some(scope.top);
                self.graph.options.laid_out = if does == Does::InSteps {
                    LaidOut::Steps
                } else {
                    LaidOut::Links
                };
                self.graph.options.from = 0;
                self.graph.from_plan = true;
                self.screen = Screen::Graph;
                self.ask_graph();
            }
        }
        self.ask_roadmaps();
        Step::Redraw
    }

    /// Asks the roadmaps' reader for what the screen shows of them: on the Roadmap tab the plan
    /// that is open and a summary of each other, and on the graph the plans that order its bands.
    /// Those whose tasks haven't changed are kept, so a still board costs nothing.
    fn ask_roadmaps(&self) {
        self.ask_for_roadmaps(false);
    }

    /// [`Self::ask_roadmaps`], and with `again` whatever has changed or not.
    fn ask_for_roadmaps(&self, again: bool) {
        let Some(tx) = &self.roadmap.ask else {
            return;
        };
        let s = &self.snapshot;
        let wanted = match self.screen.view() {
            _ if s.answered_at.is_none() => return,
            Screen::Roadmap => roadmaps::wanted(s, &self.roadmap.options.shown(s)),
            Screen::Graph => roadmaps::wanted_by_graph(s),
            _ => return,
        };
        if !wanted.is_empty() {
            // The reader is gone only when the loop is ending.
            let _ = tx.send(RoadmapAsk {
                board: Board::of(s),
                wanted,
                again,
            });
        }
    }

    /// Asks the graph reader for the edges of the tasks as they are, while the graph is
    /// open: those whose tasks haven't changed are kept, so a still board costs nothing.
    fn ask_graph(&self) {
        let Some(tx) = &self.graph.ask else {
            return;
        };
        if self.screen.view() == Screen::Graph && self.snapshot.answered_at.is_some() {
            let tasks = self.snapshot.tasks.clone();
            let procedures_of = if self.shows_steps() {
                crate::runs::without_runs(&self.snapshot)
            } else {
                Vec::new()
            };
            let hops = self.graph.options.hops;
            // The reader is gone only when the loop is ending.
            let _ = tx.send((tasks, self.snapshot.unblocked(), hops, procedures_of));
        }
    }

    /// Whether the graph's by-step view is what the pane shows: laid out, under no detail,
    /// and on a pane wide enough for any screen.
    fn shows_steps(&self) -> bool {
        self.graph.options.laid_out == screens::graph::LaidOut::Steps
            && self.opened.is_none()
            && self.details.is_empty()
            && self.size.cols >= screens::LEAST_COLS
    }

    /// Opens `focus`'s detail screen over what is shown, and asks for its full read.
    fn open(&mut self, focus: Focus) -> Step {
        self.opened = None;
        self.most = u16::MAX;
        if self.details.last().is_some_and(|(f, _)| *f == focus) {
            return Step::Stay;
        }
        // Opening what is already open further down goes back to it.
        if let Some(at) = self.details.iter().position(|(f, _)| *f == focus) {
            self.details.truncate(at + 1);
        } else {
            self.details.push((focus, 0));
        }
        self.ask_focus();
        self.ask_outside();
        Step::Redraw
    }

    /// Asks for what people from outside wrote, when its sheet is the one on top: you opened it,
    /// or asked to read now. No poll does.
    fn ask_outside(&mut self) {
        if let Some((Focus::Outside(id), _)) = self.details.last() {
            self.outside.ask(id);
        }
    }

    /// Asks the focus reader for the detail screen on top: its tasks, each at its
    /// revision now. Nothing when none is open, the poll has all it shows, or there is no server.
    fn ask_focus(&self) {
        let (Some(tx), Some((focus, _))) = (&self.focus_ask, self.details.last()) else {
            return;
        };
        if matches!(focus, Focus::NeedsYou | Focus::Outside(_)) {
            return;
        }
        let wanted = crate::focus::wanted(&self.snapshot, focus, Timestamp::now());
        // The reader is gone only when the loop is ending.
        let _ = tx.send((focus.clone(), wanted));
    }

    /// One cell's size in pixels, when the pane says.
    fn cell(&self) -> Option<CellSize> {
        let size = self.size;
        (size.width_px > 0 && size.cols > 0 && size.rows > 0).then(|| CellSize {
            width: size.width_px / size.cols,
            height: size.height_px / size.rows,
        })
    }

    /// Draws one frame: the changed cells, then the changed images, in one
    /// synchronized update, then `CSI 6n` to learn when the pane has parsed it ([`Pace`]).
    fn frame(&mut self) -> anyhow::Result<()> {
        let started = Instant::now();
        let composed = self.compose()?;
        let writing = Instant::now();
        (self.write)(&composed.out)?;
        self.trace_frame(started, writing, &composed);
        self.pace.sent(composed.cell, Instant::now());
        self.pace.asked = None;
        Ok(())
    }

    /// Ends a frame's escapes: the cursor left at the cell that names it, the synchronized
    /// update closed, and where the cursor is asked for. Returns the cell.
    fn end_frame(&mut self, out: &mut String) -> Cell {
        let (row, col) = self.pace.cell(self.size.cols, self.size.rows);
        let _ = write!(out, "\x1b[{row};{col}H\x1b[?2026l\x1b[6n");
        (row, col)
    }

    /// Sends the images made since the last frame, which it was shown without.
    fn late_images(&mut self) -> anyhow::Result<()> {
        self.painter.collect(Instant::now())?;
        let mut out = String::from("\x1b[?2026h");
        let mut took = Took::default();
        let sent = self.place(&mut out, &mut took).len();
        if sent == 0 {
            return Ok(());
        }
        let cell = self.end_frame(&mut out);
        (self.write)(&out)?;
        self.pace.sent(cell, Instant::now());
        self.trace(format_args!(
            "{sent} images late  {} bytes  render {:.1} pack {:.1}",
            out.len(),
            took.render.as_secs_f64() * 1000.0,
            took.pack.as_secs_f64() * 1000.0,
        ));
        Ok(())
    }

    /// The trace's line for a frame: its time to build and write, size, whether it was
    /// drawn in full and why, the images sent and its bytes; how long each part took; how long
    /// the pane took to parse the frame before, or how many it hasn't said it has; and how
    /// long after the input it answers it was sent, and what of that it waited before it was
    /// begun. All in milliseconds.
    fn trace_frame(&mut self, started: Instant, writing: Instant, f: &Composed) {
        if self.trace.is_none() {
            return;
        }
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let answers = self.pace.asked.map_or_else(String::new, |at| {
            format!(
                "  answers an input after {:.1} (waited {:.1})",
                ms(at.elapsed()),
                ms(started.saturating_duration_since(at)),
            )
        });
        let before = self.pace.before();
        let full = f
            .full
            .map_or_else(|| "0 full".to_owned(), |why| format!("1 full ({why})"));
        self.trace(format_args!(
            "{:.1} ms  {}x{} cells  {full}  {} of {} images sent  {} bytes  draw {:.1} images {:.1} (render {:.1} pack {:.1}) write {:.1}  {before}{answers}",
            ms(started.elapsed()),
            f.size.cols,
            f.size.rows,
            f.sent,
            f.marks,
            f.out.len(),
            ms(f.took.draw),
            ms(f.took.images),
            ms(f.took.render),
            ms(f.took.pack),
            ms(writing.elapsed()),
        ));
    }

    /// Whether the next frame may hold pixels.
    fn pixels(&self) -> Pixels {
        match self.cell() {
            Some(_) if self.graphics && !self.text_form && self.size.cols >= 60 => Pixels::Drawn,
            _ => Pixels::TextOnly,
        }
    }

    /// The escapes of the next frame, and what the trace says of it; the frame is
    /// then the one shown.
    #[expect(
        clippy::too_many_lines,
        reason = "one frame, from what is on top to the escapes, in the order it is drawn"
    )]
    fn compose(&mut self) -> anyhow::Result<Composed> {
        let started = Instant::now();
        let mut took = Took::default();
        let size = self.size;
        let cell = self.cell();
        let pixels = self.pixels();
        let screen = if self.text_form {
            self.screen.text_form()
        } else {
            self.screen
        };
        // A snapshot file is a still view, shown at its own time; the server's answers
        // are shown against the clock, so their ages keep counting: the words' each
        // second, the graphics' each minute.
        let (now, drawn_at) = if self.fresh.is_some() {
            let now = (self.clock)();
            (now, DrawnAt::minute_of(now))
        } else {
            let now = self.snapshot.taken_at;
            (now, DrawnAt::exactly(now))
        };
        if let Some((id, _)) = &self.opened {
            let id = id.clone();
            self.read_task(&id, now);
        } else if let Some((focus, _)) = self.details.last() {
            match focus.clone() {
                Focus::Task(id) => self.read_task(&id, now),
                Focus::Agent(agent) => self.read_agent(&agent, now),
                Focus::NeedsYou | Focus::Outside(_) => {}
            }
        }
        if !matches!(self.details.last(), Some((Focus::Outside(_), _))) {
            self.outside.close();
        }
        let tz = self.tz.clone();
        let mut model = Model::drawn(&self.snapshot, now, drawn_at, tz, self.stale_after);
        model.mark_unread(|agent| self.reads.reads.get(agent));
        let mut canvas = Canvas::new(size.cols, size.rows, self.theme, pixels);
        canvas.scroll_agents(self.agents_from);
        if let Some((id, scroll)) = &mut self.opened {
            let most = screens::detail::draw_with(
                &model,
                &mut canvas,
                screen,
                id,
                *scroll,
                &mut self.layout,
            );
            *scroll = (*scroll).min(most);
            self.most = most;
        } else if let Some((focus, scroll)) = self.details.last_mut() {
            let most = match focus {
                Focus::Task(id) => screens::task::draw(
                    &model,
                    &mut canvas,
                    self.screen,
                    id,
                    self.text_form,
                    *scroll,
                ),
                Focus::Agent(agent) => screens::agent::draw(
                    &model,
                    &mut canvas,
                    self.screen,
                    agent,
                    self.text_form,
                    *scroll,
                ),
                Focus::NeedsYou => screens::queue::draw_with(
                    &model,
                    &mut canvas,
                    self.screen,
                    self.text_form,
                    *scroll,
                    &mut self.queue,
                ),
                Focus::Outside(id) => screens::outside::draw(
                    &model,
                    &mut canvas,
                    self.screen,
                    id,
                    self.text_form,
                    *scroll,
                    self.outside.reading(),
                ),
            };
            *scroll = (*scroll).min(most);
            self.most = most;
        } else if screen.view() == Screen::Graph {
            // The panel describes the task under the pointer, found on the last frame.
            self.graph.options.pointed = self.hover.and_then(|(x, y)| {
                self.hot
                    .iter()
                    .rev()
                    .find(|(area, _)| area.contains((x, y).into()))
                    .and_then(|(_, target)| match target {
                        Target::Task(id) => Some(id.clone()),
                        _ => None,
                    })
            });
            let options = &mut self.graph.options;
            self.graph.most = screens::graph::draw_with(&model, &mut canvas, screen, options);
            options.from = options.from.min(self.graph.most);
        } else if screen.view() == Screen::Roadmap {
            let options = &mut self.roadmap.options;
            self.roadmap.drawn = screens::roadmap::draw_with(&model, &mut canvas, screen, options);
        } else if screen.view() == Screen::Agents {
            let options = &mut self.team.options;
            self.team.drawn = screens::agents::draw_with(&model, &mut canvas, screen, options);
        } else if screen.view() == Screen::Inbox {
            let options = &mut self.inbox.options;
            self.inbox.drawn = screens::inbox::draw_with(&model, &mut canvas, screen, options);
        } else if screen == Screen::Health {
            let pointed = self.inbox.check.as_ref().map(|(name, _)| name.as_str());
            screens::health::draw_with(&model, &mut canvas, pointed);
        } else {
            screens::draw(screen, &model, &mut canvas);
        }
        // A question wrapped over the key row has the note's rows until it is answered.
        let asked_above = screen.view() == Screen::Inbox && self.inbox.drawn.question > 0;
        if let Some((note, _)) = self.note.as_ref().filter(|_| !asked_above) {
            let address = match (&self.opened, self.details.last()) {
                (Some((id, _)), _) => format!("@task/{id}"),
                (None, Some((focus, _))) => focus.address(),
                (None, None) if screen.view() == Screen::Agents => {
                    self.team.options.group.address().to_owned()
                }
                (None, None) if screen.view() == Screen::Roadmap => {
                    self.roadmap.options.address(&self.snapshot)
                }
                (None, None) if screen.view() == Screen::Graph => self.graph.options.address(),
                (None, None) => screen.address().to_owned(),
            };
            draw_note(&mut canvas, note, &address);
        }
        if let Some((x, y)) = self.hover
            && let Some((area, _)) = canvas.target_at(x, y).cloned()
        {
            canvas.highlight(area);
        }
        let frame = canvas.finish();
        took.draw = started.elapsed();

        let mut out = String::from("\x1b[?2026h");
        let full = self
            .shown
            .is_none()
            .then(|| self.redraw.take().unwrap_or("start"));
        if full.is_some() {
            // No clear screen: every cell is written below, inside the same
            // synchronized update, so the pane never shows a blank frame.
            self.images.clear(&mut out);
        }
        cells::draw(&mut out, self.shown.as_ref(), &frame.cells);
        let sent = if let Some(cell) = cell {
            self.marks(&mut out, &frame, cell, &mut took)?
        } else {
            self.painter.want(Vec::new());
            self.images.clear(&mut out);
            0
        };
        let at = self.end_frame(&mut out);
        self.resizing = None;
        let marks = frame.marks.len();
        self.hot = frame.hot;
        // Drawing the inbox drops a question it has no room for.
        self.inbox.asked = self.inbox.options.asks;
        self.agents = frame.agents;
        if let Some(list) = frame.agents {
            // A shorter list, or a taller pane, ends the scroll sooner.
            self.agents_from = list.first;
        }
        self.shown = Some(frame.cells);
        Ok(Composed {
            out,
            cell: at,
            size,
            full,
            sent,
            marks,
            took,
        })
    }

    /// Reads the holder of the opened task `id` up to its newest note (or `now`, when
    /// it has none), and keeps that when it moved. A task no one holds reads no agent.
    fn read_task(&mut self, id: &TaskId, now: Timestamp) {
        let Some(claim) = self
            .snapshot
            .tasks
            .iter()
            .filter(|t| t.id == *id)
            .find_map(|t| t.claim.as_ref())
        else {
            return;
        };
        // Only notes this poll read move the position: not an earlier poll's, which may
        // not be all there is, nor those of a task whose notes weren't read at all.
        let detail = self.snapshot.details.iter().find(|d| d.task.id == *id);
        let Some(detail) = detail.filter(|_| !self.snapshot.busy_notes.contains_key(id)) else {
            return;
        };
        let newest = detail
            .notes
            .as_ref()
            .and_then(|notes| notes.iter().map(|n| n.created_at).max());
        self.reads.mark(&claim.agent, newest.unwrap_or(now), now);
    }

    /// Reads agent `agent` up to its task's newest note (or `now`, with none): its detail
    /// shows them all.
    fn read_agent(&mut self, agent: &AgentId, now: Timestamp) {
        let newest = crate::focus::claims(&self.snapshot, agent)
            .first()
            .and_then(|t| self.snapshot.details.iter().find(|d| d.task.id == t.id))
            .and_then(|d| d.notes.as_ref())
            .and_then(|notes| notes.iter().map(|n| n.created_at).max());
        self.reads.mark(agent, newest.unwrap_or(now), now);
    }

    /// The marks as images: each sent only when its pixels or place changed, and those
    /// not made within [`IMAGES_WAIT`] later ([`View::late_images`]). Until then what an
    /// input replaced is gone, while an image the clock or a poll changes stays as it was.
    /// Returns how many were sent.
    fn marks(
        &mut self,
        out: &mut String,
        frame: &Frame,
        cell: CellSize,
        took: &mut Took,
    ) -> anyhow::Result<usize> {
        let mut keep = Vec::with_capacity(frame.marks.len());
        let mut jobs = Vec::new();
        for mark in &frame.marks {
            let a = mark.area;
            let slot = (a.x, a.y, a.width, a.height);
            let w = a.width.saturating_mul(cell.width);
            let h = a.height.saturating_mul(cell.height);
            let mut hasher = DefaultHasher::new();
            format!("{:?}{:?}{w}x{h}{:?}", mark.graphic, mark.bg, frame.theme).hash(&mut hasher);
            let hash = hasher.finish();
            if self.images.shows(slot, hash) {
                keep.push(slot);
                continue;
            }
            // What the slot keeps until this one is made, and needn't be sent again.
            let shown = if self.pace.asked.is_none() {
                keep.push(slot);
                self.images.pixels(slot)
            } else {
                None
            };
            jobs.push(Job {
                key: (slot, hash),
                graphic: mark.graphic.clone(),
                bg: mark.bg,
                theme: frame.theme,
                size: (w, h),
                cell,
                medium: self.images.medium(),
                shown,
            });
        }
        let began = Instant::now();
        self.painter.want(jobs);
        self.painter.collect(began + IMAGES_WAIT)?;
        took.images = began.elapsed();
        let placed = self.place(out, took);
        keep.extend(&placed);
        self.images.retain(out, &keep);
        Ok(placed.len())
    }

    /// Places the images made and not placed yet, but for those whose pixels are there
    /// already; returns where.
    fn place(&mut self, out: &mut String, took: &mut Took) -> Vec<Slot> {
        let made = self.painter.take();
        let mut placed = Vec::with_capacity(made.len());
        for ((slot, hash), image) in made {
            took.render += image.render;
            took.pack += image.pack;
            if let Some(packed) = &image.packed {
                let hashes = (hash, image.pixels);
                self.images.show(out, slot, hashes, packed, image.size);
                placed.push(slot);
            } else {
                self.images.same(slot, hash);
            }
        }
        placed
    }
}

/// The read positions, where they are kept, and whether keeping them has failed; and the
/// style `c` chose, which is kept the same way.
#[derive(Debug)]
struct Kept {
    reads: Reads,
    path: Option<PathBuf>,
    /// Writes them, once one has moved.
    saver: Option<Saver<(Reads, Timestamp), String>>,
    /// Writes the style, once `c` has chosen one.
    style: Option<Saver<(PathBuf, Style), (Style, String)>>,
    /// How it writes the style: a test holds it.
    write_style: fn(&Path, Style) -> Result<(), String>,
    /// A failure is said once, not each time.
    failed: bool,
}

impl Default for Kept {
    fn default() -> Self {
        Self {
            reads: Reads::default(),
            path: None,
            saver: None,
            style: None,
            write_style: |path, style| {
                crate::config::save_style(path, style).map_err(|e| e.to_string())
            },
            failed: false,
        }
    }
}

/// A thread that writes what it is asked to keep. A write ends with a flush of the disk,
/// which a busy one takes its time over, so the loop doesn't wait for it.
#[derive(Debug)]
struct Saver<T, E> {
    ask: mpsc::Sender<T>,
    failures: Receiver<E>,
    thread: thread::JoinHandle<()>,
}

impl<T: Send + 'static, E: Send + 'static> Saver<T, E> {
    /// Starts the thread, which has `save` keep what it is asked to; `save` says why it
    /// couldn't.
    fn start(mut save: impl FnMut(T) -> Result<(), E> + Send + 'static) -> Self {
        let (ask, asked) = mpsc::channel::<T>();
        let (tx, failures) = mpsc::channel();
        let thread = thread::spawn(move || {
            while let Ok(mut next) = asked.recv() {
                // Each holds all there is to keep: the newest says it all.
                while let Ok(newer) = asked.try_recv() {
                    next = newer;
                }
                if let Err(why) = save(next) {
                    let _ = tx.send(why);
                }
            }
        });
        Self {
            ask,
            failures,
            thread,
        }
    }

    /// Ends the thread once it has kept what it was asked to.
    fn finish(self) {
        drop(self.ask);
        let _ = self.thread.join();
    }
}

impl Kept {
    /// The positions kept at `path`, if it names a file.
    fn open(path: Option<PathBuf>) -> Self {
        let mut kept = Self::default();
        kept.reads = path.as_deref().map(Reads::load).unwrap_or_default();
        kept.path = path;
        kept
    }

    /// Reads `agent` up to `at` and, when that moved it, has the positions kept as of
    /// `now`.
    fn mark(&mut self, agent: &muster_core::AgentId, at: Timestamp, now: Timestamp) {
        if !self.reads.mark(agent, at) {
            return;
        }
        let Some(path) = &self.path else {
            return;
        };
        self.reads.prune(now);
        let path = path.clone();
        let saver = self.saver.get_or_insert_with(|| {
            Saver::start(move |(mut reads, now): (Reads, Timestamp)| {
                held_for_a_test();
                reads.save(&path, now).map_err(|e| e.to_string())
            })
        });
        // The thread ends only with the view.
        let _ = saver.ask.send((self.reads.clone(), now));
    }

    /// Has `style` kept in the file at `path`.
    fn keep_style(&mut self, path: &Path, style: Style) {
        let write = self.write_style;
        let saver = self.style.get_or_insert_with(|| {
            Saver::start(move |(path, style): (PathBuf, Style)| {
                write(&path, style)
                    .map_err(|e| (style, format!("colour: {} (not kept: {e})", style.name())))
            })
        });
        let _ = saver.ask.send((path.to_owned(), style));
    }

    /// Why keeping the positions failed, the first time it does.
    fn failure(&mut self) -> Option<String> {
        let why = self.saver.as_ref()?.failures.try_recv().ok()?;
        (!std::mem::replace(&mut self.failed, true)).then_some(why)
    }

    /// The style that couldn't be kept, and the note for it.
    fn style_failure(&mut self) -> Option<(Style, String)> {
        self.style.as_ref()?.failures.try_recv().ok()
    }

    /// Waits until the positions and the style are kept.
    fn finish(&mut self) {
        if let Some(saver) = self.saver.take() {
            saver.finish();
        }
        if let Some(saver) = self.style.take() {
            saver.finish();
        }
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        self.finish();
    }
}

/// What a test sets to hold up the saving of the read positions: the file it names must
/// exist before they are written, which lets a test end the view while one is in the
/// making. Nothing sets it otherwise, and a release build doesn't look.
#[cfg(debug_assertions)]
const HOLD_SAVES_ENV: &str = "MUSTER_UI_HOLD_SAVES_UNTIL";

/// Waits for the file [`HOLD_SAVES_ENV`] names, if it names one, for up to five minutes. Only a
/// build with debug assertions, which is what the tests run, looks.
#[cfg(debug_assertions)]
fn held_for_a_test() {
    let Some(until) = std::env::var_os(HOLD_SAVES_ENV).map(PathBuf::from) else {
        return;
    };
    let end = Instant::now() + Duration::from_secs(300);
    while !until.exists() && Instant::now() < end {
        thread::sleep(Duration::from_millis(5));
    }
}

/// A release build doesn't look.
#[cfg(not(debug_assertions))]
const fn held_for_a_test() {}

/// The note that `ui.toml` couldn't give the style, and until when it shows.
fn warning_note(warning: &str) -> (String, Instant) {
    (
        format!("{warning}; vivid until c, in a task, writes a good file"),
        Instant::now() + WARNING_FOR,
    )
}

/// The most rows a note takes above the key row when it doesn't fit in it.
const NOTE_ROWS: usize = 4;

/// Draws `note` in the key row, left of `at <address>`, which ends a cell from the
/// edge; a note too long for that, or that a key would be under, is wrapped onto the rows
/// above the key row, on the key row's panel, so none of it is cut.
fn draw_note(canvas: &mut Canvas, note: &str, address: &str) {
    let pen = crate::canvas::Pen::new(Ink::Warn).on(Ink::Panel);
    let (cols, rows) = (canvas.width(), canvas.height());
    let key_row = rows.saturating_sub(1);
    let used = crate::canvas::width(note) + crate::canvas::width(address) + 6;
    let x = cols.saturating_sub(u16::try_from(used).unwrap_or(u16::MAX));
    let end = x + u16::try_from(crate::canvas::width(note)).unwrap_or(0);
    if used <= usize::from(cols)
        && canvas.blank(Rect::new(x.saturating_sub(1), key_row, end - x + 1, 1))
    {
        canvas.text(x, key_row, note, pen);
        return;
    }
    let room = cols.saturating_sub(2);
    let lines = crate::markdown::wrap_plain(note, room, NOTE_ROWS);
    let n = u16::try_from(lines.len()).unwrap_or(0).min(key_row);
    let top = key_row - n;
    let area = Rect::new(0, top, cols, n);
    canvas.unmark(area);
    canvas.panel(area, Ink::Panel);
    for (y, line) in (top..key_row).zip(&lines) {
        canvas.text_in(0, y, &" ".repeat(usize::from(cols)), cols, pen);
        canvas.text_in(1, y, line, room, pen);
    }
}

/// The theme a background of luminance `l` (0 to 1) asks for.
fn luminance_mode(l: f64) -> Mode {
    if l < 0.5 { Mode::Dark } else { Mode::Light }
}

/// The theme a colour-scheme report asks for.
const fn scheme_mode(dark: bool) -> Mode {
    if dark { Mode::Dark } else { Mode::Light }
}

/// The file `MUSTER_UI_TRACE` names, opened to append, if it names one that opens.
fn trace_file() -> Option<std::fs::File> {
    let path = std::env::var_os("MUSTER_UI_TRACE")?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

/// What the polls have read that the loop hasn't taken: one snapshot, however many polls
/// went by. A pane that takes no output holds the loop for as long as it does, so the
/// polls must not queue for it.
type Waiting = Arc<Mutex<Option<Snapshot>>>;

/// Adds `next` to what waits. It follows what waited as it would have on screen
/// ([`Snapshot::followed_by`]), so taking the one is as taking each in turn: what was
/// read as you and the vitals sampled are kept. The rest of a poll is the server's state,
/// what happened meanwhile included (the inbox after your read position, the events since
/// your last look), so the newest says it all.
fn leave(waiting: &Mutex<Option<Snapshot>>, next: Snapshot) {
    let mut waiting = waiting.lock().unwrap_or_else(PoisonError::into_inner);
    *waiting = Some(match waiting.take() {
        Some(older) => older.followed_by(next),
        None => next,
    });
}

/// Takes what waits, if any poll has come since the last take.
fn take(waiting: &Mutex<Option<Snapshot>>) -> Option<Snapshot> {
    waiting
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
}

/// Starts [`reads`] over `client` and `you` on its own thread: where its snapshots wait,
/// and the sender that asks it to read now.
fn spawn_reads(client: Client, you: Client, every: Duration) -> (Waiting, mpsc::Sender<()>) {
    let waiting = Waiting::default();
    // The view's alone to keep: once it is gone, the reader stops.
    let theirs = Arc::downgrade(&waiting);
    let (ask_tx, ask_rx) = mpsc::channel();
    thread::spawn(move || {
        reads(
            |now, previous| Snapshot::fetch(&client, now, previous),
            |now| ForYou::fetch(&you, now),
            |snapshot, previous| History::answer(&client, snapshot, previous),
            every,
            |next| theirs.upgrade().map(|w| leave(&w, next)).is_some(),
            &ask_rx,
            Receiver::recv_timeout,
        );
    });
    (waiting, ask_tx)
}

/// What the focus reader is asked: a detail screen, and its tasks at their revisions.
type FocusAsk = (Focus, Vec<(TaskId, muster_core::Revision)>);

/// Where the view's answers come from, once started.
struct Readers {
    snapshot: Snapshot,
    /// How old an answer may be before the view stops vouching for it.
    stale_after: SignedDuration,
    fresh: Option<Waiting>,
    read_now: Option<mpsc::Sender<()>>,
    focus_ask: Option<mpsc::Sender<FocusAsk>>,
    focus_read: Option<Receiver<Dossiers>>,
    graph_ask: Option<mpsc::Sender<GraphAsk>>,
    graph_read: Option<Receiver<Answer<GraphRead>>>,
    roadmap_ask: Option<mpsc::Sender<RoadmapAsk>>,
    roadmap_read: Option<Receiver<Answer<Roadmaps>>>,
    marks: Marks,
    outside: Outside,
}

/// Starts the readers of `source`: none for a file, which is the snapshot; for a server,
/// the poll and the focus reader, each on its own thread.
fn readers(source: Source, now: Timestamp) -> Readers {
    match source {
        Source::File(s) => Readers {
            snapshot: *s,
            stale_after: STALE_AFTER,
            fresh: None,
            read_now: None,
            focus_ask: None,
            focus_read: None,
            graph_ask: None,
            graph_read: None,
            roadmap_ask: None,
            roadmap_read: None,
            marks: Marks::default(),
            outside: Outside::default(),
        },
        Source::Server {
            client,
            you,
            every,
            focus,
            graph,
            roadmaps,
            act,
            outside,
        } => {
            let (waiting, ask_tx) = spawn_reads(*client, *you, every);
            let (focus_tx, focus_rx) = spawn_focus(*focus);
            let (graph_tx, graph_rx) = spawn_graph(*graph, Instant::now);
            let (roadmap_tx, roadmap_rx) = spawn_roadmaps(*roadmaps);
            let every = SignedDuration::try_from(every).unwrap_or(SignedDuration::MAX);
            Readers {
                snapshot: Snapshot::empty(now),
                stale_after: stale_after(every),
                fresh: Some(waiting),
                read_now: Some(ask_tx),
                focus_ask: Some(focus_tx),
                focus_read: Some(focus_rx),
                graph_ask: Some(graph_tx),
                graph_read: Some(graph_rx),
                roadmap_ask: Some(roadmap_tx),
                roadmap_read: Some(roadmap_rx),
                marks: Marks::start(*act),
                outside: outside.map_or_else(Outside::default, |you| Outside::start(*you)),
            }
        }
    }
}

/// Starts the focus reader on its own thread: it reads, as the viewer, what a detail
/// screen asks for in full (every note and event of each task), keeping each task whose
/// revision hasn't moved since its last read ([`crate::focus::read`]). It reads only
/// when asked, the newest ask first, so a closed detail screen costs nothing.
fn spawn_focus(client: Client) -> (mpsc::Sender<FocusAsk>, Receiver<Dossiers>) {
    let (ask_tx, ask_rx) = mpsc::channel::<FocusAsk>();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut kept: Option<Dossiers> = None;
        while let Ok(mut ask) = ask_rx.recv() {
            while let Ok(newer) = ask_rx.try_recv() {
                ask = newer;
            }
            let (focus, wanted) = ask;
            let read =
                crate::focus::read(&client, &focus, &wanted, kept.as_ref(), Timestamp::now());
            kept = Some(read.clone());
            if tx.send(read).is_err() {
                return;
            }
        }
    });
    (ask_tx, rx)
}

/// What the graph reader is asked: the tasks and those that wait on no other
/// ([`Snapshot::unblocked`]), as last listed, how many hops are drawn, and the projects whose
/// procedures the by-step view draws ([`crate::runs::without_runs`]): none while it isn't shown.
type GraphAsk = (Vec<TaskView>, Vec<TaskId>, u8, Vec<ProjectKey>);

/// Starts the graph reader on its own thread: it reads, as the viewer, the graph of each
/// project with open work ([`crate::frontier::read`]), keeping those whose tasks haven't
/// changed. It reads only when asked, the newest ask first. Reads that fail are given a
/// bounded time in each pass, and the projects take turns ([`crate::frontier::Turns`]).
fn spawn_graph(
    client: Client,
    clock: impl FnMut() -> Instant + Send + 'static,
) -> (mpsc::Sender<GraphAsk>, Receiver<Answer<GraphRead>>) {
    let (ask_tx, ask_rx) = mpsc::channel::<GraphAsk>();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut kept: Option<GraphRead> = None;
        // Beside what was read: a pass that reads nothing still moves the turn on.
        let mut turns = crate::frontier::Turns::new(clock);
        while let Ok(mut ask) = ask_rx.recv() {
            while let Ok(newer) = ask_rx.try_recv() {
                ask = newer;
            }
            let (tasks, ready, hops, procedures_of) = ask;
            let mut snapshot = Snapshot::empty(Timestamp::now());
            (snapshot.tasks, snapshot.ready) = (tasks, ready);
            let read = crate::frontier::read(
                &client,
                &snapshot,
                hops,
                kept.as_ref(),
                &procedures_of,
                &mut turns,
            );
            if let Answer::Answered(read) = &read {
                kept = Some(read.clone());
            }
            let read = crate::frontier::or_kept(read, kept.as_ref());
            if tx.send(read).is_err() {
                return;
            }
        }
    });
    (ask_tx, rx)
}

/// What the roadmaps' reader is asked: the tasks as the last poll had them, and what is wanted.
struct RoadmapAsk {
    board: Board,
    wanted: Vec<Want>,
    /// Asked for by hand (`r`): what was read before doesn't stand.
    again: bool,
}

/// Starts the roadmaps' reader on its own thread: it reads, as the viewer, what the screen shows
/// of each project's ([`crate::roadmaps::read`]).
fn spawn_roadmaps(client: Client) -> (mpsc::Sender<RoadmapAsk>, Receiver<Answer<Roadmaps>>) {
    let (ask_tx, ask_rx) = mpsc::channel::<RoadmapAsk>();
    let (tx, rx) = mpsc::channel();
    let read = move |ask: &RoadmapAsk, kept: Option<&Roadmaps>| {
        roadmaps::read(&client, &ask.board, &ask.wanted, Timestamp::now(), kept)
    };
    thread::spawn(move || read_roadmaps(&ask_rx, read, |read| tx.send(read).is_ok()));
    (ask_tx, rx)
}

/// The roadmaps' reader: reads what the newest of `asks` wants, keeping what still stands of what
/// it read, until `send` says that no one takes it. An ask by hand that a newer one comes after
/// is for what that one wants: nobody looks at the rest any longer.
fn read_roadmaps(
    asks: &Receiver<RoadmapAsk>,
    mut read: impl FnMut(&RoadmapAsk, Option<&Roadmaps>) -> Answer<Roadmaps>,
    mut send: impl FnMut(Answer<Roadmaps>) -> bool,
) {
    let mut kept: Option<Roadmaps> = None;
    while let Ok(mut ask) = asks.recv() {
        while let Ok(newer) = asks.try_recv() {
            let again = ask.again || newer.again;
            ask = RoadmapAsk { again, ..newer };
        }
        if let Some(kept) = kept.as_mut().filter(|_| ask.again) {
            kept.read_again();
        }
        let read = read(&ask, kept.as_ref());
        if let Answer::Answered(read) = &read {
            kept = Some(read.clone());
        }
        if !send(read) {
            return;
        }
    }
}

/// How long until the next poll, after `failures` polls in a row that failed: `every`
/// after none or one, then twice as long each time, up to [`MOST_PAUSE`].
fn pause(every: Duration, failures: u32) -> Duration {
    let times = 1_u32 << failures.saturating_sub(1).min(16);
    every.saturating_mul(times).min(MOST_PAUSE.max(every))
}

/// The reader thread: a snapshot every `every`, or at once when asked (`r`), given to
/// `send` for the loop until that says no one takes them. GET requests only. A failed
/// read sends the last answers marked stale, and the next waits longer while they go on
/// failing ([`pause`]). Your push target and inbox are read as you (`you`) with every
/// good read: `you` reads passively (`Muster-Agent-Passive`), so the server doesn't
/// record you and your presence moves only when you act. `fetch` reads as the viewer and
/// `fetch_you` as you ([`Snapshot::fetch`], [`ForYou::fetch`]); `fetch` is given the last
/// good snapshot, whose notes and links it keeps for a task that stays busy. Then
/// `history` reads, as the viewer, the events of the tasks changed since your last look,
/// keeping those of the last read answered whose revision hasn't moved
/// ([`History::answer`]); a failed history read leaves that one as the cache. `wait` waits
/// that long for an ask on `ask`: [`Receiver::recv_timeout`], which a test can watch.
fn reads(
    mut fetch: impl FnMut(Timestamp, &Snapshot) -> Result<Snapshot, muster::client::ClientError>,
    mut fetch_you: impl FnMut(Timestamp) -> ForYou,
    mut history: impl FnMut(&Snapshot, Option<&History>) -> Answer<History>,
    every: Duration,
    mut send: impl FnMut(Snapshot) -> bool,
    ask: &Receiver<()>,
    mut wait: impl FnMut(&Receiver<()>, Duration) -> Result<(), RecvTimeoutError>,
) {
    let mut last = Snapshot::empty(Timestamp::now());
    // The last history answered: a failed one (one busy task read is enough) is no cache,
    // and dropping this would read every changed task again on the next poll.
    let mut kept: Option<History> = None;
    let mut failures = 0_u32;
    loop {
        let now = Timestamp::now();
        let mut next = match fetch(now, &last) {
            Ok(s) => s,
            Err(e) => {
                let mut stale = last.clone().failed(now, e.to_string());
                stale.samples.clear();
                stale
            }
        };
        if next.failure.is_none() {
            next.you = Some(fetch_you(now));
            let answer = history(&next, kept.as_ref());
            if let Answer::Answered(h) = &answer {
                kept = Some(h.clone());
            }
            next.history = Some(answer);
            last = next.clone();
            last.samples.clear();
        }
        failures = if next.failure.is_some() {
            failures.saturating_add(1)
        } else {
            0
        };
        if !send(next) {
            return;
        }
        match wait(ask, pause(every, failures)) {
            // `r` pressed several times during one slow poll reads once more, not once each.
            Ok(()) => while ask.try_recv().is_ok() {},
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[cfg(test)]
mod roadmap_tests;

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use jiff::tz::TimeZone;
    use serde_json::Value;

    use super::{Follow, Images, Medium, Step, View, draw_note, warning_note};
    use crate::keys::{self, On};
    use crate::live::term::PaneSize;
    use crate::theme::Style;

    use crate::canvas::{Canvas, Pixels, Target};
    use crate::model::{DrawnAt, Model};
    use crate::screens::{self, Screen};
    use crate::snapshot::Snapshot;
    use crate::theme::{Mode, Theme};

    /// Escapes a hostile task, note, check or metric could carry: OSC 52 (write the
    /// clipboard), OSC 0 (the title), a kitty graphics APC, DCS, CSI as ESC [ and as
    /// the C1 byte, a clear screen, a cursor move, BEL, CR, LF and backspace.
    pub(super) const HOSTILE: &str = "x\x1b]52;c;ZXZpbA==\x07\x1b]0;owned\x1b\\\x1b_Ga=d,d=A\x1b\\\x1bP+q\x1b\\\u{9b}2J\x1b[2J\x1b[1;1Hy\r\n\x08\u{7f}z";

    fn hostile_snapshot() -> Snapshot {
        // The debrief's world: needs-you, with notices and events, which the inbox and
        // the debrief show.
        let text = include_str!("../../tests/fixtures/since-you-left.json");
        let mut s: Value = serde_json::from_str(text).unwrap();
        for t in s["tasks"].as_array_mut().unwrap() {
            t["title"] = Value::from(HOSTILE);
            if let Some(b) = t.get_mut("blocked").and_then(Value::as_object_mut) {
                b.insert("reason".to_owned(), Value::from(HOSTILE));
            }
        }
        for d in s["details"].as_array_mut().unwrap() {
            d["task"]["title"] = Value::from(HOSTILE);
            for n in d["notes"].as_array_mut().into_iter().flatten() {
                n["body"] = Value::from(HOSTILE);
            }
        }
        for c in s["doctor"]["checks"].as_array_mut().unwrap() {
            c["detail"] = Value::from(HOSTILE);
        }
        s["doctor"]["checks"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"check": HOSTILE, "level": "warn", "detail": HOSTILE}));
        let metrics = s["metrics"].as_str().unwrap().to_owned();
        let label = HOSTILE.replace(['"', '\\', '\n'], "");
        s["metrics"] = Value::from(format!(
            "{metrics}\nmuster_memory_working_set_bytes{{process=\"{label}\"}} 5\nmuster_notices_total{{kind=\"{label}\"}} 2\n"
        ));
        for n in s["you"]["inbox"]["answered"]["notices"]
            .as_array_mut()
            .unwrap()
        {
            n["summary"] = Value::from(HOSTILE);
            if let Some(h) = n.get_mut("health").and_then(Value::as_object_mut) {
                h.insert("detail".to_owned(), Value::from(HOSTILE));
                h.insert("check".to_owned(), Value::from(HOSTILE));
            }
        }
        s["failure"] = Value::from(HOSTILE);
        serde_json::from_value(s).unwrap()
    }

    /// Every escape in `out` is one the writer makes itself: CSI with digits and `;`,
    /// ending in `H` (a move) or `m` (a style), or the synchronized-output pair.
    pub(super) fn only_our_escapes(out: &str) {
        for (i, _) in out.match_indices('\x1b') {
            let rest = &out[i + 1..];
            let body = rest
                .strip_prefix('[')
                .unwrap_or_else(|| panic!("a non-CSI escape at byte {i}: {:?}", &out[i..i + 12]));
            let end = body
                .find(|c: char| !(c.is_ascii_digit() || c == ';' || c == '?'))
                .unwrap();
            assert!(
                matches!(&body[end..=end], "H" | "m" | "h" | "l"),
                "a foreign CSI at byte {i}: {:?}",
                &out[i..(i + 12).min(out.len())]
            );
        }
        for c in out.chars() {
            assert!(
                c == '\x1b' || !c.is_control(),
                "a control character {c:?} reached the pane"
            );
        }
    }

    #[test]
    fn hostile_text_from_the_server_never_reaches_the_pane_as_an_escape() {
        let s = hostile_snapshot();
        for now in [s.taken_at, s.taken_at + jiff::SignedDuration::from_mins(5)] {
            let model = Model::new(&s, now, TimeZone::UTC);
            for screen in [
                Screen::Overview,
                Screen::Health,
                Screen::Narrow,
                Screen::Inbox,
                Screen::InboxText,
                Screen::Debrief,
                Screen::DebriefText,
            ] {
                for (cols, rows, pixels) in [
                    (200, 60, Pixels::Drawn),
                    (120, 50, Pixels::TextOnly),
                    (50, 80, Pixels::TextOnly),
                ] {
                    let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Dark), pixels);
                    screens::draw(screen, &model, &mut canvas);
                    let frame = canvas.finish();
                    let mut out = String::new();
                    super::cells::draw(&mut out, None, &frame.cells);
                    only_our_escapes(&out);
                    // The text is there, its escapes gone: what an attacker wrote is
                    // shown, not obeyed.
                    let shown: String = (0..rows)
                        .flat_map(|y| (0..cols).map(move |x| (x, y)))
                        .map(|p| frame.cells[p].symbol().to_owned())
                        .collect();
                    assert!(!shown.contains('\x1b'));
                    if screen == Screen::Overview && cols == 200 {
                        assert!(shown.contains("x]52;c;"), "the hostile title isn't drawn");
                    }
                }
            }
        }
    }

    /// Markdown an agent could write to attack the pane or the human: escapes inside
    /// every construct, a link to a script, an image that would call home, raw HTML,
    /// and a table and a quote that carry more escapes.
    const HOSTILE_MD: &str = concat!(
        "# Head \x1b]0;owned\x07 **bold\x1b[2J** *slant\u{9b}31m*\n\n",
        "Run `rm -rf / \x1b]52;c;ZXZpbA==\x07` now.\n\n",
        "[click\u{9b}2J\x07 me](javascript:alert(1)) and [raw](x\x1b_Ga=d) and ",
        "![tracker\x07](https://evil.example/pixel.png?id=1)\n\n",
        "<script>alert('\x1bP+q\x1b\\')</script>\n\n",
        "```\nfn main() {\x1b[31m\tprintln!(\"\x1b]8;;http://x\x1b\\\");\n}\n```\n\n",
        "> quoted \x1b[5m blink\n\n",
        "- [x] done \x08\x08\n- [ ] item \x1b[?1049l\n\n",
        "| a\x1b[7m | b |\n|---|---|\n| \x1b]0;t\x07c | d |\n",
    );

    #[test]
    fn hostile_markdown_in_an_opened_task_is_set_as_text_only() {
        // The debrief's world: needs-you, with notices and events, which the inbox and
        // the debrief show.
        let text = include_str!("../../tests/fixtures/since-you-left.json");
        let mut s: Value = serde_json::from_str(text).unwrap();
        for d in s["details"].as_array_mut().unwrap() {
            d["task"]["body"] = Value::from(HOSTILE_MD);
            d["task"]["report"] = Value::from(HOSTILE_MD);
            d["task"]["acceptance"] = serde_json::json!([HOSTILE_MD]);
            for n in d["notes"].as_array_mut().into_iter().flatten() {
                n["body"] = Value::from(HOSTILE_MD);
            }
        }
        let s: Snapshot = serde_json::from_value(s).unwrap();
        let model = Model::new(&s, s.taken_at, TimeZone::UTC);
        for d in &s.details {
            for (cols, rows) in [(200, 400), (60, 600)] {
                let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Dark), Pixels::Drawn);
                screens::detail::draw(&model, &mut canvas, Screen::Overview, &d.task.id, 0);
                let frame = canvas.finish();
                let mut out = String::new();
                super::cells::draw(&mut out, None, &frame.cells);
                only_our_escapes(&out);
                // A click can only press a key or go back: nothing in the text opens.
                assert!(
                    frame
                        .hot
                        .iter()
                        .all(|(_, t)| matches!(t, Target::Key(_) | Target::Back)),
                    "a region of the task view opens something"
                );
                let shown: String = (0..rows)
                    .map(|y| {
                        let row: String = (0..cols)
                            .map(|x| frame.cells[(x, y)].symbol().to_owned())
                            .collect();
                        row.trim_end().to_owned() + "\n"
                    })
                    .collect();
                if cols == 200 {
                    // Styles, not markers; the link's address shown as text; the
                    // image only as its alt text; the HTML as written. Each control
                    // character is written out, so that it is seen.
                    let head = "Head \\u{1b}]0;owned\\u{7} bold\\u{1b}[2J slant\\u{9b}31m";
                    assert!(shown.contains(head), "{shown}");
                    let link = "click\\u{9b}2J\\u{7} me (javascript:alert(1))";
                    assert!(shown.contains(link), "{shown}");
                    // A destination with an escape in it isn't a link: it stays text.
                    assert!(shown.contains("[raw](x\\u{1b}_Ga=d)"), "{shown}");
                    assert!(shown.contains("[image: tracker\\u{7}]"), "{shown}");
                    assert!(!shown.contains("evil.example"), "{shown}");
                    let html = "<script>alert('\\u{1b}P+q\\u{1b}\\')</script>";
                    assert!(shown.contains(html), "{shown}");
                    assert!(shown.contains("[x] done"), "{shown}");
                    assert!(!shown.contains("**"), "{shown}");
                }
            }
        }
    }

    #[test]
    fn hostile_text_in_an_opened_task_never_reaches_the_pane_as_an_escape() {
        let s = hostile_snapshot();
        let model = Model::new(&s, s.taken_at, TimeZone::UTC);
        assert!(s.details.len() > 1, "the fixture opens no tasks");
        for d in &s.details {
            for (cols, rows) in [(200, 60), (50, 30)] {
                let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Dark), Pixels::Drawn);
                screens::detail::draw(&model, &mut canvas, Screen::Overview, &d.task.id, 0);
                let frame = canvas.finish();
                let mut out = String::new();
                super::cells::draw(&mut out, None, &frame.cells);
                only_our_escapes(&out);
                let shown: String = (0..rows)
                    .flat_map(|y| (0..cols).map(move |x| (x, y)))
                    .map(|p| frame.cells[p].symbol().to_owned())
                    .collect();
                if cols == 200 {
                    // `muster show` writes it, so what can't be drawn is written out.
                    let title = "x\\u{1b}]52;c;ZXZpbA==\\u{7}";
                    assert!(shown.contains(title), "the hostile title isn't drawn");
                }
            }
        }
    }

    thread_local! {
        /// What this test's view has written.
        static WRITTEN: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
        /// What time it is for this test's view, when it is live.
        static CLOCK: std::cell::Cell<jiff::Timestamp> =
            const { std::cell::Cell::new(jiff::Timestamp::UNIX_EPOCH) };
    }

    /// What this test's view has written since the last call.
    fn written() -> String {
        WRITTEN.take()
    }

    /// A view as the loop keeps it, with no pane: for what keys do.
    pub(super) fn still(config: Option<PathBuf>, warning: Option<&str>) -> View {
        View {
            screen: Screen::Overview,
            text_form: false,
            graphics: false,
            theme: Theme::new(Mode::Dark),
            follow: Follow {
                pinned: true,
                scheme_reports: false,
                background_answers: false,
                asked: Instant::now(),
            },
            tz: TimeZone::UTC,
            snapshot: Snapshot::empty(jiff::Timestamp::UNIX_EPOCH),
            stale_after: crate::model::STALE_AFTER,
            fresh: None,
            read_now: None,
            size: PaneSize {
                cols: 120,
                rows: 40,
                width_px: 0,
                height_px: 0,
            },
            resizing: None,
            shown: None,
            hot: Vec::new(),
            hover: None,
            pixel_mouse: false,
            opened: None,
            details: Vec::new(),
            focus_ask: None,
            focus_read: None,
            outside: super::Outside::default(),
            graph: super::GraphPane::default(),
            roadmap: super::RoadmapPane::default(),
            team: super::TeamPane::default(),
            inbox: super::InboxPane::default(),
            agents_from: 0,
            agents: None,
            layout: screens::detail::Layout::default(),
            queue: screens::queue::Layout::default(),
            most: u16::MAX,
            config,
            reads: super::Kept::default(),
            images: Images::new(Medium::Inline, super::Files::default()),
            painter: super::Painter::new(super::Files::default()),
            pace: super::Pace::default(),
            write: |text| {
                WRITTEN.with_borrow_mut(|written| written.push_str(text));
                Ok(())
            },
            clock: || CLOCK.get(),
            note: warning.map(warning_note),
            drawn_second: 0,
            signal: None,
            trace: None,
            redraw: None,
            background: None,
        }
    }

    #[test]
    fn c_changes_and_keeps_the_style_only_in_the_task_view() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("ui.toml");
        let mut view = still(Some(path.clone()), None);
        // The overview and health don't show the style: `c` does nothing there.
        for screen in [Screen::Overview, Screen::Health] {
            view.screen = screen;
            assert_eq!(view.key('c'), Step::Stay);
            assert_eq!(view.theme.style(), Style::Vivid);
            assert!(!path.exists());
        }
        view.opened = Some(("mus-88".parse().expect("an id"), 0));
        assert_eq!(view.key('c'), Step::Redraw);
        assert_eq!(view.theme.style(), Style::Quiet);
        assert!(view.opened.is_some(), "the task stays open");
        view.reads.finish();
        assert_eq!(
            crate::config::style(&path).expect("kept"),
            Some(Style::Quiet)
        );
        assert_eq!(view.key('c'), Step::Redraw);
        view.reads.finish();
        assert_eq!(
            crate::config::style(&path).expect("kept"),
            Some(Style::Vivid)
        );
    }

    /// Opening a task whose notes this poll didn't read, as they stayed busy, moves no read
    /// position: neither with none to show nor with an earlier poll's (GitHub #495).
    #[test]
    fn opening_a_task_whose_notes_werent_read_marks_nothing() {
        let id: muster_core::TaskId = "mus-88".parse().expect("an id");
        let agent: muster_core::AgentId = "mac:r4-notifier".parse().expect("an agent");
        for held in [false, true] {
            let mut view = still(None, None);
            let mut v: serde_json::Value =
                serde_json::from_str(include_str!("../../tests/fixtures/needs-you.json"))
                    .expect("the fixture");
            if held {
                v["busy_notes"] = serde_json::json!({ "mus-88": "2026-12-08T17:41:08Z" });
            } else {
                let details = v["details"].as_array_mut().expect("details");
                details.retain(|d| d["task"]["id"] != "mus-88");
            }
            view.snapshot = serde_json::from_value(v).expect("a snapshot");
            view.read_task(&id, view.snapshot.taken_at);
            assert_eq!(view.reads.reads.get(&agent), None, "held: {held}");
        }
    }

    #[test]
    fn opening_a_task_reads_its_holder_and_keeps_it() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("muster").join(crate::state::FILE);
        let mut view = still(None, None);
        view.snapshot = serde_json::from_str(include_str!("../../tests/fixtures/needs-you.json"))
            .expect("the fixture");
        view.reads = super::Kept::open(Some(path.clone()));
        let now = view.snapshot.taken_at;
        let unread = |view: &View| {
            let mut model = Model::new(&view.snapshot, now, TimeZone::UTC);
            model.mark_unread(|a| view.reads.reads.get(a));
            model
                .strips
                .iter()
                .filter(|s| s.unread)
                .map(|s| s.task.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(unread(&view).len(), 7);
        // A click on the strip opens the task; the frame reads its holder.
        let id: muster_core::TaskId = "mus-88".parse().expect("an id");
        view.opened = Some((id.clone(), 0));
        view.read_task(&id, now);
        assert!(!unread(&view).contains(&"mus-88".to_owned()));
        assert_eq!(unread(&view).len(), 6);
        // Kept on disk, for the next run.
        view.reads.finish();
        let kept = crate::state::Reads::load(&path);
        let agent: muster_core::AgentId = "mac:r4-notifier".parse().expect("an agent");
        assert!(kept.get(&agent).is_some());
        // A task no one holds reads no one.
        let blocked: muster_core::TaskId = "mus-61".parse().expect("an id");
        view.read_task(&blocked, now);
        assert_eq!(crate::state::Reads::load(&path).len(), 1);
    }

    #[test]
    fn a_long_note_on_a_narrow_pane_is_wrapped_whole_above_the_key_row() {
        let note = warning_note(
            "/Users/someone/.config/muster/ui.toml isn't TOML: TOML parse error at line 1, column 9",
        )
        .0;
        let text = |canvas: Canvas| {
            let frame = canvas.finish();
            (0..frame.cells.area.height)
                .map(|y| {
                    (0..frame.cells.area.width)
                        .map(|x| frame.cells[(x, y)].symbol().to_owned())
                        .collect::<String>()
                        .trim()
                        .to_owned()
                })
                .collect::<Vec<_>>()
        };
        for cols in [40, 60, 99, 200] {
            let mut canvas = Canvas::new(cols, 20, Theme::new(Mode::Dark), Pixels::TextOnly);
            draw_note(&mut canvas, &note, "@overview");
            let shown = text(canvas).join(" ");
            let words: Vec<&str> = shown.split_whitespace().collect();
            let want: Vec<&str> = note.split_whitespace().collect();
            assert!(
                words.windows(want.len()).any(|w| w == want.as_slice()),
                "{cols}: {shown}"
            );
        }
        // On a pane too narrow or too low for it, it is cut, not a panic.
        for (cols, rows) in (0..=16).flat_map(|c| [0, 1, 2, 10].map(|r| (c, r))) {
            let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Dark), Pixels::TextOnly);
            draw_note(&mut canvas, &note, "@overview");
        }
        // On a wide pane it stays in the key row.
        let mut canvas = Canvas::new(200, 20, Theme::new(Mode::Dark), Pixels::TextOnly);
        draw_note(&mut canvas, &note, "@overview");
        let rows = text(canvas);
        assert!(rows[19].contains("in a task"), "{rows:?}");
        assert!(rows[..19].iter().all(String::is_empty));
    }

    #[test]
    fn escape_steps_back_one_level_and_never_quits() {
        let mut view = still(None, None);
        let escape = |view: &mut View| view.input(super::Input::Escape).expect("handled");
        // On the overview, in images or the text form, it does nothing.
        assert_eq!(escape(&mut view), Step::Stay);
        assert_eq!(view.key('t'), Step::Redraw);
        assert!(view.text_form);
        assert_eq!(escape(&mut view), Step::Stay);
        assert!(view.text_form, "t stays a toggle");
        assert_eq!(view.screen, Screen::Overview);
        // An opened task closes, and the screen under it stays.
        view.screen = Screen::Health;
        view.opened = Some(("mus-88".parse().expect("an id"), 3));
        assert_eq!(escape(&mut view), Step::Redraw);
        assert!(view.opened.is_none());
        assert_eq!(view.screen, Screen::Health);
        // Another screen returns to the overview.
        assert_eq!(escape(&mut view), Step::Redraw);
        assert_eq!(view.screen, Screen::Overview);
        assert_eq!(escape(&mut view), Step::Stay);
        // Health in the text form too.
        assert_eq!(view.key('6'), Step::Redraw);
        assert_eq!(escape(&mut view), Step::Redraw);
        assert_eq!(view.screen, Screen::Overview);
        assert!(view.text_form);
        // Only q and Ctrl-C quit.
        assert_eq!(
            view.input(super::Input::Key('q')).expect("handled"),
            Step::Quit
        );
        assert_eq!(
            view.input(super::Input::Interrupt).expect("handled"),
            Step::Quit
        );
    }

    /// A detail over the by-step view hides it, as a pane too narrow does, so nothing is asked
    /// for it.
    #[test]
    fn the_procedures_are_not_asked_for_while_the_view_is_hidden() {
        let mut view = still(None, None);
        view.snapshot = serde_json::from_str(include_str!("../../tests/fixtures/graph.json"))
            .expect("a snapshot");
        let (ask, asked) = std::sync::mpsc::channel();
        view.graph.ask = Some(ask);
        view.key('3');
        view.key('g');
        while asked.try_recv().is_ok() {}
        let procedures = |view: &super::View| {
            view.ask_graph();
            asked.try_recv().expect("the graph is asked for").3
        };
        assert_ne!(procedures(&view), []);
        view.open(crate::focus::Focus::NeedsYou);
        assert_eq!(procedures(&view), []);
        view.details.clear();
        view.opened = Some(("mus-88".parse().expect("an id"), 0));
        assert_eq!(procedures(&view), []);
        view.opened = None;
        view.size.cols = crate::screens::LEAST_COLS - 1;
        assert_eq!(procedures(&view), []);
        view.size.cols = crate::screens::LEAST_COLS;
        assert_ne!(procedures(&view), []);
    }

    /// The key row has `g` for a click, and every view, in both forms at every width.
    #[test]
    fn a_click_on_g_does_what_the_key_does_at_any_width() {
        use crate::screens::graph::LaidOut;
        for world in [
            include_str!("../../tests/fixtures/graph.json"),
            include_str!("../../tests/fixtures/procedures.json"),
        ] {
            for text in [false, true] {
                for cols in [
                    30, 40, 47, 54, 55, 56, 57, 70, 99, 100, 120, 149, 150, 171, 240,
                ] {
                    let mut view = still(None, None);
                    view.snapshot = serde_json::from_str(world).expect("a snapshot");
                    (view.size.cols, view.size.rows) = (cols, 40);
                    view.text_form = text;
                    view.key('3');
                    view.compose().expect("a frame");
                    for to in [LaidOut::Steps, LaidOut::Links] {
                        click(&mut view, &Target::Key('g'));
                        assert_eq!(view.graph.options.laid_out, to, "{cols} {text}");
                    }
                    if cols >= 47 {
                        for key in ['1', '2', '4', '5', '6', '7'] {
                            let there = view.hot.iter().any(|(_, t)| *t == Target::Key(key));
                            assert!(there, "{key} at {cols} {text}");
                        }
                    }
                }
            }
        }
    }

    /// `g` lays the runs out by step and back, each from the top; what changes the graph alone
    /// does nothing while it isn't shown.
    #[test]
    fn g_on_the_graph_lays_the_runs_out_by_step_and_back() {
        use crate::screens::graph::LaidOut;
        let mut view = still(None, None);
        view.key('3');
        view.graph.options.from = 7;
        assert_eq!(view.key('g'), Step::Redraw);
        assert_eq!(view.graph.options.laid_out, LaidOut::Steps);
        assert_eq!(view.graph.options.from, 0);
        let before = view.graph.options.clone();
        for key in ['+', '-', 'c', 'e', 'p'] {
            assert_eq!(view.key(key), Step::Stay, "{key}");
        }
        assert_eq!(view.graph.options, before);
        assert_eq!(view.key('g'), Step::Redraw);
        assert_eq!(view.graph.options.laid_out, LaidOut::Links);
    }

    #[test]
    fn three_shows_the_graph_whose_keys_change_what_it_draws() {
        let mut view = still(None, None);
        assert_eq!(view.key('3'), Step::Redraw);
        assert_eq!(view.screen, Screen::Graph);
        assert_eq!(view.screen.text_form(), Screen::GraphText);
        assert_eq!(Screen::GraphText.view(), Screen::Graph);
        let hops = view.graph.options.hops;
        assert_eq!(view.key('+'), Step::Redraw);
        assert_eq!(view.graph.options.hops, hops + 1);
        for _ in 0..10 {
            view.key('-');
        }
        assert_eq!(view.graph.options.hops, 0);
        assert_eq!(view.key('c'), Step::Redraw);
        assert!(!view.graph.options.critical);
        assert_eq!(view.key('e'), Step::Redraw);
        assert!(view.graph.options.expand);
        // The panel is a toggle from 100 to 149 columns, with pixels: elsewhere `p` keeps
        // it as it was.
        (view.size.width_px, view.size.height_px) = (1680, 1120);
        for (graphics, cols, toggles) in [
            (false, 120, false),
            (true, 99, false),
            (true, 100, true),
            (true, 149, true),
            (true, 150, false),
        ] {
            (view.graphics, view.size.cols) = (graphics, cols);
            for shown in [true, false] {
                let step = if toggles { Step::Redraw } else { Step::Stay };
                assert_eq!(view.key('p'), step, "{cols} columns");
                assert_eq!(view.graph.options.panel, toggles && shown);
            }
        }
        // j and k scroll as far as the frame drawn allows.
        assert_eq!(view.key('j'), Step::Stay);
        view.graph.most = 3;
        assert_eq!(view.key('j'), Step::Redraw);
        assert_eq!(view.graph.options.from, 1);
        assert_eq!(view.key('k'), Step::Redraw);
        assert_eq!(view.key('k'), Step::Stay);
        // Elsewhere the graph's keys do nothing.
        view.key('1');
        assert_eq!(view.key('+'), Step::Stay);
    }

    #[test]
    fn one_more_hop_asks_for_the_graph_that_far_and_one_fewer_asks_nothing() {
        let mut view = still(None, None);
        let (tx, rx) = std::sync::mpsc::channel();
        view.graph.ask = Some(tx);
        view.snapshot.answered_at = Some(view.snapshot.taken_at);
        view.key('3');
        let asked = |rx: &std::sync::mpsc::Receiver<super::GraphAsk>| {
            rx.try_iter()
                .map(|(_, _, hops, _)| hops)
                .collect::<Vec<_>>()
        };
        let hops = view.graph.options.hops;
        assert_eq!(asked(&rx), [hops]);
        view.key('+');
        assert_eq!(asked(&rx), [hops + 1]);
        view.key('-');
        view.key('c');
        assert_eq!(asked(&rx), [0_u8; 0]);
        for _ in 0..10 {
            view.key('+');
        }
        // Up to the most, and no more once there.
        let last = crate::frontier::MOST_HOPS;
        assert_eq!(asked(&rx), (hops + 1..=last).collect::<Vec<_>>());
    }

    /// The graph reader is asked for the graphs of the tasks at a gate too: the server lists them
    /// as neither ready nor claimed, and the reader has no definition to tell them by.
    #[test]
    fn the_graph_reader_is_asked_for_the_tasks_at_a_gate() {
        let world = include_str!("../../tests/fixtures/procedures.json");
        let mut view = still(None, None);
        view.snapshot = serde_json::from_str(world).expect("a snapshot");
        let at_ci: muster_core::TaskId = "mus-93".parse().expect("an id");
        assert!(!view.snapshot.ready.contains(&at_ci), "mus-93 waits at ci");
        let (ask, asked) = std::sync::mpsc::channel();
        view.graph.ask = Some(ask);
        view.key('3');
        let (_, roots, _, _) = asked.try_recv().expect("the graph is asked for");
        assert!(roots.contains(&at_ci), "{roots:?}");
    }

    /// The procedures are asked for only by the by-step view, and only with no live run: of
    /// every project then, so a poll costs at most a request a project, and none otherwise.
    #[test]
    fn the_graph_reader_is_asked_for_procedures_only_by_an_empty_by_step_view() {
        let world = include_str!("../../tests/fixtures/graph.json");
        let runs = include_str!("../../tests/fixtures/procedures.json");
        for (world, expected) in [(world, true), (runs, false)] {
            let mut view = still(None, None);
            view.snapshot = serde_json::from_str(world).expect("a snapshot");
            let (ask, asked) = std::sync::mpsc::channel();
            view.graph.ask = Some(ask);
            let procedures = || asked.try_recv().expect("the graph is asked for").3;
            view.key('3');
            assert_eq!(procedures(), []);
            view.key('g');
            let every: Vec<_> = view
                .snapshot
                .projects
                .iter()
                .map(|p| p.key.clone())
                .collect();
            assert_ne!(every, []);
            assert_eq!(procedures(), if expected { every } else { Vec::new() });
            view.key('g');
            assert_eq!(procedures(), []);
        }
    }

    #[test]
    fn five_and_seven_show_the_inbox_and_the_debrief_and_t_their_text_forms() {
        let mut view = still(None, None);
        for (key, screen, text) in [
            ('5', Screen::Inbox, Screen::InboxText),
            ('7', Screen::Debrief, Screen::DebriefText),
        ] {
            assert_eq!(view.key(key), Step::Redraw);
            assert_eq!(view.screen, screen);
            assert_eq!(view.screen.text_form(), text);
            assert_eq!(text.view(), screen, "the tab stays underlined");
            assert_eq!(text.address(), screen.address());
            // Escape returns to the overview.
            assert_eq!(
                view.input(super::Input::Escape).expect("handled"),
                Step::Redraw
            );
            assert_eq!(view.screen, Screen::Overview);
        }
    }

    #[test]
    fn four_shows_the_agents_whose_keys_group_fold_select_and_open() {
        use screens::agents::Group;

        let mut view = still(None, None);
        view.snapshot = serde_json::from_str(include_str!("../../tests/fixtures/agents.json"))
            .expect("the fixture");
        assert_eq!(view.key('4'), Step::Redraw);
        assert_eq!(view.screen, Screen::Agents);
        assert_eq!(view.screen.text_form(), Screen::AgentsText);
        assert_eq!(Screen::AgentsText.view(), Screen::Agents);
        // Before a frame there is no row to select or to open.
        assert_eq!(view.key('j'), Step::Stay);
        assert_eq!(view.key('\r'), Step::Stay);
        view.compose().expect("a frame");
        assert_eq!(view.key('k'), Step::Stay, "none selected: nothing above");
        assert_eq!(view.key('j'), Step::Redraw);
        assert_eq!(view.key('j'), Step::Redraw);
        assert_eq!(view.team.options.selected, Some(1));
        view.compose().expect("a frame");
        assert_eq!(view.key('k'), Step::Redraw);
        assert_eq!(view.team.options.selected, Some(0));
        view.compose().expect("a frame");
        // Enter opens the selected agent; Escape comes back to the tab.
        assert_eq!(view.key('\r'), Step::Redraw);
        let agent = "mac:orchestrator".parse().expect("an id");
        assert_eq!(
            view.details.last(),
            Some(&(crate::focus::Focus::Agent(agent), 0))
        );
        assert_eq!(view.back(), Step::Redraw);
        assert_eq!(view.screen, Screen::Agents);
        // `g` goes round the groupings and `e` opens the folds, each from the top.
        for group in [Group::Machine, Group::Orchestrator, Group::Project] {
            assert_eq!(view.key('g'), Step::Redraw);
            assert_eq!(view.team.options.group, group);
            assert_eq!(view.team.options.selected, None);
        }
        assert_eq!(view.key('e'), Step::Redraw);
        assert!(view.team.options.expand);
        // The wheel scrolls the column under it, as far as the frame drawn allows.
        view.compose().expect("a frame");
        assert!(view.team.drawn.most > 0);
        assert_eq!(wheel(&mut view, false, 60, 5), Step::Stay);
        assert_eq!(wheel(&mut view, true, 60, 5), Step::Redraw);
        assert!(view.team.options.from > 0);
        assert_eq!(view.team.options.left_from, 0);
        // Elsewhere the tab's keys do nothing.
        view.key('6');
        assert_eq!(view.key('g'), Step::Stay);
        assert_eq!(view.key('\r'), Step::Stay);
    }

    /// The Agents tab on a pane of `cols` by `rows`, a frame drawn.
    fn agents_tab(cols: u16, rows: u16) -> View {
        let mut view = still(None, None);
        view.snapshot = serde_json::from_str(include_str!("../../tests/fixtures/agents.json"))
            .expect("the fixture");
        view.size.cols = cols;
        view.size.rows = rows;
        view.key('4');
        view.compose().expect("a frame");
        view
    }

    /// The left column's scroll and the furthest it goes, then the right one's.
    fn scrolls(view: &View) -> [(u16, u16); 2] {
        let left = view.team.drawn.left.expect("the wide form");
        [
            (view.team.options.left_from, left.most),
            (view.team.options.from, view.team.drawn.most),
        ]
    }

    #[test]
    fn the_wheel_over_the_agents_left_column_reaches_its_end() {
        let mut view = agents_tab(100, 35);
        let [(0, most), _] = scrolls(&view) else {
            panic!("the column starts at its top");
        };
        assert!(most > 0, "the column overflows 35 rows");
        while wheel(&mut view, true, 1, 10) == Step::Redraw {
            view.compose().expect("a frame");
        }
        assert_eq!(scrolls(&view)[0], (most, most));
        assert_eq!(scrolls(&view)[1].0, 0, "the other column stays");
        while wheel(&mut view, false, 1, 10) == Step::Redraw {}
        assert_eq!(view.team.options.left_from, 0);
    }

    #[test]
    fn g_takes_the_agents_left_column_back_to_its_top() {
        let mut view = agents_tab(100, 35);
        assert_eq!(wheel(&mut view, true, 1, 10), Step::Redraw);
        assert!(view.team.options.left_from > 0);
        assert_eq!(view.key('g'), Step::Redraw);
        assert_eq!(view.team.options.left_from, 0);
    }

    #[test]
    fn k_with_no_row_selected_scrolls_the_left_column_before_the_right_one() {
        let mut view = agents_tab(100, 35);
        view.team.options.left_from = 2;
        view.team.options.from = 2;
        assert_eq!(view.key('k'), Step::Redraw);
        let [(left, _), (right, _)] = scrolls(&view);
        assert_eq!((left, right), (1, 2));
    }

    #[test]
    fn j_past_the_last_agent_reaches_the_end_of_both_columns() {
        for (cols, rows) in [(100, 35), (130, 50), (171, 40)] {
            let mut view = agents_tab(cols, rows);
            let mut presses = 0;
            while view.key('j') == Step::Redraw {
                view.compose().expect("a frame");
                presses += 1;
                assert!(presses < 500, "{cols}x{rows}: it goes on for ever");
            }
            for (from, most) in scrolls(&view) {
                assert_eq!(from, most, "{cols}x{rows}");
            }
            while view.key('k') == Step::Redraw {
                view.compose().expect("a frame");
                presses += 1;
                assert!(presses < 1000, "{cols}x{rows}: it goes on for ever");
            }
            assert_eq!(view.team.options.selected, Some(0), "{cols}x{rows}");
            for (from, _) in scrolls(&view) {
                assert_eq!(from, 0, "{cols}x{rows}");
            }
        }
    }

    #[test]
    fn a_poll_that_moves_the_selected_agent_keeps_it_selected() {
        let mut view = agents_tab(171, 57);
        // Past the left column's rows, into the projects'.
        for _ in 0..12 {
            view.key('j');
            view.compose().expect("a frame");
        }
        let selected = view.team.selected().cloned().expect("a row");
        // A claim by a person listed above it adds no row; a new untied agent does.
        let mut list = serde_json::to_value(&view.snapshot).expect("the snapshot");
        let agents = list["agents"]["answered"]["agents"]
            .as_array_mut()
            .expect("the agents");
        let mut new = agents
            .iter()
            .find(|a| a["agent"] == "mac:scratch-1")
            .expect("an untied agent")
            .clone();
        new["agent"] = serde_json::json!("build-box:aaa");
        agents.push(new);
        let before = view.team.options.selected;
        view.snapshot = serde_json::from_value(list).expect("a snapshot");
        view.compose().expect("a frame");
        assert_ne!(view.team.options.selected, before, "its row moved");
        assert_eq!(view.team.selected(), Some(&selected));
    }

    /// The wheel over (`col`, `row`), `down` or up, as the pane reports it.
    fn wheel(view: &mut View, down: bool, col: u16, row: u16) -> Step {
        let code = if down { 65 } else { 64 };
        view.input(super::Input::Mouse {
            code,
            x: col + 1,
            y: row + 1,
            down: true,
        })
        .expect("handled")
    }

    #[test]
    fn j_k_the_arrows_and_the_wheel_over_it_scroll_the_agents_list() {
        let mut view = still(None, None);
        let snapshot: Snapshot =
            serde_json::from_str(include_str!("../../tests/fixtures/needs-you.json"))
                .expect("the fixture");
        view.snapshot = snapshot;
        // Before a frame there is no list to scroll.
        assert_eq!(view.key('j'), Step::Stay);
        view.compose().expect("a frame");
        let list = view.agents.expect("an agents' list");
        assert!(list.most > 1, "{list:?}");
        let input = |view: &mut View, i| view.input(i).expect("handled");
        assert_eq!(view.key('k'), Step::Stay, "already at the top");
        assert_eq!(view.key('j'), Step::Redraw);
        assert_eq!(input(&mut view, super::Input::Down), Step::Redraw);
        assert_eq!(view.agents_from, 2);
        assert_eq!(input(&mut view, super::Input::Up), Step::Redraw);
        assert_eq!(view.key('k'), Step::Redraw);
        assert_eq!(view.agents_from, 0);
        // The wheel scrolls it only from over it.
        let (inside, over) = (list.area.x + 1, list.area.y + 1);
        assert_eq!(wheel(&mut view, true, 1, over), Step::Stay);
        assert_eq!(wheel(&mut view, true, inside, 0), Step::Stay);
        assert_eq!(wheel(&mut view, true, inside, over), Step::Redraw);
        assert_eq!(view.agents_from, 1);
        assert_eq!(wheel(&mut view, false, inside, over), Step::Redraw);
        // No further than the end, and Escape still does nothing here.
        for _ in 0..20 {
            view.key('j');
        }
        assert_eq!(view.agents_from, list.most);
        assert_eq!(input(&mut view, super::Input::Escape), Step::Stay);
        // Health has no list; coming back finds it where it was.
        view.key('6');
        view.compose().expect("a frame");
        assert_eq!(view.key('j'), Step::Stay);
        view.key('1');
        view.compose().expect("a frame");
        assert_eq!(view.agents_from, list.most);
        // An opened task takes the keys and the wheel, the list stays.
        view.opened = Some(("mus-88".parse().expect("an id"), 0));
        assert_eq!(view.key('j'), Step::Redraw);
        assert_eq!(wheel(&mut view, true, 1, 1), Step::Redraw);
        assert_eq!(view.opened.as_ref().map(|(_, s)| *s), Some(4));
        assert_eq!(view.agents_from, list.most);
        // A taller pane holds more, so the scroll ends sooner.
        view.opened = None;
        view.size.rows = 200;
        view.compose().expect("a frame");
        assert_eq!(view.agents_from, 0);
    }

    fn refusal(id: u32) -> super::Input {
        super::Input::Graphics {
            ok: false,
            id: Some(id),
            message: "ENOENT:No such file or directory".to_owned(),
        }
    }

    /// Sends one image as `view` would, and returns its id.
    fn send_one(view: &mut View) -> u32 {
        let mut out = String::new();
        let files = super::Files::default();
        let packed = files.pack(view.images.medium(), &[0; 16]).expect("packed");
        view.images
            .show(&mut out, (0, 0, 1, 1), (1, 1), &packed, (2, 2));
        files.remove_all();
        let at = out.find(",i=").expect("an id") + 3;
        let end = out[at..].find(',').expect("more keys") + at;
        out[at..end].parse().expect("a number")
    }

    #[test]
    fn a_refused_temporary_file_is_sent_inline_then_text_forms_and_never_loops() {
        let mut view = still(None, None);
        view.graphics = true;
        view.images = Images::new(Medium::TempFile, super::Files::default());
        view.shown = Some(ratatui_core::buffer::Buffer::empty(
            ratatui_core::layout::Rect::new(0, 0, 1, 1),
        ));
        let first = send_one(&mut view);
        let second = send_one(&mut view);
        // The first refusal of a file: inline from now on, every image sent again.
        assert_eq!(view.input(refusal(first)).expect("handled"), Step::Redraw);
        assert_eq!(view.images.medium(), Medium::Inline);
        assert!(view.graphics, "graphics stay on");
        assert!(view.shown.is_none(), "the next frame is drawn in full");
        assert!(view.note.is_none());
        // The same frame's other refusals were of files: nothing more changes.
        assert_eq!(view.input(refusal(second)).expect("handled"), Step::Stay);
        assert_eq!(view.images.medium(), Medium::Inline);
        assert!(view.graphics);
        // The full frame deletes them; each is sent again, inline, under a new id.
        let mut out = String::new();
        view.images.clear(&mut out);
        let inline = send_one(&mut view);
        assert!(inline > second);
        // A refused inline image: the text forms, with the note.
        assert_eq!(view.input(refusal(inline)).expect("handled"), Step::Redraw);
        assert!(!view.graphics);
        assert!(
            view.note
                .as_ref()
                .is_some_and(|(n, _)| n.contains("text forms"))
        );
        // And no further refusal changes anything: it never loops.
        assert_eq!(view.input(refusal(inline)).expect("handled"), Step::Stay);
        assert_eq!(view.images.medium(), Medium::Inline);
    }

    /// A disk that takes its time over the images' files holds up neither the loop nor the
    /// text of the screen a key asked for (GitHub #824).
    #[test]
    fn a_frame_goes_without_the_images_a_busy_disk_holds_up() {
        use std::time::Duration;

        let files = super::Files::default();
        let mut view = still(None, None);
        view.snapshot = serde_json::from_str(include_str!("../../tests/fixtures/needs-you.json"))
            .expect("the fixture");
        view.graphics = true;
        view.size = PaneSize {
            cols: 200,
            rows: 60,
            width_px: 2800,
            height_px: 1680,
        };
        view.images = Images::new(Medium::TempFile, files.clone());
        view.painter = super::Painter::new(files.clone());
        view.key('6');
        view.pace.asked = Some(Instant::now());
        // No file is written while this is held.
        let disk = files.hold();
        let (tx, composed) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let frame = view.compose().expect("a frame");
                let waits = view.wait();
                tx.send((frame, waits)).expect("the test waits");
            });
            let (frame, waits) = composed
                .recv_timeout(Duration::from_secs(20))
                .expect("the frame waited for the disk");
            assert!(frame.out.contains("musterd"), "its text is there");
            assert!(frame.marks > 0, "the screen has images");
            assert_eq!(frame.sent, 0, "none could be made");
            // They are looked for soon, not at the next tick.
            assert!(waits <= super::IMAGES_TICK);
            drop(disk);
        });
        // A tick's frame waits for them; one that answers a key doesn't.
        assert!(view.may_draw());
        view.pace.asked = None;
        // Until `ACK_WAIT` from when they were asked for. That is asked of stated moments: a busy
        // machine can take as long to get from there to here.
        let since = view.painter.since().expect("images in the making");
        let nearly = super::ACK_WAIT.saturating_sub(Duration::from_millis(1));
        assert!(!view.may_draw_at(since + nearly));
        assert!(view.may_draw_at(since + super::ACK_WAIT));
        view.painter
            .collect(Instant::now() + Duration::from_secs(20))
            .expect("made");
        let mut out = String::new();
        let placed = view.place(&mut out, &mut super::Took::default());
        assert_ne!(placed, []);
        assert_eq!(out.matches(",t=t;").count(), placed.len());
        assert!(view.may_draw());
    }

    /// The overview on a pane that draws images from files, which `files` holds up.
    fn drawn(files: &super::Files) -> View {
        let mut view = still(None, None);
        view.snapshot = serde_json::from_str(include_str!("../../tests/fixtures/needs-you.json"))
            .expect("the fixture");
        view.graphics = true;
        view.size = PaneSize {
            cols: 200,
            rows: 60,
            width_px: 2800,
            height_px: 1680,
        };
        view.images = Images::new(Medium::TempFile, files.clone());
        view.painter = super::Painter::new(files.clone());
        view
    }

    /// Waits until every image asked for is made.
    fn made(view: &mut View) {
        view.painter
            .collect(Instant::now() + std::time::Duration::from_secs(20))
            .expect("made");
    }

    /// How many images the clock's frame at `now` sends, late ones included.
    fn sent_at(view: &mut View, now: jiff::Timestamp) -> usize {
        view.pace.asked = None;
        sent(view, now)
    }

    /// How many images the next frame, at `now`, sends, late ones included.
    fn sent(view: &mut View, now: jiff::Timestamp) -> usize {
        CLOCK.set(now);
        let mut out = view.compose().expect("a frame").out;
        made(view);
        view.place(&mut out, &mut super::Took::default());
        out.matches("a=T,").count()
    }

    /// A live view of the fixture `text` on a pane of `cols` columns, and when the minute
    /// it was taken in began.
    fn idle(text: &str, cols: u16) -> (View, jiff::Timestamp) {
        let mut view = drawn(&super::Files::default());
        view.snapshot = serde_json::from_str(text).expect("the fixture");
        view.fresh = Some(std::sync::Arc::default());
        view.size.cols = cols;
        view.size.width_px = cols * 14;
        // Nothing polls here, and an answer past its time is another screen.
        view.stale_after = jiff::SignedDuration::from_hours(1);
        let minute = DrawnAt::minute_of(view.snapshot.taken_at).from;
        (view, minute)
    }

    /// An idle minute sends no image, on every screen that has some; its end sends those
    /// that step (GitHub #1031).
    #[test]
    fn an_idle_minute_sends_no_image_and_its_end_only_those_that_step() {
        use crate::focus::Focus;
        use jiff::SignedDuration;

        let needs_you = include_str!("../../tests/fixtures/needs-you.json");
        let left = include_str!("../../tests/fixtures/since-you-left.json");
        let agents = include_str!("../../tests/fixtures/agents.json");
        let graph = include_str!("../../tests/fixtures/graph.json");
        let task = Focus::Task("mus-88".parse().expect("an id"));
        let agent = Focus::Agent("mac:r4-notifier".parse().expect("an agent"));
        let task_text = include_str!("../../tests/fixtures/task-detail.json");
        let agent_text = include_str!("../../tests/fixtures/agent-detail.json");
        let plans = serde_json::to_string(&super::roadmap_tests::world::opened()).expect("text");
        // Each with whether something on it steps with the clock.
        let cases = [
            ("overview", needs_you, '1', None, 200, true),
            ("narrow", needs_you, '1', None, 80, true),
            ("roadmaps", &plans, '2', None, 200, false),
            ("roadmap", &plans, '2', None, 200, true),
            ("graph", graph, '3', None, 200, true),
            ("agents", agents, '4', None, 200, true),
            ("inbox", left, '5', None, 200, false),
            ("health", needs_you, '6', None, 200, true),
            ("debrief", left, '7', None, 200, true),
            ("task", task_text, '1', Some(task), 200, true),
            ("agent", agent_text, '1', Some(agent), 200, true),
        ];
        for (name, text, key, focus, cols, steps) in cases {
            let (mut view, minute) = idle(text, cols);
            view.key(key);
            if name == "roadmap" {
                let app = "app".parse().expect("a project");
                view.plan_click(crate::canvas::Plan::Open(app));
            }
            view.details.extend(focus.map(|focus| (focus, 0)));
            let at = |s| minute + SignedDuration::from_secs(s);
            // From when the fixture was taken: a lease that nears its end, or a silence
            // that grows long, changes its image when it does.
            let all = sent_at(&mut view, at(8));
            assert!(all > 0, "{name} has no image");
            for s in [9, 10, 23, 38, 59] {
                assert_eq!(sent_at(&mut view, at(s)), 0, "{name}, second {s}");
            }
            let stepped = sent_at(&mut view, at(60));
            assert!(stepped <= all, "{name}: {stepped} of {all}");
            assert_eq!(stepped > 0, steps, "{name}: {stepped} of {all}");
            assert_eq!(sent_at(&mut view, at(61)), 0, "{name}, after the step");
        }
    }

    /// With nothing read yet the debrief's window is the last day, which slides with every
    /// poll: its lanes step with the clock's minute, and not again at the first poll after
    /// it.
    #[test]
    fn a_debrief_of_the_last_day_steps_with_the_clock_and_not_with_the_polls() {
        use crate::snapshot::{Answer, HISTORY_DEFAULT};
        use jiff::SignedDuration;

        let left = include_str!("../../tests/fixtures/since-you-left.json");
        let (mut view, minute) = idle(left, 200);
        view.key('7');
        view.snapshot.you.as_mut().expect("you").last_read = None;
        // One claim is held from before the window, with nothing in it.
        let tasks = &mut view.snapshot.tasks;
        let (held, claim) = tasks
            .iter_mut()
            .find_map(|t| Some((t.id.clone(), t.claim.as_mut()?)))
            .expect("a claim");
        claim.claimed_at -= SignedDuration::from_hours(48);
        let mut at = |second, polled: bool| {
            let now = minute + SignedDuration::from_secs(second);
            if polled {
                let Some(Answer::Answered(h)) = &mut view.snapshot.history else {
                    panic!("no history");
                };
                h.tasks.retain(|t| t.task != held);
                h.since = now - HISTORY_DEFAULT;
                h.read_at = Some(now);
            }
            sent_at(&mut view, now)
        };
        assert!(at(8, true) > 0);
        for second in [18, 28, 58] {
            assert_eq!(at(second, true), 0, "the poll at second {second}");
        }
        assert!(at(60, false) > 0, "the minute's end");
        for second in [68, 78, 118] {
            assert_eq!(at(second, true), 0, "the poll at second {second}");
        }
    }

    /// A key's frame drops the image it replaces, so one of the same pixels is sent again
    /// rather than left out: its place would be empty.
    #[test]
    fn a_keys_frame_sends_an_image_again_though_its_pixels_were_there() {
        let (mut view, minute) = idle(include_str!("../../tests/fixtures/needs-you.json"), 200);
        let flat = *view.snapshot.samples.last().expect("a sample");
        view.snapshot.samples = vec![flat; 12];
        assert!(sent_at(&mut view, minute) > 0);
        view.snapshot.samples.push(flat);
        view.pace.asked = Some(Instant::now());
        assert!(sent(&mut view, minute) > 0, "their places are empty");
    }

    /// A snapshot file is shown at the very second it was taken: neither the clock nor its
    /// minute moves its graphics or its words.
    #[test]
    fn a_snapshot_view_is_drawn_at_its_exact_time() {
        use jiff::SignedDuration;

        let (mut view, _) = idle(include_str!("../../tests/fixtures/needs-you.json"), 200);
        view.fresh = None;
        let taken_at = view.snapshot.taken_at;
        assert!(sent_at(&mut view, taken_at) > 0);
        let shown = view.shown.clone();
        let later = taken_at + SignedDuration::from_hours(3);
        assert_eq!(sent_at(&mut view, later), 0, "it follows the clock");
        assert_eq!(view.shown, shown, "its words follow the clock");
        // One taken half a minute on, in the same minute, has its rings further on.
        view.snapshot.taken_at += SignedDuration::from_secs(30);
        let taken_at = view.snapshot.taken_at;
        assert!(sent_at(&mut view, taken_at) > 0, "drawn at the minute");
    }

    /// `r` draws everything again, so images the terminal dropped by itself come back at
    /// once.
    #[test]
    fn r_sends_every_image_again() {
        let (mut view, minute) = idle(include_str!("../../tests/fixtures/needs-you.json"), 200);
        let all = sent_at(&mut view, minute);
        assert!(all > 0);
        assert_eq!(sent_at(&mut view, minute), 0);
        assert_eq!(view.key('r'), Step::Redraw);
        view.pace.asked = Some(Instant::now());
        assert_eq!(sent(&mut view, minute), all);
        assert_eq!(sent_at(&mut view, minute), 0);
    }

    /// A poll that finds the vitals where they were draws the same flat lines, and sends
    /// none of them; one that finds another value does.
    #[test]
    fn a_poll_that_changes_no_pixel_sends_no_image() {
        let (mut view, minute) = idle(include_str!("../../tests/fixtures/needs-you.json"), 200);
        let flat = *view.snapshot.samples.last().expect("a sample");
        view.snapshot.samples = vec![flat; 12];
        assert!(sent_at(&mut view, minute) > 0);
        view.snapshot.samples.push(flat);
        assert_eq!(sent_at(&mut view, minute), 0);
        // Nor is it drawn once more to see that.
        let again = view.compose().expect("a frame");
        assert_eq!(again.took.render, std::time::Duration::ZERO);
        let mut slower = flat;
        slower.read_p95_ms = slower.read_p95_ms.map(|ms| ms * 2.0);
        view.snapshot.samples.push(slower);
        assert_eq!(sent_at(&mut view, minute), 1);
    }

    /// The pane's reply to the last frame in `out`.
    fn reply(out: &str) -> super::Input {
        let (before, _) = out.rsplit_once("H\x1b[?2026l\x1b[6n").expect("a frame");
        let (_, cell) = before.rsplit_once("\x1b[").expect("a cell");
        let (row, col) = cell.split_once(';').expect("a row and a column");
        super::Input::CursorReport {
            row: row.parse().expect("a row"),
            col: col.parse().expect("a column"),
        }
    }

    /// The images a frame went without follow it once the pane has parsed it, and the
    /// clock's next frame waits until it has parsed them too.
    #[test]
    fn late_images_are_sent_by_themselves_once_the_pane_has_parsed_their_frame() {
        let files = super::Files::default();
        let mut view = drawn(&files);
        view.pace.asked = Some(Instant::now());
        let disk = files.hold();
        assert!(!view.send(true).expect("sent"), "drawn");
        drop(disk);
        let frame = written();
        assert_eq!(frame.matches(",t=t;").count(), 0, "none could be made");
        made(&mut view);
        view.pace.hold();
        assert!(!view.send(false).expect("nothing to send"));
        assert!(
            !written().contains("\x1b_G"),
            "sent before the pane was ready"
        );
        view.input(reply(&frame)).expect("handled");
        assert!(!view.send(false).expect("sent"));
        let images = written();
        assert!(images.matches(",t=t;").count() > 5, "{images:?}");
        assert!(!view.painter.busy(), "all of them");
        assert_eq!(view.pace.behind(), 1);
        view.pace.hold();
        assert!(view.send(true).expect("not yet"), "the clock's waits");
        assert!(!written().contains("\x1b[?2026h"));
        view.input(reply(&images)).expect("handled");
        assert!(!view.send(true).expect("sent"));
        assert_ne!(written(), "");
    }

    /// Late images made as files aren't placed once the pane has refused one: under the ids
    /// of those sent inline, their own refusals would end the images for good.
    #[test]
    fn late_images_of_the_medium_before_are_never_sent() {
        let files = super::Files::default();
        let mut view = drawn(&files);
        view.pace.asked = Some(Instant::now());
        let disk = files.hold();
        view.send(true).expect("sent");
        drop(disk);
        let frame = written();
        made(&mut view);
        view.input(reply(&frame)).expect("handled");
        let first = super::kitty::FIRST_ID;
        assert_eq!(view.input(refusal(first)).expect("handled"), Step::Redraw);
        // A drag has begun, so the frame that draws everything again isn't due yet; nor does it
        // come due while a busy machine gets to the next line.
        let never = Instant::now() + Duration::from_secs(3_600);
        view.resizing = Some((never, never));
        assert!(view.send(true).expect("nothing to send"), "still to draw");
        assert_eq!(written(), "");
        view.resizing = None;
        assert!(!view.send(true).expect("sent"));
        made(&mut view);
        view.input(reply(&written())).expect("handled");
        view.send(false).expect("sent");
        assert!(!written().contains(",t=t;"));
        assert!(view.graphics);
    }

    /// A key's frame leaves no image of the state before it where the new one is still being
    /// made; the clock's frame keeps the old one until then, so none flickers.
    #[test]
    fn only_a_frame_that_answers_no_input_keeps_an_image_it_replaces() {
        for by_key in [true, false] {
            let files = super::Files::default();
            let mut view = drawn(&files);
            let disk = files.hold();
            view.compose().expect("a frame");
            drop(disk);
            made(&mut view);
            let mut before = std::collections::HashMap::new();
            for ((slot, hash), image) in view.painter.take() {
                let packed = image.packed.as_ref().expect("nothing is shown yet");
                let hashes = (hash, image.pixels);
                view.images
                    .show(&mut String::new(), slot, hashes, packed, image.size);
                before.insert(slot, hash);
            }
            // The leases have run on: their images change where they are.
            view.snapshot.taken_at += jiff::SignedDuration::from_mins(2);
            view.pace.asked = by_key.then(Instant::now);
            let disk = files.hold();
            view.compose().expect("a frame");
            drop(disk);
            made(&mut view);
            let mut replaced = 0;
            for ((slot, _), _) in view.painter.take() {
                if let Some(hash) = before.get(&slot) {
                    replaced += 1;
                    assert_eq!(view.images.shows(slot, *hash), !by_key, "{slot:?}");
                }
            }
            assert!(replaced > 0, "no image changed where it is");
        }
    }

    #[test]
    fn a_reply_to_an_older_frame_doesnt_let_the_next_go_at_once() {
        let mut view = still(None, None);
        let mut frames = Vec::new();
        for _ in 0..super::pace::MOST_UNPARSED {
            view.pace.asked = Some(Instant::now());
            view.frame().expect("sent");
            frames.push(written());
        }
        assert!(view.pace.asked.is_none(), "answered");
        // With two unparsed, a key's frame may go after twice `OVERTAKE`, which a busy
        // machine can take between any two lines here.
        view.pace.hold();
        view.pace.asked = Some(Instant::now());
        view.input(reply(&frames[0])).expect("handled");
        assert_eq!(view.pace.behind(), super::pace::MOST_UNPARSED - 1);
        assert!(!view.may_draw());
        // It is looked at again when it may go, not at the next tick.
        assert!(view.wait() < super::TICK);
        view.input(reply(&frames[2])).expect("handled");
        assert!(view.may_draw());
    }

    /// An overdue reply is asked for again, without a frame, though no input comes: the
    /// clock's next frame would otherwise wait out a lost one.
    #[test]
    fn an_overdue_reply_is_asked_for_again() {
        let mut view = still(None, None);
        view.frame().expect("sent");
        written();
        assert!(view.wait() < super::TICK, "looked at at the next tick");
        // The reply is overdue by then, and the clock's frame not yet due. That is asked of
        // that moment: a busy machine can take past `ACK_WAIT` between any two lines here.
        let overdue = std::time::Duration::from_millis(110);
        let sent = view.pace.last_sent().expect("a frame unparsed");
        assert!(!view.may_draw_at(sent + overdue));
        std::thread::sleep(overdue);
        view.send(false).expect("asked");
        let asked = written();
        assert!(asked.ends_with("H\x1b[6n"), "{asked:?}");
        assert!(!asked.contains("2026"), "a frame was sent");
        // Asking is no reply: the clock's frame still waits for one.
        view.pace.hold();
        assert!(!view.may_draw());
        view.input(reply(&asked.replace("\x1b[6n", "\x1b[?2026l\x1b[6n")))
            .expect("handled");
        assert!(view.may_draw());
    }

    /// The last position read is on the disk once the view has gone, however fast it
    /// followed the ones before.
    #[test]
    fn the_newest_read_positions_are_kept_when_the_view_ends() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let now = jiff::Timestamp::now();
        for round in 0..20 {
            let path = dir.path().join(format!("read-{round}.toml"));
            let mut kept = super::Kept::open(Some(path.clone()));
            for n in 0..200 {
                let agent: muster_core::AgentId =
                    format!("mac:a{}", n % 7).parse().expect("an agent");
                kept.mark(&agent, now + jiff::SignedDuration::from_millis(n), now);
            }
            let newest = kept.reads.clone();
            drop(kept);
            assert_eq!(crate::state::Reads::load(&path), newest);
        }
    }

    #[test]
    fn read_positions_that_cant_be_kept_are_said_once() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        // A file where the directory should be.
        std::fs::write(dir.path().join("state"), "").expect("written");
        let mut kept = super::Kept::open(Some(dir.path().join("state").join("read.toml")));
        let agent: muster_core::AgentId = "mac:r4-notifier".parse().expect("an agent");
        let mut said = 0;
        for n in 1..=2 {
            let at = jiff::Timestamp::from_second(n).expect("a time");
            kept.mark(&agent, at, at);
            let until = Instant::now() + std::time::Duration::from_secs(20);
            // The second failure is taken and not said; the first is waited for.
            while said == 0 && Instant::now() < until {
                said += usize::from(kept.failure().is_some());
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        said += usize::from(kept.failure().is_some());
        assert_eq!(said, 1);
        assert!(kept.reads.get(&agent).is_some(), "still read, here");
    }

    #[test]
    fn a_refused_inline_image_goes_straight_to_the_text_forms() {
        let mut view = still(None, None);
        view.graphics = true;
        let id = send_one(&mut view);
        assert_eq!(view.input(refusal(id)).expect("handled"), Step::Redraw);
        assert!(!view.graphics);
    }

    #[test]
    fn the_trace_records_what_changed_a_frame_and_why() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("trace");
        let mut view = still(None, None);
        view.trace = Some(std::fs::File::create(&path).expect("created"));
        view.follow.pinned = false;
        view.graphics = true;
        view.images = Images::new(Medium::TempFile, super::Files::default());
        view.size = PaneSize {
            cols: 1,
            rows: 1,
            width_px: 0,
            height_px: 0,
        };
        let first = view.compose().expect("composed");
        view.trace_frame(Instant::now(), Instant::now(), &first);
        let inputs = [
            super::Input::Scheme { dark: false },
            super::Input::Background(0.98),
            super::Input::Background(0.98),
            super::Input::Background(0.05),
            super::Input::Resized(Some(PaneSize {
                cols: 120,
                rows: 34,
                width_px: 1680,
                height_px: 1088,
            })),
        ];
        for input in inputs {
            view.input(input).expect("handled");
        }
        let id = send_one(&mut view);
        view.input(refusal(id)).expect("handled");
        let full = view.compose().expect("composed");
        view.trace_frame(Instant::now(), Instant::now(), &full);
        let again = view.compose().expect("composed");
        view.trace_frame(Instant::now(), Instant::now(), &again);
        let id = send_one(&mut view);
        view.input(refusal(id)).expect("handled");
        let trace = std::fs::read_to_string(&path).expect("the trace");
        let lines: Vec<&str> = trace.lines().collect();
        let want = [
            "1 full (start)",
            "scheme light -> light",
            "theme dark -> light",
            "background 0.98 -> light",
            "background 0.05 -> dark",
            "theme light -> dark",
            "(report)",
            "refused: i=",
            "ENOENT:No such file or directory -> medium temp-file -> inline",
            "1 full (medium)",
            "0 full",
            "-> text forms (inline)",
        ];
        // Each in order, one line each: the same background twice is one line.
        let mut at = 0;
        for w in want {
            let found = lines[at..]
                .iter()
                .position(|l| l.contains(w))
                .unwrap_or_else(|| panic!("{w:?} after line {at} in:\n{trace}"));
            at += found + usize::from(!w.starts_with("refused"));
        }
        assert_eq!(trace.matches("background 0.98").count(), 1, "{trace}");
    }

    /// Rex reports the size (mode 2048) for every size its app asks for, the same one too,
    /// which its Mac app before 1.0.2 did each time a tab was shown again. The pane still
    /// holds the last frame then, so nothing is drawn (GitHub #1002).
    #[test]
    fn a_report_of_the_size_it_has_draws_nothing() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("trace");
        let mut view = still(None, None);
        // The size read counts before the one reported, where the test has a terminal.
        view.size = super::term::size().unwrap_or(PaneSize {
            cols: 171,
            rows: 57,
            width_px: 2394,
            height_px: 1596,
        });
        view.compose().expect("composed");
        view.trace = Some(std::fs::File::create(&path).expect("created"));
        for _ in 0..3 {
            let same = super::Input::Resized(Some(view.size));
            assert_eq!(view.input(same).expect("handled"), Step::Stay);
        }
        assert!(view.settled(), "no resize waits to settle");
        let next = view.compose().expect("composed");
        assert_eq!(next.full, None, "the next frame isn't a whole one");
        let trace = std::fs::read_to_string(&path).expect("the trace");
        assert_eq!(trace, "", "no size line");
    }

    #[test]
    fn the_trace_names_only_the_terminals_four_variables_without_controls() {
        let env = |name: &str| match name {
            "TERM" => Some("xterm-kitty".to_owned()),
            "TERM_PROGRAM" => Some("Rex\x1b]0;owned\x07".to_owned()),
            "MUSTER_TOKEN" => Some("secret".to_owned()),
            _ => None,
        };
        let line = super::terminal_identity(env);
        assert_eq!(
            line,
            "TERM=xterm-kitty TERM_PROGRAM=Rex]0;owned TERM_PROGRAM_VERSION=- VTE_VERSION=-"
        );
    }

    #[test]
    fn audit_the_trace_says_when_a_refusal_or_a_report_changes_nothing() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("trace");
        let mut view = still(None, None);
        view.trace = Some(std::fs::File::create(&path).expect("created"));
        // The theme is pinned: a scheme report and a new background change nothing.
        assert!(view.follow.pinned);
        let pinned = [
            super::Input::Scheme { dark: false },
            super::Input::Background(0.98),
        ];
        for input in pinned {
            assert_eq!(view.input(input).expect("handled"), Step::Stay);
        }
        assert_eq!(view.theme.mode(), Mode::Dark);
        // Two files refused from one frame: the second was sent before the switch.
        view.graphics = true;
        view.images = Images::new(Medium::TempFile, super::Files::default());
        let first = send_one(&mut view);
        let second = send_one(&mut view);
        assert_eq!(view.input(refusal(first)).expect("handled"), Step::Redraw);
        assert_eq!(view.input(refusal(second)).expect("handled"), Step::Stay);
        // The full frame deletes the images, and sends them again inline. A refused
        // inline image leaves the text forms; a refusal after them changes nothing.
        view.images.clear(&mut String::new());
        let inline = send_one(&mut view);
        assert_eq!(view.input(refusal(inline)).expect("handled"), Step::Redraw);
        assert_eq!(view.input(refusal(inline)).expect("handled"), Step::Stay);
        let trace = std::fs::read_to_string(&path).expect("the trace");
        let want = [
            "scheme light (theme pinned)".to_owned(),
            "background 0.98 -> theme pinned".to_owned(),
            format!(
                "refused: i={first} ENOENT:No such file or directory -> medium temp-file -> inline"
            ),
            format!(
                "refused: i={second} ENOENT:No such file or directory (sent before the switch)"
            ),
            format!("refused: i={inline} ENOENT:No such file or directory -> text forms (inline)"),
            format!("refused: i={inline} ENOENT:No such file or directory (text forms already)"),
        ];
        let lines: Vec<&str> = trace.lines().collect();
        assert_eq!(lines, want, "{trace}");
    }

    #[test]
    fn you_are_read_with_every_good_read_and_r_reads_at_once() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;

        let polls = Arc::new(AtomicUsize::new(0));
        let yours = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        let (ask_tx, ask_rx) = mpsc::channel();
        let reader = {
            let (polls, yours) = (Arc::clone(&polls), Arc::clone(&yours));
            thread::spawn(move || {
                super::reads(
                    |now, _| {
                        // The first read fails: nothing is read as you with it.
                        if polls.fetch_add(1, Ordering::SeqCst) == 0 {
                            Err(muster::client::ClientError::Status(503))
                        } else {
                            Ok(Snapshot::empty(now))
                        }
                    },
                    |now| {
                        yours.fetch_add(1, Ordering::SeqCst);
                        super::ForYou {
                            agent: "mac:human".parse().expect("an agent"),
                            at: now,
                            push: crate::snapshot::Answer::TooOld,
                            inbox: crate::snapshot::Answer::TooOld,
                            last_read: None,
                        }
                    },
                    |snapshot, _| {
                        // The history is read after you, with each good read.
                        assert!(snapshot.you.is_some());
                        crate::snapshot::Answer::TooOld
                    },
                    // Long enough that only an ask reads again within the test.
                    Duration::from_secs(600),
                    |next| tx.send(next).is_ok(),
                    &ask_rx,
                    mpsc::Receiver::recv_timeout,
                );
            })
        };
        let next = || {
            rx.recv_timeout(Duration::from_secs(10))
                .expect("a snapshot")
        };
        let failed = next();
        assert!(failed.failure.is_some() && failed.you.is_none());
        // Each good read reads as you; `r` reads at once, without waiting out `every`.
        for n in 1..=3 {
            ask_tx.send(()).expect("the reader is there");
            let read = next();
            assert!(read.failure.is_none() && read.you.is_some(), "read {n}");
            assert_eq!(yours.load(Ordering::SeqCst), n);
        }
        drop(ask_tx);
        drop(rx);
        reader.join().expect("the reader ends");
    }

    #[test]
    fn the_pause_doubles_while_polls_fail_up_to_the_most() {
        use std::time::Duration;

        use super::{MOST_PAUSE, pause};
        let secs = Duration::from_secs;
        let every = secs(2);
        let pauses: Vec<u64> = (0..8).map(|n| pause(every, n).as_secs()).collect();
        assert_eq!(pauses, [2, 2, 4, 8, 16, 30, 30, 30]);
        assert_eq!(pause(every, u32::MAX), MOST_PAUSE);
        // `--every` longer than the most is kept.
        for failures in [0, 1, 5] {
            assert_eq!(pause(secs(60), failures), secs(60));
        }
    }

    /// The reader waits longer between polls while they fail, and reads at its usual pace
    /// again after a good one.
    #[test]
    fn failing_polls_are_spaced_out_until_one_is_answered() {
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;

        let every = Duration::from_millis(100);
        let (tx, rx) = mpsc::channel();
        let (ask_tx, ask_rx) = mpsc::channel::<()>();
        let (at_tx, at) = mpsc::channel();
        let (pause_tx, pauses) = mpsc::channel();
        let reader = thread::spawn(move || {
            let mut polls = 0;
            super::reads(
                |now, _| {
                    polls += 1;
                    let _ = at_tx.send(Instant::now());
                    // Five polls fail, then the server is back.
                    if polls <= 5 {
                        Err(muster::client::ClientError::Status(503))
                    } else {
                        Ok(Snapshot::empty(now))
                    }
                },
                |now| super::ForYou {
                    agent: "mac:human".parse().expect("an agent"),
                    at: now,
                    push: crate::snapshot::Answer::TooOld,
                    inbox: crate::snapshot::Answer::TooOld,
                    last_read: None,
                },
                |_, _| crate::snapshot::Answer::TooOld,
                every,
                |next| tx.send(next).is_ok(),
                &ask_rx,
                |ask, pause| {
                    let _ = pause_tx.send(pause);
                    ask.recv_timeout(pause)
                },
            );
        });
        let times: Vec<Instant> = (0..7)
            .map(|_| at.recv_timeout(Duration::from_secs(60)).expect("a poll"))
            .collect();
        drop(ask_tx);
        drop(rx);
        reader.join().expect("the reader ends");
        // What it waits for is asserted, not how long a wait took, which a loaded machine
        // stretches: the usual pause again after the good poll.
        let asked: Vec<Duration> = pauses.try_iter().take(6).collect();
        assert_eq!(asked, [1, 2, 4, 8, 16, 1].map(|times| every * times));
        // And the waits are real.
        let gaps: Vec<Duration> = times.windows(2).map(|w| w[1] - w[0]).collect();
        for (gap, pause) in gaps.iter().zip(&asked) {
            assert!(gap >= pause, "{gaps:?}");
        }
    }

    #[test]
    fn what_has_queued_up_is_taken_in_one_turn() {
        let mut view = still(None, None);
        let (tx, rx) = std::sync::mpsc::channel();
        for _ in 0..100 {
            tx.send((Instant::now(), super::Input::Attributes))
                .expect("queued");
        }
        tx.send((Instant::now(), super::Input::Key('t')))
            .expect("queued");
        let first = rx.recv().expect("queued");
        assert_eq!(view.take_inputs(first, &rx).expect("taken"), Step::Redraw);
        assert!(rx.try_recv().is_err(), "left for another turn");
        assert!(view.text_form, "the last one was acted on");
    }

    /// A poll that failed reads no detail: each read would be tried in vain.
    #[test]
    fn details_are_read_again_only_after_a_good_poll() {
        let mut view = still(None, None);
        let polls = super::Waiting::default();
        let (ask_tx, ask_rx) = std::sync::mpsc::channel();
        view.fresh = Some(std::sync::Arc::clone(&polls));
        view.focus_ask = Some(ask_tx);
        view.details.push((
            crate::focus::Focus::Task("mus-88".parse().expect("an id")),
            0,
        ));
        let failed = view
            .snapshot
            .clone()
            .failed(view.snapshot.taken_at, "gone".to_owned());
        assert!(!view.take_polls(), "nothing was read");
        super::leave(&polls, failed);
        assert!(view.take_polls());
        assert!(ask_rx.try_recv().is_err(), "read after a failed poll");
        super::leave(&polls, Snapshot::empty(view.snapshot.taken_at));
        assert!(view.take_polls());
        assert!(ask_rx.try_recv().is_ok(), "not read after a good poll");
    }

    /// What a poll didn't read is kept from the snapshot on screen, rather than lost.
    #[test]
    fn a_poll_follows_what_is_on_screen_rather_than_replacing_it() {
        let mut view = still(None, None);
        let polls = super::Waiting::default();
        view.fresh = Some(std::sync::Arc::clone(&polls));
        let at = view.snapshot.taken_at;
        view.snapshot.samples.push(crate::snapshot::VitalSample {
            at,
            read_p95_ms: Some(3.0),
            write_p95_ms: None,
            memory: None,
        });
        let sampled = view.snapshot.samples.len();
        super::leave(&polls, Snapshot::empty(at));
        assert!(view.take_polls());
        assert_eq!(view.snapshot.samples.len(), sampled, "the history is gone");
    }

    /// The poll's thread ends once the view is gone, rather than reading the server on for
    /// no one.
    #[test]
    fn the_poll_reader_stops_once_the_view_is_gone() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::thread;
        use std::time::Duration;

        use muster::client::{Client, Policy};
        use muster::config::{Environment, Settings};
        use muster_testkit::net::RefusingPort;

        // A server that isn't there: a port that refuses, held to the end of the test, so
        // that no other test's server is given it and gets these reads.
        let port = RefusingPort::hold();
        let dir = tempfile::tempdir().expect("a temporary directory");
        let conf = dir.path().join("muster");
        std::fs::create_dir(&conf).expect("made");
        let config = format!("server = \"{}\"\nmachine = \"mac\"\n", port.url());
        std::fs::write(conf.join("config.toml"), config).expect("written");
        let token = conf.join("token");
        std::fs::write(&token, "stub-token\n").expect("written");
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).expect("set");
        let settings = Settings::load(&Environment {
            xdg_config_home: Some(dir.path().to_owned()),
            ..Environment::default()
        })
        .expect("settings");
        let client = || {
            let policy = Policy {
                unreachable: Duration::ZERO,
                ..Policy::default()
            };
            Client::with_policy(
                settings.server.clone(),
                settings.token.clone(),
                "mac:muster-ui".parse().expect("an agent"),
                None,
                policy,
            )
        };
        let (waiting, ask) = super::spawn_reads(client(), client(), Duration::from_secs(600));
        let end = Instant::now() + Duration::from_secs(30);
        let until = |what: &str, done: &dyn Fn() -> bool| {
            while !done() {
                assert!(Instant::now() < end, "{what}");
                thread::sleep(Duration::from_millis(10));
            }
        };
        until("no poll", &|| super::take(&waiting).is_some());
        drop(waiting);
        // The next poll finds no one to leave it for, and the reader's end of `ask` goes
        // with its thread.
        until("the reader still reads", &|| ask.send(()).is_err());
    }

    /// While the loop is held, in a write to a stalled pane say, one snapshot waits for
    /// it however many polls go by, and taking it is as taking each in turn.
    #[test]
    fn polls_the_loop_hasnt_taken_wait_as_one_that_loses_nothing() {
        use crate::snapshot::{Answer, ForYou, VitalSample};

        let at = |s| jiff::Timestamp::from_second(s).expect("a time");
        let polls: Vec<Snapshot> = (1..=2000)
            .map(|n| {
                let mut poll = Snapshot::empty(at(n));
                poll.samples.push(VitalSample {
                    at: at(n),
                    read_p95_ms: None,
                    write_p95_ms: None,
                    memory: None,
                });
                // The last polls fail: they read nothing as you.
                if n <= 1998 {
                    poll.you = Some(ForYou {
                        agent: "mac:human".parse().expect("an agent"),
                        at: at(n),
                        push: Answer::TooOld,
                        inbox: Answer::TooOld,
                        last_read: None,
                    });
                }
                poll
            })
            .collect();
        let in_turn = polls.iter().fold(Snapshot::empty(at(0)), |held, next| {
            held.followed_by(next.clone())
        });

        let waiting = super::Waiting::default();
        for poll in polls {
            super::leave(&waiting, poll);
        }
        let one = super::take(&waiting).expect("what waits");
        assert!(super::take(&waiting).is_none(), "taken once");
        assert_eq!(Snapshot::empty(at(0)).followed_by(one), in_turn);
        assert_eq!(in_turn.taken_at, at(2000));
        assert_eq!(in_turn.samples.len(), 1440, "a day of samples at most");
        assert_eq!(in_turn.you.map(|you| you.at), Some(at(1998)));
    }

    /// A history read that fails (one busy task read, under the server's read gate, #472)
    /// keeps what the last good one read: the next poll reads again only the tasks whose
    /// revision moved, not every changed task.
    #[test]
    fn a_failed_history_read_keeps_the_last_good_one_for_the_next() {
        use std::sync::mpsc;
        use std::sync::{Arc, Mutex};
        use std::thread;
        use std::time::Duration;

        use crate::snapshot::{Answer, History};

        let good = History {
            since: jiff::Timestamp::UNIX_EPOCH,
            tasks: Vec::new(),
            not_read: 7,
            read_at: None,
        };
        let given: Arc<Mutex<Vec<Option<History>>>> = Arc::default();
        let (tx, rx) = mpsc::channel();
        let (ask_tx, ask_rx) = mpsc::channel();
        let reader = {
            let (given, good) = (Arc::clone(&given), good.clone());
            thread::spawn(move || {
                super::reads(
                    |now, _| Ok(Snapshot::empty(now)),
                    |now| super::ForYou {
                        agent: "mac:human".parse().expect("an agent"),
                        at: now,
                        push: Answer::TooOld,
                        inbox: Answer::TooOld,
                        last_read: None,
                    },
                    |_, previous| {
                        let mut given = given.lock().expect("not poisoned");
                        given.push(previous.cloned());
                        // Good, then busy, then good again.
                        if given.len() == 2 {
                            Answer::Failed("busy".to_owned())
                        } else {
                            Answer::Answered(good.clone())
                        }
                    },
                    Duration::from_secs(600),
                    |next| tx.send(next).is_ok(),
                    &ask_rx,
                    mpsc::Receiver::recv_timeout,
                );
            })
        };
        let next = || {
            rx.recv_timeout(Duration::from_secs(10))
                .expect("a snapshot")
        };
        next();
        for _ in 0..2 {
            ask_tx.send(()).expect("the reader is there");
            next();
        }
        drop(ask_tx);
        drop(rx);
        reader.join().expect("the reader ends");
        let given = given.lock().expect("not poisoned");
        assert_eq!(
            *given,
            vec![None, Some(good.clone()), Some(good)],
            "the busy read's poll is not the cache"
        );
    }

    #[test]
    fn a_broken_ui_toml_is_a_note_and_c_mends_it() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("ui.toml");
        std::fs::write(&path, "style = [").expect("written");
        let (style, error) = crate::config::chosen(None, Some(&path));
        assert_eq!(style, Style::Vivid);
        let line = error.map(|e| e.one_line());
        let mut view = still(Some(path.clone()), line.as_deref());
        let (note, until) = view.note.clone().expect("a note");
        assert!(note.contains(&path.display().to_string()), "{note}");
        assert!(note.contains("isn't TOML"), "{note}");
        assert!(until > Instant::now() + std::time::Duration::from_secs(10));
        view.opened = Some(("mus-88".parse().expect("an id"), 0));
        assert_eq!(view.key('c'), Step::Redraw);
        view.reads.finish();
        assert!(matches!(
            crate::config::chosen(None, Some(&path)),
            (Style::Quiet, None)
        ));
    }

    /// While set, [`held_write`] holds the write of the style.
    static HELD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// A write of the style that waits while [`HELD`], for five minutes at most.
    fn held_write(path: &Path, style: Style) -> Result<(), String> {
        let end = Instant::now() + Duration::from_secs(300);
        while HELD.load(std::sync::atomic::Ordering::SeqCst) && Instant::now() < end {
            thread::sleep(Duration::from_millis(5));
        }
        crate::config::save_style(path, style).map_err(|e| e.to_string())
    }

    /// `c` doesn't wait for the disk: the style is kept on a thread of its own, however long
    /// the write takes.
    #[test]
    fn c_does_not_wait_for_ui_toml_to_be_written() {
        use std::sync::atomic::Ordering;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("ui.toml");
        let mut view = still(Some(path.clone()), None);
        view.reads.write_style = held_write;
        view.opened = Some(("mus-88".parse().expect("an id"), 0));
        HELD.store(true, Ordering::SeqCst);
        assert_eq!(view.key('c'), Step::Redraw);
        assert!(!path.exists(), "it waited for the write, which is held");
        HELD.store(false, Ordering::SeqCst);
        assert_eq!(
            view.note.as_ref().map(|n| n.0.as_str()),
            Some("colour: quiet")
        );
        view.reads.finish();
        assert_eq!(
            crate::config::style(&path).expect("kept"),
            Some(Style::Quiet)
        );
    }

    /// The writes `refuses_quiet` has seen.
    static WRITES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// A write that fails for the quiet style only.
    fn refuses_quiet(_: &Path, style: Style) -> Result<(), String> {
        WRITES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if style == Style::Quiet {
            Err("not today".to_owned())
        } else {
            Ok(())
        }
    }

    /// Waits until `WRITES` has reached `n`.
    fn writes_reach(n: usize) {
        let end = Instant::now() + Duration::from_secs(20);
        while WRITES.load(std::sync::atomic::Ordering::SeqCst) < n {
            assert!(Instant::now() < end, "never written");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// A style that can't be kept is said by the loop when it comes to know; one that a
    /// later `c` has replaced, and that was kept, is not.
    #[test]
    fn a_style_that_cant_be_kept_is_said_when_it_is_known_and_only_while_it_is_the_style() {
        use std::sync::atomic::Ordering;
        let mut view = still(Some(PathBuf::from("ui.toml")), None);
        view.reads.write_style = refuses_quiet;
        view.opened = Some(("mus-88".parse().expect("an id"), 0));
        let before = WRITES.load(Ordering::SeqCst);
        assert_eq!(view.key('c'), Step::Redraw);
        let end = Instant::now() + Duration::from_secs(20);
        while !view.say_what_was_not_kept() {
            assert!(Instant::now() < end, "never said");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            view.note.as_ref().map(|n| n.0.as_str()),
            Some("colour: quiet (not kept: not today)")
        );
        // Vivid again, which is kept; then quiet, which isn't, and vivid once more: the
        // second write starts only after the failure of the first was sent, so by the
        // time the third has started the loop has a failure of a style no longer in use.
        for n in 2..=4 {
            assert_eq!(view.key('c'), Step::Redraw);
            writes_reach(before + n);
        }
        assert_eq!(view.theme.style(), Style::Vivid);
        assert!(!view.say_what_was_not_kept(), "said of a style not in use");
        assert_eq!(
            view.note.as_ref().map(|n| n.0.as_str()),
            Some("colour: vivid")
        );
        // And one that has nowhere to go is said at once.
        let mut view = still(None, None);
        view.opened = Some(("mus-88".parse().expect("an id"), 0));
        view.key('c');
        assert_eq!(
            view.note.map(|n| n.0).as_deref(),
            Some("colour: quiet (not kept: no configuration directory)")
        );
    }

    /// Ending the view waits for what the thread was asked to keep.
    #[test]
    fn a_saver_finishes_what_it_was_asked_before_it_ends() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("kept");
        let (release, waiting) = mpsc::channel::<()>();
        let saver = {
            let path = path.clone();
            super::Saver::start(move |n: u8| {
                let _ = waiting.recv();
                std::fs::write(&path, [n]).map_err(|e| e.to_string())
            })
        };
        saver.ask.send(7).expect("asked");
        let ended = thread::spawn(move || saver.finish());
        thread::sleep(Duration::from_millis(100));
        assert!(!ended.is_finished(), "it didn't wait");
        release.send(()).expect("released");
        ended.join().expect("ended");
        assert_eq!(std::fs::read(&path).expect("kept"), [7]);
    }

    /// The frame on screen, a line a row, and that nothing in it acts on the pane.
    fn on_screen(view: &mut View) -> String {
        view.frame().expect("a frame");
        let cells = view.shown.as_ref().expect("a frame");
        let mut out = String::new();
        super::cells::draw(&mut out, None, cells);
        only_our_escapes(&out);
        (0..cells.area.height)
            .map(|y| {
                let row = (0..cells.area.width).map(|x| cells[(x, y)].symbol());
                row.collect::<String>().trim_end().to_owned() + "\n"
            })
            .collect()
    }

    /// Waits for the text from outside that the open sheet asked for.
    fn outside_came(view: &mut View) {
        let end = Instant::now() + Duration::from_secs(20);
        while !view.outside.take() {
            assert!(Instant::now() < end, "no answer");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// `u` in a task's detail reads what people from outside wrote, as you, and nothing else
    /// does. It is quoted, with what a pane would act on written out; no snapshot holds it, and
    /// it goes with its sheet.
    #[test]
    fn what_strangers_wrote_is_read_at_a_key_and_goes_with_its_sheet() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static ASKED: AtomicUsize = AtomicUsize::new(0);
        let asked = || ASKED.load(Ordering::SeqCst);
        let mut view = still(None, None);
        view.snapshot =
            serde_json::from_str(include_str!("../../tests/fixtures/agent-detail.json"))
                .expect("the fixture");
        view.outside = super::Outside::with(|id| {
            ASKED.fetch_add(1, Ordering::SeqCst);
            let note = serde_json::json!({
                "task": id, "author": "pc:ci-reporter", "kind": "outside",
                "body": format!("{HOSTILE}\n\nzebrafinch \u{202e}here"),
                "created_at": "2026-12-08T10:00:00Z", "source": "https://example.com/2 t"
            });
            Ok(vec![serde_json::from_value(note).expect("a note")])
        });
        let id: muster_core::TaskId = "mus-74".parse().expect("an id");
        view.open(Focus::Task(id.clone()));
        view.key('r');
        let _ = on_screen(&mut view);
        assert_eq!(asked(), 0, "only the key asks");

        assert_eq!(view.key('u'), Step::Redraw);
        assert_eq!(view.on(), On::Outside);
        assert!(on_screen(&mut view).contains("reading it as you"));
        outside_came(&mut view);
        let shown = on_screen(&mut view);
        for expected in [
            "UNTRUSTED: people who can't write to the repository",
            "https://example.com/2 t",
            "  > x\\u{1b}]52;c;ZXZpbA==\\u{7}\\u{1b}]0;owned",
            "  >\n   > zebrafinch \\u{202e}here\n",
            "@mus-74/outside",
        ] {
            assert!(shown.contains(expected), "{expected:?}:\n{shown}");
        }
        let snapshot = serde_json::to_string(&view.snapshot).expect("JSON");
        assert!(
            !snapshot.contains("zebrafinch"),
            "the text is in a snapshot"
        );
        // To read now reads it again, and shows what it has until then.
        view.key('r');
        assert!(on_screen(&mut view).contains("zebrafinch"));
        outside_came(&mut view);
        assert_eq!(asked(), 2);

        assert_eq!(view.back(), Step::Redraw);
        assert!(!on_screen(&mut view).contains("zebrafinch"));
        assert_eq!(view.details, [(Focus::Task(id), 0)]);
        // Opened again, it is read again: nothing was kept.
        view.key('u');
        assert!(on_screen(&mut view).contains("reading it as you"));
    }

    /// No screen shows the text of a note from outside, whatever the server sent with it: only
    /// its length and its link.
    #[test]
    fn no_screen_shows_what_strangers_wrote() {
        let text = include_str!("../../tests/fixtures/since-you-left.json");
        let mut s: Value = serde_json::from_str(text).expect("the fixture");
        for d in s["details"].as_array_mut().expect("the details") {
            for n in d["notes"].as_array_mut().into_iter().flatten() {
                n["kind"] = Value::from("outside");
                n["body"] = Value::from("zebrafinch PR #9");
                n["source"] = Value::from("https://example.com/2 t");
            }
        }
        let s: Snapshot = serde_json::from_value(s).expect("a snapshot");
        let mut view = still(None, None);
        view.snapshot = s.clone();
        for (cols, rows) in [(200, 120), (60, 200)] {
            (view.size.cols, view.size.rows) = (cols, rows);
            for tab in ['1', '2', '3', '4', '5', '6', '7'] {
                view.key(tab);
                let shown = on_screen(&mut view);
                assert!(!shown.contains("zebrafinch"), "{tab} at {cols}:\n{shown}");
            }
            let noted = s.details.iter().filter(|d| {
                let notes = d.notes.as_ref();
                notes.is_some_and(|notes| !notes.is_empty())
            });
            let mut seen = 0;
            for d in noted {
                view.open(Focus::Task(d.task.id.clone()));
                for brief in [false, true] {
                    if brief {
                        view.key('b');
                    }
                    let shown = on_screen(&mut view);
                    assert!(!shown.contains("zebrafinch"), "{brief}, {cols}:\n{shown}");
                    let length = "Withheld: 16 characters from outside";
                    assert!(shown.contains(length), "{brief}, {cols}:\n{shown}");
                }
                view.back();
                let shown = on_screen(&mut view);
                let keys = shown.lines().rfind(|l| !l.trim().is_empty());
                assert!(
                    cols < 200 || keys.is_some_and(|k| k.contains("from outside")),
                    "its key:\n{shown}"
                );
                view.back();
                seen += 1;
            }
            assert!(seen > 0, "the fixture has no notes");
        }
    }

    #[test]
    fn a_detail_opens_over_the_screen_and_escape_steps_back_through_them() {
        let mut view = still(None, None);
        view.snapshot =
            serde_json::from_str(include_str!("../../tests/fixtures/agent-detail.json"))
                .expect("the fixture");
        let task = Focus::Task("mus-74".parse().expect("an id"));
        let top = |view: &View| view.details.last().map(|(f, _)| f.clone());
        assert_eq!(view.open(task.clone()), Step::Redraw);
        // Opening what is on top again changes nothing.
        assert_eq!(view.open(task.clone()), Step::Stay);
        // `b` shows the whole task over its detail; Escape closes that first.
        assert_eq!(view.key('b'), Step::Redraw);
        assert!(view.opened.is_some());
        assert_eq!(view.back(), Step::Redraw);
        assert!(view.opened.is_none());
        assert_eq!(top(&view), Some(task.clone()));
        // `a` opens the agent that held it, `o` there its claim.
        assert_eq!(view.key('a'), Step::Redraw);
        assert_eq!(
            top(&view),
            Some(Focus::Agent("mac:k11-contract".parse().expect("an agent")))
        );
        // It holds no claim now: `o` does nothing.
        assert_eq!(view.key('o'), Step::Stay);
        // Opening a detail already in the stack goes back to it.
        assert_eq!(view.open(task.clone()), Step::Redraw);
        assert_eq!(view.details.len(), 1);
        let r4 = Focus::Agent("mac:r4-notifier".parse().expect("an agent"));
        view.open(r4.clone());
        assert_eq!(view.key('o'), Step::Redraw);
        assert_eq!(
            top(&view),
            Some(Focus::Task("mus-88".parse().expect("an id")))
        );
        // `j` scrolls the one on top; `t` and `r` leave the stack as it is.
        assert_eq!(view.key('j'), Step::Redraw);
        assert_eq!(view.details.last().map(|(_, s)| *s), Some(1));
        view.key('t');
        view.key('r');
        assert_eq!(view.details.len(), 3);
        // Escape steps back one at a time, and the screen under them stays.
        view.screen = Screen::Health;
        for _ in 0..3 {
            assert_eq!(view.back(), Step::Redraw);
        }
        assert_eq!(view.details, []);
        assert_eq!(view.screen, Screen::Health);
        // A view's key closes every detail.
        view.open(r4);
        assert_eq!(view.key('1'), Step::Redraw);
        assert_eq!(view.details, []);
    }

    use crate::focus::Focus;
    use crate::live::marks::{Marked, Marks};
    use muster_core::NoticeNumber;

    fn number(n: u64) -> NoticeNumber {
        NoticeNumber::new(n)
    }

    /// The inbox on a pane of `size`, a frame drawn, whose marks go to `write`.
    fn inbox(
        (cols, rows): (u16, u16),
        write: impl FnMut(NoticeNumber) -> Marked + Send + 'static,
    ) -> View {
        let mut view = still(None, None);
        view.snapshot =
            serde_json::from_str(include_str!("../../tests/fixtures/since-you-left.json"))
                .expect("the fixture");
        view.inbox.marks = Marks::with(write);
        (view.size.cols, view.size.rows) = (cols, rows);
        view.key('5');
        view.compose().expect("a frame");
        view
    }

    /// Clicks the first cell of the region that does `target`, and draws what came of it.
    pub(super) fn click(view: &mut View, target: &Target) -> Step {
        let hot = view.hot.iter().rev().find(|(_, t)| t == target);
        let (area, _) = hot.unwrap_or_else(|| panic!("no click does {target:?}"));
        let (x, y) = (area.x + 1, area.y + 1);
        let step = view.mouse(0, x, y, true);
        view.compose().expect("a frame");
        step
    }

    pub(super) fn press(view: &mut View, key: char) -> Step {
        let step = view.key(key);
        view.compose().expect("a frame");
        step
    }

    /// Waits for the server's answers, as the loop does, and draws what came of them.
    fn answered(view: &mut View) {
        let end = Instant::now() + std::time::Duration::from_secs(20);
        while view.inbox.marks.waiting() {
            assert!(Instant::now() < end, "no answer");
            view.take_marks();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        view.compose().expect("a frame");
    }

    fn unread(view: &View) -> usize {
        match Model::new(&view.snapshot, view.snapshot.taken_at, TimeZone::UTC).unread() {
            crate::model::Yours::Known((n, _)) => n,
            other => panic!("{other:?}"),
        }
    }

    fn said(view: &View) -> &str {
        view.note.as_ref().map_or("", |(note, _)| note)
    }

    fn selected(view: &View) -> Option<u64> {
        view.inbox.options.selected.map(NoticeNumber::get)
    }

    const SIZES: [(u16, u16); 2] = [(171, 57), (54, 57)];

    /// The oldest notice is marked read alone, by `n` and `m` or by a click on its mark. The
    /// count follows the server's answer, not the next poll, and nothing changes before it.
    #[test]
    fn a_notice_is_marked_read_by_key_and_by_click_once_the_server_says_so() {
        for size in SIZES {
            for by_key in [true, false] {
                let (go, held) = std::sync::mpsc::channel::<()>();
                let mut view = inbox(size, move |n| {
                    let _ = held.recv();
                    Ok(n)
                });
                let (ask, asked) = std::sync::mpsc::channel();
                view.read_now = Some(ask);
                assert_eq!(unread(&view), 21);
                if by_key {
                    assert_eq!(press(&mut view, 'n'), Step::Redraw);
                    assert_eq!(selected(&view), Some(1871), "the oldest first");
                    assert_eq!(press(&mut view, 'm'), Step::Redraw);
                } else {
                    let mark = Target::ReadThrough(number(1871));
                    assert_eq!(click(&mut view, &mark), Step::Redraw);
                }
                assert!(!view.take_marks(), "answered before the server did");
                assert_eq!(unread(&view), 21);
                assert_eq!(said(&view), "marking read to #1871");
                assert!(
                    view.wait() <= super::MARKS_TICK,
                    "looked for at the next tick"
                );
                go.send(()).expect("held");
                answered(&mut view);
                assert_eq!(unread(&view), 20);
                assert_eq!(said(&view), "1 notice marked read, to #1871");
                let you = view.snapshot.you.as_ref().expect("read as you");
                assert_eq!(you.last_read.as_ref().map(|n| n.number), Some(number(1871)));
                assert!(asked.try_recv().is_ok(), "the rest isn't read at once");
                if by_key {
                    // The next newer one is next, so `m` again reads it.
                    assert_eq!(selected(&view), Some(1878));
                }
            }
        }
    }

    /// Up to here reads the selected notice and every older one; all, every one shown.
    #[test]
    fn up_to_here_and_all_are_marked_read_by_key_and_by_click() {
        for size in SIZES {
            for by_key in [true, false] {
                let mut view = inbox(size, Ok);
                let left = view.snapshot.you.as_ref().map(|you| match &you.inbox {
                    crate::snapshot::Answer::Answered(page) => page
                        .notices
                        .iter()
                        .filter(|n| n.number > number(1990))
                        .count(),
                    other => panic!("{other:?}"),
                });
                if by_key {
                    for _ in 0..4 {
                        press(&mut view, 'j');
                    }
                    assert_eq!(
                        selected(&view),
                        Some(1976),
                        "the check, at its first change"
                    );
                    press(&mut view, 'm');
                } else {
                    click(&mut view, &Target::ReadThrough(number(1990)));
                }
                answered(&mut view);
                assert_eq!(Some(unread(&view)), left);
                assert_eq!(view.inbox.drawn.items.len(), 3);
                if by_key {
                    press(&mut view, 'M');
                    press(&mut view, 'y');
                } else {
                    click(&mut view, &Target::Key('M'));
                    click(&mut view, &Target::Key('y'));
                }
                answered(&mut view);
                assert_eq!(unread(&view), 0);
                assert_eq!(said(&view), "3 notices marked read, to #2011");
                assert_eq!(selected(&view), None);
                // There is nothing left to mark or to open.
                for key in ['m', 'M', 'n', 'j', '\r'] {
                    assert_eq!(view.key(key), Step::Stay, "{key:?}");
                }
            }
        }
    }

    /// The screen's last rows as drawn, joined.
    fn foot(view: &View) -> String {
        let cells = view.shown.as_ref().expect("a frame");
        let rows = cells.area.height.saturating_sub(4)..cells.area.height;
        let text: String = rows
            .flat_map(|y| (0..cells.area.width).map(move |x| (x, y)))
            .map(|at| cells[at].symbol())
            .collect();
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// The panes the question is asked on: wide, narrow, and one it is wrapped on.
    const ASKED: [(u16, u16); 3] = [(171, 57), (54, 57), (20, 40)];
    const QUESTION: &str = "Mark 21 notices read?";

    /// All are marked read only once the question is answered with a yes, by `y`, Enter or a
    /// click, however it was asked; nothing is asked of the server before.
    #[test]
    fn all_are_marked_read_only_after_a_yes_by_key_or_by_click() {
        for size in ASKED {
            for (ask_by_key, yes) in [(true, 'y'), (true, '\r'), (false, 'y'), (false, '↵')] {
                let mut view = inbox(size, Ok);
                let before = view.snapshot.clone();
                if ask_by_key || size.0 < 30 {
                    press(&mut view, 'M');
                } else {
                    click(&mut view, &Target::Key('M'));
                }
                assert!(foot(&view).contains(QUESTION), "{size:?}: {}", foot(&view));
                assert!(!view.inbox.marks.waiting(), "{size:?}: asked before a yes");
                assert_eq!(view.snapshot, before);
                // Enter is named only where there is room; it answers everywhere.
                let named = view.hot.iter().any(|(_, t)| *t == Target::Key(yes));
                assert!(named || yes != 'y', "{size:?}");
                if ask_by_key || !named {
                    press(&mut view, yes);
                } else {
                    click(&mut view, &Target::Key(yes));
                }
                assert!(view.inbox.marks.waiting(), "{size:?}, {yes:?}");
                assert!(!foot(&view).contains(QUESTION), "{size:?}, {yes:?}");
                answered(&mut view);
                assert_eq!(unread(&view), 0, "{size:?}, {yes:?}");
                assert_eq!(said(&view), "21 notices marked read, to #2011");
            }
        }
    }

    /// A no, by `n`, Escape or a click on either, marks nothing and gives the keys back.
    #[test]
    fn a_no_by_key_or_by_click_marks_nothing() {
        for size in ASKED {
            for (by_key, no) in [
                (true, Target::Key('n')),
                (true, Target::Back),
                (false, Target::Key('n')),
                (false, Target::Back),
            ] {
                let mut view = inbox(size, |n| panic!("marked #{n}"));
                let (keys, before) = (foot(&view), view.snapshot.clone());
                let options = view.inbox.options.clone();
                press(&mut view, 'M');
                assert!(foot(&view).contains(QUESTION), "{size:?}: {}", foot(&view));
                let named = view.hot.iter().any(|(_, t)| *t == no);
                assert!(named || no == Target::Back, "{size:?}");
                match (&no, by_key || !named) {
                    (Target::Key(k), true) => {
                        press(&mut view, *k);
                    }
                    (_, true) => {
                        view.input(super::Input::Escape).expect("handled");
                        view.compose().expect("a frame");
                    }
                    _ => {
                        click(&mut view, &no);
                    }
                }
                assert!(!view.inbox.marks.waiting(), "{size:?}, {no:?}");
                assert_eq!(foot(&view), keys, "{size:?}, {no:?}");
                assert_eq!((&view.snapshot, view.screen), (&before, Screen::Inbox));
                assert_eq!(view.inbox.options, options);
            }
        }
    }

    /// While it is asked nothing else acts, by key or by click, but scrolling: a second `M`
    /// or a click on a notice is not an answer. `q` still quits, and marks nothing.
    #[test]
    fn nothing_but_an_answer_acts_while_it_is_asked() {
        for size in ASKED {
            let mut view = inbox(size, |n| panic!("marked #{n}"));
            let stale = view.hot.clone();
            view.key('M');
            // Before the question is drawn, the regions are still the last frame's.
            for (area, target) in &stale {
                if !matches!(target, Target::Wheel(_) | Target::Key('q')) {
                    let step = view.mouse(0, area.x + 1, area.y + 1, true);
                    assert_eq!(step, Step::Stay, "{size:?}: {target:?}");
                }
            }
            view.compose().expect("a frame");
            for key in ['M', 'm', 'e', 't', 'r', '1', '5', ' '] {
                assert_eq!(press(&mut view, key), Step::Stay, "{size:?}: {key:?}");
            }
            for (_, target) in &view.hot {
                let answer = matches!(target, Target::Key('y' | 'n' | '↵') | Target::Back);
                let scroll = matches!(target, Target::Wheel(_));
                assert!(answer || scroll, "{size:?}: {target:?} answers a click");
            }
            press(&mut view, 'j');
            assert!(foot(&view).contains(QUESTION), "{size:?}: {}", foot(&view));
            let quit = view.input(super::Input::Key('q')).expect("handled");
            assert_eq!(quit, Step::Quit);
            assert!(!view.inbox.marks.waiting());
        }
    }

    /// A click answers only the question in the frame it hit: of inputs that arrive together,
    /// one on the key row's old `↵ open` after `M` is no yes, and a second one on an answer
    /// does nothing.
    #[test]
    fn a_click_answers_only_a_question_it_could_see() {
        for size in SIZES {
            let at = |view: &View, target: &Target| {
                let hot = view.hot.iter().rev().find(|(_, t)| t == target);
                let (area, _) = hot.unwrap_or_else(|| panic!("{size:?}: no {target:?}"));
                (area.x + 1, area.y + 1)
            };
            let mut view = inbox(size, Ok);
            for old in ['↵', 'n'] {
                let (x, y) = at(&view, &Target::Key(old));
                assert_eq!(view.key('M'), Step::Redraw);
                assert_eq!(view.mouse(0, x, y, true), Step::Stay, "{size:?}: {old:?}");
                assert!(!view.inbox.marks.waiting(), "{size:?}: {old:?} was a yes");
                view.compose().expect("a frame");
                assert!(foot(&view).contains(QUESTION), "{size:?}: {old:?} was a no");
                // Its answers, now drawn, count once.
                let (x, y) = at(&view, &Target::Key('n'));
                let options = view.inbox.options.clone();
                assert_eq!(view.mouse(0, x, y, true), Step::Redraw, "{size:?}");
                assert_eq!(view.mouse(0, x, y, true), Step::Stay, "{size:?}");
                assert_eq!(view.inbox.options.selected, options.selected, "{size:?}");
                assert_eq!(view.inbox.options.asks, None, "{size:?}");
                view.compose().expect("a frame");
            }
            press(&mut view, 'M');
            click(&mut view, &Target::Key('y'));
            answered(&mut view);
            assert_eq!(unread(&view), 0, "{size:?}");
        }
    }

    /// Two clicks mean the same whatever is asked, so one on the last frame's regions, before
    /// the question is drawn, still acts: `q` quits, and a count of hidden rows scrolls.
    #[test]
    fn a_click_on_q_or_on_a_count_acts_before_the_question_is_drawn() {
        for size in [(171, 24), (54, 24)] {
            let mut view = inbox(size, |n| panic!("marked #{n}"));
            let at = |view: &View, target: &Target| {
                let hot = view.hot.iter().rev().find(|(_, t)| t == target);
                let (area, _) = hot.unwrap_or_else(|| panic!("{size:?}: no {target:?}"));
                (area.x + 1, area.y + 1)
            };
            let count = at(&view, &Target::Wheel(1));
            let quit = at(&view, &Target::Key('q'));
            assert_eq!(view.key('M'), Step::Redraw);
            assert_ne!(view.inbox.asked, view.inbox.options.asks, "drawn already");
            let from = view.inbox.options.from;
            assert_eq!(view.mouse(0, count.0, count.1, true), Step::Redraw);
            assert!(view.inbox.options.from > from, "{size:?}: nothing scrolled");
            assert!(view.inbox.options.asks.is_some(), "{size:?}: answered");
            assert_eq!(view.mouse(0, quit.0, quit.1, true), Step::Quit);
            assert!(!view.inbox.marks.waiting(), "{size:?}: marked");
        }
    }

    /// A key, unlike a click, is aimed at nothing on the screen: a yes typed right after `M`,
    /// before the question is drawn, is a yes.
    #[test]
    fn a_yes_typed_right_after_m_counts() {
        for yes in ['y', '\r'] {
            let mut view = inbox(SIZES[0], Ok);
            assert_eq!(view.key('M'), Step::Redraw);
            assert_eq!(view.key(yes), Step::Redraw);
            assert!(view.inbox.marks.waiting(), "{yes:?}");
            answered(&mut view);
            assert_eq!(unread(&view), 0, "{yes:?}");
        }
    }

    /// The overview of a world where 30 tasks have a question for you, on a pane of `size`.
    fn asked((cols, rows): (u16, u16)) -> View {
        let world = include_str!("../../tests/fixtures/procedures.json");
        let mut world: serde_json::Value = serde_json::from_str(world).expect("the fixture");
        let tasks = world["tasks"].as_array_mut().expect("tasks");
        for t in tasks.iter_mut().take(30) {
            t["decisions"] = serde_json::json!([{
                "n": 1, "question": "Which?", "options": [], "to": "person",
                "by": "mac:w-1", "at": "2026-12-08T17:30:00Z",
            }]);
        }
        let mut view = still(None, None);
        view.snapshot = serde_json::from_value(world).expect("a snapshot");
        (view.size.cols, view.size.rows) = (cols, rows);
        view.compose().expect("a frame");
        view
    }

    /// `+N more need you` leads to all of them, by its key and by a click, in either form: it
    /// scrolls by key and by wheel, opens each task and goes back.
    #[test]
    fn the_count_of_what_needs_you_opens_the_whole_queue() {
        let top = |view: &View| view.details.last().map(|(focus, _)| focus.clone());
        for size in [(171, 57), (120, 40), (54, 57)] {
            for by_key in [true, false] {
                let mut view = asked(size);
                let step = if by_key {
                    press(&mut view, 'e')
                } else {
                    click(&mut view, &Target::Key('e'))
                };
                assert_eq!(step, Step::Redraw, "{size:?}");
                assert_eq!((top(&view), view.on()), (Some(Focus::NeedsYou), On::Queue));
                let at = |view: &View| view.details.last().map(|(_, scroll)| *scroll);
                let mut met = std::collections::BTreeSet::new();
                loop {
                    let tasks = view.hot.iter().filter_map(|(_, t)| match t {
                        Target::Task(id) => Some(id.clone()),
                        _ => None,
                    });
                    met.extend(tasks);
                    let before = at(&view);
                    press(&mut view, 'j');
                    if at(&view) == before {
                        break;
                    }
                }
                let all = view.snapshot.tasks.iter();
                let all = all.filter(|t| crate::runs::needs_you(t)).count();
                assert_eq!(met.len(), all, "{size:?}");
                let last = met.last().expect("a task").clone();
                let of = Target::Task(last.clone());
                while !view.hot.iter().any(|(_, t)| *t == of) {
                    let before = at(&view);
                    view.mouse(64, 5, 5, true);
                    view.compose().expect("a frame");
                    assert!(at(&view) < before, "the wheel goes back up");
                }
                click(&mut view, &Target::Task(last.clone()));
                assert_eq!(top(&view), Some(Focus::Task(last)));
                click(&mut view, &Target::Back);
                assert_eq!(top(&view), Some(Focus::NeedsYou));
                click(&mut view, &Target::Back);
                assert_eq!((top(&view), view.screen), (None, Screen::Overview));
            }
        }
    }

    /// A long queue goes by pages and to its ends: by letter, by the keys named for it, and by a
    /// click on either half of their labels. Elsewhere those keys do nothing.
    #[test]
    fn a_long_queue_goes_by_pages_and_to_its_ends() {
        use super::Input;
        let at = |view: &View| view.details.last().map_or(0, |(_, scroll)| *scroll);
        for size in [(171, 57), (54, 24)] {
            let mut view = asked(size);
            assert_eq!(view.input(Input::End).expect("handled"), Step::Stay);
            press(&mut view, 'e');
            for way in 0..3 {
                let mut go = |letter: char, named: Input| {
                    match way {
                        0 => press(&mut view, letter),
                        1 => click(&mut view, &Target::Key(letter)),
                        _ => {
                            let step = view.input(named).expect("handled");
                            view.compose().expect("a frame");
                            step
                        }
                    };
                    at(&view)
                };
                let page = go('f', Input::PageDown);
                // What was last in sight still is.
                assert!(page > 9 && page < size.1 - 4, "{size:?}: {page}");
                assert_eq!(go('f', Input::PageDown), 2 * page, "{size:?}, {way}");
                assert_eq!(go('b', Input::PageUp), page, "{size:?}, {way}");
                let last = go('G', Input::End);
                assert!(last > 2 * page, "{size:?}, {way}");
                assert_eq!(go('f', Input::PageDown), last, "{size:?}, {way}");
                assert_eq!(go('g', Input::Home), 0, "{size:?}, {way}");
            }
        }
    }

    /// The keys that page a long queue are there for a click however narrow the pane, down to
    /// where they can't all fit.
    #[test]
    fn a_long_queue_has_its_keys_for_a_click_on_a_narrow_pane() {
        for cols in 25..=60 {
            let mut view = asked((cols, 24));
            press(&mut view, 'e');
            for key in ['f', 'b', 'G', 'g', 'q'] {
                let there = view.hot.iter().any(|(_, t)| *t == Target::Key(key));
                assert!(there, "{key} at {cols} columns");
            }
        }
    }

    /// Keys read in one turn act as they do one at a time: a page up from past the end is one.
    #[test]
    fn a_page_back_from_the_end_counts_before_a_frame() {
        let at = |view: &View| view.details.last().map_or(0, |(_, scroll)| *scroll);
        for keys in ["Gb", "Gfb", "Gffk"] {
            let mut view = asked((171, 30));
            press(&mut view, 'e');
            for k in keys.chars() {
                press(&mut view, k);
            }
            let one_at_a_time = at(&view);
            press(&mut view, 'g');
            for k in keys.chars() {
                let _ = view.key(k);
            }
            view.compose().expect("a frame");
            assert_eq!(at(&view), one_at_a_time, "{keys}");
        }
    }

    /// The queue asks the server for nothing the poll doesn't have, and there is none to open
    /// when nothing needs you.
    #[test]
    fn the_whole_queue_reads_nothing_and_opens_only_when_something_needs_you() {
        let mut view = asked((171, 57));
        let (ask, asked) = std::sync::mpsc::channel();
        view.focus_ask = Some(ask);
        press(&mut view, 'e');
        press(&mut view, 'r');
        assert!(asked.try_recv().is_err(), "nothing more is read");
        let mut calm = still(None, None);
        assert_eq!((calm.key('e'), calm.on()), (Step::Stay, On::Overview));
    }

    /// Whatever is on the screen, each key it shows does something there: the key rows are
    /// built from the table the keys act by, and so must be every other mention of one.
    #[test]
    fn every_key_on_the_screen_does_something_there() {
        let task = || Focus::Task("mus-88".parse().expect("an id"));
        let agent = || Focus::Agent("mac:r4-notifier".parse().expect("an agent"));
        for size in [(171, 57), (171, 24), (120, 40), (54, 57), (54, 20)] {
            let mut view = inbox(size, Ok);
            let check = |view: &mut View| {
                view.compose().expect("a frame");
                let on = view.on();
                for (_, target) in &view.hot {
                    if let Target::Key(k) = target {
                        assert!(keys::does(on, *k).is_some(), "{on:?} at {size:?}: {k:?}");
                    }
                }
            };
            for tab in ['1', '2', '3', '4', '5', '6', '7'] {
                for text in [false, true] {
                    view.key(tab);
                    view.text_form = text;
                    check(&mut view);
                    for focus in [task(), agent(), Focus::NeedsYou] {
                        view.open(focus);
                        check(&mut view);
                    }
                    view.open(task());
                    view.key('b');
                    assert_eq!(view.on(), On::Brief);
                    check(&mut view);
                }
            }
            view.key('5');
            view.key('M');
            assert_eq!(view.on(), On::Question);
            check(&mut view);
        }
    }

    /// The graph's reader carries the turn from one ask to the next, though a pass whose
    /// reads all fail leaves nothing else behind.
    #[test]
    fn the_graph_reader_asks_next_for_what_a_pass_did_not_reach() {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::net::{Ipv4Addr, TcpListener};
        use std::os::unix::fs::PermissionsExt as _;

        use muster::client::{Client, Policy};
        use muster::config::{Environment, Settings};
        use muster_api::TaskView;
        use muster_core::ExitCode;

        // Every read is answered as one the store had no time for.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a port");
        let url = format!("http://{}", listener.local_addr().expect("an address"));
        let (seen, asked) = mpsc::channel();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().expect("a stream"));
                let (mut first, mut header) = (String::new(), String::new());
                reader.read_line(&mut first).expect("a request");
                while reader.read_line(&mut header).expect("a header") > 2 {
                    header.clear();
                }
                let target = first.split_whitespace().nth(1).unwrap_or_default();
                let path = target.split('?').next().unwrap_or_default().to_owned();
                // The test may be over.
                let _ = seen.send(path);
                let problem =
                    muster_api::Problem::new(ExitCode::Unreachable, "no time").expect("a problem");
                let body = serde_json::to_string(&problem).expect("JSON");
                let _ = write!(
                    stream,
                    "HTTP/1.1 503 X\r\nConnection: close\r\n\
                     Content-Type: application/problem+json\r\nContent-Length: {}\r\n\
                     Muster-API-Version: 1\r\nMuster-Min-CLI-Version: 0.1.0\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let dir = tempfile::tempdir().expect("a temporary directory");
        let conf = dir.path().join("muster");
        std::fs::create_dir(&conf).expect("made");
        let config = format!("server = \"{url}\"\nmachine = \"mac\"\n");
        std::fs::write(conf.join("config.toml"), config).expect("written");
        let token = conf.join("token");
        std::fs::write(&token, "stub-token\n").expect("written");
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).expect("set");
        let settings = Settings::load(&Environment {
            xdg_config_home: Some(dir.path().to_owned()),
            ..Environment::default()
        })
        .expect("settings");
        let agent = "mac:muster-ui".parse().expect("an agent");
        // Limits that only end a hang: a stalled runner isn't a server that gives no answer.
        let policy = Policy {
            attempt: Duration::from_secs(50),
            connect: Duration::from_secs(20),
            deadline: Duration::from_secs(50),
            unreachable: Duration::from_secs(50),
            ..Policy::default()
        };
        let client = Client::with_policy(settings.server, settings.token, agent, None, policy);
        // Each look at the clock is 3 s on, so a failed read takes 3 s and two end a pass.
        let mut at = Instant::now();
        let (ask, read) = super::spawn_graph(client, move || {
            at += Duration::from_secs(3);
            at
        });
        let tasks: Vec<TaskView> = ["api", "app", "cli", "doc", "web"]
            .iter()
            .map(|project| {
                let at = "2026-12-08T17:42:08Z";
                serde_json::from_value(serde_json::json!({
                    "schema": "muster.task/1", "id": format!("{project}-1"), "title": "a task",
                    "body": "", "kind": "task", "priority": 2, "status": "open", "labels": [],
                    "acceptance": [], "files": [], "claim_epoch": 0, "rev": 1,
                    "created_at": at, "updated_at": at,
                }))
                .expect("a task")
            })
            .collect();
        for want in [["api", "app"], ["cli", "doc"], ["web", "api"]] {
            ask.send((tasks.clone(), Vec::new(), 2, Vec::new()))
                .expect("the reader");
            read.recv_timeout(Duration::from_secs(60)).expect("a pass");
            let mut paths: Vec<String> = asked.try_iter().collect();
            paths.dedup();
            let want = want.map(|project| format!("/v1/projects/{project}/graph"));
            assert_eq!(paths, want);
        }
    }

    /// `--every` reaches the view: what its readers start with follows it.
    #[test]
    fn the_readers_of_a_slow_poll_vouch_for_longer() {
        use muster::client::Client;
        use muster::config::{Environment, Settings};
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("a temporary directory");
        let conf = dir.path().join("muster");
        std::fs::create_dir(&conf).expect("made");
        let config = "server = \"http://127.0.0.1:1\"\nmachine = \"mac\"\n";
        std::fs::write(conf.join("config.toml"), config).expect("written");
        let token = conf.join("token");
        std::fs::write(&token, "stub-token\n").expect("written");
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).expect("set");
        let settings = Settings::load(&Environment {
            xdg_config_home: Some(dir.path().to_owned()),
            ..Environment::default()
        })
        .expect("settings");
        let client = || {
            let agent = "mac:muster-ui".parse().expect("an agent");
            let (server, token) = (settings.server.clone(), settings.token.clone());
            Box::new(Client::new(server, token, agent, None))
        };
        for (every, after) in [(10, 30), (30, 90)] {
            let source = super::Source::Server {
                client: client(),
                you: client(),
                every: Duration::from_secs(every),
                focus: client(),
                graph: client(),
                roadmaps: client(),
                act: client(),
                outside: Some(client()),
            };
            let readers = super::readers(source, jiff::Timestamp::UNIX_EPOCH);
            assert_eq!(readers.stale_after, jiff::SignedDuration::from_secs(after));
        }
    }

    /// How old an answer the view vouches for follows how often it polls.
    #[test]
    fn a_view_that_polls_slowly_vouches_for_longer() {
        let mut view = inbox(SIZES[0], Ok);
        let old = jiff::SignedDuration::from_secs(80);
        view.snapshot.answered_at = Some(view.snapshot.taken_at - old);
        for (every, vouches) in [(1, false), (10, false), (27, true), (60, true)] {
            let every = jiff::SignedDuration::from_secs(every);
            view.stale_after = crate::model::stale_after(every);
            for tab in ['1', '5'] {
                press(&mut view, tab);
                let cells = view.shown.as_ref().expect("a frame");
                let top: String = (0..cells.area.width)
                    .map(|x| cells[(x, 0)].symbol())
                    .collect();
                assert_eq!(!top.contains("can't vouch"), vouches, "{every}: {top}");
            }
        }
    }

    /// The question is of the notices listed when it was asked: one that comes meanwhile
    /// isn't marked with them, and once they are read elsewhere there is nothing to ask.
    #[test]
    fn the_question_keeps_to_the_notices_it_was_asked_of() {
        let mut view = inbox(SIZES[0], Ok);
        press(&mut view, 'M');
        let you = view.snapshot.you.as_mut().expect("read as you");
        let crate::snapshot::Answer::Answered(page) = &mut you.inbox else {
            panic!("the inbox was read");
        };
        let mut newer = page.notices.last().expect("a notice").clone();
        newer.number = number(2012);
        page.notices.push(newer);
        view.compose().expect("a frame");
        assert_eq!(unread(&view), 22);
        assert!(foot(&view).contains(QUESTION), "{}", foot(&view));
        press(&mut view, 'y');
        answered(&mut view);
        assert_eq!(unread(&view), 1);
        assert_eq!(said(&view), "21 notices marked read, to #2011");
        // Asked of that one, in the singular; then another session reads it.
        view.note = None;
        press(&mut view, 'M');
        assert!(
            foot(&view).contains("Mark 1 notice read?"),
            "{}",
            foot(&view)
        );
        let you = view.snapshot.you.as_mut().expect("read as you");
        you.read_to(number(2012));
        view.compose().expect("a frame");
        assert_eq!(view.inbox.options.asks, None);
        assert_eq!(view.key('y'), Step::Stay);
    }

    /// `n` right after a mark stays on the notice the mark moved the selection to, the oldest
    /// unread, whether or not the server has answered: `n m n m` marks one at a time.
    #[test]
    fn n_and_m_mark_one_notice_at_a_time() {
        for size in SIZES {
            for waits in [true, false] {
                let mut view = inbox(size, Ok);
                for (left, oldest) in [(20, 1871), (19, 1878), (18, 1885)] {
                    press(&mut view, 'n');
                    assert_eq!(selected(&view), Some(oldest), "{size:?}, {waits}");
                    press(&mut view, 'm');
                    if waits {
                        answered(&mut view);
                        assert_eq!(unread(&view), left, "{size:?}: #{oldest}");
                    }
                }
                answered(&mut view);
                assert_eq!(unread(&view), 18, "{size:?}, {waits}");
                // Where the mark left it, `n` stays once and then goes on.
                press(&mut view, 'n');
                assert_eq!(selected(&view), Some(1892));
                press(&mut view, 'n');
                assert_eq!(selected(&view), Some(1976));
            }
        }
    }

    /// Only a notice on the pane is marked or opened. One scrolled away is no selection, and
    /// a pane with no room for one says so instead of acting on what it doesn't show.
    #[test]
    fn a_notice_that_isnt_shown_is_neither_marked_nor_opened() {
        let refuse = |n: NoticeNumber| -> Marked { panic!("marked #{n}") };
        let mut none = 0;
        for cols in [20, 54, 99] {
            for rows in 5..=14 {
                for key in ['m', '\r'] {
                    let mut view = inbox((cols, rows), Ok);
                    press(&mut view, 'n');
                    let oldest = Target::Notice(number(1871));
                    let shown = view.hot.iter().any(|(_, t)| *t == oldest);
                    press(&mut view, key);
                    let acted = view.inbox.marks.waiting() || !view.details.is_empty();
                    assert_eq!(acted, shown, "{cols}x{rows}: {key:?}");
                    if !shown {
                        none += 1;
                        assert!(said(&view).starts_with("no room to list a notice"));
                        assert_eq!(press(&mut view, 'j'), Step::Stay);
                        assert_eq!(selected(&view), None);
                    }
                    assert!(rows < 12 || shown, "{cols}x{rows}: no notice shown");
                }
            }
        }
        assert!(none > 0);
        let mut view = inbox((54, 16), refuse);
        press(&mut view, 'j');
        while view.inbox.scroll(1) {
            view.compose().expect("a frame");
        }
        for key in ['m', '\r'] {
            press(&mut view, key);
            assert!(said(&view).starts_with("select a notice first"));
        }
        assert_eq!(view.details, []);
        // Up takes the last one shown.
        press(&mut view, 'k');
        assert_eq!(selected(&view), Some(1871));
    }

    /// A click on a notice that opens nothing selects it on the screen at once.
    #[test]
    fn a_click_on_a_notice_that_opens_nothing_shows_it_selected() {
        let mut view = inbox(SIZES[0], Ok);
        let you = view.snapshot.you.as_mut().expect("read as you");
        let crate::snapshot::Answer::Answered(page) = &mut you.inbox else {
            panic!("the inbox was read");
        };
        page.notices[0].task = None;
        view.compose().expect("a frame");
        press(&mut view, 'j');
        let step = click(&mut view, &Target::Notice(number(1871)));
        assert_eq!((step, selected(&view)), (Step::Redraw, Some(1871)));
        assert_eq!(view.details, []);
    }

    /// Marking up to a row never marks a notice of a row above it, where a check's changes
    /// are among a flood's notices; and the rest of what it is on stays listed.
    #[test]
    fn a_mark_never_reaches_into_a_row_above_it() {
        let mut view = inbox(SIZES[0], Ok);
        let you = view.snapshot.you.as_mut().expect("read as you");
        let crate::snapshot::Answer::Answered(page) = &mut you.inbox else {
            panic!("the inbox was read");
        };
        // The check's three changes come at the flood's fourth, sixth and eighth notices.
        let from = page.notices.iter().position(|n| n.number == number(1892));
        let from = from.expect("the flood's first");
        let mut run: Vec<_> = page.notices.drain(from..from + 15).collect();
        let checks = run.split_off(12);
        let began = run[0].created_at;
        for (check, at) in checks.into_iter().zip([3, 5, 7]) {
            run.insert(at, check);
        }
        let numbers: Vec<_> = (0..15).map(|i| number(1892 + 7 * i)).collect();
        for (n, i) in run.iter_mut().zip(0_i64..) {
            n.number = numbers[usize::try_from(i).expect("small")];
            n.created_at = began + jiff::SignedDuration::from_secs(20 * i);
        }
        page.notices.splice(from..from, run);
        view.compose().expect("a frame");
        let check = numbers[3];
        let rows: Vec<_> = view.inbox.drawn.items[3..5]
            .iter()
            .map(|i| i.number)
            .collect();
        assert_eq!(rows, [check, numbers[0]], "the flood is under the check");
        // The flood, up to the check's first change: 3 of its 12, with the 3 rows under it.
        view.inbox.options.selected = Some(numbers[0]);
        press(&mut view, 'm');
        answered(&mut view);
        assert_eq!(
            said(&view),
            format!("6 notices marked read, to #{}", numbers[2])
        );
        assert_eq!(unread(&view), 15);
        assert!(view.inbox.drawn.items.iter().any(|i| i.kind == "chatter"));
    }

    /// A write the server refused, or never answered, is said with its words and changes
    /// nothing: not the count, the position, the selection or what is asked of the poll.
    #[test]
    fn a_failed_mark_is_said_and_changes_nothing() {
        let mut view = inbox(SIZES[0], |_| Err("the server is busy".to_owned()));
        let (ask, asked) = std::sync::mpsc::channel();
        view.read_now = Some(ask);
        press(&mut view, 'j');
        let before = (view.snapshot.clone(), view.inbox.options.clone());
        press(&mut view, 'm');
        answered(&mut view);
        assert_eq!(said(&view), "nothing marked read: the server is busy");
        let (_, until) = view.note.as_ref().expect("a note");
        assert!(*until > Instant::now() + std::time::Duration::from_secs(10));
        assert_eq!((view.snapshot.clone(), view.inbox.options.clone()), before);
        assert!(asked.try_recv().is_err());
        // A snapshot file has no server to write to.
        view.inbox.marks = Marks::default();
        press(&mut view, 'M');
        press(&mut view, 'y');
        assert!(
            said(&view).starts_with("a snapshot file"),
            "{}",
            said(&view)
        );
        assert_eq!(view.snapshot, before.0);
    }

    /// With none selected, `m` and Enter say how to select one, and mark nothing.
    #[test]
    fn nothing_is_marked_or_opened_with_none_selected() {
        let mut view = inbox(SIZES[0], |n| panic!("marked #{n}"));
        for key in ['m', '\r'] {
            view.note = None;
            assert_eq!(press(&mut view, key), Step::Redraw);
            assert!(said(&view).starts_with("select a notice first"));
        }
        assert!(!view.inbox.marks.waiting());
        assert_eq!(view.details, []);
    }

    /// A poll begun before the position moved still has the old one: it doesn't bring back
    /// what was marked read. One begun after is the server's own word.
    #[test]
    fn a_poll_that_began_before_the_mark_doesnt_undo_it() {
        let mut view = inbox(SIZES[0], Ok);
        let polls = super::Waiting::default();
        view.fresh = Some(std::sync::Arc::clone(&polls));
        let mut old = view.snapshot.clone();
        old.you.as_mut().expect("read as you").at = jiff::Timestamp::now();
        let mut new = old.clone();
        press(&mut view, 'M');
        press(&mut view, 'y');
        answered(&mut view);
        super::leave(&polls, old);
        assert!(view.take_polls());
        assert_eq!(unread(&view), 0, "the old poll's notices are back");
        // As when another of your sessions has the position elsewhere.
        new.you.as_mut().expect("read as you").at =
            jiff::Timestamp::now() + jiff::SignedDuration::from_secs(5);
        super::leave(&polls, new);
        assert!(view.take_polls());
        assert_eq!(unread(&view), 21);
    }

    /// A notice opens what it concerns, by Enter on the selected one or by a click on its
    /// row, and the way back is a key and a click too.
    #[test]
    fn a_notice_opens_its_task_its_check_or_its_group_by_key_and_by_click() {
        for size in SIZES {
            for by_key in [true, false] {
                let mut view = inbox(size, Ok);
                let open = |view: &mut View, n: u64| {
                    if by_key {
                        view.inbox.options.selected = Some(number(n));
                        press(view, '\r')
                    } else {
                        click(view, &Target::Notice(number(n)))
                    }
                };
                let back = |view: &mut View| {
                    if by_key {
                        view.input(super::Input::Escape).expect("handled");
                        view.compose().expect("a frame");
                    } else {
                        click(view, &Target::Back);
                    }
                };
                // A task's detail, over the inbox.
                assert_eq!(open(&mut view, 2004), Step::Redraw);
                let task = Focus::Task("mus-61".parse().expect("an id"));
                assert_eq!(view.details.last().map(|(f, _)| f), Some(&task));
                back(&mut view);
                assert_eq!((view.details.len(), view.screen), (0, Screen::Inbox));
                assert_eq!(selected(&view), Some(2004), "where you were");
                // Health, at the check; Escape goes back to the inbox, not the overview.
                for (n, check) in [(2011, "push failures"), (1976, "notifier cursor")] {
                    assert_eq!(open(&mut view, n), Step::Redraw);
                    assert_eq!(view.screen, Screen::Health);
                    let pointed = view.inbox.check.as_ref().map(|(name, _)| name.as_str());
                    assert_eq!(pointed, Some(check));
                    back(&mut view);
                    assert_eq!(view.screen, Screen::Inbox);
                    assert_eq!(view.inbox.check, None);
                }
                // A group's notices, each on its own; `e` folds them again.
                let folded = view.inbox.drawn.items.len();
                assert_eq!(open(&mut view, 1892), Step::Redraw);
                assert_eq!(view.inbox.drawn.items.len(), folded + 11);
                if by_key {
                    press(&mut view, 'e');
                } else {
                    click(&mut view, &Target::Key('e'));
                }
                assert_eq!(view.inbox.drawn.items.len(), folded);
                // A view's key forgets the check: Escape from health is the overview then.
                open(&mut view, 2011);
                press(&mut view, '6');
                back_to_overview(&mut view);
            }
        }
    }

    fn back_to_overview(view: &mut View) {
        assert_eq!(view.inbox.check, None);
        assert_eq!(view.back(), Step::Redraw);
        assert_eq!(view.screen, Screen::Overview);
    }

    /// On a pane too short for them all, the selection scrolls the list, the wheel over it
    /// does without moving the selection, and so does a click on the count of the rest.
    #[test]
    fn a_long_inbox_scrolls_by_key_by_wheel_and_by_click() {
        for size in [(171, 24), (54, 30)] {
            let mut view = inbox(size, Ok);
            let items = view.inbox.drawn.items.len();
            assert!(view.inbox.drawn.most > 0, "{size:?}: they all fit");
            let shows = |view: &View, n: NoticeNumber| {
                view.hot.iter().any(|(_, t)| *t == Target::Notice(n))
            };
            let all: Vec<NoticeNumber> = view.inbox.drawn.items.iter().map(|i| i.number).collect();
            for n in &all {
                assert_eq!(press(&mut view, 'j'), Step::Redraw);
                assert_eq!(view.inbox.options.selected, Some(*n));
                assert!(shows(&view, *n), "{size:?}: #{n} is selected and hidden");
            }
            assert_eq!(press(&mut view, 'j'), Step::Stay, "the last");
            for _ in 1..items {
                press(&mut view, 'k');
            }
            assert_eq!(view.inbox.options.selected, Some(all[0]));
            assert_eq!(view.inbox.options.from, 0);
            let area = view.inbox.drawn.area;
            assert_eq!(wheel(&mut view, true, area.x, area.y), Step::Redraw);
            assert!(view.inbox.options.from > 0);
            assert_eq!(view.inbox.options.selected, Some(all[0]));
            view.compose().expect("a frame");
            assert_eq!(
                wheel(&mut view, true, 0, 0),
                Step::Stay,
                "not over the list"
            );
            view.inbox.options.from = 0;
            view.compose().expect("a frame");
            let mut clicks = 0;
            while !shows(&view, all[items - 1]) {
                assert_eq!(click(&mut view, &Target::Wheel(1)), Step::Redraw);
                clicks += 1;
                assert!(clicks < 20, "{size:?}: never at the end");
            }
            while view.inbox.options.from > 0 {
                assert_eq!(click(&mut view, &Target::Wheel(-1)), Step::Redraw);
            }
        }
    }

    /// The folded lines of the Agents tab open on a click, as `e` opens them, and a click on
    /// the count of the hidden lines scrolls to them.
    #[test]
    fn the_agents_folds_and_counts_answer_a_click() {
        for (cols, rows) in [(171, 57), (54, 57)] {
            let view = agents_tab(cols, rows);
            let fold = view
                .hot
                .iter()
                .filter(|(a, t)| *t == Target::Key('e') && a.y + 1 < rows);
            assert!(fold.count() > 0, "{cols}: no folded line answers");
        }
        let mut view = agents_tab(100, 35);
        assert_eq!(click(&mut view, &Target::Wheel(1)), Step::Redraw);
        let [(left, _), (right, _)] = scrolls(&view);
        assert!(left + right > 0);
        assert_eq!(view.team.options.selected, None, "a click selects none");
    }

    /// A note that would be written over a key goes above the key row instead.
    #[test]
    fn a_note_leaves_the_keys_readable() {
        let mut view = inbox(SIZES[0], Ok);
        press(&mut view, 'M');
        press(&mut view, 'y');
        answered(&mut view);
        let shown = |view: &View, y: u16| {
            let cells = view.shown.as_ref().expect("a frame");
            (0..view.size.cols)
                .map(|x| cells[(x, y)].symbol())
                .collect::<String>()
        };
        let mut view_130 = inbox((130, 50), |_| Err("no answer from the server".to_owned()));
        press(&mut view_130, 'M');
        press(&mut view_130, 'y');
        answered(&mut view_130);
        assert!(shown(&view_130, 48).contains("nothing marked read: no answer"));
        let keys = shown(&view_130, 49);
        assert!(
            keys.contains("M  all read") && keys.contains("q  quit"),
            "{keys}"
        );
        let keys = shown(&view, 56);
        assert!(keys.contains("q  quit"), "{keys}");
    }

    #[test]
    fn a_click_on_a_strip_opens_its_agent_and_on_a_card_its_task() {
        let mut view = still(None, None);
        view.hot = vec![
            (
                ratatui_core::layout::Rect::new(0, 0, 10, 1),
                Target::Agent("mac:r4-notifier".parse().expect("an agent")),
            ),
            (
                ratatui_core::layout::Rect::new(0, 1, 10, 1),
                Target::Task("mus-61".parse().expect("an id")),
            ),
        ];
        assert_eq!(view.mouse(0, 2, 1, true), Step::Redraw);
        assert_eq!(
            view.details.last().map(|(f, _)| f.clone()),
            Some(Focus::Agent("mac:r4-notifier".parse().expect("an agent")))
        );
        assert_eq!(view.mouse(0, 2, 2, true), Step::Redraw);
        assert_eq!(
            view.details.last().map(|(f, _)| f.clone()),
            Some(Focus::Task("mus-61".parse().expect("an id")))
        );
    }
}

#[cfg(test)]
mod audit {
    use super::{draw_note, warning_note};
    use crate::canvas::{Canvas, Pixels};
    use crate::theme::{Mode, Theme};

    /// A note on a pane of any size, down to none, is drawn without a panic.
    #[test]
    fn a_note_on_any_small_pane_draws() {
        let note = warning_note("/a/very/long/path/to/ui.toml isn't TOML: broken").0;
        for cols in 0..=30 {
            for rows in 0..=6 {
                let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Dark), Pixels::TextOnly);
                draw_note(&mut canvas, &note, "@overview");
                let _ = canvas.finish();
            }
        }
    }
}
