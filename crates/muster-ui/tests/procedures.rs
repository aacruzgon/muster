//! Procedures and decisions on the screens (docs/procedures.md, "The UI"): the ladder from a
//! task's run, the graph's badges and the runs by step, what is asked of you and of an agent,
//! and the runs that sit at a step. The world is `procedures.json`; each test changes what it is
//! about.

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use muster::client::ClientError;
use muster_api::{Problem, ProcedureView};
use muster_core::{ExitCode, TaskId};
use muster_ui::Render;
use muster_ui::attention::{Attention as Inbox, Tier};
use muster_ui::canvas::{Canvas, Frame, Pixels, Target};
use muster_ui::debrief::{Debrief, Rank};
use muster_ui::focus::Focus;
use muster_ui::frontier::{self, frontier};
use muster_ui::graphic::{CellSize, Graphic, Rung};
use muster_ui::model::{Attention, ComingKind, Display, Model, QUIET_AFTER, STEP_AT_MOST, Yours};
use muster_ui::provenance::{Provenance, Source};
use muster_ui::runs;
use muster_ui::screens::graph::{LaidOut, Options, draw_with};
use muster_ui::screens::{self, Screen};
use muster_ui::snapshot::{Answer, Snapshot};
use muster_ui::theme::{Mode, Style, Theme};
use serde_json::{Value, json};

#[expect(dead_code, reason = "tests/golden.rs uses the rest")]
mod common;

use common::fixture;

const NOW: &str = "2026-12-08T17:42:08Z";

fn id(text: &str) -> TaskId {
    text.parse().unwrap()
}

fn now() -> Timestamp {
    NOW.parse().unwrap()
}

fn ago(minutes: i64) -> Value {
    json!((now() - SignedDuration::from_mins(minutes)).to_string())
}

/// The world after `change` to its JSON, each detail holding its task as listed.
fn world(change: impl FnOnce(&mut Value)) -> Snapshot {
    let mut v = serde_json::to_value(fixture("procedures")).unwrap();
    change(&mut v);
    let tasks = v["tasks"].as_array().unwrap().clone();
    let listed = |id: &Value| tasks.iter().find(|t| t["id"] == *id).cloned();
    let (details, full) = (v["details"].take(), v["dossiers"]["details"].take());
    let as_listed = |all: Value| -> Value {
        let mut all: Vec<Value> = serde_json::from_value(all).unwrap();
        for d in &mut all {
            d["task"] = listed(&d["task"]["id"]).unwrap();
        }
        all.into()
    };
    v["details"] = as_listed(details);
    v["dossiers"]["details"] = as_listed(full);
    serde_json::from_value(v).unwrap()
}

fn task<'v>(v: &'v mut Value, id: &str) -> &'v mut Value {
    let tasks = v["tasks"].as_array_mut().unwrap();
    tasks.iter_mut().find(|t| t["id"] == id).unwrap()
}

fn model(s: &Snapshot) -> Model<'_> {
    Model::new(s, s.taken_at, TimeZone::UTC)
}

fn display(m: &Model<'_>, task: &str) -> Display {
    let task = m.snapshot.tasks.iter().find(|t| t.id == id(task)).unwrap();
    m.display_of(task)
}

fn provenance(s: &Snapshot, task: &str) -> Provenance {
    Provenance::new(&model(s), &id(task)).expect("in the task list")
}

fn text_of(frame: &Frame) -> String {
    let rows = (0..frame.cells.area.height).map(|row| {
        let line = (0..frame.cells.area.width).map(|col| frame.cells[(col, row)].symbol());
        line.collect::<String>().trim_end().to_owned()
    });
    rows.collect::<Vec<_>>().join("\n")
}

fn canvas(cols: u16, rows: u16, pixels: Pixels) -> Canvas {
    Canvas::new(cols, rows, Theme::new(Mode::Dark), pixels)
}

fn screen(s: &Snapshot, screen: Screen, cols: u16, rows: u16) -> String {
    let mut c = canvas(cols, rows, Pixels::Drawn);
    screens::draw(screen, &model(s), &mut c);
    text_of(&c.finish())
}

fn graph(s: &Snapshot, cols: u16, rows: u16, options: &Options) -> Frame {
    let mut c = canvas(cols, rows, Pixels::Drawn);
    draw_with(&model(s), &mut c, Screen::Graph, options);
    c.finish()
}

fn by_step() -> Options {
    Options {
        laid_out: LaidOut::Steps,
        ..Options::default()
    }
}

fn detail(s: &Snapshot, task: &str, cols: u16, rows: u16) -> String {
    let r = Render {
        screen: Screen::Overview,
        cols,
        rows,
        cell: CellSize::RETINA,
        mode: Mode::Dark,
        style: Style::Vivid,
        tz: TimeZone::UTC,
        task: None,
        focus: Some(Focus::Task(id(task))),
    };
    let mut c = canvas(cols, rows, Pixels::Drawn);
    muster_ui::draw(&r, &model(s), &mut c);
    text_of(&c.finish())
}

// The queue.

/// One item a task, as the status pane has one record: a run that waits for the answer first,
/// then what holds the most, then a question asked of a worker that goes on.
#[test]
fn the_queue_has_one_item_for_each_task_that_asks_you_something() {
    let s = fixture("procedures");
    let m = model(&s);
    let ids: Vec<String> = m.needs_you.iter().map(|n| n.id.to_string()).collect();
    assert_eq!(ids, ["mus-95", "uwb-142", "mus-61", "mus-92"]);
    let first = &m.needs_you[0];
    assert_eq!(
        first.step.as_ref().map(runs::At::badge).as_deref(),
        Some("decisions 1")
    );
    // Its open questions for you alone, the oldest first: the answered one was the
    // orchestrator's.
    let asked: Vec<u32> = first.questions.iter().map(|q| q.n).collect();
    assert_eq!(asked, [2, 3]);
    assert!(
        first.asked().starts_with("(2 questions) What does"),
        "{}",
        first.asked()
    );
    assert_eq!(
        first.asked_by.as_ref().unwrap().to_string(),
        "debian:codex-c4-run"
    );
    assert_eq!(first.since, now() - SignedDuration::from_mins(33));
    // A question asked while the run is at its work holds no gate.
    let working = &m.needs_you[3];
    assert!(working.step.is_none() && working.block.is_none());
}

/// The rule of the status pane (`muster-ui needs-you`): any open question for a person counts,
/// on a closed task and beside a block too, and no answered one or one for an agent does.
#[test]
fn only_an_open_question_for_a_person_is_on_you() {
    let ask = |to: &str, answer: Option<&str>| {
        let mut q = json!({"n": 1, "question": "Which?", "options": [], "to": to, "by": "mac:w-1",
                           "at": ago(200)});
        if let Some(answer) = answer {
            q["answer"] = json!(answer);
        }
        json!([q])
    };
    let has = |decisions: Value, on: &str| {
        let s = world(|v| task(v, on)["decisions"] = decisions);
        let m = model(&s);
        m.needs_you.iter().find(|n| n.id == id(on)).cloned()
    };
    // mus-90 is closed.
    assert!(has(ask("person", None), "mus-90").is_some());
    assert!(has(ask("person", Some("this")), "mus-90").is_none());
    assert!(has(ask("mac:orch-ad", None), "mus-90").is_none());
    // Beside a block, the question has the words, and the older of the two the age.
    let both = has(ask("person", None), "mus-61").unwrap();
    assert!(both.block.is_some());
    assert_eq!(both.question, "Which?");
    assert_eq!(both.since, now() - SignedDuration::from_mins(200));
}

#[test]
fn the_overview_shows_each_question_and_how_to_answer_it() {
    let s = fixture("procedures");
    let wide = screen(&s, Screen::Overview, 171, 90);
    for said in [
        "◆ 4 need you",
        "ASKS YOU  mus-95",
        "debian:codex-c4-run asks, question 2:",
        "· 4, and stop it",
        "waits at decisions 1 · 17m",
        "$ muster decision answer mus-95 2 \\",
        "BLOCKED ON YOU  uwb-142",
        "ASKS YOU  mus-92",
        "the question is for you",
    ] {
        assert!(wide.contains(said), "{said}: {wide}");
    }
    let narrow = screen(&s, Screen::Narrow, 54, 90);
    for said in [
        "◆ mus-95 asks you at decisions 1",
        "(2 questions) What does",
        "◆ uwb-142 blocked on you",
        "◆ mus-92 asks you ",
    ] {
        assert!(narrow.contains(said), "{said}: {narrow}");
    }
}

/// On a pane with no room for a card each, the rest are lines, and those with no line counted:
/// none goes missing unsaid.
#[test]
fn a_queue_longer_than_its_pane_says_what_it_leaves_out() {
    let s = world(|v| {
        for t in v["tasks"].as_array_mut().unwrap().iter_mut().take(30) {
            t["decisions"] = json!([{"n": 1, "question": "Which?", "options": [], "to": "person",
                                     "by": "mac:w-1", "at": ago(5)}]);
        }
    });
    let m = model(&s);
    let total = m.needs_you.len();
    let sizes = [171_u16, 120, 54].map(|cols| [24_u16, 30, 45, 57].map(|rows| (cols, rows)));
    for (cols, rows) in sizes.into_iter().flatten() {
        let mut c = canvas(cols, rows, Pixels::Drawn);
        screens::draw(Screen::Overview, &m, &mut c);
        let frame = c.finish();
        let text = text_of(&frame);
        let opened = |n: &muster_ui::model::NeedsYou| {
            let hot = frame.hot.iter().filter(|(area, _)| area.x == 1);
            hot.into_iter()
                .any(|(_, target)| *target == Target::Task(n.id.clone()))
        };
        let shown = m.needs_you.iter().filter(|n| opened(n)).count();
        assert!(shown >= 1 && shown < total, "{rows} rows: {text}");
        let more = format!("+{} more need you · e", total - shown);
        assert!(text.contains(&more), "{rows} rows, {more}: {text}");
        // A click on the count does what its key does.
        let row = text.lines().position(|l| l.contains(&more)).unwrap();
        let (_, target) = frame.target_at(1, u16::try_from(row).unwrap()).unwrap();
        assert_eq!(*target, Target::Key('e'), "{cols}x{rows}");
    }
}

/// The queue in full, wide and narrow, scrolled to its end.
fn queue(s: &Snapshot, cols: u16, rows: u16) -> Vec<Frame> {
    let m = model(s);
    let at = |scroll: u16| {
        let mut c = canvas(cols, rows, Pixels::Drawn);
        let most = screens::queue::draw(&m, &mut c, Screen::Overview, false, scroll);
        (most, c.finish())
    };
    let (most, first) = at(0);
    let step = usize::from(rows - 5);
    let rest = (0..most).step_by(step).skip(1).chain([most]);
    std::iter::once(first)
        .chain(rest.map(|scroll| at(scroll).1))
        .collect()
}

/// The queue in full leaves nothing out: every task, every question with its options and what
/// answers it, a block's reason beside them, and each row opens its task.
#[test]
fn the_whole_queue_has_every_question_of_every_task() {
    let s = world(|v| {
        for t in v["tasks"].as_array_mut().unwrap().iter_mut().take(30) {
            t["decisions"] = json!([1, 2, 3].map(|n| {
                json!({"n": n, "question": format!("Which {n}?"), "options": [format!("pick {n}")],
                       "to": "person", "by": "mac:w-1", "at": ago(5 * n)})
            }));
        }
        let t = task(v, "mus-93");
        t["status"] = json!("blocked");
        t["blocked"] = json!({"on": "person", "reason": "which key?", "since": ago(5)});
        t["decisions"] = json!([{"n": 7, "question": "Whose?", "options": [], "to": "person",
                                 "by": "mac:w-1", "at": ago(5)}]);
    });
    let m = model(&s);
    for (cols, rows) in [(171, 57), (100, 24), (54, 40)] {
        let frames = queue(&s, cols, rows);
        let text = frames.iter().map(text_of).collect::<Vec<_>>().join("\n");
        for item in &m.needs_you {
            let of = Target::Task(item.id.clone());
            let hot = |f: &Frame| f.hot.iter().any(|(_, t)| *t == of);
            assert!(frames.iter().any(hot), "{} at {cols}x{rows}", item.id);
            for q in &item.questions {
                let answer = format!("$ muster decision answer {} {} ", item.id, q.n);
                assert!(text.contains(&answer), "{answer} at {cols}x{rows}: {text}");
            }
        }
        for said in ["“Which 3?”", "· pick 3", "“Whose?”", "“which key?”"] {
            assert!(text.contains(said), "{said} at {cols}x{rows}: {text}");
        }
        assert!(text.contains("@needs-you"), "{text}");
    }
    // Answered while it was open, it says so.
    let clear = text_of(&queue(&fixture("all-clear"), 171, 57)[0]);
    assert!(clear.contains("Nothing needs you"), "{clear}");
}

#[test]
fn the_all_clear_counts_the_questions_it_checked() {
    let s = fixture("all-clear");
    let wide = screen(&s, Screen::Overview, 171, 57);
    assert!(wide.contains("0 questions open for you"), "{wide}");
    assert!(
        wide.contains("a worker blocks on a person, or asks you"),
        "{wide}"
    );
    let narrow = screen(&s, Screen::Narrow, 54, 57);
    assert!(narrow.contains("0 questions for you"), "{narrow}");
}

/// The orchestrator's band has what is asked of it, wide and narrow; a question answered is
/// gone from it.
#[test]
fn the_orchestrators_band_has_the_questions_for_it() {
    let s = fixture("procedures");
    // With its task where there is room for it.
    let wide = screen(&s, Screen::Overview, 200, 57);
    assert!(wide.contains("◇ 1 question: mus-88"), "{wide}");
    let wide = screen(&s, Screen::Overview, 160, 57);
    assert!(wide.contains("◇ 1 question "), "{wide}");
    let narrow = screen(&s, Screen::Narrow, 54, 90);
    assert!(narrow.contains("◇ 1"), "{narrow}");
    let answered = world(|v| task(v, "mus-88")["decisions"][0]["answer"] = json!("After."));
    let wide = screen(&answered, Screen::Overview, 171, 57);
    assert!(!wide.contains("◇ 1 question"), "{wide}");
}

/// With several orchestrators, each band has its own.
#[test]
fn each_of_several_orchestrators_has_its_own_questions() {
    let mut v = serde_json::to_value(fixture("agents")).unwrap();
    let first = v["tasks"][0]["id"].as_str().unwrap().to_owned();
    task(&mut v, &first)["decisions"] = json!([
        {"n": 1, "question": "Which?", "options": [], "to": "build-box:orchestrator",
         "by": "mac:w-1", "at": "2026-12-14T17:00:00Z"}]);
    let s: Snapshot = serde_json::from_value(v).unwrap();
    let wide = screen(&s, Screen::Overview, 171, 57);
    let line = |name: &str| {
        let mut lines = wide.lines();
        lines
            .find(|l| l.contains(name) && (l.contains("1st ·") || l.contains("2nd ·")))
            .unwrap_or_else(|| panic!("{name}'s band: {wide}"))
            .to_owned()
    };
    assert!(line("build-box:orchestrator").contains("◇ 1"), "{wide}");
    assert!(!line("mac:orchestrator").contains('◇'), "{wide}");
}

// What a run says of its task's status.

/// At its `decision` step with a question for you, a task is on you though an agent holds it;
/// one that asks while it works isn't, nor one whose definition isn't read, which stays in the
/// queue all the same.
#[test]
fn a_run_that_waits_for_your_answer_is_on_you() {
    let s = fixture("procedures");
    let m = model(&s);
    assert_eq!(display(&m, "mus-95"), Display::OnYou);
    assert_eq!(display(&m, "mus-92"), Display::Claimed);
    // Blocked is said of the two that are blocked alone.
    let k = m.counts;
    assert_eq!((k.on_you, k.blocked, k.blocked_on_you), (3, 2, 2));
    let claimed = s.tasks.iter().filter(|t| t.claim.is_some()).count();
    assert_eq!(k.claimed, claimed);

    let unread = world(|v| v["procedures"] = json!([]));
    let m = model(&unread);
    assert_eq!(display(&m, "mus-95"), Display::Claimed);
    assert_eq!(m.needs_you.len(), 4);
    // Asked of an agent, the run waits, and not on you.
    let other = world(|v| {
        for q in task(v, "mus-95")["decisions"].as_array_mut().unwrap() {
            q["to"] = json!("mac:orch-ad");
        }
    });
    assert_eq!(display(&model(&other), "mus-95"), Display::Claimed);
}

/// A holder whose run waits at a gate has nothing to do: its silence isn't news, however long.
#[test]
fn a_holder_whose_run_waits_at_a_gate_is_never_quiet() {
    let old = QUIET_AFTER.as_mins() * 12;
    let change = |v: &mut Value, step: &str| {
        let t = task(v, "mus-91");
        t["claim"]["claimed_at"] = ago(old);
        t["procedure"]["step"] = json!(step);
        let mut details = v["details"].as_array_mut().unwrap().iter_mut();
        details.find(|d| d["task"]["id"] == "mus-91").unwrap()["notes"] = json!([]);
    };
    let strip = |step: &str| {
        let s = world(|v| change(v, step));
        let m = model(&s);
        let strip = m.strips.iter().find(|st| st.task == id("mus-91")).unwrap();
        (strip.attention, strip.waits_in(99))
    };
    assert_eq!(
        strip("audit"),
        (Attention::Waiting, Some("waiting at audit 2".to_owned()))
    );
    // Sent back to its work, it is as quiet as any other.
    assert_eq!(strip("build"), (Attention::Quiet, None));
}

/// The horizon has a run that sat at one step past the tolerance; not one whose holder is on
/// its work, one not begun, or one that waits on you.
#[test]
fn the_horizon_has_the_runs_that_sit_at_a_step() {
    let sitting = |s: &Snapshot| -> Vec<String> {
        let m = model(s);
        let runs = m.horizon.iter().filter(|c| c.what.contains(" for "));
        runs.map(|c| {
            assert_eq!((c.kind, c.at), (ComingKind::Warn, m.now));
            c.what.clone()
        })
        .collect()
    };
    // gfs-209 has been ready at `build 1` for 10 hours: that is the backlog.
    assert_eq!(
        sitting(&fixture("procedures")),
        ["mus-93 at ci 1 for 5h12m"]
    );
    let since = |minutes: i64| world(|v| task(v, "mus-93")["procedure"]["since"] = ago(minutes));
    let limit = STEP_AT_MOST.as_mins();
    assert_eq!(sitting(&since(limit)).len(), 1);
    assert_eq!(sitting(&since(limit - 1)).len(), 0);
    let all_old = world(|v| {
        for on in ["mus-88", "mus-92", "mus-95"] {
            task(v, on)["procedure"]["since"] = ago(900);
        }
        // Sent back to its work, with nobody on it.
        task(v, "gfs-209")["procedure"]["round"] = json!(2);
    });
    let mut both = sitting(&all_old);
    both.sort();
    assert_eq!(
        both,
        ["gfs-209 at build 2 for 10h00m", "mus-93 at ci 1 for 5h12m"]
    );
}

// The ladder.

#[test]
fn the_ladder_is_the_run_each_rung_marked_by_who_says_so() {
    let s = fixture("procedures");
    let p = provenance(&s, "mus-91");
    let run = p.run.as_ref().expect("its run");
    let names: Vec<&str> = run.steps.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        ["build", "ci", "audit", "decisions", "merge", "issue"]
    );
    assert_eq!(
        p.rungs,
        [
            Rung::Done,
            Rung::Done,
            Rung::Current,
            Rung::Todo,
            Rung::Todo,
            Rung::Todo
        ]
    );
    let [build, ci, audit, decisions, ..] = run.steps.as_slice() else {
        panic!("six steps");
    };
    assert_eq!((build.source, build.round), (Some(Source::Recorded), 2));
    assert_eq!(build.said, "reported by debian:k12-agents");
    assert_eq!(build.head.as_deref(), Some("3f2a1c9"));
    assert_eq!(build.fields, "branch agent/k12-agents · pr 72");
    assert_eq!(ci.said, "reported by mac:orch-ad");
    assert_eq!((audit.source, audit.round), (None, 2));
    assert_eq!(audit.said, "waits on mus-141 · debian:pr72-audit-2");
    assert_eq!((decisions.round, decisions.said.as_str()), (0, ""));
    assert_eq!(run.verdict, "at audit 2 for 38m · head 3f2a1c9 · 2 passed");
    assert_eq!(run.folded, "build 1, ci 1, audit 1");
    // Nothing is worked out beside it: no audit by link, none missed.
    assert!(p.audits.is_empty() && !p.missed_audit && !p.before_audits);
}

/// A run that is done: each gate says whether `musterd` decided it or an agent reported it.
#[test]
fn a_done_run_has_every_rung_and_no_missed_audit() {
    let s = fixture("procedures");
    let p = provenance(&s, "mus-90");
    assert_eq!(p.rungs, [Rung::Done; 6]);
    let run = p.run.as_ref().unwrap();
    let sources: Vec<Source> = run.steps.iter().filter_map(|s| s.source).collect();
    let (muster, said) = (Source::Muster, Source::Recorded);
    assert_eq!(sources, [said, said, muster, muster, said, said]);
    assert_eq!(run.steps[2].said, "enforced · debian:pr66-audit's verdict");
    assert_eq!(run.verdict, "every gate passed · head 77aa0b3");
    assert!(!p.missed_audit && !p.before_audits);
}

/// A breach is in the fail colour, on the step that broke the run, in `musterd`'s own terms.
#[test]
fn a_breach_is_drawn_where_the_run_broke() {
    let s = fixture("procedures");
    let p = provenance(&s, "uwb-148");
    let (done, todo) = (Rung::Done, Rung::Todo);
    assert_eq!(p.rungs, [done, done, todo, todo, Rung::Breached, todo]);
    let run = p.run.as_ref().unwrap();
    assert_eq!(
        run.verdict,
        "✕ breached: merge was of head 9b04e77, and the run's is c51d2e0"
    );
    // Whole on the narrowest wide pane, with the head it was of on its row.
    let wide = detail(&s, "uwb-148", 130, 57);
    for said in ["run breached", "9b04e77, and", "c51d2e0", "9b04e77 17:01"] {
        assert!(wide.contains(said), "{said}: {wide}");
    }
    // Of the run's own head, it was the order that broke.
    let order = world(|v| {
        let run = &mut task(v, "uwb-148")["procedure"];
        run["evidence"]["merge"]["fields"]["head"] = run["head"].clone();
    });
    let p = provenance(&order, "uwb-148");
    assert_eq!(
        p.run.unwrap().verdict,
        "✕ breached: merge was reported while the run was at audit 1"
    );
}

#[test]
fn a_run_let_go_of_says_where() {
    let ended = |how: &str| {
        let s = world(|v| task(v, "mus-91")["procedure"]["ended"] = json!(how));
        let p = provenance(&s, "mus-91");
        assert_eq!(p.rungs[2], Rung::Todo, "nothing waits at a step any more");
        p.run.unwrap().verdict
    };
    assert_eq!(
        ended("detached"),
        "▲ detached at audit 2: no gate was enforced after it"
    );
    assert_eq!(
        ended("abandoned"),
        "abandoned at audit 2: the task was closed"
    );
    assert_eq!(ended("paused"), "ended at audit 2: paused");
}

/// Without its definition a run still has the steps it passed, in the order it passed them, and
/// the one it is at; the screen says that the rest aren't known.
#[test]
fn a_ladder_without_its_definition_says_so() {
    let s = world(|v| v["procedures"] = json!([]));
    let p = provenance(&s, "mus-91");
    let run = p.run.as_ref().unwrap();
    let names: Vec<&str> = run.steps.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["build", "ci", "audit"]);
    assert!(!run.known);
    assert!(p.counts().contains("aren't read yet"), "{}", p.counts());
}

#[test]
fn the_detail_shows_the_run_the_questions_and_each_round_in_both_forms() {
    let s = fixture("procedures");
    let narrow = detail(&s, "mus-91", 54, 200);
    let wide = detail(&s, "mus-91", 171, 70);
    for text in [&narrow, &wide] {
        // Wherever the lines break.
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        for said in [
            "build 2",
            "reported by debian:k12-agents",
            "waits on mus-141",
            "at audit 2 for 38m",
            "earlier rounds: build 1,",
            "QUESTIONS",
            "0 open of 1",
            "audit failed → build 2",
            "question 1 to you",
            "awaits",
        ] {
            assert!(text.contains(said), "{said}: {text}");
        }
    }
    let spawned = detail(&s, "mus-141", 54, 200);
    assert!(spawned.contains("serves mus-91 · audit 2"), "{spawned}");
    let asking = detail(&s, "mus-95", 171, 57);
    for said in ["waits for your answer at decisions 1", "2 open of 3"] {
        assert!(asking.contains(said), "{said}: {asking}");
    }
}

/// A strip's ladder is its task's run: as many rungs as steps.
#[test]
fn a_strips_ladder_is_its_tasks_run() {
    let s = fixture("procedures");
    let mut c = canvas(171, 90, Pixels::Drawn);
    screens::draw(Screen::Overview, &model(&s), &mut c);
    let ladders: Vec<Vec<Rung>> = c
        .finish()
        .marks
        .into_iter()
        .filter_map(|mark| match mark.graphic {
            Graphic::Ladder { rungs } => Some(rungs),
            _ => None,
        })
        .collect();
    assert!(ladders.contains(&provenance(&s, "mus-91").rungs));
    assert!(ladders.iter().any(|l| l.len() == 7), "one with no run");
}

// The graph.

/// A task whose run waits at a gate is work in hand: on the frontier with its badge, its graph
/// read, and never called ready past the list or counted among the links not read.
#[test]
fn a_task_at_a_gate_is_on_the_frontier_and_waits_for_no_link() {
    let s = fixture("procedures");
    let m = model(&s);
    assert_eq!(display(&m, "mus-93"), Display::Waiting);
    let f = frontier(&m, 0, false);
    let node = &f.nodes[&id("mus-93")];
    assert!(node.frontier);
    assert_eq!(
        node.step.as_ref().map(runs::At::badge).as_deref(),
        Some("ci 1")
    );
    assert_eq!(f.unread, 0, "every open task's links are read or explained");
    let asked = frontier::roots(&s.tasks, &s.unblocked(), now());
    assert!(asked.iter().any(|t| t.id == id("mus-93")));

    // With a full list, a waiting task that nothing explains may be ready; this one can't be.
    let cut = world(|v| {
        let ready: Vec<Value> = (0..500).map(|n| json!(format!("cut-{}", n + 1))).collect();
        v["ready"].as_array_mut().unwrap().extend(ready);
        // No link says why mus-93 waits.
        for root in v["graph"]["answered"]["roots"].as_array_mut().unwrap() {
            let links = root["links"].as_array_mut().unwrap();
            links.retain(|l| l["to"] != "mus-93");
        }
    });
    assert!(cut.ready_cut());
    assert!(
        !frontier(&model(&cut), 0, false)
            .unlisted
            .contains(&id("mus-93"))
    );
    assert!(!provenance(&cut, "mus-93").maybe_ready);
}

/// An older server has no project's graph, so each task's that waits on no other is read in its
/// place: a task at a gate among them, or its links would be missing.
#[test]
fn an_older_server_is_asked_for_the_graph_of_a_task_at_a_gate() {
    let s = fixture("procedures");
    assert!(!s.ready.contains(&id("mus-93")));
    let mut asked = Vec::new();
    let read = frontier::read_either_with(
        |_, _| {
            let none = Problem::new(ExitCode::NotFound, "no such route").unwrap();
            Err(ClientError::Server(none))
        },
        |root, _| {
            asked.push(root.clone());
            let graph = json!({"root": root, "tasks": [], "links": []});
            Ok(serde_json::from_value(graph).unwrap())
        },
        &s,
        2,
        None,
        &mut frontier::Turns::once(),
    );
    let read = read.unwrap();
    assert!(asked.contains(&id("mus-93")), "{asked:?}");
    assert_eq!(read.projects, []);
}

/// With a full list of the ready, a task at a gate isn't what the list may have left out: not in
/// its detail, its links read and none holding it, nor in its project's count. The same task
/// with no run is.
#[test]
fn a_task_at_a_gate_is_not_one_past_the_ready_list() {
    let cut = |run: bool| {
        let s = world(|v| {
            let ready: Vec<Value> = (0..500).map(|n| json!(format!("cut-{}", n + 1))).collect();
            let listed = v["ready"].as_array_mut().unwrap();
            listed.extend(ready);
            let listed = listed.clone();
            if !run {
                task(v, "mus-93")["procedure"] = Value::Null;
            }
            // Of mus's open work, only this task is on no list.
            v["tasks"].as_array_mut().unwrap().retain(|t| {
                let other = t["id"].as_str().unwrap().starts_with("mus-") && t["id"] != "mus-93";
                !other || t["status"] != "open" || listed.contains(&t["id"])
            });
            let read = json!({"task": task(v, "mus-93").clone(), "links": [], "notes": []});
            v["details"].as_array_mut().unwrap().push(read);
        });
        assert!(s.ready_cut());
        let short = model(&s).ready_short.contains(&id("mus-93").project);
        (provenance(&s, "mus-93").maybe_ready, short)
    };
    assert_eq!(cut(true), (false, false));
    assert_eq!(cut(false), (true, true));
}

/// A spawned task goes in the column of the one it serves wherever that is, not in the first.
#[test]
fn a_spawned_task_is_in_the_column_of_the_one_it_serves() {
    let s = world(|v| {
        for root in v["graph"]["answered"]["roots"].as_array_mut().unwrap() {
            if ["mus-88", "mus-91"].contains(&root["root"].as_str().unwrap()) {
                let after = json!({"kind": "blocks", "from": "mus-88", "to": "mus-91"});
                root["links"].as_array_mut().unwrap().push(after);
            }
        }
    });
    let m = model(&s);
    let f = frontier(&m, 2, true);
    let layer = |task: &str| f.nodes[&id(task)].layer;
    assert!(layer("mus-91") > layer("mus-88"));
    assert_eq!(layer("mus-141"), layer("mus-91"));
}

/// The audit that a run awaits is beside its task: in its band and column, right under it, with
/// a mark that no `blocks` edge has. An earlier round's isn't.
#[test]
fn a_spawned_task_is_drawn_beside_the_one_it_serves() {
    let s = fixture("procedures");
    let m = model(&s);
    let f = frontier(&m, 2, true);
    let (parent, audit) = (&f.nodes[&id("mus-91")], &f.nodes[&id("mus-141")]);
    assert_eq!(audit.serves, Some(&id("mus-91")));
    assert_eq!(audit.layer, parent.layer);
    let band = |t: &str| f.bands.iter().position(|b| b.tasks.contains(&&id(t)));
    assert_eq!(band("mus-141"), band("mus-91"));
    assert!(
        !f.edges
            .iter()
            .any(|(a, b)| **a == id("mus-141") || **b == id("mus-141"))
    );
    let round_one = s.tasks.iter().find(|t| t.id == id("mus-140")).unwrap();
    let get = |id: &TaskId| s.tasks.iter().find(|t| t.id == *id);
    assert_eq!(runs::serves(round_one, get), None);

    let frame = graph(&s, 171, 90, &Options::default());
    let place = |task: &str| {
        let hot = frame.hot.iter().filter(|(area, _)| area.x > 40);
        let mut of = hot.filter(|(_, t)| *t == Target::Task(id(task)));
        of.next().map(|(area, _)| (area.x, area.y)).unwrap()
    };
    let (served, serving) = (place("mus-91"), place("mus-141"));
    // Under its two rows and the mark's.
    assert_eq!(serving, (served.0, served.1 + 3));
    let text = text_of(&frame);
    assert!(text.contains("┆ serves mus-91"), "{text}");
    for badge in ["audit 2", "decisions 1", "build 2", "ci 1"] {
        assert!(text.contains(badge), "{badge}: {text}");
    }
    // The text form lists it next, and says the same.
    let text = screen(&s, Screen::GraphText, 80, 200);
    let lines: Vec<&str> = text.lines().collect();
    let at = |what: &str| lines.iter().position(|l| l.contains(what)).unwrap();
    let served = at("◑ mus-141");
    assert_eq!(served, at("◑ mus-91") + 2, "{text}");
    assert!(lines[served + 1].contains("┆ serves mus-91"), "{text}");
}

/// A task that serves a run may follow one of its own, and have a task that serves it: each is
/// listed and drawn after the one it serves, and none is lost.
#[test]
fn a_spawned_task_with_a_run_of_its_own_keeps_what_serves_it() {
    let s = world(|v| {
        let run = task(v, "mus-91")["procedure"].clone();
        let serves = json!({"task": "mus-141", "step": "audit", "round": 2});
        task(v, "mus-141")["procedure"] = run;
        task(v, "mus-141")["procedure"]["awaits"] = json!("mus-1141");
        let mut inner = task(v, "mus-141").clone();
        inner["id"] = json!("mus-1141");
        inner["serves"] = serves;
        inner["procedure"] = Value::Null;
        v["tasks"].as_array_mut().unwrap().push(inner);
    });
    let text = screen(&s, Screen::GraphText, 80, 200);
    let at = |what: &str| text.find(what).unwrap_or_else(|| panic!("{what}: {text}"));
    assert!(at("◑ mus-91") < at("◑ mus-141"));
    assert!(at("◑ mus-141") < at("◑ mus-1141"));
    let frame = graph(&s, 171, 90, &Options::default());
    let drawn = |t: &str| {
        let mut hot = frame.hot.iter();
        hot.any(|(_, target)| *target == Target::Task(id(t)))
    };
    assert!(drawn("mus-141") && drawn("mus-1141"));
}

/// The leverage of a run at its `decision` step is yours: the indigo badge from one task on.
#[test]
fn what_your_answer_holds_up_is_said_from_one_task_on() {
    let s = world(|v| {
        let roots = v["graph"]["answered"]["roots"].as_array_mut().unwrap();
        let link = json!({"kind": "blocks", "from": "mus-95", "to": "mus-99"});
        let root = roots.iter_mut().find(|r| r["root"] == "mus-95").unwrap();
        root["links"].as_array_mut().unwrap().push(link);
    });
    let m = model(&s);
    let f = frontier(&m, 2, false);
    let node = &f.nodes[&id("mus-95")];
    assert_eq!((node.display, node.unblocks), (Display::OnYou, 1));
    let text = screen(&s, Screen::GraphText, 80, 200);
    let line = text.lines().find(|l| l.contains("◆ mus-95")).unwrap();
    assert!(line.contains("unblocks 1"), "{line}");
}

// The runs by step.

#[test]
fn the_runs_are_laid_out_by_the_step_they_are_at() {
    let s = fixture("procedures");
    let boards = runs::boards(&s);
    let titles: Vec<String> = boards.iter().map(runs::Board::title).collect();
    // A run that ended is on none: uwb has no other.
    assert_eq!(titles, ["gfs · release v1", "mus · pr v3"]);
    let columns: Vec<(String, Vec<String>)> = boards[1]
        .columns
        .iter()
        .map(|c| {
            let tasks = c.tasks.iter().map(|t| t.id.to_string()).collect();
            (c.step.clone(), tasks)
        })
        .collect();
    let want = [
        ("build", vec!["mus-92", "mus-88"]),
        ("ci", vec!["mus-93"]),
        ("audit", vec!["mus-91"]),
        ("decisions", vec!["mus-95"]),
        ("merge", vec![]),
        ("issue", vec![]),
    ];
    let want = want.map(|(step, tasks)| {
        let tasks = tasks.into_iter().map(str::to_owned).collect::<Vec<_>>();
        (step.to_owned(), tasks)
    });
    assert_eq!(columns, want);

    let frame = graph(&s, 171, 57, &by_step());
    let text = text_of(&frame);
    let head = text.lines().find(|l| l.contains("merge  none")).unwrap();
    let at = |step: &str| u16::try_from(head.find(step).unwrap()).unwrap();
    let place = |task: &str| {
        let mut hot = frame
            .hot
            .iter()
            .filter(|(_, t)| *t == Target::Task(id(task)));
        hot.next().map(|(area, _)| area.x).unwrap()
    };
    assert_eq!(place("mus-91"), at("audit  1 run"));
    assert_eq!(place("mus-95"), at("decisions  1 run"));
    assert_eq!(place("mus-92"), place("mus-88"));
    for said in [
        "7 live runs by step",
        "round 2 · 38m",
        "on you: 2 questions",
    ] {
        assert!(text.contains(said), "{said}: {text}");
    }
}

/// Its text form, on a narrow pane, without pixels and where the steps have no room for a
/// column each, says the same.
#[test]
fn the_runs_by_step_have_a_text_form() {
    let s = fixture("procedures");
    let mut texts = vec![text_of(&graph(&s, 54, 90, &by_step()))];
    let mut c = canvas(171, 57, Pixels::TextOnly);
    draw_with(&model(&s), &mut c, Screen::Graph, &by_step());
    texts.push(text_of(&c.finish()));
    let many = world(|v| {
        let steps = v["procedures"][0]["definition"]["step"]
            .as_array_mut()
            .unwrap();
        for step in steps.iter_mut() {
            if step["name"] == "issue" {
                step["next"] = json!("more-0");
            }
        }
        for n in 0..4 {
            let mut step = json!({"name": format!("more-{n}"), "kind": "record", "by": "anyone",
                                  "evidence": {}, "breach": false});
            if n < 3 {
                step["next"] = json!(format!("more-{}", n + 1));
            }
            steps.push(step);
        }
    });
    texts.push(text_of(&graph(&many, 171, 57, &by_step())));
    for text in texts {
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        let at = |what: &str| {
            let line = lines.iter().position(|l| l.starts_with(what));
            line.unwrap_or_else(|| panic!("{what}: {text}"))
        };
        assert!(at("audit  1 run") < at("◑ mus-91"), "{text}");
        assert!(at("◑ mus-91") < at("decisions  1 run"), "{text}");
        assert!(at("merge  none") < at("issue  none"), "{text}");
        assert!(
            lines[at("◑ mus-91") + 1].contains("waits on mus-141"),
            "{text}"
        );
    }
}

#[test]
fn the_runs_by_step_say_when_steps_are_not_read() {
    let unread = world(|v| v["procedures"] = json!([]));
    let text = text_of(&graph(&unread, 171, 57, &by_step()));
    assert!(text.contains("its steps aren't read"), "{text}");
    assert!(text.contains("mus-93"), "{text}");
}

/// The graph's world, which has no run, with `defined` as the procedures read of it.
fn idle(defined: Option<Vec<ProcedureView>>) -> Snapshot {
    let mut s = fixture("graph");
    let Some(Answer::Answered(read)) = &mut s.graph else {
        panic!("the fixture has its graph");
    };
    read.defined = defined;
    s
}

/// The `pr` procedure of the runs' world, which `mus` defined.
fn pr() -> ProcedureView {
    let all = fixture("procedures").procedures;
    let pr = all.into_iter().find(|p| p.project.as_str() == "mus");
    pr.expect("mus's procedure")
}

/// With no live run the view says what it lists and how a run starts, over the steps of the
/// procedures defined, a column each, in both forms.
#[test]
fn the_runs_by_step_with_no_run_say_what_they_are_and_draw_the_defined_steps() {
    let s = idle(Some(vec![pr()]));
    for (cols, rows) in [(171, 57), (54, 57)] {
        let text = text_of(&graph(&s, cols, rows, &by_step()));
        for said in [
            "no task follows a live run of a procedure",
            "by step: each live run, under the step it is at",
            "muster create TITLE --procedure pr",
            "muster procedure start ID pr",
            "mus · pr v3",
            "no runs",
        ] {
            assert!(text.contains(said), "{cols}, {said}: {text}");
        }
        assert!(!text.contains("define"), "{cols}: {text}");
    }
    let wide = text_of(&graph(&s, 171, 57, &by_step()));
    let head = wide.lines().find(|l| l.contains("build  none")).unwrap();
    let at = ["build", "ci", "audit", "decisions", "merge"]
        .map(|step| head.find(&format!("{step}  none")).unwrap());
    assert!(at.is_sorted(), "{head}");
}

/// What it says of the procedures is what was read of them: none defined, or nothing until
/// they are read.
#[test]
fn the_runs_by_step_name_no_procedure_they_have_not_read() {
    for (cols, rows) in [(171, 57), (54, 57)] {
        let none = text_of(&graph(&idle(Some(Vec::new())), cols, rows, &by_step()));
        assert!(none.contains("no procedure is defined yet"), "{none}");
        assert!(none.contains("muster procedure define FILE"), "{none}");
        assert!(none.contains("--procedure NAME"), "{none}");
        let unread = text_of(&graph(&idle(None), cols, rows, &by_step()));
        assert!(unread.contains("--procedure NAME"), "{unread}");
        assert!(!unread.contains("define"), "{unread}");
    }
}

/// Until the procedures are read, the commands name one that a run has pinned.
#[test]
fn the_runs_by_step_name_a_procedure_a_run_pinned_until_they_are_read() {
    let mut s = idle(None);
    s.procedures = vec![pr()];
    let text = text_of(&graph(&s, 171, 57, &by_step()));
    assert!(text.contains("--procedure pr"), "{text}");
}

/// The explanation scrolls with the boards, and the view draws at any size.
#[test]
fn the_runs_by_step_with_no_run_scroll_and_draw_at_any_size() {
    let mut defined: Vec<ProcedureView> = (0..6).map(|_| pr()).collect();
    for (procedure, n) in defined.iter_mut().zip(0..) {
        procedure.version = n + 1;
    }
    let s = idle(Some(defined));
    for cols in [12_u16, 13, 40, 99, 100, 132, 171, 240] {
        for rows in [3_u16, 8, 14, 57] {
            let mut c = canvas(cols, rows, Pixels::Drawn);
            let most = draw_with(&model(&s), &mut c, Screen::Graph, &by_step());
            let options = Options {
                from: most,
                ..by_step()
            };
            let text = text_of(&graph(&s, cols, rows, &options));
            if cols >= 100 && rows >= 14 {
                assert!(text.contains("mus · pr v6"), "{cols}×{rows}: {text}");
            }
        }
    }
}

/// Both forms scroll to their last run and draw at any size.
#[test]
fn the_runs_by_step_scroll_and_draw_at_any_size() {
    let s = fixture("procedures");
    for cols in [12_u16, 13, 40, 99, 100, 132, 171, 240] {
        for rows in [3_u16, 8, 14, 57] {
            let mut c = canvas(cols, rows, Pixels::Drawn);
            let most = draw_with(&model(&s), &mut c, Screen::Graph, &by_step());
            let options = Options {
                from: most,
                ..by_step()
            };
            let text = text_of(&graph(&s, cols, rows, &options));
            if cols >= 100 && rows >= 14 {
                // The last of the longest column, or of the list.
                let last = ["mus-88", "mus-95"].iter().any(|t| text.contains(t));
                assert!(last, "{cols}×{rows}, the last card: {text}");
            }
        }
    }
}

/// The graph names the key with runs and without, in both forms and in its legend, and the
/// runs name it to go back.
#[test]
fn the_graph_always_names_the_runs_by_step() {
    let last = |frame: &Frame| text_of(frame).lines().last().unwrap().to_owned();
    for s in [fixture("procedures"), fixture("graph")] {
        for cols in [54, 99, 100, 171] {
            let text = text_of(&graph(&s, cols, 57, &Options::default()));
            let row = text.lines().last().unwrap();
            assert!(row.contains(" g "), "{cols}: {row}");
            // The words of the narrow key row give way, so its text says what `g` is.
            if cols < 100 {
                assert!(text.contains("g  runs by procedure step"), "{cols}: {text}");
            }
        }
        let wide = text_of(&graph(&s, 171, 57, &Options::default()));
        assert!(
            wide.lines().last().unwrap().contains("g  by step"),
            "{wide}"
        );
        assert!(wide.contains("g  runs by procedure step"), "{wide}");
    }
    let back = last(&graph(&fixture("procedures"), 171, 57, &by_step()));
    assert!(back.contains("g  graph"), "{back}");
}

// The inbox and the debrief.

#[test]
fn a_question_and_a_breach_wait_in_the_inbox_until_they_are_seen_to() {
    let tier = |s: &Snapshot, number: u64| {
        let m = model(s);
        let Yours::Known(inbox) = Inbox::new(&m) else {
            panic!("the inbox was read");
        };
        let item = inbox.items.iter().find(|i| i.number.get() == number);
        item.map(|i| i.tier).expect("the notice")
    };
    let s = fixture("procedures");
    assert_eq!((tier(&s, 50), tier(&s, 51)), (Tier::Queue, Tier::Queue));
    let done = world(|v| {
        for q in task(v, "mus-95")["decisions"].as_array_mut().unwrap() {
            q["answer"] = json!("yes");
        }
        let t = task(v, "uwb-148");
        t["status"] = json!("closed");
        t["outcome"] = json!("done");
    });
    assert_eq!(
        (tier(&done, 50), tier(&done, 51)),
        (Tier::Record, Tier::Record)
    );
}

/// The debrief says once that a task asks you, however many questions it raised, and that a run
/// was breached; an answered question isn't there.
#[test]
fn the_debrief_ranks_what_was_asked_of_you_and_what_broke() {
    let raised = |n: u32, minutes: i64| {
        json!({"id": format!("e9{n:04}"), "task": "mus-95", "actor": {"agent": "mac:w-1"},
               "verb": "decision_raised", "at": ago(minutes),
               "after": {"decision": {"n": n, "question": "Q", "options": [], "to": "person",
                                      "by": "mac:w-1", "at": ago(minutes)}}})
    };
    let breach = json!({"id": "e99999", "task": "uwb-148", "actor": {"agent": "mac:w-1"},
        "verb": "step_breached", "at": ago(41),
        "after": {"step": "audit", "round": 1, "ended": "breached"}});
    let history = |s: &mut Snapshot, events: Vec<Value>| {
        let tasks = json!([
            {"task": "mus-95", "rev": 3, "events": events},
            {"task": "uwb-148", "rev": 3, "events": [breach.clone()]}]);
        let read = json!({"answered": {"since": ago(200), "tasks": tasks, "not_read": 0}});
        s.history = Some(serde_json::from_value(read).unwrap());
    };
    let mut s = fixture("procedures");
    history(&mut s, vec![raised(1, 60), raised(2, 33), raised(3, 20)]);
    let Yours::Known(d) = Debrief::new(&s, now()) else {
        panic!("the events were read");
    };
    let of = |rank: Rank| -> Vec<(String, String)> {
        let ranked = d.ranked.iter().filter(|c| c.rank == rank);
        ranked
            .map(|c| (c.subject.clone(), c.what.clone()))
            .collect()
    };
    let asked = of(Rank::NeedsYou);
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(
        asked[0].1.starts_with("now asks you: What does"),
        "{asked:?}"
    );
    let broke = of(Rank::WentWrong);
    assert!(
        broke
            .iter()
            .any(|(task, what)| task == "uwb-148" && what.contains("breached"))
    );
}

/// An audit that a run asked for isn't linked, so a track record takes the run's word: passed,
/// never missed; one merged around it was missed; and a run let go of has no say.
#[test]
fn a_track_record_takes_the_runs_word_for_its_audit() {
    let audited = |change: &dyn Fn(&mut Value)| {
        let s = world(|v| change(v));
        let t = s.tasks.iter().find(|t| t.id == id("mus-95")).unwrap();
        runs::audited(&s.tasks, t)
    };
    assert_eq!(audited(&|_| {}), Some(true));
    let unaudited = |v: &mut Value| {
        let evidence = &mut task(v, "mus-95")["procedure"]["evidence"];
        evidence.as_object_mut().unwrap().remove("audit");
    };
    assert_eq!(audited(&unaudited), Some(false));
    let detached = |v: &mut Value| task(v, "mus-95")["procedure"]["ended"] = json!("detached");
    assert_eq!(audited(&detached), None);
    assert_eq!(
        audited(&|v| task(v, "mus-95")["procedure"] = Value::Null),
        None
    );
}

/// Blocked on you while its run waits for CI, a task is blocked: the run asks you nothing there.
#[test]
fn a_task_blocked_on_you_at_another_gate_is_not_said_to_wait_for_an_answer_there() {
    let s = world(|v| {
        let t = task(v, "mus-93");
        t["status"] = json!("blocked");
        t["blocked"] = json!({"on": "person", "reason": "which key?", "since": ago(5)});
    });
    for cols in [171, 54] {
        let text = detail(&s, "mus-93", cols, 57);
        assert!(text.contains("blocked on you"), "{text}");
        assert!(!text.contains("waits for your answer"), "{text}");
    }
    let asked = detail(&fixture("procedures"), "mus-95", 171, 57);
    assert!(
        asked.contains("waits for your answer at decisions 1"),
        "{asked}"
    );
}

/// Of a breached task's `step` notices, only the breach's waits in the inbox: it is the run's
/// last, and the moves before it are records.
#[test]
fn the_steps_before_a_breach_do_not_wait_in_the_inbox() {
    let mut v = serde_json::to_value(fixture("procedures")).unwrap();
    let notices = v["you"]["inbox"]["answered"]["notices"]
        .as_array_mut()
        .unwrap();
    let mut before = notices.iter().find(|n| n["number"] == 51).unwrap().clone();
    before["number"] = json!(49);
    before["created_at"] = ago(78);
    before["summary"] = json!("uwb-148: pr: ci → audit (head c51d2e0)");
    notices.push(before);
    notices.sort_by_key(|n| n["number"].as_u64());
    let tier = |v: &Value, number: u64| {
        let s: Snapshot = serde_json::from_value(v.clone()).unwrap();
        let m = model(&s);
        let Yours::Known(inbox) = Inbox::new(&m) else {
            panic!("the inbox was read");
        };
        let item = inbox.items.iter().find(|i| i.number.get() == number);
        item.map(|i| i.tier).expect("the notice")
    };
    assert_eq!(tier(&v, 49), Tier::Record);
    assert_eq!(tier(&v, 51), Tier::Queue);
    // A move the server told of late, after the report that broke the run, is still no breach.
    let notices = |v: &mut Value, change: &dyn Fn(&mut Vec<Value>)| {
        change(
            v["you"]["inbox"]["answered"]["notices"]
                .as_array_mut()
                .unwrap(),
        );
    };
    let mut late = v.clone();
    notices(&mut late, &|all| {
        let told = all.iter_mut().find(|n| n["number"] == 49).unwrap();
        told["created_at"] = ago(41);
    });
    assert_eq!(tier(&late, 49), Tier::Record);
    // Nor is the last of a page that ends before the breach's.
    notices(&mut v, &|all| all.retain(|n| n["number"] != 51));
    assert_eq!(tier(&v, 49), Tier::Record);
}

/// A step's name may be longer than a task's box on the graph: it is cut to it, its round kept.
#[test]
fn a_long_step_name_stays_in_its_tasks_box() {
    let name = "acceptance-testing-on-device";
    let s = world(|v| {
        let t = task(v, "mus-93");
        t["procedure"]["step"] = json!(name);
        t["procedure"]["rounds"] = json!({"build": 1, name: 1});
    });
    for cols in [100_u16, 120, 134, 171, 240] {
        let options = Options::default();
        let frame = graph(&s, cols, 57, &options);
        let of = Target::Task(id("mus-93"));
        let (area, _) = frame.hot.iter().find(|(_, t)| *t == of).unwrap();
        let row = area.y + 1;
        let text = |from: u16, to: u16| -> String {
            (from..to).map(|x| frame.cells[(x, row)].symbol()).collect()
        };
        let inside = text(area.x, area.right());
        assert!(inside.trim_end().ends_with(" 1"), "{cols}: {inside:?}");
        assert!(inside.contains("accept"), "{cols}: {inside:?}");
        let before = text(area.x.saturating_sub(4), area.x);
        assert!(before.trim().is_empty(), "{cols}: {before:?}");
    }
}

/// A deferral's end that goes beside the step has its place kept: the name gives way to it, and
/// neither leaves the box.
#[test]
fn a_long_step_name_leaves_room_for_when_a_deferral_ends() {
    let name = "acceptance-testing-on-device";
    // An id with no room beside it for the date.
    let long = "fieldinstrument-15000000";
    let end = now() + SignedDuration::from_hours(24 * 40);
    let s = world(|v| {
        let named = v.to_string().replace("\"mus-93\"", &format!("\"{long}\""));
        *v = serde_json::from_str(&named).unwrap();
        let mut definition = v["procedures"][0].clone();
        definition["project"] = json!("fieldinstrument");
        v["procedures"].as_array_mut().unwrap().push(definition);
        let t = task(v, long);
        t["defer_until"] = json!(end.to_string());
        t["procedure"]["step"] = json!(name);
        t["procedure"]["rounds"] = json!({"build": 1, name: 1});
    });
    let mut beside = 0;
    for cols in 100_u16..=240 {
        let frame = graph(&s, cols, 57, &Options::default());
        let of = Target::Task(id(long));
        let (area, _) = frame.hot.iter().find(|(_, t)| *t == of).unwrap();
        let text = |row: u16, from: u16, to: u16| -> String {
            (from..to).map(|x| frame.cells[(x, row)].symbol()).collect()
        };
        let row = area.y + 1;
        let inside = text(row, area.x, area.right());
        assert!(inside.trim_end().ends_with(" 1"), "{cols}: {inside:?}");
        let before = text(row, area.x.saturating_sub(4), area.x);
        assert!(before.trim().is_empty(), "{cols}: {before:?}");
        let above = text(area.y, area.x, area.right());
        assert!(
            above.contains("01-17") != inside.contains("01-17"),
            "{cols}: {above:?} {inside:?}"
        );
        beside += usize::from(inside.contains("01-17"));
    }
    assert!(beside > 0, "no width puts it beside the step");
}

/// Every row of a run opens its task on a click, in the columns and in the list.
#[test]
fn a_click_on_any_row_of_a_run_opens_its_task() {
    let s = fixture("procedures");
    for (cols, rows) in [(171, 3), (54, 2)] {
        let frame = graph(&s, cols, 57, &by_step());
        for run in ["mus-88", "mus-91", "mus-93", "mus-95", "gfs-209"] {
            let opens = Target::Task(id(run));
            let hot = frame.hot.iter().filter(|(_, t)| *t == opens).count();
            assert_eq!(hot, rows, "{run} at {cols}");
        }
    }
}

/// A run put off with its task is meant to sit.
#[test]
fn the_horizon_leaves_out_a_run_whose_task_is_deferred() {
    let s = world(|v| task(v, "mus-93")["defer_until"] = ago(-600));
    let m = model(&s);
    let sits = m.horizon.iter().any(|c| c.what.contains("at ci 1 for"));
    assert!(!sits, "{:?}", m.horizon);
}

/// "You can leave for" counts to what is coming, not to a run that sits now.
#[test]
fn the_all_clear_counts_to_what_is_coming_past_a_run_that_sits() {
    let mut v = serde_json::to_value(fixture("all-clear")).unwrap();
    let from = serde_json::to_value(fixture("procedures")).unwrap();
    let runs = from["tasks"].as_array().unwrap().iter();
    let sits = runs.clone().find(|t| t["id"] == "mus-93").unwrap().clone();
    v["procedures"] = from["procedures"].clone();
    let tasks = v["tasks"].as_array_mut().unwrap();
    tasks.retain(|t| t["id"] != "mus-93");
    tasks.push(sits);
    let s: Snapshot = serde_json::from_value(v).unwrap();
    let wide = screen(&s, Screen::Overview, 171, 57);
    let next = wide.lines().find(|l| l.contains("next known")).unwrap();
    assert!(!next.contains("mus-93"), "{next}");
}

/// A closed task that followed a run has no missed audit, though its notes name a pull request
/// and no audit is linked to it; the same task without its run has one.
#[test]
fn only_a_task_with_no_run_can_miss_its_audit() {
    let from = serde_json::to_value(fixture("procedures")).unwrap();
    let tasks = from["tasks"].as_array().unwrap();
    let done = tasks.iter().find(|t| t["id"] == "mus-90").unwrap();
    let missed = |run: bool| {
        let mut v = serde_json::to_value(fixture("task-detail")).unwrap();
        let details = v["dossiers"]["details"].as_array_mut().unwrap();
        let read = details.iter_mut().find(|d| d["task"]["id"] == "mus-74");
        let read = read.expect("mus-74 in full");
        let links = read["links"].as_array_mut().unwrap();
        links.retain(|l| l["from"] != "mus-80");
        if run {
            read["task"]["procedure"] = done["procedure"].clone();
        }
        let listed = read["task"].clone();
        *task(&mut v, "mus-74") = listed;
        let s: Snapshot = serde_json::from_value(v).unwrap();
        provenance(&s, "mus-74").missed_audit
    };
    assert_eq!((missed(false), missed(true)), (true, false));
}

/// A task blocked on something outside, with a question for you, asks you the question: the
/// queue in full gives no block on you for it.
#[test]
fn the_whole_queue_gives_only_a_block_on_you() {
    let s = world(|v| {
        let t = task(v, "mus-93");
        t["status"] = json!("blocked");
        t["blocked"] =
            json!({"on": "external", "reason": "the vendor's API is down", "since": ago(5)});
        t["decisions"] = json!([{"n": 1, "question": "Wait for it?", "options": [], "to": "person",
                                 "by": "mac:w-1", "at": ago(5)}]);
    });
    let text = queue(&s, 171, 57)
        .iter()
        .map(text_of)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("“Wait for it?”"), "{text}");
    assert!(!text.contains("the vendor's API is down"), "{text}");
}

/// A question's Markdown is set as its writer wrote it: a list's items a line each, in the
/// column the question starts in. A block says who held the task last, not who blocked it.
#[test]
fn the_whole_queue_sets_markdown_and_says_who_held_a_blocked_task() {
    let s = world(|v| {
        let t = task(v, "mus-93");
        t["decisions"] = json!([{"n": 1, "question": "Which of:\n\n- keep `a`\n- drop it",
                                 "options": [], "to": "person", "by": "mac:w-1", "at": ago(5)}]);
        let t = task(v, "uwb-142");
        t["blocked"]["reason"] = json!("Either:\n\n1. measure\n2. wait");
        t["last_claim"]["agent"] = json!("mac:w-9");
    });
    for (cols, rows) in [(171, 57), (54, 57)] {
        let frames = queue(&s, cols, rows);
        let text = frames.iter().map(text_of).collect::<Vec<_>>().join("\n");
        let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
        for said in [
            "    “Which of:",
            "     • keep a",
            "     • drop it”",
            "    “Either:",
            "     1. measure",
            "     2. wait”",
        ] {
            assert!(lines.contains(&said), "{said:?} at {cols}x{rows}: {text}");
        }
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains("blocked --on person · 1h04m · last held by mac:w-9"),
            "{text}"
        );
        assert!(!flat.contains("mac:w-9 blocked"), "{text}");
    }
}

/// A frame sets again only the items that changed: Markdown is what makes a long queue slow.
#[test]
fn the_whole_queue_sets_an_item_again_only_when_it_changes() {
    let ask = |n: usize, question: &str| {
        let question = question.to_owned();
        world(move |v| {
            for t in v["tasks"].as_array_mut().unwrap().iter_mut().take(30) {
                t["decisions"] = json!([{"n": 1, "question": "Which?", "options": [],
                                         "to": "person", "by": "mac:w-1", "at": ago(5)}]);
            }
            v["tasks"][n]["decisions"][0]["question"] = json!(question);
        })
    };
    let mut layout = screens::queue::Layout::default();
    let mut drawn_at = |s: &Snapshot, cols: u16, scroll: u16, later: i64| {
        let mut c = canvas(cols, 57, Pixels::Drawn);
        let m = Model::new(s, now() + SignedDuration::from_mins(later), TimeZone::UTC);
        let before = layout.builds();
        screens::queue::draw_with(&m, &mut c, Screen::Overview, false, scroll, &mut layout);
        let kept = text_of(&c.finish());
        let mut c = canvas(cols, 57, Pixels::Drawn);
        screens::queue::draw(&m, &mut c, Screen::Overview, false, scroll);
        assert_eq!(kept, text_of(&c.finish()), "as laid out afresh");
        (layout.builds() - before, m.needs_you.len())
    };
    let first = ask(3, "Which?");
    // A minute later, each says a new age.
    let (set, all) = drawn_at(&first, 171, 0, 0);
    assert_eq!(drawn_at(&first, 171, 0, 1).0, all as u64);
    let mut drawn = |s: &Snapshot, cols: u16, scroll: u16| drawn_at(s, cols, scroll, 1);
    assert_eq!(set, all as u64);
    assert_eq!(drawn(&first, 171, 9).0, 0, "a scroll sets nothing");
    assert_eq!(drawn(&ask(3, "What now?"), 171, 9).0, 1);
    assert_eq!(drawn(&ask(3, "What now?"), 54, 9).0, all as u64);
}

/// What is kept between frames never shows: whatever changes, the queue is drawn, and clicked,
/// as if laid out afresh, at any scroll.
#[test]
fn the_whole_queue_kept_between_frames_is_as_laid_out_afresh() {
    // Three days and a bit reads the same a minute later; five minutes doesn't.
    const OLD: i64 = 3 * 24 * 60 + 30;
    let asks = |ages: &'static [i64], blocked: Option<i64>, busy: bool| {
        world(move |v| {
            for t in v["tasks"].as_array_mut().unwrap() {
                t["decisions"] = json!([]);
                if t["status"] == "blocked" && t["id"] != "uwb-142" {
                    t["status"] = json!("open");
                    t["blocked"] = Value::Null;
                }
            }
            let ask = |(n, age): (usize, &i64)| {
                json!({"n": n + 1, "question": "Run `a`, or:\n\n```\nb\n```", "options": [],
                       "to": "person", "by": "box:w-1", "at": ago(*age)})
            };
            let asked: Vec<Value> = ages.iter().enumerate().map(ask).collect();
            task(v, "uwb-142")["decisions"] = json!(asked);
            task(v, "mus-92")["decisions"] = json!(asked);
            let t = task(v, "uwb-142");
            if let Some(age) = blocked {
                t["blocked"]["since"] = ago(age);
            } else {
                t["status"] = json!("open");
                t["blocked"] = Value::Null;
            }
            if busy {
                v["busy_notes"] = json!({"uwb-142": ago(3)});
            }
        })
    };
    let two = asks(&[OLD, 5], Some(OLD), false);
    let block = asks(&[OLD], Some(5), false);
    let busy = asks(&[OLD], Some(5), true);
    let fewer = asks(&[], Some(OLD), false);
    let none = asks(&[], None, false);
    let mut layout = screens::queue::Layout::default();
    let (vivid, quiet) = (Style::Vivid, Style::Quiet);
    for (step, (s, later, style)) in [
        (&two, 0, vivid),
        (&two, 1, vivid),
        (&two, 1, quiet),
        (&block, 1, quiet),
        (&block, 2, quiet),
        (&busy, 2, quiet),
        (&fewer, 2, quiet),
        (&none, 2, quiet),
        (&two, 2, vivid),
    ]
    .into_iter()
    .enumerate()
    {
        let m = Model::new(s, now() + SignedDuration::from_mins(later), TimeZone::UTC);
        let canvas = |rows| {
            Canvas::new(
                54,
                rows,
                Theme::new(Mode::Dark).styled(style),
                Pixels::Drawn,
            )
        };
        // The items' height, and so a pane one line too short for them.
        let mut c = canvas(12);
        let most = screens::queue::draw(&m, &mut c, Screen::Overview, false, 0);
        for (rows, scroll) in [
            (12, 0),
            (12, most),
            (12, u16::MAX),
            (12 + most - most.min(1), 0),
        ] {
            let mut c = canvas(rows);
            let kept =
                screens::queue::draw_with(&m, &mut c, Screen::Overview, false, scroll, &mut layout);
            let shown = c.finish();
            let mut c = canvas(rows);
            let fresh = screens::queue::draw(&m, &mut c, Screen::Overview, false, scroll.min(most));
            let afresh = c.finish();
            let at = format!("step {step}, {rows} rows from {scroll}");
            assert_eq!(kept, fresh, "{at}");
            assert_eq!(shown.cells, afresh.cells, "{at}: {}", text_of(&shown));
            assert_eq!(shown.hot, afresh.hot, "{at}");
            if rows == 12 && scroll > 0 && most > 0 {
                let text = text_of(&shown);
                let last = text.lines().nth(usize::from(rows) - 2).unwrap();
                assert!(
                    last.contains("holding "),
                    "the last line ends the pane: {text}"
                );
            }
            // One line too long is too long: the keys that page are there.
            let pages = shown.hot.iter().any(|(_, t)| *t == Target::Key('f'));
            assert_eq!(pages, kept > 0, "{at}");
        }
    }
}
