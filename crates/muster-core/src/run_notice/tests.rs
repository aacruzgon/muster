use serde_json::json;

use super::*;
use crate::event::{Actor, EventTask, HistoryPosition};
use crate::ids::EventId;
use crate::notice::NoticeNumber;
use crate::notify::summary;
use crate::task::Revision;

const HEAD: &str = "3f2a1c9d3f2a1c9d3f2a1c9d3f2a1c9d3f2a1c9d";

fn agent(s: &str) -> AgentId {
    s.parse().unwrap()
}

fn now() -> Timestamp {
    "2026-12-23T12:00:00Z".parse().unwrap()
}

fn entry(verb: EventVerb, before: Json, after: Json) -> HistoryEntry {
    HistoryEntry {
        id: EventId::new("ev1").unwrap(),
        task: Some(EventTask {
            id: "uwb-1".parse().unwrap(),
            position: HistoryPosition {
                task_rev: Revision::FIRST,
                seq: 0,
            },
        }),
        actor: Actor::Agent(agent("mac:orch")),
        verb,
        before: (!before.is_null()).then_some(before),
        after: (!after.is_null()).then_some(after),
        at: now(),
    }
}

fn definition() -> ProcedureDef {
    serde_json::from_value(json!({"name": "pr", "step": [
        {"name": "build", "kind": "work", "next": "ci"},
        {"name": "ci", "kind": "check", "by": "anyone", "next": "audit", "on_fail": "build"},
        {"name": "audit", "kind": "task", "task": {"title": "Audit", "body": "Look."}, "next": "decisions",
         "on_fail": "build"},
        {"name": "decisions", "kind": "decision", "next": "polish", "on_fail": "build"},
        {"name": "polish", "kind": "work", "on_fail": "build"}]}))
    .unwrap()
}

/// `mac:orch` hears every kind a subscription may name.
fn everyone() -> Vec<Subscription> {
    vec![Subscription {
        agent: agent("mac:orch"),
        project: None,
        notices: NoticeKind::SUBSCRIBER.into(),
        expires_at: None,
    }]
}

/// A run's event from one step to another, both in round 1 unless `more` says otherwise.
fn moved(verb: EventVerb, from: &str, to: &str, more: (Json, Json)) -> HistoryEntry {
    let mut before = json!({});
    if from != to {
        before["step"] = json!(from);
    }
    let mut after = json!({"step": to, "round": 1, "ended": null});
    for (side, more) in [(&mut before, more.0), (&mut after, more.1)] {
        let more = more.as_object().cloned().unwrap_or_default();
        side.as_object_mut().unwrap().extend(more);
    }
    entry(verb, before, after)
}

struct Case {
    entry: HistoryEntry,
    last: bool,
    /// Where the commit found the run.
    origin: Option<String>,
    back: Option<Back>,
    holder: Option<&'static str>,
    voided_holder: Option<&'static str>,
    asks: BTreeSet<u32>,
    ready: bool,
}

impl Case {
    fn of(entry: HistoryEntry) -> Self {
        Self {
            origin: RunMove::of(&entry).unwrap().origin().map(str::to_owned),
            entry,
            last: true,
            back: None,
            holder: None,
            voided_holder: None,
            asks: BTreeSet::new(),
            ready: false,
        }
    }

    /// Who is told what: the recipient, the kind and the notice's line.
    fn told(&self) -> Vec<(String, NoticeKind, String)> {
        let change = RunMove::of(&self.entry).unwrap();
        let (holder, voided_holder) = (self.holder.map(agent), self.voided_holder.map(agent));
        let run = RunLabel {
            name: "pr".into(),
            version: NonZeroU32::MIN,
            head: Some(HEAD.into()),
        };
        let facts = RunFacts {
            entry: &self.entry,
            change: &change,
            last: self.last,
            origin: self.origin.as_deref(),
            run: Some(&run),
            definition: Some(&definition()),
            back: self.back.as_ref(),
            holder: holder.as_ref(),
            voided_holder: voided_holder.as_ref(),
            asks_person: &self.asks,
            ready: self.ready,
        };
        run_notices(&facts, &everyone(), now())
            .into_iter()
            .map(|notice| {
                assert_eq!(notice.check(), Ok(()));
                assert_eq!((notice.source.as_str(), notice.created_at), ("ev1", now()));
                let (who, kind) = (notice.agent.to_string(), notice.kind);
                (who, kind, summary(&notice.numbered(NoticeNumber::FIRST)))
            })
            .collect()
    }

    /// The lines of one kind.
    fn lines(&self, kind: NoticeKind) -> Vec<String> {
        let told = self.told().into_iter().filter(|(_, k, _)| *k == kind);
        told.map(|(_, _, line)| line).collect()
    }
}

fn none() -> (Json, Json) {
    (Json::Null, Json::Null)
}

fn because(reason: &str) -> (Json, Json) {
    (Json::Null, json!({ "reason": reason }))
}

#[test]
fn only_the_import_marker_makes_an_event_imported() {
    let of = |after| is_imported(&entry(EventVerb::Created, Json::Null, after));
    assert!(of(json!({"imported": true, "status": "open"})));
    for after in [
        Json::Null,
        json!({}),
        json!({"imported": false}),
        json!({"imported": "true"}),
    ] {
        assert!(!of(after.clone()), "{after}");
    }
}

#[test]
fn a_step_notice_says_each_way_a_run_moves_or_ends() {
    let ended = |how: &str| (Json::Null, json!({"ended": how, "reason": "by hand"}));
    let cases = [
        (
            EventVerb::StepPassed,
            "ci",
            "audit",
            none(),
            "ci → audit (head 3f2a1c9)",
        ),
        (
            EventVerb::StepPassed,
            "polish",
            "polish",
            (Json::Null, json!({"ended": "done"})),
            "polish → done (head 3f2a1c9)",
        ),
        (
            EventVerb::StepFailed,
            "ci",
            "build",
            because("clippy\nfails"),
            "ci failed → build (head 3f2a1c9): clippy fails",
        ),
        (
            EventVerb::StepReset,
            "audit",
            "ci",
            none(),
            "audit reset → ci (head 3f2a1c9)",
        ),
        (
            EventVerb::StepReset,
            "audit",
            "audit",
            none(),
            "audit restarted (head 3f2a1c9)",
        ),
        (
            EventVerb::StepBreached,
            "ci",
            "ci",
            (Json::Null, json!({"ended": "breached"})),
            "breached at ci (head 3f2a1c9)",
        ),
        (
            EventVerb::ProcedureDetached,
            "ci",
            "ci",
            ended("detached"),
            "detached at ci (head 3f2a1c9): by hand",
        ),
        (
            EventVerb::ProcedureEnded,
            "ci",
            "ci",
            (Json::Null, json!({"ended": "abandoned"})),
            "abandoned at ci (head 3f2a1c9)",
        ),
    ];
    for (verb, from, to, more, line) in cases {
        let case = Case::of(moved(verb, from, to, more));
        let expected = (
            "mac:orch".to_owned(),
            NoticeKind::Step,
            format!("uwb-1 pr: {line}"),
        );
        assert_eq!(case.told(), [expected], "{verb:?}");
    }
    for verb in [EventVerb::ProcedureStarted, EventVerb::StepReported] {
        let case = Case::of(moved(verb, "build", "build", none()));
        assert_eq!(case.told(), [], "{verb:?}");
    }
}

/// The holder hears that a check passed without subscribing, in the line a subscriber gets.
/// `rex-agent` knows a green step by this wording (`GREEN_STEP_PUSH`, and `GreenStepTest` in
/// `tools/test_rex_agent_idle_lease.py`), so it is pinned here in full.
#[test]
fn a_check_that_passed_tells_the_holder_once() {
    let step_to = |case: &Case, who: &str| -> Vec<String> {
        let told = case.told().into_iter();
        told.filter(|(to, kind, _)| to == who && *kind == NoticeKind::Step)
            .map(|(_, _, line)| line)
            .collect()
    };
    let done = || (Json::Null, json!({"ended": "done"}));
    for (to, more, line) in [
        ("audit", none(), "uwb-1 pr: ci → audit (head 3f2a1c9)"),
        ("ci", done(), "uwb-1 pr: ci → done (head 3f2a1c9)"),
    ] {
        let mut case = Case::of(moved(EventVerb::StepPassed, "ci", to, more));
        assert_eq!(step_to(&case, "mac:orch"), [line]);
        assert_eq!(case.told().len(), 1, "nobody holds it");
        case.holder = Some("mac:worker");
        assert_eq!(step_to(&case, "mac:worker"), [line]);
        assert_eq!(step_to(&case, "mac:orch"), [line]);
        // It subscribes as well.
        case.holder = Some("mac:orch");
        assert_eq!(step_to(&case, "mac:orch"), [line]);
    }
    // Any other step that passes, and any other way out of a check, is for subscribers alone.
    let ended = |how: &str| (Json::Null, json!({ "ended": how }));
    for (verb, from, to, more) in [
        (EventVerb::StepPassed, "build", "ci", none()),
        (EventVerb::StepPassed, "audit", "decisions", none()),
        (EventVerb::StepPassed, "decisions", "polish", none()),
        (EventVerb::StepReported, "ci", "ci", none()),
        (EventVerb::StepFailed, "ci", "build", because("clippy")),
        (EventVerb::StepReset, "ci", "ci", none()),
        (EventVerb::StepBreached, "ci", "ci", ended("breached")),
        (EventVerb::ProcedureDetached, "ci", "ci", ended("detached")),
        (EventVerb::ProcedureEnded, "ci", "ci", ended("abandoned")),
    ] {
        let mut case = Case::of(moved(verb, from, to, more));
        case.holder = Some("mac:worker");
        assert_eq!(step_to(&case, "mac:worker"), [""; 0], "{verb:?} {from}");
    }
}

#[test]
fn a_run_sent_back_to_work_tells_its_holder_or_says_the_task_is_ready() {
    let failed = moved(EventVerb::StepFailed, "ci", "build", because("clippy"));
    let mut case = Case::of(failed.clone());
    case.ready = true;
    assert_eq!(case.lines(NoticeKind::Ready), ["uwb-1: ready"]);
    assert_eq!(case.lines(NoticeKind::SentBack), [""; 0]);
    // Deferred or blocked, say.
    case.ready = false;
    assert_eq!(case.lines(NoticeKind::Ready), [""; 0]);
    // Held then, whatever holds now.
    case.ready = true;
    case.holder = Some("mac:worker");
    let told = case.told();
    let line = "uwb-1: sent back to build (round 1): clippy".to_owned();
    assert!(
        told.contains(&("mac:worker".into(), NoticeKind::SentBack, line)),
        "{told:?}"
    );
    assert_eq!(case.lines(NoticeKind::Ready), [""; 0]);

    // Back to a check isn't back to work, and forward to work isn't back.
    for (verb, from, to) in [
        (EventVerb::StepReset, "audit", "ci"),
        (EventVerb::StepPassed, "decisions", "polish"),
    ] {
        case.entry = moved(verb, from, to, none());
        assert_eq!(case.lines(NoticeKind::SentBack), [""; 0], "{to}");
    }
}

/// Whatever brings a run to a `work` step from a step of another kind makes its task ready, if
/// nobody holds it. A run that ends is for a person to look at first.
#[test]
fn a_run_that_comes_to_work_makes_its_task_ready() {
    let ready = |verb, from: &str, to: &str, more: (Json, Json)| {
        let mut case = Case::of(moved(verb, from, to, more));
        case.ready = true;
        case
    };
    let said = ["uwb-1: ready"];
    let mut arrives = ready(EventVerb::StepPassed, "decisions", "polish", none());
    assert_eq!(arrives.lines(NoticeKind::Ready), said);
    let back = ready(EventVerb::StepReset, "ci", "build", none());
    assert_eq!(back.lines(NoticeKind::Ready), said);
    // It was ready before the commit too, or the commit started the run.
    for origin in [Some("build"), None] {
        arrives.origin = origin.map(str::to_owned);
        assert_eq!(arrives.lines(NoticeKind::Ready), [""; 0], "{origin:?}");
    }
    arrives.origin = Some("decisions".to_owned());
    arrives.last = false;
    assert_eq!(arrives.lines(NoticeKind::Ready), [""; 0], "it went on");
    for (verb, from, to, more) in [
        (EventVerb::StepReset, "polish", "build", none()),
        (
            EventVerb::StepReset,
            "build",
            "build",
            (json!({"round": 1}), json!({"round": 2})),
        ),
        (EventVerb::StepPassed, "build", "ci", none()),
        (EventVerb::StepReported, "build", "build", none()),
        (
            EventVerb::ProcedureDetached,
            "ci",
            "ci",
            (Json::Null, json!({"ended": "detached"})),
        ),
        (
            EventVerb::StepBreached,
            "ci",
            "ci",
            (Json::Null, json!({"ended": "breached"})),
        ),
    ] {
        let case = ready(verb, from, to, more);
        assert_eq!(
            case.lines(NoticeKind::Ready),
            [""; 0],
            "{verb:?} {from} {to}"
        );
    }
}

/// A run sent back may wait at a `decision` step before it is at a `work` step again: its
/// holder is told then, and why it was sent back. The next `work` step is just its way on.
#[test]
fn a_run_sent_back_tells_its_holder_when_it_is_at_work_again() {
    let mut past = Past::default();
    let round = |n: u32| (Json::Null, json!({ "round": n }));
    let mut sent_back = |entry: HistoryEntry| {
        past.then(&entry);
        let mut case = Case::of(entry);
        case.holder = Some("mac:worker");
        case.back.clone_from(&past.back);
        case.lines(NoticeKind::SentBack)
    };
    let silent = [""; 0];
    let red = moved(EventVerb::StepFailed, "polish", "decisions", because("red"));
    assert_eq!(sent_back(red.clone()), silent, "it waits");
    // Asked again there, it is still back for the same reason.
    let retried = (json!({"round": 1}), json!({"round": 2}));
    let retry = moved(EventVerb::StepReset, "decisions", "decisions", retried);
    assert_eq!(sent_back(retry), silent);
    let on = |n| moved(EventVerb::StepPassed, "decisions", "polish", round(n));
    let line = "uwb-1: sent back to polish (round 2): red";
    assert_eq!(sent_back(on(2)), [line]);
    // Back to `build`, told at once, and from there on to `polish` again.
    let build = moved(EventVerb::StepFailed, "polish", "build", because("again"));
    assert_eq!(
        sent_back(build),
        ["uwb-1: sent back to build (round 1): again"]
    );
    assert_eq!(
        sent_back(moved(EventVerb::StepPassed, "build", "ci", none())),
        silent
    );
    assert_eq!(
        sent_back(moved(EventVerb::StepPassed, "ci", "polish", round(3))),
        silent
    );
    // A step it hasn't been at isn't one it comes back to.
    assert_eq!(
        sent_back(moved(EventVerb::StepReset, "ci", "decisions", none())),
        silent
    );
    assert_eq!(sent_back(on(1)), silent);
    // Another run knows nothing of it.
    sent_back(red);
    let start = json!({"name": "pr", "version": 1, "step": "decisions", "round": 1, "ended": null});
    sent_back(entry(EventVerb::ProcedureStarted, Json::Null, start));
    assert_eq!(sent_back(on(2)), silent);
}

#[test]
fn a_voided_rounds_holder_is_told_unless_it_gave_the_verdict() {
    let awaited = |more: Json| (json!({"awaits": "uwb-2", "round": 3}), more);
    let head = json!({ "head": HEAD });
    for (verb, to, more, why) in [
        (
            EventVerb::StepReset,
            "ci",
            awaited(head),
            "new head 3f2a1c9",
        ),
        (
            EventVerb::StepReset,
            "audit",
            awaited(json!({"round": 4})),
            "the step was retried",
        ),
        (
            EventVerb::StepBreached,
            "audit",
            awaited(Json::Null),
            "the run was breached",
        ),
        (
            EventVerb::ProcedureEnded,
            "audit",
            awaited(Json::Null),
            "the run was abandoned",
        ),
        (
            EventVerb::ProcedureDetached,
            "audit",
            awaited(json!({"reason": "by hand"})),
            "by hand",
        ),
    ] {
        let mut case = Case::of(moved(verb, "audit", to, more));
        assert_eq!(
            case.lines(NoticeKind::SentBack),
            [""; 0],
            "nobody holds it: {verb:?}"
        );
        case.voided_holder = Some("mac:auditor");
        assert_eq!(
            case.lines(NoticeKind::SentBack),
            [format!(
                "uwb-2: its round is void (audit round 3 of uwb-1): {why}"
            )]
        );
    }
    // Its own verdict ends its round too, and it still holds the task.
    for (verb, to) in [
        (EventVerb::StepPassed, "decisions"),
        (EventVerb::StepFailed, "build"),
    ] {
        let entry = moved(verb, "audit", to, awaited(json!({"reason": "r"})));
        assert_eq!(RunMove::of(&entry).unwrap().voided(), None, "{verb:?}");
        let mut case = Case::of(entry);
        case.voided_holder = Some("mac:auditor");
        assert_eq!(case.lines(NoticeKind::SentBack), [""; 0], "{verb:?}");
    }
}

#[test]
fn a_run_that_waits_on_a_persons_decision_tells_its_subscribers() {
    let mut case = Case::of(moved(EventVerb::StepPassed, "audit", "decisions", none()));
    assert_eq!(
        case.lines(NoticeKind::Decision),
        [""; 0],
        "none is open to a person"
    );
    case.asks = BTreeSet::from([2]);
    let one = "uwb-1: decision 2 holds the run at decisions";
    assert_eq!(case.lines(NoticeKind::Decision), [one]);
    case.asks = BTreeSet::from([2, 5]);
    let two = "uwb-1: decisions 2, 5 hold the run at decisions";
    assert_eq!(case.lines(NoticeKind::Decision), [two]);
    for (verb, to, more) in [
        (EventVerb::StepPassed, "polish", Json::Null),
        // It was there already.
        (EventVerb::StepReported, "decisions", Json::Null),
        (
            EventVerb::ProcedureDetached,
            "decisions",
            json!({"ended": "detached"}),
        ),
    ] {
        let from = if to == "decisions" { to } else { "audit" };
        case.entry = moved(verb, from, to, (Json::Null, more));
        assert_eq!(case.lines(NoticeKind::Decision), [""; 0], "{verb:?}");
    }
}

#[test]
fn a_decision_goes_to_its_addressee_and_its_answer_to_the_asker() {
    let of = |verb, to: &str, more: Json| {
        let mut after = json!({"decision": {"n": 1, "question": "Ship it?", "options": [],
            "to": to, "by": "mac:worker", "at": "2026-12-23T11:00:00Z", "answer": "yes\nnow"},
            "decisions": [{"n": 1, "answered": false}]});
        after
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        decision_notices(&entry(verb, Json::Null, after), &everyone(), now())
            .into_iter()
            .map(|n| {
                assert_eq!((n.check(), n.source.as_str()), (Ok(()), "ev1"));
                let (who, kind) = (n.agent.to_string(), n.kind);
                (who, kind, summary(&n.numbered(NoticeNumber::FIRST)))
            })
            .collect::<Vec<_>>()
    };
    let asked = |who: &str| {
        (
            who.to_owned(),
            NoticeKind::Decision,
            "uwb-1: decision 1: Ship it?".to_owned(),
        )
    };
    let raised = EventVerb::DecisionRaised;
    assert_eq!(of(raised, "person", json!({})), [asked("mac:orch")]);
    assert_eq!(
        of(raised, "pc:lead", json!({})),
        [asked("pc:lead")],
        "no subscriber"
    );
    let answered = |how: &str| {
        let line = format!("uwb-1: decision 1 answered{how}: yes now");
        ("mac:worker".to_owned(), NoticeKind::Answered, line)
    };
    let verb = EventVerb::DecisionAnswered;
    assert_eq!(of(verb, "person", json!({})), [answered("")]);
    let back = json!({"send_back": true});
    assert_eq!(
        of(verb, "person", back),
        [answered(", and the run sent back")]
    );
    assert_eq!(of(EventVerb::Edited, "person", json!({})), []);
}

#[test]
fn the_past_is_the_holder_the_run_and_the_open_decisions_at_an_event() {
    let mut past = Past::default();
    let claim = |who: &str| json!({"claim": {"agent": who}});
    past.then(&entry(EventVerb::Claimed, Json::Null, claim("mac:w1")));
    past.then(&entry(
        EventVerb::ProcedureStarted,
        Json::Null,
        json!({"name": "pr", "version": 2, "step": "build", "round": 1, "ended": null}),
    ));
    assert_eq!(past.holder, Some(agent("mac:w1")));
    let version = NonZeroU32::new(2).unwrap();
    let run = |head: Option<&str>| {
        Some(RunLabel {
            name: "pr".into(),
            version,
            head: head.map(str::to_owned),
        })
    };
    assert_eq!(past.run, run(None));
    let head = json!({"step": "build", "round": 1, "ended": null, "head": HEAD});
    past.then(&entry(EventVerb::StepReported, json!({"head": null}), head));
    // An event that leaves the head as it was doesn't have it.
    past.then(&moved(EventVerb::StepPassed, "build", "ci", none()));
    assert_eq!(past.run, run(Some(HEAD)));
    let asked = json!({"decisions": [{"n": 1, "answered": true}, {"n": 2, "answered": false}]});
    past.then(&entry(EventVerb::DecisionRaised, Json::Null, asked));
    assert_eq!(past.open, BTreeSet::from([2]));
    for verb in [
        EventVerb::Expired,
        EventVerb::Released,
        EventVerb::Closed,
        EventVerb::Blocked,
    ] {
        past.then(&entry(EventVerb::Revived, Json::Null, claim("mac:w2")));
        assert_eq!(past.holder, Some(agent("mac:w2")));
        past.then(&entry(verb, Json::Null, Json::Null));
        assert_eq!(past.holder, None, "{verb:?}");
    }
    // An import says where its run stands, and not which it is.
    let imported = json!({"step": "ci", "round": 1, "ended": null, "imported": true});
    past.then(&entry(EventVerb::ProcedureStarted, Json::Null, imported));
    assert_eq!(past.run, None);
}

#[test]
fn a_label_is_the_run_a_task_holds() {
    let run = |version: u32| -> Run {
        serde_json::from_value(json!({
            "name": "pr", "version": version, "step": "ci", "since": now(), "round": 1,
            "rounds": {"build": 1, "ci": 1}, "head": HEAD, "heads": [HEAD], "start": {},
            "evidence": {}, "authors": [], "breaches": 0
        }))
        .unwrap()
    };
    let label = RunLabel {
        name: "pr".into(),
        version: NonZeroU32::new(2).unwrap(),
        head: Some(HEAD.into()),
    };
    assert_eq!(RunLabel::of(&run(2)), Some(label));
    assert_eq!(RunLabel::of(&run(0)), None, "no version is 0");
}

/// The last move back is the one the run's holder is told of; a retry of the step the run was
/// sent back to is none, and one with nothing before it is.
#[test]
fn the_past_keeps_the_last_time_a_run_was_sent_back_and_the_steps_left_since() {
    let why = |past: &Past| past.back.as_ref().map(|b| b.why.as_str().to_owned());
    let left = |past: &Past| past.back.as_ref().map(|b| b.left.clone()).unwrap();
    let mut past = Past::default();
    past.then(&moved(EventVerb::StepReset, "audit", "audit", none()));
    assert_eq!(why(&past).as_deref(), Some("the step was retried"));
    past.then(&moved(EventVerb::StepReset, "audit", "ci", none()));
    assert_eq!(why(&past).as_deref(), Some("the run was reset"));
    past.then(&moved(EventVerb::StepFailed, "ci", "build", because("red")));
    assert_eq!(why(&past).as_deref(), Some("red"));
    assert_eq!(left(&past), BTreeSet::new());
    past.then(&moved(EventVerb::StepReset, "build", "build", none()));
    assert_eq!(why(&past).as_deref(), Some("red"));
    past.then(&moved(EventVerb::StepPassed, "build", "ci", none()));
    assert_eq!(why(&past).as_deref(), Some("red"));
    assert_eq!(left(&past), BTreeSet::from(["build".to_owned()]));
}
