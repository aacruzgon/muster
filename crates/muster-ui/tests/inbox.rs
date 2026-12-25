//! The inbox tab (wireframe 07) on short and narrow panes: your notices come before the
//! rules table, what is cut says so, and the silent orchestrator's rule is the live one.

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use muster_ui::attention::{Attention, EXPIRED_AGAIN};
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

/// The `N` of the inbox's `↓ +N more · j`, 0 without one.
fn more(lines: &[String]) -> usize {
    lines
        .iter()
        .find_map(|l| {
            let left = l.split('│').next()?.trim();
            let count = left.strip_prefix("↓ +")?.strip_suffix(" more · j")?;
            count.parse().ok()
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
        assert!(
            row.contains(&muster_ui::words::span(EXPIRED_AGAIN)),
            "{cols}: {row}"
        );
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

/// The narrow form's rules are all there, or how many aren't is said, or that none is.
#[test]
fn the_narrow_form_says_which_rules_it_cut() {
    let s = since_you_left();
    let built = muster_ui::attention::rules(muster_ui::model::STALE_AFTER)
        .into_iter()
        .filter(|r| !r.later)
        .count();
    let (mut cut_some, mut cut_all) = (0, 0);
    for cols in [54, 80, 99] {
        for rows in 8..=70 {
            let page = lines(&frame(&s, (cols, rows)));
            let text = page.join("\n");
            let tiers = ["INTERRUPT", "QUEUE", "SCREEN", "RECORD"];
            let shown = page
                .iter()
                .filter(|l| tiers.iter().any(|t| l.ends_with(t)))
                .count();
            let cut = page.iter().find_map(|l| {
                let rest = l.trim().strip_prefix('+')?;
                let (n, after) = rest.split_once(' ')?;
                after.starts_with("rule").then(|| n.parse::<usize>())?.ok()
            });
            if text.contains("not drawn: ") && text.contains("the rules") {
                assert_eq!(shown, 0, "{cols}x{rows}:\n{text}");
                cut_all += 1;
            } else {
                assert_eq!(shown + cut.unwrap_or(0), built, "{cols}x{rows}:\n{text}");
                cut_some += usize::from(cut.is_some());
            }
        }
    }
    assert!(cut_some > 0 && cut_all > 0, "{cut_some} {cut_all}");
}

fn read_all(s: &mut Snapshot) {
    let you = s.you.as_mut().expect("read as you");
    you.read_to(muster_core::NoticeNumber::new(2011));
}

/// An empty inbox takes the two rows it draws: the rest go to the rules above it.
#[test]
fn an_empty_inbox_keeps_no_rows_from_the_rules() {
    let mut s = since_you_left();
    read_all(&mut s);
    for rows in 24..=57 {
        let page = lines(&frame(&s, (130, rows)));
        let text = page.join("\n");
        let at = page
            .iter()
            .position(|l| l.contains("nothing unread:"))
            .unwrap_or_else(|| panic!("{rows}:\n{text}"));
        // Fewer than five rows are no table: they stay empty.
        let cut = page
            .iter()
            .any(|l| l.contains("a taller pane") && !l.contains("RULES not drawn"));
        let under = page.len() - 2 - at;
        assert!(!cut || under <= 1, "{rows}: {under} rows left\n{text}");
        assert!(!text.contains("all read"), "nothing to mark:\n{text}");
    }
}

/// Each of the inbox's own keys has its click on a small pane too, in the wide form and the
/// narrow one, and `e` as long as a flood is folded or was unfolded.
#[test]
fn every_key_of_the_inbox_is_a_click_away_on_a_small_pane() {
    use muster_ui::canvas::Target;
    use muster_ui::screens::inbox::{Options, draw_with};
    let s = since_you_left();
    let model = Model::new(&s, s.taken_at, TimeZone::UTC);
    for screen in [Screen::Inbox, Screen::InboxText] {
        for cols in (20..=60).chain([80, 99, 100, 130, 171]) {
            for rows in 5..=16 {
                for expand in [false, true] {
                    let mut canvas =
                        Canvas::new(cols, rows, Theme::new(Mode::Light), Pixels::TextOnly);
                    let mut options = Options {
                        expand,
                        ..Options::default()
                    };
                    draw_with(&model, &mut canvas, screen, &mut options);
                    let f = canvas.finish();
                    let page = lines(&f).join("\n");
                    for key in ['↵', 'n', 'm', 'M', 'e', 'q'] {
                        // Where it is drawn, not only that some region says so.
                        let cells = f.cells.area.positions().filter(|at| {
                            f.cells[*at].symbol() == key.to_string()
                                && f.target_at(at.x, at.y).map(|(_, t)| t)
                                    == Some(&Target::Key(key))
                        });
                        assert!(
                            cells.count() > 0,
                            "{screen:?} {cols}x{rows}, {expand}: no click for {key}\n{page}"
                        );
                    }
                }
            }
        }
    }
}

/// Whatever the pane, the question before all are marked read is whole and both its answers
/// are there and answer a click, and nothing but them and the scrolling does; a pane with no
/// room for it isn't asked.
#[test]
fn the_question_and_both_answers_are_whole_on_any_pane() {
    use muster_ui::canvas::Target;
    use muster_ui::screens::inbox::{Options, draw_with};
    let s = since_you_left();
    let model = Model::new(&s, s.taken_at, TimeZone::UTC);
    for cols in 8..=200 {
        for rows in [2, 3, 4, 10, 12, 13, 24, 57] {
            let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Light), Pixels::TextOnly);
            let mut options = Options {
                asks: Some(muster_core::NoticeNumber::new(2011)),
                ..Options::default()
            };
            let drawn = draw_with(&model, &mut canvas, Screen::Inbox, &mut options);
            let f = canvas.finish();
            let page = lines(&f);
            let case = format!("{cols}x{rows}:\n{}", page.join("\n"));
            if options.asks.is_none() {
                assert!(cols < 12 || (cols < 24 && rows <= 3), "not asked: {case}");
                continue;
            }
            let last = usize::from(rows) - 1;
            let from = last - usize::from(drawn.question);
            let foot = page[from..].join(" ");
            let words = foot.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(words.starts_with("Mark 21 notices read? y "), "{case}");
            assert!(cols < 40 || drawn.question == 0, "{case}");
            for key in ['y', 'n'] {
                let hit = (0..cols).find(|x| {
                    f.cells[(*x, rows - 1)].symbol() == key.to_string()
                        && f.target_at(*x, rows - 1).map(|(_, t)| t) == Some(&Target::Key(key))
                });
                assert!(hit.is_some(), "no {key}: {case}");
            }
            for (area, target) in &f.hot {
                let answer = area.y == rows - 1;
                assert!(answer || matches!(target, Target::Wheel(_)), "{case}");
            }
        }
    }
}

/// Each notice drawn opens on a click anywhere on its row, but on the mark at its end,
/// which reads through it; the heading's mark is `M`, which asks first.
#[test]
fn a_row_opens_and_its_mark_reads_on_a_click() {
    use muster_ui::canvas::Target;
    let s = since_you_left();
    for size in [(54, 57), (100, 57), (171, 57)] {
        let f = frame(&s, size);
        let model = Model::new(&s, s.taken_at, TimeZone::UTC);
        let Yours::Known(a) = Attention::new(&model) else {
            panic!("your inbox was read");
        };
        let mut opened = 0;
        for (area, target) in &f.hot {
            let Target::Notice(number) = target else {
                continue;
            };
            opened += 1;
            let at = |x: u16, y: u16| f.target_at(x, y).map(|(_, t)| t.clone());
            let end = area.right() - 1;
            assert_eq!(f.cells[(end, area.y)].symbol(), "✓", "{size:?}");
            let item = a.items.iter().find(|i| i.number == *number).unwrap();
            assert_eq!(at(end, area.y), Some(Target::ReadThrough(item.through)));
            assert_eq!(at(area.x, area.y), Some(target.clone()));
            assert_eq!(at(area.x + 20, area.bottom() - 1), Some(target.clone()));
        }
        assert_eq!(opened, items(&s), "{size:?}");
        if size.0 >= 100 {
            let page = lines(&f);
            let y = page.iter().position(|l| l.contains("YOUR INBOX")).unwrap();
            let all = &f.hot.iter().find(|(a, _)| usize::from(a.y) == y).unwrap().1;
            assert_eq!(*all, Target::Key('M'));
        }
    }
}

/// `musterd` says it counted the inboxes and none has an unread notice; without a series it
/// couldn't, or is too old to say so.
#[test]
fn no_unread_notice_anywhere_is_not_the_same_as_not_knowing() {
    let mut s = since_you_left();
    read_all(&mut s);
    let shown = |s: &Snapshot| lines(&frame(s, (171, 57))).join("\n");
    s.metrics = Some(
        "muster_inbox_unread{agent=\"other\"} 0\nmuster_inbox_unread_other_inboxes 0\n".to_owned(),
    );
    let page = shown(&s);
    assert!(page.contains("0 unread: every inbox is read"), "{page}");
    assert!(!page.contains("not available: /metrics"), "{page}");
    s.metrics = Some("muster_notices_total{kind=\"ready\"} 3\n".to_owned());
    let page = shown(&s);
    assert!(page.contains("not available: /metrics"), "{page}");
    assert!(!page.contains("0 unread: every"), "{page}");
}

/// Yours is counted from the inbox just read, not from the server's last count, which can be
/// a minute old: it follows what you mark read.
#[test]
fn your_own_count_is_the_inboxs_not_the_metrics() {
    let mut s = since_you_left();
    let yours = |s: &Snapshot| {
        lines(&frame(s, (171, 57)))
            .iter()
            .find(|l| l.contains("mac:human"))
            .map(|l| l.split_whitespace().last().unwrap().to_owned())
    };
    assert_eq!(yours(&s).as_deref(), Some("21"));
    let you = s.you.as_mut().unwrap();
    assert_eq!(you.read_to(muster_core::NoticeNumber::new(1871)), 1);
    assert_eq!(yours(&s).as_deref(), Some("20"));
    // Read as of before the server counted: a notice it doesn't know of yet.
    s.metrics = Some(
        "muster_inbox_unread{agent=\"other\"} 0\nmuster_inbox_unread_other_inboxes 0\n".to_owned(),
    );
    assert_eq!(yours(&s).as_deref(), Some("20"));
}
