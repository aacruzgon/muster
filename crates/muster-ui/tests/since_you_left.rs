//! The debrief (03) and the attention model (07), as facts: what ranks where, what the
//! board was then, which tier each notice falls in and why.

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use muster_ui::attention::{Attention, Tier};
use muster_ui::canvas::{Canvas, Pixels};
use muster_ui::debrief::{Debrief, Rank};
use muster_ui::graphic::Graphic;
use muster_ui::model::{DrawnAt, Model, STALE_AFTER, Yours};
use muster_ui::screens::{self, Screen};
use muster_ui::snapshot::{Answer, ForYou, History, Snapshot};
use muster_ui::theme::{Mode, Theme};

fn fixture(name: &str) -> Snapshot {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn debrief(s: &Snapshot) -> Debrief {
    match Debrief::new(s, s.taken_at) {
        Yours::Known(d) => d,
        other => panic!("no debrief: {other:?}"),
    }
}

fn attention(s: &Snapshot) -> Attention {
    let m = Model::new(s, s.taken_at, TimeZone::UTC);
    match Attention::new(&m) {
        Yours::Known(a) => a,
        other => panic!("no attention: {other:?}"),
    }
}

fn text(snapshot: &Snapshot, screen: Screen, cols: u16, rows: u16) -> String {
    let model = Model::new(snapshot, snapshot.taken_at, TimeZone::UTC);
    let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Light), Pixels::TextOnly);
    screens::draw(screen, &model, &mut canvas);
    let frame = canvas.finish();
    let mut out = String::new();
    for row in 0..frame.cells.area.height {
        for col in 0..frame.cells.area.width {
            out.push_str(frame.cells[(col, row)].symbol());
        }
        out.push('\n');
    }
    out
}

/// A live debrief's lanes step once a minute, and still place an event of the current minute
/// at its own time, before the right edge.
#[test]
fn a_live_debrief_places_the_newest_event_before_its_right_edge() {
    let s = fixture("since-you-left");
    let d = debrief(&s);
    let newest = d.lanes.iter().flat_map(|l| &l.marks).map(|m| m.0).max();
    let newest = newest.expect("a mark on a lane");
    let shares = |now: Timestamp| -> Vec<f64> {
        let drawn_at = DrawnAt::minute_of(now);
        let model = Model::drawn(&s, now, drawn_at, TimeZone::UTC, STALE_AFTER);
        let mut c = Canvas::new(182, 50, Theme::new(Mode::Light), Pixels::Drawn);
        screens::draw(Screen::Debrief, &model, &mut c);
        let marks = c.finish().marks.into_iter();
        marks
            .filter_map(|m| match m.graphic {
                Graphic::Lane { marks, .. } => Some(marks),
                _ => None,
            })
            .flatten()
            .map(|(at, _)| at)
            .collect()
    };
    let minute = DrawnAt::minute_of(newest);
    let first = shares(newest);
    let want = newest.duration_since(d.since).as_secs_f64()
        / minute.to.duration_since(d.since).as_secs_f64();
    let last = first.iter().copied().fold(0.0, f64::max);
    assert!(
        last < 1.0 && (last - want).abs() < 1e-9,
        "{last}, not {want}"
    );
    let end = minute.to - SignedDuration::from_nanos(1);
    assert_eq!(shares(end), first, "it moved within the minute");
}

/// The lanes' axis is marked at round times of the reader's clock, 5 h 45 m ahead here.
#[test]
fn the_debriefs_axis_is_round_in_the_readers_zone() {
    let s = fixture("since-you-left");
    let tz = TimeZone::get("Asia/Kathmandu").unwrap();
    let model = Model::new(&s, s.taken_at, tz);
    let mut c = Canvas::new(182, 50, Theme::new(Mode::Light), Pixels::TextOnly);
    screens::draw(Screen::Debrief, &model, &mut c);
    let cells = c.finish().cells;
    let row = |y| (0..182).map(|x| cells[(x, y)].symbol()).collect::<String>();
    // The one row that is all clock times.
    let clock = |w: &str| w.len() == 5 && w.as_bytes()[2] == b':';
    let axis = (0..50).map(row).find(|r| {
        let words: Vec<&str> = r.split_whitespace().collect();
        words.len() > 3 && words.iter().all(|w| clock(w))
    });
    let axis = axis.expect("the axis");
    for at in axis.split_whitespace() {
        assert!(at.ends_with(":00") || at.ends_with(":30"), "{axis}");
    }
}

#[test]
fn the_debrief_starts_at_your_read_position_and_ranks_by_meaning() {
    let s = fixture("since-you-left");
    let d = debrief(&s);
    let you = s.you.as_ref().unwrap();
    assert_eq!(Some(d.since), you.last_look());
    assert!(matches!(
        d.anchor,
        muster_ui::debrief::Anchor::LastRead { number: 1870 }
    ));
    // Needs you first, then what went wrong, then closes, then new work.
    let ranks: Vec<Rank> = d.ranked.iter().map(|c| c.rank).collect();
    let mut sorted = ranks.clone();
    sorted.sort();
    assert_eq!(ranks, sorted);
    assert_eq!(d.ranked[0].rank, Rank::NeedsYou);
    assert_eq!(
        d.ranked.iter().filter(|c| c.rank == Rank::NeedsYou).count(),
        2
    );
    // Within a rank, the newest first.
    assert_eq!(d.ranked[0].subject, "mus-61");
    // An expiry re-run by another agent is handled; one revived by its holder too.
    let expired: Vec<&str> = d
        .ranked
        .iter()
        .filter(|c| c.rank == Rank::WentWrong && c.subject != "health")
        .map(|c| c.why.as_str())
        .collect();
    assert_eq!(expired, ["handled", "handled"]);
    assert!(
        d.sentence
            .starts_with("21 closed (7 naming a PR), 2 now wait on you"),
        "{}",
        d.sentence
    );
    // The rest is folded, not listed.
    assert!(d.folded.iter().any(|(w, n)| *w == "notes" && *n > 0));
}

#[test]
fn the_board_then_is_read_from_each_tasks_first_status_change_since() {
    let d = debrief(&fixture("since-you-left"));
    let row = |name: &str| {
        let r = d.then_now.iter().find(|r| r.name == name).unwrap();
        (r.then, r.now)
    };
    // uwb-142 was claimed before your last look and blocked on you after it: a note in
    // between changes no status, so it counts as claimed then, not on you.
    assert_eq!(row("on you"), (0, 2));
    assert_eq!(row("closed").1 - row("closed").0, 24);
    // Three tasks created since weren't there then.
    let total_then: usize = d
        .then_now
        .iter()
        .filter(|r| r.name != "agents")
        .map(|r| r.then)
        .sum();
    let total_now: usize = d
        .then_now
        .iter()
        .filter(|r| r.name != "agents")
        .map(|r| r.now)
        .sum();
    assert_eq!(total_now - total_then, 3);
}

#[test]
fn a_lapsed_lease_its_holder_revived_shows_as_a_lapse_on_its_lane() {
    let d = debrief(&fixture("since-you-left"));
    let lane = d
        .lanes
        .iter()
        .find(|l| l.agent.to_string() == "mac:r4-notifier")
        .unwrap();
    assert!(lane.held.iter().any(|h| h.lapsed));
    assert!(lane.held.iter().any(|h| !h.lapsed && h.to.is_none()));
}

#[test]
fn no_history_read_says_so_rather_than_guessing() {
    let mut s = fixture("since-you-left");
    s.history = None;
    assert!(matches!(Debrief::new(&s, s.taken_at), Yours::NotRead));
    let page = text(&s, Screen::Debrief, 160, 40);
    assert!(page.contains("not available yet"), "{page}");
    s.history = Some(Answer::TooOld);
    let page = text(&s, Screen::Debrief, 160, 40);
    assert!(page.contains("this server is too old"), "{page}");
}

#[test]
fn without_a_read_position_the_debrief_reads_the_last_day_and_no_further_than_30() {
    let now: Timestamp = "2026-12-08T17:42:08Z".parse().unwrap();
    assert_eq!(
        History::since(None, now),
        "2026-12-07T17:42:08Z".parse().unwrap()
    );
    let mut you: ForYou = fixture("since-you-left").you.unwrap();
    you.last_read.as_mut().unwrap().created_at = "2026-01-01T00:00:00Z".parse().unwrap();
    assert_eq!(
        History::since(Some(&you), now),
        "2026-11-08T17:42:08Z".parse().unwrap()
    );
}

#[test]
fn each_notice_falls_in_its_rules_tier() {
    let a = attention(&fixture("since-you-left"));
    let tier_of = |n: u64| {
        a.items
            .iter()
            .find(|i| i.number.get() == n)
            .map(|i| (i.tier, i.why.clone()))
    };
    // A health fail interrupts, and counts against the hour's budget.
    assert_eq!(tier_of(2011).unwrap().0, Tier::Interrupt);
    assert_eq!(a.interrupts_hour, 1);
    // Blocked on you waits for your next look.
    assert_eq!(tier_of(2004).unwrap().0, Tier::Queue);
    // A warn that cleared itself is a record, paired with its recovery.
    assert_eq!(
        tier_of(1878).unwrap(),
        (Tier::Record, "cleared itself at #1885".to_owned())
    );
    assert_eq!(
        tier_of(1885).unwrap(),
        (Tier::Record, "paired with #1878".to_owned())
    );
    // A first expiry is the orchestrator's: ambient.
    assert_eq!(tier_of(1871).unwrap().0, Tier::Ambient);
}

#[test]
fn a_flood_is_one_item_and_a_chattering_check_is_held_as_one() {
    let a = attention(&fixture("since-you-left"));
    assert_eq!(a.unread, 21);
    assert_eq!(a.items.len(), 8);
    let group = a.items.iter().find(|i| i.kind == "group").unwrap();
    assert!(group.summary.starts_with("12 notices"), "{}", group.summary);
    assert_eq!(a.floods.len(), 1);
    let chatter = a.items.iter().find(|i| i.kind == "chatter").unwrap();
    assert!(
        chatter.summary.contains("warn→ok→warn"),
        "{}",
        chatter.summary
    );
    assert_eq!(a.chatter, [("notifier cursor".to_owned(), 3)]);
    // Newest first.
    assert!(a.items.windows(2).all(|w| w[0].number > w[1].number));
}

#[test]
fn the_inbox_text_twin_says_what_reached_you_and_why() {
    let s = fixture("since-you-left");
    let page = text(&s, Screen::InboxText, 60, 80);
    for want in [
        "YOUR INBOX",
        "21 unread as 8 items",
        "read to #1870",
        "FUNNEL",
        "RULES",
        "EVERY INBOX",
    ] {
        assert!(page.contains(want), "{want} in\n{page}");
    }
    // The inbox reads nothing as read: the read position is shown as it was.
    assert!(!page.contains("read to #2011"));
}

/// A check at fail is an alarm in the debrief as in the inbox: a red ●, never the
/// ochre ▲ of a warning (DESIGN.md, P3: red for alarm, ochre for warn).
#[test]
fn a_health_fail_ranks_as_an_alarm_not_a_warning() {
    use muster_ui::theme::Ink;

    let s = fixture("since-you-left");
    let model = Model::new(&s, s.taken_at, TimeZone::UTC);
    let theme = Theme::new(Mode::Light);
    for (screen, cols) in [(Screen::Debrief, 171), (Screen::DebriefText, 54)] {
        let mut canvas = Canvas::new(cols, 57, theme, Pixels::TextOnly);
        screens::draw(screen, &model, &mut canvas);
        let frame = canvas.finish();
        let area = frame.cells.area;
        let mark = |needle: &str| {
            // The mark is the first cell of the line that says it, or of the line above
            // in the narrow form, where what happened is on its own line.
            let line = |row: u16| -> String {
                (0..area.width)
                    .map(|col| frame.cells[(col, row)].symbol())
                    .collect()
            };
            let row = (0..area.height)
                .find(|&r| line(r).contains(needle))
                .unwrap_or_else(|| panic!("{needle:?} on {screen:?}"));
            let row = if line(row).contains("health") {
                row
            } else {
                row - 1
            };
            let col = (0..area.width)
                .find(|&c| frame.cells[(c, row)].symbol() != " ")
                .expect("a mark");
            let cell = &frame.cells[(col, row)];
            (cell.symbol().to_owned(), cell.fg)
        };
        assert_eq!(
            mark("push failures fail"),
            ("●".to_owned(), theme.cell(Ink::Alarm)),
            "{screen:?}"
        );
        // A warning still not ok stays ochre.
        assert_eq!(
            mark("notifier cursor warn: cursor 48 s behind"),
            ("▲".to_owned(), theme.cell(Ink::Warn)),
            "{screen:?}"
        );
    }
}

/// Chatter is 3 level changes within 10 minutes, wherever they fall: a later change of the
/// same check, an hour after, doesn't free the three that chattered, and is its own item.
/// Two changes 10 minutes apart and a third 10 minutes after that are not chatter.
#[test]
fn chatter_is_three_changes_within_any_10_minutes() {
    let with = |extra: &[(u64, &str, &str, &str)]| {
        let mut s = fixture("since-you-left");
        let notices = &mut s.you.as_mut().unwrap().inbox;
        let Answer::Answered(page) = notices else {
            panic!("an inbox")
        };
        for (number, at, level, was) in extra {
            page.notices.push(
                serde_json::from_value(serde_json::json!({
                    "agent": "mac:human", "number": number, "kind": "health",
                    "created_at": at,
                    "summary": format!("health notifier_cursor: {level} (was {was})"),
                    "health": {"check": "notifier_cursor", "level": level, "was": was,
                               "detail": "cursor 48 s behind"},
                }))
                .unwrap(),
            );
        }
        attention(&s)
    };
    let a = with(&[(2012, "2026-12-08T17:41:08Z", "ok", "warn")]);
    assert_eq!(a.chatter, [("notifier cursor".to_owned(), 3)]);
    let held = a.items.iter().find(|i| i.kind == "chatter").unwrap();
    let run: Vec<u64> = held.notices.iter().map(|n| n.get()).collect();
    assert_eq!(run, [1976, 1983, 1990], "the three that chattered");
    let later = a.items.iter().find(|i| i.number.get() == 2012).unwrap();
    assert_eq!(later.kind, "health", "the later change is its own item");
    // Spread out, the same check doesn't chatter: no 10 minutes hold three changes.
    let mut s = fixture("since-you-left");
    let Answer::Answered(page) = &mut s.you.as_mut().unwrap().inbox else {
        panic!("an inbox")
    };
    for n in &mut page.notices {
        if n.number.get() == 1990 {
            n.created_at = "2026-12-08T16:30:08Z".parse().unwrap();
        }
    }
    page.notices.sort_by_key(|n| n.created_at);
    assert_eq!(attention(&s).chatter, []);
}

/// However a flood's notices, a chattering check's and others fall among each other, reading
/// up to an item reads some of it and every notice of the items below it, and none of an
/// item above it; up to the first item it reads them all.
#[test]
fn reading_up_to_an_item_reads_nothing_of_one_above_it() {
    let mut folded_apart = 0;
    for seed in 0..400_u64 {
        let mut s = fixture("since-you-left");
        let Answer::Answered(page) = &mut s.you.as_mut().unwrap().inbox else {
            panic!("an inbox")
        };
        // The same notices in another order, 25 seconds apart.
        let mut left: Vec<_> = std::mem::take(&mut page.notices);
        let slots: Vec<_> = left.iter().map(|n| n.number).collect();
        let mut draw = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        for (number, i) in slots.into_iter().zip(0_i64..) {
            draw ^= draw << 13;
            draw ^= draw >> 7;
            draw ^= draw << 17;
            let at = usize::try_from(draw % u64::try_from(left.len()).unwrap()).unwrap();
            let mut n = left.swap_remove(at);
            n.number = number;
            n.created_at = "2026-12-08T15:00:00Z".parse::<Timestamp>().unwrap()
                + SignedDuration::from_secs(25 * i);
            page.notices.push(n);
        }
        let all: Vec<_> = page.notices.iter().map(|n| n.number).collect();
        let a = attention(&s);
        for items in [&a.items, &a.unfolded] {
            let mut held: Vec<_> = items.iter().flat_map(|i| i.notices.clone()).collect();
            held.sort_unstable();
            assert_eq!(held, all, "{seed}: each notice is in one item");
            assert_eq!(items[0].through, *all.last().unwrap(), "{seed}");
            for (at, item) in items.iter().enumerate() {
                assert_eq!(item.number, item.notices[0], "{seed}");
                assert!(
                    item.through >= item.number,
                    "{seed}: it reads none of its own"
                );
                let above = items[..at].iter().flat_map(|i| &i.notices);
                assert!(above.clone().all(|n| *n > item.through), "{seed}: {item:?}");
                // And as far as that allows.
                let next = above.min();
                let unread = all.iter().find(|n| **n > item.through);
                assert_eq!(unread, next, "{seed}: {item:?}");
                folded_apart += usize::from(item.notices.iter().any(|n| *n > item.through));
            }
        }
    }
    assert!(folded_apart > 100, "{folded_apart}: too few to tell");
}

/// A flood is more than 10 within 10 minutes: 11 are one group, 10 are each their own.
#[test]
fn a_flood_is_more_than_ten_not_ten() {
    let keeping = |ready: usize| {
        let mut s = fixture("since-you-left");
        let Answer::Answered(page) = &mut s.you.as_mut().unwrap().inbox else {
            panic!("an inbox")
        };
        let mut seen = 0;
        page.notices.retain(|n| {
            if n.kind != muster_core::NoticeKind::Ready {
                return true;
            }
            seen += 1;
            seen <= ready
        });
        attention(&s)
    };
    let eleven = keeping(11);
    assert_eq!(eleven.floods.len(), 1);
    assert_eq!(eleven.floods[0].1, 11);
    let ten = keeping(10);
    assert!(ten.floods.is_empty(), "{:?}", ten.floods);
    assert_eq!(ten.items.iter().filter(|i| i.kind == "ready").count(), 10);
}

/// A first expiry is ambient, the orchestrator re-runs it; the same task's second within
/// 6 hours is queued for you; another task's, or one over 6 hours later, is not.
#[test]
fn an_expiry_is_queued_only_the_second_time_within_six_hours() {
    let with = |task: &str, at: &str| {
        let mut s = fixture("since-you-left");
        let Answer::Answered(page) = &mut s.you.as_mut().unwrap().inbox else {
            panic!("an inbox")
        };
        page.notices.push(
            serde_json::from_value(serde_json::json!({
                "agent": "mac:human", "number": 2012, "kind": "expired",
                "created_at": at, "summary": format!("{task}: the lease expired"),
                "task": task,
            }))
            .unwrap(),
        );
        let a = attention(&s);
        let first = a
            .items
            .iter()
            .find(|i| i.number.get() == 1871)
            .unwrap()
            .tier;
        let second = a
            .items
            .iter()
            .find(|i| i.number.get() == 2012)
            .unwrap()
            .tier;
        (first, second)
    };
    // gfs-208 expired at 14:20.
    assert_eq!(
        with("gfs-208", "2026-12-08T17:41:08Z"),
        (Tier::Ambient, Tier::Queue)
    );
    assert_eq!(
        with("mus-88", "2026-12-08T17:41:08Z"),
        (Tier::Ambient, Tier::Ambient)
    );
    // Over 6 hours after the first (the taken-at is moved on with it).
    let mut late = fixture("since-you-left");
    late.taken_at = "2026-12-08T20:30:08Z".parse().unwrap();
    let Answer::Answered(page) = &mut late.you.as_mut().unwrap().inbox else {
        panic!("an inbox")
    };
    page.notices.push(
        serde_json::from_value(serde_json::json!({
            "agent": "mac:human", "number": 2012, "kind": "expired",
            "created_at": "2026-12-08T20:21:08Z", "summary": "gfs-208: the lease expired",
            "task": "gfs-208",
        }))
        .unwrap(),
    );
    let a = attention(&late);
    let again = a.items.iter().find(|i| i.number.get() == 2012).unwrap();
    assert_eq!(again.tier, Tier::Ambient);
}

/// The window is `EXPIRED_AGAIN` itself, to the second: the table's figure and the live
/// rule are one constant.
#[test]
fn an_expiry_is_queued_up_to_the_windows_last_second() {
    use muster_ui::attention::EXPIRED_AGAIN;
    use muster_ui::words::span;

    let after = |extra: i64| {
        let mut s = fixture("since-you-left");
        let Answer::Answered(page) = &mut s.you.as_mut().unwrap().inbox else {
            panic!("an inbox")
        };
        let first = page
            .notices
            .iter()
            .find(|n| n.number.get() == 1871)
            .unwrap();
        let at = first.created_at + EXPIRED_AGAIN + jiff::SignedDuration::from_secs(extra);
        page.notices.push(
            serde_json::from_value(serde_json::json!({
                "agent": "mac:human", "number": 2012, "kind": "expired",
                "created_at": at.to_string(), "summary": "gfs-208: the lease expired",
                "task": "gfs-208",
            }))
            .unwrap(),
        );
        s.taken_at = at + jiff::SignedDuration::from_secs(60);
        let a = attention(&s);
        let it = a
            .items
            .iter()
            .find(|i| i.number.get() == 2012)
            .unwrap()
            .clone();
        (it.tier, it.why)
    };
    assert_eq!(
        after(0),
        (
            Tier::Queue,
            format!("expired twice in {}", span(EXPIRED_AGAIN))
        )
    );
    assert_eq!(after(1).0, Tier::Ambient);
}
