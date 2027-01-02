//! Golden images: each screen drawn from a fixture snapshot and compared with its PNG
//! in `tests/golden/`, with a tolerance, since anti-aliasing may differ by a step
//! between CPUs (`vello_cpu` picks NEON or AVX2), and its cells' text with the `.txt`
//! beside it, exactly. The test is the goldens' one writer:
//! `MUSTER_UI_BLESS=1 cargo test -p muster-ui --test golden` rewrites them.

use std::path::{Path, PathBuf};

use jiff::tz::TimeZone;
use muster_ui::canvas::{Canvas, Pixels};
use muster_ui::focus::Focus;
use muster_ui::graphic::CellSize;
use muster_ui::model::Model;
use muster_ui::screens::{Screen, graph, inbox, roadmap};
use muster_ui::snapshot::{Answer, Snapshot};
use muster_ui::theme::{Mode, Style, Theme};
use muster_ui::{Render, render_png, render_png_with};

mod common;
#[expect(dead_code, reason = "tests/overview.rs uses the rest")]
mod worlds;

#[path = "worlds/roadmap.rs"]
mod roadmaps;

use common::{fixture, orchestrated_by, three_machines, with_more_agents};
use muster_ui as ui;
use worlds::{one, two};

/// The largest difference in one channel that counts as the same pixel.
const CHANNEL: u8 = 24;

/// The share of pixels that may differ by more than [`CHANNEL`].
const SHARE: f64 = 0.003;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests")
}

fn decode(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut buf).unwrap();
    buf.truncate(info.buffer_size());
    assert_eq!(info.color_type, png::ColorType::Rgb);
    (info.width, info.height, buf)
}

/// How many pixels of two PNGs of one size differ by more than [`CHANNEL`], and
/// their share of the image.
fn difference(got: &[u8], want: &[u8]) -> (usize, f64) {
    let (gw, gh, g) = decode(got);
    let (ww, wh, w) = decode(want);
    assert_eq!((gw, gh), (ww, wh), "sizes");
    let differ = g
        .as_chunks::<3>()
        .0
        .iter()
        .zip(w.as_chunks::<3>().0)
        .filter(|(a, b)| {
            a.iter()
                .zip(b.iter())
                .any(|(x, y)| x.abs_diff(*y) > CHANNEL)
        })
        .count();
    (
        differ,
        f64::from(u32::try_from(differ).unwrap()) / f64::from(gw * gh),
    )
}

/// The screen's cells as text, one line per row, as `render_png` lays them out. Text
/// is the same on every CPU, so it is compared exactly: the pixel tolerance would let
/// a few changed words through on a large image.
fn cells_text(snapshot: &Snapshot, r: &Render, draw: impl Fn(&Model<'_>, &mut Canvas)) -> String {
    let model = Model::new(snapshot, snapshot.taken_at, r.tz.clone());
    let pixels = if r.screen.is_text() || r.cols < 60 {
        Pixels::TextOnly
    } else {
        Pixels::Drawn
    };
    let theme = Theme::new(r.mode).styled(r.style);
    let mut canvas = Canvas::new(r.cols, r.rows, theme, pixels);
    draw(&model, &mut canvas);
    let frame = canvas.finish();
    let mut out = String::new();
    for y in 0..frame.cells.area.height {
        let line: String = (0..frame.cells.area.width)
            .map(|x| frame.cells[(x, y)].symbol())
            .collect();
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn check(name: &str, fixture_name: &str, screen: Screen, size: (u16, u16), mode: Mode) {
    check_render(name, fixture_name, &render(screen, size, mode));
}

fn render(screen: Screen, size: (u16, u16), mode: Mode) -> Render {
    let cell = CellSize::RETINA;
    Render {
        screen,
        cols: size.0 / cell.width,
        rows: size.1 / cell.height,
        cell,
        mode,
        style: Style::Vivid,
        tz: TimeZone::UTC,
        task: None,
        focus: None,
    }
}

fn check_render(name: &str, fixture_name: &str, r: &Render) {
    check_snapshot(name, &fixture(fixture_name), r);
}

fn check_snapshot(name: &str, snapshot: &Snapshot, r: &Render) {
    check_drawn(name, snapshot, r, |model, canvas| {
        muster_ui::draw(r, model, canvas);
    });
}

fn check_drawn(
    name: &str,
    snapshot: &Snapshot,
    r: &Render,
    draw: impl Fn(&Model<'_>, &mut Canvas),
) {
    let got = render_png_with(snapshot, r, &draw).unwrap();
    let text = cells_text(snapshot, r, &draw);
    let path = root().join("golden").join(format!("{name}.png"));
    let text_path = path.with_extension("txt");
    if std::env::var_os("MUSTER_UI_BLESS").is_some() {
        std::fs::write(&path, &got).unwrap();
        std::fs::write(&text_path, &text).unwrap();
        return;
    }
    let want_text = std::fs::read_to_string(&text_path)
        .unwrap_or_else(|e| panic!("{}: {e}; MUSTER_UI_BLESS=1 writes it", text_path.display()));
    assert!(
        text == want_text,
        "{name}: the screen's text differs from {}",
        text_path.display()
    );
    let want = std::fs::read(&path)
        .unwrap_or_else(|e| panic!("{}: {e}; MUSTER_UI_BLESS=1 writes it", path.display()));
    let (differ, share) = difference(&got, &want);
    if share > SHARE {
        let out = std::env::temp_dir().join(format!("muster-ui-{name}-got.png"));
        std::fs::write(&out, &got).unwrap();
        panic!(
            "{name}: {differ} pixels ({:.3}%) differ from {}; this run's image is {}",
            share * 100.0,
            path.display(),
            Path::new(&out).display()
        );
    }
}

#[test]
fn overview_needs_you_wide_light() {
    check(
        "overview-needs-you-2400x1600-light",
        "needs-you",
        Screen::Overview,
        (2400, 1600),
        Mode::Light,
    );
}

#[test]
fn overview_all_clear_two_columns_dark() {
    check(
        "overview-all-clear-1820x1400-dark",
        "all-clear",
        Screen::Overview,
        (1820, 1400),
        Mode::Dark,
    );
}

/// Sixteen agents and three machines in two columns at 1820×1400: the list shows what
/// fits and counts the rest, and the machines and vitals are on the screen.
#[test]
fn overview_long_list_dark() {
    check_snapshot(
        "overview-long-list-1820x1400-dark",
        &with_more_agents(&three_machines("needs-you"), 9),
        &render(Screen::Overview, (1820, 1400), Mode::Dark),
    );
}

/// The same at 2000×1600, with nothing on the human: the calm strips.
#[test]
fn overview_long_list_light() {
    check_snapshot(
        "overview-long-list-2000x1600-light",
        &with_more_agents(&three_machines("all-clear"), 9),
        &render(Screen::Overview, (2000, 1600), Mode::Light),
    );
}

#[test]
fn health_wide_light() {
    check(
        "health-2400x1600-light",
        "needs-you",
        Screen::Health,
        (2400, 1600),
        Mode::Light,
    );
}

#[test]
fn narrow_needs_you_dark() {
    check(
        "narrow-needs-you-760x1600-dark",
        "needs-you",
        Screen::Overview,
        (760, 1600),
        Mode::Dark,
    );
}

#[test]
fn the_comparison_catches_a_changed_screen() {
    // The all-clear drawn where the needs-you golden is expected: the same chrome and
    // agents, a different left column. The tolerance must not let it through.
    let cell = CellSize::RETINA;
    let r = Render {
        screen: Screen::Overview,
        cols: 2400 / cell.width,
        rows: 1600 / cell.height,
        cell,
        mode: Mode::Light,
        style: Style::Vivid,
        tz: TimeZone::UTC,
        task: None,
        focus: None,
    };
    let got = render_png(&fixture("all-clear"), &r).unwrap();
    let want = std::fs::read(root().join("golden/overview-needs-you-2400x1600-light.png")).unwrap();
    let (differ, share) = difference(&got, &want);
    assert!(share > SHARE * 10.0, "{differ} pixels ({share})");
}

/// The task view in the vivid style, the default: labels, headings, links, code and
/// paths in the syntax inks; wide characters in the table and the report.
#[test]
fn task_view_vivid_light() {
    let mut r = render(Screen::Overview, (1680, 1400), Mode::Light);
    r.task = Some("mus-88".parse().unwrap());
    check_render("task-view-1680x1400-light", "task-view", &r);
}

/// The same task in the quiet style, the gray of the first round.
#[test]
fn task_view_quiet_dark() {
    let mut r = render(Screen::Overview, (1680, 1400), Mode::Dark);
    r.task = Some("mus-88".parse().unwrap());
    r.style = Style::Quiet;
    check_render("task-view-1680x1400-dark-quiet", "task-view", &r);
}

/// No fixture passes a limit, so this one is pushed over: reads end above their 50 ms,
/// now and at the end of the history, and writes passed their 100 ms for a while. The
/// line stays inside the chart, in the tinted zone over the dashes (dark, quiet).
#[test]
fn health_over_limit_dark_quiet() {
    let mut s = fixture("needs-you");
    let n = s.samples.len();
    for (i, sample) in s.samples.iter_mut().enumerate() {
        if i * 10 >= n * 9 {
            sample.read_p95_ms = sample.read_p95_ms.map(|v| v * 6.0);
        }
        if i * 10 >= n * 3 && i * 10 < n * 4 {
            sample.write_p95_ms = sample.write_p95_ms.map(|v| v * 4.0);
        }
    }
    s.metrics = s.metrics.map(|m| slower_reads(&m));
    let mut r = render(Screen::Health, (2400, 1600), Mode::Dark);
    r.style = Style::Quiet;
    check_snapshot("health-over-limit-2400x1600-dark-quiet", &s, &r);
}

/// The metrics with half of the reads up to 75 ms counted as slower, so their p95 is
/// over 50 ms.
fn slower_reads(metrics: &str) -> String {
    let halve = |line: &str| -> Option<String> {
        let (series, count) = line.rsplit_once(' ')?;
        let read = series.starts_with("muster_request_duration_seconds_bucket{command=\"ready\"")
            || series.starts_with("muster_request_duration_seconds_bucket{command=\"show\"");
        let le: f64 = series
            .split("le=\"")
            .nth(1)?
            .split('"')
            .next()?
            .parse()
            .ok()?;
        let count: u64 = count.parse().ok()?;
        (read && le <= 0.075).then(|| format!("{series} {}", count / 2))
    };
    metrics
        .lines()
        .map(|line| halve(line).unwrap_or_else(|| line.to_owned()) + "\n")
        .collect()
}

/// A long list on panes too short for what is under it, in each form: the images cut
/// at the foot are drawn without a panic.
#[test]
fn a_long_list_renders_on_short_panes() {
    let s = with_more_agents(&three_machines("needs-you"), 20);
    for size in [(1820, 300), (1820, 640), (2400, 500), (700, 400)] {
        render_png(&s, &render(Screen::Overview, size, Mode::Dark)).unwrap();
    }
}

/// The debrief (03) after 4 h 37 m away: the sentence, the lanes, the changes ranked for
/// you and the board then and now.
#[test]
fn debrief_wide_light() {
    check(
        "debrief-2400x1600-light",
        "since-you-left",
        Screen::Debrief,
        (2400, 1600),
        Mode::Light,
    );
}

/// The debrief at 130 columns, dark.
#[test]
fn debrief_two_columns_dark() {
    check(
        "debrief-1820x1400-dark",
        "since-you-left",
        Screen::Debrief,
        (1820, 1400),
        Mode::Dark,
    );
}

/// The debrief's narrow text form (11's rules).
#[test]
fn debrief_narrow_dark() {
    check(
        "debrief-narrow-760x1600-dark",
        "since-you-left",
        Screen::Debrief,
        (760, 1600),
        Mode::Dark,
    );
}

/// The inbox and the attention model (07): the funnel, the budget, the rules, your inbox
/// with a flood grouped and a chattering check held as one.
#[test]
fn inbox_wide_light() {
    check(
        "inbox-2400x1600-light",
        "since-you-left",
        Screen::Inbox,
        (2400, 1600),
        Mode::Light,
    );
}

/// The inbox at 130 columns, dark.
#[test]
fn inbox_two_columns_dark() {
    check(
        "inbox-1820x1400-dark",
        "since-you-left",
        Screen::Inbox,
        (1820, 1400),
        Mode::Dark,
    );
}

/// The inbox's narrow text form.
#[test]
fn inbox_narrow_light() {
    check(
        "inbox-narrow-760x1600-light",
        "since-you-left",
        Screen::Inbox,
        (760, 1600),
        Mode::Light,
    );
}

/// The question before every notice listed is marked read, in place of the key row, wide and
/// narrow.
#[test]
fn inbox_asks_before_all_are_marked_read() {
    let s = fixture("since-you-left");
    for (name, size, mode) in [
        ("inbox-mark-all-1820x1400-dark", (1820, 1400), Mode::Dark),
        (
            "inbox-mark-all-narrow-760x1600-light",
            (760, 1600),
            Mode::Light,
        ),
    ] {
        let r = render(Screen::Inbox, size, mode);
        check_drawn(name, &s, &r, |model, canvas| {
            let mut options = inbox::Options {
                asks: Some(muster_core::NoticeNumber::new(2011)),
                ..inbox::Options::default()
            };
            inbox::draw_with(model, canvas, r.screen, &mut options);
        });
    }
}

/// The list of every project's roadmap (13), wide and narrow.
#[test]
fn roadmaps_listed() {
    let s = roadmaps::listed();
    for (name, size, mode) in [
        ("roadmap-list-2400x1600-dark", (2400, 1600), Mode::Dark),
        ("roadmap-list-1680x1000-light", (1680, 1000), Mode::Light),
        ("roadmap-list-narrow-760x1600-dark", (760, 1600), Mode::Dark),
    ] {
        check_snapshot(name, &s, &render(Screen::Roadmap, size, mode));
    }
}

/// `app`'s roadmap as `options` have it.
fn check_plan(name: &str, size: (u16, u16), mode: Mode, options: &roadmap::Options) {
    let options = roadmap::Options {
        open: Some("app".parse().unwrap()),
        ..options.clone()
    };
    let mut s = roadmaps::unread();
    let shown = options.shown(&s);
    roadmaps::read(&mut s, &shown);
    let r = render(Screen::Roadmap, size, mode);
    check_drawn(name, &s, &r, |model, canvas| {
        roadmap::draw_with(model, canvas, r.screen, &mut options.clone());
    });
}

/// One roadmap opened (13): its phases, gates, runs and what follows from them, at three sizes.
#[test]
fn roadmap_opened() {
    let whole = roadmap::Options::default();
    check_plan("roadmap-2400x1600-dark", (2400, 1600), Mode::Dark, &whole);
    check_plan("roadmap-2400x1600-light", (2400, 1600), Mode::Light, &whole);
    check_plan("roadmap-1820x1400-dark", (1820, 1400), Mode::Dark, &whole);
    check_plan(
        "roadmap-narrow-760x1900-light",
        (760, 1900),
        Mode::Light,
        &whole,
    );
}

/// What has changed since your last look alone, and the plan as it was under its teal frame.
#[test]
fn roadmap_changed_and_in_the_past() {
    let changed = roadmap::Options {
        alone: roadmap::Alone::Changed,
        ..roadmap::Options::default()
    };
    check_plan(
        "roadmap-changed-2400x1600-light",
        (2400, 1600),
        Mode::Light,
        &changed,
    );
    let past = roadmap::Options {
        at: Some("2026-12-17T00:00:00Z".parse().unwrap()),
        ..roadmap::Options::default()
    };
    check_plan(
        "roadmap-past-2400x1600-dark",
        (2400, 1600),
        Mode::Dark,
        &past,
    );
}

/// Plans that weren't read again, which say so: beside an open one on the narrowest pane that has a
/// left column, and in the list's narrow form.
#[test]
fn roadmap_not_read_again() {
    let old = |shown: &roadmap::Options| {
        let mut s = roadmaps::unread();
        let shown = shown.shown(&s);
        roadmaps::read(&mut s, &shown);
        let Some(Answer::Answered(read)) = &mut s.roadmaps else {
            panic!("the roadmaps are read");
        };
        for plan in &mut read.plans {
            plan.failure = Some("the store was busy".to_owned());
        }
        s
    };
    let options = roadmap::Options {
        open: Some("app".parse().unwrap()),
        ..roadmap::Options::default()
    };
    let r = render(Screen::Roadmap, (1400, 1400), Mode::Dark);
    let name = "roadmap-not-read-1400x1400-dark";
    check_drawn(name, &old(&options), &r, |model, canvas| {
        roadmap::draw_with(model, canvas, r.screen, &mut options.clone());
    });
    check_snapshot(
        "roadmap-list-not-read-narrow-760x1600-light",
        &old(&roadmap::Options::default()),
        &render(Screen::Roadmap, (760, 1600), Mode::Light),
    );
}

/// The graph of one phase, its bands in the plan's order, and that phase's runs by step.
#[test]
fn graph_of_a_phase() {
    let s = roadmaps::opened();
    for (name, laid_out, mode) in [
        (
            "graph-phase-2400x1600-dark",
            graph::LaidOut::Links,
            Mode::Dark,
        ),
        (
            "graph-phase-by-step-2400x1600-light",
            graph::LaidOut::Steps,
            Mode::Light,
        ),
    ] {
        let options = graph::Options {
            focus: Some("app-3".parse().unwrap()),
            laid_out,
            ..graph::Options::default()
        };
        let r = render(Screen::Graph, (2400, 1600), mode);
        check_drawn(name, &s, &r, |model, canvas| {
            graph::draw_with(model, canvas, r.screen, &options);
        });
    }
}

/// The new screens on panes of every size, from a snapshot with and without what they
/// read: each draws without a panic.
#[test]
fn the_debrief_and_inbox_render_on_any_pane() {
    for name in ["since-you-left", "needs-you", "all-clear", "cannot-vouch"] {
        let s = fixture(name);
        for screen in [Screen::Debrief, Screen::Inbox] {
            for size in [(1820, 300), (1400, 900), (700, 400), (300, 200)] {
                render_png(&s, &render(screen, size, Mode::Dark)).unwrap();
            }
        }
    }
}

/// A task's detail (05), wide: mus-74 closed with evidence, its lapse and revival, its
/// audit and the tasks its close unblocked.
#[test]
fn task_detail_wide_light() {
    let mut r = render(Screen::Overview, (2400, 1600), Mode::Light);
    r.focus = Some(Focus::Task("mus-74".parse().unwrap()));
    check_render("task-detail-2400x1600-light", "task-detail", &r);
}

/// The same at 130 columns, dark.
#[test]
fn task_detail_two_columns_dark() {
    let mut r = render(Screen::Overview, (1820, 1400), Mode::Dark);
    r.focus = Some(Focus::Task("mus-74".parse().unwrap()));
    check_render("task-detail-1820x1400-dark", "task-detail", &r);
}

/// A task's detail in its narrow text form.
#[test]
fn task_detail_narrow_dark() {
    let mut r = render(Screen::Overview, (760, 1600), Mode::Dark);
    r.focus = Some(Focus::Task("mus-74".parse().unwrap()));
    check_render("task-detail-narrow-760x1600-dark", "task-detail", &r);
}

/// An agent's detail (06), wide: mac:r4-notifier, its plan, heartbeat, supervision
/// against the tolerance and its kind's record.
#[test]
fn agent_detail_wide_light() {
    let mut r = render(Screen::Overview, (2400, 1600), Mode::Light);
    r.focus = Some(Focus::Agent("mac:r4-notifier".parse().unwrap()));
    check_render("agent-detail-2400x1600-light", "agent-detail", &r);
}

/// The same at 130 columns, dark.
#[test]
fn agent_detail_two_columns_dark() {
    let mut r = render(Screen::Overview, (1820, 1400), Mode::Dark);
    r.focus = Some(Focus::Agent("mac:r4-notifier".parse().unwrap()));
    check_render("agent-detail-1820x1400-dark", "agent-detail", &r);
}

/// The same with its orchestrator recorded: the bullet names it and counts from its own last
/// act, though a worker started by hand acted later.
#[test]
fn agent_detail_recorded_orchestrator_dark() {
    let mut r = render(Screen::Overview, (1820, 1400), Mode::Dark);
    r.focus = Some(Focus::Agent("mac:r4-notifier".parse().unwrap()));
    check_snapshot(
        "agent-detail-orchestrator-1820x1400-dark",
        &orchestrated_by(Some("mac:orch-ad")),
        &r,
    );
}

/// An agent's detail in its narrow text form.
#[test]
fn agent_detail_narrow_light() {
    let mut r = render(Screen::Overview, (760, 1600), Mode::Light);
    r.focus = Some(Focus::Agent("mac:r4-notifier".parse().unwrap()));
    check_render("agent-detail-narrow-760x1600-light", "agent-detail", &r);
}

/// The detail screens on panes of every size, from snapshots with and without a full
/// read, for every task and agent the fixtures hold: each draws without a panic.
#[test]
fn the_detail_screens_render_on_any_pane() {
    for name in ["task-detail", "agent-detail", "needs-you", "cannot-vouch"] {
        let s = fixture(name);
        let mut focuses: Vec<Focus> = s
            .tasks
            .iter()
            .take(400)
            .map(|t| Focus::Task(t.id.clone()))
            .collect();
        if let Some(muster_ui::snapshot::Answer::Answered(list)) = &s.agents {
            focuses.extend(list.agents.iter().map(|a| Focus::Agent(a.agent.clone())));
        }
        focuses.push(Focus::Task("zzz-1".parse().unwrap()));
        for (i, focus) in focuses.into_iter().enumerate() {
            let sizes: &[(u16, u16)] = if i % 25 == 0 {
                &[
                    (1820, 300),
                    (2400, 1600),
                    (1400, 900),
                    (700, 400),
                    (300, 200),
                    (14, 28),
                ]
            } else {
                &[(1820, 1400)]
            };
            for size in sizes {
                let mut r = render(Screen::Overview, *size, Mode::Dark);
                r.focus = Some(focus.clone());
                let model = Model::new(&s, s.taken_at, r.tz.clone());
                let mut canvas = Canvas::new(r.cols, r.rows, Theme::new(r.mode), Pixels::Drawn);
                muster_ui::draw(&r, &model, &mut canvas);
                let _ = canvas.finish();
            }
        }
    }
}

#[test]
fn graph_wide_dark() {
    check(
        "graph-2400x1600-dark",
        "graph",
        Screen::Graph,
        (2400, 1600),
        Mode::Dark,
    );
}

#[test]
fn graph_without_the_panel_light() {
    check(
        "graph-1680x1400-light",
        "graph",
        Screen::Graph,
        (1680, 1400),
        Mode::Light,
    );
}

#[test]
fn graph_narrow_light() {
    check(
        "graph-narrow-760x1600-light",
        "graph",
        Screen::Graph,
        (760, 1600),
        Mode::Light,
    );
}

/// No pane size, hop count or scroll makes the graph panic.
#[test]
fn graph_draws_at_any_size() {
    let s = fixture("graph");
    let model = Model::new(&s, s.taken_at, TimeZone::UTC);
    for (cols, rows) in [
        (0, 0),
        (1, 1),
        (20, 3),
        (100, 6),
        (101, 9),
        (149, 40),
        (150, 14),
        (171, 57),
        (400, 200),
    ] {
        for (hops, expand, from) in [(0, false, 0), (2, false, 7), (6, true, u16::MAX)] {
            let options = muster_ui::screens::graph::Options {
                hops,
                expand,
                from,
                pointed: Some("mus-88".parse().unwrap()),
                ..muster_ui::screens::graph::Options::default()
            };
            for pixels in [Pixels::Drawn, Pixels::TextOnly] {
                let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Dark), pixels);
                muster_ui::screens::graph::draw_with(&model, &mut canvas, Screen::Graph, &options);
                let frame = canvas.finish();
                for mark in &frame.marks {
                    assert_eq!(frame.cells.area.intersection(mark.area), mark.area);
                }
            }
        }
    }
}

#[test]
fn agents_wide_light() {
    check(
        "agents-2400x1600-light",
        "agents",
        Screen::Agents,
        (2400, 1600),
        Mode::Light,
    );
}

#[test]
fn agents_wide_dark() {
    check(
        "agents-2400x1600-dark",
        "agents",
        Screen::Agents,
        (2400, 1600),
        Mode::Dark,
    );
}

#[test]
fn agents_narrow_light() {
    check(
        "agents-narrow-760x1600-light",
        "agents",
        Screen::Agents,
        (760, 1600),
        Mode::Light,
    );
}

#[test]
fn agents_narrow_dark() {
    check(
        "agents-narrow-760x1600-dark",
        "agents",
        Screen::Agents,
        (760, 1600),
        Mode::Dark,
    );
}

/// `name`'s PNG of `screen` of the team's world `s`, `size` pixels.
fn team(name: &str, s: &Snapshot, screen: Screen, size: (u16, u16), mode: Mode) {
    check_snapshot(name, s, &render(screen, size, mode));
}

/// Nothing blocked on the human, so the overview shows the receipt.
fn all_clear(v: &mut serde_json::Value) {
    let t = worlds::task(v, "ops-15");
    t["status"] = "closed".into();
    t["outcome"] = "done".into();
    t["blocked"] = serde_json::Value::Null;
}

#[test]
fn overview_two_orchestrators() {
    for (mode, name) in [(Mode::Light, "light"), (Mode::Dark, "dark")] {
        team(
            &format!("overview-two-orchestrators-2400x1600-{name}"),
            &two(|_| {}),
            Screen::Overview,
            (2400, 1600),
            mode,
        );
        team(
            &format!("narrow-two-orchestrators-760x1600-{name}"),
            &two(|_| {}),
            Screen::Narrow,
            (760, 1600),
            mode,
        );
    }
}

/// The receipt: every project with active work answered for, and one that isn't.
#[test]
fn overview_two_orchestrators_receipt() {
    team(
        "overview-two-orchestrators-all-clear-2400x1600-light",
        &two(all_clear),
        Screen::Overview,
        (2400, 1600),
        Mode::Light,
    );
    let quiet = two(|v| {
        all_clear(v);
        worlds::agent(v, "build-box:orchestrator")["last_seen"] = worlds::ago(12);
    });
    team(
        "overview-two-orchestrators-quiet-2400x1600-dark",
        &quiet,
        Screen::Overview,
        (2400, 1600),
        Mode::Dark,
    );
}

#[test]
fn overview_one_orchestrator() {
    team(
        "overview-one-orchestrator-2400x1600-light",
        &one(|_| {}),
        Screen::Overview,
        (2400, 1600),
        Mode::Light,
    );
    team(
        "narrow-one-orchestrator-760x1600-dark",
        &one(|_| {}),
        Screen::Narrow,
        (760, 1600),
        Mode::Dark,
    );
}

/// The fixture `name` with its deferrals ending at dates of this year and the next, and at
/// times, drawn in New York: a date reads as set, not as the evening before (#996).
fn deferred(name: &str, ends: &[(&str, &str)]) -> Snapshot {
    let mut s = fixture(name);
    for (id, at) in ends {
        let task = s.tasks.iter_mut().find(|t| t.id.to_string() == *id);
        task.unwrap().defer_until = Some(at.parse().unwrap());
    }
    s
}

const DEFERRALS: [(&str, &str); 4] = [
    ("mus-97", "2027-06-30T00:00:00Z"),
    ("uwb-150", "2027-02-01T00:00:00Z"),
    ("mus-132", "2027-01-07T17:42:08Z"),
    ("mus-133", "2026-12-10T23:30:00Z"),
];

fn in_new_york(screen: Screen, size: (u16, u16), mode: Mode) -> Render {
    Render {
        tz: TimeZone::get("America/New_York").unwrap(),
        ..render(screen, size, mode)
    }
}

/// Shelved and Scheduled, at 171 columns and at the narrowest wide form.
#[test]
fn inbox_deferral_dates() {
    let s = deferred("graph", &DEFERRALS);
    for (name, size) in [
        ("inbox-deferrals-2400x1600-light", (2400, 1600)),
        ("inbox-deferrals-1400x1400-light", (1400, 1400)),
    ] {
        check_snapshot(name, &s, &in_new_york(Screen::Inbox, size, Mode::Light));
    }
}

/// The graph's notes: beside the id in a wide node, beside the title in a narrow one.
#[test]
fn graph_deferral_dates() {
    let s = deferred("graph", &DEFERRALS);
    for (name, size) in [
        ("graph-deferrals-2400x1600-dark", (2400, 1600)),
        ("graph-deferrals-1820x1400-dark", (1820, 1400)),
        ("graph-deferrals-narrow-760x1600-dark", (760, 1600)),
    ] {
        check_snapshot(name, &s, &in_new_york(Screen::Graph, size, Mode::Dark));
    }
}

/// The horizon's deferral items: the clock time each comes at, one set as a date too.
#[test]
fn overview_deferral_dates_on_the_horizon() {
    let mut s = deferred(
        "graph",
        &[
            ("mus-132", "2026-12-09T00:00:00Z"),
            ("mus-133", "2026-12-08T23:00:00Z"),
        ],
    );
    s.taken_at = "2026-12-08T22:00:00Z".parse().unwrap();
    s.answered_at = Some(s.taken_at);
    for (name, screen, size) in [
        (
            "overview-deferrals-2400x1600-light",
            Screen::Overview,
            (2400, 1600),
        ),
        (
            "narrow-deferrals-760x1600-light",
            Screen::Narrow,
            (760, 1600),
        ),
    ] {
        check_snapshot(name, &s, &in_new_york(screen, size, Mode::Light));
    }
}

/// Procedures (docs/procedures.md, "The UI"): the queue with what a run waits for first, the
/// orchestrator's band with a question for it, strips with their runs' ladders, and a run on
/// the horizon that sat at a step.
#[test]
fn overview_procedures() {
    for (name, size, mode) in [
        (
            "overview-procedures-2400x1600-light",
            (2400, 1600),
            Mode::Light,
        ),
        ("narrow-procedures-760x1600-dark", (760, 1600), Mode::Dark),
    ] {
        check(name, "procedures", Screen::Overview, size, mode);
    }
}

/// The graph's badges, the answer a run waits for on you, and an audit beside the task it
/// serves.
#[test]
fn graph_procedures() {
    for (name, size, mode) in [
        ("graph-procedures-2400x1600-dark", (2400, 1600), Mode::Dark),
        (
            "graph-procedures-narrow-760x1600-light",
            (760, 1600),
            Mode::Light,
        ),
    ] {
        check(name, "procedures", Screen::Graph, size, mode);
    }
}

/// The runs by step (`g`), a column a step, and their text form.
#[test]
fn graph_by_step() {
    let s = fixture("procedures");
    let options = graph::Options {
        laid_out: graph::LaidOut::Steps,
        ..graph::Options::default()
    };
    for (name, size, mode) in [
        ("graph-by-step-2400x1600-light", (2400, 1600), Mode::Light),
        ("graph-by-step-1820x1400-dark", (1820, 1400), Mode::Dark),
        (
            "graph-by-step-narrow-760x1600-light",
            (760, 1600),
            Mode::Light,
        ),
    ] {
        let r = render(Screen::Graph, size, mode);
        check_drawn(name, &s, &r, |model, canvas| {
            graph::draw_with(model, canvas, Screen::Graph, &options);
        });
    }
}

/// The runs by step with no run: what it says of itself, over the steps of the procedure
/// defined, a column each and as a list.
#[test]
fn graph_by_step_with_no_run() {
    let mut s = fixture("graph");
    let Some(Answer::Answered(read)) = &mut s.graph else {
        panic!("the fixture has its graph");
    };
    let defined = fixture("procedures").procedures;
    let pr = defined.into_iter().find(|p| p.project.as_str() == "mus");
    read.defined = Some(vec![pr.expect("mus's procedure")]);
    let options = graph::Options {
        laid_out: graph::LaidOut::Steps,
        ..graph::Options::default()
    };
    for (name, size, mode) in [
        (
            "graph-by-step-empty-2400x1600-light",
            (2400, 1600),
            Mode::Light,
        ),
        (
            "graph-by-step-empty-narrow-760x1600-dark",
            (760, 1600),
            Mode::Dark,
        ),
    ] {
        let r = render(Screen::Graph, size, mode);
        check_drawn(name, &s, &r, |model, canvas| {
            graph::draw_with(model, canvas, Screen::Graph, &options);
        });
    }
}

/// Everything that needs you, each question whole: wide, and its narrow form.
#[test]
fn needs_you_in_full() {
    for (name, size, mode) in [
        ("needs-you-in-full-2400x1600-dark", (2400, 1600), Mode::Dark),
        (
            "needs-you-in-full-narrow-760x1600-light",
            (760, 1600),
            Mode::Light,
        ),
    ] {
        let mut r = render(Screen::Overview, size, mode);
        r.focus = Some(Focus::NeedsYou);
        check_render(name, "procedures", &r);
    }
}

/// A task's ladder from its run: in its second audit, and one whose merge broke the run.
#[test]
fn task_detail_procedures() {
    for (name, task, size, mode) in [
        (
            "task-run-2400x1600-dark",
            "mus-91",
            (2400, 1600),
            Mode::Dark,
        ),
        (
            "task-run-narrow-760x1600-light",
            "mus-91",
            (760, 1600),
            Mode::Light,
        ),
        (
            "task-run-breached-1820x1400-light",
            "uwb-148",
            (1820, 1400),
            Mode::Light,
        ),
    ] {
        let mut r = render(Screen::Overview, size, mode);
        r.focus = Some(Focus::Task(task.parse().unwrap()));
        check_render(name, "procedures", &r);
    }
}
