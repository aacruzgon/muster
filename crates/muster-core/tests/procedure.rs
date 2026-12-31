//! `decide_step` against a model of the design (docs/procedures.md, "Gates"), and the rules a
//! random walk seldom meets, each on its own.
//!
//! The model ([`Ledger`]) keeps its own record of the head, the authors, the accepted passes and
//! the live audit, from the requests the rules accepted. It never reads them from the run, which
//! is what `decide_step` itself wrote: a rule that forgets to record an author would otherwise
//! be judged by its own omission.

use std::collections::{BTreeMap, BTreeSet};

use muster_core::{
    AgentId, Claim, ClaimEnd, ClaimEpoch, ClaimMode, ClaimToken, Closure, Credential,
    DECISION_BYTES, DECISION_OPTIONS, DECISIONS, Decision, DecisionAddressee, DecisionError,
    EventVerb, Evidence, GateActor, GateError, HolderAction, HolderRefusal, LastClaim, LeaseLost,
    NotReady, Outcome, Priority, ProcedureDef, ProcedureError, Readiness, Revision, Run, RunEnd,
    RunError, Serves, StepAction, StepBy, StepChange, StepFacts, Task, TaskKind, TaskParts,
    TaskState, Title, answer_decision, check_decisions, check_gate, decide_holder_action,
    decide_step, raise_decision,
};
use serde_json::{Value, json};

/// The steps of [`definition`], in order.
const PATH: [&str; 6] = ["build", "ci", "audit", "decisions", "merge", "issue"];
/// The agent that holds the run's task.
const WORKER: &str = "mac:worker";
/// An agent that holds nothing and wrote nothing.
const REPORTER: &str = "mac:reporter";
const AGENTS: [&str; 6] = [
    WORKER,
    "mac:helper",
    "mac:auditor-1",
    "mac:auditor-2",
    "mac:auditor-3",
    REPORTER,
];

fn agent(name: &str) -> AgentId {
    name.parse().unwrap()
}

/// The claim token numbered `n`: 0 is the run's task's, `n + 1` the `n`th audit's.
fn token(n: usize) -> ClaimToken {
    ClaimToken::from_hex(format!("{n:064x}")).unwrap()
}

fn holding(n: usize) -> Credential {
    Credential::Token(token(n))
}

/// A head: 40 hex digits.
fn sha(n: u64) -> String {
    format!("{n:040x}")
}

fn held(id: &str, holder: &str, token: ClaimToken) -> Task {
    let now = "2026-12-12T00:00:00Z".parse().unwrap();
    let claim = Claim {
        agent: agent(holder),
        token,
        epoch: ClaimEpoch::NEVER.next().unwrap(),
        claimed_at: now,
        lease_until: "2026-12-13T00:00:00Z".parse().unwrap(),
        lease: None,
    };
    Task::new(TaskParts {
        procedure: None,
        serves: None,
        decisions: Vec::new(),
        id: id.parse().unwrap(),
        title: Title::new("Review").unwrap(),
        body: String::new(),
        kind: TaskKind::Task,
        priority: Priority::DEFAULT,
        claim_epoch: claim.epoch,
        state: TaskState::InProgress(claim),
        last_claim: None,
        labels: BTreeSet::new(),
        acceptance: vec![],
        files: vec![],
        defer_until: None,
        rank: None,
        rev: Revision::FIRST,
        created_by: None,
        created_at: now,
        updated_at: now,
    })
    .unwrap()
}

/// The design's PR procedure.
fn definition_json() -> Value {
    json!({
        "name": "pr", "head": "head", "on_new_head": "ci", "step": [
            {"name": "build", "kind": "work", "evidence": {"head": "sha"}, "next": "ci"},
            {"name": "ci", "kind": "check", "by": "not_author", "evidence": {"head": "sha"},
             "on_fail": "build", "next": "audit"},
            {"name": "audit", "kind": "task", "evidence": {"head": "sha"},
             "task": {"title": "Audit {title}", "body": "{head}", "exclude": "authors"},
             "on_fail": "build", "next": "decisions"},
            {"name": "decisions", "kind": "decision", "on_fail": "build", "next": "merge"},
            {"name": "merge", "kind": "record", "by": "not_author", "evidence": {"head": "sha"},
             "breach": true, "next": "issue"},
            {"name": "issue", "kind": "record", "by": "not_author", "evidence": {"closed": "int"}}
        ]
    })
}

fn definition() -> ProcedureDef {
    let definition: ProcedureDef = serde_json::from_value(definition_json()).unwrap();
    definition.validate().unwrap();
    definition
}

fn position(step: &str) -> usize {
    PATH.iter().position(|s| *s == step).unwrap()
}

/// What a pass of `step` at `head` reports.
fn evidence(step: &str, head: &str) -> Evidence {
    let fields = match step {
        "issue" => json!({"closed": 541}),
        "decisions" => json!({}),
        _ => json!({"head": head}),
    };
    serde_json::from_value(fields).unwrap()
}

/// One unanswered question.
fn question() -> Decision {
    serde_json::from_value(json!({
        "n": 1, "question": "Which?", "options": [], "to": "person", "by": REPORTER,
        "at": "2026-12-12T00:00:00Z"
    }))
    .unwrap()
}

/// A run and the tasks it spawned, stored as the store would store them.
struct World {
    parent: Task,
    definition: ProcedureDef,
    run: Run,
    audits: Vec<(Task, Serves)>,
    open: Vec<Decision>,
}

impl World {
    fn new() -> Self {
        let parent = held("pr-1", WORKER, token(0));
        let definition = definition();
        let run = Run::start(
            &parent,
            &definition,
            1,
            Evidence::new(),
            &[],
            &agent(REPORTER),
            parent.created_at,
        )
        .unwrap()
        .run;
        Self {
            parent,
            definition,
            run,
            audits: Vec::new(),
            open: Vec::new(),
        }
    }

    /// Decides `action`, with the `spawned`th audit as the spawned task the store found.
    fn decide(
        &self,
        who: &str,
        credential: &Credential,
        spawned: Option<usize>,
        action: StepAction<'_>,
    ) -> Result<StepChange, GateError> {
        let ready = Readiness::Ready(ClaimMode::Fresh);
        let facts = StepFacts {
            task: &self.parent,
            definition: &self.definition,
            run: &self.run,
            decisions: &self.open,
            readiness: ready,
            spawned: spawned.map(|n| (&self.audits[n].0, &self.audits[n].1, ready)),
            now: self.parent.created_at,
        };
        let actor = GateActor {
            agent: &agent(who),
            launcher: None,
            credential,
        };
        decide_step(&facts, actor, action)
    }

    /// Stores what a change says, `auditor` claiming the task it spawns, if any.
    fn store(&mut self, change: StepChange, auditor: &str) {
        self.run = change.run;
        if let Some(spawn) = change.spawn {
            let n = self.audits.len();
            let task = held(&format!("pr-{}", n + 2), auditor, token(n + 1));
            self.run.awaits = Some(task.id.clone());
            self.audits.push((task, spawn.serves));
        }
    }

    /// The step's pass by the one who may give it, stored.
    fn pass(&mut self, step: &str, head: &str, auditor: &str) {
        let last = self.audits.len();
        let (who, credential, spawned) = match step {
            "build" => (WORKER.to_owned(), holding(0), None),
            "audit" => {
                let holder = self.audits[last - 1].0.claim().unwrap().agent.to_string();
                (holder, holding(last), Some(last - 1))
            }
            _ => (REPORTER.to_owned(), Credential::NoToken, None),
        };
        let fields = evidence(step, head);
        let change = self
            .decide(&who, &credential, spawned, passing(step, &fields))
            .unwrap();
        self.store(change, auditor);
    }

    /// A run that has passed every step before `step` at `head`.
    fn at(step: &str, head: &str) -> Self {
        let mut world = Self::new();
        for earlier in &PATH[..position(step)] {
            if *earlier != "decisions" {
                world.pass(earlier, head, "mac:auditor-1");
            }
        }
        assert_eq!(world.run.step, step);
        world
    }
}

fn passing<'a>(step: &'a str, evidence: &'a Evidence) -> StepAction<'a> {
    StepAction::Pass {
        step,
        evidence,
        report: Some("built"),
    }
}

// ---------------------------------------------------------------------------------------------
// The model
// ---------------------------------------------------------------------------------------------

/// xorshift64: the same walks on every run.
struct Dice(u64);

impl Dice {
    /// A number below `n`.
    fn roll(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from((self.0 >> 11) % n as u64).unwrap()
    }
}

/// What a request asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ask {
    Pass,
    Fail,
    Head,
    Retry,
    Detach,
    /// The last open decision was answered, or a caller claims so.
    Answered,
    SendBack,
}

/// One request, valid or not.
#[derive(Debug)]
struct Request {
    ask: Ask,
    who: String,
    credential: Credential,
    /// The audit whose token it sends, or the live one, as the store finds it.
    spawned: Option<usize>,
    step: String,
    head: String,
}

/// What the test itself knows of the run, from the requests that were accepted.
#[derive(Debug, Default)]
struct Ledger {
    head: Option<String>,
    authors: BTreeSet<String>,
    /// Each standing pass, with the head it was for and who gave it.
    passes: BTreeMap<String, (Option<String>, String)>,
    /// The audit of the current round.
    live: Option<usize>,
}

impl Ledger {
    /// Whether the run is where the standing passes say: at the first step without one.
    fn step(&self) -> Option<&'static str> {
        PATH.into_iter()
            .find(|step| !self.passes.contains_key(*step))
    }

    /// Sends the run back to `step`: its pass and every later one no longer stand.
    fn back_to(&mut self, step: &str) {
        self.passes
            .retain(|passed, _| position(passed) < position(step));
    }

    /// Whether a standing pass of a gate no author may pass is `who`'s.
    fn passed_a_check(&self, who: &str) -> bool {
        ["ci", "audit", "merge", "issue"]
            .iter()
            .any(|step| self.passes.get(*step).is_some_and(|(_, by)| by == who))
    }

    /// Whether the design lets the request's sender report `step`.
    fn check_reporter(&self, request: &Request) {
        let Request {
            who, credential, ..
        } = request;
        match request.step.as_str() {
            "build" => assert!(
                *credential == holding(0)
                    || (request.ask == Ask::Pass && *credential == Credential::Force),
                "neither the holder nor a forced pass: {request:?}"
            ),
            "audit" => {
                assert!(!self.authors.contains(who), "an author's verdict");
                let live = self.live.expect("a verdict with no live round");
                assert_eq!(*credential, holding(live + 1), "a void round's verdict");
            }
            "decisions" => panic!("nobody reports a decision step: {request:?}"),
            _ => {
                assert!(!self.authors.contains(who), "an author reported a check");
                assert_ne!(*credential, Credential::Force, "a forced check");
            }
        }
    }

    /// Follows an accepted request, asserting that the design accepts it.
    fn accept(&mut self, request: &Request, world: &World, change: &StepChange) {
        let at = self.step().expect("a request accepted after the end");
        let breached = change.run.ended == Some(RunEnd::Breached);
        let Request { who, step, .. } = request;
        let head = Some(request.head.clone());
        match request.ask {
            Ask::Pass if breached => {
                assert_eq!(step, "merge", "only `merge` declares a breach");
                assert!(at != "merge" || self.head != head, "a breach in order");
                self.check_reporter(request);
            }
            Ask::Pass => {
                assert_eq!(step, at, "a pass out of order");
                self.check_reporter(request);
                if step == "build" {
                    self.head = head;
                } else if step != "issue" {
                    assert_eq!(self.head, head, "a pass for a stale head");
                }
                self.passes
                    .insert(step.clone(), (self.head.clone(), who.clone()));
            }
            Ask::Fail => {
                assert_eq!(step, at, "a failure out of order");
                assert_eq!(self.head, head, "a failure of a stale head");
                self.check_reporter(request);
                self.back_to("build");
            }
            Ask::Head => {
                // The head it has: only its author can be news, and only a pass that agent
                // gave sends the run back.
                let news = self.head != head;
                self.head = head;
                if matches!(request.credential, Credential::Token(_)) {
                    self.authors.insert(who.clone());
                }
                if news || self.passed_a_check(who) {
                    self.back_to("ci");
                }
            }
            Ask::Retry => {
                assert_eq!(step, at, "a retry of another step");
                self.back_to(step);
            }
            Ask::Detach => assert_eq!(change.run.ended, Some(RunEnd::Detached)),
            Ask::Answered => assert_eq!(at, "decisions"),
            Ask::SendBack => {
                assert_eq!(at, "decisions");
                self.back_to("build");
            }
        }
        // A `decision` step passes on its own once nothing is open.
        if self.step() == Some("decisions") && !breached && world.open.is_empty() {
            self.passes
                .insert("decisions".into(), (self.head.clone(), who.clone()));
        }
        self.check(world, change);
    }

    /// The run a change writes says what the ledger says, and names the round it voids.
    fn check(&self, world: &World, change: &StepChange) {
        let run = &change.run;
        assert_eq!(run.head, self.head);
        let authors: BTreeSet<String> = run.authors.iter().map(ToString::to_string).collect();
        assert_eq!(authors, self.authors);
        if world.run.awaits.is_some() && (run.awaits.is_none() || change.spawn.is_some()) {
            assert_eq!(change.void, world.run.awaits, "a voided round isn't named");
        }
        if run.ended == Some(RunEnd::Breached) {
            return;
        }
        let passes: BTreeMap<String, (Option<String>, String)> = run
            .evidence
            .iter()
            .map(|(step, given)| {
                // Only a step that names a head says which one it passed.
                let head = given.fields.get("head").map_or_else(
                    || self.passes.get(step).and_then(|(head, _)| head.clone()),
                    |head| Some(serde_json::from_value(json!(head)).unwrap()),
                );
                (step.clone(), (head, given.by.to_string()))
            })
            .collect();
        assert_eq!(passes, self.passes, "the passes that stand");
        match self.step() {
            Some(step) => {
                assert_eq!(run.step, step);
                assert_ne!(run.ended, Some(RunEnd::Done));
            }
            None => assert_eq!(run.ended, Some(RunEnd::Done)),
        }
    }
}

/// Draws a request: most name the current step and head, and any agent may send any of the
/// credentials it could hold, those of void rounds included.
fn draw(dice: &mut Dice, world: &World, ledger: &Ledger) -> Request {
    let other = sha(dice.roll(8) as u64);
    let head = ledger
        .head
        .clone()
        .filter(|_| dice.roll(3) > 0)
        .unwrap_or(other);
    let step = if dice.roll(4) > 0 {
        world.run.step.clone()
    } else {
        PATH[dice.roll(PATH.len())].to_owned()
    };
    let anyone = AGENTS[dice.roll(AGENTS.len())].to_owned();
    let an_audit = if dice.roll(3) > 0 {
        ledger.live
    } else {
        (!world.audits.is_empty()).then(|| dice.roll(world.audits.len()))
    };
    let (who, credential, spawned) = match (dice.roll(6), an_audit) {
        (0, _) => (anyone, Credential::Force, ledger.live),
        (1 | 2, _) => (anyone, Credential::NoToken, ledger.live),
        (3 | 4, Some(n)) => {
            let holder = world.audits[n].0.claim().unwrap().agent.to_string();
            (holder, holding(n + 1), Some(n))
        }
        _ => (WORKER.to_owned(), holding(0), ledger.live),
    };
    let ask = match dice.roll(40) {
        0..=3 => Ask::Head,
        4..=5 => Ask::Fail,
        6 => Ask::Retry,
        7 if dice.roll(4) == 0 => Ask::Detach,
        8..=11 => Ask::Answered,
        12..=13 => Ask::SendBack,
        _ => Ask::Pass,
    };
    Request {
        ask,
        who,
        credential,
        spawned,
        step,
        head,
    }
}

fn send(world: &World, request: &Request) -> Result<StepChange, GateError> {
    let fields = evidence(&request.step, &request.head);
    let action = match request.ask {
        Ask::Pass => passing(&request.step, &fields),
        Ask::Fail => StepAction::Fail {
            step: &request.step,
            head: Some(&request.head),
            reason: "failed",
        },
        Ask::Head => StepAction::Head(&request.head),
        Ask::Retry => StepAction::Retry(&request.step),
        Ask::Detach => StepAction::Detach("by hand"),
        Ask::Answered => StepAction::DecisionsAnswered,
        Ask::SendBack => StepAction::SendBack("not this way"),
    };
    world.decide(&request.who, &request.credential, request.spawned, action)
}

/// How often the walks reached each ending and each refusal.
#[derive(Debug, Default)]
struct Tally {
    done: u32,
    breached: u32,
    detached: u32,
    refused: BTreeMap<&'static str, u32>,
}

/// Walks one run to its end, or for 80 requests.
fn walk(dice: &mut Dice, tally: &mut Tally) {
    let mut world = World::new();
    let mut ledger = Ledger::default();
    // The holder of the `work` step the run starts at.
    ledger.authors.insert(WORKER.to_owned());
    for _ in 0..80 {
        if dice.roll(12) == 0 && position(&world.run.step) < position("decisions") {
            world.open = vec![question()];
        }
        let request = draw(dice, &world, &ledger);
        let asked = world.open.clone();
        if request.ask == Ask::Answered && dice.roll(2) == 0 {
            world.open.clear();
        }
        let change = match send(&world, &request) {
            Ok(change) => change,
            Err(error) => {
                // Nothing was written, the answer included.
                world.open = asked;
                let name = match error {
                    GateError::Author => "author",
                    GateError::VoidRound => "void round",
                    GateError::Force => "force",
                    GateError::OpenDecisions => "open decisions",
                    _ => "another",
                };
                *tally.refused.entry(name).or_default() += 1;
                continue;
            }
        };
        if change.events.is_empty() {
            assert_eq!(change.run, world.run, "a repeat changed the run");
            world.open = asked;
            continue;
        }
        ledger.accept(&request, &world, &change);
        if let Some(spawn) = &change.spawn {
            assert_eq!(spawn.serves.step, "audit");
            ledger.live = Some(world.audits.len());
        } else if change.run.awaits.is_none() {
            ledger.live = None;
        }
        // Who claims the audit: usually an agent `decide_claim` allows. One time in eight an
        // author holds it all the same, and its verdict must still be refused.
        let free: Vec<&str> = AGENTS
            .into_iter()
            .filter(|a| !ledger.authors.contains(*a) || dice.roll(8) == 0)
            .collect();
        let auditor = free
            .get(dice.roll(free.len().max(1)))
            .copied()
            .unwrap_or("mac:late");
        world.store(change, auditor);
        // Whatever `decide_step` writes, an import of it takes.
        assert_eq!(world.definition.check_run(&world.run), Ok(()));
        match world.run.ended {
            Some(RunEnd::Done) => {
                assert!(world.open.is_empty(), "ended with an open decision");
                for step in ["ci", "audit", "merge"] {
                    let (head, by) = &ledger.passes[step];
                    assert_eq!(*head, ledger.head, "{step} passed another head");
                    assert!(!ledger.authors.contains(by), "an author passed {step}");
                }
                tally.done += 1;
                return;
            }
            Some(RunEnd::Breached) => {
                tally.breached += 1;
                return;
            }
            Some(_) => {
                tally.detached += 1;
                return;
            }
            None => {}
        }
    }
}

/// No sequence of requests ends a run without every gate's evidence for the final head, and no
/// author's verdict is ever accepted: 4,000 walks from a fixed seed, each accepted request
/// checked against the ledger.
#[test]
fn a_run_only_ends_with_every_gate_passed_for_its_head_by_someone_else() {
    let mut dice = Dice(0x4e91_b15a_8367_21c3);
    let mut tally = Tally::default();
    for _ in 0..4000 {
        walk(&mut dice, &mut tally);
    }
    // The walks reach every ending and every refusal the claims are about.
    assert!(
        tally.done > 400 && tally.breached > 100 && tally.detached > 100,
        "{tally:?}"
    );
    for refusal in ["author", "void round", "force", "open decisions"] {
        assert!(tally.refused.get(refusal) > Some(&100), "{tally:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// Each rule on its own
// ---------------------------------------------------------------------------------------------

/// An auditor that pushes a fix joins the authors, so neither its verdict on the head it
/// pushed nor its report of that head's checks is taken.
#[test]
fn an_auditor_that_pushes_a_fix_cannot_pass_its_own_head() {
    let (first, fix) = (sha(1), sha(2));
    let mut world = World::at("audit", &first);
    let auditor = "mac:auditor-1";
    let change = world
        .decide(auditor, &holding(1), Some(0), StepAction::Head(&fix))
        .unwrap();
    assert_eq!(change.void, Some(world.audits[0].0.id.clone()));
    world.store(change, "");
    assert_eq!(world.run.step, "ci");
    assert!(world.run.authors.contains(&agent(auditor)));
    let fields = evidence("ci", &fix);
    assert_eq!(
        world.decide(auditor, &Credential::NoToken, None, passing("ci", &fields)),
        Err(GateError::Author)
    );
    // Even if it held the new round's task.
    world.pass("ci", &fix, auditor);
    assert_eq!(
        world.decide(auditor, &holding(2), Some(1), passing("audit", &fields)),
        Err(GateError::Author)
    );
    // The same head reported by someone who holds nothing names no author.
    let world = World::at("audit", &first);
    let change = world
        .decide(REPORTER, &Credential::NoToken, None, StepAction::Head(&fix))
        .unwrap();
    assert_eq!(change.run.authors, world.run.authors);
}

#[test]
fn an_author_reports_no_check_and_no_record() {
    let head = sha(1);
    for step in ["ci", "merge", "issue"] {
        let world = World::at(step, &head);
        let fields = evidence(step, &head);
        for credential in [Credential::NoToken, holding(0)] {
            let refused = world.decide(WORKER, &credential, None, passing(step, &fields));
            assert_eq!(refused, Err(GateError::Author), "{step}");
        }
        let passed = world.decide(REPORTER, &Credential::NoToken, None, passing(step, &fields));
        assert!(passed.is_ok(), "{step}: {passed:?}");
    }
}

#[test]
fn a_pass_names_a_whole_head_or_none() {
    let world = World::new();
    for bad in ["abc", ""] {
        let fields = evidence("build", bad);
        let refused = world.decide(WORKER, &holding(0), None, passing("build", &fields));
        assert_eq!(refused, Err(GateError::InvalidHead), "{bad:?}");
    }
}

/// A verdict counts for the round its task was spawned for only: not after a retry, and not
/// for a spawned task the store found that serves another step or run.
#[test]
fn a_void_rounds_verdict_is_refused() {
    let head = sha(1);
    let mut world = World::at("audit", &head);
    let change = world
        .decide(
            REPORTER,
            &Credential::NoToken,
            None,
            StepAction::Retry("audit"),
        )
        .unwrap();
    world.store(change, "mac:auditor-2");
    let fields = evidence("audit", &head);
    let verdicts = [
        passing("audit", &fields),
        StepAction::Fail {
            step: "audit",
            head: Some(&head),
            reason: "bugs",
        },
    ];
    for verdict in verdicts {
        let void = world.decide("mac:auditor-1", &holding(1), Some(0), verdict);
        assert_eq!(void, Err(GateError::VoidRound));
        let live = world.decide("mac:auditor-2", &holding(2), Some(1), verdict);
        assert!(live.is_ok(), "{live:?}");
        let absent = world.decide("mac:auditor-2", &holding(2), None, verdict);
        assert_eq!(absent, Err(GateError::VoidRound));
    }
    let serves = world.audits[1].1.clone();
    for wrong in [
        Serves {
            step: "ci".into(),
            ..serves.clone()
        },
        Serves {
            task: "pr-9".parse().unwrap(),
            ..serves
        },
    ] {
        world.audits[1].1 = wrong;
        let refused = world.decide("mac:auditor-2", &holding(2), Some(1), verdicts[0]);
        assert_eq!(refused, Err(GateError::VoidRound));
    }
}

/// A `task` step the run isn't at has no round to call void, so its verdict is refused as the
/// wrong step, as its failure is: without a token, and with that of an audit a new head voided.
#[test]
fn a_verdict_of_another_step_is_the_wrong_step() {
    let head = sha(1);
    let fields = evidence("audit", &head);
    let wrong = |current: &str| {
        Err(GateError::WrongStep {
            current: current.into(),
            requested: "audit".into(),
        })
    };
    for at in ["ci", "merge"] {
        let world = World::at(at, &head);
        let refused = world.decide(
            REPORTER,
            &Credential::NoToken,
            None,
            passing("audit", &fields),
        );
        assert_eq!(refused, wrong(at));
    }

    let mut world = World::at("audit", &head);
    let change = world
        .decide(
            REPORTER,
            &Credential::NoToken,
            None,
            StepAction::Head(&sha(2)),
        )
        .unwrap();
    world.store(change, "mac:auditor-2");
    let voided = world.decide(
        "mac:auditor-1",
        &holding(1),
        Some(0),
        passing("audit", &fields),
    );
    assert_eq!(voided, wrong("ci"));
}

fn forced(world: &World, action: StepAction<'_>) -> Result<StepChange, GateError> {
    let live = world.audits.len().checked_sub(1);
    world.decide(REPORTER, &Credential::Force, live, action)
}

/// `--force` passes a `work` step and takes back an earlier head, and nothing else.
#[test]
fn force_passes_only_a_work_step() {
    let head = sha(1);
    for step in PATH {
        let mut world = World::new();
        if step == "decisions" {
            world = World::at("audit", &head);
            world.open = vec![question()];
            world.pass("audit", &head, "");
        } else if step != "build" {
            world = World::at(step, &head);
        }
        assert_eq!(world.run.step, step);
        let fields = evidence(step, &head);
        let passed = forced(&world, passing(step, &fields));
        if step == "build" {
            assert_eq!(passed.unwrap().run.step, "ci");
        } else {
            assert_eq!(passed, Err(GateError::Force), "{step}");
        }
        let failing = StepAction::Fail {
            step,
            head: None,
            reason: "failed",
        };
        for action in [
            failing,
            StepAction::Retry(step),
            StepAction::DecisionsAnswered,
            StepAction::SendBack("no"),
            StepAction::Detach("no"),
        ] {
            assert_eq!(forced(&world, action), Err(GateError::Force), "{action:?}");
        }
    }
    let mut world = World::at("audit", &head);
    let change = forced(&world, StepAction::Head(&sha(2))).unwrap();
    world.store(change, "");
    let earlier = StepAction::Head(&head);
    let unforced = world.decide(REPORTER, &Credential::NoToken, None, earlier);
    assert_eq!(unforced, Err(GateError::StaleHead));
    assert_eq!(forced(&world, earlier).unwrap().run.head, Some(head));
}

/// Only a step that declares `breach` records a report out of order, or of another head; any
/// other step's changes nothing.
#[test]
fn only_a_breach_step_can_breach() {
    let (head, other) = (sha(1), sha(2));
    let pass = |world: &World, step: &str, head: &str| {
        let fields = evidence(step, head);
        world.decide(REPORTER, &Credential::NoToken, None, passing(step, &fields))
    };
    let world = World::at("audit", &head);
    for step in ["ci", "issue"] {
        // `ci` has passed this head, so another reporter's same report is a repeat of it; with
        // another head it is stale.
        let refused = pass(&world, step, &other);
        assert!(
            matches!(refused, Err(GateError::WrongStep { .. })),
            "{step}: {refused:?}"
        );
    }
    let early = pass(&world, "merge", &head).unwrap();
    assert_eq!(early.run.ended, Some(RunEnd::Breached));
    assert_eq!((early.run.breaches, early.run.awaits), (1, None));
    assert_eq!(early.void, Some(world.audits[0].0.id.clone()));

    let world = World::at("merge", &head);
    let another = pass(&world, "merge", &other).unwrap();
    assert_eq!(another.run.ended, Some(RunEnd::Breached));
    assert_eq!(pass(&world, "merge", &head).unwrap().run.step, "issue");
    assert_eq!(
        pass(&World::at("ci", &head), "ci", &other),
        Err(GateError::StaleHead)
    );
}

/// A `decision` step waits while any decision is open, passes on its own once none is, and a
/// send-back returns the run to the step it fails to.
#[test]
fn a_decision_step_waits_for_every_answer() {
    let head = sha(1);
    let mut world = World::at("audit", &head);
    world.open = vec![question()];
    world.pass("audit", &head, "");
    assert_eq!(world.run.step, "decisions");
    let person =
        |world: &World, action| world.decide("mac:human", &Credential::NoToken, None, action);
    assert_eq!(
        person(&world, StepAction::DecisionsAnswered),
        Err(GateError::OpenDecisions)
    );
    let back = person(&world, StepAction::SendBack("rework it")).unwrap();
    assert_eq!(back.run.step, "build");
    assert!(back.run.evidence.is_empty(), "{:?}", back.run.evidence);
    let none = Evidence::new();
    assert_eq!(
        person(&world, passing("decisions", &none)),
        Err(GateError::Reporter)
    );
    world.open.clear();
    let answered = person(&world, StepAction::DecisionsAnswered).unwrap();
    assert_eq!(answered.run.step, "merge");
    assert_eq!(
        person(&World::at("ci", &head), StepAction::DecisionsAnswered),
        Err(GateError::WrongStep {
            current: "ci".into(),
            requested: "decisions".into()
        })
    );
}

/// A change to a run that no request makes.
type Damage = fn(&mut Run);

/// A gate needs each earlier step's pass, of its current round and of the current head: a run
/// that lacks one, however it came to, neither passes nor is reported as reached.
#[test]
fn a_gate_needs_every_earlier_pass_of_this_round_and_head() {
    let head = sha(1);
    let damage: [(&str, Damage); 3] = [
        ("missing", |run| {
            run.evidence.remove("ci");
        }),
        ("of an earlier round", |run| {
            run.rounds.insert("ci".into(), 2);
        }),
        ("of another head", |run| {
            let stale = evidence("ci", &sha(2));
            run.evidence.get_mut("ci").unwrap().fields = stale;
        }),
    ];
    for (what, damage) in damage {
        let mut world = World::at("merge", &head);
        let gate = |world: &World| {
            let ready = Readiness::Ready(ClaimMode::Fresh);
            let facts = StepFacts {
                task: &world.parent,
                definition: &world.definition,
                run: &world.run,
                decisions: &[],
                readiness: ready,
                spawned: None,
                now: world.parent.created_at,
            };
            check_gate(&facts, &agent(REPORTER), None, "merge")
        };
        assert_eq!(gate(&world), Ok(()));
        damage(&mut world.run);
        let missing = GateError::EarlierGate("ci".into());
        assert_eq!(gate(&world), Err(missing.clone()), "{what}");
        let fields = evidence("merge", &head);
        let passed = world.decide(
            REPORTER,
            &Credential::NoToken,
            None,
            passing("merge", &fields),
        );
        assert_eq!(passed, Err(missing), "{what}");
    }
}

/// An open decision shuts the gate of the `decision` step, and no other's.
#[test]
fn an_open_decision_shuts_only_the_decision_steps_gate() {
    let head = sha(1);
    let asked = |world: &World| {
        let facts = StepFacts {
            task: &world.parent,
            definition: &world.definition,
            run: &world.run,
            decisions: &world.open,
            readiness: Readiness::Ready(ClaimMode::Fresh),
            spawned: None,
            now: world.parent.created_at,
        };
        check_gate(&facts, &agent(REPORTER), None, &world.run.step)
    };
    let mut world = World::at("audit", &head);
    world.open = vec![question()];
    world.pass("audit", &head, "");
    assert_eq!(world.run.step, "decisions");
    assert_eq!(asked(&world), Err(GateError::OpenDecisions));
    world.open.clear();
    assert_eq!(asked(&world), Ok(()));
    let mut world = World::at("merge", &head);
    world.open = vec![question()];
    assert_eq!(asked(&world), Ok(()));
}

/// The gate answers its caller: what a step's `by` rule refuses, the read refuses too.
#[test]
fn a_gate_is_shut_to_a_caller_who_may_not_report_its_step() {
    let asked = |world: &World, by: StepBy, caller: &str, launcher: Option<&str>| {
        let mut definition = world.definition.clone();
        let merge = definition.step.iter_mut().find(|s| s.name == "merge");
        merge.unwrap().by = Some(by);
        let facts = StepFacts {
            task: &world.parent,
            definition: &definition,
            run: &world.run,
            decisions: &[],
            readiness: Readiness::Ready(ClaimMode::Fresh),
            spawned: None,
            now: world.parent.created_at,
        };
        check_gate(&facts, &agent(caller), launcher, "merge")
    };
    let world = World::at("merge", &sha(1));
    assert!(
        world.run.authors.contains(&agent(WORKER)),
        "the holder of build"
    );
    for (by, caller, launcher, answer) in [
        (StepBy::NotAuthor, WORKER, None, Err(GateError::Author)),
        (StepBy::NotAuthor, REPORTER, None, Ok(())),
        // An author's namesake on another machine is another agent.
        (StepBy::NotAuthor, "pc:worker", None, Ok(())),
        (StepBy::Anyone, WORKER, None, Ok(())),
        (StepBy::Person, REPORTER, None, Err(GateError::Reporter)),
        (StepBy::Person, "mac:human", None, Ok(())),
        (
            StepBy::Person,
            "mac:human",
            Some("rex-agent"),
            Err(GateError::Reporter),
        ),
    ] {
        assert_eq!(
            asked(&world, by, caller, launcher),
            answer,
            "{by:?} {caller}"
        );
    }
    // Where the run is comes first, whoever asks.
    let early = World::at("ci", &sha(1));
    assert!(matches!(
        asked(&early, StepBy::NotAuthor, WORKER, None),
        Err(GateError::WrongStep { .. })
    ));
}

/// A person, an agent named `human` that no launcher started, answers any decision; an agent
/// answers only one addressed to it.
#[test]
fn only_its_addressee_or_a_person_answers_a_decision() {
    let to_person = DecisionAddressee::Person;
    let to_agent = DecisionAddressee::Agent(agent("mac:orch"));
    for (caller, launcher, person, addressed) in [
        ("mac:human", None, true, true),
        ("pc:human", None, true, true),
        // A worker that calls itself human was started by a launcher.
        ("mac:human", Some("rex-agent"), false, false),
        ("mac:orch", None, false, true),
        ("mac:orch", Some("rex-agent"), false, true),
        ("pc:orch", None, false, false),
        (WORKER, None, false, false),
    ] {
        let caller = agent(caller);
        let context = format!("{caller} from {launcher:?}");
        assert_eq!(to_person.may_answer(&caller, launcher), person, "{context}");
        assert_eq!(
            to_agent.may_answer(&caller, launcher),
            addressed,
            "{context}"
        );
    }
}

/// The definition with one change, and what `validate` says of it.
fn validated(change: impl FnOnce(&mut Value)) -> Result<(), ProcedureError> {
    let mut definition = definition_json();
    change(&mut definition);
    let definition: ProcedureDef = serde_json::from_value(definition).unwrap();
    let verdict = definition.validate();
    // A run can't start on a definition that isn't valid.
    let parent = held("pr-1", WORKER, token(0));
    let started = Run::start(
        &parent,
        &definition,
        1,
        Evidence::new(),
        &[],
        &agent(REPORTER),
        parent.created_at,
    );
    assert_eq!(
        started.map(drop),
        verdict.clone().map_err(GateError::Definition)
    );
    verdict
}

#[test]
fn a_definition_needs_one_pass_path_and_failures_that_go_back() {
    assert_eq!(validated(|_| {}), Ok(()));
    for steps in [0, 17] {
        let step = |n: usize| json!({"name": format!("s{n}"), "kind": "decision"});
        let steps: Vec<Value> = (0..steps).map(step).collect();
        assert_eq!(
            validated(|d| d["step"] = json!(steps)),
            Err(ProcedureError::StepCount)
        );
    }
    let long = "n".repeat(65);
    for name in ["", "a b", "a/b", "ñ", long.as_str()] {
        let refused = Err(ProcedureError::Name(name.into()));
        assert_eq!(validated(|d| d["name"] = json!(name)), refused);
        assert_eq!(validated(|d| d["step"][5]["name"] = json!(name)), refused);
    }
    assert_eq!(
        validated(|d| d["step"][5]["name"] = json!("ci")),
        Err(ProcedureError::DuplicateStep("ci".into()))
    );
    for edge in ["next", "on_fail"] {
        assert_eq!(
            validated(|d| d["step"][2][edge] = json!("nowhere")),
            Err(ProcedureError::UnknownStep("nowhere".into()))
        );
    }
    // A loop, and a step nothing leads to.
    for next in ["build", "issue"] {
        assert_eq!(
            validated(|d| d["step"][3]["next"] = json!(next)),
            Err(ProcedureError::PassPath)
        );
    }
    for target in ["ci", "merge"] {
        assert_eq!(
            validated(|d| d["step"][1]["on_fail"] = json!(target)),
            Err(ProcedureError::FailurePath("ci".into()))
        );
    }
}

#[test]
fn a_definitions_gates_heads_and_templates_are_checked() {
    let gates: [(usize, &str, Value); 8] = [
        (0, "by", json!("anyone")),
        (0, "breach", json!(true)),
        (1, "by", Value::Null),
        (1, "by", json!("task_holder")),
        (1, "breach", json!(true)),
        (2, "task", Value::Null),
        (3, "evidence", json!({"n": "int"})),
        (4, "task", json!({"title": "T", "body": ""})),
    ];
    for (step, field, value) in gates {
        assert_eq!(
            validated(|d| d["step"][step][field] = value.clone()),
            Err(ProcedureError::Gate(PATH[step].into())),
            "{field} = {value}"
        );
    }
    // Work and task steps may name the reporter they have anyway.
    for (step, by) in [(0, "holder"), (2, "task_holder")] {
        assert_eq!(validated(|d| d["step"][step]["by"] = json!(by)), Ok(()));
    }
    // A head field needs a reset step, a `sha` in some step, and no check of it before the
    // reset.
    let heads: [fn(&mut Value); 5] = [
        |d| d["on_new_head"] = Value::Null,
        |d| d["head"] = Value::Null,
        |d| d["head"] = json!("commit"),
        |d| d["step"][4]["evidence"]["head"] = json!("text"),
        |d| d["on_new_head"] = json!("audit"),
    ];
    for change in heads {
        assert_eq!(validated(change), Err(ProcedureError::Head));
    }
    // A template names only what an earlier step recorded.
    let long = "b".repeat(64 * 1024 + 1);
    for (field, text) in [
        ("title", "Audit {closed}"),
        ("title", " "),
        ("body", "{head"),
        ("body", "head}"),
        ("body", long.as_str()),
    ] {
        assert_eq!(
            validated(|d| d["step"][2]["task"][field] = json!(text)),
            Err(ProcedureError::Template("audit".into())),
            "{field}"
        );
    }
}

/// Only a check step names checks: 1 to 32 different names, each 1 to 200 characters, not
/// blank, with no control characters. Anything else in a name is the reporter's to understand.
#[test]
fn only_a_check_step_names_checks_and_their_form_is_checked() {
    let with = |step: usize, checks: Value| validated(|d| d["step"][step]["checks"] = checks);
    let named = |n: usize| json!((0..n).map(|i| format!("check {i}")).collect::<Vec<_>>());
    let wide = "é".repeat(200);
    for checks in [
        Value::Null,
        named(1),
        named(32),
        json!(["Test (linux, 1/3)", "test (linux, 1/3)", "✓ lint", wide]),
    ] {
        assert_eq!(with(1, checks.clone()), Ok(()), "{checks}");
    }
    let refused = |step: usize| Err(ProcedureError::Checks(PATH[step].into()));
    for checks in [
        json!([]),
        named(33),
        json!(["check", "deny", "check"]),
        json!([""]),
        json!([" "]),
        json!(["check\n"]),
        json!(["a\u{85}b"]),
        json!(["check", "é".repeat(201)]),
    ] {
        assert_eq!(with(1, checks.clone()), refused(1), "{checks}");
    }
    // The refusal names the rule that a blank name breaks, since it meets the others.
    assert_eq!(
        with(1, json!([" "])).unwrap_err().to_string(),
        "invalid checks at ci: only a check step names them, 1 to 32 different names, each 1 to \
         200 characters, not blank, with no control characters"
    );
    for step in [0, 2, 3, 4, 5] {
        assert_eq!(with(step, named(1)), refused(step));
        assert_eq!(with(step, Value::Null), Ok(()));
    }
    // A definition without checks is stored as it was before there were any.
    let bare = serde_json::to_value(definition()).unwrap();
    assert_eq!(bare["step"][1].get("checks"), None);
}

/// `n` evidence fields of type `text`, each name as long as a name may be.
fn text_fields(n: usize) -> Value {
    let fields = (0..n).map(|i| (format!("{i:0>64}"), json!("text")));
    Value::Object(fields.collect())
}

/// 16 `record` steps, `s0` to `s15`, that each need `fields` of evidence, as the start does.
fn wide_definition(fields: usize) -> Value {
    let step = |n: usize| {
        let mut step = json!({"name": format!("s{n}"), "kind": "record", "by": "anyone",
            "evidence": text_fields(fields)});
        if n < 15 {
            step["next"] = json!(format!("s{}", n + 1));
        }
        step
    };
    let steps: Vec<Value> = (0..16).map(step).collect();
    json!({"name": "wide", "start": {"evidence": text_fields(fields)}, "step": steps})
}

/// A step and the start each need at most 32 evidence fields, with names as steps have.
#[test]
fn a_definitions_evidence_fields_are_limited_and_named() {
    let long = "n".repeat(65);
    for (at, step) in [("[start]", None), ("ci", Some(1))] {
        let with = |evidence: Value| {
            validated(|d| match step {
                Some(n) => d["step"][n]["evidence"] = evidence,
                None => d["start"] = json!({"evidence": evidence}),
            })
        };
        let refused = Err(ProcedureError::EvidenceCount(at.into()));
        assert_eq!(with(text_fields(33)), refused, "{at}");
        for name in ["", "a b", "a/b", "{x}", "ñ", long.as_str()] {
            let refused = Err(ProcedureError::Name(name.into()));
            assert_eq!(with(json!({ name: "text" })), refused, "{at}");
        }
    }
    // Every step and the start at the limit, and past it. The last is the audit's case: 17
    // blocks of 6,800 fields, which let one run hold about 67 MiB.
    for (fields, valid) in [(32, true), (33, false), (6_800, false)] {
        let wide: ProcedureDef = serde_json::from_value(wide_definition(fields)).unwrap();
        assert_eq!(wide.validate().is_ok(), valid, "{fields}");
    }
}

/// The largest evidence a valid definition lets a run hold, every value 200 four-byte
/// characters and each pass naming the head beside its own fields, and with it 64 heads and 64
/// authors: under 500 KB (docs/procedures.md, "The run").
#[test]
fn a_runs_evidence_is_bounded_by_its_definition() {
    let mut wide = wide_definition(32);
    wide["head"] = json!("head");
    wide["on_new_head"] = json!("s0");
    let first = wide["step"][0]["evidence"].as_object_mut().unwrap();
    first.remove(&format!("{:0>64}", 31));
    first.insert("head".into(), json!("sha"));
    let definition: ProcedureDef = serde_json::from_value(wide).unwrap();
    let head = format!("{:064x}", 64);
    let full = |fields: usize| -> Evidence {
        let value = "\u{1f980}".repeat(200);
        let fields = (0..fields).map(|i| (format!("{i:0>64}"), json!(value)));
        serde_json::from_value(Value::Object(fields.collect())).unwrap()
    };
    let mut world = World::new();
    world.definition = definition;
    let (parent, reporter) = (&world.parent, agent(REPORTER));
    let started = Run::start(
        parent,
        &world.definition,
        1,
        full(32),
        &[],
        &reporter,
        parent.created_at,
    );
    world.run = started.unwrap().run;
    for n in 1..=64 {
        let action = StepAction::Head(&format!("{n:064x}"));
        world.run = world
            .decide(REPORTER, &Credential::NoToken, None, action)
            .unwrap()
            .run;
    }
    for n in 0..64 {
        let name = format!("m{n:0>31}:{n:0>48}");
        world.run.add_author(&agent(&name)).unwrap();
    }
    for n in 0..16 {
        let mut fields = full(if n == 0 { 31 } else { 32 });
        fields.insert("head".into(), serde_json::from_value(json!(head)).unwrap());
        let step = format!("s{n}");
        let action = passing(&step, &fields);
        world.run = world
            .decide(REPORTER, &Credential::NoToken, None, action)
            .unwrap()
            .run;
    }
    assert_eq!(world.run.ended, Some(RunEnd::Done));
    assert_eq!(world.run.evidence.len(), 16);
    let bytes = serde_json::to_vec(&world.run).unwrap().len();
    assert!((470_000..500_000).contains(&bytes), "{bytes}");
}

/// A run takes 64 authors and no more: a 65th agent's claim, pass or head is refused, while
/// one recorded already is still taken.
#[test]
fn a_65th_author_is_refused() {
    let mut world = World::new();
    assert_eq!(world.run.authors, BTreeSet::from([agent(WORKER)]));
    for n in 2..=64 {
        let author = agent(&format!("mac:author-{n}"));
        assert_eq!(world.run.add_author(&author), Ok(()), "{n}");
    }
    let full = world.run.clone();
    assert_eq!(full.authors.len(), 64);
    let refused = world.run.add_author(&agent("mac:author-65"));
    assert_eq!(refused, Err(GateError::AuthorLimit));
    assert_eq!(world.run.add_author(&agent("mac:author-64")), Ok(()));
    assert_eq!(world.run, full);

    // The holder of the run's task reports a head as its author.
    world.parent = held("pr-1", "mac:author-65", token(0));
    let head = sha(1);
    let action = StepAction::Head(&head);
    let refused = world.decide("mac:author-65", &holding(0), None, action);
    assert_eq!(refused, Err(GateError::AuthorLimit));
    world.parent = held("pr-1", "mac:author-64", token(0));
    let taken = world.decide("mac:author-64", &holding(0), None, action);
    assert_eq!(taken.unwrap().run.head, Some(head));
}

/// A run sees 64 heads and no more; it can still go back to one it has seen.
#[test]
fn a_65th_head_is_refused() {
    let mut world = World::new();
    for n in 1..=64 {
        let action = StepAction::Head(&sha(n));
        let change = world.decide(REPORTER, &Credential::NoToken, None, action);
        world.store(change.unwrap(), "");
    }
    assert_eq!(world.run.heads.len(), 64);
    let (seen, new) = (sha(1), sha(65));
    for credential in [Credential::NoToken, Credential::Force] {
        let refused = world.decide(REPORTER, &credential, None, StepAction::Head(&new));
        assert_eq!(refused, Err(GateError::HeadLimit));
    }
    // A pass of the `work` step that names a new head reports it too.
    let fields = evidence("build", &new);
    let refused = world.decide(WORKER, &holding(0), None, passing("build", &fields));
    assert_eq!(refused, Err(GateError::HeadLimit));
    let back = forced(&world, StepAction::Head(&seen)).unwrap();
    assert_eq!((back.run.heads.len(), back.run.head), (64, Some(seen)));
}

/// A run starts on an open task that isn't an epic and follows no live run, at a version from 1.
#[test]
fn a_run_starts_only_on_a_task_that_can_follow_it() {
    let world = World::new();
    let start = |version: u32, change: &dyn Fn(&mut TaskParts)| {
        let mut parts = world.parent.clone().into_parts();
        parts.state = TaskState::Open;
        change(&mut parts);
        let task = Task::new(parts).unwrap();
        let (by, now) = (agent(REPORTER), task.created_at);
        let none = Evidence::new();
        Run::start(&task, &world.definition, version, none, &[], &by, now).map(drop)
    };
    let following = |run: &Run| {
        let run = run.clone();
        move |parts: &mut TaskParts| parts.procedure = Some(Box::new(run.clone()))
    };
    assert_eq!(start(1, &|_| {}), Ok(()));
    let ended = world.run.abandon().unwrap().run;
    assert_eq!(start(1, &following(&ended)), Ok(()), "its last run ended");
    let refused = Err(GateError::CannotStart);
    assert_eq!(start(1, &following(&world.run)), refused, "a live run");
    assert_eq!(start(0, &|_| {}), refused, "version 0");
    let epic = |parts: &mut TaskParts| parts.kind = TaskKind::Epic;
    assert_eq!(start(1, &epic), refused, "an epic");
    let closed = |parts: &mut TaskParts| {
        parts.state = TaskState::Closed(Closure {
            outcome: Outcome::Done,
            report: None,
        });
    };
    assert_eq!(start(1, &closed), refused, "a closed task");
}

/// Each kind of evidence takes its own values and no other's.
#[test]
fn evidence_is_taken_by_its_kind() {
    let text = "\u{e9}".repeat(200);
    let cases: [(&str, Vec<Value>, Vec<Value>); 4] = [
        ("int", vec![json!(-7)], vec![json!("7")]),
        (
            "sha",
            vec![json!(sha(1)), json!("f".repeat(64))],
            vec![
                json!(7),
                json!("g".repeat(40)),
                json!("A".repeat(40)),
                json!("abc"),
            ],
        ),
        (
            "text",
            vec![json!(""), json!(text)],
            vec![json!(7), json!(format!("{text}a")), json!("a\u{7}")],
        ),
        (
            "task",
            vec![json!("pr-1")],
            vec![json!(7), json!("pr"), json!("PR-1")],
        ),
    ];
    let parent = held("pr-1", WORKER, token(0));
    for (kind, taken, refused) in cases {
        let mut definition = definition_json();
        definition["start"] = json!({"evidence": {"field": kind}});
        let definition: ProcedureDef = serde_json::from_value(definition).unwrap();
        let start = |value: &Value| {
            let evidence = serde_json::from_value(json!({"field": value})).unwrap();
            let (by, now) = (agent(REPORTER), parent.created_at);
            Run::start(&parent, &definition, 1, evidence, &[], &by, now).map(drop)
        };
        for value in &taken {
            assert_eq!(start(value), Ok(()), "{kind}: {value}");
        }
        for value in &refused {
            let wrong = Err(GateError::Evidence("field".into()));
            assert_eq!(start(value), wrong, "{kind}: {value}");
        }
    }
}

/// A spawned task's body is at most 64 KiB, as a template and once its fields are filled in.
#[test]
fn a_spawned_tasks_body_names_its_task_and_is_at_most_64_kib() {
    let head = sha(1);
    let most = 64 * 1024;
    let spawned = |body: &str| {
        let mut definition = definition_json();
        definition["step"][2]["task"]["body"] = json!(body);
        let mut world = World::new();
        world.definition = serde_json::from_value(definition).unwrap();
        world.definition.validate().unwrap();
        world.pass("build", &head, "");
        let fields = evidence("ci", &head);
        world
            .decide(REPORTER, &Credential::NoToken, None, passing("ci", &fields))
            .map(|change| change.spawn.unwrap().body)
    };
    assert_eq!(
        spawned("{id}: {title} at {head}"),
        Ok(format!("pr-1: Review at {head}"))
    );
    let whole = "b".repeat(most);
    assert_eq!(spawned(&whole).as_ref(), Ok(&whole));
    let filled = "b".repeat(most - head.len());
    assert_eq!(
        spawned(&format!("{filled}{{head}}")),
        Ok(format!("{filled}{head}"))
    );
    assert_eq!(
        spawned(&format!("{filled}b{{head}}")),
        Err(GateError::SpawnText)
    );
}

/// A spawned task is the one its run awaits only while the run is live, at its step, in its
/// round, and awaits that very task.
#[test]
fn a_spawned_task_is_live_only_in_its_own_round() {
    let world = World::at("audit", &sha(1));
    let (task, serves) = &world.audits[0];
    assert!(serves.is_live(&task.id, &world.run));
    let others: [fn(&mut Run); 5] = [
        |run| run.ended = Some(RunEnd::Detached),
        |run| run.step = "merge".into(),
        |run| run.round += 1,
        |run| run.awaits = None,
        |run| run.awaits = Some("pr-9".parse().unwrap()),
    ];
    for (n, change) in others.into_iter().enumerate() {
        let mut run = world.run.clone();
        change(&mut run);
        assert!(!serves.is_live(&task.id, &run), "{n}");
    }
}

/// `exclude` is a set that grows, and a definition takes only the values this build enforces:
/// one it doesn't know would leave the exclusion unkept.
#[test]
fn a_definition_with_an_unknown_exclusion_is_refused() {
    let mut definition = definition_json();
    definition["step"][2]["task"]["exclude"] = json!("reviewers");
    let refused = serde_json::from_value::<ProcedureDef>(definition).unwrap_err();
    assert!(refused.to_string().contains("reviewers"), "{refused}");
}

// ---------------------------------------------------------------------------------------------
// Reports that come twice, or late
// ---------------------------------------------------------------------------------------------

/// `task` with its claim ended as `ended`, held by nobody.
fn ended(task: &Task, how: ClaimEnd) -> Task {
    let claim = task.claim().unwrap().clone();
    let mut parts = task.clone().into_parts();
    parts.state = TaskState::Open;
    parts.last_claim = Some(LastClaim::of(&claim, how));
    Task::new(parts).unwrap()
}

/// A new head sends a run back that is past the reset step, or at it if it is a `task` step,
/// whose task was for the old head. A run before it, or at a check, only records the head.
#[test]
fn a_new_head_resets_a_run_past_the_reset_step_or_at_a_task() {
    let (first, fix) = (sha(1), sha(2));
    let mut by_task = definition_json();
    by_task["on_new_head"] = json!("audit");
    by_task["step"][1]["evidence"] = json!({});
    let by_task: ProcedureDef = serde_json::from_value(by_task).unwrap();
    by_task.validate().unwrap();
    for (definition, step, round, verb) in [
        (definition(), "build", 1, EventVerb::StepReported),
        (definition(), "ci", 1, EventVerb::StepReported),
        (definition(), "audit", 2, EventVerb::StepReset),
        (by_task.clone(), "ci", 1, EventVerb::StepReported),
        (by_task, "audit", 2, EventVerb::StepReset),
    ] {
        let mut world = World::at(step, &first);
        world.definition = definition;
        let reset = world.definition.on_new_head.clone().unwrap();
        let at = if round == 1 { step } else { &reset };
        let change = world
            .decide(REPORTER, &Credential::NoToken, None, StepAction::Head(&fix))
            .unwrap();
        assert_eq!(change.events.len(), 1);
        assert_eq!(change.events[0].verb, verb, "{step}, reset to {reset}");
        assert_eq!((change.run.step.as_str(), change.run.round), (at, round));
        let void = (round == 2).then(|| world.audits[0].0.id.clone());
        assert_eq!(change.void, void, "{step}, reset to {reset}");
    }
}

/// What the store finds as the spawned task doesn't change whose token a head came with: the
/// holder of the run's own task is its author too, while an audit is live.
#[test]
fn the_runs_holder_reports_a_head_while_an_audit_is_live() {
    let world = World::at("audit", &sha(1));
    let fix = sha(2);
    let change = world.decide(WORKER, &holding(0), Some(0), StepAction::Head(&fix));
    assert_eq!(change.unwrap().run.head, Some(fix));
}

/// A verdict sent twice is no error for the auditor that gave it, and one for the auditor of an
/// earlier round.
#[test]
fn a_verdict_given_again_is_taken_only_from_its_round() {
    let head = sha(1);
    let mut world = World::at("audit", &head);
    let retry = StepAction::Retry("audit");
    let change = world.decide(REPORTER, &Credential::NoToken, None, retry);
    world.store(change.unwrap(), "mac:auditor-2");
    world.pass("audit", &head, "");
    assert_eq!(world.run.step, "merge");
    let fields = evidence("audit", &head);
    let verdict = passing("audit", &fields);
    let again = world.decide("mac:auditor-2", &holding(2), Some(1), verdict);
    assert_eq!(again.unwrap().events, []);
    let earlier = world.decide("mac:auditor-1", &holding(1), Some(0), verdict);
    assert!(
        matches!(earlier, Err(GateError::WrongStep { .. })),
        "{earlier:?}"
    );
}

/// A pass revives the claim it is given under if that has expired, and only then.
#[test]
fn a_pass_revives_only_an_expired_claim() {
    let fields = evidence("build", &sha(1));
    let mut world = World::new();
    let passed = |world: &World| world.decide(WORKER, &holding(0), None, passing("build", &fields));
    assert_eq!(passed(&world).unwrap().revive, None);
    world.parent = ended(&world.parent, ClaimEnd::Expired);
    assert_eq!(
        passed(&world).unwrap().revive,
        Some(world.parent.id.clone())
    );
}

/// The head a run already has is reported again and nothing is written, whoever reports it.
#[test]
fn the_current_head_reported_again_changes_nothing() {
    let head = sha(1);
    let world = World::at("audit", &head);
    for (who, credential) in [
        (REPORTER, Credential::NoToken),
        (REPORTER, Credential::Force),
        (WORKER, holding(0)),
    ] {
        let again = world
            .decide(who, &credential, None, StepAction::Head(&head))
            .unwrap();
        assert!(again.events.is_empty(), "{who}: {:?}", again.events);
        assert_eq!((again.run, again.void), (world.run.clone(), None));
    }
}

/// An auditor whose push someone else reported first names itself afterwards, with the token of
/// the round that report voided. It joins the authors, whatever became of its claim; if it has
/// passed the head's audit meanwhile, that pass is void.
#[test]
fn a_heads_author_can_be_named_late() {
    let (first, fix) = (sha(1), sha(2));
    let auditor = "mac:auditor-1";
    let reported = || {
        let mut world = World::at("audit", &first);
        let change = world
            .decide(REPORTER, &Credential::NoToken, None, StepAction::Head(&fix))
            .unwrap();
        world.store(change, "");
        assert!(!world.run.authors.contains(&agent(auditor)));
        world
    };
    for how in [None, Some(ClaimEnd::Expired), Some(ClaimEnd::Released)] {
        let mut world = reported();
        if let Some(how) = how {
            world.audits[0].0 = ended(&world.audits[0].0, how);
        }
        let named = world
            .decide(auditor, &holding(1), Some(0), StepAction::Head(&fix))
            .unwrap();
        assert!(named.run.authors.contains(&agent(auditor)), "{how:?}");
        assert_eq!(named.run.step, "ci");
        assert_eq!(named.events.len(), 1);
        assert_eq!(named.events[0].verb, EventVerb::StepReported);
        // Another agent with that token wrote nothing.
        let stolen = world.decide(REPORTER, &holding(1), Some(0), StepAction::Head(&fix));
        assert!(
            matches!(stolen, Err(GateError::LeaseLost(_))),
            "{how:?}: {stolen:?}"
        );
    }
    // A round that is live still needs its claim.
    let mut world = World::at("audit", &first);
    world.audits[0].0 = ended(&world.audits[0].0, ClaimEnd::Released);
    assert_eq!(
        world.decide(auditor, &holding(1), Some(0), StepAction::Head(&fix)),
        Err(GateError::LeaseLost(LeaseLost::Released))
    );

    let mut world = reported();
    world.pass("ci", &fix, auditor);
    world.pass("audit", &fix, "");
    assert_eq!(world.run.step, "merge");
    let named = world
        .decide(auditor, &holding(1), Some(0), StepAction::Head(&fix))
        .unwrap();
    assert_eq!((named.run.step.as_str(), named.run.round), ("ci", 3));
    assert_eq!(named.run.evidence.keys().collect::<Vec<_>>(), ["build"]);
    assert_eq!(named.events[0].verb, EventVerb::StepReset);
}

/// A lost claim on a `work` step is said before where the run is, for a failure as for a pass.
/// A caller with no token, or with the claim's own, is told the wrong step.
#[test]
fn a_stale_token_is_lease_lost_before_the_wrong_step() {
    let head = sha(1);
    let world = World::at("ci", &head);
    let fields = evidence("build", &head);
    let fail = StepAction::Fail {
        step: "build",
        head: None,
        reason: "bugs",
    };
    for action in [passing("build", &fields), fail] {
        for (who, credential) in [(WORKER, holding(5)), (REPORTER, holding(0))] {
            let lost = world.decide(who, &credential, None, action);
            assert!(
                matches!(lost, Err(GateError::LeaseLost(_))),
                "{action:?}: {lost:?}"
            );
        }
    }
    for credential in [holding(0), Credential::NoToken] {
        assert_eq!(
            world.decide(WORKER, &credential, None, fail),
            Err(GateError::WrongStep {
                current: "ci".into(),
                requested: "build".into(),
            })
        );
    }
    let world = World::new();
    assert_eq!(
        world.decide(WORKER, &Credential::NoToken, None, fail),
        Err(GateError::NoToken)
    );
}

/// The same report of a run's last pass, or of its breach, writes nothing and is no error,
/// though the run has ended and its end released the claim that gave it. Any other is refused.
#[test]
fn a_repeat_of_a_runs_last_report_is_no_error() {
    let head = sha(1);
    let issue = evidence("issue", &head);
    let mut world = World::at("issue", &head);
    world.pass("issue", &head, "");
    assert_eq!(world.run.ended, Some(RunEnd::Done));
    let report = |world: &World, step: &str, fields: &Evidence| {
        world.decide(REPORTER, &Credential::NoToken, None, passing(step, fields))
    };
    assert_eq!(report(&world, "issue", &issue).unwrap().events, []);
    let other: Evidence = serde_json::from_value(json!({"closed": 542})).unwrap();
    assert_eq!(report(&world, "issue", &other), Err(GateError::Ended));
    // An earlier audit's verdict repeated without its token leads to no spawned task, and an
    // ended run has no round to call void.
    let audit = evidence("audit", &head);
    assert_eq!(report(&world, "audit", &audit), Err(GateError::Ended));

    for merged in [sha(1), sha(2)] {
        let mut world = World::at("audit", &head);
        let fields = evidence("merge", &merged);
        world.run = report(&world, "merge", &fields).unwrap().run;
        assert_eq!(world.run.ended, Some(RunEnd::Breached));
        assert_eq!(report(&world, "merge", &fields).unwrap().events, []);
        let another = evidence("merge", &sha(3));
        assert_eq!(report(&world, "merge", &another), Err(GateError::Ended));
    }

    // A run of one `work` step: its pass closes the task, and so ends the claim.
    let mut world = World::new();
    world.definition =
        serde_json::from_value(json!({"name": "pr", "step": [{"name": "build", "kind": "work"}]}))
            .unwrap();
    let none = Evidence::new();
    let last = passing("build", &none);
    world.run = world.decide(WORKER, &holding(0), None, last).unwrap().run;
    assert_eq!(world.run.ended, Some(RunEnd::Done));
    world.parent = ended(&world.parent, ClaimEnd::Released);
    let again = world.decide(WORKER, &holding(0), None, last).unwrap();
    assert_eq!(again.events, []);
    let stranger = world.decide(WORKER, &holding(5), None, last);
    assert!(
        matches!(stranger, Err(GateError::LeaseLost(_))),
        "{stranger:?}"
    );
}

/// A second merge reported for the head that was merged is refused, and the first one's
/// evidence stays. One of another head is a breach, as at any time.
#[test]
fn a_second_report_of_a_passed_breach_step_is_refused() {
    let (head, other) = (sha(1), sha(2));
    let mut world = World::at("merge", &head);
    world.definition.step[4]
        .evidence
        .insert("merge".into(), muster_core::EvidenceKind::Sha);
    let merged = |merge: &str, head: &str| -> Evidence {
        serde_json::from_value(json!({"merge": merge, "head": head})).unwrap()
    };
    let report = |world: &World, fields: &Evidence| {
        world.decide(
            REPORTER,
            &Credential::NoToken,
            None,
            passing("merge", fields),
        )
    };
    let first = report(&world, &merged(&sha(8), &head)).unwrap();
    world.store(first, "");
    assert_eq!(world.run.step, "issue");
    assert_eq!(
        report(&world, &merged(&sha(9), &head)),
        Err(GateError::WrongStep {
            current: "issue".into(),
            requested: "merge".into()
        })
    );
    let breach = report(&world, &merged(&sha(9), &other)).unwrap();
    assert_eq!(breach.run.ended, Some(RunEnd::Breached));
}

/// A run's task may have the longest title there is: the spawned task's is cut to fit, with its
/// round whole.
#[test]
fn a_spawned_tasks_title_is_cut_to_fit() {
    let head = sha(1);
    // The longest that fits is whole.
    let mut world = World::new();
    let mut parts = world.parent.clone().into_parts();
    parts.title = Title::new("é".repeat(194)).unwrap();
    world.parent = Task::new(parts).unwrap();
    world.pass("build", &head, "");
    let fields = evidence("ci", &head);
    let ci = passing("ci", &fields);
    let change = world.decide(REPORTER, &Credential::NoToken, None, ci);
    assert_eq!(
        change.unwrap().spawn.unwrap().title.as_str(),
        format!("Audit {}", "é".repeat(194))
    );

    let mut world = World::new();
    let mut parts = world.parent.clone().into_parts();
    parts.title = Title::new("é".repeat(200)).unwrap();
    world.parent = Task::new(parts).unwrap();
    world.pass("build", &head, "");
    let fields = evidence("ci", &head);
    let ci = passing("ci", &fields);
    let change = world
        .decide(REPORTER, &Credential::NoToken, None, ci)
        .unwrap();
    let title = change.spawn.clone().unwrap().title;
    assert_eq!(title.as_str().chars().count(), 200);
    assert!(title.as_str().starts_with("Audit éé") && title.as_str().ends_with("é…"));
    world.store(change, "mac:auditor-1");
    let retry = StepAction::Retry("audit");
    let again = world
        .decide(REPORTER, &Credential::NoToken, None, retry)
        .unwrap();
    let title = again.spawn.unwrap().title;
    assert_eq!(title.as_str().chars().count(), 200);
    assert!(title.as_str().ends_with("é… (round 2)"), "{title:?}");
}

// ---------------------------------------------------------------------------------------------
// Events, closes and decisions
// ---------------------------------------------------------------------------------------------

/// A change's events carry the run without its report, however many `decision` steps pass at
/// once, and the id of the task it spawns is in the run and in the event that entered its step.
#[test]
fn no_event_carries_the_report_and_the_last_names_the_spawned_task() {
    let mut steps = vec![json!({"name": "build", "kind": "work", "next": "d0"})];
    for n in 0..14 {
        let next = if n == 13 {
            "audit".to_owned()
        } else {
            format!("d{}", n + 1)
        };
        steps.push(json!({"name": format!("d{n}"), "kind": "decision", "next": next}));
    }
    steps.push(json!({"name": "audit", "kind": "task", "task": {"title": "Audit", "body": ""}}));
    let mut world = World::new();
    world.definition = serde_json::from_value(json!({"name": "pr", "step": steps})).unwrap();
    world.definition.validate().unwrap();
    let none = Evidence::new();
    let mut change = world
        .decide(WORKER, &holding(0), None, passing("build", &none))
        .unwrap();
    assert_eq!(change.events.len(), 15);
    assert_eq!(change.run.report.as_deref(), Some("built"));
    assert!(change.events.iter().all(|e| e.after.report.is_none()));
    let id = "pr-2".parse().unwrap();
    change.spawned(&id);
    assert_eq!(change.run.awaits.as_ref(), Some(&id));
    let named: Vec<bool> = change
        .events
        .iter()
        .map(|e| e.after.awaits.is_some())
        .collect();
    assert_eq!(named.iter().filter(|named| **named).count(), 1);
    assert_eq!(named.last(), Some(&true));
}

/// The report is the `work` step's, so it is written in that step's event even when the pass
/// carries a new head that enters a `decision` step first: that step passes on its own, in an
/// event before the work step's.
#[test]
fn the_work_steps_event_gives_the_report_after_a_new_head_passes_a_decision() {
    let steps = json!([
        {"name": "ask", "kind": "decision", "next": "build"},
        {"name": "build", "kind": "work", "evidence": {"head": "sha"}, "next": "audit"},
        {"name": "audit", "kind": "task", "task": {"title": "Audit", "body": ""}}
    ]);
    let mut world = World::new();
    let named = json!({"name": "pr", "head": "head", "on_new_head": "ask", "step": steps});
    world.definition = serde_json::from_value(named).unwrap();
    world.definition.validate().unwrap();
    world.run.step = "build".into();
    world.run.head = Some(sha(1));
    world.run.heads.insert(sha(1));
    let at_two = evidence("build", &sha(2));
    let change = world
        .decide(WORKER, &holding(0), None, passing("build", &at_two))
        .unwrap();
    let gave: Vec<(EventVerb, bool)> = change
        .events
        .iter()
        .map(|e| (e.verb, e.gave_report))
        .collect();
    assert_eq!(
        gave,
        [
            (EventVerb::StepReset, false),
            (EventVerb::StepPassed, false),
            (EventVerb::StepPassed, true),
        ],
        "the decision's pass is the first and gives no report"
    );
    assert_eq!(change.run.report.as_deref(), Some("built"));
}

/// Whoever fails a `work` step did the work, so the run records them as an author, as a pass
/// does: the one who sends the work back may not audit it either.
#[test]
fn a_failed_work_step_records_its_holder_as_an_author() {
    let steps = json!([
        {"name": "first", "kind": "work", "next": "second"},
        {"name": "second", "kind": "work", "on_fail": "first"}
    ]);
    let mut world = World::new();
    world.definition = serde_json::from_value(json!({"name": "pr", "step": steps})).unwrap();
    world.definition.validate().unwrap();
    world.run.step = "second".into();
    world.run.authors.clear();
    // The claim ended, and the failure revives it, so the run has not met its holder before:
    // only the failure can name it an author.
    world.parent = ended(&world.parent, ClaimEnd::Expired);
    let fail = StepAction::Fail {
        step: "second",
        head: None,
        reason: "not this way",
    };
    let change = world.decide(WORKER, &holding(0), None, fail).unwrap();
    assert_eq!(change.run.step, "first");
    assert!(change.run.authors.contains(&agent(WORKER)));
}

/// A live run keeps its task from being closed as `done`, by its holder and by `--force`; any
/// other outcome goes through, and abandons the run with the round it awaits.
#[test]
fn only_the_run_closes_its_task_as_done() {
    let world = World::at("audit", &sha(1));
    let close = |outcome, credential: &Credential, run: &Run| {
        let mut parts = world.parent.clone().into_parts();
        parts.procedure = Some(Box::new(run.clone()));
        let task = Task::new(parts).unwrap();
        let waiting = Readiness::NotReady(NotReady::ProcedureWaiting);
        let action = HolderAction::Close(outcome);
        decide_holder_action(action, credential, &task, waiting, task.created_at)
    };
    let abandoned = world.run.abandon().unwrap();
    assert_eq!(abandoned.run.ended, Some(RunEnd::Abandoned));
    assert_eq!(abandoned.void, world.run.awaits);
    assert_eq!(abandoned.events[0].verb, EventVerb::ProcedureEnded);
    assert_eq!(abandoned.run.abandon(), None);
    for credential in [holding(0), Credential::Force] {
        let refused = close(Outcome::Done, &credential, &world.run);
        let live = HolderRefusal::LiveRun {
            step: "audit".into(),
        };
        assert_eq!(refused, Err(live));
        assert!(close(Outcome::Wontfix, &credential, &world.run).is_ok());
        assert!(close(Outcome::Done, &credential, &abandoned.run).is_ok());
    }
    // A stale token is still "lease lost".
    let stale = close(Outcome::Done, &holding(7), &world.run);
    assert!(
        matches!(stale, Err(HolderRefusal::LeaseLost(_))),
        "{stale:?}"
    );
}

fn raised(
    held: &[Decision],
    live: Option<(&Run, &ProcedureDef)>,
    question: &str,
    options: &[String],
) -> Result<Vec<Decision>, DecisionError> {
    let now = "2026-12-12T00:00:00Z".parse().unwrap();
    let to = DecisionAddressee::Person;
    raise_decision(held, live, question, options, &to, &agent(WORKER), now)
}

fn answered(held: &[Decision], n: u32, answer: &str) -> Result<Vec<Decision>, DecisionError> {
    let now = "2026-12-12T01:00:00Z".parse().unwrap();
    answer_decision(held, n, answer, &agent("mac:human"), None, now)
}

/// A task holds 20 decisions of 8 KiB. A 21st takes the place of the oldest answered one, and
/// no number is ever used twice.
#[test]
fn a_tasks_decisions_are_limited() {
    let mut held = Vec::new();
    for n in 1..=20 {
        held = raised(&held, None, "Which?", &[]).unwrap();
        assert_eq!(held.last().unwrap().n, n);
    }
    assert_eq!(held.len(), DECISIONS);
    assert_eq!(
        raised(&held, None, "Which?", &[]),
        Err(DecisionError::TooMany)
    );
    held = answered(&held, 3, "that").unwrap();
    held = raised(&held, None, "Which?", &[]).unwrap();
    assert_eq!(held.len(), DECISIONS);
    assert!(held.iter().all(|d| d.n != 3));
    assert_eq!(held.last().unwrap().n, 21);

    let whole = "q".repeat(DECISION_BYTES - 2);
    let options = |text: &str| vec![text.to_owned()];
    assert!(raised(&[], None, &whole, &options("ab")).is_ok());
    assert_eq!(
        raised(&[], None, &whole, &options("abc")),
        Err(DecisionError::QuestionSize)
    );
    assert_eq!(raised(&[], None, " ", &[]), Err(DecisionError::NoQuestion));
}

/// An option costs bytes of text, so the 8 KiB means nothing if an option can have none: a
/// request of 50,000 empty options is about 150 KB of JSON that every later write of the run
/// writes again, 20 times over (the audit of #755 timed `answer` and `procedure start` out with
/// 12 such questions). An empty option is refused and the number of options capped.
#[test]
fn a_question_takes_no_empty_option_and_few_options() {
    let empties = vec![String::new(); 50_000];
    assert_eq!(
        raised(&[], None, "Which?", &empties),
        Err(DecisionError::TooManyOptions)
    );
    assert_eq!(
        raised(&[], None, "Which?", &[String::new()]),
        Err(DecisionError::NoOption)
    );
    let blank = vec!["a".to_owned(), " \n".to_owned()];
    assert_eq!(
        raised(&[], None, "Which?", &blank),
        Err(DecisionError::NoOption)
    );
    let ten = vec!["a".to_owned(); DECISION_OPTIONS];
    assert_eq!(raised(&[], None, "Which?", &ten).unwrap()[0].options, ten);
    let eleven = vec!["a".to_owned(); DECISION_OPTIONS + 1];
    assert_eq!(
        raised(&[], None, "Which?", &eleven),
        Err(DecisionError::TooManyOptions)
    );
    // Whatever the options, a task's decisions stay small: 20 questions of 8 KiB each.
    let mut held = Vec::new();
    for _ in 0..DECISIONS {
        held = raised(&held, None, "Which?", &ten).unwrap();
    }
    let json = serde_json::to_string(&held).unwrap();
    assert!(json.len() < DECISIONS * 1024, "{}", json.len());
}

/// A question waits for an answer at the run's `decision` step, so it is taken up to there and
/// refused after. A task with no live run takes one at any time.
#[test]
fn a_run_past_its_decision_step_takes_no_question() {
    for step in PATH {
        let mut world = World::new();
        if step == "decisions" {
            world.run.step = step.into();
        } else {
            world = World::at(step, &sha(1));
        }
        let live = Some((&world.run, &world.definition));
        let taken = raised(&[], live, "Which?", &[]);
        if position(step) <= position("decisions") {
            assert!(taken.is_ok(), "{step}: {taken:?}");
        } else {
            assert_eq!(taken, Err(DecisionError::TooLate { step: step.into() }));
        }
    }
}

/// An addressee reads back from the text it is stored as.
#[test]
fn a_decisions_addressee_is_a_person_or_an_agent_by_name() {
    for (to, text) in [
        (DecisionAddressee::Person, "person"),
        (DecisionAddressee::Agent(agent(WORKER)), WORKER),
    ] {
        assert_eq!(serde_json::to_value(&to).unwrap(), text);
        assert_eq!(
            serde_json::from_value::<DecisionAddressee>(json!(text)).unwrap(),
            to
        );
    }
}

#[test]
fn a_decision_is_answered_once_by_its_addressee() {
    let held = raised(&[], None, "Which?", &[]).unwrap();
    assert_eq!(answered(&held, 2, "that"), Err(DecisionError::Unknown(2)));
    assert_eq!(answered(&held, 1, "\n"), Err(DecisionError::NoAnswer));
    let long = "a".repeat(DECISION_BYTES + 1);
    assert_eq!(answered(&held, 1, &long), Err(DecisionError::AnswerSize));
    assert_eq!(DECISION_BYTES, 8_192);
    let longest = &long[1..];
    let taken = answered(&held, 1, longest).unwrap();
    assert_eq!(taken[0].answer.as_deref(), Some(longest));
    assert_eq!(check_decisions(&taken), Ok(()));
    let now = held[0].at;
    assert_eq!(
        answer_decision(&held, 1, "that", &agent(WORKER), None, now),
        Err(DecisionError::Addressee(DecisionAddressee::Person))
    );
    let done = answered(&held, 1, "that").unwrap();
    assert_eq!(done[0].answer.as_deref(), Some("that"));
    assert_eq!(done[0].answered_by, Some(agent("mac:human")));
    assert_eq!(answered(&done, 1, "this"), Err(DecisionError::Answered(1)));
}

// ---------------------------------------------------------------------------------------------
// Runs and decisions from a file
// ---------------------------------------------------------------------------------------------

/// Each way a run can disagree with its definition is refused, and the run it was made from
/// isn't.
#[test]
fn a_run_its_definition_could_not_have_left_is_refused() {
    let head = sha(1);
    let mut world = World::at("audit", &head);
    world.definition.start.evidence = serde_json::from_value(json!({"issue": "int"})).unwrap();
    world.run.start = serde_json::from_value(json!({"issue": 545})).unwrap();
    let definition = &world.definition;
    assert_eq!(definition.check_run(&world.run), Ok(()));
    let whole = serde_json::to_value(&world.run).unwrap();
    let step = |name: &str| RunError::Step(name.to_owned());
    let evidence = |name: &str| RunError::Evidence(name.to_owned());
    let round = |name: &str| RunError::Round(name.to_owned());
    let heads: Vec<String> = (1..=65).map(sha).collect();
    let authors: Vec<String> = (0..65).map(|n| format!("mac:a{n}")).collect();
    for (pointer, value, refused) in [
        (
            "/name",
            json!("other"),
            RunError::Definition("other".into()),
        ),
        ("/step", json!("gone"), step("gone")),
        ("/round", json!(2), round("audit")),
        ("/rounds/audit", json!(2), round("audit")),
        ("/rounds/ci", json!(0), round("ci")),
        ("/rounds", json!({"audit": 1, "gone": 1}), step("gone")),
        ("/rounds", json!({}), round("audit")),
        ("/start", json!({}), evidence("[start]")),
        ("/start/issue", json!("545"), evidence("[start]")),
        (
            "/start",
            json!({"issue": 1, "more": 1}),
            evidence("[start]"),
        ),
        ("/evidence/ci/fields", json!({}), evidence("ci")),
        ("/evidence/ci/fields/head", json!("x"), evidence("ci")),
        (
            "/evidence/ci/fields",
            json!({"head": head, "more": 1}),
            evidence("ci"),
        ),
        ("/head", json!(sha(9)), RunError::Heads),
        ("/heads", json!([head, "x"]), RunError::Heads),
        ("/heads", json!(heads), RunError::Heads),
        ("/authors", json!(authors), RunError::Authors),
    ] {
        let mut run = whole.clone();
        *run.pointer_mut(pointer).unwrap() = value.clone();
        let run: Run = serde_json::from_value(run).unwrap();
        assert_eq!(
            definition.check_run(&run),
            Err(refused),
            "{pointer} {value}"
        );
    }
    let mut run = whole.clone();
    run["evidence"]["gone"] = whole["evidence"]["ci"].clone();
    let run: Run = serde_json::from_value(run).unwrap();
    assert_eq!(definition.check_run(&run), Err(step("gone")));
    // The most a run records is taken, and the head beside a step's own fields.
    let mut run = world.run.clone();
    run.heads = (1..=64).map(sha).collect();
    run.authors = (0..64).map(|n| agent(&format!("mac:a{n}"))).collect();
    assert_eq!(definition.check_run(&run), Ok(()));
    for (fields, taken) in [
        (json!({"closed": 541, "head": head}), true),
        (json!({"closed": 541, "head": "x"}), false),
        (json!({"closed": 541, "more": head}), false),
    ] {
        let mut run = whole.clone();
        run["evidence"]["issue"] = whole["evidence"]["ci"].clone();
        run["evidence"]["issue"]["fields"] = fields.clone();
        let run: Run = serde_json::from_value(run).unwrap();
        let answer = if taken {
            Ok(())
        } else {
            Err(evidence("issue"))
        };
        assert_eq!(definition.check_run(&run), answer, "{fields}");
    }
    // A live run at a `task` step awaits a task, and no other does.
    let mut lost = world.run.clone();
    lost.awaits = None;
    let unawaited = RunError::Unawaited("audit".to_owned());
    assert_eq!(definition.check_run(&lost), Err(unawaited));
    let awaits = |step: &str| Err(RunError::Awaits(step.to_owned()));
    let mut ended = world.run.clone();
    ended.ended = Some(RunEnd::Detached);
    assert_eq!(definition.check_run(&ended), awaits("audit"));
    ended.awaits = None;
    assert_eq!(definition.check_run(&ended), Ok(()));
    let mut elsewhere = World::at("ci", &head).run;
    elsewhere.start = world.run.start.clone();
    assert_eq!(definition.check_run(&elsewhere), Ok(()));
    elsewhere.awaits.clone_from(&world.run.awaits);
    assert_eq!(definition.check_run(&elsewhere), awaits("ci"));
}

#[test]
fn decisions_no_task_could_hold_are_refused() {
    let answered = json!({
        "n": 1, "question": "Which?", "options": ["a"], "to": "person", "by": REPORTER,
        "at": "2026-12-12T00:00:00Z", "answer": "a", "answered_by": "mac:human",
        "answered_at": "2026-12-12T01:00:00Z"
    });
    let decisions = |change: &dyn Fn(&mut Vec<Value>)| {
        let mut second = answered.clone();
        second["n"] = json!(4);
        let mut held = vec![answered.clone(), second];
        change(&mut held);
        let held: Vec<Decision> = serde_json::from_value(json!(held)).unwrap();
        check_decisions(&held)
    };
    assert_eq!(decisions(&|_| ()), Ok(()));
    assert_eq!(check_decisions(&[question()]), Ok(()));
    let long = "x".repeat(DECISION_BYTES + 1);
    for (field, value, refused) in [
        ("n", json!(1), DecisionError::Number(1)),
        ("n", json!(0), DecisionError::Number(0)),
        ("question", json!(" "), DecisionError::NoQuestion),
        ("question", json!(long), DecisionError::QuestionSize),
        ("options", json!([""]), DecisionError::NoOption),
        (
            "options",
            json!(vec!["a"; 11]),
            DecisionError::TooManyOptions,
        ),
        ("answer", json!(" "), DecisionError::NoAnswer),
        ("answer", json!(long), DecisionError::AnswerSize),
        ("answer", Value::Null, DecisionError::PartAnswered(4)),
        ("answered_by", Value::Null, DecisionError::PartAnswered(4)),
        ("answered_at", Value::Null, DecisionError::PartAnswered(4)),
    ] {
        let got = decisions(&|held| held[1][field] = value.clone());
        assert_eq!(got, Err(refused), "{field}");
    }
    let many = |count: u32| {
        let held: Vec<Decision> = (1..=count).map(|n| Decision { n, ..question() }).collect();
        check_decisions(&held)
    };
    assert_eq!(many(20), Ok(()));
    assert_eq!(many(21), Err(DecisionError::Held));
}
