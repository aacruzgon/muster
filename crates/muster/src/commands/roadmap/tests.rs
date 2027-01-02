//! `muster roadmap` against `musterd`'s router, and its text forms.

use jiff::SignedDuration;
use muster_api::{RoadmapChanges, RoadmapView, TaskDetail};
use muster_core::{DECISION_BYTES, ExitCode};
use serde_json::{Value, json};

use super::list::RoadmapList;
use super::text::{self, How};
use crate::commands::shared::testing::{Env, Rig};

/// Runs `muster --project app args`, which must succeed, and what it printed.
fn app(rig: &Rig, args: &[&str]) -> String {
    let words = ["--project", "app"].iter().chain(args).copied();
    let out = rig.run(&words.collect::<Vec<_>>());
    out.out().to_owned()
}

/// Project `app` with two phases, an epic and three tasks, and no roadmap yet: `app-1` Phase 1,
/// `app-2` Phase 2, `app-3` Frame path, `app-4` to `app-6` tasks.
fn rig() -> Rig {
    let rig = Rig::new();
    rig.add_project("app");
    for title in ["Phase 1", "Phase 2", "Frame path"] {
        app(&rig, &["create", title, "--kind", "epic"]);
    }
    for title in ["Ranging", "Ring buffer", "Drop counters"] {
        rig.create("app", title);
    }
    rig
}

/// As [`rig`], with the roadmap `app-7`: both phases, and under Phase 1 the epic with its tasks.
fn planned() -> Rig {
    let rig = rig();
    app(
        &rig,
        &["roadmap", "init", "App", "--adopt", "app-1", "app-2"],
    );
    for (id, epic) in [("app-3", "app-1"), ("app-4", "app-3"), ("app-5", "app-3")] {
        rig.run(&["roadmap", "place", id, "--under", epic, "--reason", "r"])
            .out();
    }
    rig
}

fn view(rig: &Rig) -> RoadmapView {
    rig.run(&["--json", "--project", "app", "roadmap"]).json()
}

/// The ids of the plan's nodes, in order.
fn order(rig: &Rig) -> Vec<String> {
    view(rig).nodes.iter().map(|n| n.id.to_string()).collect()
}

// ---- changing the plan ------------------------------------------------------------------------

#[test]
fn init_adopts_the_epics_it_names_in_their_order_or_every_one_or_none() {
    let rig = rig();
    let adopted = |args: &[&str]| -> Vec<String> {
        let words = [
            "--json",
            "--project",
            "app",
            "roadmap",
            "init",
            "App",
            "--dry-run",
        ];
        let words = words.iter().chain(args).copied();
        let c: RoadmapChanges = rig.run(&words.collect::<Vec<_>>()).json();
        assert!(c.dry_run);
        assert_eq!(c.gated.len(), c.moved.len(), "each open phase has a gate");
        c.moved.iter().map(|m| m.id.to_string()).collect()
    };
    assert_eq!(adopted(&[]), Vec::<String>::new());
    assert_eq!(adopted(&["--adopt", "app-2", "app-1"]), ["app-2", "app-1"]);
    assert_eq!(adopted(&["--adopt"]), ["app-1", "app-2", "app-3"]);
    // Each was a dry run.
    assert_eq!(view(&rig).root, None);

    let text = app(&rig, &["roadmap", "init", "App", "--adopt", "app-1"]);
    assert_eq!(
        text,
        "app roadmap, a root named, 1 moved, 1 given a gate (started the roadmap)\n  \
         root      app-7 App, a new epic\n  \
         moved     app-1 Phase 1: from no epic to app-7 App\n  \
         gate      app-1 Phase 1: every task under this phase is closed\n"
    );
    // Naming the present root adopts more, and needs no project.
    rig.run(&["roadmap", "init", "--epic", "app-7", "--adopt", "app-2"])
        .out();
    assert_eq!(order(&rig), ["app-1", "app-2"]);
}

/// The order of [`planned`]'s nodes with these tasks under `app-3`.
fn all(tasks: [&str; 3]) -> Vec<&str> {
    [&["app-1", "app-3"][..], &tasks, &["app-2"]].concat()
}

#[test]
fn place_moves_a_task_to_each_kind_of_place_and_says_from_where() {
    let rig = planned();
    let place = |args: &[&str]| {
        let words = ["roadmap", "place", "app-6", "--reason", "why not"].iter();
        let out = rig.run(&words.chain(args).copied().collect::<Vec<_>>());
        out.out().to_owned()
    };
    let text = place(&["--under", "app-3"]);
    assert_eq!(
        text,
        "app roadmap, 1 moved (why not)\n  \
         moved     app-6 Drop counters: from no epic to app-1 Phase 1 › app-3 Frame path\n"
    );
    assert_eq!(order(&rig), all(["app-4", "app-5", "app-6"]));
    let text = place(&["--before", "app-4"]);
    assert!(
        text.contains("app-6 Drop counters: in app-1 Phase 1 › app-3 Frame path"),
        "{text}"
    );
    assert_eq!(order(&rig), all(["app-6", "app-4", "app-5"]));
    place(&["--after", "app-4"]);
    assert_eq!(order(&rig), all(["app-4", "app-6", "app-5"]));
    // Where it is already: nothing is written, and it says so.
    let text = place(&["--after", "app-4"]);
    assert_eq!(text, "app roadmap, nothing to change (why not)\n");

    let text = place(&["--out", "--dry-run"]);
    assert!(
        text.starts_with("dry run, nothing written: app roadmap, 1 moved"),
        "{text}"
    );
    assert!(text.contains("Frame path to no epic"), "{text}");
    assert_eq!(order(&rig), all(["app-4", "app-6", "app-5"]));
    place(&["--out"]);
    assert_eq!(order(&rig), ["app-1", "app-3", "app-4", "app-5", "app-2"]);
}

#[test]
fn the_reason_given_is_the_events_reason() {
    let rig = planned();
    rig.run(&[
        "roadmap",
        "place",
        "app-6",
        "--under",
        "app-2",
        "--reason",
        "the radio isn't chosen",
    ])
    .out();
    let d: TaskDetail = rig.run(&["--json", "show", "app-6", "--events"]).json();
    let last = serde_json::to_value(d.events.unwrap().last().unwrap()).unwrap();
    assert_eq!(last["verb"], "placed");
    assert_eq!(last["after"]["reason"], "the radio isn't chosen");
    let blank = rig.run(&["roadmap", "place", "app-6", "--out", "--reason", " "]);
    assert_eq!(blank.code(), ExitCode::BadInput);
    assert!(
        blank
            .problem()
            .detail()
            .starts_with("the reason is refused"),
        "{}",
        blank.problem().detail()
    );
}

#[test]
fn an_epic_without_criteria_put_under_the_root_is_said_to_be_a_standing_phase() {
    let rig = planned();
    let text = app(
        &rig,
        &[
            "roadmap", "place", "app-3", "--under", "app-7", "--reason", "r",
        ],
    );
    assert!(
        text.contains("  standing  app-3 Frame path: a standing phase, since it has no acceptance"),
        "{text}"
    );
}

#[test]
fn an_adopted_phase_whose_gate_is_cleared_is_standing_again() {
    let rig = planned();
    let current = || view(&rig).current.map(|c| c.id.to_string());
    assert_eq!(current().as_deref(), Some("app-1"));
    app(&rig, &["edit", "app-1", "--clear-acceptance"]);
    assert_eq!(current().as_deref(), Some("app-2"));
}

#[test]
fn replace_closes_the_old_tasks_and_what_waited_waits_for_the_new_ones() {
    let rig = planned();
    rig.run(&["link", "app-4", "blocks", "app-6"]).out();
    rig.create("app", "Ranging, part 1");
    rig.create("app", "Ranging, part 2");
    let text = rig.run(&[
        "roadmap",
        "replace",
        "app-4",
        "--with",
        "app-8",
        "app-9",
        "--reason",
        "too large",
    ]);
    let text = text.out();
    for line in [
        "app-8 Ranging, part 1: from no epic to app-1 Phase 1 › app-3 Frame path, replacing app-4",
        "  linked    app-8 blocks app-6",
        "  linked    app-9 blocks app-6",
        "  closed    app-4 Ranging, superseded",
    ] {
        assert!(text.contains(line), "{line}: {text}");
    }
    assert_eq!(
        order(&rig),
        ["app-1", "app-3", "app-8", "app-9", "app-5", "app-2"]
    );
    let old = rig.task(&"app-4".parse().unwrap());
    assert_eq!(old.report.as_deref(), Some("too large"));

    // Somebody holds it: nothing is replaced.
    rig.claim_as("w-1", &"app-5".parse().unwrap());
    let held = rig.run(&[
        "roadmap", "replace", "app-5", "--with", "app-6", "--reason", "r",
    ]);
    assert_eq!(held.code(), ExitCode::AlreadyClaimed);
}

#[test]
fn apply_sends_a_files_changes_together_from_a_file_or_stdin() {
    let rig = planned();
    let changes = r#"{"reason": "two at once", "changes": [
        {"change": "place", "task": "app-6", "under": "app-2"},
        {"change": "place", "task": "app-5", "before": "app-4"}]}"#;
    std::fs::write(rig.work().join("plan.json"), changes).unwrap();
    let was = order(&rig);
    let dry = app(&rig, &["roadmap", "apply", "plan.json", "--dry-run"]);
    assert!(
        dry.starts_with("dry run, nothing written: app roadmap, 2 moved (two at once)\n"),
        "{dry}"
    );
    assert_eq!(order(&rig), was);
    let from_stdin = ["--project", "app", "roadmap", "apply", "-"];
    rig.run_in(&from_stdin, changes, &Env::default()).out();
    assert_eq!(
        order(&rig),
        ["app-1", "app-3", "app-5", "app-4", "app-2", "app-6"]
    );

    // A file may ask for the dry run itself.
    let dry = changes.replacen('{', r#"{"dry_run": true, "#, 1);
    let out = rig.run_in(&from_stdin, &dry, &Env::default());
    assert!(out.out().starts_with("dry run"), "{}", out.out());

    // All of it, or none: the second change is refused, so the first isn't made.
    let bad = r#"{"reason": "r", "changes": [
        {"change": "place", "task": "app-4", "out": true},
        {"change": "place", "task": "app-99", "under": "app-2"}]}"#;
    let out = rig.run_in(&from_stdin, bad, &Env::default());
    assert_eq!(out.code(), ExitCode::NotFound);
    assert!(order(&rig).contains(&"app-4".to_owned()));
}

#[test]
fn a_file_that_isnt_a_list_of_changes_is_bad_input_before_anything_is_sent() {
    let rig = Rig::behind_proxy();
    rig.add_project("app");
    let before = rig.proxy().bytes_from_client();
    let apply = ["--project", "app", "roadmap", "apply", "-"];
    for (text, says) in [
        ("", "EOF"),
        ("[]", "standard input isn't a list of changes"),
        (r#"{"reason": "r", "changes": [], "why": 1}"#, "why"),
        (
            r#"{"reason": "r", "changes": [{"change": "place", "task": "app-1", "to": "app-2"}]}"#,
            "to",
        ),
        (r#"{"reason": "", "changes": []}"#, "reason"),
    ] {
        let out = rig.run_in(&apply, text, &Env::default());
        assert_eq!(out.code(), ExitCode::BadInput, "{text}");
        let detail = out.problem().detail().to_owned();
        assert!(detail.contains(says), "{text}: {detail}");
    }
    let missing = rig.run(&["--project", "app", "roadmap", "apply", "none.json"]);
    assert_eq!(missing.code(), ExitCode::BadInput);
    assert_eq!(rig.proxy().bytes_from_client(), before, "nothing was sent");
}

#[test]
fn an_argument_that_shows_a_plan_is_refused_beside_a_change_to_it() {
    let rig = planned();
    for view in [
        &["app-3"][..],
        &["--all"],
        &["--closed"],
        &["--drift"],
        &["--markdown"],
    ] {
        let words = ["--project", "app", "roadmap"].iter().chain(view);
        let words = words.chain(&["place", "app-4", "--out", "--reason", "r"]);
        let out = rig.run(&words.copied().collect::<Vec<_>>());
        assert_eq!(out.code(), ExitCode::BadInput, "{view:?}");
        assert!(out.problem().detail().contains("give place its own"));
    }
    assert!(order(&rig).contains(&"app-4".to_owned()));
}

/// A task of another project goes into the plan of the epic it is put under, whatever the
/// repository's project is.
#[test]
fn the_plan_that_changes_is_that_of_the_place_unless_a_project_is_given() {
    let rig = planned();
    rig.add_project("web");
    rig.create("web", "The page");
    let env = Env {
        project: Some("web".to_owned()),
        ..Env::default()
    };
    let words = [
        "--json", "roadmap", "place", "web-1", "--under", "app-2", "--reason", "r",
    ];
    let c: RoadmapChanges = rig.run_in(&words, "", &env).json();
    assert_eq!(c.project.to_string(), "app");
    assert!(order(&rig).contains(&"web-1".to_owned()));
    let part = rig.run_in(&["roadmap", "app-3"], "", &env);
    assert!(part.out().contains("app-4  Ranging"), "{}", part.out());
}

// ---- showing it -------------------------------------------------------------------------------

#[test]
fn a_project_with_no_roadmap_says_how_to_start_one() {
    let rig = rig();
    assert_eq!(
        app(&rig, &["roadmap"]),
        "app has no roadmap · 3 open\n\
         start one: muster --project app roadmap init TITLE --adopt\n"
    );
    // One with no phase, and one with no gate, say what comes next.
    app(&rig, &["roadmap", "init", "App"]);
    let text = app(&rig, &["roadmap"]);
    assert!(text.contains("no phase has a gate"), "{text}");
    assert!(
        text.contains("add a phase: muster --project app create TITLE --kind epic --parent app-7"),
        "{text}"
    );
    app(
        &rig,
        &["create", "Upkeep", "--kind", "epic", "--parent", "app-7"],
    );
    let text = app(&rig, &["roadmap"]);
    assert!(
        text.contains("give a phase a gate: muster edit PHASE --acceptance TEXT"),
        "{text}"
    );
}

#[test]
fn the_plan_opens_the_current_phase_and_counts_the_rest() {
    let rig = planned();
    rig.claim_as("w-1", &"app-4".parse().unwrap());
    app(&rig, &["create", "Rollout", "--parent", "app-2"]);
    assert_eq!(
        app(&rig, &["roadmap"]),
        "app roadmap · Phase 1 of 2 is current · 1 in flight · 1 unplaced\n\
         \n\
         ▸ app-1  Phase 1          under way · 2 open\n  \
           gate  1. every task under this phase is closed\n  \
           ▸ app-3  Frame path     2 open\n    \
             ◑ app-4  Ranging      mac:w-1\n    \
             ○ app-5  Ring buffer  ready\n  \
         app-2  Phase 2          to come · 1 open\n\
         \n\
         next      app-5 Ring buffer · app-8 Rollout · app-6 Drop counters\n\
         drift     1 unplaced\n"
    );
    // A part has all that is open under it, and nothing of the rest.
    assert_eq!(
        app(&rig, &["roadmap", "app-2"]),
        "app roadmap · Phase 1 of 2 is current · 1 in flight · 1 unplaced\n\
         \n  \
         app-2  Phase 2    to come · 1 open\n  \
           gate  1. every task under this phase is closed\n  \
           ○ app-8  Rollout  ready\n"
    );
    let out = rig.run(&["roadmap", "app-6"]);
    assert_eq!(out.code(), ExitCode::BadInput, "it has no place");
    assert_eq!(rig.run(&["roadmap", "app-99"]).code(), ExitCode::NotFound);
}

#[test]
fn closed_tasks_show_only_when_asked_for() {
    let rig = planned();
    rig.run(&["close", "app-4", "--force", "--outcome", "wontfix"])
        .out();
    let text = app(&rig, &["roadmap"]);
    assert!(!text.contains("app-4"), "{text}");
    assert!(text.contains("1 dropped · 1 open"), "{text}");
    let text = app(&rig, &["roadmap", "--closed"]);
    assert!(text.contains("✕ app-4  Ranging      wontfix"), "{text}");
}

#[test]
fn drift_lists_each_kind_with_what_to_do_about_it() {
    let rig = planned();
    rig.run(&["link", "app-6", "relates_to", "app-4"]).out();
    rig.advance(SignedDuration::from_hours(1));
    assert_eq!(
        app(&rig, &["roadmap", "--drift"]),
        "app roadmap · Phase 1 of 2 is current · 1 unplaced\n\
         \n\
         1 unplaced: place it: muster roadmap place ID --under EPIC --reason TEXT\n  \
         app-6  Drop counters  (app-3? it is linked to app-4, which is there)\n\
         \n\
         1 empty: plan it, or drop it\n  \
         app-2  Phase 2\n"
    );
    rig.run(&[
        "roadmap", "place", "app-6", "--under", "app-2", "--reason", "r",
    ])
    .out();
    let text = app(&rig, &["roadmap", "--drift"]);
    assert!(
        text.ends_with("no drift: the plan and the work agree\n"),
        "{text}"
    );
    let text = app(&rig, &["roadmap"]);
    assert!(text.ends_with("\ndrift     none\n"), "{text}");
}

/// A plan as a server with procedures answers it, which the rig's store keeps none of.
fn with_runs() -> RoadmapView {
    let node = |id: &str, title: &str, depth: u32, more: Value| {
        let mut node = json!({
            "id": id, "title": title, "kind": "task", "depth": depth, "display": "claimed",
            "parent": if depth == 1 { "app-1" } else { "app-3" },
            "updated_at": "2026-12-30T00:00:00Z"
        });
        let fields = node.as_object_mut().unwrap();
        fields.extend(more.as_object().unwrap().clone());
        node
    };
    let epic = |phase: &str, open: u32, more: Value| {
        let mut fields = json!({
            "kind": "epic", "display": "waiting", "phase": phase,
            "progress": {"done": 1, "dropped": 0, "open": open, "held": 0}
        });
        let all = fields.as_object_mut().unwrap();
        all.extend(more.as_object().unwrap().clone());
        fields
    };
    let run = |step: &str, round: u32| json!({"claimed_by": "mac:w-1", "run": {"step": step, "round": round}});
    serde_json::from_value(json!({
        "project": "app", "root": {"id": "app-1", "title": "App"}, "open": 9, "in_flight": 2,
        "on_person": 1, "gates": 2, "next": [], "truncated": true,
        "current": {
            "id": "app-3", "title": "Phase 2", "number": 2, "state": "under_way",
            "progress": {"done": 1, "dropped": 0, "open": 5, "held": 2}
        },
        "drift_counts": [{"kind": "stale", "count": 4}, {"kind": "misfiled", "count": 1}],
        "drift": [
            {"kind": "stale", "task": "app-41"}, {"kind": "stale", "task": "app-44"},
            {"kind": "stale", "task": "app-45"}, {"kind": "stale", "task": "app-46"},
            {"kind": "misfiled", "task": "app-46"}
        ],
        "nodes": [
            node("app-2", "Phase 1", 1, epic("passed", 0, json!({"display": "closed"}))),
            node("app-3", "Phase\n2", 1, epic("under_way", 5, json!({"gate": ["one\ntwo", "b"]}))),
            node("app-41", "Frames", 2, run("audit", 2)),
            node("app-44", "Buffers", 2, run("build", 1)),
            node("app-45", "Radio", 2, json!({"display": "on_person"})),
            node("app-46", "Vendor", 2, json!({"display": "blocked", "blocked_on": "external"})),
            node("app-47", "Waits", 2, json!({"display": "waiting"})),
            node("app-5", "Later", 1,
                epic("later", 1, json!({"defer_until": "2027-03-01T00:00:00Z"}))),
            node("app-50", "Idea", 2, json!({"display": "ready", "parent": "app-5"})),
            node("app-6", "Upkeep", 1, epic("standing", 2, json!({}))),
            node("app-60", "Flaky test", 2, {
                let mut held = run("ci", 1);
                held["parent"] = json!("app-6");
                held
            }),
            node("app-61", "Bump", 2, json!({"display": "ready", "parent": "app-6"})),
        ]
    }))
    .unwrap()
}

fn text_of(v: &RoadmapView, how: How) -> String {
    let mut out = Vec::new();
    text::plan(&mut out, v, how).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn each_node_with_a_run_shows_its_step_and_what_is_parked_is_only_counted() {
    let text = text_of(&with_runs(), How::Brief);
    assert_eq!(
        text,
        "app roadmap · Phase 2 of 2 is current · 2 in flight · 1 on you\n\
         \n\
         ✓ app-2  Phase 1        passed · 1 done\n\
         ▸ app-3  Phase 2        under way · 1 done · 5 open\n  \
           gate  1. one two\n        \
                 2. b\n  \
           ◑ app-41  Frames      mac:w-1 · audit 2\n  \
           ◑ app-44  Buffers     mac:w-1 · build\n  \
           ◆ app-45  Radio       on you\n  \
           ■ app-46  Vendor      blocked on something outside\n\
         ◷ app-5  Later          look again 2027-03-01 · 1 done · 1 open\n\
         ∞ app-6  Upkeep         standing · 1 done · 2 open\n  \
           ◑ app-60  Flaky test  mac:w-1 · ci\n\
         \n\
         next      nothing is ready\n\
         drift     4 stale: app-41, app-44, app-45 and 1 more · 1 misfiled (unknown): app-46\n\
         some of the plan was left out, so a count here may be too low or too high\n"
    );
    let drift = text_of(&with_runs(), How::Drift);
    assert!(drift.ends_with("may be too low or too high\n"), "{drift}");
    let full = text_of(&with_runs(), How::Full);
    for line in ["◌ app-47  Waits", "○ app-50  Idea", "○ app-61  Bump"] {
        assert!(full.contains(line), "{line}: {full}");
    }
}

#[test]
fn an_epic_says_that_it_is_done_empty_or_all_waiting() {
    let mut v = with_runs();
    let nodes = &mut v.nodes;
    nodes.retain(|n| ["app-3", "app-47"].contains(&n.id.to_string().as_str()));
    let facts = |v: &RoadmapView| text_of(v, How::Brief).lines().nth(2).unwrap().to_owned();
    let counted = |v: &mut RoadmapView, done: u32, open: u32| {
        let progress = v.nodes[0].progress.as_mut().unwrap();
        (progress.done, progress.open) = (done, open);
    };
    counted(&mut v, 0, 1);
    assert!(
        facts(&v).ends_with("under way · 1 open · all waiting"),
        "{}",
        facts(&v)
    );
    counted(&mut v, 0, 2);
    assert!(facts(&v).ends_with("under way · 2 open"), "{}", facts(&v));
    counted(&mut v, 3, 0);
    assert!(
        facts(&v).ends_with("under way · 3 done · all closed, still open"),
        "{}",
        facts(&v)
    );
    counted(&mut v, 0, 0);
    assert!(facts(&v).ends_with("under way · empty"), "{}", facts(&v));
    // Counts that aren't whole say nothing of the kind.
    v.nodes[0].progress.as_mut().unwrap().cut = true;
    assert!(
        facts(&v).ends_with("under way · some not counted"),
        "{}",
        facts(&v)
    );
}

/// A decision's question holds 8 KiB with its options, and the orchestrator gives it the dry run.
#[test]
fn a_dry_run_too_long_for_a_question_is_cut_to_its_counts_and_its_phases() {
    let named = |n: u32| json!({"id": format!("app-{n}"), "title": "中".repeat(200)});
    let moved = |n: u32| {
        let mut task = named(1_000 + n);
        task["from_phase"] = named(n);
        task["from"] = named(n);
        task
    };
    let changes = |count: u32, dry_run: bool| -> RoadmapChanges {
        serde_json::from_value(json!({
            "project": "app", "reason": "中".repeat(1_000), "dry_run": dry_run,
            "moved": (1..=count).map(moved).collect::<Vec<_>>(),
            "ranked": [], "gated": [], "standing": [], "links": [], "closed": []
        }))
        .unwrap()
    };
    let text = |c: &RoadmapChanges| {
        let mut out = Vec::new();
        text::changes(&mut out, c).unwrap();
        String::from_utf8(out).unwrap()
    };
    let whole = text(&changes(2, true));
    assert!(whole.contains("  moved     app-1002 "), "{whole}");
    let cut = text(&changes(400, true));
    assert!(cut.len() + 1_024 <= DECISION_BYTES, "{}", cut.len());
    assert!(cut.contains("app roadmap, 400 moved ("), "{cut}");
    assert!(
        cut.contains("it touches these phases:\n  app-1 中"),
        "{cut}"
    );
    assert!(
        cut.ends_with("  and more phases\ntoo long to show here: --json has each change\n"),
        "{cut}"
    );
    // What was done is told whole.
    assert!(text(&changes(400, false)).contains("  moved     app-1400 "));
}

// ---- every project's ----------------------------------------------------------------------------

#[test]
fn without_a_project_the_one_there_is_shows_its_plan_and_several_are_listed() {
    let rig = planned();
    // One project: its plan, though nothing names it. `--json` gives the list all the same.
    for args in [&["roadmap"][..], &["roadmap", "--all"]] {
        assert_eq!(rig.run(args).out(), app(&rig, &["roadmap"]), "{args:?}");
    }
    let one: RoadmapList = rig.run(&["--json", "roadmap"]).json();
    assert_eq!(one.roadmaps.len(), 1);

    rig.add_project("web");
    rig.run(&["--agent", "orch", "--project", "app", "watch"])
        .out();
    rig.advance(SignedDuration::from_mins(3));
    let text = rig.run(&["roadmap", "--all"]);
    assert_eq!(
        text.out(),
        "app  App · mac:orch, seen 3 min ago\n    \
         Phase 1 of 2: Phase 1 · 2 open · drift 2 (1 unplaced, 1 empty) · next app-4 Ranging\n\
         no roadmap and nothing open: web\n"
    );
    let list: RoadmapList = rig.run(&["--json", "roadmap", "--all"]).json();
    let entry = &list.roadmaps[0];
    assert!(entry.first_responder.as_ref().unwrap().live && !entry.paused);
    assert!(entry.roadmap.nodes.is_empty(), "a summary");

    // By the server's clock, which alone has moved on.
    rig.advance(SignedDuration::from_mins(10));
    let list: RoadmapList = rig.run(&["--json", "roadmap"]).json();
    let entry = &list.roadmaps[0];
    assert!(!entry.first_responder.as_ref().unwrap().live && entry.paused);

    let of_one = rig.run(&["--project", "app", "roadmap", "--all"]);
    assert_eq!(of_one.code(), ExitCode::BadInput);
    // What is of one project isn't guessed.
    for args in [
        &["roadmap", "--drift"][..],
        &["roadmap", "--closed"],
        &["roadmap", "--markdown"],
    ] {
        let out = rig.run(args);
        assert_eq!(out.code(), ExitCode::BadInput, "{args:?}");
        assert!(out.problem().detail().contains("project"), "{args:?}");
    }
}

// ---- the plan on a date, and since one --------------------------------------------------------

#[test]
fn at_shows_the_plan_as_it_was() {
    let rig = planned();
    rig.claim_as("w-1", &"app-4".parse().unwrap());
    rig.advance(SignedDuration::from_hours(30));
    app(&rig, &["create", "Rollout", "--parent", "app-2"]);
    rig.run(&[
        "roadmap", "place", "app-5", "--under", "app-2", "--reason", "r",
    ])
    .out();
    let then = app(&rig, &["roadmap", "--at", "2026-11-25"]);
    assert_eq!(
        then,
        "app roadmap on 2026-11-25 · Phase 1 of 2 is current · 1 unplaced\n\
         \n\
         ▸ app-1  Phase 1          under way · 2 open\n  \
           gate  1. every task under this phase is closed\n  \
           ▸ app-3  Frame path     2 open\n    \
             ◑ app-4  Ranging      claimed\n    \
             ○ app-5  Ring buffer  ready\n  \
         app-2  Phase 2          to come · empty\n\
         \n\
         next      app-5 Ring buffer · app-6 Drop counters\n\
         drift     1 unplaced · 1 empty: app-2\n"
    );
    let part = app(&rig, &["roadmap", "app-3", "--at", "2026-11-25T00:00:00Z"]);
    assert!(part.contains("app-5  Ring buffer"), "{part}");
    let drift = app(&rig, &["roadmap", "--drift", "--at", "2026-11-25"]);
    // What to do about it now isn't said of a plan that is over.
    assert!(drift.contains("\n1 unplaced\n"), "{drift}");
    assert!(drift.contains("\n1 empty\n"), "{drift}");
    // Before anything was there but the project.
    let begun = "2026-11-24T00:00:00.01Z";
    assert_eq!(
        app(&rig, &["roadmap", "--at", begun]),
        "app had no roadmap on 2026-11-24T00:00:00.01Z · 0 open\n"
    );
    for when in ["2026-11-01", "2027-01-01", "soon"] {
        let out = rig.run(&["--project", "app", "roadmap", "--at", when]);
        assert_eq!(out.code(), ExitCode::BadInput, "{when}");
    }
    let change = ["roadmap", "--at", "2026-11-25", "init", "App"];
    let out = rig.run(&change);
    assert_eq!(out.code(), ExitCode::BadInput);
}

#[test]
fn since_lists_what_has_changed_under_the_phases_with_what_each_gained() {
    let rig = planned();
    rig.advance(SignedDuration::from_hours(30));
    app(&rig, &["create", "Rollout", "--parent", "app-2"]);
    for (id, to) in [("app-5", "app-2"), ("app-3", "app-2")] {
        let reason = "the phase\nneeds it";
        rig.run(&["roadmap", "place", id, "--under", to, "--reason", reason])
            .out();
    }
    let split = ["--with", "app-6", "--reason", "one will do"];
    let mut words = vec!["roadmap", "replace", "app-4"];
    words.extend(split);
    rig.run(&words).out();
    let close = |id: &str, outcome: &str, report: &str| {
        let words = [
            "close",
            id,
            "--force",
            "--outcome",
            outcome,
            "--report",
            report,
        ];
        rig.run(&words).out();
    };
    close("app-5", "wontfix", &"no ".repeat(100));
    close("app-8", "done", "all of it");
    let text = app(&rig, &["roadmap", "--since", "2026-11-25"]);
    let no = "no ".repeat(53);
    assert_eq!(
        text,
        format!(
            "app roadmap · Phase 1 of 2 is current\n\
             \n  \
             app-1  Phase 1  to come · empty\n\
             ▸ app-2  Phase 2  under way · 1 done · 2 dropped · 1 open · +4 since Nov 25\n\
             \n\
             since 2026-11-25\n\
             \n\
             2 added\n  \
             app-6  Drop counters, to app-3 Frame path\n    \
             2026-11-25 mac:human: one will do\n  \
             app-8  Rollout, to app-2 Phase 2\n    \
             2026-11-25 mac:human: created under app-2\n\
             \n\
             2 moved\n  \
             app-3  Frame path, from app-1 Phase 1 to app-2 Phase 2\n    \
             2026-11-25 mac:human: the phase needs it\n  \
             app-5  Ring buffer, from app-3 Frame path to app-2 Phase 2\n    \
             2026-11-25 mac:human: the phase needs it\n\
             \n\
             1 replaced\n  \
             app-4  Ranging, by app-6 Drop counters\n    \
             2026-11-25 mac:human: one will do\n\
             \n\
             1 dropped\n  \
             app-5  Ring buffer\n    \
             2026-11-25 mac:human: {no}n…\n\
             \n\
             1 done\n  \
             app-8  Rollout\n    \
             2026-11-25 mac:human\n"
        )
    );
    let now = rig.now().to_string();
    let text = app(&rig, &["roadmap", "--since", &now]);
    assert!(
        text.ends_with(&format!("\nnothing has changed since {now}\n")),
        "{text}"
    );
    assert!(!text.contains('+'), "{text}");
}

/// The start of a report is shown, and as `show` gives one: nothing in it reaches the terminal.
#[test]
fn a_reason_has_its_hidden_characters_written_out() {
    let rig = planned();
    let report = "done \u{1b}[2Jb\nit \u{202e}is";
    rig.run(&[
        "close",
        "app-4",
        "--force",
        "--outcome",
        "wontfix",
        "--report",
        report,
    ])
    .out();
    let text = app(&rig, &["roadmap", "--since", "2026-11-24T00:00:00.02Z"]);
    assert!(
        text.contains(": done \\u{1b}[2Jb it \\u{202e}is\n"),
        "{text}"
    );
}

// ---- Markdown -----------------------------------------------------------------------------------

#[test]
fn the_markdown_block_has_the_plan_and_names_nobody() {
    let rig = planned();
    rig.claim_as("w-1", &"app-4".parse().unwrap());
    let text = app(&rig, &["roadmap", "--markdown"]);
    assert_eq!(
        text,
        "<!-- muster roadmap: begin -->\n\
         \n\
         *Read from Muster on 2026-11-24 by `muster roadmap --markdown`: change the plan there, \
         not here.* Phase 1 of 2 is current: `app-1`.\n\
         \n\
         - `app-1` **Phase 1**: under way, 2 open\n  \
           - Gate: every task under this phase is closed\n  \
           - `app-3` Frame path: 2 open\n    \
             - `app-4` Ranging\n    \
             - `app-5` Ring buffer\n\
         - `app-2` **Phase 2**: to come\n  \
           - Gate: every task under this phase is closed\n\
         \n\
         Open and not in the plan: 1.\n\
         \n\
         <!-- muster roadmap: end -->\n"
    );
    let json = rig.run(&["--json", "--project", "app", "roadmap", "--markdown"]);
    assert_eq!(json.code(), ExitCode::BadInput);
}

/// A file with something by hand around an old block.
const WITH_A_BLOCK: &str =
    "# Plan\n\n<!-- muster roadmap: begin -->\nold\n<!-- muster roadmap: end -->\n\nend\n";

#[test]
fn into_replaces_the_block_in_a_file_and_leaves_a_file_without_one_alone() {
    let rig = planned();
    let file = rig.work().join("the-plan.md");
    let args = ["roadmap", "--markdown", "--into", "the-plan.md"];
    std::fs::write(&file, WITH_A_BLOCK).unwrap();
    assert_eq!(app(&rig, &args), "wrote app's roadmap into the-plan.md\n");
    let text = std::fs::read_to_string(&file).unwrap();
    let block = app(&rig, &["roadmap", "--markdown"]);
    assert_eq!(text, format!("# Plan\n\n{block}\nend\n"));

    std::fs::write(&file, "# Plan\n").unwrap();
    let mut words = vec!["--project", "app"];
    words.extend(args);
    let out = rig.run(&words);
    assert_eq!(out.code(), ExitCode::BadInput);
    assert!(
        out.problem()
            .detail()
            .contains("no line `<!-- muster roadmap: begin -->`"),
        "{}",
        out.problem().detail()
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "# Plan\n");

    // A project with no roadmap would empty the block.
    rig.add_project("web");
    std::fs::write(&file, WITH_A_BLOCK).unwrap();
    words[1] = "web";
    assert_eq!(rig.run(&words).code(), ExitCode::BadInput);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), WITH_A_BLOCK);
}

#[test]
fn into_never_writes_in_the_old_file_itself() {
    let rig = planned();
    let file = rig.work().join("the-plan.md");
    std::fs::write(&file, WITH_A_BLOCK).unwrap();
    // Another name for the same file: a write in it would show here.
    let old = rig.work().join("old.md");
    std::fs::hard_link(&file, &old).unwrap();
    let files = || std::fs::read_dir(rig.work()).unwrap().count();
    let before = files();
    app(&rig, &["roadmap", "--markdown", "--into", "the-plan.md"]);
    assert_eq!(std::fs::read_to_string(&old).unwrap(), WITH_A_BLOCK);
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("- `app-1` **Phase 1**"), "{text}");
    assert_eq!(files(), before, "nothing is left beside it");
}

#[cfg(unix)]
#[test]
fn into_a_link_writes_its_target_and_keeps_the_link() {
    let rig = planned();
    let target = rig.work().join("docs/the-plan.md");
    std::fs::create_dir(rig.work().join("docs")).unwrap();
    std::fs::write(&target, WITH_A_BLOCK).unwrap();
    let link = rig.work().join("link.md");
    std::os::unix::fs::symlink("docs/the-plan.md", &link).unwrap();
    app(&rig, &["roadmap", "--markdown", "--into", "link.md"]);
    assert!(link.symlink_metadata().unwrap().is_symlink());
    let text = std::fs::read_to_string(&target).unwrap();
    assert!(text.contains("- `app-1` **Phase 1**"), "{text}");
}

#[cfg(unix)]
#[test]
fn into_keeps_the_files_permissions() {
    use std::os::unix::fs::PermissionsExt as _;

    let rig = planned();
    let file = rig.work().join("shared.md");
    std::fs::write(&file, WITH_A_BLOCK).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
    app(&rig, &["roadmap", "--markdown", "--into", "shared.md"]);
    let mode = file.metadata().unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o640);
}
