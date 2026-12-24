//! The inbox tab (wireframe 07) on short and narrow panes: your notices come before the
//! rules table, what is cut says so, and the silent orchestrator's rule is the live one.

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use muster_ui::attention::{Attention, EXPIRED_AGAIN, words};
use muster_ui::canvas::{Canvas, Frame, Pixels};
use muster_ui::model::{Model, SEEN_WITHIN, Yours};
use muster_ui::screens::{Screen, draw};
use muster_ui::snapshot::Snapshot;
use muster_ui::theme::{Mode, Theme};
use serde_json::{Value, json};

#[expect(dead_code, reason = "the worlds are shared with the overview's tests")]
mod worlds;

use worlds::{agent, one, two};

fn since_you_left() -> Snapshot {
    serde_json::from_str(include_str!("fixtures/since-you-left.json")).expect("a fixture")
}

fn frame(s: &Snapshot, (cols, rows): (u16, u16)) -> Frame {
    let model = Model::new(s, s.taken_at, TimeZone::UTC);
    let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Light), Pixels::TextOnly);
    draw(Screen::Inbox, &model, &mut canvas);
    canvas.finish()
}

fn lines(frame: &Frame) -> Vec<String> {
    let area = frame.cells.area;
    (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| frame.cells[(x, y)].symbol().to_owned())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

fn items(s: &Snapshot) -> usize {
    match Attention::new(&Model::new(s, s.taken_at, TimeZone::UTC)) {
        Yours::Known(a) => a.items.len(),
        other => panic!("{other:?}"),
    }
}

/// The wide form's left column, its wrapped lines joined with single spaces.
fn left_words(lines: &[String]) -> String {
    let column: Vec<&str> = lines
        .iter()
        .map(|l| l.split('│').next().unwrap_or(l))
        .collect();
    let words = column.join(" ");
    words.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The wide form's notices drawn, each a row with `#` after its glyph.
fn drawn(lines: &[String]) -> usize {
    lines
        .iter()
        .filter(|l| l.chars().nth(3) == Some('#'))
        .count()
}

/// The `N` of the inbox's `+N more`, 0 without one.
fn more(lines: &[String]) -> usize {
    lines
        .iter()
        .find_map(|l| {
            let left = l.split('│').next()?.trim();
            left.strip_prefix('+')?.strip_suffix(" more")?.parse().ok()
        })
        .unwrap_or(0)
}

const WIDE: [u16; 5] = [100, 130, 160, 200, 220];

#[test]
fn a_24_row_pane_still_shows_your_inbox() {
    let s = since_you_left();
    for cols in WIDE {
        let page = lines(&frame(&s, (cols, 24)));
        let text = page.join("\n");
        assert!(text.contains("YOUR INBOX"), "{cols}:\n{text}");
        assert!(drawn(&page) >= 3, "{cols}:\n{text}");
        assert!(text.contains("a taller pane"), "{cols}:\n{text}");
    }
}

#[test]
fn a_30_row_pane_shows_every_notice_and_says_what_it_cut() {
    let s = since_you_left();
    for cols in WIDE {
        let page = lines(&frame(&s, (cols, 30)));
        let text = page.join("\n");
        assert_eq!(drawn(&page), items(&s), "{cols}:\n{text}");
        assert!(text.contains("a taller pane"), "{cols}:\n{text}");
    }
}

/// The inbox counts what it leaves out, and the table and its note are whole or marked.
#[test]
fn at_every_height_nothing_is_cut_unmarked() {
    let s = since_you_left();
    for cols in WIDE {
        for rows in 20..=70 {
            let page = lines(&frame(&s, (cols, rows)));
            let text = page.join("\n");
            assert!(text.contains("YOUR INBOX"), "{cols}x{rows}:\n{text}");
            assert_eq!(
                drawn(&page) + more(&page),
                items(&s),
                "{cols}x{rows}:\n{text}"
            );
            let left = left_words(&page);
            let whole = left.contains("▲ no_progre") && left.contains("RECORD debrief only.");
            assert_ne!(
                whole,
                left.contains("a taller pane"),
                "{cols}x{rows}:\n{text}"
            );
        }
    }
}

#[test]
fn a_tall_pane_draws_the_whole_table_and_note() {
    let s = since_you_left();
    for cols in WIDE {
        let text = left_words(&lines(&frame(&s, (cols, 57))));
        assert!(!text.contains("a taller pane"), "{cols}: {text}");
        assert!(text.contains("▲ no_progre"), "{cols}: {text}");
    }
}

#[test]
fn the_expired_rows_window_is_whole_at_every_width() {
    let s = since_you_left();
    for cols in [100, 130, 171, 240] {
        let page = lines(&frame(&s, (cols, 57)));
        let row = page
            .iter()
            .find(|l| l.contains("✕ expired"))
            .expect("the expired rule");
        assert!(row.contains(&words(EXPIRED_AGAIN)), "{cols}: {row}");
    }
}

/// `musterd` holds a health fail in a webhook's quiet hours unless the webhook says
/// otherwise, so the table doesn't say it is sent then.
#[test]
fn a_health_fail_is_not_said_to_pass_quiet_hours() {
    let text = left_words(&lines(&frame(&since_you_left(), (130, 57))));
    assert!(text.contains("at once, unless quiet"), "{text}");
    assert!(!text.contains("also in quiet"), "{text}");
    assert!(text.contains("quiet_allow_health_fail"), "{text}");
}

/// The holder's own notices do go to the holder alone; the routing to an orchestrator or
/// to both is the design's, and drawn gray.
#[test]
fn only_unbuilt_routing_is_gray() {
    let f = frame(&since_you_left(), (240, 57));
    let page = lines(&f);
    let ink = |kind: &str, cell: &str| {
        let (y, row) = page
            .iter()
            .enumerate()
            .find(|(_, l)| l.contains(kind))
            .unwrap_or_else(|| panic!("a row for {kind}"));
        let x = row[..row.find(cell).expect(cell)].chars().count();
        f.cells[(u16::try_from(x).unwrap(), u16::try_from(y).unwrap())].fg
    };
    let design = ink("● health fail", "both");
    assert_eq!(ink("◆ blocked on person", "orchestrator"), design);
    assert_ne!(ink("lease_expiring etc.", "the holder"), design);
    assert_ne!(ink("can't vouch", "UI rule"), design);
}

#[test]
fn the_funnels_heading_never_runs_into_the_budgets() {
    let s = since_you_left();
    for cols in 100..=220 {
        let head = lines(&frame(&s, (cols, 57)))[3].clone();
        assert!(head.contains(" YOUR ATTENTION BUDGET"), "{cols}: {head}");
    }
}

/// Both orchestrators last seen `secs` ago, with work ready.
fn quiet_for(secs: i64) -> Snapshot {
    one(|v| {
        let now: Timestamp = "2026-12-14T17:42:08Z".parse().unwrap();
        let seen: Value = json!((now - SignedDuration::from_secs(secs)).to_string());
        agent(v, "mac:orchestrator")["last_seen"] = seen.clone();
        agent(v, "build-box:orchestrator")["last_seen"] = seen;
    })
}

/// The table's "10 m" is the live rule's window, to the second, on both forms.
#[test]
fn a_silent_orchestrator_is_drawn_from_the_windows_first_second_past() {
    let window = SEEN_WITHIN.as_secs();
    for size in [(171, 57), (54, 90)] {
        let within = lines(&frame(&quiet_for(window), size)).join("\n");
        assert!(!within.contains("● build-box:orch"), "{size:?}:\n{within}");
        assert!(!within.contains("● mac:orch"), "{size:?}:\n{within}");
        let past = lines(&frame(&quiet_for(window + 1), size));
        let line = &past[if size.0 < 100 { 2 } else { 1 }];
        assert!(
            line.contains(":orchestrator silent 10m"),
            "{size:?}: {line}"
        );
    }
    // The alarm comes first on the status line, so a narrower pane cuts other words.
    let line = lines(&frame(&quiet_for(window + 1), (100, 57)))[1].clone();
    assert!(line.contains("silent 10m with work waiting"), "{line}");
}

#[test]
fn the_narrow_form_has_a_line_per_quiet_project() {
    let s = two(|v| {
        worlds::watch(v, "mac:orchestrator", &["app"]);
        agent(v, "build-box:orchestrator")["last_seen"] = worlds::ago(12);
    });
    let page = lines(&frame(&s, (54, 90)));
    assert!(page[2].contains("● ops: build-box:orch"), "{}", page[2]);
    assert!(page[3].contains("● web: build-box:orch"), "{}", page[3]);
    assert!(page[4].contains("YOUR INBOX"), "{}", page[4]);
}
