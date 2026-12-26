//! The Agents tab's rules (docs/ui/DESIGN.md, section 12): where each agent is listed,
//! who answers for a project, what is paused, and what the tab's folds and groupings
//! show.

use std::collections::BTreeSet;

use jiff::tz::TimeZone;
use muster_ui::canvas::{Canvas, Frame, Pixels, Target};
use muster_ui::model::{Model, ProjectTeam, Team};
use muster_ui::screens::Screen;
use muster_ui::screens::agents::{Drawn, Group, Options, draw_with};
use muster_ui::snapshot::Snapshot;
use muster_ui::theme::{Ink, Mode, Theme};
use serde_json::{Value, json};

fn fixture(name: &str) -> Snapshot {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// Wireframe 12's world after `change`.
fn world(change: impl FnOnce(&mut Value)) -> Snapshot {
    let mut v = serde_json::to_value(fixture("agents")).unwrap();
    change(&mut v);
    serde_json::from_value(v).unwrap()
}

/// The agent named `id` in the agents list.
fn agent<'v>(v: &'v mut Value, id: &str) -> &'v mut Value {
    v["agents"]["answered"]["agents"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|a| a["agent"] == id)
        .unwrap()
}

fn task<'v>(v: &'v mut Value, id: &str) -> &'v mut Value {
    v["tasks"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|t| t["id"] == id)
        .unwrap()
}

/// `id`'s task claimed by `holder`.
fn claim(v: &mut Value, id: &str, holder: &str) {
    let t = task(v, id);
    t["status"] = json!("in_progress");
    t["claim"] = json!({"agent": holder, "epoch": 1,
        "claimed_at": "2026-12-14T17:30:00Z", "lease_until": "2026-12-14T17:50:00Z"});
}

/// A moment `minutes` before the fixture's.
fn ago(minutes: i64) -> Value {
    let now: jiff::Timestamp = "2026-12-14T17:42:08Z".parse().unwrap();
    json!((now - jiff::SignedDuration::from_mins(minutes)).to_string())
}

fn team(s: &Snapshot) -> Team {
    Model::new(s, s.taken_at, TimeZone::UTC).team
}

fn project<'t>(team: &'t Team, key: &str) -> &'t ProjectTeam {
    team.projects
        .iter()
        .find(|p| p.key.as_str() == key)
        .unwrap()
}

fn first(s: &Snapshot, key: &str) -> Option<String> {
    project(&team(s), key)
        .first
        .as_ref()
        .map(ToString::to_string)
}

fn untied(t: &Team) -> Vec<String> {
    t.untied.iter().map(|a| a.agent.to_string()).collect()
}

/// Every place `id` is listed in.
fn places(t: &Team, id: &str) -> Vec<String> {
    let mut found = Vec::new();
    let is = |a: &muster_core::AgentId| a.to_string() == id;
    found.extend(
        t.orchestrators
            .iter()
            .filter(|o| is(&o.member.agent))
            .map(|o| if o.current { "current" } else { "other" }.to_owned()),
    );
    found.extend(
        t.people
            .iter()
            .filter(|a| is(&a.agent))
            .map(|_| "person".to_owned()),
    );
    found.extend(
        t.untied
            .iter()
            .filter(|a| is(&a.agent))
            .map(|_| "untied".to_owned()),
    );
    for p in &t.projects {
        let key = &p.key;
        found.extend(
            p.holding
                .iter()
                .filter(|w| is(&w.member.agent))
                .map(|_| format!("{key} holding")),
        );
        found.extend(
            p.idle
                .iter()
                .filter(|x| is(&x.member.agent))
                .map(|_| format!("{key} idle")),
        );
        found.extend(
            p.finished
                .iter()
                .filter(|x| is(&x.member.agent))
                .map(|_| format!("{key} finished")),
        );
    }
    found
}

/// The tab drawn with `options`, as text, and what it holds for the keys.
fn page(s: &Snapshot, cols: u16, rows: u16, options: &mut Options) -> (String, Drawn) {
    let (frame, drawn) = frame(s, cols, rows, options);
    let area = frame.cells.area;
    let text = (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| frame.cells[(x, y)].symbol().to_owned())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n");
    (text, drawn)
}

fn frame(s: &Snapshot, cols: u16, rows: u16, options: &mut Options) -> (Frame, Drawn) {
    let model = Model::new(s, s.taken_at, TimeZone::UTC);
    let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Light), Pixels::TextOnly);
    let drawn = draw_with(&model, &mut canvas, Screen::Agents, options);
    (canvas.finish(), drawn)
}

#[test]
fn every_agent_is_listed_in_one_place() {
    let s = fixture("agents");
    let t = team(&s);
    for (id, place) in [
        ("mac:orchestrator", "current"),
        ("build-box:orchestrator", "current"),
        ("mac:alancruz-ad", "other"),
        ("mac:alancruz-7f", "other"),
        ("build-box:night-run", "other"),
        ("mac:human", "person"),
        ("mac:muster-ui", "person"),
        ("build-box:muster-host", "person"),
        ("mac:scratch-1", "untied"),
        ("mac:app-login", "app holding"),
        ("mac:app-onboard", "app idle"),
        ("mac:app-search", "app finished"),
        ("build-box:web-perf", "web idle"),
        ("build-box:web-seo", "web finished"),
    ] {
        assert_eq!(places(&t, id), [place], "{id}");
    }
    assert!(project(&t, "uwb").paused);
    assert!(!project(&t, "app").paused);
}

#[test]
fn the_first_responder_is_live_then_by_name_then_the_longest_running() {
    let s = fixture("agents");
    // Both watch web and are live: the one first seen earliest.
    assert_eq!(first(&s, "web").unwrap(), "build-box:orchestrator");
    let older = world(|v| agent(v, "mac:orchestrator")["first_seen"] = ago(60 * 24 * 30));
    assert_eq!(first(&older, "web").unwrap(), "mac:orchestrator");
    // One that names it before one that watches every project, however long it has run.
    let every = world(|v| {
        let a = agent(v, "build-box:orchestrator");
        a["watching"] = json!(["ops"]);
        a["watching_every_project"] = json!(true);
    });
    assert_eq!(first(&every, "web").unwrap(), "mac:orchestrator");
    // A live one that watches every project beats a quiet one that names it.
    assert_eq!(first(&every, "uwb").unwrap(), "build-box:orchestrator");
    assert!(!project(&team(&every), "uwb").paused);
    // Failing a live one, the one seen last, then the lower id.
    let quiet = world(|v| {
        agent(v, "mac:orchestrator")["last_seen"] = ago(30);
        agent(v, "build-box:orchestrator")["last_seen"] = ago(40);
    });
    assert_eq!(first(&quiet, "web").unwrap(), "mac:orchestrator");
    let tied = world(|v| {
        for id in ["mac:orchestrator", "build-box:orchestrator"] {
            let a = agent(v, id);
            a["last_seen"] = ago(30);
        }
    });
    assert_eq!(first(&tied, "web").unwrap(), "build-box:orchestrator");
}

#[test]
fn a_persons_or_an_orchestrators_claim_holds_but_is_not_active_work() {
    for holder in ["mac:human", "mac:alancruz-ad"] {
        let s = world(|v| claim(v, "uwb-60", holder));
        let t = team(&s);
        let uwb = project(&t, "uwb");
        assert_eq!(
            (uwb.holders(), uwb.active(), uwb.paused),
            (1, false, true),
            "{holder}"
        );
        assert_eq!(uwb.holding, []);
        assert!(
            !t.orchestrators
                .iter()
                .any(|o| o.member.agent.name() == "alancruz-ad" && o.current),
            "{holder} makes no session current"
        );
    }
}

#[test]
fn a_workers_claim_makes_a_quiet_first_responder_current_and_is_warned_of() {
    let s = world(|v| claim(v, "uwb-60", "mac:app-onboard"));
    let t = team(&s);
    let uwb = project(&t, "uwb");
    assert!(uwb.active() && !uwb.paused);
    assert_eq!(places(&t, "mac:alancruz-ad"), ["current"]);
    let (text, _) = page(&s, 171, 70, &mut Options::default());
    assert!(text.contains("▲ uwb: first responder quiet 5 d"), "{text}");
    assert!(
        text.contains("UWB  1st mac:alancruz-ad  quiet 5 d"),
        "{text}"
    );
    // Nobody watching it at all.
    let s = world(|v| {
        claim(v, "uwb-60", "mac:app-onboard");
        agent(v, "mac:alancruz-ad")["watching"] = json!([]);
    });
    assert_eq!(first(&s, "uwb"), None);
    let (text, _) = page(&s, 171, 70, &mut Options::default());
    assert!(text.contains("▲ uwb: no first responder"), "{text}");
    assert!(text.contains("UWB  1st none"), "{text}");
}

#[test]
fn a_worker_is_idle_then_finished_then_gone() {
    let at = |minutes| world(|v| agent(v, "mac:app-onboard")["last_seen"] = ago(minutes));
    assert_eq!(places(&team(&at(10)), "mac:app-onboard"), ["app idle"]);
    assert_eq!(places(&team(&at(11)), "mac:app-onboard"), ["app finished"]);
    assert_eq!(
        places(&team(&at(7 * 24 * 60 - 1)), "mac:app-onboard"),
        ["app finished"]
    );
    assert_eq!(places(&team(&at(7 * 24 * 60)), "mac:app-onboard"), [""; 0]);
}

#[test]
fn the_latest_task_that_names_a_worker_places_it() {
    // A later task of another project; on a tie, the higher id.
    let s = world(|v| {
        let at = task(v, "app-38")["updated_at"].clone();
        let t = task(v, "web-60");
        t["updated_at"] = at;
        t["last_claim"] = json!({"agent": "mac:app-onboard", "epoch": 1, "ended": "expired"});
    });
    assert_eq!(places(&team(&s), "mac:app-onboard"), ["web idle"]);
    let (text, _) = page(&s, 171, 60, &mut Options::default());
    assert!(text.contains("last held web-60, expired 17:31"), "{text}");
    // Its only task claimed since by another: not tied to a project.
    let s = world(|v| task(v, "app-38")["last_claim"]["agent"] = json!("mac:app-login"));
    assert_eq!(places(&team(&s), "mac:app-onboard"), ["untied"]);
    assert_eq!(untied(&team(&s)), ["mac:app-onboard", "mac:scratch-1"]);
}

#[test]
fn a_worker_with_claims_in_two_projects_is_under_each() {
    let s = world(|v| claim(v, "ops-60", "mac:pr212-audit"));
    assert_eq!(
        places(&team(&s), "mac:pr212-audit"),
        ["app holding", "ops holding"]
    );
}

#[test]
fn a_server_that_says_nothing_of_watching_gets_todays_rule_marked_inferred() {
    let s = world(|v| {
        for a in v["agents"]["answered"]["agents"].as_array_mut().unwrap() {
            let a = a.as_object_mut().unwrap();
            a.remove("watching");
            a.remove("watching_every_project");
        }
    });
    let t = team(&s);
    assert!(t.inferred);
    // Every unlaunched agent that isn't a person, a view or a reporter.
    let found: Vec<String> = t
        .orchestrators
        .iter()
        .map(|o| o.member.agent.to_string())
        .collect();
    assert_eq!(
        found,
        [
            "mac:orchestrator",
            "build-box:orchestrator",
            "mac:scratch-1",
            "mac:alancruz-7f",
            "build-box:night-run",
            "mac:alancruz-ad",
        ]
    );
    assert!(t.projects.iter().all(|p| p.first.is_none() && !p.paused));
    let (text, _) = page(&s, 171, 70, &mut Options::default());
    assert!(text.contains("6 · inferred"), "{text}");
    assert!(text.contains("APP  1st not known"), "{text}");
    assert!(
        text.contains("because          no launcher (inferred)"),
        "{text}"
    );
    assert!(!text.contains("every project with active work"), "{text}");
}

#[test]
fn a_server_without_the_agents_list_still_shows_the_claims() {
    let mut s = fixture("agents");
    s.agents = Some(muster_ui::snapshot::Answer::TooOld);
    let (text, _) = page(&s, 171, 57, &mut Options::default());
    assert!(text.contains("this server is too old to say"), "{text}");
    assert!(text.contains("mac:app-login"), "{text}");
}

#[test]
fn an_agents_list_not_read_states_nothing_as_fact() {
    use muster_ui::snapshot::Answer;

    for (answer, idle) in [
        (Some(Answer::TooOld), "n/a"),
        (Some(Answer::Failed("timed out".to_owned())), "not read"),
        (None, "not read yet"),
    ] {
        let mut s = fixture("agents");
        s.agents = answer;
        let t = team(&s);
        assert!(t.projects.iter().all(|p| !p.paused), "{idle}");
        for (cols, group) in [
            (171, Group::Project),
            (171, Group::Machine),
            (171, Group::Orchestrator),
            (54, Group::Project),
            (54, Group::Orchestrator),
        ] {
            let mut options = Options {
                group,
                expand: false,
                ..Options::default()
            };
            let (text, _) = page(&s, cols, 90, &mut options);
            let at = format!("{idle}, {cols} columns, {group:?}");
            for wrong in [
                "1st none",
                "paused  uwb",
                "idle 0",
                "0 idle",
                "idle workers 0",
                "ORCHESTRATORS 0",
                "no current orchestrator",
                "PEOPLE AND VIEWS 0",
            ] {
                assert!(!text.contains(wrong), "{at}: {wrong:?} in\n{text}");
            }
            assert!(text.contains(&format!("idle {idle}")), "{at}\n{text}");
            // The wide form's grid and footer: no legend or count of the idle.
            if cols >= 100 {
                assert!(text.contains(&format!("□ idle {idle}")), "{at}\n{text}");
                assert!(!text.contains("· workers"), "{at}\n{text}");
            }
            if group != Group::Machine {
                assert!(text.contains("1st not known"), "{at}\n{text}");
                assert!(text.contains("UWB"), "{at}\n{text}");
            }
        }
    }
}

/// What the overview says of the idle workers, drawn wide.
fn overview_idle(s: &Snapshot) -> String {
    let model = Model::new(s, s.taken_at, TimeZone::UTC);
    let mut canvas = Canvas::new(171, 60, Theme::new(Mode::Light), Pixels::TextOnly);
    muster_ui::screens::draw(Screen::Overview, &model, &mut canvas);
    let frame = canvas.finish();
    let text: String = frame
        .cells
        .content
        .iter()
        .map(ratatui_core::buffer::Cell::symbol)
        .collect();
    let after = text.split("idle workers ").nth(1).expect("idle workers");
    after.chars().take_while(char::is_ascii_digit).collect()
}

#[test]
fn idle_counts_the_overviews_idle_workers_placed_or_not() {
    // Its only task claimed since by another: live, launched, under no project.
    let s = world(|v| task(v, "app-38")["last_claim"]["agent"] = json!("mac:app-login"));
    assert_eq!(untied(&team(&s)), ["mac:app-onboard", "mac:scratch-1"]);
    assert_eq!(overview_idle(&s), "2");
    let (wide, _) = page(&s, 171, 70, &mut Options::default());
    for said in ["idle 2 ", "idle workers 2 ", "on build-box 5, on mac 5"] {
        assert!(wide.contains(said), "no {said:?} in\n{wide}");
    }
    let (narrow, _) = page(&s, 54, 90, &mut Options::default());
    assert!(narrow.contains("idle 2 "), "{narrow}");
}

#[test]
fn an_idle_worker_of_a_paused_project_counts_on_its_machine() {
    let s = world(|v| {
        let t = task(v, "uwb-60");
        t["updated_at"] = ago(1);
        t["last_claim"] = json!({"agent": "mac:app-onboard", "epoch": 1, "ended": "released"});
    });
    assert_eq!(places(&team(&s), "mac:app-onboard"), ["uwb idle"]);
    assert!(project(&team(&s), "uwb").paused);
    let (text, _) = page(&s, 171, 70, &mut Options::default());
    assert!(text.contains("on build-box 5, on mac 5"), "{text}");
}

#[test]
fn the_skills_loop_lists_what_is_watched_before_it_watches() {
    let skill = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.claude/skills/muster/SKILL.md");
    let skill = std::fs::read_to_string(skill).unwrap();
    let step = skill
        .split("**Watch each project you run.**")
        .nth(1)
        .expect("the step");
    let commands = step.split("```").nth(1).expect("its commands");
    let show = commands.find("muster watch --show").expect("--show first");
    let watch = commands.find("muster watch --project").expect("the watch");
    assert!(show < watch, "{commands}");
    assert!(step.contains("replaces a subscription's kinds"), "{step}");
    // A subscription to `health` alone is no orchestrator's: added to, which keeps `health`
    // and the end date.
    let add = commands
        .lines()
        .find(|line| line.contains("listed for `health` only"))
        .expect("the health-only watch");
    assert!(add.contains("muster watch --project <p> --add"), "{add}");
}

/// The left column's text: what is left of the rule between the columns.
fn left_of(text: &str) -> String {
    text.lines()
        .map(|line| line.split('│').next().unwrap_or_default().trim_end())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_short_pane_scrolls_the_left_column_to_the_grid_and_the_rules() {
    let s = fixture("agents");
    for (cols, rows) in [(100, 35), (130, 50), (171, 40)] {
        let mut options = Options::default();
        let (top, drawn) = page(&s, cols, rows, &mut options);
        let most = drawn.left.expect("the wide form").most;
        assert!(most > 0, "{cols}x{rows}");
        assert!(left_of(&top).contains("more lines"), "{top}");
        options.left_from = u16::MAX;
        let (end, _) = page(&s, cols, rows, &mut options);
        assert_eq!(options.left_from, most, "{cols}x{rows}: kept within");
        let left = left_of(&end);
        assert!(left.contains("↑ +"), "{left}");
        assert!(!left.contains('↓'), "{left}");
        // The last rule, wherever it wraps.
        let words = left.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(words.contains("its 1st quiet"), "{cols}x{rows}\n{left}");
        // Every line from the top to the end is shown at some scroll.
        let mut seen = String::new();
        for from in 0..=most {
            options.left_from = from;
            seen.push_str(&left_of(&page(&s, cols, rows, &mut options).0));
        }
        for said in ["ORCHESTRATORS", "MACHINES × PROJECTS", "HOW MUSTER KNOWS"] {
            assert!(seen.contains(said), "{cols}x{rows}: no {said:?}");
        }
    }
}

#[test]
fn the_rules_wrap_in_a_narrow_left_column() {
    let s = fixture("agents");
    for cols in [100, 130, 171] {
        let (text, _) = page(&s, cols, 120, &mut Options::default());
        let left = left_of(&text);
        // The key row at the bottom cuts its own address on a narrow pane.
        let left = left.split("j k  move").next().unwrap_or_default();
        let rules = left.split("HOW MUSTER KNOWS").nth(1).expect("the rules");
        assert!(!rules.contains('…'), "{cols}\n{rules}");
        let words = rules.split_whitespace().collect::<Vec<_>>().join(" ");
        for said in [
            "reporter; subscribed to a task notice",
            "longest running (first seen), then id",
            "or its newest task by updated_at",
        ] {
            assert!(words.contains(said), "{cols}: no {said:?} in {words}");
        }
    }
}

#[test]
fn a_request_stamped_after_the_snapshot_was_taken_is_now() {
    let s = world(|v| {
        agent(v, "mac:muster-ui")["last_seen"] = json!("2026-12-14T17:42:08.400Z");
    });
    let model = Model::new(&s, s.taken_at, TimeZone::UTC);
    assert_eq!(
        model.ago("2026-12-14T17:42:08.400Z".parse().unwrap()),
        "0 s"
    );
    assert_eq!(model.ago("2026-12-14T17:42:10Z".parse().unwrap()), "0 s");
    let (text, _) = page(&s, 171, 57, &mut Options::default());
    assert!(!text.contains("-0 s"), "{text}");
    assert!(text.contains("read 0 s ago"), "{text}");
}

#[test]
fn a_holder_of_two_claims_in_one_project_is_counted_once() {
    let s = world(|v| claim(v, "app-60", "mac:app-login"));
    let t = team(&s);
    assert_eq!(project(&t, "app").holding.len(), 4);
    assert_eq!(project(&t, "app").holders(), 3);
    let (text, _) = page(&s, 171, 70, &mut Options::default());
    let head = text.lines().find(|l| l.contains("APP  1st")).expect("APP");
    assert!(head.contains("3 holding"), "{head}");
    assert!(text.contains("workers          3 holding"), "{text}");
    let mut machines = Options {
        group: Group::Machine,
        ..Options::default()
    };
    let (text, _) = page(&s, 171, 70, &mut machines);
    let mac = text.lines().find(|l| l.contains("MAC ")).expect("MAC");
    assert!(mac.contains("4 holding"), "{mac}");
}

#[test]
fn a_persons_claim_is_drawn_with_its_task() {
    let s = world(|v| claim(v, "uwb-60", "mac:human"));
    for cols in [171, 54] {
        let (text, _) = page(&s, cols, 90, &mut Options::default());
        assert!(text.contains("holds uwb-60"), "{cols}\n{text}");
    }
}

#[test]
fn with_nothing_on_you_the_attention_line_names_the_orchestrator_seen_last() {
    for (mac, build_box, named) in [(5, 1, "build-box:orchestrator"), (1, 5, "mac:orchestrator")] {
        let s = world(|v| {
            let t = task(v, "ops-15");
            t["status"] = json!("open");
            t["blocked"] = Value::Null;
            agent(v, "mac:orchestrator")["last_seen"] = ago(mac);
            agent(v, "build-box:orchestrator")["last_seen"] = ago(build_box);
        });
        let (text, _) = page(&s, 171, 57, &mut Options::default());
        let line = text.lines().nth(1).expect("the attention line");
        assert!(line.contains(&format!("1st responder {named}")), "{line}");
    }
}

/// The attention line on a pane of `cols`, and the ink `name` is in there.
fn attention(s: &Snapshot, cols: u16, name: &str) -> (String, Option<ratatui_core::style::Color>) {
    let (frame, _) = frame(s, cols, 57, &mut Options::default());
    let line: String = (0..cols).map(|x| frame.cells[(x, 1)].symbol()).collect();
    let ink = line.find(name).map(|at| {
        let x = u16::try_from(line[..at].chars().count()).unwrap();
        frame.cells[(x, 1)].fg
    });
    (line.trim_end().to_owned(), ink)
}

/// Wireframe 12's world with `mac:orchestrator` the only one that watches anything,
/// last seen `minutes` ago, and an agent tied to no project seen after it.
fn alone(minutes: i64) -> Snapshot {
    world(|v| {
        for a in v["agents"]["answered"]["agents"].as_array_mut().unwrap() {
            a["watching"] = json!([]);
        }
        let mac = agent(v, "mac:orchestrator");
        // The project of the top item that needs you among them.
        mac["watching"] = json!(["app", "ops"]);
        mac["last_seen"] = ago(minutes);
        agent(v, "mac:scratch-1")["last_seen"] = ago(0);
    })
}

#[test]
fn with_one_orchestrator_the_attention_line_names_it_and_its_age() {
    let theme = Theme::new(Mode::Light);
    for (minutes, age, ink) in [(3, "3m", Ink::Agent), (12, "quiet 12m", Ink::Fg2)] {
        for cols in [171, 130, 100] {
            let (line, shown) = attention(&alone(minutes), cols, "mac:");
            assert!(line.ends_with(&format!(" · {age}")), "{cols}: {line}");
            assert_eq!(shown, Some(theme.cell(ink)), "{cols}: {line}");
            // The age reads in the name's ink.
            let (_, shown) = attention(&alone(minutes), cols, age);
            assert_eq!(shown, Some(theme.cell(ink)), "{cols}: {line}");
            // No other to count, and no project to tell it from another by.
            assert!(!line.contains('+') && !line.contains(" for "), "{line}");
        }
        let (line, _) = attention(&alone(minutes), 171, "mac:");
        let said = format!("1st responder mac:orchestrator · {age}");
        assert!(line.ends_with(&said), "{line}");
    }
}

#[test]
fn with_no_current_orchestrator_the_attention_line_says_how_long_since_one_was_seen() {
    // Only two ended sessions watch anything, both a paused project.
    let s = world(|v| {
        for a in v["agents"]["answered"]["agents"].as_array_mut().unwrap() {
            a["watching"] = json!([]);
        }
        for id in ["mac:alancruz-ad", "mac:alancruz-7f"] {
            agent(v, id)["watching"] = json!(["uwb"]);
        }
        agent(v, "mac:scratch-1")["last_seen"] = ago(0);
    });
    assert_eq!(team(&s).current().count(), 0);
    let (line, _) = attention(&s, 171, "none");
    // The one seen last, three days ago; the other was five.
    assert!(
        line.ends_with("1st responder none current · quiet 3 d"),
        "{line}"
    );
    // No agent watches anything: nobody to name, and no age to give.
    let s = world(|v| {
        for a in v["agents"]["answered"]["agents"].as_array_mut().unwrap() {
            a["watching"] = json!([]);
        }
    });
    let (line, _) = attention(&s, 171, "none");
    assert!(line.ends_with("1st responder none current"), "{line}");
}

#[test]
fn with_several_the_attention_line_names_who_answers_for_what_needs_you() {
    // ops-15 needs you, and ops is build-box's; mac's comes first on the tab.
    let (_, count) = attention(&fixture("agents"), 171, "+1");
    assert_eq!(count, Some(Theme::new(Mode::Light).cell(Ink::Fg3)));
    let (line, _) = attention(&fixture("agents"), 171, "build-box:");
    assert!(
        line.ends_with("1st responder build-box:orchestrator for ops   +1"),
        "{line}"
    );
}

/// Two checks at warn, for the longer `health ok · 2 warn`.
fn warned(v: &mut Value) {
    for check in [0, 1] {
        v["doctor"]["checks"][check]["level"] = json!("warn");
    }
}

#[test]
fn on_a_narrow_pane_the_attention_line_keeps_the_name_over_the_rest() {
    // Something on you, a health warning, and the one orchestrator quiet.
    let mut v = serde_json::to_value(alone(12)).unwrap();
    warned(&mut v);
    let s: Snapshot = serde_json::from_value(v).unwrap();
    let line = |cols| attention(&s, cols, "mac:").0;
    // 100 columns is the narrowest pane the line is drawn on: the text form names
    // nobody there.
    for cols in 100..=171 {
        let line = line(cols);
        assert!(line.contains("health ok · 2 warn"), "{cols}: {line}");
        assert!(line.contains("mac:orchestrator"), "{cols}: {line}");
    }
    assert!(!line(99).contains("mac:orchestrator"), "{}", line(99));
    // The age goes before the name is cut, and `(1 on you)` before the age.
    let at_100 = line(100);
    assert!(at_100.ends_with(" 1st mac:orchestrator"), "{at_100}");
    assert!(!at_100.contains("on you)"), "{at_100}");
    let at_105 = line(105);
    assert!(at_105.ends_with(" 1st mac:orchestrator"), "{at_105}");
    assert!(at_105.contains("(1 on you)"), "{at_105}");
    let at_109 = line(109);
    assert!(at_109.ends_with("mac:orchestrator · quiet 12m"), "{at_109}");
    assert!(!at_109.contains("on you)"), "{at_109}");
    let at_130 = line(130);
    assert!(at_130.ends_with("mac:orchestrator · quiet 12m"), "{at_130}");
    assert!(at_130.contains("(1 on you)"), "{at_130}");
}

#[test]
fn a_name_too_long_for_the_line_is_cut_after_all_else_is_given_up() {
    let s = world(|v| {
        for a in v["agents"]["answered"]["agents"].as_array_mut().unwrap() {
            a["watching"] = json!([]);
        }
        let mac = agent(v, "mac:orchestrator");
        mac["agent"] = json!("mac:orchestrator-of-every-project-on-this-server");
        mac["watching"] = json!(["app", "ops"]);
        mac["last_seen"] = ago(3);
        warned(v);
    });
    let (line, _) = attention(&s, 100, "mac:");
    assert!(line.contains("1st mac:orchestrator-of-"), "{line}");
    assert!(line.ends_with('…'), "{line}");
    assert!(!line.contains("on you)"), "{line}");
}

#[test]
fn a_narrow_pane_keeps_none_current_whole_before_its_age() {
    let s = world(|v| {
        for a in v["agents"]["answered"]["agents"].as_array_mut().unwrap() {
            a["watching"] = json!([]);
        }
        agent(v, "mac:alancruz-ad")["watching"] = json!(["uwb"]);
        warned(v);
    });
    let (line, _) = attention(&s, 100, "none");
    assert!(line.ends_with("1st none current"), "{line}");
    let (line, _) = attention(&s, 102, "none");
    assert!(line.ends_with("1st none current · quiet 5 d"), "{line}");
}

#[test]
fn the_project_the_named_one_answers_for_is_said_only_where_it_all_fits() {
    let s = fixture("agents");
    let mut said = BTreeSet::new();
    for cols in 100..=171 {
        let (line, _) = attention(&s, cols, "+1");
        // The count of the others stays, however narrow.
        assert!(line.ends_with("+1"), "{cols}: {line}");
        let project = line.contains(" for ");
        if project {
            assert!(
                line.contains("build-box:orchestrator for ops "),
                "{cols}: {line}"
            );
        }
        said.insert(project);
    }
    assert_eq!(said.len(), 2, "both with the project and without it");
    let (_, ink) = attention(&s, 171, " for ops");
    assert_eq!(ink, Some(Theme::new(Mode::Light).cell(Ink::Fg2)));
}

#[test]
fn the_count_of_the_others_stays_when_the_name_must_be_cut() {
    let s = world(warned);
    for cols in 100..=110 {
        let (line, _) = attention(&s, cols, "+1");
        assert!(line.ends_with(" +1"), "{cols}: {line}");
    }
    let (line, _) = attention(&s, 100, "+1");
    assert!(line.ends_with("… +1"), "{line}");
}

#[test]
fn a_live_orchestrator_with_no_active_work_is_current() {
    // It watches the paused project alone.
    let s = world(|v| agent(v, "mac:alancruz-ad")["last_seen"] = ago(1));
    assert!(places(&team(&s), "mac:alancruz-ad").contains(&"current".to_owned()));
}

#[test]
fn an_idle_worker_run_by_hand_says_the_idle_count_leaves_it_out() {
    const SAID: &str = "no launcher, not in the idle count";
    let (launched, _) = page(&fixture("agents"), 171, 70, &mut Options::default());
    assert!(!launched.contains(SAID), "{launched}");
    let s = world(|v| agent(v, "mac:app-onboard")["launcher"] = Value::Null);
    assert_eq!(places(&team(&s), "mac:app-onboard"), ["app idle"]);
    assert_eq!(overview_idle(&s), "1");
    for cols in [171, 54] {
        let (text, _) = page(&s, cols, 90, &mut Options::default());
        assert!(text.contains("idle 1 "), "{cols}\n{text}");
        assert!(text.contains(SAID), "{cols}\n{text}");
    }
    // Where the note doesn't fit one line it wraps, so what it says is all there.
    let (text, _) = page(&s, 100, 90, &mut Options::default());
    let right: Vec<&str> = text
        .lines()
        .filter_map(|l| l.split_once('│'))
        .map(|(_, r)| r.trim())
        .collect();
    let at = right
        .windows(2)
        .find(|w| w[0].contains("no claim") && w.concat().contains("launcher"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(!at[0].contains(SAID), "one line: {text}");
    assert!(at.join(" ").contains(SAID), "{text}");
    // Finished, it isn't read as idle: nothing to explain.
    let s = world(|v| agent(v, "mac:app-search")["launcher"] = Value::Null);
    let mut open = Options {
        expand: true,
        ..Options::default()
    };
    for cols in [171, 54] {
        let (text, _) = page(&s, cols, 90, &mut open);
        assert!(!text.contains(SAID), "{cols}\n{text}");
    }
}

#[test]
fn the_footer_counts_on_a_machine_no_untied_agent_that_is_quiet_or_unlaunched() {
    let s = world(|v| {
        // A launched worker under no project, quiet; beside it one nobody launched.
        task(v, "app-38")["last_claim"]["agent"] = json!("mac:app-login");
        agent(v, "mac:app-onboard")["last_seen"] = ago(30);
        agent(v, "mac:scratch-1")["last_seen"] = ago(0);
    });
    assert_eq!(untied(&team(&s)), ["mac:app-onboard", "mac:scratch-1"]);
    let (text, _) = page(&s, 171, 70, &mut Options::default());
    assert!(text.contains("on build-box 5, on mac 4"), "{text}");
}

#[test]
fn the_left_column_scrolls_back_to_the_row_the_keys_select() {
    let s = fixture("agents");
    let mut options = Options::default();
    for (row, shown) in [(1, "build-box:orchestrator"), (0, "ORCHESTRATORS")] {
        options.left_from = u16::MAX;
        options.selected = Some(row);
        options.follow = true;
        // Short enough that the column's end shows neither.
        let (text, _) = page(&s, 171, 24, &mut options);
        let left = left_of(&text);
        assert!(left.contains('›') && left.contains(shown), "{row}\n{left}");
    }
    // The first row brings back the head above it.
    assert_eq!(options.left_from, 0);
}

#[test]
fn an_agent_with_two_rows_keeps_the_nearer_one_selected() {
    let s = world(|v| claim(v, "ops-60", "mac:pr212-audit"));
    let mut options = Options::default();
    let (_, drawn) = page(&s, 171, 70, &mut options);
    let at: Vec<usize> = (0..drawn.rows.len())
        .filter(|&i| drawn.rows[i].name() == "pr212-audit")
        .collect();
    assert_eq!(at.len(), 2);
    for &row in &at {
        options.selected = Some(row);
        options.agent = Some(drawn.rows[row].clone());
        options.follow = false;
        page(&s, 171, 70, &mut options);
        assert_eq!(options.selected, Some(row));
    }
}

#[test]
fn a_retired_agent_is_not_on_the_tab() {
    for id in ["mac:app-login", "mac:scratch-1", "mac:orchestrator"] {
        // Its claim would still place its holder, so none is left to it.
        let s = world(|v| {
            agent(v, id)["retired_at"] = ago(1);
            let t = task(v, "app-41");
            t["status"] = json!("open");
            t["claim"] = Value::Null;
        });
        assert_eq!(places(&team(&s), id), [""; 0], "{id}");
    }
}

#[test]
fn grouped_by_orchestrator_the_projects_under_none_have_a_head() {
    // Nobody watches web, which build-box's and mac's sessions would answer for.
    let s = world(|v| {
        agent(v, "mac:orchestrator")["watching"] = json!(["app"]);
        agent(v, "build-box:orchestrator")["watching"] = json!(["ops"]);
    });
    for cols in [171, 54] {
        let mut options = Options {
            group: Group::Orchestrator,
            ..Options::default()
        };
        let (text, _) = page(&s, cols, 90, &mut options);
        let at = |said: &str| {
            text.find(said)
                .unwrap_or_else(|| panic!("{cols}: no {said:?} in\n{text}"))
        };
        assert!(at("no current orchestrator is 1st:") < at("WEB  1st"));
    }
    // Without what each watches, whether one is 1st isn't known.
    let s = world(|v| {
        for a in v["agents"]["answered"]["agents"].as_array_mut().unwrap() {
            a.as_object_mut().unwrap().remove("watching");
            a.as_object_mut().unwrap().remove("watching_every_project");
        }
    });
    for cols in [171, 54] {
        let mut options = Options {
            group: Group::Orchestrator,
            ..Options::default()
        };
        let (text, _) = page(&s, cols, 90, &mut options);
        assert!(text.contains("1st responder not known:"), "{cols}\n{text}");
        assert!(!text.contains("no current orchestrator"), "{cols}\n{text}");
    }
}

#[test]
fn a_quiet_orchestrators_group_head_is_gray() {
    // Quiet, but current: ops has active work.
    let s = world(|v| agent(v, "build-box:orchestrator")["last_seen"] = ago(30));
    let theme = Theme::new(Mode::Light);
    for cols in [171, 54] {
        let mut options = Options {
            group: Group::Orchestrator,
            ..Options::default()
        };
        let (frame, _) = frame(&s, cols, 90, &mut options);
        let area = frame.cells.area;
        // The head's first cell: right of the wide form's rule, or at the narrow
        // form's edge.
        let ink = |name: &str| {
            (0..area.height)
                .find_map(|y| {
                    let line: String = (0..area.width)
                        .map(|x| frame.cells[(x, y)].symbol())
                        .collect();
                    let at = if cols >= 100 {
                        line.find(&format!("│ {name}"))
                            .map(|at| line[..at].chars().count() + 2)
                    } else {
                        line.starts_with(&format!(" {name}")).then_some(1)
                    }?;
                    Some(frame.cells[(u16::try_from(at).unwrap(), y)].fg)
                })
                .unwrap_or_else(|| panic!("{cols}: no head for {name}"))
        };
        assert_eq!(ink("mac:orchestrator"), theme.cell(Ink::Agent), "{cols}");
        assert_eq!(
            ink("build-box:orchestrator"),
            theme.cell(Ink::Fg2),
            "{cols}"
        );
    }
}

#[test]
fn the_folds_open_and_the_groupings_regroup() {
    let s = fixture("agents");
    let mut open = Options {
        expand: true,
        ..Options::default()
    };
    let (text, drawn) = page(&s, 171, 90, &mut open);
    for said in [
        "+ 3 other sessions  e",
        "○ mac:alancruz-ad",
        "no claim · last held app-33, closed done Dec 12",
        "UWB  1st mac:alancruz-ad  quiet 5 d",
    ] {
        assert!(text.contains(said), "no {said:?} in\n{text}");
    }
    assert!(!text.contains("finished · mac:app-search"), "{text}");
    assert!(
        drawn.rows.iter().any(|a| a.name() == "app-search"),
        "an open fold's rows can be selected"
    );
    let grouped = |group| {
        let mut options = Options {
            group,
            ..Options::default()
        };
        page(&s, 171, 70, &mut options).0
    };
    let by_machine = grouped(Group::Machine);
    for said in [
        "grouped by machine",
        "BUILD-BOX",
        "4 holding · 1 idle · 1 finished",
        "at @agents?group=machine",
    ] {
        assert!(by_machine.contains(said), "no {said:?} in\n{by_machine}");
    }
    let by_orchestrator = grouped(Group::Orchestrator);
    let at = |said: &str| {
        by_orchestrator
            .find(said)
            .unwrap_or_else(|| panic!("no {said:?} in\n{by_orchestrator}"))
    };
    assert!(at("mac:orchestrator  its projects") < at("APP  1st"));
    assert!(at("APP  1st") < at("build-box:orchestrator  its projects"));
    assert!(at("build-box:orchestrator  its projects") < at("OPS  1st"));
    for group in [Group::Machine, Group::Orchestrator] {
        let mut options = Options {
            group,
            ..Options::default()
        };
        let (narrow, _) = page(&s, 54, 90, &mut options);
        assert!(narrow.contains("app-login"), "{narrow}");
        assert!(narrow.contains(group.address()), "{narrow}");
    }
}

#[test]
fn the_selected_row_is_scrolled_into_view_and_opens_its_agent() {
    let s = fixture("agents");
    for cols in [120, 54] {
        let mut options = Options::default();
        let (_, drawn) = page(&s, cols, 24, &mut options);
        assert!(drawn.most > 0, "{cols}: the lines overflow 24 rows");
        // Every row can be reached: it is shown, marked and clickable.
        for (row, agent) in drawn.rows.iter().enumerate() {
            options.selected = Some(row);
            options.follow = true;
            let (frame, _) = frame(&s, cols, 24, &mut options);
            let (text, _) = page(&s, cols, 24, &mut options);
            assert!(text.contains('›'), "{cols}: row {row} {agent}\n{text}");
            assert!(
                frame
                    .hot
                    .iter()
                    .any(|(_, t)| matches!(t, Target::Agent(a) if a == agent)),
                "{cols}: row {row} {agent}"
            );
        }
    }
}

#[test]
fn the_tab_draws_at_any_size() {
    for name in ["agents", "needs-you", "cannot-vouch", "graph"] {
        let s = fixture(name);
        let model = Model::new(&s, s.taken_at, TimeZone::UTC);
        for (cols, rows) in [
            (0, 0),
            (1, 1),
            (20, 3),
            (54, 12),
            (99, 40),
            (100, 6),
            (101, 57),
            (130, 50),
            (171, 57),
            (400, 200),
        ] {
            for (expand, from, group) in [
                (false, 0, Group::Project),
                (true, u16::MAX, Group::Machine),
                (true, 7, Group::Orchestrator),
            ] {
                let mut options = Options {
                    group,
                    expand,
                    from,
                    selected: Some(3),
                    follow: true,
                    left_from: from,
                    ..Options::default()
                };
                for pixels in [Pixels::Drawn, Pixels::TextOnly] {
                    let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Dark), pixels);
                    draw_with(&model, &mut canvas, Screen::Agents, &mut options);
                    let frame = canvas.finish();
                    for mark in &frame.marks {
                        assert_eq!(frame.cells.area.intersection(mark.area), mark.area);
                    }
                }
            }
        }
    }
}
