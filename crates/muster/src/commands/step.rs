//! `muster step pass|fail|head|retry`: a report on the run a task follows
//! (docs/procedures.md, "Gates"). Each is one `reportStep` request; `musterd` judges it by
//! `muster_core::decide_step`, and a gate that doesn't hold is exit 1 with the reason, a stale
//! claim token exit 4.
//!
//! The command reads the task and the definition its run pins first, to type the evidence
//! ([`evidence`]) and, for a new head, to name the definition's head field.
//!
//! **The claim token.** `--token`, `--token-fd` or `--token-socket` is sent as given.
//! Without them, `MUSTER_TOKEN` is sent when `MUSTER_TASK` names this task, as for `close`,
//! or names a task that serves this one: an auditor's claim is on the task the run's `task`
//! step created, and its verdict, or the head it pushed, is reported on the task the run
//! belongs to. A void round's task still serves it, so an auditor whose round was voided
//! under it still reports its push as its author. `--force` sends no token.

use muster_api::{Growing, ReportOutcome, ReportStepBody, TaskView};
use muster_core::{ClaimToken, Evidence, EvidenceValue, RunEnd, TaskId};

use super::Context;
use super::shared::evidence::{self, segment};
use super::shared::{self, CommandError, Host, format};
use crate::cli::{EvidenceArg, StepCommand, StepTokenArgs};
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// What the reads or the report fail with: exit 1 for a gate that doesn't hold, exit 2 for an
/// unknown task, exit 4 for a claim token that is no longer the claim's.
pub fn run(ctx: &Context, command: &StepCommand) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, command, host))
}

pub(super) fn execute(
    ctx: &Context,
    command: &StepCommand,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    let (verb, task) = match command {
        StepCommand::Pass(a) => {
            let token = token(ctx, &a.id, &a.token, a.force)?;
            let report = host.text(a.report.as_deref())?;
            let task = pass(ctx, &a.id, &a.step, &a.evidence, report, token, a.force)?;
            // A pass out of order is accepted and ends the run (docs/procedures.md, "Gates").
            let breached = task
                .procedure
                .as_ref()
                .is_some_and(|run| matches!(run.ended, Some(Growing::Known(RunEnd::Breached))));
            (
                if breached {
                    "breached the run of"
                } else {
                    "passed"
                },
                task,
            )
        }
        StepCommand::Fail(a) => {
            let current = evidence::task(ctx, &a.id)?;
            let typed = typed_for(ctx, &current, &a.step, &a.evidence)?;
            let body = ReportStepBody {
                outcome: ReportOutcome::Fail,
                evidence: typed,
                report: None,
                reason: host.text(Some(&a.reason))?,
                token: token(ctx, &a.id, &a.token, false)?,
                force: false,
            };
            ("failed", report(ctx, &a.id, &a.step, &body)?)
        }
        StepCommand::Head(a) => {
            let current = evidence::task(ctx, &a.id)?;
            let field = evidence::pinned(ctx, &current)?
                .and_then(|d| d.definition.head)
                .unwrap_or_else(|| "head".to_owned());
            // The path's step isn't read for a head (docs/procedures.md, "What step 2
            // settled"); the run's own is the one that names something real.
            let step = current
                .procedure
                .as_ref()
                .map_or_else(|| field.clone(), |run| run.step.clone());
            let body = ReportStepBody {
                outcome: ReportOutcome::Head,
                evidence: Evidence::from([(field, EvidenceValue::Text(a.head.clone()))]),
                report: None,
                reason: None,
                token: token(ctx, &a.id, &a.token, a.force)?,
                force: a.force,
            };
            ("reported the head of", report(ctx, &a.id, &step, &body)?)
        }
        StepCommand::Retry(a) => {
            let body = ReportStepBody {
                outcome: ReportOutcome::Retry,
                evidence: Evidence::new(),
                report: None,
                reason: None,
                token: None,
                force: false,
            };
            ("retried", report(ctx, &a.id, &a.step, &body)?)
        }
    };
    host.emit(ctx.output, &task, |out| format::stepped(out, verb, &task))
}

/// A pass of `step`, with `given` typed by the definition the run pins. `muster run` passes a
/// `work` step with it.
///
/// # Errors
/// What the reads or the report fail with.
pub(crate) fn pass(
    ctx: &Context,
    id: &TaskId,
    step: &str,
    given: &[EvidenceArg],
    report_text: Option<String>,
    token: Option<ClaimToken>,
    force: bool,
) -> Result<TaskView, CliError> {
    let current = evidence::task(ctx, id)?;
    let body = ReportStepBody {
        outcome: ReportOutcome::Pass,
        evidence: typed_for(ctx, &current, step, given)?,
        report: report_text,
        reason: None,
        token,
        force,
    };
    report(ctx, id, step, &body)
}

/// `given` typed by the rules of `step` in the definition `task`'s run pins; as text when the
/// task has no run, which the server then refuses.
fn typed_for(
    ctx: &Context,
    task: &TaskView,
    step: &str,
    given: &[EvidenceArg],
) -> Result<Evidence, CliError> {
    let rules = evidence::pinned(ctx, task)?
        .map(|d| evidence::step_rules(&d, step))
        .unwrap_or_default();
    evidence::typed(&rules, given)
}

fn report(
    ctx: &Context,
    id: &TaskId,
    step: &str,
    body: &ReportStepBody,
) -> Result<TaskView, CliError> {
    let path = shared::task_path(id, &format!("/procedure/steps/{}", segment(step)));
    shared::post(ctx, &path, body)
}

/// The claim token to send: the flags', or `MUSTER_TOKEN` for this task or for a task that
/// serves it; none under `--force`.
///
/// # Errors
/// A `MUSTER_TOKEN` that is to be sent but is empty or malformed (exit 1), or what reading
/// `MUSTER_TASK`'s task fails with.
fn token(
    ctx: &Context,
    id: &TaskId,
    flags: &StepTokenArgs,
    force: bool,
) -> Result<Option<ClaimToken>, CliError> {
    if force {
        return Ok(None);
    }
    if let Some(token) = &flags.token {
        return Ok(Some(token.clone()));
    }
    let env = ctx.env_claim();
    if let Some(token) = env.token_for(id).map_err(CommandError::EnvToken)? {
        return Ok(Some(token));
    }
    let Some(own) = env.task().filter(|own| *own != id) else {
        return Ok(None);
    };
    // Only a token to send is a reason to read the other task.
    let Some(token) = env.token_for(own).map_err(CommandError::EnvToken)? else {
        return Ok(None);
    };
    let serves = evidence::task(ctx, own)?
        .serves
        .is_some_and(|serves| serves.task == *id);
    Ok(serves.then_some(token))
}
