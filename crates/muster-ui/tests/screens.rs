//! What the screens say, read as text: the model's facts from the fixtures, and the
//! narrow form, which is the text twin of `@overview`.

use std::fmt::Write as _;

use jiff::tz::TimeZone;
use muster_ui::canvas::Frame;
use muster_ui::canvas::{Canvas, Pixels, Target};
use muster_ui::graphic::{Graphic, Tone};
use muster_ui::model::{Attention, DrawnAt, Freshness, Model, STALE_AFTER, Yours};
use muster_ui::screens::{self, Screen};
use muster_ui::snapshot::{Answer, Snapshot};
use muster_ui::theme::{Ink, Mode, Style, Theme};

#[expect(
    dead_code,
    reason = "tests/details.rs and tests/golden.rs use the rest"
)]
mod common;

use common::{fixture, three_machines, with_more_agents};

/// Runs `work`, whose time should grow with its text and not with the text's square, and fails
/// if it isn't done in five minutes. At 4 MiB the square takes far longer than that, so the
/// limit only has to end a hang, and is far above what a loaded machine takes.
fn without_hanging(work: impl FnOnce() + Send + 'static) {
    let (done, finished) = std::sync::mpsc::channel();
    let working = std::thread::spawn(move || {
        work();
        let _ = done.send(());
    });
    assert_ne!(
        finished.recv_timeout(std::time::Duration::from_mins(5)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout),
        "still at it after five minutes"
    );
    // Done, or a failed assertion in `work`, which `join` hands on.
    if let Err(failed) = working.join() {
        std::panic::resume_unwind(failed);
    }
}

/// The screen as lines of text, as `rex capture` would read the pane.
fn text(snapshot: &Snapshot, screen: Screen, cols: u16, rows: u16) -> String {
    let model = Model::new(snapshot, snapshot.taken_at, TimeZone::UTC);
    let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Light), Pixels::TextOnly);
    screens::draw(screen, &model, &mut canvas);
    lines(&canvas.finish())
}

/// A frame's cells as lines of text.
fn lines(frame: &Frame) -> String {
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
    assert_eq!(m.needs_you[0].holding.as_ref().map(Vec::len), Some(2));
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
            assert_eq!(text_at(&Target::Key('6')), "6 Health");
        }
        assert!(text_at(&Target::Key('q')).contains("quit"));
        // Each card opens its task, and each strip its agent; the cards come first.
        let agents: Vec<String> = f
            .hot
            .iter()
            .filter_map(|(_, t)| match t {
                Target::Agent(id) => Some(id.to_string()),
                _ => None,
            })
            .collect();
        assert!(
            agents.contains(&"mac:uwb-fw-ota".to_owned()),
            "{cols}: {agents:?}"
        );
        let tasks: Vec<String> = f
            .hot
            .iter()
            .filter_map(|(_, t)| match t {
                Target::Task(id) => Some(id.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(tasks[..2], ["uwb-142", "mus-61"], "{cols}");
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
fn the_two_column_form_is_the_same_on_every_height_that_holds_it() {
    let s = fixture("needs-you");
    let lines = |rows| {
        text(&s, Screen::Overview, 130, rows)
            .lines()
            .take(80)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(lines(90), lines(120));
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

/// Row `y` of `f` as text, a wide character once: the cell it hides is skipped.
fn row_text(f: &Frame, y: u16) -> String {
    let mut out = String::new();
    let mut skip = 0;
    for x in 0..f.cells.area.width {
        if skip > 0 {
            skip -= 1;
            continue;
        }
        let symbol = f.cells[(x, y)].symbol();
        skip = muster_ui::canvas::width(symbol).saturating_sub(1);
        out.push_str(symbol);
    }
    out.trim_end().to_owned()
}

/// The opened task `mus-88` of the task-view fixture, `cols` wide, in `theme`.
fn task_view(cols: u16, rows: u16, theme: Theme) -> Frame {
    let s = fixture("task-view");
    let model = Model::new(&s, s.taken_at, TimeZone::UTC);
    let mut canvas = Canvas::new(cols, rows, theme, Pixels::Drawn);
    let id = "mus-88".parse().unwrap();
    screens::detail::draw(&model, &mut canvas, Screen::Overview, &id, 0);
    canvas.finish()
}

/// The first cell at or after the start of `word` in the task's text rows.
fn cell_of<'f>(f: &'f Frame, word: &str) -> &'f ratatui_core::buffer::Cell {
    for y in 4..f.cells.area.height - 1 {
        let mut row = String::new();
        let mut starts = Vec::new();
        for x in 0..f.cells.area.width {
            starts.push((row.len(), x));
            row.push_str(f.cells[(x, y)].symbol());
        }
        if let Some(at) = row.find(word)
            && let Some((_, x)) = starts.iter().find(|(b, _)| *b == at)
        {
            return &f.cells[(*x, y)];
        }
    }
    panic!("{word} isn't in the task's text");
}

#[test]
fn the_task_view_is_coloured_when_vivid_and_gray_when_quiet() {
    for mode in [Mode::Light, Mode::Dark] {
        let vivid = Theme::new(mode);
        let f = task_view(160, 80, vivid);
        let fg = |word: &str| cell_of(&f, word).fg;
        assert_eq!(fg("status"), vivid.cell(Ink::Key));
        assert_eq!(fg("priority"), vivid.cell(Ink::Key));
        assert_eq!(fg("acceptance"), vivid.cell(Ink::Key));
        assert_eq!(fg("What"), vivid.cell(Ink::Key));
        assert_eq!(fg("inline"), vivid.cell(Ink::Code));
        assert_eq!(cell_of(&f, "inline").bg, vivid.cell(Ink::Panel));
        assert_eq!(fg("src/canvas.rs"), vivid.cell(Ink::Path));
        assert_eq!(
            fg("crates/muster-ui/src/markdown.rs"),
            vivid.cell(Ink::Path)
        );
        assert_eq!(fg("the issue"), vivid.cell(Ink::Link));
        assert_eq!(fg("https://example.com/notes"), vivid.cell(Ink::Link));
        assert_eq!(fg("mus-91"), vivid.cell(Ink::Link));
        // Decoration never takes a colour that means something.
        let meaning = [Ink::You, Ink::Alarm, Ink::Warn, Ink::Agent].map(|i| vivid.cell(i));
        for y in 4..f.cells.area.height - 1 {
            for x in 0..f.cells.area.width {
                let fg = f.cells[(x, y)].fg;
                assert!(!meaning.contains(&fg), "({x}, {y}) is {fg:?}");
            }
        }
        let quiet = vivid.styled(Style::Quiet);
        let q = task_view(160, 80, quiet);
        let fg = |word: &str| cell_of(&q, word).fg;
        assert_eq!(fg("status"), quiet.cell(Ink::Fg2));
        assert_eq!(fg("inline"), quiet.cell(Ink::Fg2));
        assert_eq!(fg("src/canvas.rs"), quiet.cell(Ink::Fg2));
        assert_eq!(fg("the issue"), quiet.cell(Ink::Fg));
        assert_eq!(fg("What"), quiet.cell(Ink::Fg));
        // The words are the same in both styles; only their inks differ.
        for y in 0..79 {
            assert_eq!(row_text(&f, y), row_text(&q, y), "row {y}");
        }
        let keys = row_text(&f, 79);
        assert!(keys.contains(" c  colour: vivid"), "{keys}");
        assert!(row_text(&q, 79).contains(" c  colour: quiet"));
    }
}

#[test]
fn wide_characters_in_a_task_line_up_and_none_is_dropped() {
    let squash = |s: &str| -> String {
        s.chars()
            .filter(|c| !c.is_whitespace() && *c != '│')
            .collect()
    };
    for cols in [36, 48, 64, 100, 160] {
        let f = task_view(cols, 120, Theme::new(Mode::Light));
        let rows: Vec<String> = (4..119).map(|y| row_text(&f, y)).collect();
        for row in &rows {
            assert!(
                muster_ui::canvas::width(row) <= usize::from(cols),
                "{cols}: {row}"
            );
        }
        // The Chinese sentence of the report is wrapped whole, not cut at an edge.
        let all = squash(&rows.join("\n"));
        assert!(
            all.contains("中文的说明：宽字符按显示宽度换行，不会被悄悄截断。"),
            "{cols}: {all}"
        );
        // A table that fits lines up: its rows end at one column.
        if cols >= 64 {
            let table: Vec<&String> = rows
                .iter()
                .filter(|r| {
                    ["名前", "日本語", "rocket", "café"]
                        .iter()
                        .any(|w| r.contains(w))
                })
                .collect();
            assert_eq!(table.len(), 4, "{cols}: {rows:?}");
            let ends: Vec<usize> = table
                .iter()
                .map(|r| {
                    let note = r.rfind("  ").map_or(0, |i| i + 2);
                    muster_ui::canvas::width(&r[..note])
                })
                .collect();
            assert!(ends.windows(2).all(|w| w[0] == w[1]), "{cols}: {table:?}");
        }
    }
}

#[test]
fn an_opened_tasks_lines_are_laid_out_once_until_something_changes() {
    let s = fixture("task-view");
    let id = "mus-88".parse().unwrap();
    let mut layout = screens::detail::Layout::default();
    let mut draw = |s: &Snapshot, cols: u16, theme: Theme, scroll: u16| {
        let model = Model::new(s, s.taken_at, TimeZone::UTC);
        let mut canvas = Canvas::new(cols, 40, theme, Pixels::Drawn);
        screens::detail::draw_with(
            &model,
            &mut canvas,
            Screen::Overview,
            &id,
            scroll,
            &mut layout,
        );
        layout.builds()
    };
    let light = Theme::new(Mode::Light);
    assert_eq!(draw(&s, 100, light, 0), 1);
    // A scroll and a redraw only paint.
    assert_eq!(draw(&s, 100, light, 5), 1);
    assert_eq!(draw(&s, 100, light, 0), 1);
    // The measure, the style, the theme and the task each lay it out again.
    assert_eq!(draw(&s, 90, light, 0), 2);
    assert_eq!(draw(&s, 90, light.styled(Style::Quiet), 0), 3);
    assert_eq!(
        draw(&s, 90, Theme::new(Mode::Dark).styled(Style::Quiet), 0),
        4
    );
    let mut changed = s.clone();
    if let Some(notes) = changed.details[0].notes.as_mut() {
        notes[0].body.push_str(" More.");
    }
    assert_eq!(
        draw(&changed, 90, Theme::new(Mode::Dark).styled(Style::Quiet), 0),
        5
    );
    // A pane wider than the measure lays the task out at the measure: one layout.
    assert_eq!(draw(&changed, 200, light, 0), 6);
    assert_eq!(draw(&changed, 250, light, 0), 6);
}

#[test]
fn the_notifiers_lag_says_what_the_server_measured() {
    let base = fixture("needs-you");
    let health = |s: &Snapshot| text(s, Screen::Health, 200, 60);
    // An older server exports no lag at all.
    assert!(health(&base).contains("not available yet · this server exports no notifier lag"));
    // The lag exported, nothing measured since start.
    let mut none = base.clone();
    let metrics = none.metrics.clone().unwrap_or_default();
    none.metrics = Some(format!(
        "{metrics}\nmuster_notifier_lag_seconds_bucket{{le=\"15\"}} 0\n\
         muster_notifier_lag_seconds_bucket{{le=\"+Inf\"}} 0\n\
         muster_notifier_lag_seconds_sum 0\nmuster_notifier_lag_seconds_count 0\n"
    ));
    let shown = health(&none);
    assert!(shown.contains("no notice measured since start"), "{shown}");
    assert!(!shown.contains("comes with R4"), "{shown}");
    // Measured, and the doctor's check for the last hour beside it.
    let mut some = base.clone();
    some.metrics = Some(format!(
        "{metrics}\nmuster_notifier_lag_seconds_bucket{{le=\"10\"}} 0\n\
         muster_notifier_lag_seconds_bucket{{le=\"15\"}} 2\n\
         muster_notifier_lag_seconds_bucket{{le=\"+Inf\"}} 2\n\
         muster_notifier_lag_seconds_sum 24\nmuster_notifier_lag_seconds_count 2\n"
    ));
    let mut doctor: serde_json::Value =
        serde_json::to_value(some.doctor.as_ref().unwrap()).unwrap();
    for check in doctor["checks"].as_array_mut().unwrap() {
        if check["check"] == "notifier_lag" {
            check["detail"] = "too few notices to judge p95 (2) (the last 60 min)".into();
        }
    }
    some.doctor = Some(serde_json::from_value(doctor).unwrap());
    let shown = health(&some);
    assert!(
        shown.contains("last hour  too few notices to judge p95 (2)"),
        "{shown}"
    );
}

#[test]
fn a_narrow_task_view_hangs_wrapped_fields_and_keeps_every_key() {
    let f = task_view(44, 40, Theme::new(Mode::Light));
    let rows: Vec<String> = (0..40).map(|y| row_text(&f, y)).collect();
    let claim = rows
        .iter()
        .position(|r| r.starts_with("   claim     mac:r4-notifier"))
        .unwrap_or_else(|| panic!("{rows:#?}"));
    // The rest of the claim starts under its value, not under its label.
    assert!(rows[claim + 1].starts_with("             "), "{rows:#?}");
    // Each key keeps its room beside the address down to 50 columns.
    for cols in [50, 72, 100, 160] {
        let f = task_view(cols, 20, Theme::new(Mode::Light));
        let keys = row_text(&f, 19);
        for key in [" esc ", " j k ", " c ", " q "] {
            assert!(keys.contains(key), "{cols}: {keys}");
        }
        assert!(keys.ends_with(" at @task/mus-88"), "{cols}: {keys}");
    }
}

/// Whether `c` is a character a terminal obeys rather than draws: a C0 or C1 control,
/// or a mark that turns the direction of text (bidi embeddings, overrides, isolates).
fn obeyed(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200e}' | '\u{200f}' | '\u{061c}')
        || ('\u{202a}'..='\u{202e}').contains(&c)
        || ('\u{2066}'..='\u{2069}').contains(&c)
}

/// The vivid style finds addresses, paths and code in what agents wrote; escapes,
/// C1 controls and bidi marks hidden in them, in the files list and in a note's head
/// reach no cell, in either style, and every row stays within the pane.
#[test]
fn hostile_text_in_paths_and_addresses_reaches_no_cell() {
    let evil = "./a\u{1b}[2J\u{202e}b.rs https://x.io/\u{9b}31m\u{2066}y `src/\u{7}\u{202d}z.rs` \
                [t\u{1b}]8;;https://evil\u{7}](https://a.io/\u{200f}p) ~/\u{1b}P1;2q.sh \
                日本\u{202e}語/a.rs e\u{301}\u{200b}.md";
    let mut s = fixture("task-view");
    let d = &mut s.details[0];
    d.task.body = format!("{evil}\n\n# {evil}\n\n| {evil} | b |\n|---|---|\n| `{evil}` | c |");
    d.task.files = vec![evil.to_owned(), "a\u{1b}]52;c;aGk=\u{7}.rs".to_owned()];
    d.task.report = Some(evil.repeat(40));
    if let Some(notes) = d.notes.as_mut() {
        notes[0].body = format!("> {evil}\n\n```\n{evil}\n```");
    }
    for theme in [
        Theme::new(Mode::Dark),
        Theme::new(Mode::Light).styled(Style::Quiet),
    ] {
        for cols in [30, 80, 160] {
            let model = Model::new(&s, s.taken_at, TimeZone::UTC);
            let mut canvas = Canvas::new(cols, 200, theme, Pixels::Drawn);
            let id = "mus-88".parse().unwrap();
            screens::detail::draw(&model, &mut canvas, Screen::Overview, &id, 0);
            let f = canvas.finish();
            for y in 0..200 {
                for x in 0..cols {
                    let symbol = f.cells[(x, y)].symbol();
                    assert!(
                        !symbol.chars().any(obeyed),
                        "{cols}: ({x}, {y}) holds {symbol:?}"
                    );
                }
                let row = row_text(&f, y);
                assert!(muster_ui::canvas::width(&row) <= usize::from(cols), "{row}");
            }
        }
    }
}

/// A note of any kind has what hides in it written out, in its task's view and on the strip of
/// the agent that wrote it. One from outside shows its length alone.
#[test]
fn hidden_characters_in_a_note_of_any_kind_are_seen() {
    for kind in muster_core::NoteKind::ALL {
        let outside = kind == muster_core::NoteKind::Outside;
        let mut s = fixture("task-view");
        let note = &mut s.details[0].notes.as_mut().unwrap()[0];
        note.kind = serde_json::from_value(serde_json::to_value(kind).unwrap()).unwrap();
        note.body = "zebra\u{202e}finch &#x200b;".to_owned();
        let model = Model::new(&s, s.taken_at, TimeZone::UTC);
        let mut canvas = Canvas::new(120, 200, Theme::new(Mode::Light), Pixels::Drawn);
        let id = "mus-88".parse().unwrap();
        screens::detail::draw(&model, &mut canvas, Screen::Overview, &id, 0);
        let page = lines(&canvas.finish());
        let seen = page.contains("zebra\\u{202e}finch \\u{200b}");
        assert_eq!(seen, !outside, "{kind:?}: {page}");

        let s = fixture_with(|v| {
            notes_of(v, "mus-91").push(serde_json::json!({
                "task": "mus-91", "author": "debian:k12-agents", "kind": kind,
                "body": "zebra\u{202e}", "created_at": "2026-12-08T17:36:08.000000000Z"
            }));
        });
        let page = text(&s, Screen::Overview, 330, 100);
        assert_eq!(
            page.contains("zebra\\u{202e}"),
            !outside,
            "{kind:?}: {page}"
        );
    }
}

/// A 4 MiB report of addresses and paths, laid out in the vivid style through the
/// live view's layout, takes about the time its text takes; the next frame only
/// paints.
#[test]
fn a_four_mib_report_of_paths_is_laid_out_at_once_and_kept() {
    let mut s = fixture("task-view");
    let line = "see https://a.io/x and `crates/x/src/y.rs:42` or ./b.sh, a/b/c/d/e/f/g/h\n";
    s.details[0].task.report = Some(line.repeat(4 * 1024 * 1024 / line.len()));
    let id = "mus-88".parse().unwrap();
    without_hanging(move || {
        let mut layout = screens::detail::Layout::default();
        for _ in 0..3 {
            let model = Model::new(&s, s.taken_at, TimeZone::UTC);
            let mut canvas = Canvas::new(120, 40, Theme::new(Mode::Dark), Pixels::Drawn);
            screens::detail::draw_with(&model, &mut canvas, Screen::Overview, &id, 0, &mut layout);
        }
        assert_eq!(layout.builds(), 1);
    });
}

#[test]
fn a_narrow_head_never_cuts_a_time_in_two() {
    for cols in 28..=40 {
        let f = task_view(cols, 60, Theme::new(Mode::Light));
        let rows: Vec<String> = (4..59).map(|y| row_text(&f, y)).collect();
        for time in [
            "2026-12-08T17:53:08Z",
            "2026-12-02T17:42:08Z",
            "2026-12-08T17:41:08Z",
        ] {
            assert!(
                rows.iter().any(|r| r.contains(time)),
                "{cols}: {time} isn't whole on a line: {rows:#?}"
            );
        }
    }
}

/// A reason's later line that ends in two spaces (Markdown's line break) reads as a
/// label with nothing after it, which can be wider than the pane.
#[test]
fn a_head_line_wider_than_the_pane_with_no_value_is_still_shown() {
    let mut s = fixture("task-view");
    let mut blocked = s
        .tasks
        .iter()
        .find_map(|t| t.blocked.clone())
        .expect("a blocked task");
    blocked.reason =
        "first\nthe second line of this reason ends in a line break  \nlast".to_owned();
    s.details[0].task.blocked = Some(blocked);
    for cols in [28, 40, 160] {
        let model = Model::new(&s, s.taken_at, TimeZone::UTC);
        let mut canvas = Canvas::new(cols, 80, Theme::new(Mode::Light), Pixels::Drawn);
        let id = "mus-88".parse().unwrap();
        screens::detail::draw(&model, &mut canvas, Screen::Overview, &id, 0);
        let f = canvas.finish();
        let rows: Vec<String> = (4..79).map(|y| row_text(&f, y)).collect();
        let words: Vec<&str> = rows.iter().flat_map(|r| r.split_whitespace()).collect();
        assert!(
            words.join(" ").contains("ends in a line break"),
            "{cols}: {rows:#?}"
        );
    }
}

/// A value with a word wider than the whole line (a long address in a block reason)
/// is cut either way: it is cut inside its column, and the field keeps its hanging
/// indent.
#[test]
fn a_word_wider_than_the_line_keeps_the_fields_hanging_indent() {
    let mut s = fixture("task-view");
    let mut blocked = s
        .tasks
        .iter()
        .find_map(|t| t.blocked.clone())
        .expect("a blocked task");
    let url = format!("https://ci.example/{}", "a".repeat(300));
    blocked.reason = format!("see {url} for the log");
    s.details[0].task.blocked = Some(blocked);
    for cols in [40, 80, 160] {
        let model = Model::new(&s, s.taken_at, TimeZone::UTC);
        let mut canvas = Canvas::new(cols, 120, Theme::new(Mode::Light), Pixels::Drawn);
        let id = "mus-88".parse().unwrap();
        screens::detail::draw(&model, &mut canvas, Screen::Overview, &id, 0);
        let f = canvas.finish();
        let rows: Vec<String> = (4..119).map(|y| row_text(&f, y)).collect();
        let first = rows
            .iter()
            .position(|r| r.contains("https://ci.example/"))
            .unwrap_or_else(|| panic!("{cols}: {rows:#?}"));
        let indent = |r: &str| r.len() - r.trim_start().len();
        // The field's label sits 3 cells in; its value's column is further in, and
        // every later line of the value starts there.
        let column = indent(&rows[first + 1]);
        assert!(column > 6, "{cols}: {rows:#?}");
        let mut seen = 0;
        for r in &rows[first + 1..] {
            if !r.trim_start().starts_with('a') && !r.contains("for the log") {
                break;
            }
            assert_eq!(indent(r), column, "{cols}: {rows:#?}");
            seen += 1;
        }
        assert!(seen > 1, "{cols}: {rows:#?}");
    }
}

/// The frame of the overview with the strips marked against `read`.
fn overview_read(
    s: &Snapshot,
    cols: u16,
    rows: u16,
    read: impl Fn(&muster_core::AgentId) -> Option<jiff::Timestamp>,
) -> Frame {
    let mut model = Model::new(s, s.taken_at, TimeZone::UTC);
    model.mark_unread(read);
    let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Light), Pixels::TextOnly);
    screens::draw(Screen::Overview, &model, &mut canvas);
    canvas.finish()
}

/// A holder whose newest note is a report has finished its turn: it waits, calm,
/// whatever its silence, and its strip says on what; never the quiet yellow.
#[test]
fn a_holder_that_reported_waits_for_review_and_isnt_quiet() {
    let mut s = fixture("needs-you");
    let m = Model::new(&s, s.taken_at, TimeZone::UTC);
    let k12 = m
        .strips
        .iter()
        .find(|st| st.task.to_string() == "mus-91")
        .expect("k12's strip");
    assert_eq!(k12.attention, Attention::Waiting);
    assert_eq!(k12.waiting.and_then(|w| w.pr), Some(72));
    let c4 = m
        .strips
        .iter()
        .find(|st| st.task.to_string() == "mus-95")
        .expect("c4's strip");
    assert_eq!(c4.waiting.map(|w| w.pr), Some(None));
    // Waiting comes last: those working come first.
    let first_waiting = m
        .strips
        .iter()
        .position(|st| st.attention == Attention::Waiting)
        .expect("one waits");
    assert!(
        m.strips[first_waiting..]
            .iter()
            .all(|st| st.attention == Attention::Waiting)
    );
    // An hour later, its lease renewed, it still waits, where a holder whose newest
    // note is progress is quiet; a lease that runs out still breaks the calm.
    let later = s.taken_at + jiff::SignedDuration::from_mins(60);
    let mut renewed = s.clone();
    for t in &mut renewed.tasks {
        if let Some(c) = t.claim.as_mut()
            && t.id.to_string() != "gfs-208"
        {
            c.lease_until = later + jiff::SignedDuration::from_mins(10);
        }
    }
    let s_later = renewed;
    let m = Model::new(&s_later, later, TimeZone::UTC);
    let attention = |task: &str| {
        m.strips
            .iter()
            .find(|st| st.task.to_string() == task)
            .map(|st| st.attention)
    };
    assert_eq!(attention("mus-91"), Some(Attention::Waiting));
    assert_eq!(attention("mus-88"), Some(Attention::Quiet));
    assert_eq!(attention("gfs-208"), Some(Attention::Expired));
    for (cols, rows, want) in [
        (330, 100, "waiting for review · PR #72"),
        (160, 90, "PR #72"),
        (80, 50, "waiting for review · PR #72 · 9m"),
    ] {
        let page = text(&s, Screen::Overview, cols, rows);
        let line = page
            .lines()
            .find(|l| l.contains("◑ debian:k12-agents") || l.contains("◑ k12-agents"))
            .unwrap_or_else(|| panic!("{page}"));
        let next = page
            .lines()
            .skip_while(|l| !(l.contains("◑ debian:k12-agents") || l.contains("◑ k12-agents")))
            .nth(1)
            .unwrap_or_default();
        assert!(line.contains(want) || next.contains(want), "{cols}: {page}");
        assert!(
            page.contains("reported · awaiting a reply") || cols < 200,
            "{page}"
        );
    }
    // Its edge is the thin gray one, never the warn ink.
    let f = frame(&s, Screen::Overview, 330, 100);
    let theme = Theme::new(Mode::Dark);
    let y = (0..100)
        .find(|y| row_text(&f, *y).contains("debian:k12-agents"))
        .expect("k12's row");
    let edge = (0..330)
        .map(|x| &f.cells[(x, y)])
        .find(|cell| cell.symbol() == "▏")
        .expect("an edge");
    assert_eq!(edge.fg, theme.cell(Ink::Line2));
    // The all-clear's receipt, an hour on with every lease renewed, counts as quiet
    // only the four whose newest note isn't a report.
    s = fixture("all-clear");
    s.taken_at = later;
    for t in &mut s.tasks {
        if let Some(c) = t.claim.as_mut() {
            c.lease_until = later + jiff::SignedDuration::from_mins(10);
        }
    }
    s.answered_at = Some(later);
    let page = text(&s, Screen::Overview, 200, 60);
    assert!(page.contains("4 quiet > 30m"), "{page}");
}

/// A strip whose newest note is newer than the human last read its agent is marked:
/// a bold name and a dot; the narrow form counts them.
#[test]
fn a_strip_with_a_note_not_yet_read_is_marked() {
    let s = fixture("needs-you");
    let none_read = overview_read(&s, 200, 60, |_| None);
    let page: Vec<String> = (0..60).map(|y| row_text(&none_read, y)).collect();
    assert!(
        page.iter().any(|r| r.contains("mac:r4-notifier •")),
        "{page:#?}"
    );
    let all_read = overview_read(&s, 200, 60, |_| Some(s.taken_at));
    let page: Vec<String> = (0..60).map(|y| row_text(&all_read, y)).collect();
    assert!(!page.iter().any(|r| r.contains("notifier •")), "{page:#?}");
    // Read before its newest note: unread again, its name bold.
    let before = s.taken_at - jiff::SignedDuration::from_mins(5);
    let f = overview_read(&s, 200, 60, |a| {
        Some(if a.to_string() == "mac:r4-notifier" {
            before
        } else {
            s.taken_at
        })
    });
    let page: Vec<String> = (0..60).map(|y| row_text(&f, y)).collect();
    let marked = page
        .iter()
        .filter(|r| {
            r.split('◑').skip(1).any(|after| {
                let mut words = after.split_whitespace();
                words.next().is_some() && words.next() == Some("•")
            })
        })
        .count();
    assert_eq!(marked, 1, "{page:#?}");
    assert!(
        cell_in(&f, "mac:r4-notifier")
            .modifier
            .contains(ratatui_core::style::Modifier::BOLD)
    );
    // The narrow form says who.
    let mut model = Model::new(&s, s.taken_at, TimeZone::UTC);
    model.mark_unread(|a| (a.to_string() != "mac:r4-notifier").then_some(s.taken_at));
    let mut canvas = Canvas::new(80, 60, Theme::new(Mode::Light), Pixels::TextOnly);
    screens::draw(Screen::Narrow, &model, &mut canvas);
    let f = canvas.finish();
    let page: Vec<String> = (0..60).map(|y| row_text(&f, y)).collect();
    assert!(
        page.iter().any(|r| r.trim() == "• 1 unread: r4-notifier"),
        "{page:#?}"
    );
    // A PNG has no read positions, and says so rather than "nothing unread".
    let page = text(&s, Screen::Narrow, 80, 60);
    assert!(
        page.contains("not available yet · kept by the live view"),
        "{page}"
    );
}

/// The first cell of `word` anywhere in the frame.
fn cell_in<'f>(f: &'f Frame, word: &str) -> &'f ratatui_core::buffer::Cell {
    for y in 0..f.cells.area.height {
        let row: String = (0..f.cells.area.width)
            .map(|x| f.cells[(x, y)].symbol().to_owned())
            .collect();
        if let Some(at) = row.find(word) {
            let x = row[..at].chars().count();
            return &f.cells[(u16::try_from(x).unwrap(), y)];
        }
    }
    panic!("{word} isn't drawn");
}

/// On a tall, wide pane the rows the columns leave list the checks, those not ok
/// first; the two-column and narrow forms don't, and nothing drawn before moves.
#[test]
fn a_tall_wide_pane_lists_the_checks_where_it_has_room() {
    let s = fixture("needs-you");
    let m = Model::new(&s, s.taken_at, TimeZone::UTC);
    let tall = text(&s, Screen::Overview, 330, 100);
    assert!(tall.contains("CHECKS 29 of 30 ok"), "{tall}");
    for ch in &m.checks {
        assert!(
            tall.contains(&format!(" {}", ch.name)),
            "{}: {tall}",
            ch.name
        );
    }
    let lines: Vec<&str> = tall.lines().collect();
    let head = lines.iter().position(|l| l.contains("CHECKS 29")).unwrap();
    assert!(lines[head + 1].contains("▲ tailscale keys"), "{tall}");
    // A shorter pane carries them on in the agents' column, or lists fewer and says
    // how many more; everything else stays.
    for rows in 58..100 {
        let page = text(&s, Screen::Overview, 330, rows);
        assert!(page.contains("WATCHING FOR YOU"), "{rows}: {page}");
        if page.contains("CHECKS") && !page.contains("more → 6 Health") {
            for ch in &m.checks {
                assert!(page.contains(&format!(" {}", ch.name)), "{rows}: {page}");
            }
        }
    }
    for (cols, rows) in [(330, 40), (130, 120), (80, 100)] {
        let page = text(&s, Screen::Overview, cols, rows);
        assert!(!page.contains("CHECKS"), "{cols}x{rows}: {page}");
    }
}

/// The needs-you fixture with `edit` applied to its JSON.
fn fixture_with(edit: impl FnOnce(&mut serde_json::Value)) -> Snapshot {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/needs-you.json");
    let mut v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    edit(&mut v);
    serde_json::from_value(v).unwrap()
}

/// The notes of `task`'s detail in the fixture's JSON.
fn notes_of<'v>(v: &'v mut serde_json::Value, task: &str) -> &'v mut Vec<serde_json::Value> {
    v["details"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|d| d["task"]["id"] == task)
        .unwrap()["notes"]
        .as_array_mut()
        .unwrap()
}

/// `task`'s claim in the fixture's JSON.
fn claim_of<'v>(v: &'v mut serde_json::Value, task: &str) -> &'v mut serde_json::Value {
    v["tasks"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|t| t["id"] == task && !t["claim"].is_null())
        .map(|t| &mut t["claim"])
        .unwrap()
}

fn attention_of(s: &Snapshot, task: &str) -> (Attention, Option<muster_ui::model::Waiting>) {
    let m = Model::new(s, s.taken_at, TimeZone::UTC);
    let st = m
        .strips
        .iter()
        .find(|st| st.task.to_string() == task)
        .unwrap();
    (st.attention, st.waiting)
}

/// Waiting is only for a holder whose newest note since its claim is a report: a
/// progress note after it, a report from before the claim, or a lease that is
/// ending or gone each say otherwise.
#[test]
fn audit_waiting_needs_the_newest_note_since_the_claim_to_be_a_report() {
    // As drawn: k12's newest note is a report naming PR #72.
    assert_eq!(
        attention_of(&fixture("needs-you"), "mus-91").0,
        Attention::Waiting
    );
    // A progress note after the report: working again.
    let s = fixture_with(|v| {
        notes_of(v, "mus-91").push(serde_json::json!({
            "task": "mus-91", "author": "debian:k12-agents", "kind": "progress",
            "body": "back on it", "created_at": "2026-12-08T17:40:08.000000000Z"
        }));
    });
    assert_eq!(attention_of(&s, "mus-91"), (Attention::None, None));
    // A claim taken after the report: that report was another holder's.
    let s = fixture_with(|v| {
        claim_of(v, "mus-91")["claimed_at"] = "2026-12-08T17:40:00.000000000Z".into();
    });
    assert_eq!(attention_of(&s, "mus-91"), (Attention::None, None));
    // A lease ending in a minute, or gone: the alarm wins, but the wait is still known.
    for (until, want) in [
        ("2026-12-08T17:43:08.000000000Z", Attention::LeaseEnding),
        ("2026-12-08T17:42:08.000000000Z", Attention::Expired),
        ("2026-12-08T17:30:00.000000000Z", Attention::Expired),
    ] {
        let s = fixture_with(|v| claim_of(v, "mus-91")["lease_until"] = until.into());
        let (attention, waiting) = attention_of(&s, "mus-91");
        assert_eq!(attention, want, "{until}");
        assert!(waiting.is_some());
        // Its strip says the alarm, not the wait, in the narrow form.
        let page = text(&s, Screen::Narrow, 80, 60);
        let at = page.find("k12-agents").unwrap();
        let second = page[at..].lines().nth(1).unwrap();
        assert!(!second.contains("waiting"), "{until}: {second}");
    }
    // An unknown note kind newest isn't a report.
    let s = fixture_with(|v| {
        notes_of(v, "mus-91").push(serde_json::json!({
            "task": "mus-91", "author": "debian:k12-agents", "kind": "some-later-kind",
            "body": "x", "created_at": "2026-12-08T17:40:08.000000000Z"
        }));
    });
    assert_eq!(attention_of(&s, "mus-91").0, Attention::None);
}

/// A 4 MiB report with no pull request in it, after one that names one, is read at
/// once: the number comes from the older note, and no escape reaches a cell.
#[test]
fn audit_a_four_mib_report_names_no_pr_quickly_and_escapes_reach_no_cell() {
    let huge = format!(
        "{}\u{1b}[2J PR #\u{1b}[31m9",
        "pr pr #x PR 1a pull request pull/x pull/1a ".repeat(150_000)
    );
    assert!(huge.len() > 4 << 20);
    let s = fixture_with(|v| {
        let notes = notes_of(v, "mus-91");
        notes.push(serde_json::json!({
            "task": "mus-91", "author": "debian:k12-agents", "kind": "report",
            "body": "PR #73\u{1b}]0;title\u{7} ready", "created_at": "2026-12-08T17:35:08.000000000Z"
        }));
        notes.push(serde_json::json!({
            "task": "mus-91", "author": "debian:k12-agents", "kind": "report",
            "body": huge, "created_at": "2026-12-08T17:36:08.000000000Z"
        }));
    });
    let read = s.clone();
    without_hanging(move || {
        let (attention, waiting) = attention_of(&read, "mus-91");
        assert_eq!(attention, Attention::Waiting);
        assert_eq!(waiting.and_then(|w| w.pr), Some(73));
    });
    for (cols, rows) in [(330, 100), (200, 60), (80, 60)] {
        let screen = if cols < 100 {
            Screen::Narrow
        } else {
            Screen::Overview
        };
        let page = text(&s, screen, cols, rows);
        assert!(!page.contains(['\u{1b}', '\u{7}']), "{cols}x{rows}");
        assert!(page.contains("PR #73"), "{cols}x{rows}: {page}");
    }
}

/// Every size from 100×30 to 330×100: no panic; the checks only in the three-column
/// form; the key row whole; and the strips' and right column's words all still drawn.
#[test]
fn audit_the_checks_panel_pushes_nothing_out_at_any_size() {
    for name in ["needs-you", "all-clear", "cannot-vouch"] {
        let s = fixture(name);
        for cols in (100..=330).step_by(7).chain([149, 150, 151, 330]) {
            for rows in (30..=100).step_by(3).chain([100]) {
                let page = text(&s, Screen::Overview, cols, rows);
                let lines: Vec<&str> = page.lines().collect();
                assert_eq!(lines.len(), usize::from(rows));
                // Its views' names are in the tab row too, and go where there is no room.
                let keys = lines.last().unwrap();
                let named = keys.contains(" 1  overview") || cols < 129;
                assert!(
                    named && keys.contains(" 1 ") && keys.contains(" q  quit"),
                    "{name} {cols}x{rows}: {page}"
                );
                if cols < 150 {
                    assert!(!page.contains("CHECKS"), "{name} {cols}x{rows}");
                }
                if let Some(head) = lines.iter().position(|l| l.contains("CHECKS")) {
                    // Nothing under the head but checks, a "more" line or the key row
                    // in the head's column; the "more" line, if any, is the last.
                    let more = lines
                        .iter()
                        .filter(|l| l.contains("more → 6 Health"))
                        .count();
                    assert!(more <= 1, "{name} {cols}x{rows}: {page}");
                    assert!(head + 2 < lines.len(), "{name} {cols}x{rows}");
                }
            }
        }
    }
}

/// `s` as answered at `at`, every lease renewed past it: only the wait changes.
fn answered_at(s: &Snapshot, at: jiff::Timestamp) -> Snapshot {
    let mut s = s.clone();
    s.taken_at = at;
    s.answered_at = Some(at);
    for t in &mut s.tasks {
        if let Some(c) = t.claim.as_mut() {
            c.lease_until = at + jiff::SignedDuration::from_mins(10);
        }
    }
    s
}

/// A wait has a limit: just under 4 h after its report a holder still waits, calm;
/// at 4 h with no new note it is quiet again, the ochre edge and all, says how long it
/// has waited, and sorts with the quiet ones.
#[test]
fn a_wait_past_four_hours_is_quiet_again() {
    use muster_ui::model::WAITING_AT_MOST;
    let s = fixture("needs-you");
    let since = |task: &str| {
        attention_of(&s, task)
            .1
            .unwrap_or_else(|| panic!("{task} waits"))
            .since
    };
    let second = jiff::SignedDuration::from_secs(1);
    for (task, calm, quiet) in [
        (
            "mus-91",
            "waiting for review · PR #72",
            "waiting 4h+ · PR #72",
        ),
        (
            "mus-95",
            "reported · awaiting a reply",
            "reported 4h+ ago · awaiting a reply",
        ),
    ] {
        let under = answered_at(&s, since(task) + WAITING_AT_MOST - second);
        let (attention, waiting) = attention_of(&under, task);
        assert_eq!(attention, Attention::Waiting, "{task}");
        assert_eq!(
            waiting.map(|w| (w.long, w.words())),
            Some((false, calm.to_owned()))
        );
        assert!(
            text(&under, Screen::Narrow, 80, 60).contains(calm),
            "{task}"
        );

        let over = answered_at(&s, since(task) + WAITING_AT_MOST + second);
        let (attention, waiting) = attention_of(&over, task);
        assert_eq!(attention, Attention::Quiet, "{task}");
        assert_eq!(
            waiting.map(|w| (w.long, w.words())),
            Some((true, quiet.to_owned()))
        );
        let page = text(&over, Screen::Overview, 330, 100);
        assert!(page.contains(quiet), "{task}: {page}");
        assert!(page.contains("reported 4h"), "{task}: {page}");
        assert!(
            text(&over, Screen::Narrow, 80, 60).contains(quiet),
            "{task}"
        );
        // Sorted with the quiet ones: nothing calmer comes before it.
        let m = Model::new(&over, over.taken_at, TimeZone::UTC);
        let at = m
            .strips
            .iter()
            .position(|st| st.task.to_string() == task)
            .unwrap();
        assert!(
            m.strips[..at]
                .iter()
                .all(|st| st.attention <= Attention::Quiet),
            "{task}"
        );
        assert!(
            m.strips[at..]
                .iter()
                .all(|st| st.attention >= Attention::Quiet),
            "{task}"
        );
        // Its edge is the warn ink's, as for any quiet holder.
        let f = frame(&over, Screen::Overview, 330, 100);
        let theme = Theme::new(Mode::Dark);
        let name = if task == "mus-91" { "k12-agents" } else { "c4" };
        let y = (0..100)
            .find(|y| {
                let row = row_text(&f, *y);
                row.contains('◑') && row.contains(name)
            })
            .unwrap_or_else(|| panic!("{task}'s row"));
        let edge = (0..330)
            .map(|x| &f.cells[(x, y)])
            .find(|cell| cell.symbol() == "▌")
            .unwrap_or_else(|| panic!("{task}'s edge"));
        assert_eq!(edge.fg, theme.cell(Ink::Warn), "{task}");
    }
}

/// The limit falls at exactly 4 h, a newer report starts it again, a lease that is
/// ending or gone still wins past it, and the all-clear's receipt counts it.
#[test]
fn audit_the_waits_limit_is_exact_restarts_and_yields_to_the_lease() {
    use muster_ui::model::WAITING_AT_MOST;
    let s = fixture("needs-you");
    let since = attention_of(&s, "mus-91").1.expect("k12 waits").since;
    let limit = since + WAITING_AT_MOST;
    let at_limit = answered_at(&s, limit);
    assert_eq!(attention_of(&at_limit, "mus-91").0, Attention::Quiet);

    // A newer report: the wait is measured from it, and the older note still names
    // the pull request.
    let again = fixture_with(|v| {
        notes_of(v, "mus-91").push(serde_json::json!({
            "task": "mus-91", "author": "debian:k12-agents", "kind": "report",
            "body": "still waiting", "created_at": "2026-12-08T19:00:00.000000000Z"
        }));
    });
    let (attention, waiting) = attention_of(&answered_at(&again, limit), "mus-91");
    assert_eq!(attention, Attention::Waiting);
    assert_eq!(waiting.map(|w| (w.long, w.pr)), Some((false, Some(72))));

    for (left, want) in [(60, Attention::LeaseEnding), (-60, Attention::Expired)] {
        let mut s = at_limit.clone();
        for c in s.tasks.iter_mut().filter_map(|t| t.claim.as_mut()) {
            c.lease_until = limit + jiff::SignedDuration::from_secs(left);
        }
        assert_eq!(attention_of(&s, "mus-91").0, want);
    }

    // 4 h on, every wait in the all-clear is past the limit: each claim is quiet.
    let calm = fixture("all-clear");
    let late = answered_at(&calm, calm.taken_at + WAITING_AT_MOST);
    let claims = Model::new(&late, late.taken_at, TimeZone::UTC).strips.len();
    let page = text(&late, Screen::Overview, 200, 60);
    assert!(page.contains(&format!("{claims} quiet > 30m")), "{page}");
}

/// `fixture` with what was read as you replaced by `you`, as JSON in the snapshot's
/// shape; `None` drops it, as in a snapshot taken before the UI read it.
fn with_you(name: &str, you: Option<serde_json::Value>) -> Snapshot {
    let text = std::fs::read_to_string(format!(
        "{}/tests/fixtures/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("the fixture");
    let mut s: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    match you {
        Some(you) => {
            let read = &mut s["you"];
            for (k, v) in you.as_object().expect("an object") {
                read[k] = v.clone();
            }
        }
        None => {
            s.as_object_mut().expect("an object").remove("you");
        }
    }
    serde_json::from_value(s).expect("a snapshot")
}

#[test]
fn your_push_target_and_unread_count_are_shown_where_r4_was() {
    let shown = |s: &Snapshot| {
        [
            text(s, Screen::Overview, 200, 60),
            text(s, Screen::Narrow, 60, 80),
        ]
        .join("\n")
    };
    // The fixture: a push by rex, and the two notices after the read position.
    let page = shown(&fixture("needs-you"));
    // Read with every poll, passively: the head says as whom, and no longer when.
    assert!(page.contains("WATCHING FOR YOU as mac:human ─"), "{page}");
    assert!(page.contains("push     ✓ rex"), "{page}");
    assert!(page.contains("inbox    2 unread"), "{page}");
    assert!(page.contains("push rex · inbox 2 unread"), "{page}");
    assert!(!page.contains("· R4"), "{page}");
    // None set, and a full page with more after it.
    let notices: Vec<serde_json::Value> = (1..=100)
        .map(|n| {
            serde_json::json!({"agent": "mac:human", "number": n, "kind": "ready",
                "task": "mus-1", "created_at": "2026-12-08T17:00:00Z", "summary": "ready"})
        })
        .collect();
    let s = with_you(
        "needs-you",
        Some(serde_json::json!({
            "push": {"answered": {}},
            "inbox": {"answered": {"notices": notices, "read": 0, "more": true}},
        })),
    );
    let page = shown(&s);
    assert!(page.contains("none · notices wait in your inbox"), "{page}");
    assert!(page.contains("100+ unread"), "{page}");
    assert!(page.contains("push none · inbox 100+ unread"), "{page}");
    // A server too old to answer, and a read that failed.
    let s = with_you(
        "needs-you",
        Some(serde_json::json!({"push": "too_old", "inbox": {"failed": "no answer"}})),
    );
    let page = shown(&s);
    assert!(
        page.contains("push     not available · this server is too old to say"),
        "{page}"
    );
    assert!(page.contains("inbox    ▲ not read: no answer"), "{page}");
    assert!(page.contains("push n/a · inbox not read"), "{page}");
    // A snapshot from before the UI read them.
    let page = shown(&with_you("needs-you", None));
    assert!(page.contains("push     not read yet"), "{page}");
    assert!(page.contains("WATCHING FOR YOU ──"), "{page}");
}

#[test]
fn the_receipt_says_where_a_push_to_you_goes() {
    let page = |s: &Snapshot| text(s, Screen::Overview, 171, 57);
    let shown = page(&fixture("all-clear"));
    assert!(shown.contains("✓ push to you set · rex"), "{shown}");
    assert!(shown.contains("→ pushed while closed  to rex"), "{shown}");
    let none = with_you(
        "all-clear",
        Some(serde_json::json!({"push": {"answered": {}}})),
    );
    let shown = page(&none);
    assert!(shown.contains("– push to you: none set"), "{shown}");
    assert!(
        shown.contains("→ pushed while closed  nowhere · inbox only"),
        "{shown}"
    );
    let old = with_you("all-clear", Some(serde_json::json!({"push": "too_old"})));
    let shown = page(&old);
    assert!(shown.contains("– push to you"), "{shown}");
    assert!(
        shown.contains("not available · this server is too old to say"),
        "{shown}"
    );
    assert!(!shown.contains("· R4"), "{shown}");
}

#[test]
fn the_first_responder_and_idle_workers_come_from_the_agents_list() {
    let shown = |s: &Snapshot| {
        [
            text(s, Screen::Overview, 200, 60),
            text(s, Screen::Narrow, 60, 80),
        ]
        .join("\n")
    };
    // The fixture: the orchestrator seen a minute ago, every worker holding its claim.
    let page = shown(&fixture("needs-you"));
    assert!(
        page.contains("◑ first responder  mac:orch-ad · claude · active 1m ago"),
        "{page}"
    );
    assert!(page.contains("1st responder mac:orch-ad · 1m"), "{page}");
    assert!(
        page.contains("1st      mac:orch-ad · claude · active 1m ago"),
        "{page}"
    );
    assert!(page.contains("first responder mac:orch-ad · 1m"), "{page}");
    assert!(page.contains("idle workers 0"), "{page}");
    assert!(!page.contains("agents list"), "{page}");

    // A worker that holds nothing is idle; an orchestrator quiet past 10 minutes is gray.
    let quiet = fixture_with(|v| {
        let agents = v["agents"]["answered"]["agents"]
            .as_array_mut()
            .expect("the agents");
        for a in agents.iter_mut() {
            if a["agent"] == "mac:orch-ad" {
                a["last_seen"] = serde_json::json!("2026-12-08T16:38:08Z");
            }
        }
        agents.push(serde_json::json!({
            "agent": "mac:spare", "machine": "mac", "name": "spare", "kind": "claude",
            "launcher": "rex-agent", "run": "spare", "claims": [],
            "first_seen": "2026-12-08T17:00:00Z", "last_seen": "2026-12-08T17:40:08Z",
        }));
    });
    let page = shown(&quiet);
    assert!(page.contains("idle workers 1"), "{page}");
    assert!(
        page.contains("first responder  mac:orch-ad · claude · quiet 1h04m"),
        "{page}"
    );

    // A server older than the list says so.
    let old = fixture_with(|v| v["agents"] = serde_json::json!("too_old"));
    let page = shown(&old);
    assert!(
        page.contains("first responder  not available · this server is too old to say"),
        "{page}"
    );
    assert!(page.contains("idle workers n/a · server too old"), "{page}");
    assert!(page.contains("1st responder n/a"), "{page}");
}

/// `machine`'s samples a minute apart up to `s`'s moment, each at `load` on 8 CPUs.
fn machine_samples(
    s: &Snapshot,
    machine: &str,
    minutes: i64,
    load: f64,
) -> muster_api::MachineView {
    let samples = (0..minutes)
        .rev()
        .map(|ago| muster_api::MachineSampleView {
            at: s.taken_at - jiff::SignedDuration::from_mins(ago),
            cpus: 8,
            load,
            cpu_pressure: None,
            memory_total_mib: 16_384,
            memory_available_mib: 4_096,
            memory_pressure: None,
            memory_level: None,
            swap_total_mib: 2_048,
            swap_used_mib: 512,
            disk_total_mib: 1_000,
            disk_free_mib: 400,
            gpus: Vec::new(),
        })
        .collect();
    muster_api::MachineView {
        machine: machine.parse().unwrap(),
        samples,
    }
}

fn with_machines(machines: Vec<muster_api::MachineView>) -> Snapshot {
    let mut s = fixture("all-clear");
    s.machines = Some(muster_ui::snapshot::Answer::Answered(
        muster_api::MachineList { machines },
    ));
    s
}

#[test]
fn the_machines_row_names_each_machine_its_load_and_a_sustained_strain() {
    let base = fixture("all-clear");
    let s = with_machines(vec![
        machine_samples(&base, "debian", 12, 14.0),
        machine_samples(&base, "mac", 12, 2.0),
    ]);
    let m = Model::new(&s, s.taken_at, TimeZone::UTC);
    let muster_ui::model::Yours::Known(rows) = &m.machines else {
        panic!("{:?}", m.machines);
    };
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0].state,
        muster_core::MachineState::Pressed(vec![muster_core::Strain::Cpu])
    );
    assert_eq!(rows[1].state, muster_core::MachineState::Calm);
    assert!((rows[0].load[0] - 1.75).abs() < 1e-9, "{:?}", rows[0].load);
    assert!((rows[1].memory_used() - 0.75).abs() < 1e-9);
    assert!((rows[1].disk_used() - 0.6).abs() < 1e-9);

    let page = text(&s, Screen::Overview, 182, 140);
    assert!(page.contains("MACHINES load per CPU · last hour"), "{page}");
    assert!(
        page.contains("debian  ▲ cpu 10m  mem 75% · swap 25% · disk 60%"),
        "{page}"
    );
    assert!(page.contains("1.75 / CPU"), "{page}");
    assert!(
        page.contains("mac  mem 75% · swap 25% · disk 60%"),
        "{page}"
    );
    assert!(page.contains("0.25 / CPU"), "{page}");
}

/// On a narrow column the figures are cut, never the strain: it comes first, and then the
/// strained figures.
#[test]
fn a_machines_strain_outlasts_its_figures_as_the_column_narrows() {
    let base = fixture("all-clear");
    let mut debian = machine_samples(&base, "debian", 12, 14.0);
    for sample in &mut debian.samples {
        sample.memory_available_mib = 512;
        sample.gpus = vec![muster_api::GpuView {
            busy_percent: 97,
            memory_used_mib: 7_900,
            memory_total_mib: 8_192,
        }];
    }
    let s = with_machines(vec![debian]);
    // The machines row is on the wide form, from 150 columns; the figures are cut
    // somewhere on the way down.
    let mut cut = false;
    for cols in (150..=240).step_by(5) {
        let page = text(&s, Screen::Overview, cols, 140);
        let line = page
            .lines()
            .find(|l| l.contains("debian  "))
            .unwrap_or_else(|| panic!("{cols}: {page}"));
        assert!(
            line.contains("debian  ▲ cpu, memory, gpu_memory 10m  mem "),
            "{cols}: {line}"
        );
        cut |= !line.contains("disk 60%");
    }
    assert!(cut, "the figures were never cut");
    let page = text(&s, Screen::Overview, 240, 140);
    assert!(
        page.contains(
            "debian  ▲ cpu, memory, gpu_memory 10m  mem 97% · gpu mem 96% · swap 25% · disk 60%"
        ),
        "{page}"
    );
}

#[test]
fn the_machines_row_says_when_none_reports_and_is_absent_on_an_older_server() {
    let s = with_machines(Vec::new());
    let page = text(&s, Screen::Overview, 182, 140);
    assert!(
        page.contains("no machine reports its load · muster host report --every 1m"),
        "{page}"
    );
    let mut old = fixture("all-clear");
    old.machines = Some(muster_ui::snapshot::Answer::TooOld);
    let page = text(&old, Screen::Overview, 182, 140);
    assert!(!page.contains("MACHINES"), "{page}");
    // A snapshot taken before the UI read machines has none, and draws as it did.
    assert_eq!(fixture("all-clear").machines, None);
}

#[test]
fn every_machine_is_on_the_screen_at_common_sizes_and_on_health_and_narrow() {
    for name in ["needs-you", "all-clear"] {
        let s = three_machines(name);
        // 1820×1400 in two widths of cell, 2000×1600 and 2400×1600, then health and the
        // narrow form.
        for (screen, cols, rows) in [
            (Screen::Overview, 130, 50),
            (Screen::Overview, 182, 50),
            (Screen::Overview, 142, 57),
            (Screen::Overview, 171, 57),
            (Screen::Health, 171, 57),
            (Screen::Health, 130, 50),
            (Screen::Narrow, 54, 57),
        ] {
            let page = text(&s, screen, cols, rows);
            for said in ["MACHINES", "▲ cpu 10m", "▲ memory, disk 10m", "silent 24m"] {
                assert!(
                    page.contains(said),
                    "{name} {screen:?} {cols}x{rows}: {said}\n{page}"
                );
            }
        }
    }
}

#[test]
fn only_the_strained_figure_is_in_the_warn_colour() {
    let f = frame(&three_machines("all-clear"), Screen::Health, 171, 57);
    let warn = cell_of(&f, "▲ cpu").fg;
    // Short of CPU: the load, not its memory or disk.
    assert_eq!(cell_of(&f, "1.90").fg, warn);
    assert_ne!(cell_of(&f, "mem 50%").fg, warn);
    assert_ne!(cell_of(&f, "disk 50%").fg, warn);
    // Short of memory and disk: those, not its low load or its swap.
    assert_eq!(cell_of(&f, "mem 93%").fg, warn);
    assert_eq!(cell_of(&f, "disk 94%").fg, warn);
    assert_ne!(cell_of(&f, "0.25").fg, warn);
    assert_ne!(cell_of(&f, "swap 70%").fg, warn);
}

/// A live view's machine charts move on with the clock's minute, not each second.
#[test]
fn a_live_machines_chart_steps_once_a_minute() {
    let mut s = with_machines(Vec::new());
    let samples = machine_samples(&s, "mac", 20, 4.0);
    s.machines = with_machines(vec![samples]).machines;
    let minute = DrawnAt::minute_of(s.taken_at).to;
    let places = |second| {
        let now = minute + jiff::SignedDuration::from_secs(second);
        let drawn_at = DrawnAt::minute_of(now);
        let m = Model::drawn(&s, now, drawn_at, TimeZone::UTC, STALE_AFTER);
        match m.machines {
            Yours::Known(rows) => rows[0].at.clone(),
            other => panic!("no machines: {other:?}"),
        }
    };
    let first = places(0);
    assert_eq!(first.len(), 20);
    assert_eq!(places(59), first);
    assert_ne!(places(60), first);
}

#[test]
fn a_machines_line_is_spaced_by_time_so_a_silence_shows() {
    let page = text(&three_machines("all-clear"), Screen::Narrow, 54, 57);
    // The chart of the machine named at the start of a row is the row under it.
    let chart = |name: &str| -> Vec<bool> {
        let mut lines = page
            .lines()
            .skip_while(|l| !l.trim().starts_with(&format!("{name}  ")));
        let line = lines.nth(1).expect("its chart");
        let bars: Vec<bool> = line.chars().map(|c| ('▁'..='█').contains(&c)).collect();
        let first = bars.iter().position(|b| *b).expect("bars");
        // To the limit's words, which end the row.
        let end = line.chars().position(|c| c == '≤').expect("the limit") - 1;
        bars[first..end].to_vec()
    };
    let gaps = |bars: &[bool]| bars.windows(2).filter(|w| w[0] && !w[1]).count();
    assert!(chart("busy").iter().all(|b| *b), "{page}");
    // Twelve minutes of no report are a gap, with bars on both sides.
    let full = chart("full");
    assert_eq!(gaps(&full), 1, "{page}");
    assert_eq!(full.last(), Some(&true), "{page}");
    // Silent for 24 of the 60: the chart stops well short of now.
    let quiet = chart("quiet");
    let drawn = quiet.iter().filter(|b| **b).count();
    assert_eq!(quiet.last(), Some(&false), "{page}");
    assert!(
        drawn * 10 < quiet.len() * 7 && drawn * 2 > quiet.len(),
        "{drawn} of {}\n{page}",
        quiet.len()
    );
}

/// The frame of the overview with the agents' list asked to start at `from`, and its
/// lines.
fn scrolled(snapshot: &Snapshot, cols: u16, rows: u16, from: u16) -> (Frame, Vec<String>) {
    let model = Model::new(snapshot, snapshot.taken_at, TimeZone::UTC);
    let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Light), Pixels::TextOnly);
    canvas.scroll_agents(from);
    screens::draw(Screen::Overview, &model, &mut canvas);
    let f = canvas.finish();
    let lines = (0..rows).map(|y| row_text(&f, y)).collect();
    (f, lines)
}

/// The row of the first line holding `what`.
fn row_of(lines: &[String], what: &str) -> usize {
    lines
        .iter()
        .position(|l| l.contains(what))
        .unwrap_or_else(|| panic!("{what} in\n{}", lines.join("\n")))
}

/// Two columns at 1820×1400 and 2000×1600, three at 2400×1600 and on a short wide pane.
const LIST_SIZES: [(u16, u16); 4] = [(130, 50), (142, 57), (171, 57), (182, 50)];

#[test]
fn a_long_agent_list_scrolls_and_the_rest_keeps_its_place() {
    for name in ["needs-you", "all-clear"] {
        let base = three_machines(name);
        let long = with_more_agents(&base, 9);
        let longer = with_more_agents(&base, 20);
        for (cols, rows) in LIST_SIZES {
            let size = format!("{name} {cols}x{rows}");
            let (f, page) = scrolled(&long, cols, rows, 0);
            let list = f.agents.expect("an agents' list");
            assert!(list.most > 0, "{size}");
            let below = format!("↓ +{} more · j", list.most);
            row_of(&page, &below);
            assert!(!page.iter().any(|l| l.contains("↑ +")), "{size}");
            // The header, the first responder, the cards, every machine, the vitals.
            for said in [
                "AGENTS 16",
                "◑ first responder",
                "MACHINES",
                "▲ cpu 10m",
                "silent 24m",
                "VITALS",
                "read p95",
                "write p95",
                "memory",
                "last export",
            ] {
                row_of(&page, said);
            }
            if name == "needs-you" {
                row_of(&page, "BLOCKED ON YOU  uwb-142");
                row_of(&page, "BLOCKED ON YOU  mus-61");
            }
            // More agents move nothing. What is under the horizon moves with its items,
            // which list their leases, as does all of the third column.
            let (g, more) = scrolled(&longer, cols, rows, 0);
            assert_eq!(g.agents.unwrap().area, list.area, "{size}");
            if cols < 150 {
                for said in ["MACHINES", "HORIZON", "ready queue"] {
                    assert_eq!(row_of(&page, said), row_of(&more, said), "{size} {said}");
                }
            }
            // Scrolled to the end: the count is over the list, the last strip shown.
            let (h, end) = scrolled(&long, cols, rows, u16::MAX);
            assert_eq!(h.agents.unwrap().first, list.most, "{size}");
            row_of(&end, &format!("↑ +{} more · k", list.most));
            assert!(!end.iter().any(|l| l.contains("↓ +")), "{size}");
            for said in ["MACHINES", "VITALS", "ready queue"] {
                assert_eq!(row_of(&page, said), row_of(&end, said), "{size} {said}");
            }
            // In the middle, both.
            let (_, middle) = scrolled(&long, cols, rows, 1);
            row_of(&middle, "↑ +1 more · k");
            row_of(&middle, &format!("↓ +{} more · j", list.most - 1));
        }
    }
}

#[test]
fn every_agent_is_reached_by_scrolling_and_a_marker_answers_a_click() {
    use muster_ui::canvas::Target;
    let s = with_more_agents(&fixture("needs-you"), 5);
    let ids: Vec<String> = Model::new(&s, s.taken_at, TimeZone::UTC)
        .strips
        .iter()
        .map(|s| s.agent.to_string())
        .collect();
    for (cols, rows) in [(130, 50), (182, 50), (80, 40)] {
        let most = scrolled(&s, cols, rows, 0).0.agents.unwrap().most;
        let mut seen = Vec::new();
        for from in 0..=most {
            let (f, _) = scrolled(&s, cols, rows, from);
            seen.extend(f.hot.iter().filter_map(|(area, t)| match t {
                Target::Agent(id) if f.agents.unwrap().area.contains(area.as_position()) => {
                    Some(id.to_string())
                }
                _ => None,
            }));
            for (hidden, key) in [(from, 'k'), (most - from, 'j')] {
                let marked = f.hot.iter().any(|(area, t)| {
                    *t == Target::Key(key) && f.agents.unwrap().area.contains(area.as_position())
                });
                assert_eq!(marked, hidden > 0, "{cols}x{rows} from {from}: {key}");
            }
        }
        for id in &ids {
            assert!(seen.contains(id), "{cols}x{rows}: {id} never shown");
        }
    }
}

#[test]
fn a_list_that_fits_says_no_more_and_does_not_scroll() {
    let s = fixture("needs-you");
    for (cols, rows) in [(330, 57), (130, 90), (80, 90)] {
        let (f, page) = scrolled(&s, cols, rows, 3);
        let list = f.agents.expect("an agents' list");
        assert_eq!((list.first, list.most), (0, 0), "{cols}x{rows}");
        assert!(
            !page.iter().any(|l| l.contains(" more · ")),
            "{cols}x{rows}"
        );
    }
}

#[test]
fn the_narrow_forms_list_scrolls_over_the_machines_and_vitals() {
    let s = with_more_agents(&three_machines("needs-you"), 20);
    let (f, page) = scrolled(&s, 54, 57, 0);
    let most = f.agents.unwrap().most;
    for said in [
        "AGENTS 27",
        "first responder",
        "MACHINES",
        "silent 24m",
        "HORIZON",
        "VITALS",
        &format!("↓ +{most} more · j"),
    ] {
        row_of(&page, said);
    }
    let (_, end) = scrolled(&s, 54, 57, u16::MAX);
    row_of(&end, &format!("↑ +{most} more · k"));
    assert_eq!(row_of(&page, "MACHINES"), row_of(&end, "MACHINES"));
    assert_eq!(row_of(&page, "VITALS"), row_of(&end, "VITALS"));
}

/// Over many sizes, lengths and scroll positions: the list never panics, starts where
/// it was asked to as far as its end allows, and on a pane that holds it counts exactly
/// the strips it doesn't show, over and under them.
#[test]
fn the_agents_list_counts_exactly_what_it_hides_at_every_size() {
    use muster_ui::canvas::Target;
    for name in ["needs-you", "all-clear"] {
        for base in [fixture(name), three_machines(name)] {
            let machines = base.machines.is_some();
            for extra in [0, 3, 25] {
                let s = with_more_agents(&base, extra);
                let total = Model::new(&s, s.taken_at, TimeZone::UTC).strips.len();
                for cols in [40, 80, 100, 130, 149, 150, 182] {
                    for rows in [3, 8, 20, 40, 50, 57, 120] {
                        for from in [0, 1, u16::MAX] {
                            let size = format!("{name} +{extra} {cols}x{rows} from {from}");
                            let (f, page) = scrolled(&s, cols, rows, from);
                            let list = f.agents.expect("an agents' list");
                            assert_eq!(list.first, from.min(list.most), "{size}");
                            let mut shown: Vec<String> = f
                                .hot
                                .iter()
                                .filter_map(|(area, t)| match t {
                                    Target::Agent(id) if list.area.contains(area.as_position()) => {
                                        Some(id.to_string())
                                    }
                                    _ => None,
                                })
                                .collect();
                            shown.dedup();
                            // Two columns keep two strips, even on a pane too short for
                            // what is under them.
                            if (100..150).contains(&cols) && rows >= 20 {
                                assert!(shown.len() >= total.min(2), "{size}");
                            }
                            if rows < 40 {
                                continue;
                            }
                            assert_eq!(
                                usize::from(list.most),
                                total - shown.len(),
                                "{size}\n{}",
                                page.join("\n")
                            );
                            let up = list.first;
                            let down = list.most - list.first;
                            let said = |what: String| page.iter().any(|l| l.contains(&what));
                            assert_eq!(said(format!("↑ +{up} more")), up > 0, "{size}");
                            assert_eq!(said(format!("↓ +{down} more")), down > 0, "{size}");
                            assert!(!said("↑ +0".into()) && !said("↓ +0".into()), "{size}");
                            // However long the list, what is under it stays on the screen.
                            if machines && rows >= 50 {
                                for under in ["MACHINES", "silent 24m", "VITALS", "write p95"] {
                                    assert!(
                                        said(under.into()),
                                        "{size}: {under}\n{}",
                                        page.join("\n")
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Notes and events this poll didn't read, as they stayed busy, say so wherever they are
/// shown: with when an earlier poll read them, or that none were (GitHub #495).
#[test]
fn notes_from_an_earlier_poll_say_so() {
    let fresh = fixture("needs-you");
    let held = fixture_with(|v| {
        v["busy_notes"] = serde_json::json!({ "mus-88": "2026-12-08T17:39:00Z", "mus-91": null });
        let details = v["details"].as_array_mut().unwrap();
        details.retain(|d| d["task"]["id"] != "mus-91");
    });
    // Wide, the text form, and a wide pane too short for a row of its own.
    for (cols, rows, words) in [
        (171, 57, "notes as of 17:39 (the server was busy)"),
        (54, 57, "notes as of 17:39, server busy"),
        (171, 34, "as of 17:39, server busy"),
    ] {
        let page = text(&held, Screen::Overview, cols, rows);
        assert!(page.contains(words), "{cols}x{rows}\n{page}");
        assert!(!text(&fresh, Screen::Overview, cols, rows).contains("server"));
    }
    for (cols, words) in [
        (171, "notes not read (the server was busy)"),
        (54, "notes not read, server busy"),
    ] {
        let page = text(&held, Screen::Overview, cols, 57);
        assert!(page.contains(words), "{cols}\n{page}");
        assert!(!page.contains("no note since the claim"), "{page}");
    }
}

/// The task view says it too, and lays itself out again when only that changes.
#[test]
fn an_opened_task_says_its_notes_are_from_an_earlier_poll() {
    let fresh = fixture("needs-you");
    let held = fixture_with(|v| {
        v["busy_notes"] = serde_json::json!({ "mus-88": "2026-12-08T17:39:00Z" });
    });
    let id = "mus-88".parse().unwrap();
    for cols in [171, 54] {
        let mut layout = screens::detail::Layout::default();
        let mut opened = |s: &Snapshot| {
            let model = Model::new(s, s.taken_at, TimeZone::UTC);
            let mut canvas = Canvas::new(cols, 57, Theme::new(Mode::Light), Pixels::TextOnly);
            screens::detail::draw_with(&model, &mut canvas, Screen::Overview, &id, 0, &mut layout);
            format!("{:?}", canvas.finish().cells)
        };
        assert!(!opened(&fresh).contains("server was busy"));
        let page = opened(&held);
        assert!(
            page.contains("notes as of 17:39 (the server was busy)"),
            "{page}"
        );
        assert!(!opened(&fresh).contains("server was busy"));
    }
}

/// The debrief names the tasks whose events are from an earlier poll.
#[test]
fn the_debrief_says_which_events_are_from_an_earlier_poll() {
    let fresh = fixture("since-you-left");
    let mut v = serde_json::to_value(&fresh).unwrap();
    let tasks = v["history"]["answered"]["tasks"].as_array_mut().unwrap();
    for task in tasks.iter_mut().filter(|t| t["task"] == "uwb-151") {
        task["as_of"] = serde_json::json!("2026-12-08T17:39:00Z");
    }
    let held: Snapshot = serde_json::from_value(v).unwrap();
    for cols in [171, 54] {
        let page = text(&held, Screen::Debrief, cols, 57);
        assert!(
            page.contains("events as of 17:39 (the server was busy): uwb-151"),
            "{cols}\n{page}"
        );
        assert!(!text(&fresh, Screen::Debrief, cols, 57).contains("server was busy"));
    }
    // Many of them: the line wraps in a narrow pane, so the names aren't cut off.
    let mut v = serde_json::to_value(&held).unwrap();
    let tasks = v["history"]["answered"]["tasks"].as_array_mut().unwrap();
    for task in tasks.iter_mut().take(5) {
        task["as_of"] = serde_json::json!("2026-12-08T17:39:00Z");
    }
    let many: Snapshot = serde_json::from_value(v).unwrap();
    let page = text(&many, Screen::Debrief, 54, 57);
    assert!(
        page.contains("mus-88") && page.contains("+2 more"),
        "{page}"
    );
}

#[test]
fn the_graphs_text_twin_says_what_the_picture_does() {
    let s = fixture("graph");
    let page = text(&s, Screen::GraphText, 80, 200);
    for said in [
        "3 Graph",
        "showing 32 of 495 tasks",
        "claimed, ready, on you, ±2 hops",
        "CRITICAL PATH",
        "mus-88 ◑ → mus-94 ◌",
        "estimate not available yet",
        "MOST LEVERAGE",
        "mus-88     unblocks 7",
        "mus-70 Phase 3 · notices · 2/11 closed",
        "✓ mus-74 K11: the notices contract",
        "◑ mus-88 R4: notifier, inbox and push adapters  unblocks 7",
        "mac:r4-notifier · after mus-74, mus-80",
        "◆ mus-61",
        "◷ mus-97 Gate 3 dry run",
        "until 18:00",
        "quiet 34m",
        "lease 2m",
        "+3 waiting",
        "mus · no epic",
        "closed, folded:",
        "at @graph",
    ] {
        assert!(page.contains(said), "no {said:?} in\n{page}");
    }
    // Without pixels a wide pane shows the text form too: edges are never left out.
    assert!(text(&s, Screen::Graph, 171, 200).contains("after mus-74, mus-80"));
}

#[test]
fn the_graph_draws_boxes_and_edges_where_it_has_pixels() {
    let s = fixture("graph");
    let model = Model::new(&s, s.taken_at, TimeZone::UTC);
    let mut canvas = Canvas::new(171, 57, Theme::new(Mode::Dark), Pixels::Drawn);
    screens::draw(Screen::Graph, &model, &mut canvas);
    let frame = canvas.finish();
    let edges: Vec<_> = frame
        .marks
        .iter()
        .filter_map(|m| match &m.graphic {
            Graphic::Edges { edges } => Some(edges),
            _ => None,
        })
        .collect();
    assert_eq!(edges.len(), 3, "one mark per gap between four columns");
    // The critical path's edges in view are heavy.
    assert!(edges.iter().any(|gap| gap.iter().any(|e| e.heavy)));
    assert!(
        frame
            .marks
            .iter()
            .any(|m| matches!(m.graphic, Graphic::Minimap { .. }))
    );
    // A click on a task opens it.
    let opens = |id: &str| {
        let id = id.parse().unwrap();
        frame
            .hot
            .iter()
            .any(|(_, t)| matches!(t, Target::Task(at) if *at == id))
    };
    assert!(opens("mus-88") && opens("mus-70"));
}

#[test]
fn the_graphs_options_change_what_it_draws() {
    let s = fixture("graph");
    let model = Model::new(&s, s.taken_at, TimeZone::UTC);
    let page = |options: &screens::graph::Options| {
        let mut canvas = Canvas::new(171, 57, Theme::new(Mode::Dark), Pixels::Drawn);
        screens::graph::draw_with(&model, &mut canvas, Screen::Graph, options);
        lines(&canvas.finish())
    };
    let options = screens::graph::Options::default();
    // The text form lists 32; four columns have no room for one of them.
    assert!(page(&options).contains("showing 31 of"));
    let none = screens::graph::Options {
        hops: 0,
        ..options.clone()
    };
    assert!(page(&none).contains("0 from frontier"));
    assert!(page(&none).contains("showing 17 of"));
    let pointed = screens::graph::Options {
        pointed: Some("mus-88".parse().unwrap()),
        ..options.clone()
    };
    let shown = page(&pointed);
    assert!(shown.contains("UNDER THE POINTER"), "{shown}");
    assert!(shown.contains("blocked by mus-74, mus-80"), "{shown}");
    assert!(shown.contains("7 open downstream"), "{shown}");
    assert!(!shown.contains("LEGEND"));
}

#[test]
fn the_graph_says_when_its_edges_are_not_there() {
    let mut s = fixture("graph");
    for (graph, said) in [
        (None, "links not read yet"),
        (Some(Answer::TooOld), "this server is too old to say"),
        (
            Some(Answer::Failed("no answer".to_owned())),
            "links not read: no answer",
        ),
    ] {
        s.graph = graph;
        let page = text(&s, Screen::GraphText, 80, 200);
        assert!(page.contains(said), "no {said:?} in\n{page}");
        // What wasn't read is never said to be absent.
        assert!(
            !page.contains("no epic") && !page.contains("no open chain"),
            "{page}"
        );
        assert!(page.contains("mus · epic not read"), "{page}");
    }
}

#[test]
fn the_agents_text_twin_names_each_projects_agents_and_who_answers() {
    let s = fixture("agents");
    let page = text(&s, Screen::AgentsText, 54, 57);
    let order = [
        "8 working · idle 2 · ready 9",
        "ORCHESTRATORS 2",
        "◑ orchestrator mac        app web 2nd",
        "◑ orchestrator build-box  ops web",
        "+ 3 other sessions: quiet, 1st only of paused  e",
        "APP  1st orchestrator mac · 3 holding · ready 4",
        "◑ app-login    mac        claude app-41",
        "◑ app-csv      mac        codex  app-44",
        "◑ pr212-audit  mac        claude app-47",
        "○ app-onboard  mac        agy       idle 4m · app-38",
        "+ 2 finished",
        "OPS  1st orchestrator build-box · 3 holding ◆ 1",
        "◑ ops-backup   build-box  claude ops-17",
        "◑ ops-tls      build-box  codex  ops-19  waiting #88",
        "◑ ops-alerts   build-box  agy    ops-21    quiet 34m",
        "WEB  1st orchestrator build-box · 2 holding",
        "+1 watching · ready 1",
        "◑ web-forms    mac        claude web-12",
        "○ web-perf     build-box  codex      idle 7m · web-7",
        "+ 1 finished",
        "paused  uwb · 2 ready · 1st quiet since Dec 9",
        "PEOPLE AND VIEWS 4",
        "human        mac",
        "person · acted 38m",
        "muster-ui    mac",
        "muster-host  build-box, mac",
        "NOT TIED TO A PROJECT 1",
        "○ scratch-1    mac",
        "other · seen 22m",
        "@agents",
    ];
    let mut from = 0;
    for said in order {
        let at = page[from..]
            .find(said)
            .unwrap_or_else(|| panic!("no {said:?} after byte {from} in\n{page}"));
        from += at + said.len();
    }
    // Below 100 columns the tab is its text form; from there, the two columns.
    assert_eq!(
        text(&s, Screen::Agents, 99, 57),
        text(&s, Screen::AgentsText, 99, 57)
    );
    let wide = text(&s, Screen::Agents, 171, 57);
    for said in [
        "4 Agents",
        "1st responder build-box:orchestrator for ops   +1",
        "ORCHESTRATORS 2 · first responder per project",
        "first responder   app   web 2nd",
        "3 holding · 1 idle · 2 finished",
        "because          subscribed to app and web",
        "✓ every project with active work has a live one",
        "PEOPLE AND VIEWS 4 · never a responder",
        "no subscription, no claim yet: listed, never 1st",
        "MACHINES × PROJECTS agents",
        "HOW MUSTER KNOWS",
        "PROJECTS 3 · grouped by project (g: by machine, by orchestrator)",
        "◆ 1 on you: ops-15",
        "+1 watching",
        "4m progress limiter wired per account; 12/12 tests pass",
        "no claim · last held app-38, closed done 17:31",
        "+ 2 finished · mac:app-search, mac:app-i18n · last seen Dec 12    e",
        "waiting · PR #88",
        "no claim · last held web-7, released 17:35",
        "paused  uwb · 2 ready · no worker's claim · its 1st mac:orch-ad quiet since Dec 9",
        "idle workers 2 · ready queue 9 · workers on build-box 5, on mac 5",
        "at @agents",
    ] {
        assert!(wide.contains(said), "no {said:?} in\n{wide}");
    }
}

/// The server's `agent="other"` series is the inboxes past its cap, not an agent: it is
/// counted on the line under the named ones, with the unread of the rows cut off too. A
/// server too old to count them is said to hold at least one.
#[test]
fn inboxes_past_the_servers_cap_are_more_inboxes_not_an_agent() {
    let mut s = fixture("needs-you");
    let mut named = String::new();
    for i in 0..50 {
        writeln!(named, "muster_inbox_unread{{agent=\"mac:w{i:02}\"}} 2").unwrap();
    }
    let other = "muster_inbox_unread{agent=\"other\"} 900\n";
    let counted = "muster_inbox_unread_other_inboxes 7\n";
    // As many named rows as the pane has room for; the rest are cut.
    let shown =
        |page: &str| u32::try_from(page.lines().filter(|l| l.contains("mac:w")).count()).unwrap();

    s.metrics = Some(format!("{named}{other}{counted}"));
    let page = text(&s, Screen::Inbox, 200, 60);
    let cut = 50 - shown(&page);
    assert!(cut > 0, "{page}");
    let line = format!("+{} more inboxes · {} unread", cut + 7, cut * 2 + 900);
    assert!(page.contains(&line), "{line} in:\n{page}");
    assert!(!page.contains("other "), "{page}");

    s.metrics = Some(format!("{named}{other}"));
    let page = text(&s, Screen::Inbox, 200, 60);
    let line = format!("+{} or more inboxes · {} unread", cut + 1, cut * 2 + 900);
    assert!(page.contains(&line), "{line} in:\n{page}");

    // Every inbox named: only the rows cut off are counted.
    s.metrics = Some(named);
    let page = text(&s, Screen::Inbox, 200, 60);
    assert!(page.contains(&format!("+{cut} more")), "{page}");
    assert!(!page.contains("more inboxes"), "{page}");
}

/// An inbox is ochre where the doctor's `unread_inboxes` warns: past one page of the
/// inbox, not at it.
#[test]
fn an_inbox_is_ochre_past_a_page_of_unread_not_at_it() {
    let mut s = fixture("needs-you");
    let page = muster_core::INBOX_PAGE;
    s.metrics = Some(format!(
        "muster_inbox_unread{{agent=\"mac:full\"}} {page}\n\
         muster_inbox_unread{{agent=\"mac:over\"}} {}\n",
        page + 1
    ));
    let f = frame(&s, Screen::Inbox, 200, 60);
    let warn = f.theme.cell(Ink::Warn);
    assert_ne!(cell_of(&f, "mac:full").fg, warn);
    assert_eq!(cell_of(&f, "mac:over").fg, warn);
}

/// A lease is ending under the server's default `warn_before`, when its holder is warned:
/// at 4 minutes, not at 5.
#[test]
fn a_lease_is_ending_under_five_minutes() {
    let attention = |minutes| {
        let mut s = fixture("needs-you");
        let until = s.taken_at + jiff::SignedDuration::from_mins(minutes);
        let claim = s
            .tasks
            .iter_mut()
            .filter(|t| t.id.to_string() == "mus-88")
            .find_map(|t| t.claim.as_mut())
            .unwrap();
        claim.lease_until = until;
        let m = Model::new(&s, s.taken_at, TimeZone::UTC);
        let strip = m.strips.iter().find(|x| x.task.to_string() == "mus-88");
        strip.unwrap().attention
    };
    assert_eq!(attention(4), Attention::LeaseEnding);
    assert_ne!(attention(5), Attention::LeaseEnding);
}

/// The server's own `warn_before`, where it says it, is when a lease is ending.
#[test]
fn a_lease_is_ending_when_the_server_warns_its_holder() {
    for (warn, ending) in [("12m", true), ("2m", false), ("5m", false)] {
        let s = fixture_with(|v| {
            v["status"]["lease_warn_before"] = warn.into();
            claim_of(v, "mus-88")["lease_until"] = "2026-12-08T17:50:08Z".into();
        });
        let m = Model::new(&s, s.taken_at, TimeZone::UTC);
        let strip = m.strips.iter().find(|x| x.task.to_string() == "mus-88");
        let is = strip.unwrap().attention == Attention::LeaseEnding;
        assert_eq!(is, ending, "{warn}");
        let coming = m.horizon.iter().any(|h| h.what == "mus-88 lease ends");
        assert_eq!(coming, ending, "{warn}");
        // Its agent's own screen says the same.
        let mut c = Canvas::new(171, 60, Theme::new(Mode::Light), Pixels::Drawn);
        let agent = strip.unwrap().agent.clone();
        screens::agent::draw(&m, &mut c, Screen::Overview, &agent, false, 0);
        let tone = c.finish().marks.iter().find_map(|m| match m.graphic {
            Graphic::Lease { tone, .. } => Some(tone),
            _ => None,
        });
        assert_eq!(
            tone,
            Some(if ending { Tone::Warn } else { Tone::Calm }),
            "{warn}"
        );
    }
}

/// A full ring is the claim's own lease, on every screen that has one; the default only
/// where the server doesn't say how long it is, and then it says so.
#[test]
fn a_lease_ring_is_a_share_of_the_claims_own_lease() {
    let rings = |f: &Frame| -> Vec<(f64, bool)> {
        f.marks
            .iter()
            .filter_map(|m| match m.graphic {
                Graphic::Lease { left, assumed, .. } => Some((left, assumed)),
                _ => None,
            })
            .collect()
    };
    let agent = "mac:r4-notifier".parse().unwrap();
    // 12 minutes left of an hour, of 15 minutes, and of a length nobody said.
    for (lease, left, words) in [
        (Some("1h"), 0.2, "of 1h00m"),
        (Some("15m"), 0.8, "of 15m"),
        (None, 0.8, "of 15m, assumed"),
    ] {
        let s = fixture_with(|v| {
            for t in v["tasks"].as_array_mut().unwrap() {
                let Some(claim) = t.get_mut("claim").filter(|c| c.is_object()) else {
                    continue;
                };
                claim["lease_until"] = "2026-12-08T17:54:08Z".into();
                claim["lease"] = lease.into();
            }
        });
        for (screen, cols) in [
            (Screen::Overview, 171),
            (Screen::Narrow, 54),
            (Screen::Graph, 171),
            (Screen::Agents, 171),
        ] {
            let rings = rings(&frame(&s, screen, cols, 60));
            assert!(!rings.is_empty(), "{screen:?}: no ring");
            for (share, assumed) in rings {
                assert!(
                    (share - left).abs() < 1e-9,
                    "{screen:?}, {lease:?}: {share}"
                );
                assert_eq!(assumed, lease.is_none(), "{screen:?}");
            }
        }
        let model = Model::new(&s, s.taken_at, TimeZone::UTC);
        for cols in [171, 80] {
            let mut c = Canvas::new(cols, 60, Theme::new(Mode::Light), Pixels::Drawn);
            screens::agent::draw(&model, &mut c, Screen::Overview, &agent, false, 0);
            let page = lines(&c.finish());
            assert!(page.contains(words), "{cols}: no {words:?} in\n{page}");
            assert_eq!(page.contains("assumed"), lease.is_none(), "{page}");
        }
    }
}

/// Each label that states one of the UI's own constants says that constant, and today's
/// value, so that a change of either is a deliberate one.
#[test]
fn labels_say_the_constants_they_state() {
    use muster_ui::attention::{CHATTER_AT, FLOOD_WINDOW};
    use muster_ui::model::{
        EARLIER, FINISHED_WITHIN, HORIZON, QUIET_AFTER, RECENT, SEEN_WITHIN, STALE_AFTER,
        WAITING_AT_MOST, short,
    };
    use muster_ui::words::{days, span};
    let has = |page: &str, built: String, today: &str| {
        assert_eq!(built, today);
        assert!(page.contains(&built), "no {built:?} in\n{page}");
    };
    let calm = fixture("all-clear");
    let page = text(&calm, Screen::Overview, 200, 90);
    let stale = format!("an answer over {} old", span(STALE_AFTER));
    has(&page, stale, "an answer over 30 s old");
    let quiet = format!("quiet > {}", short(QUIET_AFTER));
    has(&page, quiet, "quiet > 30m");
    has(&page, format!("next {}", span(HORIZON)), "next 3 h");
    let recorded = format!("LAST {}", span(RECENT).to_uppercase());
    has(&page, recorded, "LAST 2 H");
    let earlier = format!("earlier · last {}", span(EARLIER));
    has(&page, earlier, "earlier · last 24 h");

    // Nothing to come, in either form.
    let mut idle = calm.clone();
    for t in &mut idle.tasks {
        t.defer_until = None;
        if let Some(c) = &mut t.claim {
            c.lease_until = idle.taken_at + jiff::SignedDuration::from_mins(10);
        }
    }
    let none = format!("nothing known in the next {}", span(HORIZON));
    for (screen, cols) in [(Screen::Overview, 200), (Screen::Narrow, 60)] {
        let page = text(&idle, screen, cols, 90);
        has(&page, none.clone(), "nothing known in the next 3 h");
    }
    let page = text(&idle, Screen::Overview, 200, 90);
    has(&page, format!("none in {}", span(HORIZON)), "none in 3 h");

    let page = text(&calm, Screen::Inbox, 200, 60);
    let mins = FLOOD_WINDOW.as_mins();
    has(
        &page,
        format!("in {mins} min is shown"),
        "in 10 min is shown",
    );
    let chatter = format!("changing {CHATTER_AT}× in {mins} min");
    has(&page, chatter, "changing 3× in 10 min");

    let graph = lines(&frame(&fixture("graph"), Screen::Graph, 171, 60));
    let folded = format!(
        "folded, last {}",
        span(muster_ui::frontier::RECENTLY_CLOSED)
    );
    has(&graph, folded, "folded, last 6 h");

    let agents = text(&fixture("agents"), Screen::Agents, 200, 120);
    let seen = span(SEEN_WITHIN);
    has(
        &agents,
        format!("seen ≤ {seen}, or 1st"),
        "seen ≤ 10 m, or 1st",
    );
    has(
        &agents,
        format!("no claim, seen ≤ {seen}"),
        "no claim, seen ≤ 10 m",
    );
    let finished = format!("seen {seen} to {} ago", short(FINISHED_WITHIN));
    has(&agents, finished, "seen 10 m to 7 d ago");

    // A wait past its limit, on the Agents tab.
    let needs = fixture("needs-you");
    let since = attention_of(&needs, "mus-91").1.expect("k12 waits").since;
    let late = answered_at(&needs, since + WAITING_AT_MOST);
    let page = text(&late, Screen::Agents, 200, 120);
    let waits = format!("waiting {}h+", WAITING_AT_MOST.as_hours());
    has(&page, waits, "waiting 4h+");

    let detail = fixture("agent-detail");
    let model = Model::new(&detail, detail.taken_at, TimeZone::UTC);
    let record = days(muster_ui::focus::RECORD_WITHIN);
    for (cols, before) in [(200, "last "), (80, "· ")] {
        let mut c = Canvas::new(cols, 200, Theme::new(Mode::Light), Pixels::Drawn);
        let agent = "mac:r4-notifier".parse().unwrap();
        screens::agent::draw(&model, &mut c, Screen::Agents, &agent, false, 0);
        let page = lines(&c.finish());
        has(
            &page,
            format!("{before}{record}"),
            &format!("{before}30 days"),
        );
        let mut c = Canvas::new(cols, 200, Theme::new(Mode::Light), Pixels::Drawn);
        let task = "mus-74".parse().unwrap();
        screens::task::draw(&model, &mut c, Screen::Inbox, &task, false, 0);
        let page = lines(&c.finish());
        let rungs = format!(" of {}", muster_ui::provenance::RUNGS.len());
        has(&page, rungs, " of 7");
    }

    let mut unread = fixture("since-you-left");
    if let Some(you) = &mut unread.you {
        you.last_read = None;
    }
    let page = text(&unread, Screen::Debrief, 200, 60);
    assert!(page.contains("no read position: the last day"), "{page}");
}

/// Polled less often, an answer is stale later, and the screens say when.
#[test]
fn what_is_stale_follows_how_often_the_view_polls() {
    use muster_ui::model::stale_after;
    let secs = jiff::SignedDuration::from_secs;
    assert_eq!(stale_after(secs(1)), secs(30));
    assert_eq!(stale_after(secs(10)), secs(30));
    assert_eq!(stale_after(secs(30)), secs(90));
    assert_eq!(
        stale_after(jiff::SignedDuration::MAX),
        jiff::SignedDuration::MAX
    );
    let s = fixture("all-clear");
    let draw = |screen, after| {
        let m = Model::stale_past(&s, s.taken_at, TimeZone::UTC, after);
        let mut c = Canvas::new(200, 60, Theme::new(Mode::Light), Pixels::TextOnly);
        screens::draw(screen, &m, &mut c);
        lines(&c.finish())
    };
    let page = draw(Screen::Overview, stale_after(secs(60)));
    assert!(
        page.contains("an answer over 3 m old: it can't vouch"),
        "{page}"
    );
    let page = draw(Screen::Inbox, stale_after(secs(60)));
    assert!(page.contains("3 m without an answer"), "{page}");
}

/// The last export's bullet runs to the age at which its check fails, with a tick where
/// it warns.
#[test]
fn the_export_bullet_runs_to_the_age_that_fails() {
    use muster_core::doctor::{BACKUP_FAIL_AGE, BACKUP_WARN_AGE};
    let hours = |age: jiff::SignedDuration| age.as_secs_f64() / 3600.0;
    let s = fixture("needs-you");
    for screen in [Screen::Health, Screen::Overview] {
        let scales: Vec<f64> = frame(&s, screen, 200, 60)
            .marks
            .iter()
            .filter_map(|m| match m.graphic {
                Graphic::Bullet {
                    max,
                    marker: Some(at),
                    ..
                } if (at - hours(BACKUP_WARN_AGE)).abs() < 1e-9 => Some(max),
                _ => None,
            })
            .collect();
        assert_eq!(scales.len(), 1, "{screen:?}");
        assert!(
            (scales[0] - hours(BACKUP_FAIL_AGE)).abs() < 1e-9,
            "{screen:?}"
        );
    }
}

/// Draws one screen on a canvas.
type Draw<'a> = &'a dyn Fn(&mut Canvas);

/// Every key a key row shows answers a click as the key does, on every view and detail, at
/// every width (GitHub #920): `j k` by halves, Escape as going back.
#[test]
fn every_key_shown_answers_a_click() {
    use muster_ui::canvas::Target;
    let s = fixture("agent-detail");
    let model = Model::new(&s, s.taken_at, TimeZone::UTC);
    let draws: [(&str, Draw<'_>); 15] = [
        ("overview", &|c| screens::draw(Screen::Overview, &model, c)),
        ("overview as text", &|c| {
            screens::draw(Screen::Narrow, &model, c);
        }),
        ("roadmap", &|c| screens::draw(Screen::Roadmap, &model, c)),
        ("roadmap as text", &|c| {
            screens::draw(Screen::RoadmapText, &model, c);
        }),
        ("graph", &|c| screens::draw(Screen::Graph, &model, c)),
        ("graph as text", &|c| {
            screens::draw(Screen::GraphText, &model, c);
        }),
        ("agents", &|c| screens::draw(Screen::Agents, &model, c)),
        ("agents as text", &|c| {
            screens::draw(Screen::AgentsText, &model, c);
        }),
        ("inbox", &|c| screens::draw(Screen::Inbox, &model, c)),
        ("inbox as text", &|c| {
            screens::draw(Screen::InboxText, &model, c);
        }),
        ("health", &|c| screens::draw(Screen::Health, &model, c)),
        ("debrief", &|c| screens::draw(Screen::Debrief, &model, c)),
        ("task", &|c| {
            let id = "mus-74".parse().unwrap();
            screens::task::draw(&model, c, Screen::Inbox, &id, false, 0);
        }),
        ("agent", &|c| {
            let id = "mac:r4-notifier".parse().unwrap();
            screens::agent::draw(&model, c, Screen::Inbox, &id, false, 0);
        }),
        ("whole task", &|c| {
            let id = "mus-74".parse().unwrap();
            screens::detail::draw(&model, c, Screen::Inbox, &id, 0);
        }),
    ];
    for (name, draw) in draws {
        let widths = [20, 40, 54, 80, 100, 120, 150, 171, 240];
        for (cols, rows) in widths.iter().flat_map(|c| [12, 13, 50].map(|r| (*c, r))) {
            let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Dark), Pixels::Drawn);
            draw(&mut canvas);
            let f = canvas.finish();
            let cap = f.theme.cell(Ink::Panel2);
            let last = rows - 1;
            let row = row_text(&f, last);
            let mut keys = Vec::new();
            for x in 0..cols {
                let cell = &f.cells[(x, last)];
                let key = cell.symbol().chars().next().unwrap();
                if cell.bg != cap || key == ' ' {
                    continue;
                }
                let target = f.target_at(x, last).map(|(_, t)| t.clone());
                let wanted = match target {
                    Some(Target::Back) => "esc".contains(key),
                    ref t => *t == Some(Target::Key(key)),
                };
                assert!(
                    wanted,
                    "{name} at {cols}x{rows}: {key:?} does {target:?}\n{row}"
                );
                keys.push(key);
            }
            assert!(
                keys.contains(&'q'),
                "{name} at {cols}x{rows}: no way to quit\n{row}"
            );
            if !["overview", "overview as text"].contains(&name) && cols >= 40 {
                // Back, or the overview: by the key row, or by the tab row.
                let back = |t: &Target| matches!(t, Target::Back | Target::Key('1'));
                assert!(
                    f.hot.iter().any(|(_, t)| back(t)),
                    "{name} at {cols}x{rows}\n{row}"
                );
            }
        }
    }
}

/// From every view, every other one is a click away, and so are the text form and reading
/// now: in the tab row, or in the key row of a form that has none.
#[test]
fn every_view_is_a_click_from_every_other() {
    use muster_ui::canvas::Target;
    let s = fixture("since-you-left");
    let views = [
        (Screen::Overview, '1'),
        (Screen::Narrow, '1'),
        (Screen::Roadmap, '2'),
        (Screen::RoadmapText, '2'),
        (Screen::Graph, '3'),
        (Screen::GraphText, '3'),
        (Screen::Agents, '4'),
        (Screen::AgentsText, '4'),
        (Screen::Inbox, '5'),
        (Screen::InboxText, '5'),
        (Screen::Health, '6'),
        (Screen::Debrief, '7'),
        (Screen::DebriefText, '7'),
    ];
    for (screen, here) in views {
        for cols in [54, 60, 80, 99, 100, 105, 120, 171] {
            let f = frame(&s, screen, cols, 50);
            for key in ['1', '2', '3', '4', '5', '6', '7', 't', 'r', 'q'] {
                assert!(
                    key == here || f.hot.iter().any(|(_, t)| *t == Target::Key(key)),
                    "{screen:?} at {cols}: no click for {key}\n{}",
                    row_text(&f, 49)
                );
            }
        }
    }
}

/// Health opened from a notice points at its check, says what it found, and names the way
/// back, on a pane tall enough for every check and on one that lists only what isn't ok.
#[test]
fn health_points_at_the_check_a_notice_led_to() {
    use muster_ui::canvas::Target;
    let s = fixture("since-you-left");
    let model = Model::new(&s, s.taken_at, TimeZone::UTC);
    let ok = model
        .checks
        .iter()
        .find(|c| c.level == muster_api::CheckLevel::Ok && !c.detail.is_empty())
        .expect("a check that is ok");
    let start: String = ok.detail.chars().take(12).collect();
    for (cols, rows) in [(171, 57), (171, 24), (80, 40)] {
        let shown = |pointed: Option<&str>| {
            let mut c = Canvas::new(cols, rows, Theme::new(Mode::Dark), Pixels::Drawn);
            screens::health::draw_with(&model, &mut c, pointed);
            let f = c.finish();
            let page: Vec<String> = (0..rows).map(|y| row_text(&f, y)).collect();
            (page.join("\n"), f)
        };
        let (page, f) = shown(Some(&ok.name));
        let line = format!("› ✓ {}: {start}", ok.name);
        assert!(page.contains(&line), "{cols}x{rows}: no {line:?}\n{page}");
        assert!(f.hot.iter().any(|(_, t)| *t == Target::Back), "{page}");
        let (page, f) = shown(None);
        assert!(!page.contains('›'), "{page}");
        assert!(!f.hot.iter().any(|(_, t)| *t == Target::Back), "{page}");
        let (page, _) = shown(Some("no such check"));
        assert!(
            page.contains("no such check: not among the checks"),
            "{page}"
        );
    }
}
