//! The overview with several orchestrators (docs/ui/DESIGN.md, section 12): whom the
//! attention line names, a band, a `1st` row and a narrow line per current
//! orchestrator, the receipt's check per project, and the two interrupts.

use jiff::tz::TimeZone;
use muster_ui::attention::Attention;
use muster_ui::canvas::{Canvas, Frame, Pixels, Target};
use muster_ui::model::{Model, Yours};
use muster_ui::screens::{Screen, draw};
use muster_ui::snapshot::Snapshot;
use muster_ui::theme::{Ink, Mode, Theme};
use serde_json::{Value, json};

mod worlds;

use worlds::{agent, ago, claim, four, none, one, two, watch, world};

/// The wide form in three columns, in two, and the narrow one.
const SIZES: [(u16, u16); 4] = [(171, 57), (130, 57), (100, 57), (54, 90)];

fn frame(s: &Snapshot, screen: Screen, (cols, rows): (u16, u16), mode: Mode) -> Frame {
    let model = Model::new(s, s.taken_at, TimeZone::UTC);
    let mut canvas = Canvas::new(cols, rows, Theme::new(mode), Pixels::TextOnly);
    draw(screen, &model, &mut canvas);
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

fn page(s: &Snapshot, size: (u16, u16)) -> String {
    lines(&frame(s, Screen::Overview, size, Mode::Light)).join("\n")
}

/// The second row: the attention line.
fn attention(s: &Snapshot, screen: Screen, cols: u16) -> String {
    lines(&frame(s, screen, (cols, 57), Mode::Light))[1].clone()
}

/// Asserts each of `said` is on the page, and each of `unsaid` isn't.
fn says(page: &str, said: &[&str], unsaid: &[&str]) {
    for s in said {
        assert!(page.contains(s), "no {s:?} in\n{page}");
    }
    for s in unsaid {
        assert!(!page.contains(s), "{s:?} in\n{page}");
    }
}

/// `page`'s words with runs of spaces closed: the columns are checked elsewhere.
fn words(page: &str) -> String {
    page.lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The other sessions of the world, which only the Agents tab lists.
const OTHERS: [&str; 3] = ["night-run", "alancruz-7f", "alancruz-ad"];

fn not_blocked(v: &mut Value) {
    let t = worlds::task(v, "ops-15");
    t["status"] = json!("closed");
    t["outcome"] = json!("done");
    t["blocked"] = Value::Null;
}

#[test]
fn two_orchestrators_have_a_band_a_first_row_and_the_count() {
    let s = two(|_| {});
    let wide = page(&s, (171, 57));
    let second = wide.lines().nth(1).unwrap();
    assert!(
        second.contains("1st responder build-box:orchestrator for ops   +1"),
        "{second}"
    );
    says(
        &words(&wide),
        &[
            "◑ mac:orchestrator 1st · app active 1m ago",
            "◑ build-box:orchestrator 1st · ops · web active 3m ago",
            "1st app mac:orchestrator 1m",
            "ops web build-box:orchestrator 3m",
            "each active project has one",
            "idle workers 2",
        ],
        &["◑ first responder"],
    );
    says(&wide, &[], &OTHERS);
    // In two columns too.
    for cols in [130, 100] {
        let p = words(&page(&s, (cols, 57)));
        says(
            &p,
            &[
                "mac:orchestrator 1st · app",
                "build-box:orchestrator 1st · ops · web",
            ],
            &OTHERS,
        );
    }
}

#[test]
fn the_narrow_form_has_a_line_per_current_orchestrator() {
    let s = two(|_| {});
    for screen in [Screen::Overview, Screen::Narrow] {
        let p = lines(&frame(&s, screen, (54, 90), Mode::Light)).join("\n");
        says(
            &p,
            &[
                "orchestrator orchestrator mac app · 1m",
                "orchestrator orchestrator build-box ops web · 3m",
            ],
            &["first responder"],
        );
        says(&p, &[], &OTHERS);
    }
    // At the narrowest the age stays with a whole name, and the rest is cut.
    let p = page(&s, (36, 90));
    says(&p, &["orchestrator orchestrator ma… · 1m"], &[]);
}

/// The one world as a server without `watching` answers, which draws today's.
fn as_today(v: &mut Value) {
    for a in v["agents"]["answered"]["agents"].as_array_mut().unwrap() {
        let a = a.as_object_mut().unwrap();
        a.remove("watching");
        a.remove("watching_every_project");
    }
}

/// An agent with no subscription, seen later: today's first responder.
fn later_seen(v: &mut Value) {
    let mut a = agent(v, "mac:scratch-1").clone();
    a["agent"] = json!("mac:zed");
    a["name"] = json!("zed");
    a["last_seen"] = ago(0);
    v["agents"]["answered"]["agents"]
        .as_array_mut()
        .unwrap()
        .push(a);
}

#[test]
fn one_orchestrator_is_drawn_as_today_where_today_names_it() {
    for change in [|_: &mut Value| {}, not_blocked] {
        let new = one(change);
        let old = one(|v| {
            change(v);
            as_today(v);
        });
        for size in SIZES {
            assert_eq!(page(&new, size), page(&old, size), "{size:?}");
        }
    }
}

#[test]
fn one_orchestrator_is_named_wherever_a_first_responder_is() {
    let s = one(|v| {
        not_blocked(v);
        later_seen(v);
    });
    let line = attention(&s, Screen::Overview, 171);
    assert!(
        line.ends_with("1st responder mac:orchestrator · 1m"),
        "{line}"
    );
    for cols in [171, 130, 100] {
        let p = words(&page(&s, (cols, 57)));
        says(
            &p,
            &[
                // The band, and WATCHING FOR YOU's row.
                "◑ first responder mac:orchestrator",
                "1st mac:orchestrator",
                // The receipt's line stays today's: it is the silence rule's check.
                "✓ first responder active · mac:zed",
            ],
            &["first responder mac:zed", "1st mac:zed"],
        );
    }
    says(
        &page(&s, (54, 90)),
        &["first responder mac:orchestrator · 1m"],
        &["mac:zed"],
    );
}

/// `mac:orchestrator` watches `app` alone, and no other session watches anything, so
/// the workers in `ops` and `web` have nobody.
fn only_app(v: &mut Value) {
    watch(v, "mac:orchestrator", &["app"]);
    for other in OTHERS {
        let id = match other {
            "night-run" => "build-box:night-run".to_owned(),
            other => format!("mac:{other}"),
        };
        watch(v, &id, &[]);
    }
}

#[test]
fn one_orchestrator_is_warned_of_a_busy_project_it_doesnt_watch() {
    let s = one(|v| {
        not_blocked(v);
        only_app(v);
    });
    for cols in [171, 130, 100] {
        says(
            &page(&s, (cols, 57)),
            &[
                "✓ first responder active · mac:orch",
                "▲ ops: no first responder",
                "▲ web: no first responder",
            ],
            &["▲ app", "uwb: no first responder"],
        );
    }
    // Quiet, its one line says so: no project repeats it.
    let quiet = one(|v| {
        not_blocked(v);
        agent(v, "mac:orchestrator")["last_seen"] = ago(12);
        agent(v, "build-box:orchestrator")["last_seen"] = ago(13);
    });
    says(
        &page(&quiet, (171, 57)),
        &["▲ first responder quiet 12m · mac:orchestrator"],
        &["▲ app", "▲ ops", "▲ web"],
    );
}

#[test]
fn a_quiet_single_orchestrator_is_gray_with_its_age() {
    for mode in [Mode::Light, Mode::Dark] {
        let s = one(|v| agent(v, "mac:orchestrator")["last_seen"] = ago(12));
        let f = frame(&s, Screen::Overview, (171, 57), mode);
        let line = lines(&f)[1].clone();
        assert!(
            line.ends_with("1st responder mac:orchestrator · quiet 12m"),
            "{line}"
        );
        assert_eq!(
            ink(&f, 1, "mac:orchestrator"),
            Theme::new(mode).cell(Ink::Fg2)
        );
    }
}

/// The ink of the first cell of `text` on row `y`.
fn ink(f: &Frame, y: u16, text: &str) -> ratatui_core::style::Color {
    let line = lines(f)[usize::from(y)].clone();
    let at = line.find(text).unwrap_or_else(|| panic!("{text}: {line}"));
    let x = u16::try_from(line[..at].chars().count()).unwrap();
    f.cells[(x, y)].fg
}

#[test]
fn a_live_band_is_teal_and_a_quiet_one_gray_in_both_themes() {
    // Quiet, and still current: a worker holds a claim in ops.
    let s = two(|v| agent(v, "build-box:orchestrator")["last_seen"] = ago(12));
    for mode in [Mode::Light, Mode::Dark] {
        let f = frame(&s, Screen::Overview, (171, 57), mode);
        let theme = Theme::new(mode);
        let row = |text: &str| {
            let y = lines(&f).iter().position(|l| l.contains(text)).unwrap();
            u16::try_from(y).unwrap()
        };
        let live = row("◑ mac:orchestrator  1st");
        assert_eq!(ink(&f, live, "mac:orchestrator"), theme.cell(Ink::Agent));
        let quiet = row("◑ build-box:orchestrator  1st");
        assert_eq!(
            ink(&f, quiet, "build-box:orchestrator"),
            theme.cell(Ink::Fg2)
        );
        assert_eq!(ink(&f, quiet, "quiet 12m"), theme.cell(Ink::Fg2));
    }
}

#[test]
fn with_none_current_the_line_says_so_and_the_receipt_warns() {
    let s = none(not_blocked);
    for cols in [171, 130, 100] {
        let line = attention(&s, Screen::Overview, cols);
        assert!(line.contains("none current"), "{line}");
    }
    let p = page(&s, (171, 57));
    says(
        &p,
        &[
            // The bands, WATCHING and the narrow line are today's.
            "◑ first responder  mac:orchestrator",
            "▲ app: no first responder",
            "▲ ops: no first responder",
            "▲ web: no first responder",
        ],
        &["paused:", "uwb: no first responder"],
    );
    says(
        &page(&s, (54, 90)),
        &["first responder mac:orchestrator · 1m"],
        &[],
    );
}

#[test]
fn four_orchestrators_have_three_bands_and_a_count_of_the_rest() {
    let s = four(|_| {});
    for size in [(171, 57), (130, 57), (100, 57)] {
        let p = words(&page(&s, size));
        says(
            &p,
            &[
                "◑ mac:orchestrator 1st · app",
                "◑ build-box:orchestrator 1st · ops · web",
                "◑ mac:orch-3 2nd · app",
                "+1 more → 3 Agents",
            ],
            &["◑ build-box:orch-4"],
        );
        assert!(
            attention(&s, Screen::Overview, size.0).contains("+3"),
            "{p}"
        );
    }
    // WATCHING FOR YOU and the narrow form list all four.
    says(
        &words(&page(&s, (171, 57))),
        &[
            "app mac:orchestrator 1m",
            "ops web build-box:orchestrator 3m",
            "app 2nd mac:orch-3 2m",
            "ops 2nd build-box:orch-4 4m",
        ],
        &[],
    );
    says(
        &page(&s, (54, 90)),
        &[
            "orchestrator orchestrator mac app · 1m",
            "orchestrator orchestrator build-box ops web · 3m",
            "orchestrator orch-3 mac app 2nd · 2m",
            "orchestrator orch-4 build-box ops 2nd · 4m",
        ],
        &[],
    );
    // The count of the rest opens the Agents tab.
    let f = frame(&s, Screen::Overview, (171, 57), Mode::Light);
    let (y, line) = lines(&f)
        .into_iter()
        .enumerate()
        .find(|(_, l)| l.contains("+1 more → 3 Agents"))
        .unwrap();
    let x = line[..line.find("+1 more").unwrap()].chars().count();
    let (x, y) = (u16::try_from(x).unwrap(), u16::try_from(y).unwrap());
    let hit = f.target_at(x, y).map(|(_, target)| target.clone());
    assert_eq!(hit, Some(Target::Key('3')));
}

#[test]
fn the_receipt_checks_each_project_with_active_work() {
    let s = two(not_blocked);
    let p = page(&s, (171, 57));
    says(
        &p,
        &[
            "✓ first responders active · app, ops, web",
            "paused: uwb · 2 ready · 1st quiet since Dec 9",
        ],
        &["first responder active ·", "▲ ops", "▲ app", "▲ web"],
    );
    for cols in [130, 100] {
        says(
            &page(&s, (cols, 57)),
            &["paused: uwb · 2 ready · quiet since Dec 9"],
            &[],
        );
    }
    // Web goes to the other orchestrator that watches it, which is live; ops has none.
    let quiet = two(|v| {
        not_blocked(v);
        agent(v, "build-box:orchestrator")["last_seen"] = ago(12);
    });
    says(
        &page(&quiet, (171, 57)),
        &[
            "✓ first responders active · app, web  ",
            "▲ ops: first responder quiet 12m, 3 claims",
        ],
        &["each active project has one", "▲ web", "▲ app"],
    );
    let unwatched = two(|v| {
        not_blocked(v);
        watch(v, "mac:orchestrator", &["app"]);
        watch(v, "build-box:orchestrator", &["ops"]);
    });
    says(
        &page(&unwatched, (171, 57)),
        &[
            "✓ first responders active · app, ops",
            "▲ web: no first responder",
        ],
        &["web: no first responder, "],
    );
}

#[test]
fn a_person_and_an_orchestrator_holding_a_claim_are_not_active_work() {
    let s = two(|v| {
        not_blocked(v);
        claim(v, "uwb-60", "mac:human");
        claim(v, "uwb-61", "mac:orchestrator");
    });
    says(
        &page(&s, (171, 57)),
        &["first responders active · app, ops, web", "paused: uwb"],
        &["uwb: first responder", "uwb: no first responder"],
    );
    assert_eq!(interrupts(&s).1, Vec::<String>::new());
}

/// The global interrupt and the per-project ones.
fn interrupts(s: &Snapshot) -> (Option<String>, Vec<String>) {
    let model = Model::new(s, s.taken_at, TimeZone::UTC);
    match Attention::new(&model) {
        Yours::Known(a) => (a.silent, a.quiet_projects),
        other => panic!("{other:?}"),
    }
}

/// Today's rule, worked out apart from the screens: of the unlaunched agents that
/// aren't a person, a view or a reporter, the one seen last hasn't been seen for 10
/// minutes while something waits.
fn today(s: &Snapshot) -> bool {
    let v = serde_json::to_value(s).unwrap();
    let seen = v["agents"]["answered"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["launcher"].is_null() && a["kind"] != "human")
        .filter(|a| !["human", "muster-ui", "muster-host"].contains(&a["name"].as_str().unwrap()))
        .map(|a| {
            a["last_seen"]
                .as_str()
                .unwrap()
                .parse::<jiff::Timestamp>()
                .unwrap()
        })
        .max();
    let waiting = !v["ready"].as_array().unwrap().is_empty()
        || v["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["status"] == "blocked" && t["blocked"]["on"] == "person");
    waiting && seen.is_some_and(|at| s.taken_at.duration_since(at).as_secs() > 600)
}

#[test]
fn the_global_interrupt_is_todays_in_every_state() {
    let mut fired = (0, 0);
    for bits in 0..64_u8 {
        let is = |bit: u8| bits & (1 << bit) != 0;
        let s = two(|v| {
            agent(v, "mac:orchestrator")["last_seen"] = ago(if is(0) { 12 } else { 1 });
            agent(v, "build-box:orchestrator")["last_seen"] = ago(if is(1) { 12 } else { 3 });
            // A live session that hasn't subscribed.
            agent(v, "mac:scratch-1")["last_seen"] = ago(if is(2) { 1 } else { 22 });
            if is(3) {
                not_blocked(v);
                v["ready"] = json!([]);
            }
            if is(4) {
                watch(v, "build-box:orchestrator", &[]);
            }
            if is(5) {
                v["agents"]["answered"]["agents"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|a| a["agent"] != "mac:orchestrator");
            }
        });
        let (silent, quiet) = interrupts(&s);
        assert_eq!(silent.is_some(), today(&s), "{bits:06b}: {silent:?}");
        // Never both: one needs nobody live, the other a live orchestrator.
        assert!(silent.is_none() || quiet.is_empty(), "{bits:06b}");
        fired.0 += u32::from(silent.is_some());
        fired.1 += u32::from(!quiet.is_empty());
    }
    assert!(fired.0 > 0 && fired.1 > 0, "{fired:?}");
    // The live session that hasn't subscribed keeps it quiet, as today.
    let quiet_two = |unsubscribed: i64| {
        two(|v| {
            agent(v, "mac:orchestrator")["last_seen"] = ago(13);
            agent(v, "build-box:orchestrator")["last_seen"] = ago(12);
            agent(v, "mac:scratch-1")["last_seen"] = ago(unsubscribed);
        })
    };
    assert_eq!(interrupts(&quiet_two(1)), (None, Vec::new()));
    let (silent, per_project) = interrupts(&quiet_two(22));
    assert_eq!(
        silent.as_deref(),
        Some("build-box:orchestrator silent 12m with work waiting")
    );
    assert_eq!(per_project, Vec::<String>::new());
}

#[test]
fn a_quiet_first_responder_of_active_work_interrupts_while_another_is_live() {
    let s = two(|v| agent(v, "build-box:orchestrator")["last_seen"] = ago(12));
    let ops = "ops: build-box:orchestrator silent 12m, 3 claims held";
    assert_eq!(interrupts(&s), (None, vec![ops.to_owned()]));
    // Where the quiet one alone watches web too, each project has its own.
    let s = two(|v| {
        watch(v, "mac:orchestrator", &["app"]);
        agent(v, "build-box:orchestrator")["last_seen"] = ago(12);
    });
    let web = "web: build-box:orchestrator silent 12m, 2 claims held";
    assert_eq!(interrupts(&s), (None, vec![ops.to_owned(), web.to_owned()]));
    // The inbox's status line says each.
    let f = frame(&s, Screen::Inbox, (240, 57), Mode::Light);
    let line = lines(&f)[1].clone();
    assert!(line.contains(&format!("● {ops}  ● {web}")), "{line}");
}

#[test]
fn with_one_orchestrator_no_project_interrupts() {
    for seen in [1, 12, 60 * 24] {
        let s = one(|v| agent(v, "mac:orchestrator")["last_seen"] = ago(seen));
        assert_eq!(interrupts(&s).1, Vec::<String>::new(), "{seen}");
        // Nor with one orchestrator alone, beside a live session with no subscription.
        let alone = one(|v| {
            agent(v, "mac:orchestrator")["last_seen"] = ago(seen);
            agent(v, "mac:scratch-1")["last_seen"] = ago(0);
            v["agents"]["answered"]["agents"]
                .as_array_mut()
                .unwrap()
                .retain(|a| {
                    !["build-box:night-run", "mac:alancruz-7f", "mac:alancruz-ad"]
                        .contains(&a["agent"].as_str().unwrap())
                });
        });
        assert_eq!(interrupts(&alone), (None, Vec::new()), "{seen}");
    }
}

#[test]
fn a_paused_project_fires_nothing() {
    // uwb's only first responder is days quiet, while two orchestrators are live.
    let s = two(|_| {});
    assert_eq!(interrupts(&s), (None, Vec::new()));
}

#[test]
fn the_tab_and_the_overview_name_the_same() {
    let named = |line: String| {
        let at = line.find("1st ").unwrap_or_else(|| panic!("{line}"));
        words_of_column(&line[at..].replace("1st responder ", "1st "))
    };
    let quiet = two(|v| agent(v, "build-box:orchestrator")["last_seen"] = ago(12));
    for s in [none(|_| {}), one(|_| {}), two(|_| {}), four(|_| {}), quiet] {
        for cols in [171, 240] {
            let overview = named(attention(&s, Screen::Overview, cols));
            let tab = named(attention(&s, Screen::Agents, cols));
            assert_eq!(overview, tab, "{cols}");
        }
    }
}

#[test]
fn the_name_is_the_last_thing_cut_on_the_overviews_line() {
    let s = two(|_| {});
    for cols in 100..=171 {
        let line = attention(&s, Screen::Overview, cols);
        assert!(line.contains("build-box:orchestrator"), "{cols}: {line}");
        assert!(line.contains("+1"), "{cols}: {line}");
        // What the board says too goes before the name is cut, never before the gaps.
        if !line.contains("closed today") {
            assert!(
                !line.contains("   ready") && !line.contains("(1 on you)"),
                "{cols}: {line}"
            );
        }
    }
    let long = two(|v| {
        let a = agent(v, "build-box:orchestrator");
        a["agent"] = json!("pc:an-orchestrator-with-a-very-long-name-indeed");
        a["name"] = json!("an-orchestrator-with-a-very-long-name-indeed");
    });
    let line = attention(&long, Screen::Overview, 100);
    assert!(line.contains('…') && line.ends_with("+1"), "{line}");
}

#[test]
fn a_server_that_cannot_say_draws_as_today() {
    let s = world(|v| v["agents"] = json!({"failed": "timed out"}));
    let p = page(&s, (171, 57));
    says(&p, &["◑ first responder", "1st      "], &["1st · "]);
    assert_eq!(interrupts(&s), (None, Vec::new()));
}

#[test]
fn every_pane_size_draws_the_orchestrators_lines() {
    let s = four(not_blocked);
    for cols in 24..=180 {
        for rows in [8, 14, 30, 57] {
            for screen in [Screen::Overview, Screen::Inbox] {
                frame(&s, screen, (cols, rows), Mode::Dark);
            }
        }
    }
}

/// Asserts the calm is broken on every form of the overview: no size says nothing needs
/// you, and each says `words` on its chip and head and `line` under them.
fn breaks_the_calm(s: &Snapshot, words: &str, line: &str) {
    for size in SIZES {
        let p = page(s, size);
        // A long line wraps: its words are read with the runs of spaces closed.
        let p = words_of_column(&p);
        says(
            &p,
            &[&format!("● {words}"), &format!("Not calm: {words}."), line],
            &["Nothing needs you", "nothing needs you"],
        );
    }
}

#[test]
fn a_silent_orchestrator_breaks_the_calm() {
    // Nobody unlaunched is live, with work ready: today's rule.
    let quiet = |v: &mut Value| {
        agent(v, "mac:orchestrator")["last_seen"] = ago(13);
        agent(v, "build-box:orchestrator")["last_seen"] = ago(12);
    };
    let s = one(|v| {
        not_blocked(v);
        quiet(v);
    });
    breaks_the_calm(&s, "orchestrator silent", "● build-box:orchestrator silent");
    says(
        &page(&s, (171, 57)),
        &["· 1st responder silent 10m, work waiting"],
        &["another live"],
    );
    // Every screen's chip says so, not "nothing needs you".
    for screen in [Screen::Agents, Screen::Health, Screen::Graph, Screen::Inbox] {
        // The graph's chip is on its first row, the others' on the second.
        let head = lines(&frame(&s, screen, (171, 57), Mode::Light))[..2].join("\n");
        says(&head, &["● orchestrator silent"], &["nothing needs you"]);
    }
    // With something that needs you, it follows the chip.
    let line = attention(&one(quiet), Screen::Overview, 171);
    says(&line, &["◆ 1 needs you   ● silent"], &[]);
    // An old answer says nothing of who is silent.
    let stale = one(|v| {
        not_blocked(v);
        quiet(v);
        v["answered_at"] = ago(5);
    });
    says(
        &page(&stale, (171, 57)),
        &["can't vouch"],
        &["● orchestrator silent"],
    );
}

#[test]
fn a_projects_silent_orchestrator_breaks_the_calm() {
    let s = two(|v| {
        not_blocked(v);
        agent(v, "build-box:orchestrator")["last_seen"] = ago(12);
    });
    breaks_the_calm(&s, "ops silent", "● ops: build-box:orchestrator silent");
    says(
        &page(&s, (171, 57)),
        &["· a busy project's 1st quiet, another live"],
        &[],
    );
    let both = two(|v| {
        not_blocked(v);
        watch(v, "mac:orchestrator", &["app"]);
        agent(v, "build-box:orchestrator")["last_seen"] = ago(12);
    });
    says(
        &page(&both, (171, 57)),
        &[
            "● 2 projects silent",
            "Not calm: 2 projects silent.",
            "● ops: build-box:orchestrator",
            "● web: build-box:orchestrator",
        ],
        &[],
    );
    // Calm again with both live.
    says(
        &page(&two(not_blocked), (171, 57)),
        &["✓ nothing needs you", "Nothing needs you."],
        &["● ops silent", "● orchestrator silent"],
    );
}

/// The left column's words (the whole of a narrow page), its wrapped lines joined.
fn words_of_column(page: &str) -> String {
    let column: Vec<&str> = page
        .lines()
        .map(|l| l.split('│').next().unwrap_or(l))
        .collect();
    let words = column.join(" ");
    words.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Both quiet with work waiting: today's interrupt.
fn all_quiet(v: &mut Value) {
    agent(v, "mac:orchestrator")["last_seen"] = ago(13);
    agent(v, "build-box:orchestrator")["last_seen"] = ago(12);
}

fn ops_quiet(v: &mut Value) {
    not_blocked(v);
    agent(v, "build-box:orchestrator")["last_seen"] = ago(12);
}

#[test]
fn a_24_row_pane_keeps_the_escalation_line() {
    let global = |v: &mut Value| {
        not_blocked(v);
        all_quiet(v);
    };
    let unwatched = |v: &mut Value| {
        not_blocked(v);
        only_app(v);
    };
    let worlds = [
        two(not_blocked),
        two(ops_quiet),
        two(global),
        four(not_blocked),
        four(ops_quiet),
        one(not_blocked),
        one(unwatched),
        none(not_blocked),
    ];
    for (i, s) in worlds.iter().enumerate() {
        for cols in [240, 171, 130, 100] {
            let p = page(s, (cols, 24));
            let column = words_of_column(&p);
            for said in [
                "WHAT WOULD BREAK THE CALM",
                "a health check reaches fail",
                "1st responder silent 10m",
                "→ pushed while closed",
            ] {
                assert!(column.contains(said), "{i}: no {said:?} in\n{p}");
            }
        }
    }
    // The alarm and the warning stay, and the lines left out are counted.
    for cols in [171, 130, 100] {
        let p = words_of_column(&page(&two(ops_quiet), (cols, 24)));
        says(
            &p,
            &[
                "● ops: build-box:orchestrator silent",
                "▲ ops: first responder quiet 12m, 3 claims",
                "more, no warning",
                "paused: uwb",
                "1st responder silent 10m, or a project's",
            ],
            &[],
        );
    }
    // With rows to spare, nothing is cut.
    says(
        &page(&two(ops_quiet), (171, 57)),
        &[
            "· 1st responder silent 10m, work waiting",
            "· a busy project's 1st quiet, another live",
        ],
        &["no warning", "or a project's"],
    );
}

/// Under the box of an old answer, and with failing checks over a silent orchestrator, the
/// escalation line stays too: the paused projects' line gives way, then the failing checks
/// past the first, then the receipt's own warnings, counted.
#[test]
fn a_24_row_pane_keeps_the_escalation_line_under_an_alarm() {
    fn failing(n: usize) -> impl Fn(&mut Value) {
        move |v| {
            let checks = v["doctor"]["checks"].as_array_mut().unwrap();
            for check in checks.iter_mut().take(n) {
                check["level"] = json!("fail");
            }
        }
    }
    fn old(v: &mut Value) {
        v["answered_at"] = ago(5);
    }
    fn failed(v: &mut Value) {
        old(v);
        let why = "musterd unreachable: error sending request for url: connection refused by \
                   the peer, after three tries of two seconds each, and a proxy in between";
        v["failure"] = json!(why);
    }
    type Change = fn(&mut Value);
    let fail: [Change; 3] = [|_| {}, |v| failing(3)(v), |v| failing(6)(v)];
    let quiet: [Change; 3] = [|_| {}, ops_quiet, all_quiet];
    let answers: [Change; 3] = [|_| {}, old, failed];
    for world in [none, one, two, four] {
        for fails in fail {
            for silent in quiet {
                for answer in answers {
                    let s = world(move |v: &mut Value| {
                        not_blocked(v);
                        // Not every world has the second orchestrator.
                        let list = v["agents"]["answered"]["agents"].as_array().unwrap();
                        let has = |id: &str| list.iter().any(|a| a["agent"] == id);
                        if has("build-box:orchestrator") && has("mac:orchestrator") {
                            silent(v);
                        }
                        fails(v);
                        answer(v);
                    });
                    for cols in [171, 100] {
                        let p = page(&s, (cols, 24));
                        let column = words_of_column(&p);
                        for said in ["WHAT WOULD BREAK THE CALM", "→ pushed while closed"] {
                            assert!(column.contains(said), "no {said:?} in\n{p}");
                        }
                    }
                }
            }
        }
    }
    // Six failing: how many are listed, and that the rest are elsewhere, is said.
    let s = two(|v| {
        not_blocked(v);
        all_quiet(v);
        failing(6)(v);
    });
    let p = page(&s, (171, 24));
    let column = words_of_column(&p);
    let listed = column.matches('✕').count();
    let more = column.split_once(" more · $ muster doctor · 5 Health");
    let more = more.and_then(|(before, _)| before.rsplit_once('+')?.1.parse::<usize>().ok());
    // The chip and the receipt's own line have a mark each.
    assert_eq!(more.map(|n| n + listed), Some(6 + 2), "{p}");
    // An old answer over two orchestrators: the paused line gives way, then one warning, and
    // the failure stays.
    let s = two(|v| {
        ops_quiet(v);
        old(v);
    });
    let column = words_of_column(&page(&s, (171, 24)));
    says(
        &column,
        &["✕ answers: no answer for 5m", "+7 more, 1 warning"],
        &["paused: uwb"],
    );
}

/// The failures and the warnings of the receipt on `page`: those with a line, and those
/// counted in the line for what was left out. None when its end isn't on the page.
fn in_the_receipt(page: &str) -> Option<([usize; 2], bool)> {
    let column: Vec<&str> = page
        .lines()
        .map(|l| l.split('│').next().unwrap_or(l).trim())
        .collect();
    let from = column.iter().position(|l| l.starts_with("RECEIPT"))?;
    let to = column.iter().position(|l| l.starts_with("WHAT WOULD"))?;
    let lines = &column[from..to];
    let marked = |mark| lines.iter().filter(|l| l.starts_with(mark)).count();
    let counted = |what: &str| {
        let more = lines.iter().find(|l| l.contains(" more, "));
        let n = more.and_then(|l| l.split(", ").find(|part| part.contains(what)));
        n.map_or(0, |n| n.split(' ').next().unwrap().parse().unwrap_or(0))
    };
    let failures = counted("failure");
    let found = [marked('✕') + failures, marked('▲') + counted("warning")];
    Some((found, failures > 0))
}

/// However few rows there are, what the receipt found is what it says: a failure whose line
/// has no room is counted as a failure, not among the warnings.
#[test]
fn a_failure_with_no_room_for_its_line_is_still_a_failure() {
    let fails = |v: &mut Value| {
        v["doctor"]["checks"][0]["level"] = json!("fail");
        v["doctor"]["checks"][1]["level"] = json!("fail");
    };
    for old in [false, true] {
        let s = two(|v| {
            not_blocked(v);
            all_quiet(v);
            fails(v);
            if old {
                v["answered_at"] = ago(5);
            }
        });
        let mut hidden = 0;
        for cols in [171, 100] {
            let (whole, _) = in_the_receipt(&page(&s, (cols, 90))).expect("the receipt");
            assert_eq!(whole[0], 1 + usize::from(old));
            for rows in 12..57 {
                let p = page(&s, (cols, rows));
                let Some((found, counted)) = in_the_receipt(&p) else {
                    continue;
                };
                assert_eq!(found, whole, "{cols}x{rows}:\n{p}");
                hidden += usize::from(counted);
            }
        }
        assert!(hidden > 0, "no pane hid a failure");
    }
}

/// A world whose ready list is full: 495 of `app`'s, and as many of the others' as it was. Of
/// `past` more in `app` and `uwb` each, the server says nothing.
fn full_list(v: &mut Value, past: usize) {
    let ready = worlds::task(v, "app-60").clone();
    let mut add = |id: String, listed: bool| {
        let mut task = ready.clone();
        task["id"] = json!(id);
        v["tasks"].as_array_mut().unwrap().push(task);
        if listed {
            v["ready"].as_array_mut().unwrap().push(json!(id));
        }
    };
    for n in 0..491 {
        add(format!("app-{}", 1000 + n), true);
    }
    for n in 0..past {
        add(format!("app-{}", 2000 + n), false);
        add(format!("uwb-{}", 2000 + n), false);
    }
    assert_eq!(v["ready"].as_array().unwrap().len(), 500);
}

/// Where the server's ready list was cut, no screen gives the ready it counts as all there are
/// (GitHub #952): `500+`, as the graph's counts that may be low, and `(the first 500)` as its
/// frontier where there is room. A project all of whose open work is listed has its number.
#[test]
fn a_cut_ready_list_is_said_wherever_the_ready_are_counted() {
    let s = two(|v| full_list(v, 7));
    let screens = [
        Screen::Overview,
        Screen::Narrow,
        Screen::Graph,
        Screen::Agents,
        Screen::AgentsText,
        Screen::Inbox,
        Screen::Health,
        Screen::Debrief,
    ];
    for screen in screens {
        for cols in [54, 100, 130, 171, 240] {
            let p = lines(&frame(&s, screen, (cols, 90), Mode::Light)).join("\n");
            for bare in ["ready 500", "ready queue 500", "ready 495", "ready 2"] {
                for (at, _) in p.match_indices(bare) {
                    let after = &p[at + bare.len()..];
                    let ops = bare == "ready 2" && p[..at].contains("OPS");
                    assert!(after.starts_with('+') || ops, "{screen:?} {cols}:\n{p}");
                }
            }
        }
    }
    let on = |screen, size| words(&lines(&frame(&s, screen, size, Mode::Light)).join("\n"));
    // Every form that counts them; the graph's text form says what its frontier is.
    for (screen, said) in [
        (Screen::Overview, "ready 500+"),
        (Screen::Narrow, "ready 500+"),
        (Screen::Agents, "ready 500+"),
        (Screen::AgentsText, "ready 500+"),
        (Screen::Health, "ready 500+"),
        (Screen::Graph, "ready (the first 500)"),
    ] {
        says(&on(screen, (171, 57)), &[said], &[]);
    }
    let queue = "ready queue 500+ (the first 500)";
    says(&on(Screen::Overview, (171, 57)), &[queue], &[]);
    let tall = on(Screen::Overview, (171, 90));
    says(
        &tall,
        &[queue, "495+ ready · 7 waiting", "3 claimed · 2 ready"],
        &[],
    );
    let agents = on(Screen::Agents, (171, 90));
    says(&agents, &["ready 495+", "uwb · 2+ ready"], &[]);
    let ops = |l: &str| l.contains("OPS ") && l.ends_with("· ready 2");
    assert!(agents.lines().any(ops), "{agents}");
    says(&on(Screen::Agents, (240, 90)), &[queue], &[]);
    let health = on(Screen::Health, (240, 57));
    says(&health, &["ready 500+ (the first 500)"], &[]);
    // With nothing on you: the paused projects, and the strips short enough for the queue.
    let calm = two(|v| {
        full_list(v, 7);
        not_blocked(v);
    });
    let calm = words(&page(&calm, (171, 90)));
    says(
        &calm,
        &["paused: uwb · 2+ ready", " or more · muster ready"],
        &[],
    );
}

/// A full list that leaves no open task waiting has them all, as one with room left does, and
/// says so by its number.
#[test]
fn a_ready_list_that_leaves_nothing_out_is_a_number() {
    let full = two(|v| {
        full_list(v, 0);
        let ready = v["ready"].clone();
        let listed = |t: &Value| ready.as_array().unwrap().contains(&t["id"]);
        // An epic is open and never ready, so it says nothing of the list.
        let mut epic = worlds::task(v, "app-60").clone();
        epic["id"] = json!("app-3000");
        epic["kind"] = json!("epic");
        for task in v["tasks"].as_array_mut().unwrap() {
            if task["status"] == "open" && !listed(task) {
                task["status"] = json!("closed");
                task["outcome"] = json!("done");
            }
        }
        v["tasks"].as_array_mut().unwrap().push(epic);
    });
    let room = two(|v| {
        full_list(v, 7);
        v["ready"].as_array_mut().unwrap().pop();
    });
    for (s, said) in [(full, "ready 500 "), (room, "ready 499 ")] {
        for screen in [Screen::Overview, Screen::Agents, Screen::Health] {
            let p = lines(&frame(&s, screen, (171, 90), Mode::Light)).join("\n");
            says(
                &words(&p),
                &[said],
                &["0+", "9+", "the first 500", "or more"],
            );
        }
    }
}

/// The server also ends its ready list at 4 MiB of task text, however few tasks that is, and
/// says no more of it than of one cut at 500.
#[test]
fn a_ready_list_cut_by_size_is_said_to_be_cut() {
    for (kib, cut) in [(512, true), (400, false)] {
        let s = two(|v| {
            let ready = v["ready"].clone();
            assert_eq!(ready.as_array().unwrap().len(), 9);
            let mut left = 8;
            for task in v["tasks"].as_array_mut().unwrap() {
                if left > 0 && ready.as_array().unwrap().contains(&task["id"]) {
                    task["body"] = json!("x".repeat(kib << 10));
                    left -= 1;
                }
            }
            let mut past = worlds::task(v, "app-60").clone();
            past["id"] = json!("app-2000");
            past["body"] = json!("");
            let detail = json!({"task": past, "links": [], "notes": []});
            v["details"].as_array_mut().unwrap().push(detail);
            // The text of a task that isn't listed is no part of it.
            past["body"] = json!("x".repeat(1 << 20));
            v["tasks"].as_array_mut().unwrap().push(past);
        });
        for screen in [Screen::Overview, Screen::Agents, Screen::Health] {
            let p = words(&lines(&frame(&s, screen, (240, 90), Mode::Light)).join("\n"));
            assert_eq!(p.contains("ready 9+"), cut, "{screen:?}:\n{p}");
            assert_eq!(p.contains("(the first 9)"), cut, "{screen:?}:\n{p}");
        }
        // The number is of the tasks listed, on every screen that gives one.
        for screen in [Screen::Narrow, Screen::AgentsText] {
            let p = words(&lines(&frame(&s, screen, (171, 90), Mode::Light)).join("\n"));
            assert_eq!(p.contains("ready 9+"), cut, "{screen:?}:\n{p}");
        }
        let graph = lines(&frame(&s, Screen::Graph, (171, 90), Mode::Light)).join("\n");
        assert_eq!(graph.contains("ready (the first 9)"), cut, "{graph}");
        let model = Model::new(&s, s.taken_at, TimeZone::UTC);
        let mut canvas = Canvas::new(171, 57, Theme::new(Mode::Light), Pixels::TextOnly);
        let id = "app-2000".parse().unwrap();
        muster_ui::screens::task::draw(&model, &mut canvas, Screen::Overview, &id, false, 0);
        let task = lines(&canvas.finish()).join("\n");
        let said = "may be ready, past those the server lists";
        assert_eq!(task.contains(said), cut, "{task}");
    }
}

/// The server lists a task whose claim has expired as ready, and the screens show it as claimed:
/// the count, `the first` and the overview's list under them leave it out alike.
#[test]
fn an_expired_claim_on_the_ready_list_is_in_no_count_of_it() {
    let s = two(|v| {
        not_blocked(v);
        full_list(v, 7);
        let claimed = |t: &&mut Value| t["status"] == "in_progress";
        let task = v["tasks"].as_array_mut().unwrap().iter_mut().find(claimed);
        let task = task.expect("a claimed task");
        task["claim"]["lease_until"] = ago(1);
        let id = task["id"].clone();
        let ready = v["ready"].as_array_mut().unwrap();
        ready.pop();
        ready.insert(0, id);
    });
    assert_eq!(s.ready.len(), 500);
    let expired =
        |t: &muster_api::TaskView| t.claim.as_ref().is_some_and(|c| c.lease_until < s.taken_at);
    assert!(s.tasks.iter().any(|t| t.id == s.ready[0] && expired(t)));
    let on = |screen, size| words(&lines(&frame(&s, screen, size, Mode::Light)).join("\n"));
    let count = "ready queue 499+ (the first 499)";
    for (screen, size, said) in [
        (Screen::Overview, (171, 90), count),
        (Screen::Agents, (240, 90), count),
        (Screen::Health, (240, 57), "ready 499+ (the first 499)"),
        (Screen::Graph, (171, 57), "ready (the first 499)"),
    ] {
        says(&on(screen, size), &[said], &["the first 500", "ready 500"]);
    }
    // The rows of the list and those it has no room for are as many.
    let p = on(Screen::Overview, (171, 90));
    let rows = p.matches("│ ○ ").count();
    let more = p.split_once(" or more · muster ready").expect("more").0;
    let more: usize = more.rsplit_once('+').unwrap().1.parse().unwrap();
    assert!(rows > 9, "{p}");
    assert_eq!(rows + more, 499, "{p}");
    says(&p, &["│ ○ app-60 "], &[&format!("│ ○ {} ", s.ready[0])]);
}

/// Health's FLOW gives up `(the first 500)` where it has no room for it, never the count of
/// what is on you after it.
#[test]
fn health_says_what_the_ready_list_holds_only_where_there_is_room() {
    let s = two(|v| full_list(v, 7));
    let on_you = Model::new(&s, s.taken_at, TimeZone::UTC).counts.on_you;
    let (mut long, mut short) = (0, 0);
    for cols in 100..=240 {
        let p = words(&lines(&frame(&s, Screen::Health, (cols, 57), Mode::Light)).join("\n"));
        let said = |listed: &str| p.contains(&format!("ready 500+{listed} on you {on_you}"));
        let (with, without) = (said(" (the first 500)"), said(""));
        assert!(with || without, "{cols}:\n{p}");
        long += u16::from(with);
        short += u16::from(without);
    }
    assert!(long > 0 && short > 0, "{long} with it, {short} without");
}

/// A project with nothing ready, of a list that isn't cut, has no count of it.
#[test]
fn a_project_with_nothing_ready_has_no_count_of_it() {
    let s = two(|v| {
        let ops = |id: &Value| id.as_str().unwrap().starts_with("ops-");
        v["ready"].as_array_mut().unwrap().retain(|id| !ops(id));
        for task in v["tasks"].as_array_mut().unwrap() {
            if task["status"] == "open" && ops(&task["id"]) {
                task["status"] = json!("closed");
                task["outcome"] = json!("done");
            }
        }
    });
    for screen in [Screen::Overview, Screen::Agents, Screen::AgentsText] {
        for cols in [100, 171, 240] {
            let p = words(&lines(&frame(&s, screen, (cols, 90), Mode::Light)).join("\n"));
            says(&p, &[], &["ready 0", " 0 ready"]);
        }
    }
}

/// A task shown as waiting past the end of a cut list says that it may be ready on its own
/// screen too, unless its links say what it waits for.
#[test]
fn a_task_past_the_ready_list_says_so_on_its_own_screen() {
    let link = |kind: &str, from: &str| json!([{"kind": kind, "from": from, "to": "app-2000"}]);
    let cases = [
        // Links that weren't read name nothing either.
        (Value::Null, 7, false),
        (json!([]), 7, true),
        (link("blocks", "app-60"), 7, false),
        (link("blocks", "app-2001"), 7, true),
        (link("parent_of", "app-61"), 7, false),
        (link("parent_of", "app-60"), 7, true),
        (json!([]), 0, false),
    ];
    for (links, past, said) in cases {
        let s = two(|v| {
            full_list(v, 7);
            if past == 0 {
                v["ready"].as_array_mut().unwrap().pop();
            }
            let closed = worlds::task(v, "app-2001");
            closed["status"] = json!("closed");
            closed["outcome"] = json!("done");
            worlds::task(v, "app-61")["defer_until"] = json!("2027-12-14T17:30:00Z");
            let task = worlds::task(v, "app-2000").clone();
            if !links.is_null() {
                let detail = json!({"task": task, "links": links, "notes": []});
                v["details"].as_array_mut().unwrap().push(detail);
            }
        });
        let model = Model::new(&s, s.taken_at, TimeZone::UTC);
        for cols in [171, 80] {
            let mut canvas = Canvas::new(cols, 57, Theme::new(Mode::Light), Pixels::TextOnly);
            let id = "app-2000".parse().unwrap();
            muster_ui::screens::task::draw(&model, &mut canvas, Screen::Overview, &id, false, 0);
            let p = lines(&canvas.finish()).join("\n");
            let there = p.contains("may be ready, past those the server lists");
            assert_eq!(there, said, "{links} {past}:\n{p}");
        }
    }
    // An epic is never ready, whatever its links.
    let s = two(|v| {
        full_list(v, 7);
        worlds::task(v, "app-2000")["kind"] = json!("epic");
        let task = worlds::task(v, "app-2000").clone();
        let detail = json!({"task": task, "links": [], "notes": []});
        v["details"].as_array_mut().unwrap().push(detail);
    });
    let model = Model::new(&s, s.taken_at, TimeZone::UTC);
    let mut canvas = Canvas::new(171, 57, Theme::new(Mode::Light), Pixels::TextOnly);
    let id = "app-2000".parse().unwrap();
    muster_ui::screens::task::draw(&model, &mut canvas, Screen::Overview, &id, false, 0);
    says(&lines(&canvas.finish()).join("\n"), &[], &["may be ready"]);
}

/// What a short pane gives up, a row at a time as it gets shorter: first the two silence
/// rules fold, then the blank row over the rules goes, then the one over the receipt, and
/// only then are receipt lines left out, the checks not made first.
#[test]
fn a_pane_getting_shorter_gives_up_one_thing_at_a_time() {
    let s = two(ops_quiet);
    let mut steps = Vec::new();
    for rows in (24..=57).rev() {
        let p = page(&s, (171, rows));
        let column: Vec<&str> = p
            .lines()
            .map(|l| l.split('│').next().unwrap_or(l).trim())
            .collect();
        let over = |head: &str| {
            let at = column.iter().position(|l| l.starts_with(head));
            column[at.unwrap_or_else(|| panic!("no {head} in\n{p}")) - 1].is_empty()
        };
        let words = column.join(" ");
        let step = (
            words.contains("or a project's"),
            over("WHAT WOULD BREAK"),
            over("RECEIPT"),
            words.contains("more, no warning"),
        );
        if words.contains("more, no warning") {
            // What was checked stays longer than what wasn't.
            assert!(!words.contains("asks, close gates"), "{p}");
        }
        if steps.last() != Some(&step) {
            steps.push(step);
        }
    }
    assert_eq!(
        steps,
        [
            (false, true, true, false),
            (true, true, true, false),
            (true, false, true, false),
            (true, false, false, false),
            (true, false, false, true),
        ]
    );
}

#[test]
fn the_named_orchestrator_always_has_a_band() {
    // Fourth of the four (the newest of those first nowhere), and seen last, so the
    // line names it.
    let s = four(|v| {
        not_blocked(v);
        agent(v, "build-box:orch-4")["first_seen"] = ago(50);
        agent(v, "build-box:orch-4")["last_seen"] = ago(0);
    });
    for cols in [171, 130, 100] {
        let line = attention(&s, Screen::Overview, cols);
        assert!(line.contains("build-box:orch-4"), "{line}");
        says(
            &words(&page(&s, (cols, 57))),
            &[
                "◑ mac:orchestrator 1st · app",
                "◑ build-box:orchestrator 1st · ops · web",
                "◑ build-box:orch-4 2nd · ops",
                "+1 more → 3 Agents",
            ],
            &["◑ mac:orch-3"],
        );
    }
}

#[test]
fn a_narrow_head_keeps_its_liveness_beside_the_silent_chip() {
    let global = one(all_quiet);
    let projects = two(|v| {
        watch(v, "mac:orchestrator", &["app"]);
        agent(v, "build-box:orchestrator")["last_seen"] = ago(12);
    });
    for (s, chip) in [(&global, "● silent"), (&projects, "● 2 projects silent")] {
        for screen in [Screen::Overview, Screen::Narrow] {
            let head = lines(&frame(s, screen, (54, 90), Mode::Light))[0].clone();
            says(&head, &["◆ 1 needs you", chip, "● live · "], &[]);
        }
    }
    // With room, or with no silence, the name stays.
    let head = lines(&frame(&global, Screen::Narrow, (80, 90), Mode::Light))[0].clone();
    says(&head, &["muster", "● silent", "● live · "], &[]);
    let head = lines(&frame(&two(|_| {}), Screen::Narrow, (54, 90), Mode::Light))[0].clone();
    says(&head, &["muster", "● live · "], &[]);
}

#[test]
fn a_persons_claim_is_not_counted_among_a_projects() {
    let s = two(|v| {
        ops_quiet(v);
        claim(v, "ops-60", "mac:human");
    });
    let ops = "ops: build-box:orchestrator silent 12m, 3 claims held";
    assert_eq!(interrupts(&s), (None, vec![ops.to_owned()]));
    says(
        &page(&s, (171, 57)),
        &["▲ ops: first responder quiet 12m, 3 claims"],
        &["4 claims"],
    );
}

#[test]
fn with_no_active_work_no_project_is_said_to_have_a_first_responder() {
    let s = two(|v| {
        not_blocked(v);
        for t in v["tasks"].as_array_mut().unwrap() {
            if t["status"] == "in_progress" {
                t["status"] = json!("open");
                t["claim"] = Value::Null;
            }
        }
    });
    says(
        &page(&s, (171, 57)),
        &["✓ no project has active work", "1st · "],
        &["each active project has one"],
    );
}

/// Where the agents' list scrolls, the lines for the orchestrators take their rows
/// from it, not from what is under it.
#[test]
fn more_orchestrators_take_their_rows_from_the_agents_list() {
    let s = four(not_blocked);
    // The narrow form: the agents' list ends early enough for the vitals under it.
    let p = page(&s, (54, 33));
    says(
        &p,
        &["+3 more", "orchestrator orch-4 build-box ops", "write p95"],
        &[],
    );
    // Two columns: the folded column keeps its checks' line.
    for cols in [130, 100] {
        says(
            &page(&s, (cols, 34)),
            &["+1 more → 3 Agents", "checks: "],
            &[],
        );
    }
    // Three columns: the machines and the horizon leave WATCHING FOR YOU its rows.
    says(
        &words(&page(&s, (171, 33))),
        &["ops 2nd build-box:orch-4", "each active project has one"],
        &[],
    );
}
