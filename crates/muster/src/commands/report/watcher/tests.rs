//! What the reporter does, in a world that a test makes and changes, between any two reads too.

use std::cell::RefCell;
use std::sync::Arc;

use muster_api::Problem;
use muster_core::ExitCode;

use super::*;
use crate::client::ClientError;
use crate::commands::report::comments::{
    Account, Hands, Item, Kind, List, Listed, Page, Place, Settings, Text,
};
use crate::commands::report::judge::{Conclusion, Job};
use crate::commands::report::read_once;
use crate::commands::report::tests::{Stopped, Written};

const H1: &str = "1111111111111111111111111111111111111111";
const H2: &str = "2222222222222222222222222222222222222222";
const H3: &str = "3333333333333333333333333333333333333333";
const PULL: u64 = 17;
const MINUTE: Duration = Duration::from_mins(1);

fn start() -> Timestamp {
    "2026-12-29T12:00:00Z".parse().unwrap()
}

/// A workflow of the world's, with the one job that is a required check.
#[derive(Debug, Clone)]
struct Flow {
    id: u64,
    check: &'static str,
    attempt: u32,
    conclusion: Option<Conclusion>,
    ended: Timestamp,
}

impl Flow {
    fn going(id: u64, check: &'static str) -> Self {
        Self {
            id,
            check,
            attempt: 1,
            conclusion: None,
            ended: start(),
        }
    }
}

/// What the checks come to, as the world knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Truth {
    Green,
    Red,
    Pending,
}

/// A mistake that the property has to find.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flaw {
    None,
    /// A workflow run that hasn't finished is left out, as if there were none.
    UnfinishedLeftOut,
    /// The run isn't read again before the report.
    RunReadOnce,
    /// The workflow runs aren't read again before the report.
    ChecksReadOnce,
}

/// Makes the error that a read fails with.
type Failing = fn() -> GithubError;

/// Muster and GitHub, for one run of `pr` and its pull request.
struct World {
    clock: Arc<Stopped>,
    state: RefCell<State>,
}

struct State {
    step: &'static str,
    round: u32,
    since: Timestamp,
    head: String,
    heads: BTreeSet<String>,
    history: Vec<(Timestamp, String)>,
    pull: Option<Pull>,
    flows: Vec<Flow>,
    /// The reports that were accepted, with the round they were for.
    reports: Vec<(ReportStepBody, u32)>,
    subscribed: usize,
    /// Whether Muster has the subscription.
    subscription: bool,
    /// Muster refuses as many subscriptions.
    subscribe_fails: usize,
    /// How often Muster was asked for the subscription.
    looked: usize,
    /// Muster doesn't answer that as many times.
    look_fails: usize,
    /// A step the run reaches just before the subscription takes effect.
    step_on_subscribe: Option<&'static str>,
    /// How many reads there were.
    reads: usize,
    /// Reads fail with this, each once, the last first.
    failures: Vec<GithubError>,
    /// Reading a workflow run's jobs fails with this while it is set.
    jobs_fail: Option<Failing>,
    /// Muster refuses every report while this is set.
    refuses: bool,
    /// The second read of the workflow runs fails with this.
    second_fails: Option<Failing>,
    /// The board is empty while this is set: the run has ended.
    gone: bool,
    /// Another run, `uwb-2`: its step, and whether its pull request, at [`H1`], is open.
    beside: Option<(&'static str, bool)>,
    /// Changes the world before each read.
    chaos: Option<fastrand::Rng>,
    flaw: Flaw,
    /// What each read could see.
    truths: Vec<Truth>,
    /// The first read that could see the current round.
    began: usize,
    /// The first report that the checks didn't bear out.
    wrong: Option<String>,
    /// What `ci`'s failure goes back to, as its definition says.
    on_fail: &'static str,
    run_read: Option<TaskView>,
    checks_read: Option<Vec<WorkflowRun>>,
    /// How often the workflow runs were read since the pull requests were.
    listed: usize,
    /// The one comment on the pull request, by somebody who can write.
    comment: Option<Item>,
    /// How often the comments were read.
    talked: usize,
    /// Reading the comments fails with this while it is set.
    talks_fail: Option<Failing>,
    noted: Vec<NoteBody>,
}

impl State {
    fn truth(&self) -> Truth {
        let is = |c: Conclusion| self.flows.iter().any(|f| f.conclusion == Some(c));
        if is(Conclusion::Failure) {
            Truth::Red
        } else if self
            .flows
            .iter()
            .all(|f| f.conclusion == Some(Conclusion::Success))
        {
            Truth::Green
        } else {
            Truth::Pending
        }
    }

    fn rerun_failed(&mut self) {
        for flow in &mut self.flows {
            if flow.conclusion == Some(Conclusion::Failure) {
                flow.attempt += 1;
                flow.conclusion = None;
            }
        }
    }

    /// The holder passes `build` again.
    fn new_round(&mut self, now: Timestamp) {
        self.step = "ci";
        self.round += 1;
        self.since = now;
        self.began = self.reads;
    }

    /// Something happens on GitHub or in Muster, or nothing does.
    fn stir(&mut self, now: Timestamp) {
        let Some(mut rng) = self.chaos.take() else {
            return;
        };
        match rng.u8(0..9) {
            0 | 1 => {
                let failed = rng.u8(0..5) < 2;
                if let Some(flow) = self.flows.iter_mut().find(|f| f.conclusion.is_none()) {
                    flow.conclusion = Some(if failed {
                        Conclusion::Failure
                    } else {
                        Conclusion::Success
                    });
                    flow.ended = now;
                }
            }
            2 => self.rerun_failed(),
            // Somebody else was first with the failure, and the holder has re-run the checks and
            // passed `build` since.
            3 if self.step == "ci" && self.truth() == Truth::Red => {
                self.rerun_failed();
                self.new_round(now);
            }
            4 | 5 if self.step == "build" => {
                self.rerun_failed();
                self.new_round(now);
            }
            _ => {}
        }
        self.chaos = Some(rng);
    }
}

impl World {
    fn new(clock: Arc<Stopped>) -> Self {
        let pull = Pull {
            open: true,
            draft: false,
            fork: false,
            mergeable: Mergeable::Yes,
            branch: "topic".to_owned(),
            head: H1.to_owned(),
        };
        Self {
            clock,
            state: RefCell::new(State {
                step: "ci",
                round: 1,
                since: start(),
                head: H1.to_owned(),
                heads: [H1.to_owned()].into(),
                history: vec![(start(), H1.to_owned())],
                pull: Some(pull),
                flows: vec![Flow::going(1, "check"), Flow::going(2, "check-macos")],
                reports: Vec::new(),
                subscribed: 0,
                subscription: false,
                subscribe_fails: 0,
                looked: 0,
                look_fails: 0,
                step_on_subscribe: None,
                reads: 0,
                failures: Vec::new(),
                jobs_fail: None,
                refuses: false,
                second_fails: None,
                gone: false,
                beside: None,
                chaos: None,
                flaw: Flaw::None,
                truths: Vec::new(),
                began: 0,
                wrong: None,
                on_fail: "build",
                run_read: None,
                checks_read: None,
                listed: 0,
                comment: None,
                talked: 0,
                talks_fail: None,
                noted: Vec::new(),
            }),
        }
    }

    /// A read, before which the world may change.
    fn read(&self) {
        let mut state = self.state.borrow_mut();
        state.reads += 1;
        state.stir(self.clock.now());
        let truth = state.truth();
        state.truths.push(truth);
    }

    fn github(&self) -> Result<(), GithubError> {
        self.read();
        self.state.borrow_mut().failures.pop().map_or(Ok(()), Err)
    }

    fn set(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state.borrow_mut());
    }

    fn pull(&self, change: impl FnOnce(&mut Pull)) {
        self.set(|s| change(s.pull.as_mut().unwrap()));
    }

    /// Every workflow ends now.
    fn all_end(&self, conclusion: Conclusion) {
        let now = self.clock.now();
        self.set(|s| {
            for flow in &mut s.flows {
                flow.conclusion = Some(conclusion);
                flow.ended = now;
            }
        });
    }

    /// What was reported and accepted: the outcome, the head and the reason.
    fn reports(&self) -> Vec<(ReportOutcome, String, Option<String>)> {
        let state = self.state.borrow();
        let of = |(body, _): &(ReportStepBody, u32)| {
            assert!(body.token.is_none() && !body.force && body.report.is_none());
            let Some(EvidenceValue::Text(head)) = body.evidence.get("head") else {
                panic!("no head in {body:?}");
            };
            (body.outcome, head.clone(), body.reason.clone())
        };
        state.reports.iter().map(of).collect()
    }

    fn view(&self) -> TaskView {
        task(&self.state.borrow(), 1)
    }
}

/// `uwb-1` as `musterd` would show it, or `uwb-2`, which is like it but for its place and its
/// pull request, the next one.
fn task(state: &State, number: u64) -> TaskView {
    let step = match state.beside {
        Some((step, _)) if number == 2 => step,
        _ => state.step,
    };
    let mut run = json!({
        "authors": ["mac:w-1"], "breaches": 0, "evidence": {}, "head": state.head,
        "heads": state.heads, "name": "pr", "round": state.round, "rounds": {},
        "since": state.since, "start": {}, "step": step, "version": 1,
    });
    if step != "build" {
        run["evidence"]["build"] = json!({
            "at": state.since, "by": "mac:w-1", "round": state.round,
            "fields": {"branch": "topic", "head": state.head, "pr": PULL + number - 1},
        });
    }
    serde_json::from_value(json!({
        "acceptance": [], "body": "", "claim_epoch": 1, "created_at": start(),
        "created_by": "mac:human", "decisions": [], "files": [], "id": format!("uwb-{number}"),
        "kind": "task",
        "labels": [], "priority": 2, "procedure": run, "rev": 4, "schema": "muster.task/1",
        "status": "open", "title": "Fix the relay", "updated_at": start(),
    }))
    .unwrap()
}

fn definition(change: impl FnOnce(&mut serde_json::Value)) -> ProcedureView {
    let mut view = json!({
        "project": "uwb", "name": "pr", "version": 1, "defined_by": "mac:human",
        "defined_at": start(),
        "definition": {
            "name": "pr", "head": "head", "on_new_head": "ci",
            "step": [
                {"name": "build", "kind": "work", "next": "ci",
                 "evidence": {"pr": "int", "head": "sha", "branch": "text"}},
                {"name": "ci", "kind": "check", "by": "not_author", "next": "audit",
                 "evidence": {"head": "sha"}, "on_fail": "build",
                 "checks": ["check", "check-macos"]},
                {"name": "audit", "kind": "task", "evidence": {"head": "sha"}, "on_fail": "build"},
            ],
        },
    });
    change(&mut view);
    serde_json::from_value(view).unwrap()
}

/// Whether a request fails, of which so many are still to.
fn fails(left: &mut usize) -> bool {
    let fails = *left > 0;
    *left = left.saturating_sub(1);
    fails
}

fn refusal(why: &str) -> CliError {
    ClientError::Server(Problem::new(ExitCode::BadInput, why).unwrap()).into()
}

impl Muster for World {
    fn runs(&self) -> Result<Vec<RunSummary>, CliError> {
        self.read();
        let mut state = self.state.borrow_mut();
        state.run_read = None;
        let run = |(id, step): (&str, &str)| RunSummary {
            task: id.parse().unwrap(),
            name: "pr".to_owned(),
            step: step.to_owned(),
            round: state.round,
            since: state.since,
        };
        let first = (!state.gone).then_some(("uwb-1", state.step));
        let second = state.beside.map(|(step, _)| ("uwb-2", step));
        Ok(first.into_iter().chain(second).map(run).collect())
    }

    fn task(&self, id: &TaskId) -> Result<TaskView, CliError> {
        self.read();
        let mut state = self.state.borrow_mut();
        let now = task(&state, if id.to_string() == "uwb-2" { 2 } else { 1 });
        if state.flaw == Flaw::RunReadOnce {
            return Ok(state.run_read.get_or_insert(now).clone());
        }
        Ok(now)
    }

    fn history(&self, _: &TaskId) -> Result<Vec<HistoryView>, CliError> {
        self.read();
        let event = |(at, head): &(Timestamp, String)| {
            serde_json::from_value(json!({
                "id": "event", "at": at, "verb": "step_reported",
                "actor": {"agent": "mac:w-1"},
                "after": {"procedure": {"head": head}},
            }))
            .unwrap()
        };
        Ok(self.state.borrow().history.iter().map(event).collect())
    }

    fn definition(&self, name: &str, version: u32) -> Result<ProcedureView, CliError> {
        assert_eq!((name, version), ("pr", 1));
        let on_fail = self.state.borrow().on_fail;
        Ok(definition(|d| {
            let steps = d.pointer_mut("/definition/step").unwrap();
            steps[1]["on_fail"] = json!(on_fail);
            // One more step for the same checks, whose failure gives nobody work either.
            let mut look = steps[1].clone();
            look["name"] = json!("look");
            look["on_fail"] = json!("audit");
            look["next"] = json!(null);
            steps[2]["next"] = json!("look");
            steps.as_array_mut().unwrap().push(look);
        }))
    }

    fn report(&self, _: &TaskId, step: &str, body: &ReportStepBody) -> Result<(), CliError> {
        let now = self.clock.now();
        let mut state = self.state.borrow_mut();
        let Some(EvidenceValue::Text(head)) = body.evidence.get("head").cloned() else {
            return Err(refusal("no head"));
        };
        if state.refuses {
            return Err(refusal("not now"));
        }
        if body.outcome == ReportOutcome::Head {
            if !state.heads.insert(head.clone()) {
                return Err(refusal("the run has seen this head"));
            }
            state.head.clone_from(&head);
            state.history.push((now, head));
            if state.step == "audit" {
                state.new_round(now);
            }
        } else {
            if state.step != step || state.head != head {
                return Err(refusal("the run is elsewhere"));
            }
            // The last read but one is that of the workflow runs. What it could see has to bear
            // the report out, and so does the round, which it could see too.
            let seen = state.truths.iter().rev().nth(1).copied();
            let bears = match body.outcome {
                ReportOutcome::Pass => seen == Some(Truth::Green),
                _ => seen == Some(Truth::Red),
            };
            if (state.chaos.is_some() && !bears) || (state.began >= state.reads && state.began > 0)
            {
                let wrong = format!("{:?} on {seen:?} in round {}", body.outcome, state.round);
                state.wrong.get_or_insert(wrong);
            }
            state.step = if body.outcome == ReportOutcome::Pass {
                "audit"
            } else {
                "build"
            };
            state.since = now;
        }
        let round = state.round;
        state.reports.push((body.clone(), round));
        Ok(())
    }

    fn subscribe(&self) -> Result<(), CliError> {
        if fails(&mut self.state.borrow_mut().subscribe_fails) {
            return Err(refusal("not now"));
        }
        self.set(|state| {
            state.subscription = true;
            if let Some(step) = state.step_on_subscribe.take() {
                state.step = step;
            }
            state.subscribed += 1;
        });
        Ok(())
    }

    fn is_subscribed(&self) -> Result<bool, CliError> {
        let mut state = self.state.borrow_mut();
        state.looked += 1;
        if fails(&mut state.look_fails) {
            return Err(refusal("not now"));
        }
        Ok(state.subscription)
    }

    fn notes(&self, _: &TaskId) -> Result<Vec<NoteView>, CliError> {
        Ok(Vec::new())
    }

    fn note(&self, _: &TaskId, note: &NoteBody) -> Result<(), CliError> {
        self.set(|s| s.noted.push(note.clone()));
        Ok(())
    }
}

impl Forge for World {
    fn pulls(&self, numbers: &[u64]) -> Result<BTreeMap<u64, Pull>, GithubError> {
        self.github()?;
        let mut state = self.state.borrow_mut();
        state.checks_read = None;
        state.listed = 0;
        let first = state.pull.clone().map(|p| (PULL, p));
        let second = state.beside.zip(state.pull.clone());
        let second = second.map(|((_, open), p)| {
            let head = H1.to_owned();
            (PULL + 1, Pull { open, head, ..p })
        });
        let all = first.into_iter().chain(second);
        Ok(all.filter(|(n, _)| numbers.contains(n)).collect())
    }

    fn runs(&self, head: &str) -> Result<Vec<WorkflowRun>, GithubError> {
        self.github()?;
        let mut state = self.state.borrow_mut();
        state.listed += 1;
        if let Some(error) = state.second_fails.filter(|_| state.listed == 2) {
            return Err(error());
        }
        if head != state.pull.as_ref().unwrap().head && state.beside.is_none() {
            return Ok(Vec::new());
        }
        let run = |flow: &Flow| WorkflowRun {
            id: flow.id,
            workflow: flow.id,
            attempt: flow.attempt,
            conclusion: flow.conclusion,
            created_at: start(),
            updated_at: flow.ended,
            repository: Some("someone/project".to_owned()),
            branch: Some("topic".to_owned()),
        };
        let left_out = state.flaw == Flaw::UnfinishedLeftOut;
        let listed = |flow: &&Flow| flow.conclusion.is_some() || !left_out;
        let now: Vec<_> = state.flows.iter().filter(listed).map(run).collect();
        if state.flaw == Flaw::ChecksReadOnce {
            return Ok(state.checks_read.get_or_insert(now).clone());
        }
        Ok(now)
    }

    fn jobs(&self, run: u64, _: Attempts) -> Result<Vec<Job>, GithubError> {
        self.github()?;
        let state = self.state.borrow();
        if let Some(error) = state.jobs_fail {
            return Err(error());
        }
        let flow = state.flows.iter().find(|f| f.id == run).unwrap();
        let job = |name: &str, conclusion| Job {
            name: name.to_owned(),
            attempt: flow.attempt,
            conclusion,
        };
        let mut jobs = vec![job("scope", Some(Conclusion::Success))];
        // The check's own job comes last, once those it needs have ended.
        if flow.conclusion.is_some() {
            jobs.push(job(flow.check, flow.conclusion));
        }
        Ok(jobs)
    }

    fn unsubscribe(&self, _: u64) -> Result<(), GithubError> {
        Ok(())
    }

    fn talks(&self, numbers: &[u64]) -> Result<BTreeMap<u64, Listed>, GithubError> {
        let mut state = self.state.borrow_mut();
        state.talked += 1;
        if let Some(error) = state.talks_fail {
            return Err(error());
        }
        let comments = Page {
            items: state.comment.iter().cloned().collect(),
            next: None,
        };
        let listed = state.pull.clone().map(|pull| Listed {
            pull,
            comments,
            reviews: Page::default(),
        });
        let all = listed.into_iter().map(|listed| (PULL, listed));
        Ok(all.filter(|(n, _)| numbers.contains(n)).collect())
    }

    fn older(&self, _: u64, _: List, _: &str) -> Result<Page, GithubError> {
        unreachable!("there is one page")
    }

    fn text(&self, item: &Item, _: usize) -> Result<Option<Text>, GithubError> {
        Ok(Some(Text {
            item: item.clone(),
            body: "keep the flag".to_owned(),
            review: None,
        }))
    }

    fn writes(&self, _: &str) -> Result<bool, GithubError> {
        Ok(true)
    }

    fn is_gone(&self, _: u64, _: Place) -> Result<bool, GithubError> {
        Ok(false)
    }
}

/// Runs `test` with a world and a watcher of it.
fn watching<T>(
    mode: Mode,
    test: impl FnOnce(&World, &Stopped, &Written, &Presence, &mut Watcher<'_, World, World>) -> T,
) -> T {
    watching_with(mode, None, test)
}

/// The same, with the comments of `settings`.
fn watching_with<T>(
    mode: Mode,
    settings: Option<Settings>,
    test: impl FnOnce(&World, &Stopped, &Written, &Presence, &mut Watcher<'_, World, World>) -> T,
) -> T {
    let clock = Stopped::at(start());
    let world = World::new(Arc::clone(&clock));
    let written = Written::default();
    let log = written.log(&clock, None);
    let presence = Presence::default();
    let mut watcher = Watcher::new(Parts {
        muster: &world,
        github: &world,
        repository: "someone/project".to_owned(),
        mode,
        clock: &*clock,
        log: &log,
        presence: &presence,
        streams: None,
        comments: settings.map(Comments::new),
    });
    test(&world, &clock, &written, &presence, &mut watcher)
}

const EVENT: Wake = Wake::Event { pull: PULL };

/// An event, and the turn that follows.
fn event(watcher: &mut Watcher<'_, World, World>) {
    watcher.take(&EVENT);
    watcher.turn().unwrap();
}

// ---- which runs ------------------------------------------------------------------------

#[test]
fn a_run_is_watched_from_the_step_that_names_checks_on() {
    let world = World::new(Stopped::at(start()));
    let checks = Some(vec!["check".to_owned(), "check-macos".to_owned()]);
    let watch = |step: &'static str, definition: &ProcedureView| {
        world.set(|s| s.step = step);
        Watch::of(&world.view(), definition)
    };
    let pr = definition(|_| {});
    let at_ci = watch("ci", &pr).unwrap();
    assert_eq!((at_ci.pull, at_ci.checks), (PULL, checks));
    assert_eq!(watch("audit", &pr).unwrap().checks, None);
    assert_eq!(watch("build", &pr), None);

    let step = "/definition/step";
    let unnamed = definition(|d| {
        let ci = d.pointer_mut(&format!("{step}/1")).unwrap();
        ci.as_object_mut().unwrap().remove("checks");
    });
    assert_eq!(watch("ci", &unnamed), None);
    let text = definition(|d| d["definition"]["step"][0]["evidence"]["pr"] = json!("text"));
    assert_eq!(watch("ci", &text), None);
    let headless = definition(|d| {
        d["definition"].as_object_mut().unwrap().remove("head");
    });
    assert_eq!(watch("ci", &headless), None);
}

// ---- judging and reporting ---------------------------------------------------------------

#[test]
fn green_checks_pass_the_step_once_and_the_run_is_left_alone_after_it() {
    watching(Mode::Report, |world, clock, written, _, watcher| {
        watcher.turn().unwrap();
        assert_eq!(world.reports(), []);
        world.all_end(Conclusion::Success);
        event(watcher);
        assert_eq!(
            world.reports(),
            [(ReportOutcome::Pass, H1.to_owned(), None)]
        );
        for _ in 0..20 {
            clock.pass(MINUTE);
            event(watcher);
        }
        assert_eq!(world.reports().len(), 1);
        assert_eq!(written.count("reported"), 1);
    });
}

#[test]
fn a_red_check_fails_the_step_with_the_head_and_a_reason() {
    watching(Mode::Report, |world, _, _, _, watcher| {
        world.set(|s| s.flows[1].conclusion = Some(Conclusion::Failure));
        watcher.turn().unwrap();
        let why = format!("{H1}: check-macos failed; check hasn't reported");
        assert_eq!(
            world.reports(),
            [(ReportOutcome::Fail, H1.to_owned(), Some(why))]
        );
    });
}

/// The third workflow has a job of a required check's name too, and nothing says so while it
/// runs.
#[test]
fn green_checks_wait_for_a_workflow_that_hasnt_finished() {
    watching(Mode::Report, |world, _, _, _, watcher| {
        world.all_end(Conclusion::Success);
        world.set(|s| s.flows.push(Flow::going(3, "check")));
        watcher.turn().unwrap();
        assert_eq!(world.reports(), []);
        let shown = watcher.shown();
        assert_eq!(shown[0].checks[0].state, "green");
        assert_eq!(
            shown[0].detail.as_deref(),
            Some("a workflow run hasn't finished, and may have a check of the same name")
        );
        world.set(|s| s.flows[2].conclusion = Some(Conclusion::Failure));
        event(watcher);
        let why = format!("{H1}: check failed; check-macos passed");
        assert_eq!(world.reports()[0].2, Some(why));
    });
}

/// The holder passed `build` with nothing re-run: that fails again at once.
#[test]
fn a_failure_that_goes_back_to_work_is_repeated_at_once() {
    watching(Mode::Report, |world, clock, _, _, watcher| {
        world.all_end(Conclusion::Failure);
        watcher.turn().unwrap();
        world.set(|s| s.new_round(clock.now()));
        event(watcher);
        assert_eq!(world.reports().len(), 2);
    });
}

/// With no work in between, the run may be back at the step by itself. It stays there, however
/// long, until there are other results or another head.
#[test]
fn a_failure_that_gives_nobody_work_is_never_repeated_on_the_same_results() {
    watching(Mode::Report, |world, clock, _, _, watcher| {
        let back = || world.set(|s| s.new_round(clock.now()));
        world.set(|s| s.on_fail = "look");
        world.all_end(Conclusion::Failure);
        watcher.turn().unwrap();
        assert_eq!(world.reports().len(), 1);
        for _ in 0..3 {
            back();
            event(watcher);
        }
        assert_eq!(world.reports().len(), 1);
        assert_eq!(watcher.shown()[0].report, "nothing");
        for _ in 0..48 {
            clock.pass(SWEEP);
            event(watcher);
        }
        assert_eq!(world.reports().len(), 1);
        assert_eq!(world.state.borrow().step, "ci");
        // Re-run, and red again: news.
        world.set(|s| s.flows[0].attempt += 1);
        event(watcher);
        assert_eq!(world.reports().len(), 2);
        // Nor does the same workflow runs' word on another head count as said.
        back();
        world.set(|s| {
            s.head = H2.to_owned();
            s.heads.insert(H2.to_owned());
        });
        world.pull(|p| p.head = H2.to_owned());
        event(watcher);
        assert_eq!(world.reports().len(), 3);
        // And green passes at once.
        back();
        world.all_end(Conclusion::Success);
        event(watcher);
        assert_eq!(world.reports()[3].0, ReportOutcome::Pass);
    });
}

/// Somebody else brings the run back each time. A conflict that kept the checks from starting is
/// said once, and what the checks come to later is news.
#[test]
fn a_conflict_that_gives_nobody_work_is_never_repeated_either() {
    watching(Mode::Report, |world, clock, _, _, watcher| {
        world.set(|s| {
            s.on_fail = "look";
            s.flows.clear();
        });
        world.pull(|p| p.mergeable = Mergeable::Conflicting);
        for _ in 0..60 {
            if world.state.borrow().step != "ci" {
                world.set(|s| s.new_round(clock.now()));
            }
            event(watcher);
            clock.pass(2 * MINUTE);
        }
        assert_eq!(world.reports().len(), 1);
        assert_eq!(watcher.shown()[0].report, "nothing");
        world.set(|s| s.flows.push(Flow::going(1, "check")));
        world.all_end(Conclusion::Failure);
        event(watcher);
        assert_eq!(world.reports().len(), 2);
    });
}

/// Another step that waits for the same checks hasn't said anything of them yet.
#[test]
fn each_step_fails_once_on_the_same_results() {
    watching(Mode::Report, |world, clock, _, _, watcher| {
        world.set(|s| s.on_fail = "look");
        world.all_end(Conclusion::Failure);
        for step in ["ci", "look", "ci", "look"] {
            world.set(|s| {
                s.new_round(clock.now());
                s.step = step;
            });
            event(watcher);
        }
        assert_eq!(world.reports().len(), 2);
    });
}

/// A failure counts as said once Muster has taken it, and for as long as the run lives.
#[test]
fn a_failure_that_was_refused_or_was_another_runs_isnt_taken_as_said() {
    watching(Mode::Report, |world, clock, written, _, watcher| {
        world.set(|s| {
            s.on_fail = "look";
            s.refuses = true;
        });
        world.all_end(Conclusion::Failure);
        watcher.turn().unwrap();
        assert_eq!(written.count("refused"), 1);
        world.set(|s| s.refuses = false);
        event(watcher);
        assert_eq!(world.reports().len(), 1);

        world.set(|s| s.gone = true);
        watcher.take(&Wake::Notice);
        watcher.turn().unwrap();
        world.set(|s| {
            s.gone = false;
            s.new_round(clock.now());
        });
        watcher.take(&Wake::Notice);
        watcher.turn().unwrap();
        assert_eq!(world.reports().len(), 2);
    });
}

/// The wait is counted from what GitHub and Muster recorded, so a restart doesn't lengthen it,
/// and the reporter wakes when it ends.
#[test]
fn a_draft_whose_checks_were_skipped_goes_back_after_10_minutes() {
    watching(Mode::Report, |world, clock, _, _, watcher| {
        clock.pass(3 * MINUTE);
        world.pull(|p| p.draft = true);
        world.set(|s| s.flows[0].conclusion = Some(Conclusion::Success));
        world.set(|s| s.flows[1].conclusion = Some(Conclusion::Skipped));
        // They ended at the start, and the round began a minute later.
        world.set(|s| s.since = start() + MINUTE);
        watcher.turn().unwrap();
        clock.pass(7 * MINUTE);
        event(watcher);
        let left =
            |watcher: &Watcher<'_, World, World>| watcher.next_due().saturating_sub(clock.steady());
        assert_eq!(left(watcher), MINUTE);
        clock.pass(MINUTE.saturating_sub(Duration::from_nanos(1)));
        event(watcher);
        assert_eq!(world.reports(), []);
        clock.pass(left(watcher));
        watcher.turn().unwrap();
        let why =
            format!("{H1}: check-macos was skipped: the pull request is a draft; check passed");
        assert_eq!(world.reports()[0].2, Some(why));
    });
}

#[test]
fn a_dry_run_says_what_it_would_report_and_reports_nothing() {
    watching(Mode::Say, |world, _, _, _, watcher| {
        world.all_end(Conclusion::Failure);
        watcher.turn().unwrap();
        let shown = watcher.shown();
        assert_eq!(shown[0].report, "fail");
        assert_eq!(shown[0].checks[0].state, "red");
        world.pull(|p| p.head = H2.to_owned());
        event(watcher);
        let shown = watcher.shown();
        assert_eq!(
            (shown[0].report, shown[0].detail.as_deref()),
            ("head", Some(H2))
        );
        assert_eq!(world.reports(), []);
        assert_eq!(world.state.borrow().subscribed, 0);
    });
}

// ---- heads -------------------------------------------------------------------------------

#[test]
fn a_new_head_is_reported_once_two_reads_30_seconds_apart_agree() {
    watching(Mode::Report, |world, clock, _, _, watcher| {
        world.set(|s| s.step = "audit");
        watcher.turn().unwrap();
        world.pull(|p| p.head = H2.to_owned());
        event(watcher);
        // What one read shows isn't shown as reported.
        assert_eq!(watcher.shown()[0].report, "nothing");
        assert_eq!(watcher.next_due(), clock.steady() + SECOND_READ);
        clock.pass(SECOND_READ.saturating_sub(Duration::from_nanos(1)));
        event(watcher);
        // Another head by then: that one has to be read twice.
        clock.pass(Duration::from_nanos(1));
        world.pull(|p| p.head = H3.to_owned());
        event(watcher);
        assert_eq!(world.reports(), []);
        clock.pass(SECOND_READ);
        watcher.turn().unwrap();
        assert_eq!(
            world.reports(),
            [(ReportOutcome::Head, H3.to_owned(), None)]
        );
        assert_eq!(world.state.borrow().step, "ci");
    });
}

/// GitHub answered with an older head for a moment, or an auditor reported the head it pushed.
#[test]
fn a_head_that_is_the_runs_by_the_second_read_isnt_reported() {
    watching(Mode::Report, |world, clock, _, _, watcher| {
        world.pull(|p| p.head = H2.to_owned());
        watcher.turn().unwrap();
        world.pull(|p| p.head = H1.to_owned());
        clock.pass(SECOND_READ);
        watcher.turn().unwrap();
        world.pull(|p| p.head = H2.to_owned());
        event(watcher);
        world.set(|s| {
            s.head = H2.to_owned();
            s.heads.insert(H2.to_owned());
        });
        clock.pass(SECOND_READ);
        watcher.turn().unwrap();
        assert_eq!(world.reports(), []);
    });
}

#[test]
fn a_head_the_run_has_seen_before_is_left_to_a_person_and_logged_once() {
    watching(Mode::Report, |world, clock, written, _, watcher| {
        world.set(|s| {
            s.heads.insert(H2.to_owned());
        });
        world.pull(|p| p.head = H2.to_owned());
        for _ in 0..10 {
            watcher.turn().unwrap();
            clock.pass(MINUTE);
        }
        assert_eq!(world.reports(), []);
        assert_eq!(written.count("ignored"), 1);
        assert_eq!(watcher.shown()[0].report, "nothing");
    });
}

// ---- conflicts ---------------------------------------------------------------------------

#[test]
fn a_conflict_that_keeps_the_checks_from_starting_goes_back_after_10_minutes() {
    watching(Mode::Report, |world, clock, _, _, watcher| {
        world.set(|s| s.flows.clear());
        world.pull(|p| p.mergeable = Mergeable::Conflicting);
        watcher.turn().unwrap();
        clock.pass((10 * MINUTE).saturating_sub(Duration::from_nanos(1)));
        event(watcher);
        assert_eq!(world.reports(), []);
        clock.pass(Duration::from_nanos(1));
        watcher.turn().unwrap();
        let why = "merge conflict with the base branch: GitHub starts no checks until it is \
                   merged in";
        assert_eq!(world.reports()[0].2.as_deref(), Some(why));
    });
}

#[test]
fn a_conflict_that_only_one_of_two_reads_shows_is_none() {
    watching(Mode::Report, |world, clock, _, _, watcher| {
        world.set(|s| s.flows.clear());
        clock.pass(60 * MINUTE);
        for mergeable in [Mergeable::Conflicting, Mergeable::Unknown].repeat(4) {
            world.pull(|p| p.mergeable = mergeable);
            event(watcher);
            clock.pass(SECOND_READ);
        }
        assert_eq!(world.reports(), []);
        world.pull(|p| p.mergeable = Mergeable::Conflicting);
        event(watcher);
        // What one read shows isn't shown as reported.
        assert_eq!(watcher.shown()[0].report, "nothing");
        clock.pass(SECOND_READ);
        watcher.turn().unwrap();
        assert_eq!(world.reports().len(), 1);
    });
}

/// A new head at `ci` itself starts no round, so the round's own time says nothing of it.
#[test]
fn a_conflicts_10_minutes_count_from_the_heads_arrival() {
    watching(Mode::Report, |world, clock, _, _, watcher| {
        clock.pass(60 * MINUTE);
        let arrived = clock.now() - MINUTE;
        world.set(|s| {
            s.flows.clear();
            s.head = H2.to_owned();
            s.heads.insert(H2.to_owned());
            s.history.push((arrived, H2.to_owned()));
            // Its author reported it once more.
            s.history.push((clock.now(), H2.to_owned()));
        });
        world.pull(|p| {
            p.head = H2.to_owned();
            p.mergeable = Mergeable::Conflicting;
        });
        watcher.turn().unwrap();
        clock.pass((9 * MINUTE).saturating_sub(Duration::from_nanos(1)));
        event(watcher);
        assert_eq!(world.reports(), []);
        clock.pass(Duration::from_nanos(1));
        watcher.turn().unwrap();
        assert_eq!(world.reports().len(), 1);
    });
}

/// It appeared after the checks had started, which are judged as usual.
#[test]
fn a_conflict_beside_checks_changes_nothing() {
    watching(Mode::Report, |world, clock, _, _, watcher| {
        world.pull(|p| p.mergeable = Mergeable::Conflicting);
        for _ in 0..30 {
            watcher.turn().unwrap();
            clock.pass(MINUTE);
        }
        assert_eq!(world.reports(), []);
        world.all_end(Conclusion::Success);
        event(watcher);
        assert_eq!(world.reports()[0].0, ReportOutcome::Pass);
    });
}

// ---- pull requests that aren't ours, and failures ------------------------------------------

#[test]
fn a_forks_or_a_closed_pull_request_is_never_reported_on() {
    let changes: [fn(&mut Pull); 2] = [|p| p.fork = true, |p| p.open = false];
    for change in changes {
        watching(Mode::Report, |world, clock, written, _, watcher| {
            world.all_end(Conclusion::Failure);
            world.pull(change);
            for _ in 0..30 {
                event(watcher);
                clock.pass(MINUTE);
            }
            assert_eq!(world.reports(), []);
            assert_eq!(written.count("ignored"), 1);
        });
    }
    // One that is opened again is found by the sweep.
    watching(Mode::Report, |world, clock, _, _, watcher| {
        world.all_end(Conclusion::Success);
        world.pull(|p| p.open = false);
        watcher.turn().unwrap();
        world.pull(|p| p.open = true);
        assert_eq!(watcher.next_due(), clock.steady() + SWEEP);
        clock.pass(SWEEP);
        watcher.turn().unwrap();
        assert_eq!(world.reports().len(), 1);
    });
}

#[test]
fn nothing_is_read_before_the_time_that_github_asks_for() {
    watching(Mode::Report, |world, clock, written, presence, watcher| {
        world.all_end(Conclusion::Success);
        let renewed = clock.now() + 40 * MINUTE;
        world.set(|s| s.failures = vec![GithubError::Limited(Until::At(renewed))]);
        watcher.turn().unwrap_err();
        assert!(!presence.working(clock));
        assert_eq!(watcher.next_due(), clock.steady() + 40 * MINUTE);
        let reads = world.state.borrow().reads;
        clock.pass(39 * MINUTE);
        watcher.take(&EVENT);
        watcher.take(&Wake::Notice);
        watcher.turn().unwrap();
        assert_eq!(world.state.borrow().reads, reads);
        clock.pass(MINUTE);
        watcher.turn().unwrap();
        assert_eq!(world.reports().len(), 1);
        assert!(presence.working(clock));
        assert_eq!(written.count("read_failed"), 1);
    });
}

/// A garbled header, or a clock that is wrong, mustn't stop the reporter for years.
#[test]
fn github_is_waited_for_an_hour_at_most() {
    let hour = Duration::from_hours(1);
    let second = Duration::from_secs(1);
    let years = Duration::from_secs(u32::MAX.into());
    for (asked, waited) in [
        (hour.saturating_sub(second), hour.saturating_sub(second)),
        (hour, hour),
        (hour + second, hour),
        (years, hour),
        // Nor is it asked again sooner than after another failure.
        (second, AFTER_FAILURE[0]),
    ] {
        for at in [false, true] {
            watching(Mode::Report, |world, clock, _, _, watcher| {
                let until = if at {
                    Until::At(clock.now() + asked)
                } else {
                    Until::After(asked)
                };
                world.set(|s| s.failures = vec![GithubError::Limited(until)]);
                watcher.turn().unwrap_err();
                assert_eq!(watcher.next_due(), clock.steady() + waited, "{until:?}");
            });
        }
    }
}

/// It is put off by itself, with pauses of its own that an event doesn't shorten. If it is the
/// only one that waits for checks, nothing shows that the token can read any, and the reporter
/// doesn't count as working.
#[test]
fn a_pull_request_that_cant_be_read_is_put_off_alone() {
    watching(Mode::Report, |world, clock, written, presence, watcher| {
        world.all_end(Conclusion::Success);
        world.set(|s| s.jobs_fail = Some(refused_jobs));
        for seconds in [30, 60, 120, 240, 300, 300] {
            watcher.turn().unwrap();
            assert_eq!(watcher.take_unread().len(), 1);
            let pause = Duration::from_secs(seconds);
            // The board is read at a notice all the same.
            assert_eq!(watcher.hold, None);
            assert_eq!(watcher.next_due(), clock.steady() + pause);
            clock.pass(pause.saturating_sub(Duration::from_nanos(1)));
            let lines = written.count("read_failed");
            event(watcher);
            assert_eq!(written.count("read_failed"), lines);
            clock.pass(Duration::from_nanos(1));
            // The sweep takes everything in, this one too.
            watcher.sweep = clock.steady() + SWEEP;
        }
        assert!(!presence.working(clock));
        // A good read, if only of checks that aren't done, and the pauses start over.
        world.set(|s| {
            s.jobs_fail = None;
            s.flows[1].conclusion = None;
        });
        watcher.turn().unwrap();
        assert!(presence.working(clock));
        world.all_end(Conclusion::Success);
        world.set(|s| s.jobs_fail = Some(refused_jobs));
        event(watcher);
        assert_eq!(watcher.next_due(), clock.steady() + AFTER_FAILURE[0]);
        world.set(|s| s.jobs_fail = None);
        clock.pass(AFTER_FAILURE[0]);
        watcher.turn().unwrap();
        assert_eq!(watcher.take_unread().len(), 0);
        assert_eq!(world.reports().len(), 1);
    });
}

const fn refused_jobs() -> GithubError {
    GithubError::Refused {
        what: "a workflow run's jobs",
        status: 404,
    }
}

/// Whether one pull request is put off or everything is depends on what went wrong, not on which
/// read it was.
#[test]
fn what_fails_while_jobs_are_read_holds_everything_unless_it_is_about_the_pull_request() {
    let hour = Duration::from_hours(1);
    let errors: [(Failing, Option<Duration>); 7] = [
        (
            || GithubError::Limited(Until::After(Duration::from_hours(1))),
            Some(hour),
        ),
        (|| GithubError::TokenRefused, Some(AFTER_FAILURE[0])),
        (|| GithubError::Failed(502), Some(AFTER_FAILURE[0])),
        (|| GithubError::TimedOut, Some(AFTER_FAILURE[0])),
        (refused_jobs, None),
        (
            || GithubError::Unreadable {
                what: "a workflow run's jobs",
                source: serde_json::from_str::<u8>("x").unwrap_err(),
            },
            None,
        ),
        (|| GithubError::TooMany("a workflow run's jobs"), None),
    ];
    for (error, held) in errors {
        watching(Mode::Report, |world, clock, _, _, watcher| {
            world.all_end(Conclusion::Success);
            world.set(|s| s.jobs_fail = Some(error));
            assert_eq!(watcher.turn().is_err(), held.is_some(), "{:?}", error());
            assert_eq!(watcher.take_unread().is_empty(), held.is_some());
            let until = held.map(|wait| clock.steady() + wait);
            assert_eq!(watcher.hold, until, "{:?}", error());
            // While everything is held, not even the board is read.
            let reads = world.state.borrow().reads;
            watcher.take(&Wake::Notice);
            watcher.turn().unwrap();
            let read = world.state.borrow().reads > reads;
            assert_eq!(read, held.is_none(), "{:?}", error());
        });
    }
}

/// The sweep read it before its pause was over, so the next event isn't kept waiting for that.
#[test]
fn a_good_read_ends_the_pause_of_a_pull_request() {
    watching(Mode::Report, |world, clock, _, _, watcher| {
        world.all_end(Conclusion::Success);
        world.set(|s| s.jobs_fail = Some(refused_jobs));
        watcher.turn().unwrap();
        world.set(|s| {
            s.jobs_fail = None;
            s.flows[1].conclusion = None;
        });
        watcher.sweep = clock.steady();
        watcher.turn().unwrap();
        world.all_end(Conclusion::Success);
        event(watcher);
        assert_eq!(world.reports().len(), 1);
    });
}

/// The runs are past their checks, so there is none to read, and nothing went wrong.
#[test]
fn a_reporter_with_no_checks_to_wait_for_counts_as_working() {
    watching(Mode::Report, |world, clock, _, presence, watcher| {
        world.set(|s| s.step = "audit");
        watcher.turn().unwrap();
        assert!(presence.working(clock));
    });
}

/// Only checks that were read show that the token can read them: not a pull request that is past
/// its checks, nor one that is closed.
#[test]
fn a_pull_request_without_checks_to_read_doesnt_make_up_for_one_that_cant_be_read() {
    for beside in [("audit", true), ("ci", false)] {
        watching(Mode::Report, |world, clock, _, presence, watcher| {
            world.set(|s| {
                s.beside = Some(beside);
                s.jobs_fail = Some(refused_jobs);
            });
            world.all_end(Conclusion::Success);
            watcher.turn().unwrap();
            assert_eq!(watcher.take_unread().len(), 1, "{beside:?}");
            assert_eq!(watcher.shown().len(), 1, "{beside:?}");
            assert!(!presence.working(clock), "{beside:?}");
        });
    }
}

/// The second read that a new head needs is made beside one that can't be read, and what is
/// said to be reported was.
#[test]
fn one_reading_goes_on_beside_a_pull_request_that_cant_be_read() {
    let once = |watcher: &mut Watcher<'_, World, World>, clock: &Stopped, dry_run| {
        let (_wakes, inbox) = std::sync::mpsc::channel();
        let (found, read) = read_once(watcher, clock, &inbox, dry_run);
        let found: Vec<_> = (found.runs.iter())
            .map(|s| (s.pull_request, s.report))
            .collect();
        (found, read.unwrap_err().problem().detail().to_owned())
    };
    let why = "couldn't read pull request #18 (uwb-2): GitHub refuses to show a workflow run's jobs (HTTP 404): \
               does the token have the permission?";
    for (mode, reports) in [(Mode::Report, 1), (Mode::Say, 0)] {
        watching(mode, |world, clock, _, _, watcher| {
            world.set(|s| {
                s.beside = Some(("ci", true));
                s.jobs_fail = Some(refused_jobs);
            });
            world.all_end(Conclusion::Success);
            world.pull(|p| p.head = H2.to_owned());
            let (found, failed) = once(watcher, clock, mode == Mode::Say);
            assert_eq!(found, [(PULL, "head")]);
            assert_eq!(failed, why);
            assert_eq!(world.reports().len(), reports);
        });
    }
    // It fails between the judgement and the report, so nothing was reported.
    let errors: [Failing; 2] = [refused_jobs, || GithubError::Failed(502)];
    for error in errors {
        watching(Mode::Report, |world, clock, _, _, watcher| {
            world.all_end(Conclusion::Success);
            world.set(|s| s.second_fails = Some(error));
            let (found, _) = once(watcher, clock, false);
            assert_eq!(found, []);
            assert_eq!(world.reports(), []);
        });
    }
}

/// It subscribes only after a good read, which is also what makes it count as working.
#[test]
fn the_pauses_grow_while_github_refuses_and_nothing_is_written_meanwhile() {
    watching(Mode::Report, |world, clock, _, presence, watcher| {
        world.set(|s| s.failures = (0..6).map(|_| GithubError::TokenRefused).collect());
        for seconds in [30, 60, 120, 240, 300, 300] {
            watcher.turn().unwrap_err();
            let pause = Duration::from_secs(seconds);
            assert_eq!(watcher.next_due(), clock.steady() + pause);
            clock.pass(pause);
        }
        assert!(!presence.working(clock));
        assert_eq!(world.state.borrow().subscribed, 0);
        watcher.turn().unwrap();
        assert!(presence.working(clock));
    });
}

#[test]
fn a_run_that_moves_before_the_subscription_is_read_without_a_notice() {
    watching(Mode::Report, |world, _, _, _, watcher| {
        let (wakes, _inbox) = std::sync::mpsc::channel();
        watcher.streams = Some(Streams::new(
            Box::new(|_| panic!("no stream is needed to find the moved run")),
            wakes,
        ));
        world.set(|state| {
            state.step = "build";
            state.step_on_subscribe = Some("ci");
        });
        world.all_end(Conclusion::Success);

        watcher.turn().unwrap();
        assert_eq!(world.state.borrow().subscribed, 1);
        assert_eq!(world.state.borrow().step, "ci");
        watcher.turn().unwrap();
        assert_eq!(world.state.borrow().step, "audit");
    });
}

#[test]
fn the_board_is_read_again_once_and_only_after_a_subscription() {
    watching(Mode::Report, |world, clock, written, _, watcher| {
        let (wakes, _inbox) = std::sync::mpsc::channel();
        watcher.streams = Some(Streams::new(
            Box::new(|_| panic!("no run waits for checks")),
            wakes,
        ));
        world.set(|state| {
            state.step = "build";
            state.subscribe_fails = 1;
        });
        watcher.turn().unwrap();
        assert_eq!(written.count("subscribe_failed"), 1);
        assert_eq!(world.state.borrow().subscribed, 0);
        assert_eq!(watcher.next_due(), clock.steady() + AFTER_FAILURE[0]);

        clock.pass(AFTER_FAILURE[0]);
        watcher.turn().unwrap();
        assert_eq!(world.state.borrow().subscribed, 1);
        assert_eq!(watcher.next_due(), Duration::ZERO);
        watcher.turn().unwrap();
        assert!(watcher.next_due() > clock.steady());
    });
}

/// Runs `test` with a watcher that has subscribed and read the board again. No run waits for
/// checks, so nothing but the subscription is due before the sweep.
fn subscribed(
    test: impl FnOnce(&World, &Stopped, &Written, &Presence, &mut Watcher<'_, World, World>),
) {
    watching(Mode::Report, |world, clock, written, presence, watcher| {
        let (wakes, _inbox) = std::sync::mpsc::channel();
        watcher.streams = Some(Streams::new(
            Box::new(|_| panic!("no stream is needed")),
            wakes,
        ));
        world.set(|state| state.step = "build");
        watcher.turn().unwrap();
        watcher.turn().unwrap();
        assert_eq!(world.state.borrow().subscribed, 1);
        assert_eq!(watcher.next_due(), clock.steady() + SUBSCRIPTION_LOOK);
        test(world, clock, written, presence, watcher);
    });
}

/// The run moves while nobody would tell the reporter, and no wake comes.
#[test]
fn a_subscription_that_was_removed_is_made_again_and_the_board_is_read() {
    subscribed(|world, clock, written, _, watcher| {
        clock.pass(SUBSCRIPTION_LOOK);
        watcher.turn().unwrap();
        assert_eq!(world.state.borrow().looked, 1);
        assert_eq!(world.state.borrow().subscribed, 1);
        assert_eq!(watcher.next_due(), clock.steady() + SUBSCRIPTION_LOOK);

        world.set(|state| {
            state.subscription = false;
            state.step_on_subscribe = Some("ci");
        });
        world.all_end(Conclusion::Success);
        clock.pass(SUBSCRIPTION_LOOK);
        watcher.turn().unwrap();
        assert_eq!(written.count("subscription_lost"), 1);
        assert_eq!(world.state.borrow().subscribed, 2);
        assert_eq!(watcher.next_due(), Duration::ZERO);
        watcher.turn().unwrap();
        assert_eq!(world.state.borrow().step, "audit");
    });
}

/// Neither its own turns nor a wake has it ask again before the pause is over.
#[test]
fn a_subscription_that_is_refused_is_asked_for_after_longer_and_longer_pauses() {
    subscribed(|world, clock, written, _, watcher| {
        let pauses = &AFTER_FAILURE[..4];
        world.set(|state| {
            state.subscription = false;
            state.subscribe_fails = pauses.len();
        });
        clock.pass(SUBSCRIPTION_LOOK);
        for (before, pause) in pauses.iter().enumerate() {
            watcher.turn().unwrap();
            assert_eq!(written.count("subscribe_failed"), before + 1);
            assert_eq!(watcher.next_due(), clock.steady() + *pause);
            watcher.take(&Wake::Notice);
            watcher.turn().unwrap();
            assert_eq!(written.count("subscribe_failed"), before + 1);
            assert_eq!(watcher.next_due(), clock.steady() + *pause);
            clock.pass(*pause);
        }
        watcher.turn().unwrap();
        assert_eq!(world.state.borrow().subscribed, 2);
        assert_eq!(watcher.next_due(), Duration::ZERO);
        // It was lost once, and known to be gone from then on.
        assert_eq!(written.count("subscription_lost"), 1);
        assert_eq!(world.state.borrow().looked, 1);
    });
}

#[test]
fn a_subscription_that_cant_be_looked_at_isnt_taken_for_removed() {
    subscribed(|world, clock, written, _, watcher| {
        world.set(|state| state.look_fails = 2);
        clock.pass(SUBSCRIPTION_LOOK);
        for pause in &AFTER_FAILURE[..2] {
            watcher.turn().unwrap();
            assert_eq!(watcher.next_due(), clock.steady() + *pause);
            clock.pass(*pause);
        }
        watcher.turn().unwrap();
        assert_eq!(watcher.next_due(), clock.steady() + SUBSCRIPTION_LOOK);
        assert_eq!(written.count("subscription_unread"), 2);
        assert_eq!(written.count("subscription_lost"), 0);
        assert_eq!(world.state.borrow().looked, 3);
        assert_eq!(world.state.borrow().subscribed, 1);

        // The answer ended the row of failures, so the next one has the first pause.
        world.set(|state| state.look_fails = 1);
        clock.pass(SUBSCRIPTION_LOOK);
        watcher.turn().unwrap();
        assert_eq!(watcher.next_due(), clock.steady() + AFTER_FAILURE[0]);
    });
}

/// Looking would make it seem to work, and a look that is due but not made would have the loop
/// spin.
#[test]
fn a_reporter_that_is_away_leaves_its_subscription_until_the_next_good_read() {
    subscribed(|world, clock, _, presence, watcher| {
        world.set(|state| state.subscription = false);
        presence.away();
        clock.pass(SUBSCRIPTION_LOOK);
        watcher.turn().unwrap();
        assert_eq!(world.state.borrow().looked, 0);
        let sweep = SWEEP.saturating_sub(SUBSCRIPTION_LOOK);
        assert_eq!(watcher.next_due(), clock.steady() + sweep);

        clock.pass(sweep);
        watcher.turn().unwrap();
        assert_eq!(world.state.borrow().looked, 1);
        assert_eq!(world.state.borrow().subscribed, 2);
    });
}

#[test]
fn after_a_sleep_everything_is_read_again_at_once() {
    watching(Mode::Report, |world, clock, written, _, watcher| {
        watcher.turn().unwrap();
        world.all_end(Conclusion::Success);
        clock.pass(MINUTE);
        watcher.turn().unwrap();
        assert_eq!(world.reports(), []);
        clock.sleep(60 * MINUTE);
        watcher.turn().unwrap();
        assert_eq!(world.reports().len(), 1);
        assert_eq!(written.count("woke"), 1);
    });
}

#[test]
fn a_refusal_is_an_outcome_and_the_next_read_says_more() {
    watching(Mode::Report, |world, clock, written, _, watcher| {
        world.pull(|p| p.head = H2.to_owned());
        watcher.turn().unwrap();
        clock.pass(SECOND_READ);
        // GitHub's rate limit is one thing; that Muster has heard of the head is no failure.
        world.set(|s| {
            s.failures.clear();
            s.step = "audit";
        });
        watcher.take(&Wake::Notice);
        watcher.turn().unwrap();
        clock.pass(SECOND_READ);
        watcher.turn().unwrap();
        assert_eq!(written.count("read_failed"), 0);
        assert_eq!(world.reports().len(), 1);
    });
}

#[test]
fn the_first_four_that_came_to_wait_have_the_streams() {
    let at = |minute: u32| start() + minute * MINUTE;
    let waiting = vec![
        (at(5), 25),
        (at(1), 21),
        (at(4), 24),
        (at(1), 21),
        (at(3), 23),
        (at(2), 22),
    ];
    assert_eq!(first_come(waiting), [21, 22, 23, 24]);
}

// ---- order and repeats ---------------------------------------------------------------------

/// The world changes before any read, and wakes come in any order and number. Then it comes to
/// rest, the checks ending as `last`. Fails if a report wasn't borne out by the checks, or the
/// run doesn't end where they lead.
fn property(seed: u64, flaw: Flaw, last: Conclusion) -> Result<(), String> {
    watching(Mode::Report, |world, clock, _, _, watcher| {
        let mut rng = fastrand::Rng::with_seed(seed);
        world.set(|s| {
            // Two workflows have a job of the same name.
            s.flows.push(Flow::going(3, "check"));
            s.chaos = Some(rng.fork());
            s.flaw = flaw;
        });
        let step = |rng: &mut fastrand::Rng, watcher: &mut Watcher<'_, World, World>| {
            for _ in 0..rng.u8(0..4) {
                watcher.take(if rng.bool() { &EVENT } else { &Wake::Notice });
            }
            watcher.turn().unwrap();
            clock.pass(Duration::from_secs(rng.u64(0..90)));
        };
        for _ in 0..60 {
            step(&mut rng, watcher);
        }
        world.set(|s| {
            s.chaos = None;
            if s.step == "build" {
                s.new_round(clock.now());
            }
        });
        // The holder pushes nothing more, so the checks end once and for all.
        if world.state.borrow().step == "ci" {
            world.all_end(last);
        }
        let done = world.state.borrow().step == "audit";
        for _ in 0..20 {
            step(&mut rng, watcher);
        }
        let state = world.state.borrow();
        if let Some(wrong) = &state.wrong {
            return Err(wrong.clone());
        }
        let expected = if done || last == Conclusion::Success {
            "audit"
        } else {
            "build"
        };
        if state.step == expected {
            Ok(())
        } else {
            Err(format!("ended at {}, not {expected}", state.step))
        }
    })
}

/// The property is tried with as many seeds.
const SEEDS: u64 = 400;

#[test]
fn any_order_of_wakes_ends_in_the_same_report_and_no_round_fails_on_an_old_result() {
    for seed in 0..SEEDS {
        for last in [Conclusion::Success, Conclusion::Failure] {
            property(seed, Flaw::None, last).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        }
    }
}

#[test]
fn the_property_finds_each_planted_mistake() {
    for flaw in [
        Flaw::UnfinishedLeftOut,
        Flaw::RunReadOnce,
        Flaw::ChecksReadOnce,
    ] {
        let found = (0..SEEDS).any(|seed| property(seed, flaw, Conclusion::Success).is_err());
        assert!(found, "{flaw:?} went unnoticed");
    }
}

// ---- comments ----------------------------------------------------------------------------------

/// Runs `test` with the comments since the start, kept in a folder of its own, and one of them on
/// the pull request.
fn relaying(test: impl FnOnce(&World, &Stopped, &Written, &mut Watcher<'_, World, World>)) {
    let dir = tempfile::tempdir().unwrap();
    let settings = Settings {
        since: start(),
        agents: Vec::new(),
        pulls: "https://github.com/someone/project/pull".to_owned(),
        kept: dir.path().join("uwb.pulls.json"),
        mode: Mode::Report,
    };
    watching_with(
        Mode::Report,
        Some(settings),
        |world, clock, written, _, watcher| {
            world.set(|s| s.comment = Some(written_at(start())));
            test(world, clock, written, watcher);
        },
    );
}

fn written_at(at: Timestamp) -> Item {
    Item {
        place: Place::Comment(5),
        node: "N5".to_owned(),
        changed: at,
        left_out: false,
        own: Hands {
            author: Some(Account {
                kind: Kind::User,
                login: "owner".to_owned(),
            }),
            written: at,
            edited: None,
            editor: None,
        },
        on_code: Vec::new(),
    }
}

/// While the run waits for its checks, past them, and back at its work, which names no pull
/// request any more.
#[test]
fn comments_are_read_every_2_minutes_at_whatever_step_the_run_is() {
    relaying(|world, clock, _, watcher| {
        watcher.turn().unwrap();
        assert_eq!(world.state.borrow().noted.len(), 1);
        assert_eq!(world.state.borrow().talked, 1);
        for (n, step) in (2..).zip(["ci", "audit", "build"]) {
            clock.pass(Duration::from_secs(1));
            world.set(|s| {
                s.step = step;
                s.round = if step == "build" { 2 } else { 1 };
                s.comment = Some(written_at(clock.now()));
            });
            watcher.take(&Wake::Notice);
            watcher.turn().unwrap();
            assert_eq!(world.state.borrow().noted.len(), n - 1, "{step}");
            clock.pass(comments::PACE);
            assert!(watcher.next_due() <= clock.steady(), "{step}");
            watcher.turn().unwrap();
            assert_eq!(world.state.borrow().noted.len(), n, "{step}");
            assert_eq!(world.state.borrow().talked, n, "{step}");
        }
        // The run ended: nobody works on the pull request any more.
        world.set(|s| s.gone = true);
        watcher.take(&Wake::Notice);
        clock.pass(comments::PACE);
        watcher.turn().unwrap();
        assert_eq!(world.state.borrow().talked, 4);
    });
}

#[test]
fn a_closed_pull_requests_comments_and_a_forks_are_left_alone() {
    let changes: [fn(&mut Pull); 2] = [|p| p.fork = true, |p| p.open = false];
    for change in changes {
        relaying(|world, _, _, watcher| {
            world.pull(change);
            watcher.turn().unwrap();
            assert_eq!(world.state.borrow().talked, 1);
            assert_eq!(world.state.borrow().noted.len(), 0);
        });
    }
}

/// An event may be a review, so the comments are read with the pull request.
#[test]
fn an_event_brings_the_comments_too() {
    relaying(|world, clock, _, watcher| {
        watcher.turn().unwrap();
        clock.pass(Duration::from_secs(1));
        world.set(|s| s.comment = Some(written_at(clock.now())));
        event(watcher);
        assert_eq!(world.state.borrow().noted.len(), 2);
    });
}

/// The query for the comments brings the pull request's head as well.
#[test]
fn a_new_head_is_found_with_the_comments() {
    relaying(|world, clock, _, watcher| {
        world.set(|s| s.step = "audit");
        watcher.turn().unwrap();
        // The run moves a minute later, so the comments are due a minute before it.
        clock.pass(MINUTE);
        world.set(|s| s.round = 2);
        watcher.take(&Wake::Notice);
        watcher.turn().unwrap();
        world.pull(|p| p.head = H2.to_owned());
        clock.pass(MINUTE);
        watcher.turn().unwrap();
        assert_eq!(watcher.next_due(), clock.steady());
        watcher.turn().unwrap();
        clock.pass(SECOND_READ);
        watcher.turn().unwrap();
        assert_eq!(
            world.reports(),
            [(ReportOutcome::Head, H2.to_owned(), None)]
        );
    });
}

/// GitHub won't answer the larger query. The checks are judged all the same, and the comments come
/// once it does.
#[test]
fn comments_that_cant_be_read_hold_up_no_check() {
    relaying(|world, clock, written, watcher| {
        world.set(|s| s.talks_fail = Some(|| GithubError::Failed(502)));
        assert!(watcher.turn().is_err());
        assert_eq!(written.count("comments_failed"), 1);
        assert_eq!(written.count("read_failed"), 0);
        world.all_end(Conclusion::Success);
        watcher.take(&EVENT);
        assert!(watcher.turn().is_err());
        assert_eq!(world.reports().len(), 1);
        world.set(|s| s.talks_fail = None);
        clock.pass(AFTER_FAILURE[1]);
        watcher.turn().unwrap();
        assert_eq!(world.state.borrow().noted.len(), 1);
    });
}

/// That is for every read.
#[test]
fn a_limit_that_the_comments_met_holds_everything() {
    relaying(|world, clock, written, watcher| {
        world.set(|s| {
            s.talks_fail = Some(|| GithubError::Limited(Until::After(Duration::from_mins(20))));
        });
        assert!(watcher.turn().is_err());
        assert_eq!(written.count("read_failed"), 1);
        assert_eq!(watcher.next_due(), clock.steady() + 20 * MINUTE);
    });
}
