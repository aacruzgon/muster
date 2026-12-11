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
