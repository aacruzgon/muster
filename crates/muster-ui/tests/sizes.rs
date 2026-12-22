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
use muster_ui::screens::Screen;
use muster_ui::snapshot::Snapshot;
use muster_ui::theme::{Mode, Style, Theme};

#[test]
fn every_screen_draws_on_a_pane_of_any_size() {
    let mut fixtures = vec![("empty", Snapshot::empty(Timestamp::UNIX_EPOCH))];
    for (name, text) in [
        ("needs-you", include_str!("fixtures/needs-you.json")),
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
        Screen::Graph,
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
            (None, task.map(Focus::Task)),
            (None, agent.map(Focus::Agent)),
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
