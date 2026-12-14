//! What a poll or a full read didn't read is never stated as absent or missing (GitHub
//! #516 and #525): the screens say it wasn't read.

use jiff::Timestamp;
use jiff::tz::TimeZone;
use muster_ui::Render;
use muster_ui::canvas::{Canvas, Frame, Pixels};
use muster_ui::focus::Focus;
use muster_ui::graphic::{CellSize, Graphic, Rung};
use muster_ui::model::{Attention, Model};
use muster_ui::provenance::Provenance;
use muster_ui::screens::{self, Screen};
use muster_ui::snapshot::Snapshot;
use muster_ui::theme::{Ink, Mode, Style, Theme};
use serde_json::{Value, json};

/// The fixture `name` with `edit` applied to its JSON.
fn fixture_with(name: &str, edit: impl FnOnce(&mut Value)) -> Snapshot {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{name}.json"));
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    edit(&mut v);
    serde_json::from_value(v).unwrap()
}

/// As a busy poll leaves `tasks`: never read, or (with a time) kept from an earlier poll.
fn busy(v: &mut Value, tasks: &[(&str, Option<&str>)]) {
    let notes: serde_json::Map<String, Value> = tasks
        .iter()
        .map(|(t, at)| ((*t).to_owned(), json!(at)))
        .collect();
    v["busy_notes"] = Value::Object(notes);
    let never: Vec<&str> = tasks
        .iter()
        .filter(|(_, at)| at.is_none())
        .map(|(t, _)| *t)
        .collect();
    v["details"]
        .as_array_mut()
        .unwrap()
        .retain(|d| !never.contains(&d["task"]["id"].as_str().unwrap()));
}

fn lines(frame: &Frame) -> String {
    let area = frame.cells.area;
    (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| frame.cells[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `screen`, `cols` wide, as a live view that has read every note it was given.
fn screen(s: &Snapshot, screen: Screen, cols: u16, read: Option<Timestamp>) -> Frame {
    let mut model = Model::new(s, s.taken_at, TimeZone::UTC);
    model.mark_unread(|_| read);
    let mut canvas = Canvas::new(cols, 80, Theme::new(Mode::Light), Pixels::TextOnly);
    screens::draw(screen, &model, &mut canvas);
    canvas.finish()
}

/// The overview.
fn overview(s: &Snapshot, cols: u16, read: Option<Timestamp>) -> Frame {
    screen(s, Screen::Overview, cols, read)
}

/// A detail screen, `cols` wide, without graphics.
fn detail(s: &Snapshot, focus: Focus, cols: u16) -> Frame {
    detail_as(s, focus, cols, Pixels::TextOnly)
}

/// The same with its graphics kept apart, as a pane that draws them has it.
fn drawn(s: &Snapshot, focus: Focus, cols: u16) -> Frame {
    detail_as(s, focus, cols, Pixels::Drawn)
}

fn detail_as(s: &Snapshot, focus: Focus, cols: u16, pixels: Pixels) -> Frame {
    let render = Render {
        screen: Screen::Overview,
        cols,
        rows: 200,
        cell: CellSize::RETINA,
        mode: Mode::Light,
        style: Style::Vivid,
        tz: TimeZone::UTC,
        task: None,
        focus: Some(focus),
    };
    let model = Model::new(s, s.taken_at, render.tz.clone());
    let mut canvas = Canvas::new(render.cols, render.rows, Theme::new(render.mode), pixels);
    muster_ui::draw(&render, &model, &mut canvas);
    canvas.finish()
}

fn task_focus(id: &str) -> Focus {
    Focus::Task(id.parse().unwrap())
}

fn agent_focus(name: &str) -> Focus {
    Focus::Agent(name.parse().unwrap())
}

/// The page with every run of blanks as one, so words wrapped onto two lines still match.
fn flat(page: &str) -> String {
    page.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Who waits on a task whose links were never read is unknown, not nobody.
#[test]
fn needs_you_says_links_never_read_are_not_read() {
    let s = fixture_with("needs-you", |v| busy(v, &[("uwb-142", None)]));
    let wide = lines(&overview(&s, 171, None));
    assert!(wide.contains("holding   not read (server busy)"), "{wide}");
    assert!(!wide.contains("no open task waits on it"), "{wide}");
    for cols in [36, 54] {
        let narrow = lines(&overview(&s, cols, None));
        assert!(narrow.contains("holds not read (server busy)"), "{narrow}");
    }
    // It may hold the most, so it isn't sorted last as holding nothing.
    let s = fixture_with("needs-you", |v| busy(v, &[("mus-61", None)]));
    let m = Model::new(&s, s.taken_at, TimeZone::UTC);
    assert_eq!(m.needs_you[0].id.to_string(), "mus-61");
}

/// Links kept from an earlier poll say when they were read.
#[test]
fn needs_you_says_when_the_links_it_shows_were_read() {
    let s = fixture_with("needs-you", |v| {
        busy(v, &[("uwb-142", Some("2026-12-08T17:39:00Z"))]);
    });
    for cols in [54, 171] {
        let page = lines(&overview(&s, cols, None));
        assert!(page.contains("as of 17:39"), "{cols}\n{page}");
    }
}

const CLAIMS: [&str; 7] = [
    "mus-88", "mus-91", "mus-96", "uwb-151", "mus-92", "mus-95", "gfs-208",
];

/// "No note you haven't read" is only said of notes that were read.
#[test]
fn since_you_left_counts_the_notes_it_did_not_read() {
    let all_read = Some("2026-12-09T00:00:00Z".parse().unwrap());
    let none = fixture_with("needs-you", |v| {
        busy(v, &CLAIMS.map(|t| (t, None)));
    });
    let one = fixture_with("needs-you", |v| busy(v, &[("mus-88", None)]));
    for cols in [36, 54] {
        let page = lines(&overview(&none, cols, all_read));
        assert!(page.contains("not read (server busy)"), "{cols}\n{page}");
        assert!(!page.contains("no note you haven't read"), "{page}");
        let page = lines(&overview(&one, cols, all_read));
        assert!(
            page.contains("1 claim's notes not read (server busy)")
                || page.contains("1 not read (server busy)"),
            "{cols}\n{page}"
        );
        assert!(!page.contains("no note you haven't read"), "{page}");
        // With notes to report as well, both are said, and the board keeps its blank.
        let page = lines(&overview(&one, cols, None));
        assert!(page.contains("6 unread"), "{cols}\n{page}");
        assert!(page.contains("1 not read (server busy)"), "{cols}\n{page}");
        assert!(page.contains("\n\n BOARD"), "{cols}\n{page}");
    }
}

/// Silence is counted only as far as the notes were read: a claim whose notes were never
/// read isn't quiet, nor one whose newest note was recent when last read.
#[test]
fn a_claim_whose_notes_were_not_read_is_not_quiet() {
    let attention = |s: &Snapshot, task: &str| {
        let m = Model::new(s, s.taken_at, TimeZone::UTC);
        m.strips
            .iter()
            .find(|st| st.task.to_string() == task)
            .unwrap()
            .attention
    };
    let never = fixture_with("needs-you", |v| busy(v, &[("mus-88", None)]));
    assert_eq!(attention(&never, "mus-88"), Attention::None);
    // mus-92 wrote at 17:08, read at 17:10; it is 17:42.
    let held = fixture_with("needs-you", |v| {
        busy(v, &[("mus-92", Some("2026-12-08T17:10:00Z"))]);
    });
    assert_eq!(attention(&held, "mus-92"), Attention::None);
    for cols in [54, 171] {
        let page = lines(&overview(&never, cols, None));
        assert!(!page.contains("quiet 2h"), "{cols}\n{page}");
    }
}

/// The receipt doesn't count as not quiet what it didn't read.
#[test]
fn the_receipt_says_whose_silence_it_did_not_read() {
    let s = fixture_with("all-clear", |v| {
        let ids: Vec<String> = v["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| !t["claim"].is_null())
            .map(|t| t["id"].as_str().unwrap().to_owned())
            .collect();
        assert!(!ids.is_empty(), "the fixture's claims");
        let ids: Vec<(&str, Option<&str>)> = ids.iter().map(|t| (t.as_str(), None)).collect();
        busy(v, &ids);
    });
    let page = lines(&overview(&s, 171, None));
    assert!(!page.contains("none quiet"), "{page}");
    assert!(page.contains("quiet: notes not read"), "{page}");
}

/// A busy read doesn't turn the alarm of an expired lease into a warning.
#[test]
fn an_expired_lease_stays_red_when_its_notes_are_busy() {
    let s = fixture_with("needs-you", |v| {
        busy(v, &[("mus-88", Some("2026-12-08T17:39:00Z"))]);
        let tasks = v["tasks"].as_array_mut().unwrap();
        let task = tasks
            .iter_mut()
            .find(|t| t["id"] == "mus-88" && !t["claim"].is_null())
            .unwrap();
        task["claim"]["lease_until"] = json!("2026-12-08T17:30:00Z");
    });
    let frame = overview(&s, 54, None);
    let page = lines(&frame);
    let (y, line) = page
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains("lease expired"))
        .unwrap_or_else(|| panic!("{page}"));
    let x = line[..line.find("lease expired").unwrap()].chars().count();
    let cell = &frame.cells[(u16::try_from(x).unwrap(), u16::try_from(y).unwrap())];
    assert_eq!(cell.fg, Theme::new(Mode::Light).cell(Ink::Alarm), "{page}");
}

/// A lease about to end is still said beside the busy words on a narrow strip.
#[test]
fn a_narrow_strip_keeps_lease_ending_beside_the_busy_words() {
    // uwb-151's lease ends in two minutes.
    let s = fixture_with("needs-you", |v| busy(v, &[("uwb-151", None)]));
    let page = lines(&overview(&s, 54, None));
    assert!(
        page.contains("notes not read, server busy · lease ending"),
        "{page}"
    );
}

/// mus-74 closed done with its PR in its report and an audit linked: before its links are
/// read it is neither a missed audit nor unaudited.
#[test]
fn a_task_whose_links_are_unread_has_no_missed_audit() {
    let s = fixture_with("task-detail", |v| {
        v["dossiers"] = Value::Null;
    });
    let m = Model::new(&s, s.taken_at, TimeZone::UTC);
    let p = Provenance::new(&m, &"mus-74".parse().unwrap()).unwrap();
    assert!(p.pr.is_some(), "the report names it");
    assert!(!p.missed_audit && !p.before_audits);
    assert_ne!(p.rungs[4], Rung::Todo, "not yet, which isn't known");
    for cols in [54, 171] {
        let page = flat(&lines(&detail(&s, task_focus("mus-74"), cols)));
        assert!(!page.contains("missed audit"), "{cols}\n{page}");
        assert!(!page.contains("no audit linked"), "{cols}\n{page}");
        assert!(!page.contains("no audit recorded"), "{cols}\n{page}");
        assert!(page.contains("audit rung not read yet"), "{cols}\n{page}");
        assert!(!page.contains("not recorded (CI, audit"), "{cols}\n{page}");
        assert!(!page.contains("LINKS none"), "{cols}\n{page}");
    }
}

/// A claimed task whose events weren't read hasn't been held for no time, and the screen
/// says its story is partial, at every width.
#[test]
fn a_task_whose_events_are_unread_has_no_held_time() {
    let s = fixture_with("task-detail", |v| {
        v["dossiers"] = Value::Null;
        v["history"] = Value::Null;
    });
    let m = Model::new(&s, s.taken_at, TimeZone::UTC);
    let p = Provenance::new(&m, &"mus-74".parse().unwrap()).unwrap();
    assert!(p.claims.is_empty() && p.task.claim_epoch.get() > 0);
    for cols in [36, 54, 171] {
        let page = flat(&lines(&detail(&s, task_focus("mus-74"), cols)));
        assert!(!page.contains("held 0 s"), "{cols}\n{page}");
        assert!(!page.contains("never claimed"), "{cols}\n{page}");
        assert!(page.contains("not read yet"), "{cols}\n{page}");
        assert!(
            page.contains("its events aren't read yet"),
            "{cols}\n{page}"
        );
    }
    for cols in [36, 54] {
        let page = flat(&lines(&detail(&s, task_focus("mus-74"), cols)));
        assert!(page.contains("CLAIMS not read yet"), "{cols}\n{page}");
    }
}

/// With some events read, the time held and lapsed is of those, and says so.
#[test]
fn held_and_lapsed_from_some_events_say_so() {
    let s = fixture_with("task-detail", |v| v["dossiers"] = Value::Null);
    for cols in [36, 54, 171] {
        let page = flat(&lines(&detail(&s, task_focus("mus-88"), cols)));
        assert!(page.contains("lapsed 18m"), "{cols}\n{page}");
        assert!(page.contains("in events read"), "{cols}\n{page}");
    }
    // Read in full, they stand alone.
    let s = fixture_with("task-detail", |_| {});
    let page = flat(&lines(&detail(&s, task_focus("mus-74"), 54)));
    assert!(!page.contains("in events read"), "{page}");
}

/// The track record counts only what was read, and says beside its numbers how many
/// tasks weren't.
#[test]
fn the_track_record_says_how_many_tasks_its_numbers_leave_out() {
    let agent = || agent_focus("mac:r4-notifier");
    let none = fixture_with("agent-detail", |v| v["dossiers"] = Value::Null);
    let page = flat(&lines(&detail(&none, agent(), 54)));
    for said in [
        "– released · 14 not read",
        "– lease expiries · 14 not read",
        "– taken back · 14 not read",
        "– median claim · 14 not read",
    ] {
        assert!(page.contains(said), "{said}\n{page}");
    }
    for never in [
        "0 released",
        "0 lease expiries",
        "0 taken back",
        "0/0 closes audited",
        "0 missed audits",
    ] {
        assert!(!page.contains(never), "{never}\n{page}");
    }
    assert!(page.contains("– closes audited · 6 not read"), "{page}");
    assert!(
        page.contains("– missed audits · fail · 6 not read"),
        "{page}"
    );
    // What the task list says is known.
    assert!(page.contains("14 tasks held 6 closed done"), "{page}");
    // A busy server can stop a full read after the claimed task, which is read first:
    // the claims' figures count it, the audits' still count no close that was read.
    let claimed = fixture_with("agent-detail", |v| {
        v["dossiers"]["details"]
            .as_array_mut()
            .unwrap()
            .retain(|d| d["task"]["id"] == "mus-88");
    });
    for cols in [36, 54] {
        let page = flat(&lines(&detail(&claimed, agent(), cols)));
        for said in [
            "– closes audited · 6 not read",
            "– missed audits · fail · 6 not read",
            "0 released · 13 not read",
        ] {
            assert!(page.contains(said), "{cols}: {said}\n{page}");
        }
    }
    let page = lines(&detail(&claimed, agent(), 171));
    assert!(!page.contains("0/0"), "{page}");
    assert!(page.contains("– · 6 not read"), "{page}");
    // One close read, though it was due no audit, is counted: 0 of 0, not unknown.
    let one = fixture_with("agent-detail", |v| {
        v["dossiers"]["details"]
            .as_array_mut()
            .unwrap()
            .retain_mut(|d| {
                if d["task"]["id"] == "mus-19" {
                    d["notes"] = json!([]);
                    d["task"]["report"] = Value::Null;
                }
                d["task"]["id"] == "mus-88" || d["task"]["id"] == "mus-19"
            });
        for t in v["tasks"].as_array_mut().unwrap() {
            if t["id"] == "mus-19" {
                t["report"] = Value::Null;
            }
        }
    });
    let page = flat(&lines(&detail(&one, agent(), 54)));
    assert!(page.contains("0/0 closes audited · 5 not read"), "{page}");
    // Read in part, the numbers stand with what they leave out.
    let some = fixture_with("agent-detail", |_| {});
    let page = flat(&lines(&detail(&some, agent(), 54)));
    assert!(page.contains("2 lease expiries · 7 not read"), "{page}");
    assert!(page.contains("0 released · 7 not read"), "{page}");
    // The wide form says it under or beside each, never cut, down to its narrowest.
    for cols in [100, 120, 171] {
        for (s, n) in [(&none, 14), (&some, 7)] {
            let page = lines(&detail(s, agent(), cols));
            let said = page.matches(&format!("{n} not read")).count();
            assert!(said >= 4, "{cols}: {said}\n{page}");
        }
    }
}

/// Too few runs for a tolerance isn't said of runs that weren't read.
#[test]
fn a_tolerance_from_unread_runs_says_so() {
    let s = fixture_with("agent-detail", |v| {
        v["dossiers"]["details"]
            .as_array_mut()
            .unwrap()
            .retain(|d| d["task"]["id"] == "mus-88");
    });
    for cols in [54, 171] {
        let page = flat(&lines(&detail(&s, agent_focus("mac:r4-notifier"), cols)));
        assert!(page.contains("not enough history"), "{cols}\n{page}");
        assert!(page.contains("13 tasks not read"), "{cols}\n{page}");
    }
}

/// An unread rung is drawn as one not recorded, so the legend names both.
#[test]
fn the_legend_names_the_glyph_of_an_unread_rung() {
    let s = fixture_with("task-detail", |v| v["dossiers"] = Value::Null);
    for cols in [36, 54, 99] {
        let page = flat(&lines(&detail(&s, task_focus("mus-74"), cols)));
        assert!(page.contains("╌ not recorded / not read"), "{cols}\n{page}");
    }
}

/// The text form of each timeline drawn, `cells` wide.
fn timelines(frame: &Frame, cells: u16) -> Vec<Vec<(char, Ink)>> {
    frame
        .marks
        .iter()
        .filter(|m| matches!(m.graphic, Graphic::Timeline { .. }))
        .map(|m| m.graphic.text_form(cells))
        .collect()
}

/// Notes from an earlier poll show silence only up to when they were read: what came
/// after is drawn as not read.
#[test]
fn a_heartbeat_from_an_earlier_poll_draws_no_silence_past_it() {
    let s = fixture_with("agent-detail", |v| {
        v["dossiers"] = Value::Null;
        busy(v, &[("mus-88", Some("2026-12-08T16:50:00Z"))]);
        let detail = v["details"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|d| d["task"]["id"] == "mus-88")
            .unwrap();
        // Its newest note then was 15:23's and 16:30's: none from after the read.
        detail["notes"]
            .as_array_mut()
            .unwrap()
            .retain(|n| n["created_at"].as_str().unwrap() < "2026-12-08T16:00");
    });
    let line = &timelines(&drawn(&s, agent_focus("mac:r4-notifier"), 171), 180)[0];
    // A cell a minute: read to 16:50, 52 minutes ago.
    assert!(line.iter().rev().take(50).all(|c| c.0 == '░'), "{line:?}");
    assert_eq!(
        line[100],
        ('·', Ink::Warn),
        "quiet until the read: {line:?}"
    );
    let page = lines(&detail(&s, agent_focus("mac:r4-notifier"), 171));
    assert!(page.contains("░ notes not read since 16:50"), "{page}");
}

/// Notes never read draw no timeline that looks like silence.
#[test]
fn a_heartbeat_with_notes_never_read_is_drawn_unread() {
    let s = fixture_with("agent-detail", |v| {
        v["dossiers"] = Value::Null;
        busy(v, &[("mus-88", None)]);
    });
    let line = &timelines(&drawn(&s, agent_focus("mac:r4-notifier"), 171), 180)[0];
    assert!(
        line.iter().all(|c| c.0 != '·' || c.1 != Ink::Warn),
        "{line:?}"
    );
    assert_eq!(line.last().unwrap().0, '░', "{line:?}");
    let page = lines(&detail(&s, agent_focus("mac:r4-notifier"), 171));
    assert!(page.contains("░ notes not read"), "{page}");
}

/// The same on an overview strip.
#[test]
fn a_strip_from_an_earlier_poll_draws_nothing_known_past_it() {
    let s = fixture_with("needs-you", |v| {
        busy(v, &[("mus-92", Some("2026-12-08T17:10:00Z"))]);
    });
    let model = Model::new(&s, s.taken_at, TimeZone::UTC);
    let mut canvas = Canvas::new(171, 80, Theme::new(Mode::Light), Pixels::Drawn);
    screens::draw(Screen::Overview, &model, &mut canvas);
    let frame = canvas.finish();
    // 60 minutes: read to 17:10, 32 minutes ago.
    let unread = timelines(&frame, 60)
        .into_iter()
        .filter(|l| l.iter().rev().take(30).all(|c| c.0 == '░'))
        .count();
    assert_eq!(unread, 1);
}

/// A scrape without the unread count says nothing of who has unread notices.
#[test]
fn an_inbox_count_the_metrics_lack_is_not_available() {
    let s = fixture_with("since-you-left", |v| {
        v["metrics"] = json!("muster_lease_expiries_total 3\n");
    });
    for cols in [120, 171] {
        let page = flat(&lines(&screen(&s, Screen::Inbox, cols, None)));
        assert!(!page.contains("no inbox holds"), "{cols}\n{page}");
        assert!(page.contains("not available"), "{cols}\n{page}");
    }
}

/// A claim whose events weren't read, and whose notes weren't either, is marked on the
/// debrief's timeline: no ticks there isn't no notes.
#[test]
fn a_debrief_lane_marks_notes_it_did_not_read() {
    for (read_at, cells) in [
        (None, "░░░░░░░░░░░░"),
        (Some("2026-12-08T17:10:00Z"), "░░░░░"),
    ] {
        let s = fixture_with("since-you-left", |v| {
            busy(v, &[("mus-88", read_at)]);
            v["history"]["answered"]["tasks"]
                .as_array_mut()
                .unwrap()
                .retain(|t| t["task"] != "mus-88");
            v["history"]["answered"]["not_read"] = json!(1);
            // Notes kept from an earlier poll end where it read them.
            for d in v["details"].as_array_mut().unwrap() {
                if d["task"]["id"] == "mus-88" {
                    d["notes"]
                        .as_array_mut()
                        .unwrap()
                        .retain(|n| n["created_at"].as_str().unwrap() < "2026-12-08T17:00");
                }
            }
        });
        for cols in [76, 171] {
            let page = lines(&screen(&s, Screen::Debrief, cols, None));
            let lane = page
                .lines()
                .find(|l| l.contains("r4-notifier"))
                .unwrap_or_else(|| panic!("{page}"));
            assert!(lane.contains(cells), "{cols}\n{page}");
            assert!(page.contains("░ not read"), "{cols}\n{page}");
        }
    }
    // With its notes read by this poll, the ticks are all there.
    let s = fixture_with("since-you-left", |v| {
        v["history"]["answered"]["tasks"]
            .as_array_mut()
            .unwrap()
            .retain(|t| t["task"] != "mus-88");
    });
    let page = lines(&screen(&s, Screen::Debrief, 171, None));
    assert!(!page.contains('░'), "{page}");
}

/// With no notes read, the pull request and the work aren't "not yet".
#[test]
fn a_task_whose_notes_are_unread_names_no_absence_from_them() {
    let s = fixture_with("task-detail", |v| {
        v["dossiers"] = Value::Null;
        let tasks = v["tasks"].as_array_mut().unwrap();
        let task = tasks.iter_mut().find(|t| t["id"] == "mus-74").unwrap();
        task["report"] = Value::Null;
    });
    let m = Model::new(&s, s.taken_at, TimeZone::UTC);
    let p = Provenance::new(&m, &"mus-74".parse().unwrap()).unwrap();
    assert_ne!(p.rungs[2], Rung::Todo);
    for cols in [54, 171] {
        let page = flat(&lines(&detail(&s, task_focus("mus-74"), cols)));
        assert!(!page.contains("no pull request named"), "{cols}\n{page}");
        assert!(!page.contains("none read"), "{cols}\n{page}");
        assert!(page.contains("notes not read yet"), "{cols}\n{page}");
        // Nor a count of what wasn't read: of notes, or of the events behind the lane.
        assert!(!page.contains("NOTES 0"), "{cols}\n{page}");
        assert!(page.contains("0 events read"), "{cols}\n{page}");
    }
}

/// The task and agent screens say how old the notes they fall back to are.
#[test]
fn the_detail_screens_say_when_their_notes_were_read() {
    for (at, said) in [
        (
            Some("2026-12-08T17:39:00Z"),
            "notes as of 17:39 (the server was busy)",
        ),
        (None, "notes not read (the server was busy)"),
    ] {
        for cols in [54, 171] {
            let s = fixture_with("task-detail", |v| {
                v["dossiers"] = Value::Null;
                busy(v, &[("mus-88", at)]);
            });
            let page = flat(&lines(&detail(&s, task_focus("mus-88"), cols)));
            assert!(page.contains(said), "task {cols}\n{page}");
            assert!(!page.contains("none read"), "task {cols}\n{page}");
            let s = fixture_with("agent-detail", |v| {
                v["dossiers"] = Value::Null;
                busy(v, &[("mus-88", at)]);
            });
            let page = flat(&lines(&detail(&s, agent_focus("mac:r4-notifier"), cols)));
            assert!(page.contains(said), "agent {cols}\n{page}");
            assert!(!page.contains("none read"), "agent {cols}\n{page}");
        }
    }
}

/// An agent whose notes were never read has not "posted no plan", nor been quiet since its
/// claim, nor gone without the orchestrator.
#[test]
fn an_agent_screen_with_unread_notes_claims_nothing_from_them() {
    let s = fixture_with("agent-detail", |v| {
        v["dossiers"] = Value::Null;
        busy(v, &[("mus-88", None)]);
    });
    for cols in [54, 171] {
        let frame = detail(&s, agent_focus("mac:r4-notifier"), cols);
        let page = flat(&lines(&frame));
        assert!(!page.contains("none posted"), "{cols}\n{page}");
        assert!(!page.contains("no orchestrator acted"), "{cols}\n{page}");
        assert!(page.contains("plan not read"), "{cols}\n{page}");
        assert!(
            !page.contains("NOTES 0") && !page.contains("0 notes"),
            "{cols}\n{page}"
        );
        let drawn = drawn(&s, agent_focus("mac:r4-notifier"), cols);
        let quiet = drawn.marks.iter().any(|m| {
            matches!(
                m.graphic,
                Graphic::Timeline {
                    quiet_from: Some(_),
                    ..
                }
            )
        });
        assert!(!quiet, "{cols}: a quiet span from notes never read\n{page}");
    }
}

/// At no narrow width does a line of the task screen end on a glyph parted from its words.
#[test]
fn the_narrow_task_screen_keeps_each_legend_glyph_with_its_words() {
    let s = fixture_with("task-detail", |_| {});
    for cols in 24..=99 {
        let page = lines(&detail(&s, task_focus("mus-74"), cols));
        for line in page.lines() {
            assert!(
                !["■", "◌", "□", "◑", "◇", "▲", "╌", "●"]
                    .iter()
                    .any(|g| line.ends_with(&format!(" {g}"))),
                "{cols}: {line:?}\n{page}"
            );
        }
    }
}
