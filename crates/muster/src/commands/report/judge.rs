//! What a pull request's checks say, as a pure function of what was read (docs/ci-events.md,
//! "Reading GitHub" and "What it reports, and when").
//!
//! It knows neither `gh` nor its answers: [`counting`] picks the workflow runs that count, and
//! [`judge`] puts each required check in one [`State`] and the whole in one [`Verdict`]. No text
//! that GitHub sent gets into a reason: the checks are named as the definition names them, and
//! what became of one is a value of a closed set.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use jiff::Timestamp;

/// How a job or a workflow run ended, as GitHub spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Conclusion {
    Success,
    Failure,
    TimedOut,
    StartupFailure,
    Cancelled,
    Skipped,
    Neutral,
    Stale,
    /// The workflow run waits for somebody's approval.
    ActionRequired,
    /// One this reporter doesn't know.
    Other,
}

impl Conclusion {
    /// Every one, for the tests that go through them.
    #[cfg(test)]
    pub(super) const ALL: [Self; 10] = [
        Self::Success,
        Self::Failure,
        Self::TimedOut,
        Self::StartupFailure,
        Self::Cancelled,
        Self::Skipped,
        Self::Neutral,
        Self::Stale,
        Self::ActionRequired,
        Self::Other,
    ];

    pub(super) fn read(text: &str) -> Self {
        match text {
            "success" => Self::Success,
            "failure" => Self::Failure,
            "timed_out" => Self::TimedOut,
            "startup_failure" => Self::StartupFailure,
            "cancelled" => Self::Cancelled,
            "skipped" => Self::Skipped,
            "neutral" => Self::Neutral,
            "stale" => Self::Stale,
            "action_required" => Self::ActionRequired,
            _ => Self::Other,
        }
    }

    /// Whether a workflow run that ended so failed.
    const fn failed(self) -> bool {
        matches!(self, Self::Failure | Self::TimedOut | Self::StartupFailure)
    }
}

/// A workflow run on a head, as GitHub lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WorkflowRun {
    pub(super) id: u64,
    /// Its workflow's id.
    pub(super) workflow: u64,
    /// Which attempt this is: a re-run is another attempt of the same run.
    pub(super) attempt: u32,
    /// How it ended; `None` while it is queued or running.
    pub(super) conclusion: Option<Conclusion>,
    pub(super) created_at: Timestamp,
    /// When GitHub last changed it: for a completed one, when it completed.
    pub(super) updated_at: Timestamp,
    /// The repository its head came from, `owner/name`.
    pub(super) repository: Option<String>,
    /// Its head's branch.
    pub(super) branch: Option<String>,
}

/// A job of a workflow run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Job {
    pub(super) name: String,
    pub(super) attempt: u32,
    /// How it ended; `None` while it hasn't.
    pub(super) conclusion: Option<Conclusion>,
}

/// A workflow run that counts, with its jobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Attempted {
    pub(super) run: WorkflowRun,
    /// The jobs of its newest attempt. Not read while the workflow run hasn't completed.
    pub(super) jobs: Vec<Job>,
    /// The jobs of all its attempts, read only if a required check isn't among [`Self::jobs`].
    pub(super) all: Vec<Job>,
}

/// What is judged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Snapshot {
    /// Whether the pull request is a draft.
    pub(super) draft: bool,
    /// The workflow runs that count ([`counting`]).
    pub(super) runs: Vec<Attempted>,
}

/// The workflow runs of `listed` that count: their head is in `repository` and on `branch`, they
/// don't wait for approval, and each is the newest of its workflow. In the order of their ids.
pub(super) fn counting(
    listed: Vec<WorkflowRun>,
    repository: &str,
    branch: &str,
) -> Vec<WorkflowRun> {
    let mut newest: BTreeMap<u64, WorkflowRun> = BTreeMap::new();
    for run in listed {
        let ours = run
            .repository
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case(repository))
            && run.branch.as_deref() == Some(branch);
        if !ours || run.conclusion == Some(Conclusion::ActionRequired) {
            continue;
        }
        let newer = newest
            .get(&run.workflow)
            .is_none_or(|had| (had.created_at, had.id) < (run.created_at, run.id));
        if newer {
            newest.insert(run.workflow, run);
        }
    }
    let mut runs: Vec<_> = newest.into_values().collect();
    runs.sort_by_key(|run| run.id);
    runs
}

/// Whether two readings of the workflow runs that count show the same runs, attempts and results.
pub(super) fn unchanged(before: &[WorkflowRun], after: &[WorkflowRun]) -> bool {
    let of = |run: &WorkflowRun| (run.id, run.attempt, run.conclusion);
    before.iter().map(of).eq(after.iter().map(of))
}

/// Why a check is red.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Red {
    Failed,
    TimedOut,
    /// Cancelled in a workflow run that failed.
    Cancelled,
    /// Skipped in a workflow run that failed: a job it needs failed.
    Skipped,
    /// Ended in another way than success, in a workflow run that failed.
    Other,
    /// It isn't among the jobs of this attempt, which failed. It may have passed in an earlier one.
    NoResult(u32),
    /// Every workflow run has completed, one of them failed, and none has the check.
    Never,
}

/// Why a check stopped without a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Halt {
    /// Its workflow run was cancelled, whatever the job says.
    RunCancelled,
    Cancelled,
    Skipped,
    /// It isn't among the jobs of this attempt, which neither passed nor failed.
    NoResult(u32),
    /// Every workflow run has completed, none has the check, and one was cancelled, maybe before
    /// it made the check's job.
    Never,
    /// Neutral, stale, or one that this reporter doesn't know.
    Other,
}

/// What a pending check waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Wait {
    /// Its workflow run or its job is still going.
    Unfinished,
    /// No workflow run that counts has it, and one of them isn't finished, or there is none.
    Unseen,
    /// The same, and all of them have completed: nothing more is coming by itself.
    NeverReported,
}

/// The state of one required check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    Green,
    Pending(Wait),
    /// With when its workflow run completed.
    Stopped(Halt, Timestamp),
    Red(Red),
}

impl State {
    /// The worse counts where two workflows have the check: red, stopped, pending, green.
    const fn rank(self) -> u8 {
        match self {
            Self::Green => 0,
            Self::Pending(_) => 1,
            Self::Stopped(..) => 2,
            Self::Red(_) => 3,
        }
    }

    /// Its name, as `--json` gives it.
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Green => "green",
            Self::Pending(_) => "pending",
            Self::Stopped(..) => "stopped",
            Self::Red(_) => "red",
        }
    }

    /// What became of the check or the checks, after their names.
    pub(super) fn says(self, draft: bool, many: bool) -> String {
        let (was, has) = if many {
            ("were", "have")
        } else {
            ("was", "has")
        };
        match self {
            Self::Green => "passed".to_owned(),
            Self::Pending(Wait::Unfinished) => format!("{has}n't finished"),
            Self::Pending(Wait::Unseen) => format!("{has}n't reported"),
            Self::Pending(Wait::NeverReported) => {
                format!("{has} never reported, and every workflow run has completed")
            }
            Self::Stopped(Halt::RunCancelled, _) => format!(
                "{was} in a workflow run that was cancelled or timed out, and nothing has run since"
            ),
            Self::Stopped(Halt::Cancelled, _) => {
                format!("{was} cancelled or timed out, and nothing has run since")
            }
            Self::Stopped(Halt::Skipped, _) if draft => {
                format!("{was} skipped: the pull request is a draft")
            }
            Self::Stopped(Halt::Skipped, _) => {
                format!("{was} skipped, and nothing has run since")
            }
            Self::Stopped(Halt::NoResult(attempt), _) => {
                format!("{has} no result in attempt {attempt}, and nothing has run since")
            }
            Self::Stopped(Halt::Never, _) => format!(
                "{has} never reported, a workflow run was cancelled or timed out, and nothing has \
                 run since"
            ),
            Self::Stopped(Halt::Other, _) => {
                "ended with neither a pass nor a failure, and nothing has run since".to_owned()
            }
            Self::Red(Red::Failed) => "failed".to_owned(),
            Self::Red(Red::TimedOut) => "timed out".to_owned(),
            Self::Red(Red::Cancelled) => format!("{was} cancelled in a workflow run that failed"),
            Self::Red(Red::Skipped) => format!("{was} skipped in a workflow run that failed"),
            Self::Red(Red::Other) => "didn't pass, in a workflow run that failed".to_owned(),
            Self::Red(Red::NoResult(attempt)) => {
                format!("{has} no result in attempt {attempt}, which failed")
            }
            Self::Red(Red::Never) => format!("{has} never reported, and a workflow run failed"),
        }
    }
}

/// What the required checks come to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Every one is green, and every workflow run that counts has finished.
    Pass,
    /// Every one is green, and a workflow run that counts hasn't finished. It may still bring a
    /// check of the same name, and the worse of the two counts.
    Unfinished,
    /// One or more are red.
    Fail,
    /// None is red, and one has been stopped since then.
    Stopped(Timestamp),
    /// Anything else.
    Pending,
}

/// The state of each check of `checks`, in their order.
pub(super) fn states<'c>(checks: &'c [String], snapshot: &Snapshot) -> Vec<(&'c str, State)> {
    checks
        .iter()
        .map(|name| (name.as_str(), state(name, &snapshot.runs)))
        .collect()
}

/// What `states` come to, which `runs` gave. None at all is nothing to pass on.
pub(super) fn verdict(states: &[(&str, State)], runs: &[Attempted]) -> Verdict {
    let stopped = states
        .iter()
        .filter_map(|(_, state)| match state {
            State::Stopped(_, at) => Some(*at),
            _ => None,
        })
        .min();
    if states.iter().any(|(_, s)| matches!(s, State::Red(_))) {
        Verdict::Fail
    } else if let Some(at) = stopped {
        Verdict::Stopped(at)
    } else if states.is_empty() || states.iter().any(|(_, s)| *s != State::Green) {
        Verdict::Pending
    } else if runs.iter().all(settled) {
        Verdict::Pass
    } else {
        Verdict::Unfinished
    }
}

/// Why a round failed on `head`: `<sha>: check-macos failed; check, deny and links passed`.
pub(super) fn reason(head: &str, states: &[(&str, State)], draft: bool) -> String {
    let mut ranked: Vec<_> = states.iter().collect();
    // Stable, so checks of one state stay in the definition's order.
    ranked.sort_by_key(|(_, state)| Reverse(state.rank()));
    let mut groups: Vec<(State, Vec<&str>)> = Vec::new();
    for (name, state) in ranked {
        let same = |had: &State| had.says(draft, false) == state.says(draft, false);
        match groups.iter_mut().find(|(had, _)| same(had)) {
            Some((_, names)) => names.push(name),
            None => groups.push((*state, vec![name])),
        }
    }
    let parts: Vec<String> = groups
        .iter()
        .map(|(state, names)| format!("{} {}", listed(names), state.says(draft, names.len() > 1)))
        .collect();
    format!("{head}: {}", parts.join("; "))
}

/// `a`, `a and b`, `a, b and c`.
fn listed(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// The state of the check `name`: the worst of those the workflow runs give it.
fn state(name: &str, runs: &[Attempted]) -> State {
    let worst = runs
        .iter()
        .filter_map(|run| in_run(name, run))
        .max_by_key(|state| state.rank());
    if let Some(state) = worst {
        return state;
    }
    // None has it. One that isn't finished may still bring it.
    if runs.is_empty() || !runs.iter().all(settled) {
        return State::Pending(Wait::Unseen);
    }
    if runs
        .iter()
        .any(|r| r.run.conclusion.is_some_and(Conclusion::failed))
    {
        return State::Red(Red::Never);
    }
    // One that was cancelled may have been going to: nothing brings it now but another run.
    runs.iter()
        .filter(|r| r.run.conclusion == Some(Conclusion::Cancelled))
        .map(|r| r.run.updated_at)
        .max()
        .map_or(State::Pending(Wait::NeverReported), |at| {
            State::Stopped(Halt::Never, at)
        })
}

/// Whether the workflow run has completed and its jobs are those of the attempt that did. A
/// re-run may start between the two reads: the jobs are then of a later attempt, or have no
/// conclusion yet.
fn settled(run: &Attempted) -> bool {
    run.run.conclusion.is_some()
        && run
            .jobs
            .iter()
            .all(|job| job.attempt <= run.run.attempt && job.conclusion.is_some())
}

/// The state the workflow run gives the check, or `None` if it has no job of that name.
fn in_run(name: &str, run: &Attempted) -> Option<State> {
    let named = |job: &&Job| job.name == name;
    let moved_on = run.jobs.iter().any(|job| job.attempt > run.run.attempt);
    let ended = run.run.conclusion.filter(|_| !moved_on);
    let Some(ended) = ended else {
        return run
            .jobs
            .iter()
            .find(named)
            .map(|_| State::Pending(Wait::Unfinished));
    };
    let latest = run
        .jobs
        .iter()
        .filter(named)
        .map(|job| in_attempt(job.conclusion, ended, run.run.updated_at))
        .max_by_key(|state| state.rank());
    if latest.is_some() {
        return latest;
    }
    // The newest attempt hasn't got it: what an earlier one said of it counts only if the newest
    // ended well, and otherwise it may not even have been meant to run.
    let earlier = run
        .all
        .iter()
        .filter(named)
        .filter(|job| job.attempt < run.run.attempt)
        .max_by_key(|job| job.attempt)?;
    let (attempt, at) = (run.run.attempt, run.run.updated_at);
    Some(match ended {
        Conclusion::Success => in_attempt(earlier.conclusion, ended, at),
        Conclusion::Cancelled => State::Stopped(Halt::RunCancelled, at),
        _ if ended.failed() => State::Red(Red::NoResult(attempt)),
        _ => State::Stopped(Halt::NoResult(attempt), at),
    })
}

/// The state of a job that ended as `job` in a workflow run that ended as `ended` at `at`.
const fn in_attempt(job: Option<Conclusion>, ended: Conclusion, at: Timestamp) -> State {
    let Some(job) = job else {
        return State::Pending(Wait::Unfinished);
    };
    match (ended, job) {
        (Conclusion::Cancelled, _) => State::Stopped(Halt::RunCancelled, at),
        (_, Conclusion::Success) => State::Green,
        (_, Conclusion::Failure) => State::Red(Red::Failed),
        (_, Conclusion::TimedOut) => State::Red(Red::TimedOut),
        (_, Conclusion::Cancelled) if ended.failed() => State::Red(Red::Cancelled),
        (_, Conclusion::Skipped) if ended.failed() => State::Red(Red::Skipped),
        (_, _) if ended.failed() => State::Red(Red::Other),
        (_, Conclusion::Cancelled) => State::Stopped(Halt::Cancelled, at),
        (_, Conclusion::Skipped) => State::Stopped(Halt::Skipped, at),
        (_, _) => State::Stopped(Halt::Other, at),
    }
}

#[cfg(test)]
mod tests;
