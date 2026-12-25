use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;

use crate::{
    AgentId, Credential, EventVerb, Holding, LeaseLost, Readiness, Status, Task, TaskId, TaskKind,
    Title, check_holder,
};

use super::definition::{is_head, position, render};
use super::{
    Decision, Evidence, EvidenceValue, ProcedureDef, ProcedureError, Run, RunEnd, Serves, StepBy,
    StepDefinition, StepEvidence, StepKind,
};

/// A step request. Decision actions are produced by the decision transaction.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum StepAction<'a> {
    /// Pass with this evidence and, for work, a report.
    Pass {
        /// The step named by the caller.
        step: &'a str,
        /// The evidence supplied.
        evidence: &'a Evidence,
        /// The report of a work pass.
        report: Option<&'a str>,
    },
    /// Send the run back.
    Fail {
        /// The step named by the caller.
        step: &'a str,
        /// The head the failure is about, if supplied.
        head: Option<&'a str>,
        /// The caller's reason.
        reason: &'a str,
    },
    /// Report a head, using force for a return to a previously seen head.
    Head(&'a str),
    /// Re-enter the current step in a fresh round.
    Retry(&'a str),
    /// The last open decision has been answered.
    DecisionsAnswered,
    /// A decision answer sends the run back, even if others are still open.
    SendBack(&'a str),
    /// End the run while leaving its task open.
    Detach(&'a str),
}

/// The identity and credential for a gate action.
#[derive(Debug, Clone, Copy)]
pub struct GateActor<'a> {
    /// Who called.
    pub agent: &'a AgentId,
    /// The launcher header, when present.
    pub launcher: Option<&'a str>,
    /// The caller's claim token, force, or neither.
    pub credential: &'a Credential,
}

/// Facts read together by the store before evaluating a gate.
#[derive(Debug, Clone, Copy)]
pub struct StepFacts<'a> {
    /// The task following the run.
    pub task: &'a Task,
    /// The pinned definition.
    pub definition: &'a ProcedureDef,
    /// The task's current run.
    pub run: &'a Run,
    /// The task's decisions, including the proposed answer for a decision action.
    pub decisions: &'a [Decision],
    /// Readiness for reviving the parent task's claim.
    pub readiness: Readiness,
    /// A spawned task, its backlink and readiness for reviving its claim.
    pub spawned: Option<(&'a Task, &'a Serves, Readiness)>,
    /// The server's clock.
    pub now: Timestamp,
}

/// A task to create in the same transaction that enters its step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnTask {
    /// The rendered title.
    pub title: Title,
    /// The rendered brief.
    pub body: String,
    /// The configured labels.
    pub labels: BTreeSet<String>,
    /// The backlink the spawned task carries.
    pub serves: Serves,
}

/// One event to append on the task in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepEvent {
    /// The event verb.
    pub verb: EventVerb,
    /// The accepted state after this event, without the run's `report`: a change may have an
    /// event for each `decision` step it passes, and a commit with a large report in each is a
    /// change set no reader of the feed can take (docs/concurrency.md, "No reply past the
    /// SDK's limit"). Only a `work` step's pass changes the report, so the store writes it in
    /// that pass's event, the one with [`gave_report`](Self::gave_report): not always the
    /// change's first `step_passed`, since a new head may enter a `decision` step that passes on
    /// its own before the `work` step.
    pub after: Run,
    /// The supplied reason, when there is one.
    pub reason: Option<String>,
    /// Whether this is the pass of a `work` step, which gave the change's report.
    pub gave_report: bool,
}

/// The effects to write atomically. An empty event list means a repeat.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct StepChange {
    /// The resulting run. Fill its awaits with the id assigned to the new task.
    pub run: Run,
    /// The ordered events.
    pub events: Vec<StepEvent>,
    /// A task to create, with its backlink.
    pub spawn: Option<SpawnTask>,
    /// A spawned task whose round is void. The transaction that writes the run must write
    /// this task too, by closing it or by bumping its `rev`: a claim, a release or an expiry
    /// of it that read the round as live then conflicts, and its retry sees the round void
    /// (docs/concurrency.md, "Write skew, and how each rule avoids it").
    pub void: Option<TaskId>,
    /// The task whose expired claim to revive, if any.
    pub revive: Option<TaskId>,
}

/// Why a gate or run start is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum GateError {
    /// An invalid definition.
    #[error(transparent)]
    Definition(#[from] ProcedureError),
    /// The task has never followed a procedure.
    #[error("the task follows no procedure")]
    NoRun,
    /// The task has no live run.
    #[error("the run has ended")]
    Ended,
    /// The step isn't current.
    #[error("the run is at {current}, not {requested}")]
    WrongStep {
        /// Current step.
        current: String,
        /// Requested step.
        requested: String,
    },
    /// The definition hasn't been pinned to this run.
    #[error("the definition does not match the run")]
    DefinitionMismatch,
    /// The task cannot start a procedure.
    #[error("a procedure cannot start on this task")]
    CannotStart,
    /// An earlier gate does not have its pass for the current run.
    #[error("the run is missing current evidence for {0}")]
    EarlierGate(String),
    /// A required field was absent or had the wrong type.
    #[error("missing or invalid evidence field {0}")]
    Evidence(String),
    /// A report used a head other than the current one.
    #[error("the reported head is stale")]
    StaleHead,
    /// The head does not have the required format.
    #[error("the head must be 40 or 64 lowercase hexadecimal digits")]
    InvalidHead,
    /// The definition has no head field.
    #[error("the definition has no head field")]
    NoHead,
    /// A run may track at most 64 distinct heads.
    #[error("the run has seen 64 heads")]
    HeadLimit,
    /// A run may track at most 64 authors.
    #[error("the run has 64 authors")]
    AuthorLimit,
    /// The caller does not meet the step's authorization rule.
    #[error("the caller may not report this step")]
    Reporter,
    /// The step takes a claim token, and none was sent.
    #[error("the caller may not report this step: it needs a claim token, and none was sent")]
    NoToken,
    /// The caller is an author of the work.
    #[error("an author can't give this verdict")]
    Author,
    /// The presented claim is gone (exit 4).
    #[error("lease lost: {0}")]
    LeaseLost(LeaseLost),
    /// A verdict for a superseded round.
    #[error("the spawned task's round is void")]
    VoidRound,
    /// Only a work pass or a head reset accepts force.
    #[error("--force cannot be used for this action")]
    Force,
    /// A work pass requires a report.
    #[error("a work pass needs a report")]
    ReportRequired,
    /// A report was given with something else, which would drop it.
    #[error("only a work pass takes a report")]
    ReportUnused,
    /// A reason was given with something that isn't a failure, which would drop it.
    #[error("only a failure takes a reason")]
    ReasonUnused,
    /// A failure, send-back or detach requires a reason.
    #[error("a reason is required")]
    ReasonRequired,
    /// This step has no failure edge.
    #[error("step {0} has no failure edge")]
    NoFailure(String),
    /// There are still unanswered decisions.
    #[error("the task has open decisions")]
    OpenDecisions,
    /// A step's round is exhausted.
    #[error("the step has no more rounds")]
    RoundLimit,
    /// The rendered task does not fit a task's constraints.
    #[error("the spawned task's title or body is invalid")]
    SpawnText,
}

impl StepChange {
    fn new(run: Run) -> Self {
        Self {
            run,
            events: Vec::new(),
            spawn: None,
            void: None,
            revive: None,
        }
    }

    fn event(&mut self, verb: EventVerb, reason: Option<&str>) {
        // Taken out for the copy, not copied and dropped: it can be as large as a request.
        let report = self.run.report.take();
        let after = self.run.clone();
        self.run.report = report;
        self.events.push(StepEvent {
            verb,
            after,
            reason: reason.map(str::to_owned),
            gave_report: false,
        });
    }

    /// Records the id given to the task the change spawns ([`StepChange::spawn`]) as the one
    /// its run awaits, in the run and in the event that entered the step. Entering a step is
    /// the last thing a change does, so that is its last event.
    pub fn spawned(&mut self, id: &TaskId) {
        self.run.awaits = Some(id.clone());
        if let Some(entered) = self.events.last_mut() {
            entered.after.awaits = Some(id.clone());
        }
    }

    fn void_spawn(&mut self) {
        if let Some(spawned) = self.run.awaits.take() {
            self.void = Some(spawned);
        }
        self.spawn = None;
    }

    fn enter(&mut self, context: &Evaluation<'_>, index: usize) -> Result<(), GateError> {
        let step = context.path[index];
        self.void_spawn();
        let rounds = self.run.rounds.entry(step.name.clone()).or_default();
        *rounds = rounds.checked_add(1).ok_or(GateError::RoundLimit)?;
        self.run.round = *rounds;
        self.run.step.clone_from(&step.name);
        self.run.since = context.now;
        if step.kind == StepKind::Work
            && let Some(holder) = context.task.claim()
        {
            self.run.add_author(&holder.agent)?;
        }
        self.spawn = step
            .task
            .as_ref()
            .map(|task| {
                let field = |name: &str| self.template_value(context.task, name);
                let title = render(&task.title, field)
                    .and_then(|title| spawn_title(title, self.run.round))
                    .ok_or(GateError::SpawnText)?;
                let body = render(&task.body, field)
                    .filter(|body| body.len() <= 64 * 1024)
                    .ok_or(GateError::SpawnText)?;
                Ok::<_, GateError>(SpawnTask {
                    title,
                    body,
                    labels: task.labels.clone(),
                    serves: Serves {
                        task: context.task.id.clone(),
                        step: step.name.clone(),
                        round: self.run.round,
                    },
                })
            })
            .transpose()?;
        Ok(())
    }

    fn template_value(&self, task: &Task, name: &str) -> Option<String> {
        match name {
            "id" => return Some(task.id.to_string()),
            "title" => return Some(task.title.as_str().to_owned()),
            _ => {}
        }
        let value = self
            .run
            .evidence
            .values()
            .filter_map(|evidence| evidence.fields.get(name).map(|value| (evidence.at, value)))
            .max_by_key(|(at, _)| *at)
            .map(|(_, value)| value)
            .or_else(|| self.run.start.get(name))?;
        Some(match value {
            EvidenceValue::Int(number) => number.to_string(),
            EvidenceValue::Text(text) => text.clone(),
        })
    }

    fn reset(&mut self, context: &Evaluation<'_>, index: usize) -> Result<(), GateError> {
        for step in &context.path[index..] {
            self.run.evidence.remove(&step.name);
        }
        self.enter(context, index)
    }

    fn advance(&mut self, context: &Evaluation<'_>, index: usize) -> Result<(), GateError> {
        if index + 1 == context.path.len() {
            self.void_spawn();
            self.run.ended = Some(RunEnd::Done);
            Ok(())
        } else {
            self.enter(context, index + 1)
        }
    }
}

/// A spawned task's title: the rendered one with its round, from the second on, cut to what a
/// title may hold. A run's task may itself have the longest title there is, and a pass must
/// not fail for it.
fn spawn_title(mut title: String, round: u32) -> Option<Title> {
    let round = if round == 1 {
        String::new()
    } else {
        format!(" (round {round})")
    };
    let room = Title::MAX_CHARS.checked_sub(round.chars().count())?;
    if title.chars().count() > room {
        title = title.chars().take(room.checked_sub(1)?).collect();
        title.push('…');
    }
    Title::new(title + &round).ok()
}

struct Evaluation<'a> {
    task: &'a Task,
    path: Vec<&'a StepDefinition>,
    definition: &'a ProcedureDef,
    decisions: &'a [Decision],
    actor: GateActor<'a>,
    now: Timestamp,
}

impl Run {
    /// Ends the run because its task closes as anything but its own `done`: `abandoned`, with
    /// the round it awaits void. `None` if the run has already ended.
    pub fn abandon(&self) -> Option<StepChange> {
        if self.ended.is_some() {
            return None;
        }
        let mut change = StepChange::new(self.clone());
        change.void_spawn();
        change.run.ended = Some(RunEnd::Abandoned);
        change.event(EventVerb::ProcedureEnded, None);
        Some(change)
    }

    /// Evaluates starting a run, including any initial automatic passes and spawn.
    ///
    /// # Errors
    /// If the task, definition or initial evidence does not allow starting.
    pub fn start(
        task: &Task,
        definition: &ProcedureDef,
        version: u32,
        evidence: Evidence,
        decisions: &[Decision],
        actor: &AgentId,
        now: Timestamp,
    ) -> Result<StepChange, GateError> {
        if task
            .procedure
            .as_ref()
            .is_some_and(|run| run.ended.is_none())
            || version == 0
            || task.status() == Status::Closed
            || task.kind == TaskKind::Epic
        {
            return Err(GateError::CannotStart);
        }
        definition.validate()?;
        for (name, kind) in &definition.start.evidence {
            if !evidence.get(name).is_some_and(|value| kind.accepts(value)) {
                return Err(GateError::Evidence(name.clone()));
            }
        }
        if let Some(extra) = evidence
            .keys()
            .find(|name| !definition.start.evidence.contains_key(*name))
        {
            return Err(GateError::Evidence(extra.clone()));
        }
        let path = definition.path()?;
        let run = Self {
            name: definition.name.clone(),
            version,
            step: path[0].name.clone(),
            since: now,
            round: 1,
            rounds: BTreeMap::new(),
            head: None,
            heads: BTreeSet::new(),
            start: evidence,
            evidence: BTreeMap::new(),
            report: None,
            authors: BTreeSet::new(),
            awaits: None,
            breaches: 0,
            ended: None,
        };
        let context = Evaluation {
            task,
            path,
            definition,
            decisions,
            actor: GateActor {
                agent: actor,
                launcher: None,
                credential: &Credential::NoToken,
            },
            now,
        };
        let mut change = StepChange::new(run);
        change.enter(&context, 0)?;
        change.event(EventVerb::ProcedureStarted, None);
        context.auto_pass(&mut change)?;
        Ok(change)
    }
}

fn step_position(path: &[&StepDefinition], run: &Run, step: &str) -> Result<usize, GateError> {
    if run.ended.is_some() {
        return Err(GateError::Ended);
    }
    if run.step != step {
        return Err(GateError::WrongStep {
            current: run.step.clone(),
            requested: step.to_owned(),
        });
    }
    position(path, step).map_err(Into::into)
}

fn earlier_gates(
    definition: &ProcedureDef,
    path: &[&StepDefinition],
    run: &Run,
    index: usize,
) -> Result<(), GateError> {
    for step in &path[..index] {
        let Some(evidence) = run.evidence.get(&step.name) else {
            return Err(GateError::EarlierGate(step.name.clone()));
        };
        let stale = definition.head.as_ref().is_some_and(|head| {
            step.evidence.contains_key(head)
                && !matches!(evidence.fields.get(head), Some(EvidenceValue::Text(text)) if Some(text) == run.head.as_ref())
        });
        if run.rounds.get(&step.name) != Some(&evidence.round)
            || (step.kind != StepKind::Work && stale)
        {
            return Err(GateError::EarlierGate(step.name.clone()));
        }
    }
    Ok(())
}

/// Whether the step's `by` rule lets this agent report it, whatever claim token the step also
/// takes: no author where authors are excluded, and only a person where a person is asked for.
fn may_report(
    step: &StepDefinition,
    run: &Run,
    agent: &AgentId,
    launcher: Option<&str>,
) -> Result<(), GateError> {
    match step.reporter() {
        Some(StepBy::NotAuthor | StepBy::TaskHolder) if run.authors.contains(agent) => {
            Err(GateError::Author)
        }
        Some(StepBy::Person) if agent.name() != "human" || launcher.is_some() => {
            Err(GateError::Reporter)
        }
        _ => Ok(()),
    }
}

/// Tests whether the run has reached a step with its required prior passes, and whether the
/// step's `by` rule lets the caller report it. A claim token isn't asked for: a step that takes
/// one still refuses a report without it.
///
/// # Errors
/// Returns why this gate is currently unavailable, to this caller.
pub fn check_gate(
    facts: &StepFacts<'_>,
    agent: &AgentId,
    launcher: Option<&str>,
    step: &str,
) -> Result<(), GateError> {
    let path = facts.definition.path()?;
    if facts.run.name != facts.definition.name {
        return Err(GateError::DefinitionMismatch);
    }
    let index = step_position(&path, facts.run, step)?;
    earlier_gates(facts.definition, &path, facts.run, index)?;
    if path[index].kind == StepKind::Decision && facts.decisions.iter().any(|d| d.answer.is_none())
    {
        return Err(GateError::OpenDecisions);
    }
    may_report(path[index], facts.run, agent, launcher)
}

/// Decides a procedure action without writing anything.
///
/// # Errors
/// Returns the gate that refused the action.
pub fn decide_step(
    facts: &StepFacts<'_>,
    actor: GateActor<'_>,
    action: StepAction<'_>,
) -> Result<StepChange, GateError> {
    if facts.run.name != facts.definition.name {
        return Err(GateError::DefinitionMismatch);
    }
    // A pass may repeat the run's last one, which writes nothing.
    if facts.run.ended.is_some() && !matches!(action, StepAction::Pass { .. }) {
        return Err(GateError::Ended);
    }
    let context = Evaluation {
        task: facts.task,
        path: facts.definition.path()?,
        definition: facts.definition,
        decisions: facts.decisions,
        actor,
        now: facts.now,
    };
    let mut change = StepChange::new(facts.run.clone());
    match action {
        StepAction::Pass {
            step,
            evidence,
            report,
        } => context.pass(&mut change, facts, step, evidence, report)?,
        StepAction::Head(head) => {
            let author = context.head_author(facts)?;
            context.set_head(&mut change, head, author)?;
        }
        _ => context.other_action(&mut change, facts, action)?,
    }
    Ok(change)
}

impl Evaluation<'_> {
    fn holding(&self, task: &Task, readiness: Readiness) -> Result<Holding, GateError> {
        let Credential::Token(token) = self.actor.credential else {
            return Err(GateError::NoToken);
        };
        let holder = task
            .claim()
            .map(|claim| (&claim.agent, &claim.token))
            .or_else(|| task.last_claim().map(|claim| (&claim.agent, &claim.token)));
        if holder
            .is_some_and(|(holder, held_token)| held_token == token && holder != self.actor.agent)
        {
            return Err(GateError::LeaseLost(LeaseLost::HeldByAnother));
        }
        match check_holder(token, task, readiness, self.now) {
            Holding::Lost(why) => Err(GateError::LeaseLost(why)),
            holding => Ok(holding),
        }
    }

    fn authorize(
        &self,
        facts: &StepFacts<'_>,
        step: &StepDefinition,
        work_pass: bool,
        repeat: Option<&StepEvidence>,
    ) -> Result<Option<TaskId>, GateError> {
        if matches!(self.actor.credential, Credential::Force) {
            return if work_pass && step.kind == StepKind::Work {
                Ok(None)
            } else {
                Err(GateError::Force)
            };
        }
        may_report(step, facts.run, self.actor.agent, self.actor.launcher)?;
        let claimant = match step.reporter() {
            Some(StepBy::Holder) => Some((facts.task, facts.readiness)),
            Some(StepBy::TaskHolder) => {
                // A step the run isn't at has no round to call void: the wrong step comes first.
                let void = || match step_position(&self.path, facts.run, &step.name) {
                    Ok(_) => GateError::VoidRound,
                    Err(wrong) => wrong,
                };
                let (task, serves, readiness) = facts.spawned.ok_or_else(void)?;
                if serves.task != facts.task.id
                    || serves.step != step.name
                    || !repeat.map_or_else(
                        || serves.is_live(&task.id, facts.run),
                        |evidence| serves.round == evidence.round,
                    )
                {
                    return Err(void());
                }
                Some((task, readiness))
            }
            Some(StepBy::Anyone | StepBy::NotAuthor | StepBy::Person) => None,
            _ => return Err(GateError::Reporter),
        };
        if let Some((task, readiness)) = claimant {
            // A repeat writes nothing, so the claim that gave the pass may have ended since: a
            // run's last pass ends it itself.
            if repeat.is_some() && self.held(task) {
                return Ok(None);
            }
            let holding = self.holding(task, readiness)?;
            return Ok((holding == Holding::Revivable).then(|| task.id.clone()));
        }
        Ok(None)
    }

    /// Whether the caller presents the token of a claim it holds on `task`, or held last.
    fn held(&self, task: &Task) -> bool {
        let Credential::Token(token) = self.actor.credential else {
            return false;
        };
        let agent = self.actor.agent;
        task.claim()
            .is_some_and(|claim| claim.token == *token && claim.agent == *agent)
            || task
                .last_claim()
                .is_some_and(|claim| claim.token == *token && claim.agent == *agent)
    }

    /// Whether the reporter of a head is its author: it sent the run's claim token, or a
    /// spawned task's. The claim must stand, as for a pass, but for a spawned task whose round
    /// is void: Muster ends that claim itself, and its holder may have pushed first, so the
    /// token of its last claim still says who wrote the head.
    fn head_author(&self, facts: &StepFacts<'_>) -> Result<bool, GateError> {
        let Credential::Token(token) = self.actor.credential else {
            return Ok(false);
        };
        let (task, readiness) = match facts.spawned {
            Some((task, serves, _))
                if serves.task == facts.task.id
                    && !serves.is_live(&task.id, facts.run)
                    && self.held(task) =>
            {
                return Ok(true);
            }
            Some((task, serves, readiness))
                if serves.task == facts.task.id
                    && (task.claim().is_some_and(|claim| claim.token == *token)
                        || task.last_claim().is_some_and(|claim| claim.token == *token)) =>
            {
                (task, readiness)
            }
            _ => (facts.task, facts.readiness),
        };
        self.holding(task, readiness).map(|_| true)
    }

    /// A report of the head the run already has. It changes nothing, unless it names an author
    /// of the head nobody had named: a pass that agent gave for the head was an author's, so
    /// the run goes back as for a new head.
    fn same_head(
        &self,
        change: &mut StepChange,
        reset: usize,
        author: bool,
    ) -> Result<(), GateError> {
        let agent = self.actor.agent;
        if !author || change.run.authors.contains(agent) {
            return Ok(());
        }
        change.run.add_author(agent)?;
        let own_pass = self.path[reset..].iter().any(|step| {
            matches!(
                step.reporter(),
                Some(StepBy::NotAuthor | StepBy::TaskHolder)
            ) && change
                .run
                .evidence
                .get(&step.name)
                .is_some_and(|given| given.by == *agent)
        });
        if own_pass {
            change.reset(self, reset)?;
            change.event(EventVerb::StepReset, None);
            self.auto_pass(change)
        } else {
            change.event(EventVerb::StepReported, None);
            Ok(())
        }
    }

    fn set_head(&self, change: &mut StepChange, head: &str, author: bool) -> Result<(), GateError> {
        let reset = self
            .definition
            .on_new_head
            .as_deref()
            .ok_or(GateError::NoHead)?;
        if !is_head(head) {
            return Err(GateError::InvalidHead);
        }
        let reset = position(&self.path, reset)?;
        if change.run.head.as_deref() == Some(head) {
            return self.same_head(change, reset, author);
        }
        let seen = change.run.heads.contains(head);
        if seen && !matches!(self.actor.credential, Credential::Force) {
            return Err(GateError::StaleHead);
        }
        if !seen && change.run.heads.len() >= 64 {
            return Err(GateError::HeadLimit);
        }
        if author {
            change.run.add_author(self.actor.agent)?;
        }
        change.run.heads.insert(head.to_owned());
        change.run.head = Some(head.to_owned());
        let current = position(&self.path, &change.run.step)?;
        if current > reset || (current == reset && self.path[current].kind == StepKind::Task) {
            change.reset(self, reset)?;
            change.event(EventVerb::StepReset, None);
            self.auto_pass(change)?;
        } else {
            change.event(EventVerb::StepReported, None);
        }
        Ok(())
    }

    fn pass(
        &self,
        change: &mut StepChange,
        facts: &StepFacts<'_>,
        name: &str,
        evidence: &Evidence,
        report: Option<&str>,
    ) -> Result<(), GateError> {
        let index = position(&self.path, name)?;
        let step = self.path[index];
        let head_key = self.definition.head.as_deref();
        let head = match head_key.and_then(|key| evidence.get(key)) {
            Some(EvidenceValue::Text(text)) if is_head(text) => Some(text.as_str()),
            Some(_) => return Err(GateError::InvalidHead),
            None => None,
        };
        let stale = head.is_some() && head != change.run.head.as_deref();
        // The same report again, of the round it was accepted in. A breach's was accepted
        // whatever its head and wherever the run was.
        let breached = change.run.ended == Some(RunEnd::Breached);
        let round = change.run.rounds.get(name).copied().unwrap_or(1);
        let accepted = change.run.evidence.get(name);
        let repeat = accepted.filter(|previous| {
            (!stale || breached) && previous.fields == *evidence && previous.round == round
        });
        if change.run.ended.is_some() && repeat.is_none() {
            return Err(GateError::Ended);
        }
        for (name, kind) in &step.evidence {
            if !evidence.get(name).is_some_and(|value| kind.accepts(value)) {
                return Err(GateError::Evidence(name.clone()));
            }
        }
        if let Some(extra) = evidence
            .keys()
            .find(|name| !step.evidence.contains_key(*name) && Some(name.as_str()) != head_key)
        {
            return Err(GateError::Evidence(extra.clone()));
        }
        change.revive = self.authorize(facts, step, true, repeat)?;
        if repeat.is_some() {
            change.revive = None;
            return Ok(());
        }
        // A step already passed for this head isn't breached by a second, different report of
        // it: that is refused below, and the accepted evidence stays.
        if step.breach && (stale || (change.run.step != name && accepted.is_none())) {
            Self::record(
                &mut change.run,
                step,
                evidence.clone(),
                self.actor.agent,
                self.now,
            );
            change.void_spawn();
            change.run.breaches += 1;
            change.run.ended = Some(RunEnd::Breached);
            change.event(EventVerb::StepBreached, None);
            return Ok(());
        }
        step_position(&self.path, &change.run, name)?;
        if step.kind == StepKind::Work {
            let report = report
                .filter(|report| !report.trim().is_empty())
                .ok_or(GateError::ReportRequired)?;
            if let Some(head) = head.filter(|_| stale) {
                self.set_head(change, head, false)?;
                step_position(&self.path, &change.run, name)?;
            }
            if let Some(holder) = facts.task.claim().map(|claim| &claim.agent).or_else(|| {
                change
                    .revive
                    .as_ref()
                    .and_then(|_| facts.task.last_claim())
                    .map(|claim| &claim.agent)
            }) {
                change.run.add_author(holder)?;
            }
            change.run.report = Some(report.to_owned());
        } else if stale {
            return Err(GateError::StaleHead);
        }
        self.accept(change, index, evidence.clone())?;
        self.auto_pass(change)
    }

    fn record(run: &mut Run, step: &StepDefinition, fields: Evidence, by: &AgentId, at: Timestamp) {
        let round = run.rounds.get(&step.name).copied().unwrap_or(1);
        run.evidence.insert(
            step.name.clone(),
            StepEvidence {
                fields,
                by: by.clone(),
                at,
                round,
            },
        );
    }

    fn accept(
        &self,
        change: &mut StepChange,
        index: usize,
        evidence: Evidence,
    ) -> Result<(), GateError> {
        earlier_gates(self.definition, &self.path, &change.run, index)?;
        Self::record(
            &mut change.run,
            self.path[index],
            evidence,
            self.actor.agent,
            self.now,
        );
        change.advance(self, index)?;
        change.event(EventVerb::StepPassed, None);
        if self.path[index].kind == StepKind::Work
            && let Some(event) = change.events.last_mut()
        {
            event.gave_report = true;
        }
        Ok(())
    }

    fn auto_pass(&self, change: &mut StepChange) -> Result<(), GateError> {
        if self
            .decisions
            .iter()
            .any(|decision| decision.answer.is_none())
        {
            return Ok(());
        }
        while change.run.ended.is_none() {
            let index = position(&self.path, &change.run.step)?;
            if self.path[index].kind != StepKind::Decision {
                break;
            }
            self.accept(change, index, Evidence::new())?;
        }
        Ok(())
    }

    fn fail(&self, change: &mut StepChange, index: usize, reason: &str) -> Result<(), GateError> {
        let step = self.path[index];
        let target = step
            .on_fail
            .as_deref()
            .ok_or_else(|| GateError::NoFailure(step.name.clone()))?;
        if reason.trim().is_empty() {
            return Err(GateError::ReasonRequired);
        }
        change.reset(self, position(&self.path, target)?)?;
        change.event(EventVerb::StepFailed, Some(reason));
        self.auto_pass(change)
    }

    /// A lost claim is said before where the run is, as a pass of a `work` step says it (exit
    /// 4). A caller refused for anything else is told the wrong step first.
    fn lost_work_claim(&self, facts: &StepFacts<'_>, name: &str) -> Result<(), GateError> {
        let work = self
            .path
            .iter()
            .find(|step| step.name == name && step.kind == StepKind::Work);
        match work.map(|step| self.authorize(facts, step, false, None)) {
            Some(Err(lost @ GateError::LeaseLost(_))) => Err(lost),
            _ => Ok(()),
        }
    }

    fn other_action(
        &self,
        change: &mut StepChange,
        facts: &StepFacts<'_>,
        action: StepAction<'_>,
    ) -> Result<(), GateError> {
        if matches!(self.actor.credential, Credential::Force) {
            return Err(GateError::Force);
        }
        match action {
            StepAction::Fail { step, head, reason } => {
                self.lost_work_claim(facts, step)?;
                let index = step_position(&self.path, &change.run, step)?;
                change.revive = self.authorize(facts, self.path[index], false, None)?;
                if head.is_some() && head != change.run.head.as_deref() {
                    return Err(GateError::StaleHead);
                }
                if self.path[index].kind == StepKind::Work {
                    // A claim the failure revives may be from before the run started.
                    change.run.add_author(self.actor.agent)?;
                }
                self.fail(change, index, reason)
            }
            StepAction::Retry(step) => {
                let index = step_position(&self.path, &change.run, step)?;
                change.reset(self, index)?;
                change.event(EventVerb::StepReset, None);
                self.auto_pass(change)
            }
            StepAction::DecisionsAnswered | StepAction::SendBack(_) => {
                let index = position(&self.path, &change.run.step)?;
                if self.path[index].kind != StepKind::Decision {
                    let decision = self
                        .path
                        .iter()
                        .find(|step| step.kind == StepKind::Decision);
                    return Err(decision.map_or(GateError::Reporter, |step| {
                        GateError::WrongStep {
                            current: change.run.step.clone(),
                            requested: step.name.clone(),
                        }
                    }));
                }
                if let StepAction::SendBack(reason) = action {
                    return self.fail(change, index, reason);
                }
                if self
                    .decisions
                    .iter()
                    .any(|decision| decision.answer.is_none())
                {
                    return Err(GateError::OpenDecisions);
                }
                self.auto_pass(change)
            }
            StepAction::Detach(reason) => {
                if reason.trim().is_empty() {
                    return Err(GateError::ReasonRequired);
                }
                change.void_spawn();
                change.run.ended = Some(RunEnd::Detached);
                change.event(EventVerb::ProcedureDetached, Some(reason));
                Ok(())
            }
            StepAction::Pass { .. } | StepAction::Head(_) => unreachable!("handled by decide_step"),
        }
    }
}
