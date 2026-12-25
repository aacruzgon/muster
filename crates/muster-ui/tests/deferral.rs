//! When a deferral ends, as each screen says it: one set as a date (midnight UTC) reads as
//! that date in every time zone, any other in the reader's own, with its year when that
//! isn't this one.

use jiff::Timestamp;
use jiff::tz::TimeZone;
use muster_api::TaskDetail;
use muster_ui::canvas::{Canvas, Pixels};
use muster_ui::model::{DeferralForm, Model};
use muster_ui::screens::{Screen, detail, draw};
use muster_ui::snapshot::Snapshot;
use muster_ui::theme::{Mode, Theme};
use serde_json::json;

#[expect(dead_code, reason = "tests/golden.rs uses the rest")]
mod common;

/// The graph's fixture, taken at 12:42 of December 8 in New York, with its deferred tasks
/// ending `ends`.
fn deferred(ends: &[(&str, &str)]) -> Snapshot {
    let mut s = common::fixture("graph");
    for (id, at) in ends {
        let task = s.tasks.iter_mut().find(|t| t.id.to_string() == *id);
        task.expect("the fixture's task").defer_until = Some(at.parse().expect("a time"));
    }
    s
}

/// A date of each of two years, a time in this one and a time in the next.
const ENDS: [(&str, &str); 4] = [
    ("mus-97", "2027-06-30T00:00:00Z"),
    ("uwb-150", "2027-02-01T00:00:00Z"),
    ("mus-132", "2027-01-07T17:42:08Z"),
    ("mus-133", "2026-12-10T23:30:00Z"),
];

fn new_york() -> TimeZone {
    TimeZone::get("America/New_York").expect("a zone")
}

/// The cells' text of `screen` as `m` has it, `cols` wide.
fn text(m: &Model<'_>, screen: Screen, cols: u16) -> String {
    let theme = Theme::new(Mode::Light);
    let mut canvas = Canvas::new(cols, 57, theme, Pixels::Drawn);
    draw(screen, m, &mut canvas);
    read(canvas)
}

fn read(canvas: Canvas) -> String {
    let frame = canvas.finish();
    let cells = &frame.cells;
    (0..cells.area.height)
        .map(|y| {
            let line: String = (0..cells.area.width)
                .map(|x| cells[(x, y)].symbol())
                .collect();
            line.trim_end().to_owned() + "\n"
        })
        .collect()
}

fn assert_says(screen: &str, all: &[&str]) {
    for said in all {
        assert!(screen.contains(said), "no `{said}` in:\n{screen}");
    }
    // The day before the date set, at an hour nobody chose: what the screens said.
    for wrong in ["Jun 29", "Jan 31", "until Jun", "until Jan"] {
        assert!(!screen.contains(wrong), "`{wrong}` in:\n{screen}");
    }
}

#[test]
fn a_date_reads_as_set_and_a_time_in_the_readers_zone_with_another_years_year() {
    let s = deferred(&[]);
    let m = Model::new(&s, s.taken_at, new_york());
    let all = |at: &str| {
        let at: Timestamp = at.parse().expect("a time");
        [DeferralForm::Full, DeferralForm::Day, DeferralForm::Clock]
            .map(|form| m.deferral_end(at, form))
    };
    // Set as a date: that date, in this year or another, whichever side of UTC.
    assert_eq!(all("2027-06-30T00:00:00Z"), ["2027-06-30"; 3]);
    assert_eq!(all("2026-12-09T00:00:00Z"), ["2026-12-09"; 3]);
    let kolkata = TimeZone::get("Asia/Kolkata").expect("a zone");
    let east = Model::new(&s, s.taken_at, kolkata);
    let at = "2027-02-01T00:00:00Z".parse().expect("a time");
    assert_eq!(east.deferral_end(at, DeferralForm::Full), "2027-02-01");
    // A time today, in this year and in another, in New York's own hours.
    assert_eq!(
        all("2026-12-08T23:00:00Z"),
        ["Dec 08 18:00", "18:00", "18:00"]
    );
    assert_eq!(
        all("2026-12-10T23:30:00Z"),
        ["Dec 10 18:30", "Dec 10", "18:30"]
    );
    assert_eq!(
        all("2027-01-07T17:42:08Z"),
        ["2027-01-07 12:42", "2027-01-07", "2027-01-07 12:42"]
    );
    // The year is the reader's: 19:00 of December 31 in New York is still this one.
    assert_eq!(all("2027-01-01T00:00:01Z")[0], "Dec 31 19:00");
    // Midnight to the nanosecond only.
    assert_eq!(all("2027-06-30T00:00:00.000000001Z")[0], "2027-06-29 20:00");
}

#[test]
fn shelved_and_scheduled_says_each_end_and_cuts_the_title_before_it() {
    let s = deferred(&ENDS);
    let m = Model::new(&s, s.taken_at, new_york());
    let wide = text(&m, Screen::Inbox, 171);
    assert_says(
        &wide,
        &[
            "2027-06-30 deferral",
            "2027-02-01 deferral",
            "2027-01-07 12:42 deferral",
            "Dec 10 18:30 deferral",
        ],
    );
    // The narrowest wide form: the word goes, the id and each end stay whole.
    let narrowest = text(&m, Screen::Inbox, 100);
    assert_says(&narrowest, &[]);
    for (id, end) in [
        ("mus-97", "2027-06-30"),
        ("uwb-150", "2027-02-01"),
        ("mus-132", "2027-01-07 12:42"),
        ("mus-133", "Dec 10 18:30"),
    ] {
        let row = narrowest.lines().find(|l| l.contains(&format!("◷ {id} ")));
        let row = row.unwrap_or_else(|| panic!("no row of {id}:\n{narrowest}"));
        let row = row.trim_end();
        assert!(
            row.ends_with(end) || row.ends_with(&format!("{end} deferral")),
            "{row}"
        );
    }
}

#[test]
fn the_graphs_note_keeps_the_date_at_every_width() {
    let s = deferred(&ENDS);
    let m = Model::new(&s, s.taken_at, new_york());
    // A deferred task is drawn where there's room for its column: its date is, too.
    for cols in 100..200 {
        let screen = text(&m, Screen::Graph, cols);
        assert_says(&screen, &[]);
        for (id, end) in [("mus-97", "2027-06-30"), ("uwb-150", "2027-02-01")] {
            let drawn = screen.contains(&format!("◷ {id}"));
            assert!(!drawn || screen.contains(end), "{cols} {id}:\n{screen}");
        }
    }
    // Beside the id with `until` where that fits, else the date alone.
    assert_says(
        &text(&m, Screen::Graph, 155),
        &["◷ mus-97 until 2027-06-30"],
    );
    let date_alone = text(&m, Screen::Graph, 120);
    let row = date_alone.lines().find(|l| l.contains("◷ mus-97"));
    assert!(
        row.is_some_and(|l| l.contains("2027-06-30") && !l.contains("until")),
        "{date_alone}"
    );
    // In a node too narrow for that, under the id, beside the title, which is cut.
    let narrow = text(&m, Screen::Graph, 130);
    let mut rows = narrow.lines().skip_while(|l| !l.contains("◷ mus-97"));
    let (id_row, title_row) = (rows.next(), rows.next());
    assert!(id_row.is_some_and(|l| !l.contains("2027")), "{narrow}");
    assert!(
        title_row.is_some_and(|l| l.contains("Gate 3… 2027-06-30")),
        "{narrow}"
    );
    // As text.
    for cols in [80, 40] {
        assert_says(&text(&m, Screen::Graph, cols), &["until 2027-06-30"]);
    }
}

#[test]
fn the_horizon_says_a_dates_date_and_stays_in_line() {
    // 17:00 in New York: a deferral to December 9 ends in two hours, and one to a time
    // in one.
    let mut s = deferred(&[
        ("mus-132", "2026-12-09T00:00:00Z"),
        ("mus-133", "2026-12-08T23:00:00Z"),
    ]);
    let now = "2026-12-08T22:00:00Z".parse().expect("a time");
    s.answered_at = Some(now);
    let m = Model::new(&s, now, new_york());
    for (screen, cols) in [(Screen::Overview, 171), (Screen::Narrow, 80)] {
        let drawn = text(&m, screen, cols);
        assert_says(&drawn, &["2026-12-09", "18:00"]);
        // What each item is starts in the same column, under a date or a clock time.
        let column = |id: &str| {
            let ends = format!("{id} deferral ends");
            let mut items = drawn.lines().filter(|l| !l.contains("next known"));
            let line = items.find(|l| l.contains(&ends));
            let line = line.unwrap_or_else(|| panic!("no {ends}:\n{drawn}"));
            line[..line.find(&ends).expect("found")].chars().count()
        };
        assert_eq!(column("mus-132"), column("mus-133"), "{drawn}");
    }
    // With nothing on you, the overview also names the next thing known.
    s.tasks
        .retain(|t| t.id.to_string() != "mus-133" && t.blocked.is_none());
    for t in &mut s.tasks {
        t.claim = None;
    }
    let m = Model::new(&s, now, new_york());
    assert_says(
        &text(&m, Screen::Overview, 171),
        &["next known  2026-12-09 mus-132 deferral ends"],
    );
}

#[test]
fn a_task_in_full_says_the_date_set() {
    let mut s = deferred(&ENDS);
    let id = "mus-97".parse().expect("an id");
    let task = s.tasks.iter().find(|t| t.id == id).expect("the task");
    let full: TaskDetail =
        serde_json::from_value(json!({"task": task, "links": [], "notes": []})).expect("a detail");
    s.details.retain(|d| d.task.id != id);
    s.details.push(full);
    let m = Model::new(&s, s.taken_at, new_york());
    let mut canvas = Canvas::new(120, 57, Theme::new(Mode::Light), Pixels::TextOnly);
    detail::draw(&m, &mut canvas, Screen::Overview, &id, 0);
    let drawn = read(canvas);
    assert_says(&drawn, &["deferred  until 2027-06-30\n"]);
}
