//! Every count the screens write agrees in number with its noun (GitHub #859): no
//! `1 tasks`, no `+1 more agents`. The worlds are the fixtures cut down, one array at a time
//! and all of them, to one of each thing, and every screen is drawn from each at
//! several sizes, the detail screens and the text forms too.

use jiff::tz::TimeZone;
use muster_ui::Render;
use muster_ui::canvas::{Canvas, Pixels};
use muster_ui::focus::Focus;
use muster_ui::graphic::CellSize;
use muster_ui::model::Model;
use muster_ui::screens::Screen;
use muster_ui::snapshot::Snapshot;
use muster_ui::theme::{Mode, Style, Theme};
use serde_json::Value;

const FIXTURES: [&str; 9] = [
    "agent-detail",
    "agents",
    "all-clear",
    "cannot-vouch",
    "graph",
    "needs-you",
    "since-you-left",
    "task-detail",
    "task-view",
];

/// The arrays a world is cut down by, as JSON pointers.
const ARRAYS: [&str; 9] = [
    "/projects",
    "/tasks",
    "/ready",
    "/details",
    "/doctor/checks",
    "/agents/answered/agents",
    "/history/answered/tasks",
    "/dossiers/details",
    "/graph/answered/roots",
];

const SCREENS: [Screen; 11] = [
    Screen::Overview,
    Screen::Graph,
    Screen::GraphText,
    Screen::Agents,
    Screen::AgentsText,
    Screen::Health,
    Screen::Narrow,
    Screen::Inbox,
    Screen::InboxText,
    Screen::Debrief,
    Screen::DebriefText,
];

/// The nouns that take an `s` for any count but 1, as the screens count them.
const NOUNS: [&str; 22] = [
    "tasks",
    "checks",
    "agents",
    "events",
    "notes",
    "items",
    "notices",
    "projects",
    "lines",
    "leases",
    "interrupts",
    "steps",
    "runs",
    "hops",
    "expiries",
    "days",
    "claims",
    "sessions",
    "rules",
    "bands",
    "lanes",
    "inboxes",
];

fn fixture(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// `world` with the arrays at `which` cut to their first element, and its first agent.
fn cut(world: &Value, which: &[&str]) -> (Snapshot, Option<String>) {
    let mut v = world.clone();
    for pointer in which {
        if let Some(Value::Array(items)) = v.pointer_mut(pointer) {
            items.truncate(1);
        }
    }
    let agent = v
        .pointer("/agents/answered/agents/0/agent")
        .and_then(Value::as_str)
        .map(str::to_owned);
    (serde_json::from_value(v).unwrap(), agent)
}

/// The text of `render` as a pane without graphics shows it.
fn text(s: &Snapshot, render: &Render) -> String {
    let model = Model::new(s, s.taken_at, render.tz.clone());
    let mut canvas = Canvas::new(
        render.cols,
        render.rows,
        Theme::new(render.mode),
        Pixels::TextOnly,
    );
    muster_ui::draw(render, &model, &mut canvas);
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

/// The counts of one that name their noun in the plural in `line`.
fn disagreeing(line: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (at, _) in line.match_indices('1') {
        let before = line[..at].chars().next_back();
        // Not the end of 11, 21 or 1.1, or part of a name or an id.
        if before.is_some_and(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '#' | ':')) {
            continue;
        }
        let rest = &line[at + 1..];
        let Some(rest) = rest.strip_prefix(' ') else {
            continue;
        };
        // `1 more agents`, as `+1 more agents` and `1 other sessions` say it.
        let rest = rest
            .strip_prefix("more ")
            .or_else(|| rest.strip_prefix("other "))
            .unwrap_or(rest);
        let word: String = rest.chars().take_while(|c| c.is_alphabetic()).collect();
        if NOUNS.contains(&word.as_str()) {
            found.push(line.trim().to_owned());
        }
    }
    found
}

#[test]
fn no_screen_counts_one_of_a_thing_in_the_plural() {
    let tz = TimeZone::UTC;
    let mut drawn = 0;
    let mut wrong = std::collections::BTreeSet::new();
    for name in FIXTURES {
        let world = fixture(name);
        let mut cuts: Vec<Vec<&str>> = ARRAYS.iter().map(|a| vec![*a]).collect();
        cuts.push(ARRAYS.to_vec());
        cuts.push(Vec::new());
        for which in cuts {
            let (s, first) = cut(&world, &which);
            let mut focuses = vec![None];
            if let Some(task) = s.tasks.first() {
                focuses.push(Some(Focus::Task(task.id.clone())));
            }
            if let Some(agent) = first {
                focuses.push(Some(Focus::Agent(agent.parse().unwrap())));
            }
            for focus in focuses {
                for screen in SCREENS {
                    for (cols, rows) in [(40, 30), (100, 60), (220, 70)] {
                        let render = Render {
                            screen,
                            cols,
                            rows,
                            cell: CellSize::RETINA,
                            mode: Mode::Dark,
                            style: Style::Vivid,
                            tz: tz.clone(),
                            task: None,
                            focus: focus.clone(),
                        };
                        for line in text(&s, &render).lines() {
                            for said in disagreeing(line) {
                                wrong.insert(format!("{name} {which:?} {screen:?}: {said}"));
                            }
                        }
                        drawn += 1;
                    }
                }
            }
        }
    }
    assert!(drawn > 3_000, "{drawn} frames");
    let mut said: Vec<String> = wrong
        .iter()
        .map(|w| {
            w.split_once(": ")
                .map_or(w.as_str(), |(_, line)| line)
                .to_owned()
        })
        .collect();
    said.sort();
    said.dedup();
    assert!(
        said.is_empty(),
        "{} lines:\n{}",
        said.len(),
        said.join("\n")
    );
}

#[test]
fn the_check_for_a_count_of_one_sees_one() {
    assert_eq!(disagreeing("holding mus-63 · 1 tasks").len(), 1);
    assert_eq!(disagreeing("+1 more agents").len(), 1);
    assert_eq!(disagreeing("1 of 1 leases live").len(), 1);
    assert_eq!(disagreeing("+ 1 other sessions  e").len(), 1);
    assert_eq!(disagreeing("holding mus-63 · 1 task").len(), 0);
    assert_eq!(
        disagreeing("11 tasks, 21 events, 1.1 tasks, 3 tasks").len(),
        0
    );
    assert_eq!(disagreeing("+1 more agent").len(), 0);
}

/// The same count says `1 task` for one and `498 tasks` for more, where the graph shows it.
#[test]
fn a_count_of_one_and_a_count_of_many_each_take_their_own_noun() {
    let render = |screen| Render {
        screen,
        cols: 220,
        rows: 70,
        cell: CellSize::RETINA,
        mode: Mode::Dark,
        style: Style::Vivid,
        tz: TimeZone::UTC,
        task: None,
        focus: None,
    };
    let world = fixture("needs-you");
    let (many, _) = cut(&world, &[]);
    let (one, _) = cut(
        &world,
        &["/doctor/checks", "/tasks", "/agents/answered/agents"],
    );
    let screen = Screen::GraphText;
    let (shown_many, shown_one) = (text(&many, &render(screen)), text(&one, &render(screen)));
    assert!(shown_many.contains(" of 498 tasks"), "{shown_many}");
    assert!(shown_one.contains(" of 1 task"), "{shown_one}");
}
