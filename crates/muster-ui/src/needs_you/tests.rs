use std::slice;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use muster_api::{DoctorReport, TaskView};
use serde_json::{Value, json};

use super::{Change, MOST, NeedsYou, Pane, Record, TITLE_BYTES, Why};

const PATIENCE: Duration = Duration::from_secs(90);

fn task(n: usize, more: &Value) -> TaskView {
    let t0 = "2026-12-25T00:00:00Z";
    let mut task = json!({
        "schema": "muster.task/1", "id": format!("app-{n}"), "title": format!("task {n}"),
        "body": "", "kind": "task", "priority": 2, "status": "open", "labels": [],
        "acceptance": [], "files": [], "claim_epoch": 0, "rev": 1,
        "created_at": t0, "updated_at": t0
    });
    for (key, value) in more.as_object().expect("fields") {
        task[key] = value.clone();
    }
    serde_json::from_value(task).expect("a task")
}

fn blocked(n: usize, on: &str, reason: &str) -> TaskView {
    let since = Timestamp::from_second(1_000_000 + i64::try_from(n).unwrap()).unwrap();
    task(
        n,
        &json!({"status": "blocked", "blocked": {"reason": reason, "on": on, "since": since}}),
    )
}

fn question(n: u32, to: &str, text: &str, answer: Option<&str>) -> Value {
    let mut q = json!({"n": n, "question": text, "options": [], "to": to, "by": "mac:w-1",
        "at": "2026-12-25T00:00:00Z"});
    if let Some(answer) = answer {
        q["answer"] = json!(answer);
    }
    q
}

fn doctor(checks: &[(&str, &str, &str)]) -> DoctorReport {
    let checks: Vec<Value> = checks
        .iter()
        .map(|(check, level, detail)| json!({"check": check, "level": level, "detail": detail}))
        .collect();
    serde_json::from_value(json!({ "checks": checks })).expect("a report")
}

/// The changes as `+id msg` and `-id`, the root left out.
fn said(changes: &[Change]) -> Vec<String> {
    let id = |r: &Record| r.id.strip_prefix("muster/").expect("under it").to_owned();
    changes
        .iter()
        .filter_map(|c| match c {
            Change::Report(r) => Some(format!("+{} {}", id(r), r.msg)),
            Change::Clear(r) => Some(format!("-{}", id(r))),
            Change::Overall { .. } => None,
        })
        .collect()
}

/// The program's own record as `changes` leave it: `!` for news, its state and its message.
fn overall(changes: &[Change]) -> Option<String> {
    let mut all = changes.iter().filter_map(|c| match c {
        Change::Overall { record, news } => Some((record, news)),
        _ => None,
    });
    let (record, news) = all.next()?;
    assert!(all.next().is_none(), "one at most: {changes:?}");
    assert!(matches!(changes.last(), Some(Change::Overall { .. })));
    let head = if *news { "!" } else { "" };
    Some(record.as_ref().map_or_else(
        || format!("{head}over"),
        |r| {
            assert_eq!(r.id, "");
            let state = match r.why {
                Why::Waits => "waits",
                Why::Failed => "failed",
            };
            format!("{head}{state} {}: {}", r.subject, r.msg)
        },
    ))
}

struct Rig {
    needs_you: NeedsYou,
    start: Instant,
}

impl Rig {
    fn new() -> Self {
        let start = Instant::now();
        Self {
            needs_you: NeedsYou::new(start, PATIENCE),
            start,
        }
    }

    fn tasks(&mut self, tasks: &[TaskView]) -> Vec<String> {
        let changes = self
            .needs_you
            .read(Ok(tasks.to_vec()), Ok(doctor(&[])), self.start);
        said(&changes)
    }

    fn checks(&mut self, checks: &[(&str, &str, &str)]) -> Vec<String> {
        said(
            &self
                .needs_you
                .read(Ok(vec![]), Ok(doctor(checks)), self.start),
        )
    }

    fn unanswered(&mut self, after: u64) -> Vec<String> {
        let at = self.start + Duration::from_secs(after);
        let gone = || "can't reach it".to_owned();
        said(&self.needs_you.read(Err(gone()), Err(gone()), at))
    }
}

/// Each task that waits on a person has its own record, sent once, sent again only when it asks
/// something else, and cleared without touching the others.
#[test]
fn a_record_is_reported_once_and_cleared_on_its_own() {
    let mut rig = Rig::new();
    let (one, two) = (
        blocked(1, "person", "which?"),
        blocked(2, "person", "when?"),
    );
    let on_others = [blocked(3, "external", "CI"), blocked(4, "task", "an issue")];
    let mut board = vec![one, two.clone(), task(5, &json!({}))];
    board.extend(on_others);
    assert_eq!(
        rig.tasks(&board),
        ["+task/app-1 which?", "+task/app-2 when?"]
    );
    assert_eq!(rig.tasks(&board), [""; 0], "no heartbeat");
    board[0] = blocked(1, "person", "which one?");
    assert_eq!(rig.tasks(&board), ["+task/app-1 which one?"]);
    board[0].title = task(9, &json!({})).title;
    assert_eq!(rig.tasks(&board), ["+task/app-1 which one?"], "a new title");
    assert_eq!(
        rig.needs_you.told["muster/task/app-1"].title,
        "app-1 task 9"
    );
    board[0] = task(1, &json!({}));
    assert_eq!(rig.tasks(&board), ["-task/app-1"]);
    assert_eq!(rig.tasks(&[]), ["-task/app-2"]);
    assert_eq!(rig.tasks(&[two]), ["+task/app-2 when?"], "it can come back");
}

/// The program's own record sums up the rest, since Rex notifies for that one alone: news when
/// something else needs you or asks something else, and not when one of several is over.
#[test]
fn the_programs_own_record_sums_up_the_rest() {
    let mut rig = Rig::new();
    let mut read = |tasks: &[TaskView], checks: &[(&str, &str, &str)]| {
        let changes = rig
            .needs_you
            .read(Ok(tasks.to_vec()), Ok(doctor(checks)), rig.start);
        overall(&changes)
    };
    let (one, two) = (
        blocked(1, "person", "which?"),
        blocked(2, "person", "when?"),
    );
    let both = [one.clone(), two.clone()];
    let export = [("hourly_export", "fail", "7 h old")];
    let is = |text: &str| Some(text.to_owned());
    assert_eq!(read(&[], &[]), None);
    assert_eq!(read(slice::from_ref(&one), &[]), is("!waits app-1: which?"));
    assert_eq!(read(&both, &[]), is("!waits 2 need you: app-1, app-2"));
    assert_eq!(read(&both, &export), None);
    assert_eq!(
        read(&both, &export),
        is("!failed 3 need you: hourly_export failed, app-1, app-2")
    );
    let other = [blocked(1, "person", "which one?"), two.clone()];
    assert_eq!(
        read(&other, &export),
        is("!failed 3 need you: hourly_export failed, app-1, app-2"),
        "the same words, but one asks something else"
    );
    assert_eq!(
        read(slice::from_ref(&two), &export),
        is("failed 2 need you: hourly_export failed, app-2")
    );
    assert_eq!(read(slice::from_ref(&two), &[]), None);
    assert_eq!(read(slice::from_ref(&two), &[]), is("waits app-2: when?"));
    assert_eq!(read(&[], &[]), is("over"));
    assert_eq!(read(&[], &[]), None);
}

/// News is something asked that wasn't before: not the block that a question caused, once the
/// question is answered, nor what is left of several, nor a new title.
#[test]
fn an_answer_is_no_news() {
    let mut rig = Rig::new();
    let mut read = |task: TaskView| {
        let changes = rig
            .needs_you
            .read(Ok(vec![task]), Ok(doctor(&[])), rig.start);
        overall(&changes)
    };
    let ask = |all: &[Value]| rig_task(&json!({ "decisions": all }));
    let stuck = |all: &[Value]| {
        rig_task(&json!({"status": "blocked", "decisions": all,
            "blocked": {"reason": "see 1", "on": "person", "since": "2026-12-25T01:00:00Z"}}))
    };
    let (first, second) = (
        question(1, "person", "red?", None),
        question(2, "person", "blue?", None),
    );
    let answered = question(1, "person", "red?", Some("yes"));
    let is = |text: &str| Some(text.to_owned());
    assert_eq!(read(ask(slice::from_ref(&first))), is("!waits app-1: red?"));
    assert_eq!(read(stuck(slice::from_ref(&first))), None);
    assert_eq!(
        read(stuck(slice::from_ref(&answered))),
        is("waits app-1: see 1")
    );
    assert_eq!(read(ask(slice::from_ref(&answered))), is("over"));
    assert_eq!(
        read(stuck(slice::from_ref(&answered))),
        is("!waits app-1: see 1"),
        "blocked again"
    );
    let mut later = stuck(slice::from_ref(&answered));
    let since = later.blocked.as_ref().unwrap().since;
    later.blocked.as_mut().unwrap().since = since + Duration::from_secs(60);
    assert_eq!(
        read(later),
        is("!waits app-1: see 1"),
        "and again, between two reads"
    );
    let both = [first, second.clone()];
    assert_eq!(read(ask(&both)), is("!waits app-1: (2 questions) red?"));
    assert_eq!(
        read(ask(&[answered.clone(), second.clone()])),
        is("waits app-1: blue?")
    );
    let mut renamed = ask(&[answered, second]);
    renamed.title = serde_json::from_value(json!("another")).unwrap();
    assert_eq!(read(renamed), is("waits app-1: blue?"));
}

/// Each question of each task is news by itself, one addressed to an agent and a block on something
/// else are none, and a server that was away and is back asks nothing again.
#[test]
fn only_what_is_newly_asked_of_you_is_news() {
    let mut rig = Rig::new();
    let mut read = |tasks: Result<&[TaskView], &str>| {
        let tasks = tasks.map(<[TaskView]>::to_vec).map_err(str::to_owned);
        let changes = rig.needs_you.read(tasks, Ok(doctor(&[])), rig.start);
        overall(&changes)
    };
    let is = |text: &str| Some(text.to_owned());
    let ask = |n: usize, all: &[Value]| task(n, &json!({ "decisions": all }));
    let first = question(1, "person", "red?", None);
    let mut board = vec![
        ask(1, &[question(1, "mac:orch", "ok?", None)]),
        blocked(2, "external", "CI"),
    ];
    assert_eq!(read(Ok(&board)), None, "not asked of you");
    board[0] = ask(1, slice::from_ref(&first));
    assert_eq!(read(Ok(&board)), is("!waits app-1: red?"));
    board[0] = ask(1, &[first.clone(), question(2, "person", "blue?", None)]);
    assert_eq!(read(Ok(&board)), is("!waits app-1: (2 questions) red?"));
    board[1] = ask(2, &[first]);
    assert_eq!(read(Ok(&board)), is("!waits 2 need you: app-1, app-2"));
    assert_eq!(read(Err("away")), None);
    assert_eq!(read(Ok(&board)), None, "back, with nothing new");
}

/// What is asked is news whatever else is so: a question to an agent open beside it, the same words
/// as before, a closed task, checks that can't be read; and so is silence after another failure.
#[test]
fn what_else_is_so_hides_no_news() {
    let mut rig = Rig::new();
    let export = || Ok(doctor(&[("hourly_export", "fail", "7 h old")]));
    let away = || Err("away".to_owned());
    let mut read = |tasks: Result<&[TaskView], String>, doctor, after| {
        let at = rig.start + Duration::from_secs(after);
        overall(
            &rig.needs_you
                .read(tasks.map(<[TaskView]>::to_vec), doctor, at),
        )
    };
    let is = |text: &str| Some(text.to_owned());
    let stuck = |n| {
        task(
            n,
            &json!({"status": "blocked", "decisions": [question(1, "mac:orch", "ok?", None)],
                "blocked": {"reason": "log in", "on": "person", "since": "2026-12-25T01:00:00Z"}}),
        )
    };
    let mut board = vec![stuck(1)];
    assert_eq!(read(Ok(&board), away(), 0), is("!waits app-1: log in"));
    board.push(stuck(2));
    let two = is("!waits 2 need you: app-1, app-2");
    assert_eq!(read(Ok(&board), away(), 0), two, "at the same time");
    assert_eq!(read(Ok(&board), away(), 0), None);
    board.truncate(1);
    let first = question(1, "person", "red?", None);
    board[0] = task(1, &json!({ "decisions": [first] }));
    assert_eq!(read(Ok(&board), away(), 0), is("!waits app-1: red?"));
    let answered = question(1, "person", "red?", Some("yes"));
    let again = question(2, "person", "red?", None);
    board[0] = task(1, &json!({ "decisions": [answered, again] }));
    assert_eq!(read(Ok(&board), away(), 0), is("!waits app-1: red?"));
    let closed = json!({"status": "closed", "outcome": "done",
        "decisions": [question(1, "person", "blue?", None)]});
    board.push(task(2, &closed));
    assert_eq!(read(Ok(&board), export(), 0), two);
    assert_eq!(
        read(Ok(&board), export(), 0),
        is("!failed 3 need you: hourly_export failed, app-1, app-2")
    );
    assert_eq!(
        read(Err("away".to_owned()), away(), 91),
        is("!failed 4 need you: Muster doesn't answer, hourly_export failed, app-1, app-2")
    );
}

/// Past the limit a new task is news though it has no record of its own, and one that gets its
/// own when another is over is not.
#[test]
fn past_the_limit_what_is_new_is_news() {
    let mut rig = Rig::new();
    let board: Vec<TaskView> = (1..=MOST + 3).map(|n| blocked(n, "person", "?")).collect();
    let mut read = |tasks: &[TaskView]| {
        let changes = rig
            .needs_you
            .read(Ok(tasks.to_vec()), Ok(doctor(&[])), rig.start);
        let said = overall(&changes).expect("it changed");
        assert!(said.len() < 256, "{said}");
        said.split(':').next().unwrap().to_owned()
    };
    assert_eq!(read(&board[..=MOST]), "!waits 64 need you");
    assert_eq!(read(&board[..MOST + 2]), "!waits 65 need you");
    assert_eq!(read(&board), "!waits 66 need you");
    assert_eq!(read(&board[1..]), "waits 65 need you");
    assert_eq!(read(&board[3..]), "waits 63 need you");
}

/// A decision counts while it is open and addressed to a person, whatever the task's status.
#[test]
fn an_open_decision_for_a_person_is_a_task_that_waits() {
    let mut rig = Rig::new();
    let with = |more: &Value| rig_task(more);
    let ask = |all: &[Value]| with(&json!({ "decisions": all }));
    let (first, second) = (
        question(1, "person", "red?", None),
        question(2, "person", "blue?", None),
    );
    assert_eq!(
        rig.tasks(&[ask(&[question(1, "mac:orch", "ok?", None)])]),
        [""; 0]
    );
    assert_eq!(
        rig.tasks(&[ask(&[first, second.clone()])]),
        ["+task/app-1 (2 questions) red?"]
    );
    let answered = question(1, "person", "red?", Some("yes"));
    assert_eq!(
        rig.tasks(&[ask(&[answered.clone(), second.clone()])]),
        ["+task/app-1 blue?"]
    );
    // The worker that waits for the answer blocks its task: still one record, the question's.
    let both = with(&json!({
        "status": "blocked", "decisions": [answered.clone(), second.clone()],
        "blocked": {"reason": "see 2", "on": "person", "since": "2026-12-25T01:00:00Z"}
    }));
    assert_eq!(rig.tasks(&[both]), [""; 0]);
    let closed = with(&json!({"status": "closed", "outcome": "done",
        "decisions": [answered.clone(), second]}));
    assert_eq!(rig.tasks(&[closed]), [""; 0], "a closed task still asks");
    assert_eq!(rig.tasks(&[ask(&[answered])]), ["-task/app-1"]);
}

fn rig_task(more: &Value) -> TaskView {
    task(1, more)
}

/// A check needs you once two of three reads found it failed, and until two in a row didn't. A
/// warning doesn't, and a detail that changes isn't news.
#[test]
fn a_failed_check_is_an_error_until_it_recovers() {
    let mut rig = Rig::new();
    let export = |level, detail| [("hourly_export", level, detail)];
    assert_eq!(rig.checks(&export("fail", "7 h old")), [""; 0], "one read");
    assert_eq!(rig.checks(&export("ok", "")), [""; 0]);
    assert_eq!(
        rig.checks(&export("fail", "7 h old")),
        ["+health/hourly_export 7 h old"]
    );
    assert_eq!(rig.checks(&export("fail", "8 h old")), [""; 0]);
    assert_eq!(rig.checks(&export("warn", "3 h old")), [""; 0], "one read");
    assert_eq!(
        rig.checks(&export("warn", "3 h old")),
        ["-health/hourly_export"]
    );
    // One this build doesn't know, by a name an id can't hold; then the server drops it.
    let odd = [("new check/é", "fail", "bad")];
    assert_eq!(rig.checks(&odd), [""; 0]);
    assert_eq!(rig.checks(&odd), ["+health/new-check-- bad"]);
    assert_eq!(rig.checks(&[]), [""; 0]);
    assert_eq!(rig.checks(&[]), ["-health/new-check--"]);
    // Two that an id can't tell apart are one, not each other's news at every read.
    let alike = [("new check", "fail", "a"), ("new-check", "fail", "b")];
    assert_eq!(rig.checks(&alike), [""; 0]);
    assert_eq!(rig.checks(&alike), ["+health/new-check b"]);
    assert_eq!(rig.checks(&alike), [""; 0]);
}

/// A server that stops answering clears nothing, and is an error of its own past the patience.
#[test]
fn a_silent_server_keeps_the_records_and_becomes_one() {
    let mut rig = Rig::new();
    let board = [blocked(1, "person", "which?")];
    assert_eq!(rig.tasks(&board).len(), 1);
    assert_eq!(rig.unanswered(60), [""; 0]);
    assert_eq!(rig.unanswered(91), ["+server can't reach it"]);
    assert_eq!(rig.unanswered(900), [""; 0]);
    assert_eq!(rig.tasks(&board), ["-server"]);
}

/// No more records than every terminal keeps: the longest waiting, and one that counts the rest.
#[test]
fn past_the_limit_one_record_counts_the_rest() {
    let mut rig = Rig::new();
    let mut board: Vec<TaskView> = (1..=MOST).map(|n| blocked(n, "person", "?")).collect();
    assert_eq!(rig.tasks(&board).len(), MOST);
    assert_eq!(rig.needs_you.told(), MOST);
    board.push(blocked(MOST + 1, "person", "?"));
    let said = rig.tasks(&board);
    assert_eq!(
        said,
        [
            "-task/app-63",
            "+more muster list --json has every task's block and decisions"
        ]
    );
    assert_eq!(rig.needs_you.told(), MOST);
    let more = &rig.needs_you.told["muster/more"];
    assert_eq!(more.title, "2 more need you");
    // One answered makes room: every task has its own again.
    board.remove(0);
    let said = rig.tasks(&board);
    assert_eq!(
        said,
        ["-more", "-task/app-1", "+task/app-63 ?", "+task/app-64 ?"]
    );
}

/// The bytes, by the protocol's rules: no control character or `;` from a task gets in, and the
/// title and the message stay inside their limits.
#[test]
fn a_report_is_one_the_protocol_takes() {
    let record = Record::new(
        "task/app-1",
        Why::Waits,
        "app-1 é",
        "app-1",
        "a;b:\n\u{1b}]0;x\u{7}\u{9b}c",
    );
    let title = B64.encode("app-1 é");
    let msg = B64.encode("app-1: a;b: ]0;xc");
    assert_eq!(
        record.report(),
        format!(
            "\u{1b}]7501;app=muster:id=muster/task/app-1:state=blocked:kind=question:\
             title={title}:msg={msg}\u{1b}\\"
        )
    );
    // Nor one that would show the rest of its line backwards.
    let turned = Record::new(
        "health/x",
        Why::Failed,
        "a\u{202e}b",
        "x",
        "c\u{2066}d\u{2069}",
    );
    assert_eq!((turned.title.as_str(), turned.msg.as_str()), ("ab", "cd"));
    // Nor a lone mark of direction; the letters and joiners of such a script stay.
    let marked = Record::new(
        "health/x",
        Why::Failed,
        "\u{200f}שלום\u{200e} a",
        "x",
        "\u{61c}مرحبا می\u{200c}خواهم",
    );
    assert_eq!(
        (marked.title.as_str(), marked.msg.as_str()),
        ("שלום a", "مرحبا می\u{200c}خواهم")
    );
    let long = "🦀".repeat(3000);
    let record = Record::new("health/x", Why::Failed, &long, &long, &long);
    assert!(record.title.len() <= TITLE_BYTES && record.title.ends_with("🦀…"));
    assert!(record.subject.len() + 2 + record.msg.len() <= 2048);
    assert!(record.report().contains(":state=error:title="));
}

/// Only a terminal is sent the reports; a pipe gets the lines.
#[test]
fn a_pipe_gets_the_lines_alone() {
    let changes = [
        Change::Report(Record::new(
            "task/app-1",
            Why::Waits,
            "app-1 one",
            "app-1",
            "which?",
        )),
        Change::Report(Record::new("health/x", Why::Failed, "x failed", "x", "bad")),
        Change::Clear(Record::new("health/x", Why::Failed, "x failed", "x", "bad")),
        Change::Overall {
            record: Record::overall(&[Record::new("a", Why::Waits, "b", "b", "c")], 1),
            news: true,
        },
        Change::Overall {
            record: None,
            news: false,
        },
    ];
    let told = |terminal| {
        let mut pane = Pane {
            out: Vec::new(),
            terminal,
            tz: TimeZone::UTC,
        };
        pane.clear_all().unwrap();
        pane.tell(&changes, Timestamp::UNIX_EPOCH).unwrap();
        String::from_utf8(pane.out).unwrap()
    };
    assert_eq!(
        told(false),
        "00:00 needs you: app-1 one | which?\n00:00 x failed | bad\n00:00 over: x failed\n"
    );
    let sent = told(true);
    let clear_all = "\u{1b}]7501;app=muster:state=clear\u{1b}\\";
    assert!(sent.starts_with(clear_all) && sent.ends_with(clear_all));
    // The state changes in between, or Rex wouldn't notify of a second thing.
    let news = "\u{1b}]7501;app=muster:state=idle\u{1b}\\\
                \u{1b}]7501;app=muster:state=blocked:kind=question:title=";
    assert!(sent.contains(news), "{sent:?}");
    assert_eq!(sent.matches("\u{1b}]7501;").count(), 7, "{sent:?}");
}

/// What the pane tells of is what the overview's queue has: one rule, whatever the board.
#[test]
fn the_pane_and_the_queue_have_the_same_tasks() {
    let fixture = include_str!("../../tests/fixtures/procedures.json");
    let mut s: crate::snapshot::Snapshot = serde_json::from_str(fixture).expect("the fixture");
    let ask = |to: &str, answer| json!({"decisions": [question(1, to, "Which?", answer)]});
    let mut closed = ask("person", None);
    closed["status"] = json!("closed");
    closed["outcome"] = json!("done");
    s.tasks.extend([
        task(1, &closed),
        task(2, &ask("person", Some("this"))),
        task(3, &ask("mac:w-1", None)),
        blocked(4, "person", "a tape measure"),
        blocked(5, "external", "a parcel"),
    ]);
    let model = crate::model::Model::new(&s, s.taken_at, TimeZone::UTC);
    let mut queue: Vec<_> = model.needs_you.iter().map(|n| n.id.to_string()).collect();
    let mut pane: Vec<_> = super::waiting(&s.tasks)
        .into_iter()
        .map(|r| r.subject)
        .collect();
    queue.sort();
    pane.sort();
    assert_eq!(queue, pane);
    assert_eq!(pane.len(), 6, "{pane:?}");
}
