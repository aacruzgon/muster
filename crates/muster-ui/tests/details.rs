//! Task detail (05) and agent detail (06): the rules behind what they say, from the
//! `task-detail` and `agent-detail` fixtures, and their text twins.

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use muster_api::NoteView;
use muster_core::TaskId;
use muster_ui::Render;
use muster_ui::agent_detail::AgentDetail;
use muster_ui::canvas::{Canvas, Pixels};
use muster_ui::focus::{self, Focus, Role};
use muster_ui::graphic::{CellSize, Rung};
use muster_ui::model::{DrawnAt, Model, STALE_AFTER};
use muster_ui::provenance::Provenance;
use muster_ui::screens::Screen;
use muster_ui::snapshot::Snapshot;
use muster_ui::theme::{Mode, Style, Theme};

#[expect(dead_code, reason = "tests/golden.rs uses the rest")]
mod common;

use common::{fixture, orchestrated_by};

fn id(text: &str) -> TaskId {
    text.parse().unwrap()
}

fn provenance(s: &Snapshot, task: &str) -> Provenance {
    let m = Model::new(s, s.taken_at, TimeZone::UTC);
    Provenance::new(&m, &id(task)).expect("in the task list")
}

fn agent(s: &Snapshot, name: &str) -> AgentDetail {
    let m = Model::new(s, s.taken_at, TimeZone::UTC);
    AgentDetail::new(&m, &name.parse().unwrap())
}

/// A note by `author` on `task`'s full read, at `at`.
fn add_note(s: &mut Snapshot, task: &str, author: &str, at: Timestamp) {
    let d = s
        .dossiers
        .as_mut()
        .unwrap()
        .details
        .iter_mut()
        .find(|d| d.task.id == id(task))
        .unwrap();
    d.notes.get_or_insert_with(Vec::new).push(NoteView {
        task: id(task),
        author: author.parse().unwrap(),
        kind: serde_json::from_value(serde_json::json!("progress")).unwrap(),
        body: "pushed one more commit".to_owned(),
        created_at: at,
        source: None,
        withheld: false,
    });
}

/// The screen's text, as a pane without graphics shows it.
fn text(s: &Snapshot, focus: Focus, cols: u16) -> String {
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
    let mut canvas = Canvas::new(
        render.cols,
        render.rows,
        Theme::new(render.mode),
        Pixels::TextOnly,
    );
    muster_ui::draw(&render, &model, &mut canvas);
    let frame = canvas.finish();
    (0..frame.cells.area.height)
        .map(|row| {
            (0..frame.cells.area.width)
                .map(|col| frame.cells[(col, row)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_close_with_its_audit_climbs_four_rungs_and_the_worker_vouches_for_the_pr() {
    let s = fixture("task-detail");
    let p = provenance(&s, "mus-74");
    assert_eq!(
        p.rungs,
        [
            Rung::Done,
            Rung::Done,
            Rung::Said,
            Rung::Unrecorded,
            Rung::Done,
            Rung::Unrecorded,
            Rung::Done
        ]
    );
    assert_eq!((p.evidence(), p.said(), p.unrecorded()), (4, 1, 2));
    assert_eq!(p.pr.map(|(n, _)| n), Some(66));
    let audit = p.audit().expect("its audit");
    assert_eq!(audit.task, id("mus-80"));
    assert!(audit.passed() && !audit.stale(), "{audit:?}");
    assert!(!p.missed_audit && !p.before_audits);
    // Its close time is the audit's `closed` event, not its last change (a note 20 s on).
    assert_eq!(
        audit.closed_at.map(|t| t.to_string()).as_deref(),
        Some("2026-12-08T16:05:00Z")
    );
    // Acceptance: the report of a close done claims each criterion; none is verified.
    assert_eq!(p.criteria.len(), 5);
    assert!(p.criteria.iter().all(|c| c.claimed));
}

/// The task detail names the creator, in both forms, also when its `created` event wasn't read,
/// and names none for a task that has none recorded.
#[test]
fn the_task_detail_names_who_created_it() {
    let mut s = fixture("task-detail");
    let said = "created by mac:orch-ad";
    for cols in [48, 200] {
        let shown = text(&s, Focus::Task(id("mus-74")), cols);
        assert!(shown.contains(said), "{cols}: {shown}");
    }
    read_mut(&mut s, "mus-74").events = Some(Vec::new());
    let first = provenance(&s, "mus-74").steps[0].clone();
    assert_eq!((&*first.what, &*first.who), ("created", "mac:orch-ad"));

    let mut old = task_json(&s, "mus-74");
    old.as_object_mut().unwrap().remove("created_by");
    put_task(&mut s, old.clone());
    read_mut(&mut s, "mus-74").task = serde_json::from_value(old).unwrap();
    assert_eq!(provenance(&s, "mus-74").steps[0].who, "");
    for cols in [48, 200] {
        let shown = text(&s, Focus::Task(id("mus-74")), cols);
        assert!(!shown.contains("created by"), "{cols}: {shown}");
    }
}

/// An import's `created` event names the importer, who isn't the creator: the chain names the
/// creator the import kept, or nobody, and who imported it beside it. At 130 columns the
/// header has no room for the creator's chip, so the chain is all that says it.
#[test]
fn an_imported_task_is_not_created_by_its_importer() {
    let mut s = fixture("task-detail");
    let mut task = task_json(&s, "mus-74");
    task["created_by"] = "debian:opener".into();
    let events = read_mut(&mut s, "mus-74").events.as_mut().unwrap();
    let after = events[0].after.as_mut().unwrap();
    after["imported"] = true.into();
    for creator in ["debian:opener", ""] {
        if creator.is_empty() {
            task.as_object_mut().unwrap().remove("created_by");
        }
        put_task(&mut s, task.clone());
        read_mut(&mut s, "mus-74").task = serde_json::from_value(task.clone()).unwrap();
        let first = provenance(&s, "mus-74").steps[0].clone();
        assert_eq!(
            (&*first.what, &*first.who, &*first.detail),
            ("created", creator, "imported by mac:orch-ad")
        );
        let shown = text(&s, Focus::Task(id("mus-74")), 130);
        assert!(!shown.contains("created by"), "{shown}");
        assert_eq!(shown.contains("debian:opener"), !creator.is_empty());
        assert!(shown.contains("imported by mac:orch-ad"), "{shown}");
    }
    // The longest importer is cut, and never drawn over the step's name.
    let longest = format!("{}:{}", "m".repeat(32), "n".repeat(48));
    let events = read_mut(&mut s, "mus-74").events.as_mut().unwrap();
    events[0].actor = muster_api::ActorView::Agent(longest.parse().unwrap());
    let shown = text(&s, Focus::Task(id("mus-74")), 130);
    assert!(shown.contains("● created imported by mmm"), "{shown}");
}

#[test]
fn the_claims_show_the_lapse_and_the_revival() {
    let s = fixture("task-detail");
    let p = provenance(&s, "mus-74");
    let ends: Vec<(&str, bool)> = p.claims.iter().map(|c| (c.end, c.revived)).collect();
    assert_eq!(ends, [("expired", false), ("closed", true)]);
    assert_eq!(p.lapsed, SignedDuration::from_mins(17));
    assert_eq!(p.held, SignedDuration::from_mins(111 + 84));
    // The lapse is a span of the lane, and the expiry a mark on it.
    assert!(
        p.lane
            .spans
            .iter()
            .any(|(_, _, k)| *k == muster_ui::graphic::SpanKind::Lapsed)
    );
}

/// A live view draws an open task's lane to the end of the minute, and still names no time
/// that hasn't come.
#[test]
fn a_live_tasks_lane_ends_now_in_words() {
    let s = fixture("task-detail");
    let now = s.taken_at;
    let drawn_at = DrawnAt::minute_of(now);
    let m = Model::drawn(&s, now, drawn_at, TimeZone::UTC, STALE_AFTER);
    let p = Provenance::new(&m, &id("mus-88")).expect("in the task list");
    assert_eq!(p.lane.to, Some(drawn_at.to), "an open task's");
    assert_eq!(m.clock(drawn_at.to), "17:43");
    for text_form in [false, true] {
        let mut c = Canvas::new(182, 60, Theme::new(Mode::Dark), Pixels::TextOnly);
        let task = id("mus-88");
        muster_ui::screens::task::draw(&m, &mut c, Screen::Overview, &task, text_form, 0);
        let cells = c.finish().cells;
        let mut text = String::new();
        for cell in cells.content() {
            text.push_str(cell.symbol());
        }
        assert!(text.contains("17:42"), "{text_form}");
        assert!(!text.contains("17:43"), "{text_form}");
    }
}

/// The task `id` of `s`'s list, as JSON, to make a variant from.
fn task_json(s: &Snapshot, task: &str) -> serde_json::Value {
    serde_json::to_value(s.tasks.iter().find(|t| t.id == id(task)).unwrap()).unwrap()
}

/// Puts `task` (JSON) in `s`'s list, in place of the task with its id.
fn put_task(s: &mut Snapshot, task: serde_json::Value) {
    let t: muster_api::TaskView = serde_json::from_value(task).unwrap();
    s.tasks.retain(|o| o.id != t.id);
    s.tasks.push(t);
}

/// `task`'s full read in `s`.
fn read_mut<'a>(s: &'a mut Snapshot, task: &str) -> &'a mut muster_api::TaskDetail {
    s.dossiers
        .as_mut()
        .unwrap()
        .details
        .iter_mut()
        .find(|d| d.task.id == id(task))
        .unwrap()
}

/// Links audit `audit` to `task`, as the audit procedure does.
fn link(s: &mut Snapshot, audit: &str, task: &str) {
    read_mut(s, task).links.push(
        serde_json::from_value(serde_json::json!({
            "kind": "relates_to", "from": audit, "to": task
        }))
        .unwrap(),
    );
}

#[test]
fn work_by_its_holder_after_the_audit_makes_the_audit_stale_and_others_dont() {
    let mut s = fixture("task-detail");
    // The audit closed at 16:05:00 (its event); a note at 16:05:20 is its last change.
    let closed = "2026-12-08T16:05:00Z".parse::<Timestamp>().unwrap();
    // The orchestrator's note after the audit (a merge, say) is not work on the change.
    add_note(
        &mut s,
        "mus-74",
        "mac:orch-ad",
        closed + SignedDuration::from_mins(2),
    );
    let p = provenance(&s, "mus-74");
    assert!(!p.audit().unwrap().stale());
    // Nor is the holder's note after the task closed (16:12).
    add_note(
        &mut s,
        "mus-74",
        "mac:k11-contract",
        closed + SignedDuration::from_mins(9),
    );
    let p = provenance(&s, "mus-74");
    assert!(!p.audit().unwrap().stale(), "{:?}", p.audit());
    assert_eq!(p.rungs[4], Rung::Done);
    // A note by the task's holder between the audit's close and the task's is, even
    // before the audit's last change: the audit may not cover what merged.
    add_note(
        &mut s,
        "mus-74",
        "mac:k11-contract",
        closed + SignedDuration::from_secs(10),
    );
    let p = provenance(&s, "mus-74");
    assert!(p.audit().unwrap().stale());
    assert_eq!(p.audit().unwrap().after, 1);
    assert_eq!(p.rungs[4], Rung::Stale);
    assert_eq!(p.evidence(), 3);
    assert!(
        p.steps
            .iter()
            .any(|st| st.what.contains("may not cover the merged head"))
    );
    // The text twin says so in words and marks the rung apart from one not reached.
    let page = text(&s, Focus::Task(id("mus-74")), 60);
    assert!(page.contains("■■◌╌▲╌■"), "{page}");
    assert!(page.contains("may not cover the merged head"), "{page}");
}

#[test]
fn an_audit_that_did_not_pass_is_never_stale() {
    let mut s = fixture("task-detail");
    let mut audit = task_json(&s, "mus-80");
    audit["outcome"] = serde_json::json!("wont_fix");
    put_task(&mut s, audit);
    let closed = "2026-12-08T16:05:00Z".parse::<Timestamp>().unwrap();
    add_note(
        &mut s,
        "mus-74",
        "mac:k11-contract",
        closed + SignedDuration::from_mins(1),
    );
    let p = provenance(&s, "mus-74");
    let a = p.audit().unwrap();
    assert!(!a.passed() && !a.stale() && a.after == 1, "{a:?}");
    assert_eq!(p.rungs[4], Rung::Todo);
    let page = text(&s, Focus::Task(id("mus-74")), 171);
    assert!(!page.contains("audit may be stale"), "{page}");
    assert!(page.contains("audit mus-80 closed wont_fix"), "{page}");
}

#[test]
fn audits_are_the_linked_audit_tasks_not_pull_request_numbers() {
    let mut s = fixture("task-detail");
    // Another task's audit names the same pull request in its title: not linked, not ours.
    let mut other = task_json(&s, "mus-80");
    other["id"] = serde_json::json!("mus-99");
    other["created_at"] = serde_json::json!("2026-12-08T16:30:00Z");
    other["updated_at"] = serde_json::json!("2026-12-08T16:40:00Z");
    put_task(&mut s, other);
    let p = provenance(&s, "mus-74");
    assert_eq!(p.audits.len(), 1);
    assert_eq!(p.audit().unwrap().task, id("mus-80"));
    // Unlinked, the audit titled `Audit PR #66` isn't this task's: a missed audit.
    read_mut(&mut s, "mus-74")
        .links
        .retain(|l| l.from != id("mus-80"));
    let p = provenance(&s, "mus-74");
    assert!(p.audit().is_none());
    assert!(p.missed_audit && !p.before_audits);
    assert_eq!(p.rungs[4], Rung::Todo);
    assert!(text(&s, Focus::Task(id("mus-74")), 171).contains("missed audit"));
}

#[test]
fn a_re_audit_is_the_newest_linked_audit_task() {
    let mut s = fixture("task-detail");
    // A re-audit, created after the first and still claimed.
    let mut again = task_json(&s, "mus-80");
    again["id"] = serde_json::json!("mus-99");
    again["title"] = serde_json::json!("Audit PR #66: re-audit");
    again["status"] = serde_json::json!("in_progress");
    again["created_at"] = serde_json::json!("2026-12-08T16:20:00Z");
    again["updated_at"] = serde_json::json!("2026-12-08T16:21:00Z");
    again["claim"] = serde_json::json!({
        "agent": "debian:pr66-audit", "epoch": 1,
        "claimed_at": "2026-12-08T16:21:00Z", "lease_until": "2099-01-01T00:00:00Z"
    });
    for k in ["outcome", "report", "last_claim"] {
        again.as_object_mut().unwrap().remove(k);
    }
    put_task(&mut s, again);
    link(&mut s, "mus-99", "mus-74");
    let p = provenance(&s, "mus-74");
    let ids: Vec<String> = p.audits.iter().map(|a| a.task.to_string()).collect();
    assert_eq!(ids, ["mus-80", "mus-99"]);
    assert_eq!(p.audit().unwrap().task, id("mus-99"));
    assert_eq!(p.rungs[4], Rung::Current);
    assert!(
        p.steps.iter().any(|st| st.what.contains("an earlier head")),
        "{:?}",
        p.steps
    );
}

#[test]
fn a_close_from_before_audit_tasks_began_has_no_audit_recorded() {
    let mut s = fixture("task-detail");
    read_mut(&mut s, "mus-74")
        .links
        .retain(|l| l.from != id("mus-80"));
    // Every audit task created after mus-74 closed (16:12).
    let audits: Vec<String> = s
        .tasks
        .iter()
        .filter(|t| focus::role(t) == Role::Auditor)
        .map(|t| t.id.to_string())
        .collect();
    for a in &audits {
        let mut t = task_json(&s, a);
        t["created_at"] = serde_json::json!("2026-12-08T17:00:00Z");
        put_task(&mut s, t);
    }
    let p = provenance(&s, "mus-74");
    assert!(p.before_audits && !p.missed_audit, "{:?}", p.audits);
    assert_eq!(p.rungs[4], Rung::Unrecorded);
    assert_eq!(p.unrecorded_names(), "CI, audit, merge");
    let page = text(&s, Focus::Task(id("mus-74")), 171);
    assert!(page.contains("no audit recorded"), "{page}");
    assert!(!page.contains("missed audit"), "{page}");
}

#[test]
fn without_a_full_read_the_screen_says_how_much_it_read() {
    let mut s = fixture("task-detail");
    s.dossiers = None;
    let p = provenance(&s, "mus-74");
    assert!(matches!(
        p.story,
        muster_ui::provenance::Story::Partial { .. }
    ));
    let page = text(&s, Focus::Task(id("mus-74")), 171);
    assert!(page.contains("read when it opens"), "{page}");
}

#[test]
fn the_task_twin_keeps_the_reading_order() {
    let s = fixture("task-detail");
    let page = text(&s, Focus::Task(id("mus-74")), 60);
    let order = [
        "mus-74",
        "evidence",
        "2 not recorded (CI,",
        "BRIEF",
        "ACCEPTANCE",
        "PROVENANCE",
        "lease expired",
        "REPORT",
        "NOTES",
        "LINKS",
        "CLAIMS",
        "COST",
        "LANE",
        "SOURCES",
    ];
    let mut at = 0;
    for word in order {
        let found = page[at..]
            .find(word)
            .unwrap_or_else(|| panic!("{word} after {at}:\n{page}"));
        at += found;
    }
    assert!(page.contains("@mus-74"));
}

#[test]
fn an_agents_plan_is_its_newest_task_list_and_its_own_word() {
    let s = fixture("agent-detail");
    let d = agent(&s, "mac:r4-notifier");
    let plan = d.plan.as_ref().expect("a plan");
    assert_eq!((plan.done(), plan.steps.len()), (3, 6));
    assert_eq!(d.role, Role::Worker);
    assert_eq!(
        d.make.as_ref().map(focus::Make::words).as_deref(),
        Some("claude · opus 5.5")
    );
}

#[test]
fn supervision_counts_from_the_claim_and_the_orchestrators_last_act() {
    let s = fixture("agent-detail");
    let d = agent(&s, "mac:r4-notifier");
    let t = d.touch.as_ref().expect("it holds a claim");
    // No person acted since the claim, 161 minutes ago.
    assert_eq!(t.human, None);
    assert_eq!(t.since_human, SignedDuration::from_mins(161));
    assert_eq!(
        t.orchestrator.as_ref().map(ToString::to_string).as_deref(),
        Some("mac:orch-ad")
    );
    assert!(t.orchestrated.is_some());
    // The orchestrator: the agent with no launcher that answered its question, 15:23.
    assert_eq!(
        t.orchestrated.map(|at| at.to_string()).as_deref(),
        Some("2026-12-08T15:23:00Z")
    );
    // The tolerance is learned from the record's closed runs read in full: 111, 120,
    // 160, 250 (mus-63, cut by a person's note at 50 min), 360 and 420 minutes; the
    // median of six is the lower middle.
    let (tolerance, runs) = t.tolerance.expect("enough runs");
    assert_eq!(runs, 6);
    assert_eq!(tolerance, SignedDuration::from_mins(160));
}

#[test]
fn the_recorded_orchestrator_is_named_and_only_its_acts_count() {
    let touch = |s: &Snapshot| agent(s, "mac:r4-notifier").touch.unwrap();
    let twin = |s: &Snapshot| text(s, Focus::Agent("mac:r4-notifier".parse().unwrap()), 200);
    let named = |s: &Snapshot| touch(s).orchestrator.map(|o| o.to_string());
    // None recorded: the guess, the last non-holder with no launcher to act.
    let guessed = orchestrated_by(None);
    assert!(!touch(&guessed).recorded);
    assert_eq!(named(&guessed).as_deref(), Some("mac:m-ui-polish3"));
    let text = twin(&guessed);
    assert!(text.contains("a non-holder with no launcher"), "{text}");

    // Recorded: its own last act, at 15:23, whoever else acted since.
    let exact = orchestrated_by(Some("mac:orch-ad"));
    let t = touch(&exact);
    assert!(t.recorded);
    assert_eq!(named(&exact).as_deref(), Some("mac:orch-ad"));
    assert_eq!(
        t.orchestrated.map(|at| at.to_string()).as_deref(),
        Some("2026-12-08T15:23:00Z")
    );
    let text = twin(&exact);
    assert!(text.contains("the one its launcher recorded"), "{text}");
    assert!(!text.contains("m-ui-polish3 last acted"), "{text}");

    // One that never acted, or isn't in the agents list, is still named, since the claim.
    let silent = orchestrated_by(Some("debian:orch"));
    let t = touch(&silent);
    assert_eq!(t.orchestrated, None);
    assert_eq!(t.since_orchestrator, SignedDuration::from_mins(161));
    let text = twin(&silent);
    assert!(
        text.contains("debian:orch hasn't acted since the claim"),
        "{text}"
    );

    // An agent recorded as its own orchestrator has none: its own notes are no supervision.
    assert!(!touch(&orchestrated_by(Some("mac:r4-notifier"))).recorded);
}

#[test]
fn a_worker_of_kind_human_is_not_a_person() {
    let mut s = fixture("agent-detail");
    let before = agent(&s, "mac:r4-notifier").touch.unwrap();
    let at = s.taken_at - SignedDuration::from_mins(20);
    let Some(muster_ui::snapshot::Answer::Answered(list)) = s.agents.as_mut() else {
        panic!("the agents list")
    };
    let mut worker = list.agents[0].clone();
    worker.agent = "mac:m-k11".parse().unwrap();
    worker.name = "m-k11".to_owned();
    worker.kind = serde_json::from_value(serde_json::json!("human")).unwrap();
    list.agents.push(worker);
    add_note(&mut s, "mus-88", "mac:m-k11", at);
    let after = agent(&s, "mac:r4-notifier").touch.unwrap();
    assert_eq!(after.human, before.human);
    assert_eq!(after.since_human, before.since_human);
}

#[test]
fn a_persons_note_cuts_the_run_it_falls_in() {
    let mut s = fixture("agent-detail");
    let before = agent(&s, "mac:r4-notifier").touch.unwrap();
    // A person's note on the claimed task: the time since you touched it starts there.
    // (The run it cuts in the tolerance is checked in agent_detail's own tests.)
    let at = s.taken_at - SignedDuration::from_mins(20);
    let d = s
        .dossiers
        .as_mut()
        .unwrap()
        .details
        .iter_mut()
        .find(|d| d.task.id == id("mus-88"))
        .unwrap();
    d.notes.get_or_insert_with(Vec::new).push(NoteView {
        task: id("mus-88"),
        author: "mac:human".parse().unwrap(),
        kind: serde_json::from_value(serde_json::json!("progress")).unwrap(),
        body: "Use the second port.".to_owned(),
        created_at: at,
        source: None,
        withheld: false,
    });
    let after = agent(&s, "mac:r4-notifier").touch.unwrap();
    assert_eq!(after.human, Some(at));
    assert_eq!(after.since_human, SignedDuration::from_mins(20));
    assert!(before.since_human > after.since_human);
}

/// A stranger's comment says nothing of the agent that holds the task: its strip and its detail
/// are as they were, whether it was quiet or waiting for a review.
#[test]
fn a_comment_from_outside_changes_nothing_of_the_holder() {
    for name in ["since-you-left", "agent-detail"] {
        let before = fixture(name);
        let mut after = before.clone();
        let dossiers = after.dossiers.iter_mut().flat_map(|d| &mut d.details);
        for d in after.details.iter_mut().chain(dossiers) {
            d.notes.get_or_insert_with(Vec::new).push(NoteView {
                task: d.task.id.clone(),
                author: "pc:ci-reporter".parse().unwrap(),
                kind: serde_json::from_value(serde_json::json!("outside")).unwrap(),
                body: "Withheld: 9 characters from outside, for a person to read.".to_owned(),
                created_at: before.taken_at - SignedDuration::from_secs(1),
                source: Some("https://example.com/2 t".parse().unwrap()),
                withheld: true,
            });
        }
        let strips = |s: &Snapshot| {
            let m = Model::new(s, s.taken_at, TimeZone::UTC);
            m.strips
        };
        let noted = strips(&before).iter().any(|s| !s.notes.is_empty());
        assert!(noted, "{name} has no notes");
        assert_eq!(strips(&after), strips(&before), "{name}");
        let held = |s: &Snapshot| agent(s, "mac:r4-notifier").notes;
        assert_eq!(held(&after), held(&before), "{name}");
    }
}

/// Nor does what anybody writes on the pull request say that the work began: on a task with no run,
/// only another note does.
#[test]
fn a_comment_on_the_pull_request_is_no_sign_of_work() {
    let mut s = fixture("agent-detail");
    let task = "mus-88";
    let at = s.taken_at - SignedDuration::from_secs(1);
    read_mut(&mut s, task).notes = Some(Vec::new());
    assert!(read_mut(&mut s, task).task.procedure.is_none());
    let bare = provenance(&s, task).rungs;
    assert_eq!(bare[..2], [Rung::Done, Rung::Current]);

    for (n, kind) in ["outside", "comment"].into_iter().enumerate() {
        add_note(&mut s, task, "pc:ci-reporter", at);
        let notes = read_mut(&mut s, task).notes.as_mut().unwrap();
        notes[n].kind = serde_json::from_value(serde_json::json!(kind)).unwrap();
        assert_eq!(provenance(&s, task).rungs, bare, "{kind}");
    }

    add_note(&mut s, task, "mac:r4-notifier", at);
    assert_eq!(provenance(&s, task).rungs[1], Rung::Done);
}

#[test]
fn the_track_record_counts_a_missed_audit_as_a_fail() {
    let s = fixture("agent-detail");
    let r = agent(&s, "mac:r4-notifier").record;
    assert_eq!(r.done, 6);
    // Four closes have a linked audit, one names its PR with none linked (missed), and
    // one closed before audit tasks began: no audit recorded, counted neither way.
    assert_eq!((r.due, r.audited, r.passed, r.missed), (5, 4, 4, 1));
    assert_eq!(r.before_audits, 1);
    assert_eq!(r.succeeded(), 5);
    assert_eq!(r.expired, 2);
    assert_eq!(r.read, 7);
    let page = text(&s, Focus::Agent("mac:r4-notifier".parse().unwrap()), 60);
    assert!(page.contains("1 missed audit · fail"), "{page}");
    assert!(page.contains("1 from before audit tasks began"), "{page}");
}

#[test]
fn a_release_by_its_holder_is_released_and_by_another_is_taken_back() {
    let mut s = fixture("agent-detail");
    let d = read_mut(&mut s, "mus-60");
    let claim = d
        .events
        .as_ref()
        .unwrap()
        .iter()
        .find(|e| e.verb.to_string() == "claimed")
        .unwrap()
        .clone();
    let at = |mins: i64| claim.at - SignedDuration::from_mins(mins);
    let event = |verb: &str, who: &str, at: Timestamp| {
        let mut e = claim.clone();
        e.verb = serde_json::from_value(serde_json::json!(verb)).unwrap();
        e.actor = muster_api::ActorView::Agent(who.parse().unwrap());
        e.at = at;
        e
    };
    let earlier = [
        event("claimed", "mac:k12-old", at(300)),
        event("released", "mac:k12-old", at(290)),
        event("claimed", "mac:k12-old", at(200)),
        event("released", "mac:k12-old", at(190)),
        event("claimed", "mac:k12-old", at(100)),
        event("released", "mac:orch-ad", at(90)),
    ];
    let events = d.events.as_mut().unwrap();
    events.splice(0..0, earlier);
    let r = agent(&s, "mac:r4-notifier").record;
    assert_eq!((r.released, r.taken_back), (2, 1));
}

#[test]
fn the_record_reads_only_the_agents_make_and_role() {
    let s = fixture("agent-detail");
    let now = s.taken_at;
    let record = focus::record(&s, &"mac:r4-notifier".parse().unwrap(), now);
    assert!(!record.is_empty() && record.len() <= focus::RECORD_TASKS);
    assert!(record.iter().all(|t| focus::role(t) == Role::Worker));
    // A Codex worker's tasks aren't an Opus worker's record.
    assert!(!record.iter().any(|t| t.id == id("mus-95")));
    // What a detail screen reads: the agent's claim first, then its record.
    let wanted = focus::wanted(&s, &Focus::Agent("mac:r4-notifier".parse().unwrap()), now);
    assert_eq!(wanted.first().map(|(t, _)| t.clone()), Some(id("mus-88")));
}

#[test]
fn the_agent_twin_keeps_the_reading_order() {
    let s = fixture("agent-detail");
    let page = text(&s, Focus::Agent("mac:r4-notifier".parse().unwrap()), 60);
    let mut at = 0;
    for word in [
        "mac:r4-notifier",
        "lease",
        "INTENT",
        "ITS PLAN",
        "SUPERVISION",
        "TRACK RECORD",
        "NOTES",
        "HEARTBEAT",
        "STEER",
        "rex-agent tell",
        "PEEK",
        "ITS INBOX",
    ] {
        at += page[at..]
            .find(word)
            .unwrap_or_else(|| panic!("{word} after {at}:\n{page}"));
    }
    assert!(page.contains("@agent/mac:r4-notifier"));
}

#[test]
fn an_agent_with_no_claim_and_one_not_listed_still_draw() {
    let s = fixture("agent-detail");
    let page = text(&s, Focus::Agent("mac:orch-ad".parse().unwrap()), 171);
    assert!(page.contains("holds no claim"), "{page}");
    let page = text(&s, Focus::Agent("mac:nobody".parse().unwrap()), 171);
    assert!(page.contains("not in the agents list"), "{page}");
}

/// What 05 makes of a live case: its pull request, its audits (oldest first), its
/// audit rung, and whether it is a missed audit or from before audit tasks began.
fn live(task: &str) -> (Option<u64>, Vec<String>, Rung, bool, bool, bool) {
    let s = fixture("live-cases");
    let p = provenance(&s, task);
    (
        p.pr.map(|(n, _)| n),
        p.audits.iter().map(|a| a.task.to_string()).collect(),
        p.rungs[4],
        p.missed_audit,
        p.before_audits,
        p.audit().is_some_and(muster_ui::provenance::Audit::stale),
    )
}

#[test]
fn live_cases_take_their_audits_from_links() {
    // muster-223: PR #462, audited by muster-236 then muster-256; muster-257 relates to
    // it but isn't an audit, and the PR #471 its round-2 report names is another's.
    assert_eq!(
        live("muster-223"),
        (
            Some(462),
            vec!["muster-236".to_owned(), "muster-256".to_owned()],
            Rung::Done,
            false,
            false,
            false
        )
    );
    // muster-25: PR #471; its newest audit (round 3, muster-259) counts. A finding
    // naming PR #504 isn't its pull request.
    let (pr, audits, rung, missed, _, stale) = live("muster-25");
    assert_eq!(pr, Some(471));
    assert_eq!(audits, ["muster-247", "muster-253", "muster-259"]);
    assert_eq!((rung, missed, stale), (Rung::Done, false, false));
    // muster-115: the re-audit muster-129, not the first audit muster-123, counts.
    let (pr, audits, rung, missed, ..) = live("muster-115");
    assert_eq!(
        (pr, audits.last().map(String::as_str)),
        (Some(305), Some("muster-129"))
    );
    assert_eq!((rung, missed), (Rung::Done, false));
    // muster-220: four audits over three pull requests; the newest is muster-262.
    let (_, audits, ..) = live("muster-220");
    assert_eq!(audits.last().map(String::as_str), Some("muster-262"));
    assert_eq!(audits.len(), 4);
}

#[test]
fn live_cases_mentioning_a_pr_are_neither_audited_nor_missed() {
    // muster-211 and muster-107 name other tasks' pull requests in findings: no PR of
    // their own, no audit, nothing stale, nothing missed.
    for task in ["muster-211", "muster-107"] {
        let (pr, audits, _, missed, before, stale) = live(task);
        assert_eq!(pr, None, "{task}");
        assert!(audits.is_empty() && !missed && !before && !stale, "{task}");
    }
}

#[test]
fn live_cases_up_for_audit_before_audit_tasks_began_are_not_missed() {
    // muster-48 closed on 11 December, before the first audit task (muster-78): no
    // audit recorded, gray; its PR is #199, not the "#2" its last report ends with.
    let (pr, audits, rung, missed, before, _) = live("muster-48");
    assert_eq!(pr, Some(199));
    assert!(audits.is_empty() && !missed && before);
    assert_eq!(rung, Rung::Unrecorded);
    // muster-71 and muster-72 closed after muster-78 was created, but their pull
    // requests went up, and were audited, before it was: not missed.
    for (task, number) in [("muster-71", 232), ("muster-72", 235)] {
        let (pr, audits, rung, missed, before, _) = live(task);
        assert_eq!(pr, Some(number), "{task}");
        assert!(audits.is_empty() && !missed && before, "{task}");
        assert_eq!(rung, Rung::Unrecorded, "{task}");
    }
}

#[test]
fn a_tie_between_pull_requests_goes_to_the_first_named() {
    // muster-168's holder names its own PR #386 and the #375 it builds on twice each,
    // and its report ends with #375; its one linked audit is `Audit PR #386`.
    let (pr, audits, ..) = live("muster-168");
    assert_eq!(pr, Some(386));
    assert_eq!(audits, ["muster-177"]);
}

#[test]
fn work_that_went_up_before_audit_tasks_began_is_not_a_miss_wherever_it_is_drawn() {
    let mut s = fixture("agent-detail");
    let missed = agent(&s, "mac:r4-notifier").record;
    assert_eq!((missed.due, missed.missed, missed.before_audits), (5, 1, 1));
    // The first audit task created after the missed task's holder named its PR, but
    // before that task closed: the track record and the task's screen both turn gray.
    let task = s
        .dossiers
        .as_ref()
        .unwrap()
        .details
        .iter()
        .find(|d| {
            let p = provenance(&s, &d.task.id.to_string());
            p.missed_audit
        })
        .map(|d| d.task.id.to_string())
        .expect("the missed one");
    let p = provenance(&s, &task);
    let named = p.pr.expect("it names its PR").1;
    let closed = p.task.updated_at;
    assert!(named < closed, "{named} {closed}");
    let between = named + SignedDuration::from_secs(1);
    let audits: Vec<String> = s
        .tasks
        .iter()
        .filter(|t| focus::role(t) == Role::Auditor)
        .map(|t| t.id.to_string())
        .collect();
    for a in &audits {
        let mut t = task_json(&s, a);
        let created: Timestamp = t["created_at"].as_str().unwrap().parse().unwrap();
        t["created_at"] = serde_json::json!(created.max(between).to_string());
        put_task(&mut s, t);
    }
    let p = provenance(&s, &task);
    assert!(p.before_audits && !p.missed_audit);
    let r = agent(&s, "mac:r4-notifier").record;
    assert_eq!((r.due, r.missed, r.before_audits), (4, 0, 2));
}

/// A track record takes a run's word for its audit over what is linked: a task whose run's audit
/// passed wasn't missed, though no audit is linked to it, and one whose run was closed around its
/// audit was, though one is.
#[test]
fn a_track_record_counts_the_audit_a_run_asked_for() {
    let runs = fixture("procedures");
    let run = task_json(&runs, "mus-90")["procedure"].clone();
    let counted = |task: &str, passed: bool| {
        let mut s = fixture("agent-detail");
        let mut t = task_json(&s, task);
        t["procedure"] = run.clone();
        if !passed {
            let evidence = t["procedure"]["evidence"].as_object_mut().unwrap();
            evidence.remove("audit").expect("the audit's evidence");
        }
        put_task(&mut s, t);
        // The audit that the run created.
        let mut audit = task_json(&s, "mus-21");
        audit["id"] = serde_json::json!("mus-1021");
        audit["serves"] = serde_json::json!({"task": task, "step": "audit", "round": 1});
        s.tasks.push(serde_json::from_value(audit).unwrap());
        let r = agent(&s, "mac:r4-notifier").record;
        (r.due, r.audited, r.missed)
    };
    let r = agent(&fixture("agent-detail"), "mac:r4-notifier").record;
    assert_eq!((r.due, r.audited, r.missed), (5, 4, 1));
    let s = fixture("agent-detail");
    let missed = ["mus-19", "mus-63"]
        .into_iter()
        .find(|t| provenance(&s, t).missed_audit)
        .expect("the missed one");
    assert_eq!(counted(missed, true), (5, 5, 0));
    assert_eq!(counted("mus-60", false), (5, 3, 2));
}

/// Notes a failed read left as they were say as of when, on both details in both forms, and
/// no silence is told of the time since (GitHub #533).
#[test]
fn notes_kept_from_an_older_read_say_as_of_when() {
    let said = "notes as of 17:12 (the last read of them failed)";
    let half_past = SignedDuration::from_mins(30);
    for (name, focus) in [
        ("task-detail", Focus::Task(id("mus-74"))),
        (
            "agent-detail",
            Focus::Agent("mac:r4-notifier".parse().unwrap()),
        ),
    ] {
        let mut s = fixture(name);
        let at = s.taken_at - half_past;
        for cols in [171, 54] {
            let page = text(&s, focus.clone(), cols);
            assert!(!page.contains("notes as of"), "{name}, {cols}:\n{page}");
        }
        let dossiers = s.dossiers.as_mut().unwrap();
        dossiers.failure = Some("mus-1: the server is busy".to_owned());
        // Only the task whose notes are shown is marked: another's age says nothing here.
        dossiers.as_of.insert(id("mus-999"), at);
        assert!(!text(&s, focus.clone(), 171).contains("notes as of"));
        let shown = match &focus {
            Focus::Task(task) => task.clone(),
            Focus::Agent(_) | Focus::NeedsYou | Focus::Outside(_) => id("mus-88"),
        };
        s.dossiers.as_mut().unwrap().as_of.insert(shown, at);
        for cols in [171, 54] {
            let page = text(&s, focus.clone(), cols);
            let words = page.split_whitespace().collect::<Vec<_>>().join(" ");
            // The wide forms wrap it in a column beside another.
            let whole = if cols == 54 {
                said
            } else {
                "notes as of 17:12"
            };
            assert!(words.contains(whole), "{name}, {cols}:\n{page}");
        }
    }
    let mut s = fixture("agent-detail");
    let at = s.taken_at - half_past;
    s.dossiers.as_mut().unwrap().as_of.insert(id("mus-88"), at);
    assert_eq!(agent(&s, "mac:r4-notifier").seen_until, Some(at));
}

/// `/metrics` names the inboxes that hold an unread notice: an agent it doesn't name has
/// none, unless it leaves some unnamed or has no count at all.
#[test]
fn an_agent_metrics_doesnt_name_has_no_unread_notice() {
    let mut s = fixture("agent-detail");
    let name = "mac:r4-notifier";
    let mut unread = |metrics: &str| {
        s.metrics = Some(metrics.to_owned());
        agent(&s, name).unread
    };
    assert_eq!(
        unread("muster_inbox_unread{agent=\"mac:other\"} 4\n"),
        Some(0.0)
    );
    let none = "muster_inbox_unread{agent=\"other\"} 0\nmuster_inbox_unread_other_inboxes 0\n";
    assert_eq!(unread(none), Some(0.0));
    let past_the_cap = "muster_inbox_unread{agent=\"other\"} 9\n";
    assert_eq!(unread(past_the_cap), None);
    assert_eq!(unread("muster_notices_total 4\n"), None);
}
