//! Every screen draws on a pane of any size: the live view follows its pane, which a
//! split or a drag can make a few columns wide or a row high, and a screen that panics
//! there ends it.

use std::panic::{AssertUnwindSafe, catch_unwind};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use muster_ui::Render;
use muster_ui::canvas::{Canvas, Pixels};
use muster_ui::focus::Focus;
use muster_ui::graphic::CellSize;
use muster_ui::model::Model;
use muster_ui::screens::agents::{Drawn, Options, draw_with};
use muster_ui::screens::{LEAST_COLS, Screen};
use muster_ui::snapshot::Snapshot;
use muster_ui::theme::{Mode, Style, Theme};

#[test]
fn every_screen_draws_on_a_pane_of_any_size() {
    let mut fixtures = vec![("empty", Snapshot::empty(Timestamp::UNIX_EPOCH))];
    for (name, text) in [
        ("agents", include_str!("fixtures/agents.json")),
        ("needs-you", include_str!("fixtures/needs-you.json")),
        ("roadmap", include_str!("fixtures/roadmap.json")),
        (
            "since-you-left",
            include_str!("fixtures/since-you-left.json"),
        ),
    ] {
        fixtures.push((name, serde_json::from_str(text).expect("a fixture")));
    }
    let screens = [
        Screen::Overview,
        Screen::Narrow,
        Screen::Roadmap,
        Screen::Graph,
        Screen::Agents,
        Screen::Inbox,
        Screen::Health,
        Screen::Debrief,
    ];
    let mut screens: Vec<Screen> = screens
        .into_iter()
        .flat_map(|s| [s, s.text_form()])
        .collect();
    screens.dedup();
    for (name, snapshot) in &fixtures {
        let model = Model::new(snapshot, snapshot.taken_at, TimeZone::UTC);
        let task = snapshot.tasks.first().map(|t| t.id.clone());
        let agent = snapshot
            .tasks
            .iter()
            .find_map(|t| t.claim.as_ref().map(|c| c.agent.clone()));
        // A screen alone, then each thing a click or a key opens over it.
        let over = [
            (None, None),
            (task.clone(), None),
            (None, task.clone().map(Focus::Outside)),
            (None, task.map(Focus::Task)),
            (None, agent.map(Focus::Agent)),
            (None, Some(Focus::NeedsYou)),
        ];
        for &screen in &screens {
            // Every width to past the narrowest one laid out, at a few heights; then
            // the low heights at the widths where a layout changes.
            let narrow = (0..=13)
                .chain([16, 24])
                .flat_map(|c| [0, 1, 3, 40].map(|r| (c, r)));
            let low = [40, 59, 60, 80, 99, 100, 149, 150, 177]
                .into_iter()
                .flat_map(|c| [0, 1, 2, 3, 4, 6, 9, 12].map(|r| (c, r)));
            for (cols, rows) in narrow.chain(low) {
                for (task, focus) in &over {
                    let render = Render {
                        screen,
                        cols,
                        rows,
                        cell: CellSize {
                            width: 14,
                            height: 28,
                        },
                        mode: Mode::Dark,
                        style: Style::default(),
                        tz: TimeZone::UTC,
                        task: task.clone(),
                        focus: focus.clone(),
                    };
                    for pixels in [Pixels::Drawn, Pixels::TextOnly] {
                        let drawn = catch_unwind(AssertUnwindSafe(|| {
                            let mut canvas =
                                Canvas::new(cols, rows, Theme::new(Mode::Dark), pixels);
                            muster_ui::draw(&render, &model, &mut canvas);
                            let _ = canvas.finish();
                        }));
                        assert!(
                            drawn.is_ok(),
                            "{name} {screen:?} {cols}x{rows} {task:?} {focus:?} {pixels:?}"
                        );
                    }
                }
            }
        }
    }
}

/// The live view draws the Agents tab by `draw_with`, to keep what its keys change, so
/// that way in turns a narrow pane away too.
#[test]
fn the_agents_tab_drawn_by_the_live_views_way_in_says_a_pane_is_too_narrow() {
    let snapshot: Snapshot =
        serde_json::from_str(include_str!("fixtures/agents.json")).expect("a fixture");
    let model = Model::new(&snapshot, snapshot.taken_at, TimeZone::UTC);
    for screen in [Screen::Agents, Screen::AgentsText] {
        for cols in 0..LEAST_COLS {
            for rows in [0, 1, 3, 40] {
                let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Dark), Pixels::TextOnly);
                let mut options = Options {
                    from: 3,
                    ..Options::default()
                };
                let drawn = draw_with(&model, &mut canvas, screen, &mut options);
                let at = format!("{screen:?} {cols}x{rows}");
                assert_eq!(drawn, Drawn::default(), "{at}");
                // Where the reader was is kept for when the pane is wider again.
                assert_eq!(options.from, 3, "{at}");
                // Narrower, the words are cut short too.
                if cols >= 10 && rows > 0 {
                    let cells = canvas.finish().cells;
                    let top: String = (0..cols).map(|x| cells[(x, 0)].symbol()).collect();
                    assert_eq!(top.trim_end(), "too narrow", "{at}");
                }
            }
        }
    }
}
