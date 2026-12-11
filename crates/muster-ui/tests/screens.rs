//! What the screens say, read as text: the model's facts from the fixtures, and the
//! narrow form, which is the text twin of `@overview`.

use jiff::tz::TimeZone;
use muster_ui::canvas::{Canvas, Pixels};
use muster_ui::model::{Attention, Freshness, Model};
use muster_ui::screens::{self, Screen};
use muster_ui::snapshot::Snapshot;
use muster_ui::theme::{Mode, Theme};

fn fixture(name: &str) -> Snapshot {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The screen as lines of text, as `rex capture` would read the pane.
fn text(snapshot: &Snapshot, screen: Screen, cols: u16, rows: u16) -> String {
    let model = Model::new(snapshot, snapshot.taken_at, TimeZone::UTC);
    let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Light), Pixels::TextOnly);
    screens::draw(screen, &model, &mut canvas);
    let frame = canvas.finish();
    let area = frame.cells.area;
    (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| frame.cells[(x, y)].symbol().to_owned())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn the_model_finds_who_waits_on_the_human_and_who_needs_a_look() {
    let s = fixture("needs-you");
    let m = Model::new(&s, s.taken_at, TimeZone::UTC);
    let ids: Vec<String> = m.needs_you.iter().map(|n| n.id.to_string()).collect();
    // Both hold two tasks; the older block comes first.
    assert_eq!(ids, ["uwb-142", "mus-61"]);
    assert_eq!(m.needs_you[0].holding.len(), 2);
    assert_eq!(m.strips.len(), 7);
    assert_eq!(m.strips[0].attention, Attention::LeaseEnding);
    assert_eq!(m.strips[0].task.to_string(), "uwb-151");
    assert_eq!(m.strips[1].attention, Attention::Quiet);
    assert_eq!(m.counts.on_you, 2);
    assert_eq!(m.counts.claimed, 7);
    assert!(matches!(m.freshness, Freshness::Live { .. }));
    let (_, warn, fail) = m.check_levels();
    assert_eq!((warn, fail), (1, 0));
}

#[test]
fn the_vitals_come_from_the_metrics_text() {
    let s = fixture("needs-you");
    let m = Model::new(&s, s.taken_at, TimeZone::UTC);
    let read = m.vitals.read_p95_ms.unwrap();
    assert!((5.0..30.0).contains(&read), "{read}");
    assert_eq!(m.vitals.memory.len(), 2);
    assert_eq!(m.vitals.expiries, Some(3.0));
    // The notifier doesn't export its metrics yet: absent, not zero.
    assert_eq!(m.vitals.notifier_lag_p95_s, None);
    assert_eq!(m.vitals.notices, []);
}

#[test]
fn an_answer_too_old_to_vouch_for_is_said_so() {
    let mut s = fixture("all-clear");
    s.answered_at = s
        .taken_at
        .checked_sub(jiff::SignedDuration::from_secs(45))
        .ok();
    let m = Model::new(&s, s.taken_at, TimeZone::UTC);
    assert!(matches!(m.freshness, Freshness::CannotVouch { .. }));
    let page = text(&s, Screen::Narrow, 54, 57);
    assert!(page.contains("can't confirm: no answer for 45 s"), "{page}");
}

#[test]
fn the_narrow_form_keeps_the_overviews_reading_order() {
    let s = fixture("needs-you");
    let page = text(&s, Screen::Overview, 54, 57);
    let order = [
        "NEEDS YOU 2",
        "AGENTS 7",
        "HORIZON",
        "VITALS",
        "WATCHING FOR YOU",
        "BOARD",
    ];
    let at: Vec<usize> = order
        .iter()
        .map(|h| page.find(h).unwrap_or_else(|| panic!("{h} in\n{page}")))
        .collect();
    assert!(at.windows(2).all(|w| w[0] < w[1]), "{page}");
    assert!(page.contains("◆ uwb-142 blocked on you"), "{page}");
    // The lease of uwb-151 is a four-cell bar in the text form, in warn.
    assert!(page.contains("■□□□ 2m"), "{page}");
}

#[test]
fn the_all_clear_states_the_calm_and_its_receipt() {
    let s = fixture("all-clear");
    let page = text(&s, Screen::Overview, 171, 57);
    assert!(page.contains("Nothing needs you."), "{page}");
    assert!(page.contains("RECEIPT: WHAT WAS CHECKED"), "{page}");
    assert!(page.contains("✓ 0 blocked on a person"), "{page}");
    // What the API can't give yet is said, never faked.
    assert!(page.contains("not available yet"), "{page}");
    let stale = fixture("cannot-vouch");
    let page = text(&stale, Screen::Overview, 171, 57);
    assert!(
        page.contains("Can't confirm: musterd unreachable"),
        "{page}"
    );
    assert!(page.contains("Nothing needed you then."), "{page}");
}

/// The all-clear fixture with one doctor check at fail.
fn all_clear_but_failing() -> Snapshot {
    let mut s = fixture("all-clear");
    let mut value = serde_json::to_value(&s).unwrap();
    value["doctor"]["checks"][0]["level"] = serde_json::Value::from("fail");
    value["doctor"]["checks"][0]["detail"] = serde_json::Value::from("no answer in 5 s");
    s = serde_json::from_value(value).unwrap();
    s
}

#[test]
fn a_failing_check_breaks_the_all_clear_in_every_form() {
    let calm = fixture("all-clear");
    for (screen, cols) in [(Screen::Overview, 160), (Screen::Narrow, 60)] {
        assert!(text(&calm, screen, cols, 60).contains("Nothing needs you."));
    }
    let s = all_clear_but_failing();
    for (screen, cols) in [
        (Screen::Overview, 160),
        (Screen::Overview, 120),
        (Screen::Narrow, 60),
        (Screen::Health, 160),
    ] {
        let shown = text(&s, screen, cols, 60);
        assert!(
            !shown.contains("Nothing needs you"),
            "{screen:?} {cols}:\n{shown}"
        );
        assert!(
            !shown.contains("nothing needs you"),
            "{screen:?} {cols}:\n{shown}"
        );
        assert!(
            shown.contains("✕ 1 check fails"),
            "{screen:?} {cols}:\n{shown}"
        );
        if screen != Screen::Health {
            assert!(
                shown.contains("Not calm: 1 check fails."),
                "{screen:?}:\n{shown}"
            );
            assert!(
                shown.contains("✕ database  no answer in 5 s"),
                "{screen:?}:\n{shown}"
            );
        }
    }
}

/// The frame of `screen`, drawn as the pane draws it.
fn frame(snapshot: &Snapshot, screen: Screen, cols: u16, rows: u16) -> muster_ui::canvas::Frame {
    let model = Model::new(snapshot, snapshot.taken_at, TimeZone::UTC);
    let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Dark), Pixels::Drawn);
    screens::draw(screen, &model, &mut canvas);
    canvas.finish()
}

#[test]
fn tabs_keys_cards_and_strips_answer_a_click() {
    use muster_ui::canvas::Target;
    let s = fixture("needs-you");
    for (cols, rows) in [(200, 60), (120, 50), (80, 60)] {
        let f = frame(&s, Screen::Overview, cols, rows);
        let text_at = |target: &Target| {
            let (area, _) = f.hot.iter().find(|(_, t)| t == target).unwrap();
            (area.x..area.right())
                .map(|x| f.cells[(x, area.y)].symbol().to_owned())
                .collect::<String>()
        };
        if cols >= 100 {
            assert_eq!(text_at(&Target::Key('5')), "5 Health");
        }
        assert!(text_at(&Target::Key('q')).contains("quit"));
        // Each card and each strip opens its task; the cards come first.
        let tasks: Vec<String> = f
            .hot
            .iter()
            .filter_map(|(_, t)| match t {
                Target::Task(id) => Some(id.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(tasks[..2], ["uwb-142", "mus-61"], "{cols}");
        assert!(tasks.contains(&"uwb-151".to_owned()), "{cols}: {tasks:?}");
        // A click in a card's body finds the card.
        let (card, _) = f
            .hot
            .iter()
            .find(|(_, t)| *t == Target::Task("uwb-142".parse().unwrap()))
            .unwrap();
        let (_, found) = f.target_at(card.x + 3, card.y + 2).unwrap();
        assert_eq!(*found, Target::Task("uwb-142".parse().unwrap()));
    }
}

#[test]
fn a_clicked_task_reads_as_muster_show_and_scrolls() {
    let s = fixture("needs-you");
    let model = Model::new(&s, s.taken_at, TimeZone::UTC);
    let id = "uwb-142".parse().unwrap();
    let mut canvas = Canvas::new(120, 12, Theme::new(Mode::Light), Pixels::Drawn);
    let most = screens::detail::draw(&model, &mut canvas, Screen::Overview, &id, 0);
    let f = canvas.finish();
    let shown: String = (0..f.cells.area.height)
        .map(|y| {
            (0..f.cells.area.width)
                .map(|x| f.cells[(x, y)].symbol().to_owned())
                .collect::<String>()
                + "\n"
        })
        .collect();
    assert!(shown.contains("$ muster show uwb-142 --notes"), "{shown}");
    assert!(shown.contains("uwb-142  "), "{shown}");
    assert!(shown.contains("status    blocked"), "{shown}");
    assert!(shown.contains(" esc  back"), "{shown}");
    assert!(most > 0, "a 12-row pane can't hold the whole task");
    // A task that wasn't read says so, and how to read it.
    let other = "zzz-1".parse().unwrap();
    let mut canvas = Canvas::new(120, 12, Theme::new(Mode::Light), Pixels::Drawn);
    screens::detail::draw(&model, &mut canvas, Screen::Overview, &other, 0);
    let f = canvas.finish();
    let row: String = (0..120)
        .map(|x| f.cells[(x, 4)].symbol().to_owned())
        .collect();
    assert!(
        row.contains("zzz-1 wasn't read with the last answers."),
        "{row}"
    );
}

#[test]
fn a_hover_highlight_raises_plain_cells_and_keeps_colours() {
    let s = fixture("needs-you");
    let model = Model::new(&s, s.taken_at, TimeZone::UTC);
    let theme = Theme::new(Mode::Light);
    let mut canvas = Canvas::new(200, 60, theme, Pixels::Drawn);
    screens::draw(Screen::Overview, &model, &mut canvas);
    let (area, _) = canvas.target_at(60, 6).cloned().unwrap();
    canvas.highlight(area);
    let f = canvas.finish();
    let raised = theme.cell(muster_ui::theme::Ink::Panel2);
    let pane = theme.cell(muster_ui::theme::Ink::Pane);
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            assert_ne!(f.cells[(x, y)].bg, pane, "({x}, {y}) wasn't raised");
        }
    }
    assert_eq!(f.cells[(area.x + 1, area.y + 1)].bg, raised);
    for m in f.marks.iter().filter(|m| m.area.intersects(area)) {
        assert_eq!(m.bg.cell(), raised);
    }
}

#[test]
fn health_draws_no_chart_of_one_sample_and_fits_a_short_pane() {
    use muster_ui::graphic::Graphic;
    let mut s = fixture("needs-you");
    let charts = |s: &Snapshot| {
        frame(s, Screen::Health, 170, 57)
            .marks
            .iter()
            .filter(|m| matches!(m.graphic, Graphic::Spark { .. }))
            .count()
    };
    assert_eq!(charts(&s), 2, "the fixture's history is charted");
    s.samples.truncate(1);
    assert_eq!(charts(&s), 0, "one sample is a bullet, not a chart");
    // 92 × 48 cells, short for two columns of nine panels: the ok checks are
    // counted rather than listed, the charts give rows back, and the last panel still
    // fits above the key row.
    let s = fixture("needs-you");
    let shown = text(&s, Screen::Health, 92, 48);
    assert!(shown.contains("✓ 29 ok"), "{shown}");
    assert!(shown.contains("▲ tailscale keys"), "{shown}");
    assert!(shown.contains("PUSHES AND THE STORE"), "{shown}");
}

#[test]
fn a_tall_wide_pane_uses_its_height() {
    let s = fixture("needs-you");
    let m = Model::new(&s, s.taken_at, TimeZone::UTC);
    let short = text(&s, Screen::Overview, 330, 57);
    let tall = text(&s, Screen::Overview, 330, 100);
    // More of what was recorded: every line of the last 2 hours.
    let last = &m.recorded[m.recorded.len() - 1];
    let line = format!("{}  {:<9}{}", m.clock(last.at), last.verb, last.what);
    assert!(tall.contains(&line), "{tall}");
    assert!(!short.contains(&line), "{short}");
    // The board's counts in words, older notes on the strips, the ready queue.
    assert!(tall.contains("1 on you · 5 claimed"), "{tall}");
    assert!(tall.contains("58m progress signing key loaded"), "{tall}");
    assert!(tall.contains("○ mus-76  ready work 0"), "{tall}");
}

#[test]
fn the_two_column_form_is_drawn_as_it_is_on_any_height() {
    let s = fixture("needs-you");
    let lines = |rows| {
        text(&s, Screen::Overview, 130, rows)
            .lines()
            .take(40)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(lines(60), lines(120));
}

#[test]
fn a_strip_shows_the_first_sentence_of_its_newest_note_without_markers() {
    let text_of = |snapshot: &Snapshot| text(snapshot, Screen::Overview, 240, 57);
    let mut json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/needs-you.json"),
        )
        .unwrap(),
    )
    .unwrap();
    for d in json["details"].as_array_mut().unwrap() {
        if d["task"]["id"] == "mus-88" {
            let notes = d["notes"].as_array_mut().unwrap();
            let last = notes.last_mut().unwrap();
            last["body"] = serde_json::Value::from(
                "## Status\n\n**Batches** per recipient, e.g. `ntfy` first. The rest waits.",
            );
        }
    }
    let s: Snapshot = serde_json::from_value(json).unwrap();
    let shown = text_of(&s);
    assert!(
        shown.contains("progress Batches per recipient, e.g. ntfy first."),
        "{shown}"
    );
    assert!(!shown.contains("The rest waits"), "{shown}");
    assert!(!shown.contains("**"), "{shown}");
}

#[test]
fn a_task_wraps_at_a_reading_measure_on_a_wide_pane() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/needs-you.json");
    let mut json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let long = "word ".repeat(200);
    for d in json["details"].as_array_mut().unwrap() {
        d["task"]["body"] =
            serde_json::Value::from(format!("{long}\n\n- {long}\n\n```\n{long}\n```"));
    }
    let s: Snapshot = serde_json::from_value(json).unwrap();
    let model = Model::new(&s, s.taken_at, TimeZone::UTC);
    for d in &s.details {
        let mut canvas = Canvas::new(330, 100, Theme::new(Mode::Light), Pixels::Drawn);
        screens::detail::draw(&model, &mut canvas, Screen::Overview, &d.task.id, 0);
        let f = canvas.finish();
        // The text rows, between the section head and the key row, end by the measure.
        let mut widest = 0;
        for y in 4..99 {
            let row: String = (0..330)
                .map(|x| f.cells[(x, y)].symbol().to_owned())
                .collect();
            let used = row.trim_end().chars().count();
            widest = widest.max(used);
            assert!(
                used <= 1 + usize::from(screens::detail::MEASURE),
                "row {y} of {} runs to {used}: {row}",
                d.task.id
            );
        }
        assert!(widest > 100, "the body didn't reach the measure: {widest}");
    }
}
