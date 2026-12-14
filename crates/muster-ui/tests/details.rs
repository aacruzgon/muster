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
use muster_ui::model::Model;
use muster_ui::provenance::Provenance;
use muster_ui::screens::Screen;
use muster_ui::snapshot::Snapshot;
use muster_ui::theme::{Mode, Style, Theme};

/// The fixture `name`.
fn fixture(name: &str) -> Snapshot {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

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
    let audit = p.audit.as_ref().expect("its audit");
    assert_eq!(audit.task, id("mus-80"));
    assert!(audit.passed() && !audit.stale(), "{audit:?}");
    assert!(!p.missed_audit);
    // Acceptance: the report of a close done claims each criterion; none is verified.
    assert_eq!(p.criteria.len(), 5);
    assert!(p.criteria.iter().all(|c| c.claimed));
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

#[test]
fn work_by_its_holder_after_the_audit_makes_the_audit_stale_and_others_dont() {
    let mut s = fixture("task-detail");
    let after_audit = provenance(&s, "mus-80").task.updated_at + SignedDuration::from_mins(2);
    // The orchestrator's note after the audit (a merge, say) is not work on the change.
    add_note(&mut s, "mus-74", "mac:alancruz-ad", after_audit);
    let p = provenance(&s, "mus-74");
    assert!(!p.audit.as_ref().unwrap().stale());
    // A note by the task's holder is: the audit may not cover what merged.
    add_note(&mut s, "mus-74", "mac:k11-contract", after_audit);
    let p = provenance(&s, "mus-74");
    assert!(p.audit.as_ref().unwrap().stale());
    assert_eq!(p.rungs[4], Rung::Stale);
    assert_eq!(p.evidence(), 3);
    assert!(
        p.steps
            .iter()
            .any(|st| st.what.contains("may not cover the merged head"))
    );
}

#[test]
fn a_close_naming_a_pr_no_audit_task_names_is_a_missed_audit() {
    let mut s = fixture("task-detail");
    let audit = s.tasks.iter_mut().find(|t| t.id == id("mus-80")).unwrap();
    audit.title = serde_json::from_value(serde_json::json!("closed work")).unwrap();
    audit.labels.clear();
    let p = provenance(&s, "mus-74");
    assert!(p.audit.is_none());
    assert!(p.missed_audit);
    assert_eq!(p.rungs[4], Rung::Todo);
    assert!(text(&s, Focus::Task(id("mus-74")), 171).contains("missed audit"));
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
        "ACCEPTANCE",
        "PROVENANCE",
        "lease expired",
        "REPORT",
        "NOTES",
        "LINKS",
        "CLAIMS",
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
        Some("mac:alancruz-ad")
    );
    assert!(t.orchestrated.is_some());
    // The tolerance is learned from the record's closed runs read in full.
    let (tolerance, runs) = t.tolerance.expect("enough runs");
    assert_eq!(runs, 5);
    assert!(tolerance > SignedDuration::from_hours(1), "{tolerance:?}");
}

#[test]
fn a_persons_note_cuts_the_run_it_falls_in() {
    let mut s = fixture("agent-detail");
    let before = agent(&s, "mac:r4-notifier").touch.unwrap();
    // A person's note on the claimed task: the time since you touched it starts there.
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
    });
    let after = agent(&s, "mac:r4-notifier").touch.unwrap();
    assert_eq!(after.human, Some(at));
    assert_eq!(after.since_human, SignedDuration::from_mins(20));
    assert!(before.since_human > after.since_human);
}

#[test]
fn the_track_record_counts_a_missed_audit_as_a_fail() {
    let s = fixture("agent-detail");
    let r = agent(&s, "mac:r4-notifier").record;
    assert_eq!(r.done, 5);
    assert_eq!((r.due, r.audited, r.missed), (5, 4, 1));
    assert_eq!(r.succeeded(), 4);
    assert_eq!(r.expired, 2);
    assert_eq!(r.read, 6);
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
    let page = text(&s, Focus::Agent("mac:alancruz-ad".parse().unwrap()), 171);
    assert!(page.contains("holds no claim"), "{page}");
    let page = text(&s, Focus::Agent("mac:nobody".parse().unwrap()), 171);
    assert!(page.contains("not in the agents list"), "{page}");
}
