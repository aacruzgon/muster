//! `muster decision raise|answer`: questions on any task, with or without a run
//! (docs/procedures.md, "Decisions").
//!
//! `musterd` decides who may answer: the addressee, or a person, which is an agent named
//! `human` that names no launcher. The CLI adds one guard of its own: it refuses to answer a
//! decision addressed to `person` while `MUSTER_TASK` or `MUSTER_TOKEN` is set, as they are
//! for every worker `rex-agent` or `muster run` starts (docs/procedures.md, "Security"). That
//! takes a read of the task first; the refusal sends nothing.

use muster_api::{AnswerDecisionBody, DecisionView, RaiseDecisionBody};
use muster_core::{DecisionAddressee, ExitCode};

use super::Context;
use super::shared::evidence;
use super::shared::{self, Host, format};
use crate::cli::{DecisionAnswerArgs, DecisionCommand, DecisionRaiseArgs};
use crate::error::CliError;

/// The guard's refusal.
#[derive(Debug, thiserror::Error)]
#[error(
    "decision {n} of {id} is the person's to answer, and this environment is a worker's \
     (MUSTER_TASK or MUSTER_TOKEN is set): a person answers it from their own shell"
)]
struct PersonsDecision {
    id: String,
    n: u32,
}

/// Runs the command.
///
/// # Errors
/// Exit 1 for a question or an answer the server refuses, and for the guard above; exit 2 for
/// an unknown task or decision; what the request fails with.
pub fn run(ctx: &Context, command: &DecisionCommand) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, command, host))
}

pub(super) fn execute(
    ctx: &Context,
    command: &DecisionCommand,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    let (verb, id, decision) = match command {
        DecisionCommand::Raise(a) => ("raised", &a.id, raise(ctx, a, host)?),
        DecisionCommand::Answer(a) => ("answered", &a.id, answer(ctx, a, host)?),
    };
    host.emit(ctx.output, &decision, |out| {
        format::decision(out, verb, id, &decision)
    })
}

fn raise(
    ctx: &Context,
    args: &DecisionRaiseArgs,
    host: &mut Host<'_>,
) -> Result<DecisionView, CliError> {
    let body = RaiseDecisionBody {
        question: host.text(Some(&args.question))?.unwrap_or_default(),
        to: args.to.clone().unwrap_or_default(),
        options: args.option.clone(),
    };
    shared::post(ctx, &shared::task_path(&args.id, "/decisions"), &body)
}

fn answer(
    ctx: &Context,
    args: &DecisionAnswerArgs,
    host: &mut Host<'_>,
) -> Result<DecisionView, CliError> {
    let n = args.n.get();
    if ctx.env_claim().is_set() {
        let task = evidence::task(ctx, &args.id)?;
        let persons = task
            .decisions
            .iter()
            .any(|d| d.n == n && d.to == DecisionAddressee::Person);
        if persons {
            return Err(CliError::command(
                ExitCode::BadInput,
                PersonsDecision {
                    id: args.id.to_string(),
                    n,
                },
            ));
        }
    }
    let body = AnswerDecisionBody {
        answer: host.text(Some(&args.answer))?.unwrap_or_default(),
        send_back: args.send_back,
    };
    shared::post(
        ctx,
        &shared::task_path(&args.id, &format!("/decisions/{n}")),
        &body,
    )
}
