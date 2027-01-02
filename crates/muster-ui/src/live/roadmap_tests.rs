//! The Roadmap tab in the live view: its keys, the clicks that do the same, the way to a task, to
//! the graph and to the board and back, and what its reader is asked.

use std::sync::mpsc;

use jiff::SignedDuration;
use muster_core::{ProjectKey, TaskId};
use serde_json::Value;

use super::tests::{HOSTILE, click, only_our_escapes, press, still};
use super::{Step, View};
use crate as ui;
use crate::canvas::{Plan, Target};
use crate::focus::Focus;
use crate::live::term::Input;
use crate::roadmaps::{Asked, Want};
use crate::screens::Screen;
use crate::screens::graph::LaidOut;
use crate::screens::roadmap::{Alone, Row};
use crate::snapshot::Answer;

#[path = "../../tests/worlds/roadmap.rs"]
pub(super) mod world;

fn id(text: &str) -> TaskId {
    text.parse().expect("an id")
}

fn key(text: &str) -> ProjectKey {
    text.parse().expect("a project")
}

/// The tab on a pane of `cols` by `rows`, a frame drawn, with every plan read.
fn tab(cols: u16, rows: u16) -> View {
    let mut view = still(None, None);
    view.snapshot = world::opened();
    (view.size.cols, view.size.rows) = (cols, rows);
    press(&mut view, '2');
    view
}

fn escape(view: &mut View) -> Step {
    let step = view.input(Input::Escape).expect("handled");
    view.compose().expect("a frame");
    step
}

/// Moves the selection to `row` with `j` alone.
fn select(view: &mut View, row: &Row) {
    for _ in 0..200 {
        if view.roadmap.options.row.as_ref() == Some(row) {
            return;
        }
        press(view, 'j');
    }
    panic!("j never comes to {row:?}");
}

#[test]
fn two_shows_the_roadmaps_and_escape_goes_back_to_the_same_entry() {
    let mut view = tab(171, 57);
    assert_eq!(view.screen, Screen::Roadmap);
    assert_eq!(view.screen.text_form(), Screen::RoadmapText);
    assert_eq!(Screen::RoadmapText.view(), Screen::Roadmap);
    assert_eq!(press(&mut view, '\r'), Step::Stay, "nothing is selected");
    select(&mut view, &Row::Project(key("ops")));
    assert_eq!(press(&mut view, '\r'), Step::Redraw);
    assert_eq!(view.roadmap.options.open, Some(key("ops")));
    assert_eq!(escape(&mut view), Step::Redraw);
    assert_eq!(view.roadmap.options.open, None);
    assert_eq!(view.roadmap.options.row, Some(Row::Project(key("ops"))));
    assert_eq!(escape(&mut view), Step::Redraw);
    assert_eq!(view.screen, Screen::Overview);
}

#[test]
fn a_click_opens_an_entry_at_its_task_on_you_or_its_drift() {
    for (cols, rows) in [(171, 57), (54, 57)] {
        let mut view = tab(cols, rows);
        click(&mut view, &Target::Plan(Plan::OnYou(key("app"))));
        assert_eq!(view.roadmap.options.row, Some(Row::Task(id("app-3"))));
        escape(&mut view);
        click(&mut view, &Target::Plan(Plan::Drift(key("app"))));
        assert_eq!(view.roadmap.options.alone, Alone::Drift);
        // A level at a time: the plan, the list.
        escape(&mut view);
        assert_eq!(view.roadmap.options.alone, Alone::Nothing);
        assert_eq!(view.roadmap.options.open, Some(key("app")));
        escape(&mut view);
        assert_eq!(view.roadmap.options.open, None);
    }
    // Before its plan is read whole there is no task to go to: it waits for that.
    let mut view = tab(171, 57);
    view.snapshot = world::listed();
    press(&mut view, 't');
    press(&mut view, 't');
    click(&mut view, &Target::Plan(Plan::OnYou(key("app"))));
    assert_eq!(view.roadmap.options.row, None);
    view.snapshot = world::opened();
    view.compose().expect("a frame");
    assert_eq!(view.roadmap.options.row, Some(Row::Task(id("app-3"))));
    // `d` on a selected entry is the same as the click.
    let mut view = tab(171, 57);
    assert_eq!(press(&mut view, 'd'), Step::Stay);
    press(&mut view, 'j');
    press(&mut view, 'd');
    assert_eq!(view.roadmap.options.alone, Alone::Drift);
}

/// The way from the plan to the work, and back to the same row: by key and by click.
#[test]
fn the_way_to_the_work_comes_back_to_the_same_row() {
    let mut view = tab(171, 57);
    click(&mut view, &Target::Plan(Plan::Open(key("app"))));
    let row = Row::Task(id("app-46"));
    select(&mut view, &row);
    press(&mut view, '\r');
    assert_eq!(view.details.last(), Some(&(Focus::Task(id("app-46")), 0)));
    escape(&mut view);
    assert_eq!(view.roadmap.options.row, Some(row.clone()));
    // The task's epic in the graph, and by step.
    for (k, laid_out, address) in [
        ('f', LaidOut::Links, "@graph?focus=app-21"),
        ('g', LaidOut::Steps, "@graph?by=step&under=app-21"),
    ] {
        press(&mut view, k);
        assert_eq!(view.screen, Screen::Graph);
        assert_eq!(view.graph.options.laid_out, laid_out);
        assert_eq!(view.graph.options.address(), address);
        escape(&mut view);
        assert_eq!(view.screen, Screen::Roadmap);
        assert_eq!(view.roadmap.options.row, Some(row.clone()));
        assert_eq!(view.graph.options.focus, None);
        assert_eq!(view.graph.options.laid_out, LaidOut::Links);
    }
    // A click selects what it opens.
    click(&mut view, &Target::Task(id("app-44")));
    escape(&mut view);
    assert_eq!(view.roadmap.options.row, Some(Row::Task(id("app-44"))));
    // With nothing selected it is the current phase.
    let mut view = tab(171, 57);
    click(&mut view, &Target::Plan(Plan::Open(key("app"))));
    click(&mut view, &Target::Key('f'));
    assert_eq!(view.graph.options.focus, Some(id("app-3")));
    // `f` there shows all of it, and the tab's own key is never a part of it.
    click(&mut view, &Target::Key('f'));
    assert_eq!(view.graph.options.focus, None);
    assert_eq!(press(&mut view, 'f'), Step::Stay);
    escape(&mut view);
    press(&mut view, 'f');
    press(&mut view, '1');
    press(&mut view, '3');
    assert_eq!(view.graph.options.focus, None);
    escape(&mut view);
    assert_eq!(view.screen, Screen::Overview);
}

#[test]
fn the_plans_keys_fold_it_and_show_a_part_of_it_by_key_and_by_click() {
    let mut view = tab(171, 57);
    click(&mut view, &Target::Plan(Plan::Open(key("app"))));
    click(&mut view, &Target::Plan(Plan::Fold(id("app-4"))));
    assert!(view.roadmap.options.flipped.contains(&id("app-4")));
    select(&mut view, &Row::Task(id("app-4")));
    press(&mut view, 'e');
    assert!(view.roadmap.options.flipped.is_empty());
    select_up(&mut view, &Row::More(id("app-22")));
    press(&mut view, '\r');
    assert!(view.roadmap.options.all.contains(&id("app-22")));
    for (k, alone) in [('d', Alone::Drift), ('c', Alone::Changed)] {
        for how in [press_key, click_key] {
            how(&mut view, k);
            assert_eq!(view.roadmap.options.alone, alone);
            how(&mut view, k);
            assert_eq!(view.roadmap.options.alone, Alone::Nothing);
        }
    }
    click(&mut view, &Target::Plan(Plan::List));
    assert_eq!(view.roadmap.options.open, None);
}

fn press_key(view: &mut View, k: char) {
    press(view, k);
}

fn click_key(view: &mut View, k: char) {
    click(view, &Target::Key(k));
}

/// Moves the selection up to `row` with `k` alone.
fn select_up(view: &mut View, row: &Row) {
    for _ in 0..200 {
        if view.roadmap.options.row.as_ref() == Some(row) {
            return;
        }
        press(view, 'k');
    }
    panic!("k never comes to {row:?}");
}

#[test]
fn the_brackets_step_through_the_days_and_back_to_now() {
    let mut view = tab(171, 57);
    assert_eq!(press(&mut view, '['), Step::Stay, "the list has no past");
    click(&mut view, &Target::Plan(Plan::Open(key("app"))));
    assert_eq!(press(&mut view, ']'), Step::Stay);
    click(&mut view, &Target::Key('['));
    press(&mut view, '[');
    let today = "2026-12-29T00:00:00Z".parse().expect("a time");
    assert_eq!(view.roadmap.options.at, Some(today));
    // The changes are of the plan as it is.
    press(&mut view, 'c');
    assert_eq!(view.roadmap.options.at, None);
    press(&mut view, '[');
    assert_eq!(view.roadmap.options.alone, Alone::Nothing);
    escape(&mut view);
    assert_eq!(view.roadmap.options.at, None);
    assert_eq!(view.roadmap.options.open, Some(key("app")));
    // Past where its events reach, it says why.
    let created = view.snapshot.taken_at - SignedDuration::from_hours(24);
    view.snapshot.projects[0].created_at = created;
    press(&mut view, '[');
    assert_eq!(press(&mut view, '['), Step::Redraw);
    let said = view.note.as_ref().map(|(note, _)| note.as_str());
    assert!(
        said.is_some_and(|s| s.contains("no plan from before")),
        "{said:?}"
    );
}

/// The reader is asked for what the screen shows, and for nothing while no screen shows a plan.
#[test]
fn the_reader_is_asked_for_what_is_on_the_screen() {
    let mut view = still(None, None);
    view.snapshot = world::unread();
    (view.size.cols, view.size.rows) = (171, 57);
    let (ask, asked) = mpsc::channel();
    view.roadmap.ask = Some(ask);
    let wanted = || -> Vec<Want> {
        let (_, wanted) = asked.try_iter().last().expect("something is asked");
        wanted
    };
    let is_summary = |w: &Want| w.asked == Asked::Summary;
    press(&mut view, '1');
    assert!(asked.try_recv().is_err(), "the overview shows none");
    press(&mut view, '2');
    let list = wanted();
    assert_eq!(list.len(), 5);
    assert!(list.iter().all(is_summary));
    press(&mut view, 'j');
    press(&mut view, '\r');
    let open = wanted();
    assert_eq!(open[0].project, key("app"));
    assert!(matches!(open[0].asked, Asked::Whole { closed: false, .. }));
    assert!(open[1..].iter().all(is_summary));
    press(&mut view, '[');
    assert!(matches!(wanted()[0].asked, Asked::At(_)));
    press(&mut view, ']');
    view.plan_click(Plan::Fold(id("app-2")));
    assert!(matches!(
        wanted()[0].asked,
        Asked::Whole { closed: true, .. }
    ));
    // The graph wants the plans that order its bands: of the projects that have one.
    press(&mut view, '3');
    let graph = wanted();
    let projects: Vec<String> = graph.iter().map(|w| w.project.to_string()).collect();
    assert_eq!(projects, ["app", "lab", "ops"]);
    assert!(!graph.iter().any(is_summary));
    press(&mut view, '4');
    assert!(asked.try_recv().is_err());
}

/// The wheel scrolls the column under it, as far as the frame drawn allows.
#[test]
fn the_wheel_scrolls_the_column_under_it() {
    let mut view = tab(171, 30);
    click(&mut view, &Target::Plan(Plan::Open(key("app"))));
    let left = view.roadmap.drawn.left.expect("a left column");
    assert!(view.roadmap.drawn.most > 0 && left.most > 0);
    assert_eq!(view.wheel(1, 100, 10), Step::Redraw);
    assert!(view.roadmap.options.from > 0);
    assert_eq!(view.roadmap.options.left_from, 0);
    assert_eq!(view.wheel(1, 5, 10), Step::Redraw);
    assert!(view.roadmap.options.left_from > 0);
}

/// Titles, criteria and reasons are what agents wrote, and reach the pane as text alone.
#[test]
fn hostile_text_in_a_plan_never_reaches_the_pane_as_an_escape() {
    let mut view = tab(171, 120);
    let mut json = serde_json::to_value(&view.snapshot).expect("a snapshot");
    let Some(plans) = json["roadmaps"]["answered"]["plans"].as_array_mut() else {
        panic!("the plans are read");
    };
    for plan in plans {
        for title in ["/view/root/title", "/view/current/title"] {
            if let Some(title) = plan.pointer_mut(title) {
                *title = HOSTILE.into();
            }
        }
        for list in ["nodes", "unplaced", "next", "changes"] {
            let entries = plan["view"].get_mut(list).and_then(Value::as_array_mut);
            for entry in entries.into_iter().flatten() {
                for text in ["title", "reason"] {
                    if let Some(text) = entry.get_mut(text) {
                        *text = HOSTILE.into();
                    }
                }
                let gate = entry.get_mut("gate").and_then(Value::as_array_mut);
                gate.into_iter().flatten().for_each(|c| *c = HOSTILE.into());
            }
        }
    }
    view.snapshot = serde_json::from_value(json).expect("a snapshot");
    assert!(matches!(view.snapshot.roadmaps, Some(Answer::Answered(_))));
    for cols in [171, 54] {
        view.size.cols = cols;
        for open in [false, true] {
            if open {
                view.plan_click(Plan::Open(key("app")));
            }
            for key in ['t', 'd', 'd', 'c'] {
                view.key(key);
                view.shown = None;
                view.frame().expect("a frame");
                let mut out = String::new();
                crate::live::cells::draw(&mut out, None, view.shown.as_ref().expect("a frame"));
                only_our_escapes(&out);
            }
            view.plan_click(Plan::List);
        }
    }
}
