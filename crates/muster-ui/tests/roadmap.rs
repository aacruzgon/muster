//! The Roadmap tab (wireframe 13): what the list and an open plan say, in both forms, where their
//! clicks lead, and what of them is read again.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use muster::client::ClientError;
use muster_api::Problem;
use muster_core::{ExitCode, ProjectKey, TaskId};
use muster_ui as ui;
use muster_ui::canvas::{Canvas, Frame, Pixels, Plan, Target};
use muster_ui::frontier::{frontier, frontier_of};
use muster_ui::model::Model;
use muster_ui::roadmaps::{self, Asked, KEPT, PlanRead, Roadmaps, SETTLED, Want};
use muster_ui::screens::roadmap::{Alone, Drawn, Options, Row, Seek, draw_with};
use muster_ui::screens::{self, Screen, graph, queue};
use muster_ui::snapshot::{Answer, Snapshot};
use muster_ui::theme::{Ink, Mode, Theme};

#[path = "worlds/roadmap.rs"]
mod world;

use world::{listed, of, opened, plan, read, unread};

fn id(text: &str) -> TaskId {
    text.parse().unwrap()
}

fn key(text: &str) -> ProjectKey {
    text.parse().unwrap()
}

/// The tab drawn with `options`, and what the frame holds for the keys.
fn draw(s: &Snapshot, options: &mut Options, size: (u16, u16), screen: Screen) -> (Frame, Drawn) {
    let m = Model::new(s, s.taken_at, TimeZone::UTC);
    let mut c = Canvas::new(size.0, size.1, Theme::new(Mode::Dark), Pixels::Drawn);
    let drawn = draw_with(&m, &mut c, screen, options);
    (c.finish(), drawn)
}

fn text_of(f: &Frame) -> String {
    let area = f.cells.area;
    let row = |y| (0..area.width).map(move |x| f.cells[(x, y)].symbol());
    let rows = (0..area.height).map(|y| row(y).collect::<String>().trim_end().to_owned() + "\n");
    rows.collect()
}

/// Reads what the tab wants as `options` have it.
fn show(s: &mut Snapshot, options: &Options) {
    let shown = options.shown(s);
    read(s, &shown);
}

fn app() -> Options {
    Options {
        open: Some(key("app")),
        ..Options::default()
    }
}

/// The text of `app`'s plan as `options` have it, on a pane tall enough for all of it.
fn page(s: &Snapshot, options: &mut Options, cols: u16) -> String {
    text_of(&draw(s, options, (cols, 120), Screen::Roadmap).0)
}

/// Every one of `said` is on the page, each after the one before it.
fn in_order(page: &str, said: &[&str]) {
    let mut from = 0;
    for said in said {
        let at = page[from..]
            .find(said)
            .unwrap_or_else(|| panic!("no {said:?} after byte {from} in\n{page}"));
        from += at + said.len();
    }
}

fn has(f: &Frame, target: &Target) -> bool {
    f.hot.iter().any(|(_, t)| t == target)
}

#[test]
fn the_list_has_an_entry_for_each_project_the_busy_first() {
    let s = listed();
    let list = page(&s, &mut Options::default(), 171);
    in_order(
        &list,
        &[
            "2 Roadmap",
            "ROADMAPS 5 projects",
            "answers for it",
            "current phase",
            "▸ app App",
            "mac:orchestrator",
            "Phase 2 of 3",
            "9 done · 9 open",
            "◑ 4",
            "◆ 2",
            "1st, 1m",
            "Phase 2: every gateway",
            "next app-46 Drop counters",
            "3 unplaced",
            "▸ ops Operations",
            "build-box:orchestrator",
            "Phase 1 of 2",
            "next ops-31 Restore drill",
            "▸ lab Lab bench",
            "mac:orch-lab",
            "Phase 3 of 3",
            "quiet 5 d",
            "paused · next lab-88 Cable the rig",
            "▸ web Web",
            "no roadmap",
            "12 open tasks",
            "muster roadmap init TITLE --adopt --project web",
            "+ 1 project with nothing open and no roadmap  e",
            "at @roadmap",
        ],
    );
    assert!(!list.contains("Archive"), "{list}");
    let mut all = Options {
        expand: true,
        ..Options::default()
    };
    assert!(page(&s, &mut all, 171).contains("▸ arc Archive"));
}

#[test]
fn an_entry_opens_its_plan_its_first_task_on_you_or_its_drift() {
    let s = listed();
    for (cols, screen) in [
        (171, Screen::Roadmap),
        (54, Screen::Roadmap),
        (171, Screen::RoadmapText),
    ] {
        let (f, drawn) = draw(&s, &mut Options::default(), (cols, 57), screen);
        for target in [
            Target::Plan(Plan::Open(key("app"))),
            Target::Plan(Plan::OnYou(key("app"))),
            Target::Plan(Plan::Drift(key("app"))),
            Target::Plan(Plan::Open(key("web"))),
        ] {
            assert!(has(&f, &target), "{target:?} at {cols}\n{}", text_of(&f));
        }
        let projects = ["app", "ops", "lab", "web"].map(|p| Row::Project(key(p)));
        assert_eq!(drawn.rows[..4], projects, "{cols}");
    }
}

#[test]
fn an_open_plan_has_its_phases_in_order_and_the_current_one_open() {
    let s = opened();
    let page = page(&s, &mut app(), 171);
    in_order(
        &page,
        &[
            "‹ all roadmaps",
            "APP the plan, in order",
            "✓ ▸ app-2 Phase 1: one gateway",
            "passed",
            "31 done · 2 dropped",
            "▬   gate passed  one gateway ran a week",
            "● ▾ app-3 Phase 2: every gateway",
            "current",
            "9 done · 2 dropped · 9 open",
            "+3 since Dec 16",
            "app-20 Importer",
            "6 done · all closed, still open",
            "app-21 Frame path",
            "◑ app-41 Move frames off the interrupt",
            "audit 2",
            "mac:app-frames",
            "◑ app-44 Ring buffer sizes",
            "build",
            "build-box:app-ring",
            "◆ app-45 Pick the radio",
            "on you since 14:10 · holds 1",
            "○ app-46 Drop counters",
            "ready · next",
            "app-22 Rollout",
            "5 open · all waiting",
            "◌ app-47 Swap script",
            "◌ app-48 Fallback path",
            "stale 16 d",
            "+ 2 waiting  e",
            "▭   GATE  passes when app-3 is closed",
            "1  no frame lost in 24 h at 40 tags",
            "9 tasks to go",
            "2  a gateway swapped with no config change",
            "○ ▸ app-4 Phase 3: remote updates",
            "to come",
            "7 open",
            "▭   gate  an update rolled back by itself",
            "◷ ▸ app-5 Later",
            "look again 2027-03-01",
            "11 parked, not ready",
            "Mesh relays · Battery tags · A phone app · + 8",
            "∞ ▾ app-6 Upkeep",
            "standing, no gate",
            "app-60 Flaky CI test",
            "UNPLACED 3 open tasks",
            "app-63 Log line on boot",
            "linked to app-41 · fits Frame path?",
            "app-64 Typo in the wizard",
            "by mac:human",
            "app-66 Retry on a lost ack",
        ],
    );
    for left in [
        "FOCUS where its workers are",
        "3 workers · Phase 2",
        "NEXT ready, in plan order",
        "DRIFT plan and work disagree",
        "1 all closed but open",
        "CHANGED since Dec 16",
        "3 added",
        "2 moved",
        "1 replaced",
        "1 dropped",
        "at @roadmap/app",
    ] {
        assert!(page.contains(left), "no {left:?} in\n{page}");
    }
}

/// Closed and folded work is a key or a click away: nothing in the plan needs the command line.
#[test]
fn a_phase_opens_and_an_epic_shows_all_that_is_under_it() {
    let mut s = opened();
    let mut options = app();
    options.flip(&id("app-2"));
    assert!(page(&s, &mut options, 171).contains("reading its closed work"));
    show(&mut s, &options);
    let opened = page(&s, &mut options, 171);
    in_order(
        &opened,
        &[
            "app-2 Phase 1",
            "✓ app-101 closed work 1",
            "GATE",
            "the report is on app-2",
        ],
    );
    assert!(opened.contains("✕ app-132"), "{opened}");
    // The current phase's stays folded.
    assert!(!opened.contains("app-161"), "{opened}");
    options.show_all(&id("app-20"));
    options.show_all(&id("app-22"));
    options.flip(&id("app-3"));
    options.flip(&id("app-3"));
    let all = page(&s, &mut options, 171);
    in_order(
        &all,
        &[
            "app-161 closed work 1",
            "app-49 Roll back by hand",
            "app-50 Swap drill",
        ],
    );
    options.flip(&id("app-3"));
    let folded = page(&s, &mut options, 171);
    assert!(!folded.contains("app-21 Frame path  "), "{folded}");
    // What waits on you there is still counted: the task, and the question on the phase itself.
    in_order(&folded, &["▸ app-3 Phase 2", "9 open · ◆ 2"]);
}

/// `e` opens or folds what the selected row is, or is in, and a click on its counts does too.
#[test]
fn e_folds_what_is_selected() {
    let s = opened();
    let (f, drawn) = draw(&s, &mut app(), (171, 120), Screen::Roadmap);
    assert!(has(&f, &Target::Plan(Plan::Fold(id("app-4")))));
    assert!(has(&f, &Target::Plan(Plan::All(id("app-22")))));
    assert!(drawn.rows.contains(&Row::More(id("app-22"))));
    for (row, flipped, all) in [
        (Row::Task(id("app-4")), Some("app-4"), None),
        (Row::Task(id("app-22")), None, Some("app-22")),
        (Row::Task(id("app-46")), None, Some("app-21")),
        (Row::More(id("app-22")), None, Some("app-22")),
    ] {
        let mut options = Options {
            row: Some(row.clone()),
            ..app()
        };
        options.expand(&s);
        let found = |set: &std::collections::BTreeSet<TaskId>| set.first().cloned();
        assert_eq!(found(&options.flipped), flipped.map(id), "{row:?}");
        assert_eq!(found(&options.all), all.map(id), "{row:?}");
        options.expand(&s);
        assert!(options.flipped.is_empty() && options.all.is_empty());
    }
}

#[test]
fn the_drift_and_the_changes_can_be_shown_alone() {
    let s = opened();
    let mut options = app();
    options.show_alone(Alone::Drift);
    let drift = page(&s, &mut options, 171);
    in_order(
        &drift,
        &[
            "where the plan and the work disagree",
            "3 unplaced",
            "place it",
            "app-63 Log line on boot  (app-21? it is linked to app-41",
            "1 all closed but open",
            "app-20 Importer",
            "stale",
            "app-48 Fallback path",
        ],
    );
    assert!(drift.contains("at @roadmap/app.drift"), "{drift}");
    assert!(!drift.contains("GATE"), "{drift}");
    options.show_alone(Alone::Changed);
    let changed = page(&s, &mut options, 171);
    in_order(
        &changed,
        &[
            "since Dec 16, your last look",
            "3 added",
            "app-46 Drop counters, to app-21 Frame path",
            "Dec 20 mac:orchestrator: the gate needs the numbers",
            "2 moved",
            "app-80 Mesh relays, from app-3 Phase 2: every gateway to app-5 Later",
            "Dec 18 mac:orchestrator: the radio isn't chosen yet",
            "1 replaced",
            "app-38 Frame path rewrite, by app-41",
            "1 dropped",
            "the tags push now",
            "1 done",
        ],
    );
    assert!(changed.contains("at @roadmap/app.changed"), "{changed}");
    options.show_alone(Alone::Changed);
    assert_eq!(options.alone, Alone::Nothing);
}

/// The plan of a day is under a frame that says so, and names what has become of its tasks since.
#[test]
fn the_plan_steps_back_a_day_at_a_time_and_says_which_it_is() {
    let mut s = opened();
    let now = s.taken_at;
    let mut options = app();
    assert_eq!(
        options.step(&s, now, 1),
        Ok(false),
        "there is no later than now"
    );
    for day in ["2026-12-30", "2026-12-29"] {
        assert_eq!(options.step(&s, now, -1), Ok(true));
        assert_eq!(options.address(&s), format!("@roadmap/app?at={day}"));
    }
    assert!(page(&s, &mut options, 171).contains("the roadmap isn't read yet"));
    options.at = Some("2026-12-17T00:00:00Z".parse().unwrap());
    show(&mut s, &options);
    for cols in [171, 54] {
        let then = page(&s, &mut options, cols);
        in_order(
            &then,
            &[
                "as of Dec 17 00:00 UTC",
                "app-3 Phase 2",
                "app-38",
                "replaced since",
                "app-39",
                "dropped since",
                "app-31",
                "moved since",
            ],
        );
        // Nobody knows who held what then, and nothing has changed since of a plan that is over.
        for not in ["mac:app-frames", "FOCUS", "CHANGED", "app-46", "audit 2"] {
            assert!(!then.contains(not), "{not} in\n{then}");
        }
    }
    for _ in 0..13 {
        assert_eq!(options.step(&s, now, 1), Ok(true));
    }
    assert_eq!(options.at, Some("2026-12-30T00:00:00Z".parse().unwrap()));
    assert_eq!(options.step(&s, now, 1), Ok(true));
    assert_eq!(options.at, None);
    // Not past where the events reach.
    options.at = Some("2026-11-21T00:00:00Z".parse().unwrap());
    let why = options.step(&s, now, -1).unwrap_err();
    assert!(
        why.contains("app has no plan from before 2026-11-20"),
        "{why}"
    );
    s.projects[0].created_at = Timestamp::UNIX_EPOCH;
    options.at = Some(now - SignedDuration::from_hours(24 * 365));
    let why = options.step(&s, now, -1).unwrap_err();
    assert!(why.contains("snapshots in git"), "{why}");
}

#[test]
fn the_narrow_forms_say_the_same_in_one_column() {
    let s = opened();
    let mut list = Options::default();
    let listed = page(&s, &mut list, 54);
    in_order(
        &listed,
        &[
            "muster 2 Roadmap",
            "▸ app  Phase 2 of 3",
            "◆ 2  11/20",
            "mac:orchestrator",
            "4 in flight · drift",
            "▸ lab  Phase 3 of 3",
            "mac:orch-lab quiet 5 d",
            "paused · drift",
            "▸ web  no roadmap",
            "no orchestrator",
            "12 open",
        ],
    );
    let open = page(&s, &mut app(), 54);
    in_order(
        &open,
        &[
            "app · Phase 2 of 3 · 4 in flight · 2 on you",
            "app-2 Phase 1: one gateway",
            "passed",
            "app-3 Phase 2: every gateway",
            "11/20",
            "app-20 Importer",
            "6/6 · still open",
            "app-41 Move frames",
            "audit 2",
            "app-45 Pick the radio",
            "on you",
            "app-46 Drop counters",
            "next",
            "GATE",
            "no frame lost in 24 h at 40 tags",
            "app-4 Phase 3",
            "0/7 to come",
            "app-5 Later",
            "11 · 2027-03-01",
            "NEXT",
            "DRIFT",
            "CHANGED",
            "FOCUS",
            "‹ all 5 roadmaps",
        ],
    );
    // `t` on a wide pane is the same form.
    let (f, _) = draw(&s, &mut app(), (171, 120), Screen::RoadmapText);
    assert!(text_of(&f).contains("‹ all 5 roadmaps"));
}

/// With one project there is no list, and no way back to show.
#[test]
fn one_project_opens_straight_into_its_roadmap() {
    let mut s = unread();
    s.projects.retain(|p| p.key == key("app"));
    let mut options = Options::default();
    show(&mut s, &options);
    let page = page(&s, &mut options, 171);
    assert!(page.contains("APP the plan, in order"), "{page}");
    assert!(!page.contains("all roadmaps"), "{page}");
}

#[test]
fn a_task_on_you_is_found_wherever_it_is_folded() {
    let mut s = opened();
    let mut options = Options {
        seek: Seek::OnYou,
        ..app()
    };
    // The question on the phase is the first.
    draw(&s, &mut options, (171, 30), Screen::Roadmap);
    assert_eq!(options.row, Some(Row::Task(id("app-3"))));
    let task = s.tasks.iter_mut().find(|t| t.id == id("app-3")).unwrap();
    task.decisions.clear();
    let mut options = Options {
        seek: Seek::OnYou,
        ..app()
    };
    options.flip(&id("app-3"));
    let (f, drawn) = draw(&s, &mut options, (171, 30), Screen::Roadmap);
    assert_eq!(options.row, Some(Row::Task(id("app-45"))));
    assert!(drawn.rows.contains(&Row::Task(id("app-45"))));
    assert!(
        text_of(&f).contains("app-45 Pick the radio"),
        "it is scrolled to"
    );
}

/// A poll that moves the selected row keeps it selected, and a list left is come back to at the
/// same entry.
#[test]
fn the_selection_stays_on_its_row() {
    let s = opened();
    let mut options = app();
    let (_, drawn) = draw(&s, &mut options, (171, 57), Screen::Roadmap);
    let at = |rows: &[Row], of: &str| rows.iter().position(|r| *r == Row::Task(id(of)));
    options.selected = at(&drawn.rows, "app-46");
    options.follow = true;
    draw(&s, &mut options, (171, 57), Screen::Roadmap);
    options.flip(&id("app-2"));
    let (_, drawn) = draw(&s, &mut options, (171, 57), Screen::Roadmap);
    assert_eq!(options.selected, at(&drawn.rows, "app-46"));
    options.leave();
    draw(&s, &mut options, (171, 57), Screen::Roadmap);
    assert_eq!(options.row, Some(Row::Project(key("app"))));
    assert_eq!(options.selected, Some(0));
}

/// What isn't known is said, and no cut count passes for a whole one.
#[test]
fn a_plan_that_is_missing_old_or_cut_says_so() {
    let with = |change: &dyn Fn(&mut PlanRead)| {
        let mut s = opened();
        let Some(Answer::Answered(read)) = &mut s.roadmaps else {
            panic!("the roadmaps are read");
        };
        let plan = read.plans.iter_mut().find(|p| p.project == key("app"));
        change(plan.unwrap());
        s
    };
    let view = |p: &mut PlanRead, f: &dyn Fn(&mut muster_api::RoadmapView)| {
        f(p.view.as_mut().unwrap());
    };
    let cases: [(Snapshot, &str, &str); 7] = [
        (unread(), "roadmaps not read yet", "roadmaps not read yet"),
        (
            Snapshot {
                roadmaps: Some(Answer::TooOld),
                ..unread()
            },
            "it has no roadmaps yet",
            "it has no roadmaps yet",
        ),
        (
            with(&|p| p.failure = Some("out of time".to_owned())),
            "▲ as of 17:42: out of time",
            "▲ as of 17:42: out of time",
        ),
        (
            with(&|p| view(p, &|v| v.truncated = true)),
            "a count may be too low or too high",
            "▲ cut: a count may be off",
        ),
        (
            with(&|p| view(p, &|v| (v.gates, v.current) = (0, None))),
            "muster edit PHASE --acceptance TEXT",
            "no phase has a gate",
        ),
        (
            with(&|p| view(p, &|v| v.current = None)),
            "every gate passed, app-2 the last",
            "every gate passed",
        ),
        (
            with(&|p| p.no_changes = Some("no events that old".to_owned())),
            "not known: c says why",
            "Phase 2 of 3",
        ),
    ];
    for (s, open, list) in &cases {
        let plan = page(s, &mut app(), 171);
        assert!(plan.contains(open), "no {open:?} in\n{plan}");
        let all = page(s, &mut Options::default(), 171);
        assert!(all.contains(list), "no {list:?} in\n{all}");
        for cols in [54, 100] {
            page(s, &mut app(), cols);
            page(s, &mut Options::default(), cols);
        }
    }
    // A project with none says what one is and how to start it.
    let mut s = unread();
    read(&mut s, &of("web"));
    let mut web = Options {
        open: Some(key("web")),
        ..Options::default()
    };
    let none = page(&s, &mut web, 171);
    in_order(
        &none,
        &[
            "web has no roadmap · 12 open tasks",
            "muster roadmap init TITLE --adopt --project web",
        ],
    );
}

/// Every key that changes the tab has a click, in both forms.
#[test]
fn every_key_of_the_tab_has_a_click() {
    let s = opened();
    for (size, screen) in [
        ((171, 57), Screen::Roadmap),
        ((130, 50), Screen::Roadmap),
        ((100, 50), Screen::Roadmap),
        ((54, 300), Screen::Roadmap),
    ] {
        let (f, _) = draw(&s, &mut app(), size, screen);
        for k in ['\u{21b5}', 'e', 'f', 'g', 'd', 'c', '[', ']', 't', 'r', 'q'] {
            assert!(
                has(&f, &Target::Key(k)),
                "{k:?} at {size:?}\n{}",
                text_of(&f)
            );
        }
        assert!(has(&f, &Target::Back), "{size:?}");
        assert!(has(&f, &Target::Plan(Plan::List)), "{size:?}");
        for task in ["app-3", "app-21", "app-41", "app-63"] {
            assert!(has(&f, &Target::Task(id(task))), "{task} at {size:?}");
        }
    }
}

/// Whatever the pane, and whatever is open, the tab draws.
#[test]
fn the_tab_draws_on_any_pane() {
    let mut s = opened();
    let past = Options {
        at: Some("2026-12-17T00:00:00Z".parse().unwrap()),
        ..app()
    };
    show(&mut s, &past);
    let alone = |alone| Options { alone, ..app() };
    for options in [
        Options::default(),
        app(),
        past,
        alone(Alone::Drift),
        alone(Alone::Changed),
    ] {
        for cols in [1, 12, 20, 40, 54, 99, 100, 109, 130, 171, 260] {
            for rows in [1, 2, 4, 9, 30, 80] {
                for screen in [Screen::Roadmap, Screen::RoadmapText] {
                    let mut options = options.clone();
                    let (_, drawn) = draw(&s, &mut options, (cols, rows), screen);
                    options.selected = drawn.rows.len().checked_sub(1);
                    options.follow = true;
                    draw(&s, &mut options, (cols, rows), screen);
                }
            }
        }
    }
}

// ---- the graph and the board ------------------------------------------------------------------

fn model(s: &Snapshot) -> Model<'_> {
    Model::new(s, s.taken_at, TimeZone::UTC)
}

/// The bands are in the plan's order, not the epics' numbers, and work in none is unplaced.
#[test]
fn the_graphs_bands_take_the_plans_order() {
    let mut s = opened();
    let bands = |s: &Snapshot| -> Vec<String> {
        let f = frontier(&model(s), 2, false);
        let name = |e: &muster_api::TaskView| e.id.to_string();
        let bands = f.bands.iter().filter(|b| b.project == key("app"));
        bands
            .map(|b| b.epic.map_or("none".to_owned(), name))
            .collect()
    };
    let order = bands(&s);
    assert_eq!(order.last().map(String::as_str), Some("none"));
    assert!(order.contains(&"app-6".to_owned()), "{order:?}");
    // Upkeep is put first.
    let Some(Answer::Answered(read)) = &mut s.roadmaps else {
        panic!("the roadmaps are read");
    };
    let plan = read
        .plans
        .iter_mut()
        .find(|p| p.project == key("app"))
        .unwrap();
    let nodes = &mut plan.view.as_mut().unwrap().nodes;
    let at = nodes.iter().position(|n| n.id == id("app-6")).unwrap();
    nodes.rotate_left(at);
    assert_eq!(bands(&s)[0], "app-6");
    let m = model(&s);
    let mut c = Canvas::new(171, 300, Theme::new(Mode::Dark), Pixels::TextOnly);
    screens::draw(Screen::GraphText, &m, &mut c);
    let text = text_of(&c.finish());
    assert!(text.contains("app · unplaced"), "{text}");
    assert!(text.contains("web · no epic"), "{text}");
}

/// `f`: the graph of one phase, with what holds it up wherever that is, and the chain to its gate.
#[test]
fn the_graph_is_narrowed_to_a_phase_or_an_epic() {
    let s = opened();
    let m = model(&s);
    let of = |top: &str| frontier_of(&m, 2, false, Some(&id(top)));
    let names = |f: &ui::frontier::Frontier<'_>| -> Vec<String> {
        f.nodes.keys().map(ToString::to_string).collect()
    };
    let phase = of("app-3");
    for task in [
        "app-41", "app-44", "app-45", "app-46", "app-47", "app-48", "app-70",
    ] {
        assert!(
            names(&phase).contains(&task.to_owned()),
            "{task}: {:?}",
            names(&phase)
        );
    }
    for task in ["app-60", "app-61", "app-63", "ops-17"] {
        assert!(!names(&phase).contains(&task.to_owned()), "{task}");
    }
    let chain: Vec<String> = phase.critical.iter().map(ToString::to_string).collect();
    assert_eq!(chain, ["app-45", "app-47", "app-48", "app-49"]);
    assert!(phase.total < frontier(&m, 2, false).total);
    let upkeep = of("app-6");
    assert_eq!(names(&upkeep), ["app-60", "app-61", "app-66"]);

    let options = graph::Options {
        focus: Some(id("app-3")),
        ..graph::Options::default()
    };
    for (cols, screen) in [(171, Screen::Graph), (54, Screen::GraphText)] {
        let mut c = Canvas::new(cols, 120, Theme::new(Mode::Dark), Pixels::Drawn);
        graph::draw_with(&m, &mut c, screen, &options);
        let f = c.finish();
        let text = text_of(&f);
        assert!(
            text.contains("under app-3 Phase 2: every gateway"),
            "{text}"
        );
        assert!(has(&f, &Target::Key('f')), "{text}");
    }
    assert_eq!(options.address(), "@graph?focus=app-3");
}

/// `g`: the runs of one phase by the step they are at.
#[test]
fn the_board_by_step_is_narrowed_to_a_phase() {
    let s = opened();
    let m = model(&s);
    let board = |top: &str, cols: u16| {
        let options = graph::Options {
            focus: Some(id(top)),
            laid_out: graph::LaidOut::Steps,
            ..graph::Options::default()
        };
        let mut c = Canvas::new(cols, 60, Theme::new(Mode::Dark), Pixels::Drawn);
        graph::draw_with(&m, &mut c, Screen::Graph, &options);
        text_of(&c.finish())
    };
    for cols in [171, 54] {
        let phase = board("app-3", cols);
        assert!(phase.contains("2 live runs by step under app-3"), "{phase}");
        assert!(
            phase.contains("app-41") && phase.contains("app-44"),
            "{phase}"
        );
        for not in ["app-60", "ops-17"] {
            assert!(!phase.contains(not), "{not} in\n{phase}");
        }
        let none = board("app-4", cols);
        assert!(none.contains("no live run under app-4"), "{none}");
        assert!(!none.contains("muster create"), "{none}");
    }
}

/// A change to a phase is a decision on it, which is in the queue of what needs you as any task's
/// question is.
#[test]
fn a_decision_on_a_phase_needs_you() {
    let s = opened();
    let m = model(&s);
    let item = m.needs_you.iter().find(|n| n.id == id("app-3")).unwrap();
    assert_eq!(item.questions.len(), 1);
    for cols in [171, 54] {
        let mut c = Canvas::new(cols, 80, Theme::new(Mode::Dark), Pixels::Drawn);
        queue::draw(&m, &mut c, Screen::Overview, false, 0);
        let text = text_of(&c.finish());
        in_order(
            &text,
            &["app-3", "Move Rollout to Phase 3?", "apply it", "leave it"],
        );
    }
    let mut c = Canvas::new(171, 80, Theme::new(Mode::Dark), Pixels::Drawn);
    screens::draw(Screen::Overview, &m, &mut c);
    let f = c.finish();
    assert!(has(&f, &Target::Task(id("app-3"))), "{}", text_of(&f));
    // And on the phase's own line in the plan.
    let plan = text_of(&draw(&s, &mut app(), (171, 120), Screen::Roadmap).0);
    assert!(plan.contains("◆ 2"), "{plan}");
}

#[test]
fn a_task_on_you_is_indigo() {
    let s = opened();
    let (f, _) = draw(&s, &mut app(), (171, 120), Screen::Roadmap);
    let text = text_of(&f);
    let y = text
        .lines()
        .position(|l| l.contains("app-45 Pick the radio"));
    let y = u16::try_from(y.unwrap()).unwrap();
    let theme = Theme::new(Mode::Dark);
    let you = theme.cell(Ink::YouBg);
    assert!((0..171).any(|x| f.cells[(x, y)].bg == you), "{text}");
}

// ---- what is read -----------------------------------------------------------------------------

fn refused(code: ExitCode, detail: &str) -> ClientError {
    ClientError::Server(Problem::new(code, detail).unwrap())
}

/// A reader over the world: what it is asked, and what it answers instead where it is told to.
struct Server {
    world: Snapshot,
    asked: RefCell<Vec<(String, Asked)>>,
    fails: RefCell<BTreeMap<String, fn() -> ClientError>>,
    is_slow: bool,
}

impl Server {
    fn new() -> Self {
        Self {
            world: unread(),
            asked: RefCell::default(),
            fails: RefCell::default(),
            is_slow: false,
        }
    }

    fn read(
        &self,
        wanted: &[Want],
        now: Timestamp,
        kept: Option<&Roadmaps>,
    ) -> Result<Roadmaps, ClientError> {
        let get = |project: &ProjectKey, asked: &Asked, _| {
            let name = project.to_string();
            self.asked.borrow_mut().push((name.clone(), asked.clone()));
            let then = format!("{name} then");
            let fails = self.fails.borrow();
            let day = fails.get(&then).filter(|_| matches!(asked, Asked::At(_)));
            match day.or_else(|| fails.get(&name)) {
                Some(why) => Err(why()),
                None => Ok(plan(&self.world, project, asked)),
            }
        };
        let board = roadmaps::Board::of(&self.world);
        // A read that fails takes all the time there is for those, and one that doesn't is free.
        let (start, mut ticks) = (Instant::now(), 0);
        let clock = || {
            ticks += 1;
            start + Duration::from_secs(if self.is_slow { 6 * ticks } else { 0 })
        };
        roadmaps::read_with(get, &board, wanted, now, kept, clock)
    }

    /// The projects asked for since the last time.
    fn asked(&self) -> Vec<String> {
        self.asked
            .take()
            .into_iter()
            .map(|(project, _)| project)
            .collect()
    }
}

#[test]
fn a_plan_is_read_again_only_when_one_of_its_tasks_changed_or_it_is_old() {
    let mut server = Server::new();
    let now = server.world.taken_at;
    let wanted = roadmaps::wanted(&server.world, &of("app"));
    let first = server.read(&wanted, now, None).unwrap();
    assert_eq!(server.asked()[0], "app", "the one on screen first");
    let second = server.read(&wanted, now, Some(&first)).unwrap();
    assert_eq!(server.asked(), Vec::<String>::new());
    assert_eq!(first, second);
    // A task of one project moves that project's alone.
    let moved = task(&mut server.world, "ops-31");
    moved.rev = moved.rev.next().unwrap();
    let third = server.read(&wanted, now, Some(&second)).unwrap();
    assert_eq!(server.asked(), ["ops"]);
    // What changes with time alone is read again after a while.
    server.read(&wanted, now + KEPT, Some(&third)).unwrap();
    assert_eq!(server.asked().len(), 5);
    // The plan that was whole answers the list; the list's summary isn't a plan.
    let list = roadmaps::wanted(&server.world, &roadmaps::Shown::default());
    let listed = server.read(&list, now, Some(&third)).unwrap();
    assert_eq!(server.asked(), Vec::<String>::new());
    let ops = roadmaps::wanted(&server.world, &of("ops"));
    server.read(&ops, now, Some(&listed)).unwrap();
    assert_eq!(server.asked(), ["ops"]);
}

/// A plan may hold another project's tasks: one of those that moves has it read again too.
#[test]
fn another_projects_task_in_a_plan_has_it_read_again() {
    let mut server = Server::new();
    let now = server.world.taken_at;
    let wanted = roadmaps::wanted(&server.world, &of("app"));
    let mut read = server.read(&wanted, now, None).unwrap();
    let plan = read
        .plans
        .iter_mut()
        .find(|p| p.project == key("app"))
        .unwrap();
    let nodes = &mut plan.view.as_mut().unwrap().nodes;
    nodes[0].id = id("web-1");
    let web = task(&mut server.world, "web-1").rev;
    plan.revs.insert(id("web-1"), web);
    plan.ready.insert(id("web-1"));
    server.asked();
    let read = server.read(&wanted, now, Some(&read)).unwrap();
    assert_eq!(server.asked(), Vec::<String>::new());
    let moved = task(&mut server.world, "web-1");
    moved.rev = moved.rev.next().unwrap();
    server.read(&wanted, now, Some(&read)).unwrap();
    let mut asked = server.asked();
    asked.sort();
    assert_eq!(asked, ["app", "web"]);
    // One that isn't ready any longer, too.
    task(&mut server.world, "web-1").rev = web;
    server.world.ready.retain(|t| *t != id("web-1"));
    server.read(&wanted, now, Some(&read)).unwrap();
    let mut asked = server.asked();
    asked.sort();
    assert_eq!(asked, ["app", "web"]);
}

/// The one task of the world that `name` is.
fn task<'a>(s: &'a mut Snapshot, name: &str) -> &'a mut muster_api::TaskView {
    s.tasks.iter_mut().find(|t| t.id == id(name)).unwrap()
}

/// A summary counts another project's tasks without naming them, so a change to any task has it
/// read again, once it is a minute old.
#[test]
fn a_change_that_a_plan_cannot_name_has_it_read_again_in_a_minute() {
    let mut server = Server::new();
    let now = server.world.taken_at;
    let list = roadmaps::wanted(&server.world, &roadmaps::Shown::default());
    let first = server.read(&list, now, None).unwrap();
    server.asked();
    server.read(&list, now + SETTLED, Some(&first)).unwrap();
    assert_eq!(server.asked(), Vec::<String>::new(), "nothing changed");
    let changed = task(&mut server.world, "web-1");
    changed.rev = changed.rev.next().unwrap();
    let second = server.read(&list, now, Some(&first)).unwrap();
    assert_eq!(server.asked(), ["web"]);
    let third = server.read(&list, now + SETTLED, Some(&second)).unwrap();
    let mut asked = server.asked();
    asked.sort();
    assert_eq!(asked, ["app", "arc", "lab", "ops"]);
    server.read(&list, now + SETTLED, Some(&third)).unwrap();
    assert_eq!(server.asked(), Vec::<String>::new());
}

/// A blocker that closes in another project makes a task ready without a change to it, and the
/// plan's next work is then another.
#[test]
fn a_task_that_becomes_ready_has_its_plan_read_again() {
    let mut server = Server::new();
    let now = server.world.taken_at;
    let wanted = roadmaps::wanted(&server.world, &of("app"));
    let first = server.read(&wanted, now, None).unwrap();
    server.asked();
    assert!(!server.world.ready.contains(&id("app-47")));
    server.world.ready.push(id("app-47"));
    let second = server.read(&wanted, now, Some(&first)).unwrap();
    assert_eq!(server.asked(), ["app"]);
    server.world.ready.reverse();
    server.read(&wanted, now, Some(&second)).unwrap();
    assert_eq!(server.asked(), Vec::<String>::new(), "the same ones");
}

/// Asked for by hand, nothing read before stands, until it is read.
#[test]
fn what_is_to_be_read_again_is_whatever_has_changed() {
    let server = Server::new();
    let now = server.world.taken_at;
    let mut shown = of("app");
    shown.at = Some(now - SignedDuration::from_hours(24));
    let wanted = roadmaps::wanted(&server.world, &shown);
    let mut kept = server.read(&wanted, now, None).unwrap();
    server.asked();
    kept.read_again();
    let busy: fn() -> ClientError = || refused(ExitCode::Busy, "no turn");
    server.fails.borrow_mut().insert("ops".to_owned(), busy);
    let second = server.read(&wanted, now, Some(&kept)).unwrap();
    // The plan of a day, the plan as it is, and four summaries.
    assert_eq!(server.asked().len(), 6);
    server.fails.borrow_mut().clear();
    let third = server.read(&wanted, now, Some(&second)).unwrap();
    assert_eq!(server.asked(), ["ops"], "the one that failed");
    server.read(&wanted, now, Some(&third)).unwrap();
    assert_eq!(server.asked(), Vec::<String>::new());
}

/// A plan as it is that was cut doesn't say where a task it leaves out is.
#[test]
fn a_task_that_a_cut_plan_leaves_out_is_not_said_to_have_moved() {
    let mut s = opened();
    let mut options = app();
    options.at = Some("2026-12-17T00:00:00Z".parse().unwrap());
    show(&mut s, &options);
    let Some(Answer::Answered(read)) = &mut s.roadmaps else {
        panic!("the roadmaps are read");
    };
    let plan = read.plans.iter_mut().find(|p| p.project == key("app"));
    let view = plan.unwrap().view.as_mut().unwrap();
    view.nodes.retain(|n| n.id != id("app-41"));
    let row = |s: &Snapshot| {
        let text = page(s, &mut options.clone(), 171);
        text.lines()
            .find(|l| l.contains("app-41"))
            .unwrap()
            .to_owned()
    };
    assert!(row(&s).contains("moved since"), "{}", row(&s));
    let Some(Answer::Answered(read)) = &mut s.roadmaps else {
        panic!("the roadmaps are read");
    };
    let plan = read.plans.iter_mut().find(|p| p.project == key("app"));
    plan.unwrap().view.as_mut().unwrap().truncated = true;
    assert!(!row(&s).contains("moved since"), "{}", row(&s));
}

/// On a pane too narrow for the address beside the keys it is at the top.
#[test]
fn a_narrow_plan_has_its_address_whole() {
    let s = opened();
    let text = page(&s, &mut app(), 54);
    let first = text.lines().next().unwrap();
    assert!(first.ends_with(" @roadmap/app"), "{first}");
    let list = page(&s, &mut Options::default(), 54);
    assert!(list.trim_end().ends_with("@roadmap"), "{list}");
}

/// A project the server refuses keeps what was read of it, and the others are read all the same.
#[test]
fn a_refused_read_keeps_the_last_one_and_hides_no_other() {
    let server = Server::new();
    let now = server.world.taken_at;
    let wanted = roadmaps::wanted(&server.world, &of("app"));
    let first = server.read(&wanted, now, None).unwrap();
    server.asked();
    let busy: fn() -> ClientError = || refused(ExitCode::Busy, "no turn");
    server.fails.borrow_mut().insert("app".to_owned(), busy);
    let later = now + KEPT;
    let second = server.read(&wanted, later, Some(&first)).unwrap();
    assert_eq!(server.asked().len(), 5, "every one is asked for");
    let app = second
        .plans
        .iter()
        .find(|p| p.project == key("app"))
        .unwrap();
    assert_eq!(app.failure.as_deref(), Some("no turn"));
    assert_eq!(app.at, Some(now));
    assert!(app.whole().is_some());
    let ops = second
        .plans
        .iter()
        .find(|p| p.project == key("ops"))
        .unwrap();
    assert_eq!((ops.at, &ops.failure), (Some(later), &None));
    // And it is asked for again, though nothing of it changed.
    server.fails.borrow_mut().clear();
    let third = server.read(&wanted, later, Some(&second)).unwrap();
    assert_eq!(server.asked(), ["app"]);
    assert!(third.plans.iter().all(|p| p.failure.is_none()));
}

/// With no answer from the server no more is asked for, and the next pass begins with the summary
/// that was asked for longest ago.
#[test]
fn a_silent_server_is_asked_once_and_each_project_gets_its_turn() {
    let server = Server::new();
    let now = server.world.taken_at;
    let list = roadmaps::wanted(&server.world, &roadmaps::Shown::default());
    let silent: fn() -> ClientError = || ClientError::Status(503);
    for project in ["app", "arc", "lab", "ops", "web"] {
        server.fails.borrow_mut().insert(project.to_owned(), silent);
    }
    // Each read that fails takes three seconds: the third is not begun.
    let clock = || {
        let start = Instant::now();
        let mut ticks = 0;
        move || {
            ticks += 1;
            start + Duration::from_secs(3) * (ticks / 2)
        }
    };
    let pass = |kept: Option<&Roadmaps>, now| {
        let get = |project: &ProjectKey, _: &Asked, _| {
            server
                .asked
                .borrow_mut()
                .push((project.to_string(), Asked::Summary));
            Err(silent())
        };
        let board = roadmaps::Board::of(&server.world);
        roadmaps::read_with(get, &board, &list, now, kept, clock()).unwrap()
    };
    let first = pass(None, now);
    assert_eq!(server.asked(), ["app", "arc"]);
    let second = pass(Some(&first), now + SignedDuration::from_secs(10));
    assert_eq!(server.asked(), ["lab", "ops"]);
    pass(Some(&second), now + SignedDuration::from_secs(20));
    assert_eq!(server.asked(), ["web", "app"]);
}

/// A plan that a pass doesn't come to, as others failed, may be old: it says so wherever it is
/// shown, until it is read.
#[test]
fn a_plan_that_a_pass_does_not_reach_says_it_is_old() {
    let mut server = Server::new();
    server.is_slow = true;
    let now = server.world.taken_at;
    let list = roadmaps::wanted(&server.world, &roadmaps::Shown::default());
    let first = server.read(&list, now, None).unwrap();
    server.asked();
    let silent: fn() -> ClientError = || ClientError::Status(503);
    server.fails.borrow_mut().insert("app".to_owned(), silent);
    let later = now + KEPT;
    let second = server.read(&list, later, Some(&first)).unwrap();
    assert_eq!(server.asked(), ["app"]);
    let of = |read: &Roadmaps, project: &str| {
        let plan = read.plans.iter().find(|p| p.project == key(project));
        plan.unwrap().clone()
    };
    let why = of(&second, "ops").failure.unwrap();
    assert!(why.contains("not asked for"), "{why}");
    assert_ne!(of(&second, "app").failure.as_ref(), Some(&why));
    // It keeps when it was read, and when it was asked for, which its turn goes by.
    assert_eq!(of(&second, "ops").at, Some(now));
    assert_eq!(of(&second, "ops").tried, now);
    server.world.roadmaps = Some(Answer::Answered(second.clone()));
    for cols in [171, 54] {
        let text = page(&server.world, &mut Options::default(), cols);
        assert!(text.contains("▲ as of 17:42: not asked for"), "{text}");
    }
    let beside = page(&server.world, &mut app(), 171);
    assert!(beside.contains("ops  ▲ Phase 1 of 2"), "{beside}");
    // A plan that stands isn't old, and one that failed by itself keeps its own reason.
    let third = server.read(&list, now, Some(&first)).unwrap();
    assert!(third.plans.iter().all(|p| p.failure.is_none()));
    server.fails.borrow_mut().insert("arc".to_owned(), silent);
    server.asked();
    let fourth = server.read(&list, later, Some(&second)).unwrap();
    assert_eq!(server.asked(), ["arc"]);
    assert_eq!(of(&fourth, "app").failure, of(&second, "app").failure);
    server.fails.borrow_mut().clear();
    let read = server.read(&list, later, Some(&fourth)).unwrap();
    assert!(read.plans.iter().all(|p| p.failure.is_none()));
}

/// A plan that takes all the time for failed reads in every pass doesn't keep the others from being
/// read: those that didn't fail come first, whether they are whole, for the graph, or summaries
/// beside the plan on screen.
#[test]
fn a_plan_that_keeps_failing_does_not_hold_up_the_others() {
    let s = unread();
    let tab = roadmaps::wanted(&s, &of("app"));
    others_are_read(&tab, &["arc", "lab", "ops", "web", "app"], "app");
    // Whole plans alone go by turn when all are well again, and `app` was the last.
    let graph = roadmaps::wanted_by_graph(&s);
    others_are_read(&graph, &["lab", "ops", "app"], "lab");
}

/// That of `wanted`, while `app` fails and takes all the time for it, `each` is read in that order,
/// and that `first` is the first when it is well again.
fn others_are_read(wanted: &[Want], each: &[&str], first: &str) {
    let mut server = Server::new();
    server.is_slow = true;
    let now = server.world.taken_at;
    let mut kept = server.read(wanted, now, None).unwrap();
    assert_eq!(server.asked()[0], "app", "the one on screen first");
    let silent: fn() -> ClientError = || ClientError::Status(503);
    server.fails.borrow_mut().insert("app".to_owned(), silent);
    let pass = |n: i64| now + KEPT + SignedDuration::from_secs(10 * n);
    kept = server.read(wanted, pass(0), Some(&kept)).unwrap();
    assert_eq!(server.asked(), ["app"]);
    kept = server.read(wanted, pass(1), Some(&kept)).unwrap();
    assert_eq!(server.asked(), each);
    let old = kept.plans.iter().filter(|p| p.failure.is_some());
    let old: Vec<String> = old.map(|p| p.project.to_string()).collect();
    assert_eq!(old, ["app"]);
    server.fails.borrow_mut().clear();
    kept = server.read(wanted, pass(2), Some(&kept)).unwrap();
    assert_eq!(server.asked(), ["app"]);
    server.read(wanted, pass(2) + KEPT, Some(&kept)).unwrap();
    assert_eq!(server.asked()[0], first);
}

/// Nor does the plan of a day that keeps failing hold up the plan as it is, or the summaries.
#[test]
fn a_day_that_keeps_failing_does_not_hold_up_the_plan_as_it_is() {
    let mut server = Server::new();
    server.is_slow = true;
    let now = server.world.taken_at;
    let present = roadmaps::wanted(&server.world, &of("app"));
    let mut kept = server.read(&present, now, None).unwrap();
    server.asked();
    let silent: fn() -> ClientError = || ClientError::Status(503);
    server
        .fails
        .borrow_mut()
        .insert("app then".to_owned(), silent);
    let mut shown = of("app");
    shown.at = Some(now - SignedDuration::from_hours(24));
    let wanted = roadmaps::wanted(&server.world, &shown);
    kept = server.read(&wanted, now + KEPT, Some(&kept)).unwrap();
    assert_eq!(server.asked(), ["app"], "the day, which is on screen");
    let next = now + KEPT + SignedDuration::from_secs(10);
    kept = server.read(&wanted, next, Some(&kept)).unwrap();
    assert_eq!(server.asked(), ["app", "arc", "lab", "ops", "web", "app"]);
    assert!(kept.plans.iter().all(|p| p.failure.is_none()));
    assert!(kept.past[0].failure.is_some());
}

/// Where all fail, each is asked for in turn, the whole plans too.
#[test]
fn whole_plans_that_all_fail_are_asked_for_in_turn() {
    let mut server = Server::new();
    server.is_slow = true;
    let now = server.world.taken_at;
    let wanted = roadmaps::wanted_by_graph(&server.world);
    let silent: fn() -> ClientError = || ClientError::Status(503);
    for project in ["app", "lab", "ops"] {
        server.fails.borrow_mut().insert(project.to_owned(), silent);
    }
    let mut kept = None;
    let mut asked = Vec::new();
    for n in 0..6 {
        let at = now + SignedDuration::from_secs(10 * n);
        kept = Some(server.read(&wanted, at, kept.as_ref()).unwrap());
        asked.extend(server.asked());
    }
    assert_eq!(asked, ["app", "lab", "ops", "app", "lab", "ops"]);
}

/// However narrow the plan is beside what follows from it, a task's title and the heads are read.
#[test]
fn an_open_plan_has_its_titles_at_any_width() {
    let s = opened();
    for cols in 100..=171 {
        let text = page(&s, &mut app(), cols);
        for said in [
            "app-3 Phase 2: every",
            "app-21 Frame path",
            "app-41 Move frames",
            "app-45 Pick the radio",
            "app-46 Drop counters",
        ] {
            assert!(text.contains(said), "no {said:?} at {cols}\n{text}");
        }
        assert!(!text.contains("in stepr"), "{cols}\n{text}");
    }
}

/// Beside an open plan, a project's words end before what is in flight and on you, at any width.
#[test]
fn a_projects_words_never_run_under_what_is_at_their_right() {
    let mut s = opened();
    for is_old in [false, true] {
        if is_old {
            let Some(Answer::Answered(read)) = &mut s.roadmaps else {
                panic!("the roadmaps are read");
            };
            for plan in &mut read.plans {
                plan.failure = Some("out of time".to_owned());
            }
        }
        for cols in 100..=171 {
            let text = page(&s, &mut app(), cols);
            let line = |start: &str| {
                let line = text.lines().find(|l| l.starts_with(start));
                let line = line.unwrap_or_else(|| panic!("no {start:?} at {cols}\n{text}"));
                line.split('│').next().unwrap().trim_end().to_owned()
            };
            let all = if is_old {
                "▲ Phase 2 of 3"
            } else {
                "Phase 2 of 3"
            };
            let busy = line(" app  ");
            let (words, rest) = busy.split_once('◆').expect("it is on you");
            assert_eq!(rest, " 2  4 in flight", "{cols}: {busy}");
            let words = words.strip_prefix(" app  ").unwrap();
            let is_whole = words.trim_end() == all;
            assert!(words.ends_with(' '), "{cols}: {busy}");
            assert!(is_whole || words.ends_with("… "), "{cols}: {busy}");
            let all = if is_old {
                "▲ Phase 1 of 2"
            } else {
                "Phase 1 of 2"
            };
            let ops = line(" ops  ");
            assert!(ops.contains(&format!("{all} ")), "{cols}: {ops}");
            assert!(ops.ends_with("2 in flight"), "{cols}: {ops}");
        }
    }
}

/// A server from before the route is no failure, and one that won't say what has changed still
/// gives the plan.
#[test]
fn an_old_server_is_told_from_one_that_refuses_a_date() {
    let server = Server::new();
    let now = server.world.taken_at;
    let wanted = roadmaps::wanted(&server.world, &of("app"));
    let old: fn() -> ClientError = || refused(ExitCode::NotFound, "no such route");
    server.fails.borrow_mut().insert("app".to_owned(), old);
    let read = server.read(&wanted, now, None);
    assert_eq!(Answer::of(read), Answer::TooOld);

    let asked = RefCell::new(Vec::new());
    let get = |project: &ProjectKey, what: &Asked, changes: bool| {
        asked.borrow_mut().push(changes);
        if changes && matches!(what, Asked::Whole { .. }) {
            return Err(refused(ExitCode::BadInput, "no events that old"));
        }
        Ok(plan(&server.world, project, what))
    };
    let board = roadmaps::Board::of(&server.world);
    let read = roadmaps::read_with(get, &board, &wanted[..1], now, None, Instant::now).unwrap();
    assert_eq!(asked.take(), [true, false]);
    assert_eq!(
        read.plans[0].no_changes.as_deref(),
        Some("no events that old")
    );
    assert!(read.plans[0].whole().is_some() && read.plans[0].failure.is_none());
}

/// The plan of a date never changes, so it is read once, and only the last few are kept.
#[test]
fn a_date_is_read_once() {
    let mut server = Server::new();
    let now = server.world.taken_at;
    let day = |n: i64| now - SignedDuration::from_hours(24 * n);
    let at = |n: i64| Want {
        project: key("app"),
        asked: Asked::At(day(n)),
    };
    let mut kept = server.read(&[at(1)], now, None).unwrap();
    for task in &mut server.world.tasks {
        task.rev = task.rev.next().unwrap();
    }
    kept = server
        .read(&[at(1)], now + KEPT + KEPT, Some(&kept))
        .unwrap();
    assert_eq!(server.asked(), ["app"]);
    // But one that was cut is asked for again after a while.
    let mut cut = kept.clone();
    cut.past[0].view.as_mut().unwrap().truncated = true;
    server.read(&[at(1)], now, Some(&cut)).unwrap();
    assert_eq!(server.asked(), Vec::<String>::new());
    server.read(&[at(1)], now + KEPT, Some(&cut)).unwrap();
    assert_eq!(server.asked(), ["app"]);
    for n in 2..=20 {
        kept = server.read(&[at(n)], now, Some(&kept)).unwrap();
    }
    assert_eq!(kept.past.len(), 16);
    assert!(kept.past.iter().any(|p| p.asked == Asked::At(day(20))));
}

/// From your last look where you have one; else by the hour, so that it stands between polls.
#[test]
fn the_changes_are_since_your_last_look() {
    let mut s = unread();
    let since = |s: &Snapshot| roadmaps::since(s, &s.projects[0]);
    assert_eq!(since(&s), "2026-12-16T09:00:00Z".parse().unwrap());
    s.projects[0].created_at = "2026-12-20T08:00:00Z".parse().unwrap();
    assert_eq!(since(&s), s.projects[0].created_at);
    s.projects[0].created_at = Timestamp::UNIX_EPOCH;
    s.you = None;
    let first = since(&s);
    assert_eq!(first, "2026-12-29T17:00:00Z".parse().unwrap());
    s.taken_at += SignedDuration::from_secs(10);
    assert_eq!(since(&s), first);
}

/// How far back the changes go isn't called your last look where it isn't one.
#[test]
fn only_a_look_of_yours_is_called_one() {
    let changed = |s: &mut Snapshot| {
        s.roadmaps = None;
        read(s, &of("app"));
        let mut options = Options {
            alone: Alone::Changed,
            ..app()
        };
        page(s, &mut options, 171)
    };
    let mut s = unread();
    s.projects[0].created_at = Timestamp::UNIX_EPOCH;
    assert!(changed(&mut s).contains(", your last look"));
    // Long ago, which the changes don't go back to.
    let look = s.you.as_mut().unwrap().last_read.as_mut().unwrap();
    look.created_at = s.taken_at - SignedDuration::from_hours(24 * 45);
    let text = changed(&mut s);
    assert!(
        text.contains(", 30 days back: your last look was before that"),
        "{text}"
    );
    // You have looked since the plan was read: the date stands alone until it is read again.
    let mut looked = opened();
    let look = looked.you.as_mut().unwrap().last_read.as_mut().unwrap();
    look.created_at = looked.taken_at;
    let mut options = Options {
        alone: Alone::Changed,
        ..app()
    };
    let text = page(&looked, &mut options, 171);
    assert!(text.contains("│ since Dec 16\n"), "{text}");
    s.you = None;
    let text = changed(&mut s);
    assert!(
        text.contains(", a day back: nothing here says when you last looked"),
        "{text}"
    );
    s.projects[0].created_at = s.taken_at - SignedDuration::from_hours(2);
    let text = changed(&mut s);
    assert!(
        text.contains(", when the project was created or imported"),
        "{text}"
    );
}

/// A snapshot file holds the roadmaps as they were read.
#[test]
fn a_snapshot_file_keeps_the_roadmaps() {
    let s = opened();
    let text = serde_json::to_string(&s).unwrap();
    let back: Snapshot = serde_json::from_str(&text).unwrap();
    assert_eq!(back, s);
}

/// The list and an open plan, in every part shown alone, draw on a pane of any size.
#[test]
fn the_tab_draws_on_a_pane_of_any_size() {
    let s = opened();
    let alone = [Alone::Nothing, Alone::Drift, Alone::Changed];
    let sizes = (0..=180).flat_map(|cols| [0, 1, 2, 3, 5, 9, 40].map(|rows| (cols, rows)));
    for size in sizes {
        for screen in [Screen::Roadmap, Screen::Roadmap.text_form()] {
            draw(&s, &mut Options::default(), size, screen);
            for alone in alone {
                let mut options = Options { alone, ..app() };
                draw(&s, &mut options, size, screen);
            }
        }
    }
}
