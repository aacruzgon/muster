//! Judging: the recorded cases, those made by hand, and every pair of a workflow run's and a
//! job's conclusion.

use super::*;
use crate::commands::report::tests::recorded;

const HEAD: &str = "1111111111111111111111111111111111111111";

fn at(minute: i64) -> Timestamp {
    "2026-12-29T12:00:00Z".parse::<Timestamp>().unwrap() + jiff::SignedDuration::from_mins(minute)
}

fn names(checks: &[&str]) -> Vec<String> {
    checks.iter().map(|c| (*c).to_owned()).collect()
}

/// This repository's required checks.
fn required() -> Vec<String> {
    names(&["check", "check-macos", "deny", "links", "openapi"])
}

fn run(id: u64, workflow: u64, conclusion: Option<Conclusion>) -> WorkflowRun {
    WorkflowRun {
        id,
        workflow,
        attempt: 1,
        conclusion,
        created_at: at(0),
        updated_at: at(20),
        repository: Some("someone/project".to_owned()),
        branch: Some("topic".to_owned()),
    }
}

fn job(name: &str, attempt: u32, conclusion: Option<Conclusion>) -> Job {
    Job {
        name: name.to_owned(),
        attempt,
        conclusion,
    }
}

/// A workflow run, with its jobs of attempt 1.
fn with(ended: Option<Conclusion>, jobs: &[(&str, Option<Conclusion>)]) -> Attempted {
    Attempted {
        run: run(1, 1, ended),
        jobs: jobs.iter().map(|(n, c)| job(n, 1, *c)).collect(),
        all: Vec::new(),
    }
}

fn snapshot(runs: Vec<Attempted>) -> Snapshot {
    Snapshot { draft: false, runs }
}

/// The state of `check` with these workflow runs.
fn one(runs: Vec<Attempted>) -> State {
    states(&names(&["check"]), &snapshot(runs))[0].1
}

/// The verdict, and the reason a failure would have.
fn judged(checks: &[String], snapshot: &Snapshot) -> (Verdict, String) {
    let states = states(checks, snapshot);
    (
        verdict(&states, &snapshot.runs),
        reason(HEAD, &states, snapshot.draft),
    )
}

#[test]
fn the_recorded_green_run_passes() {
    let (got, why) = judged(&required(), &recorded("green"));
    assert_eq!(got, Verdict::Pass);
    assert_eq!(
        why,
        format!("{HEAD}: check, check-macos, deny, links and openapi passed")
    );
}

#[test]
fn the_recorded_failure_names_the_checks_that_failed_and_those_that_passed() {
    let (got, why) = judged(&required(), &recorded("failed"));
    assert_eq!(got, Verdict::Fail);
    assert_eq!(
        why,
        format!("{HEAD}: check and check-macos failed; deny, links and openapi passed")
    );
}

/// The cancelled macOS run left `check-macos` as a failure, and a draft's skipped run stands
/// beside it.
#[test]
fn a_recorded_cancelled_run_is_stopped_whatever_its_job_says() {
    let snapshot = recorded("cancelled-beside-a-drafts-skipped");
    let checks = required();
    let states = states(&checks, &snapshot);
    let ended = "2026-12-29T21:51:17Z".parse().unwrap();
    assert_eq!(states[1].1, State::Stopped(Halt::RunCancelled, ended));
    assert_eq!(verdict(&states, &snapshot.runs), Verdict::Stopped(ended));
    assert_eq!(
        reason(HEAD, &states, false),
        format!(
            "{HEAD}: check-macos was in a workflow run that was cancelled or timed out, and \
             nothing has run since; check, deny, links and openapi passed"
        )
    );
}

#[test]
fn a_recorded_queued_run_without_its_check_yet_is_pending() {
    let snapshot = recorded("macos-queued");
    let checks = required();
    let states = states(&checks, &snapshot);
    assert_eq!(states[1].1, State::Pending(Wait::Unseen));
    assert_eq!(verdict(&states, &snapshot.runs), Verdict::Pending);
}

#[test]
fn the_recorded_rerun_is_red_then_pending_then_stopped() {
    assert_eq!(
        judged(&required(), &recorded("rerun/0-before")).0,
        Verdict::Fail
    );
    // `check-macos` failed in attempt 1 and isn't among attempt 2's jobs yet.
    for going in ["rerun/1-queued", "rerun/2-in_progress"] {
        let got = judged(&required(), &recorded(going)).0;
        assert_eq!(got, Verdict::Pending, "{going}");
    }
    let ended = "2026-12-29T23:51:36Z".parse().unwrap();
    assert_eq!(
        judged(&required(), &recorded("rerun/3-completed")).0,
        Verdict::Stopped(ended)
    );
}

#[test]
fn a_rerun_is_judged_by_its_newest_attempt() {
    let passes = recorded("handmade-rerun-passes");
    assert_eq!(judged(&required(), &passes).0, Verdict::Pass);
    let (got, why) = judged(&required(), &recorded("handmade-rerun-fails-again"));
    assert_eq!(got, Verdict::Fail);
    assert!(why.contains("check-macos failed;"), "{why}");
}

/// A partial re-run that lacks the check: what it said before counts only if the new attempt
/// passed. If it failed, the reason mustn't say that the check did.
#[test]
fn a_rerun_without_the_check_never_says_that_the_check_failed() {
    let passes = recorded("handmade-rerun-passes-without-the-check");
    assert_eq!(judged(&required(), &passes).0, Verdict::Pass);
    let fails = recorded("handmade-rerun-fails-without-the-check");
    let (got, why) = judged(&required(), &fails);
    assert_eq!(got, Verdict::Fail);
    assert_eq!(
        why,
        format!(
            "{HEAD}: check-macos has no result in attempt 2, which failed; check, deny, links \
             and openapi passed"
        )
    );
}

/// What the check was in the attempt before counts then, and not what it was before that.
#[test]
fn a_check_that_a_passed_rerun_lacks_is_what_the_attempt_before_made_of_it() {
    use Conclusion as C;
    let third = |first, second| {
        let mut read = with(Some(C::Success), &[]);
        read.run.attempt = 3;
        read.jobs = vec![job("lint", 3, Some(C::Success))];
        read.all = vec![
            job("check", 1, Some(first)),
            job("lint", 3, Some(C::Success)),
            job("check", 2, Some(second)),
        ];
        one(vec![read])
    };
    assert_eq!(third(C::Success, C::Failure), State::Red(Red::Failed));
    assert_eq!(third(C::Failure, C::Success), State::Green);
}

/// Every way a workflow run and a job can end, against the table in docs/ci-events.md.
#[test]
fn every_pair_of_conclusions_has_its_state_and_none_is_pending() {
    use Conclusion as C;
    for ended in C::ALL {
        for of_job in C::ALL {
            let state = one(vec![with(Some(ended), &[("check", Some(of_job))])]);
            let run_failed = matches!(ended, C::Failure | C::TimedOut | C::StartupFailure);
            let expected = if ended == C::Cancelled {
                "stopped"
            } else if of_job == C::Success {
                "green"
            } else if run_failed || matches!(of_job, C::Failure | C::TimedOut) {
                "red"
            } else {
                "stopped"
            };
            assert_eq!(state.name(), expected, "{ended:?} {of_job:?}");
        }
    }
}

#[test]
fn a_reason_says_how_a_check_ended() {
    use Conclusion as C;
    let says = |ended, of_job, draft| {
        let snapshot = Snapshot {
            draft,
            runs: vec![with(Some(ended), &[("check", Some(of_job))])],
        };
        let (_, why) = judged(&names(&["check"]), &snapshot);
        why.strip_prefix(&format!("{HEAD}: check "))
            .unwrap()
            .to_owned()
    };
    assert_eq!(says(C::Failure, C::TimedOut, false), "timed out");
    assert_eq!(
        says(C::Failure, C::Cancelled, false),
        "was cancelled in a workflow run that failed"
    );
    assert_eq!(
        says(C::Failure, C::Skipped, false),
        "was skipped in a workflow run that failed"
    );
    assert_eq!(
        says(C::Success, C::Cancelled, false),
        "was cancelled or timed out, and nothing has run since"
    );
    assert_eq!(
        says(C::Skipped, C::Skipped, true),
        "was skipped: the pull request is a draft"
    );
    assert_eq!(
        says(C::Success, C::Skipped, false),
        "was skipped, and nothing has run since"
    );
}

#[test]
fn a_run_that_is_going_or_has_a_job_without_a_conclusion_is_pending() {
    let green = Some(Conclusion::Success);
    let going = with(None, &[("check", green)]);
    assert_eq!(one(vec![going]), State::Pending(Wait::Unfinished));
    let job_going = with(Some(Conclusion::Failure), &[("check", None)]);
    assert_eq!(one(vec![job_going]), State::Pending(Wait::Unfinished));
}

/// The re-run started between the two reads: the workflow run says that attempt 1 failed, and
/// the jobs are attempt 2's.
#[test]
fn jobs_of_a_later_attempt_than_the_run_are_pending() {
    let mut read = with(Some(Conclusion::Failure), &[]);
    read.jobs = vec![job("check", 2, Some(Conclusion::Failure))];
    assert_eq!(one(vec![read]), State::Pending(Wait::Unfinished));
    // Nor is a check red because it isn't among them yet.
    let mut read = with(Some(Conclusion::Failure), &[]);
    read.jobs = vec![job("scope", 2, Some(Conclusion::Success))];
    assert_eq!(one(vec![read]), State::Pending(Wait::Unseen));
}

#[test]
fn a_check_that_never_reports_is_red_only_if_a_run_failed_and_all_have_ended() {
    use Conclusion as C;
    // A workflow file that is broken has no jobs.
    let broken = || with(Some(C::StartupFailure), &[]);
    assert_eq!(one(vec![broken()]), State::Red(Red::Never));
    let going = Attempted {
        run: run(2, 2, None),
        jobs: Vec::new(),
        all: Vec::new(),
    };
    assert_eq!(one(vec![broken(), going]), State::Pending(Wait::Unseen));
    let passed = with(Some(C::Success), &[("lint", Some(C::Success))]);
    assert_eq!(one(vec![passed]), State::Pending(Wait::NeverReported));
    assert_eq!(one(Vec::new()), State::Pending(Wait::Unseen));
}

/// Cancelled before it made the check's job, a workflow run may have been the one to bring it.
#[test]
fn a_check_that_a_cancelled_run_never_made_is_stopped() {
    use Conclusion as C;
    let green = || with(Some(C::Success), &[("lint", Some(C::Success))]);
    let cancelled = |minute| {
        let mut read = with(Some(C::Cancelled), &[("scope", Some(C::Success))]);
        read.run.updated_at = at(minute);
        read
    };
    // The wait is from the last of them.
    let runs = vec![cancelled(7), green(), cancelled(5)];
    assert_eq!(one(runs.clone()), State::Stopped(Halt::Never, at(7)));
    assert_eq!(
        judged(&names(&["check"]), &snapshot(runs)).1,
        format!(
            "{HEAD}: check has never reported, a workflow run was cancelled or timed out, and \
             nothing has run since"
        )
    );
    let going = with(None, &[]);
    assert_eq!(one(vec![cancelled(7), going]), State::Pending(Wait::Unseen));
    let failed = with(Some(C::Failure), &[("lint", Some(C::Failure))]);
    assert_eq!(one(vec![cancelled(7), failed]), State::Red(Red::Never));
}

/// A queued workflow run lists only its first jobs, so nothing says yet whether it has the check.
#[test]
fn green_checks_pass_only_once_every_workflow_run_has_finished() {
    use Conclusion as C;
    let green = || with(Some(C::Success), &[("check", Some(C::Success))]);
    let verdict_with = |other: Attempted| {
        let snapshot = snapshot(vec![green(), other]);
        judged(&names(&["check"]), &snapshot).0
    };
    assert_eq!(verdict_with(with(None, &[])), Verdict::Unfinished);
    let mut rerun = with(Some(C::Success), &[]);
    rerun.jobs = vec![job("scope", 2, Some(C::Success))];
    assert_eq!(verdict_with(rerun), Verdict::Unfinished);
    // How one without the check ended doesn't matter.
    for ended in C::ALL {
        let other = with(Some(ended), &[("lint", Some(ended))]);
        assert_eq!(verdict_with(other), Verdict::Pass, "{ended:?}");
    }
    // A failure doesn't wait for the rest.
    let red = with(Some(C::Failure), &[("check", Some(C::Failure))]);
    let snapshot = snapshot(vec![red, with(None, &[])]);
    assert_eq!(judged(&names(&["check"]), &snapshot).0, Verdict::Fail);
}

#[test]
fn of_two_workflows_with_the_check_the_worse_counts() {
    use Conclusion as C;
    let green = || with(Some(C::Success), &[("check", Some(C::Success))]);
    let red = with(Some(C::Failure), &[("check", Some(C::Failure))]);
    let stopped = || with(Some(C::Cancelled), &[("check", Some(C::Cancelled))]);
    let pending = || with(None, &[("check", None)]);
    assert_eq!(one(vec![green(), pending()]).name(), "pending");
    assert_eq!(one(vec![stopped(), pending(), green()]).name(), "stopped");
    assert_eq!(one(vec![green(), red, stopped()]).name(), "red");
}

/// No check is missing from the verdict: a definition with none can't pass by itself.
#[test]
fn no_checks_at_all_are_no_pass() {
    assert_eq!(verdict(&[], &[]), Verdict::Pending);
}

#[test]
fn the_checks_that_stopped_first_start_the_wait() {
    let stopped = |minute| State::Stopped(Halt::Skipped, at(minute));
    let states = [("a", stopped(9)), ("b", State::Green), ("c", stopped(4))];
    assert_eq!(verdict(&states, &[]), Verdict::Stopped(at(4)));
}

#[test]
fn only_our_own_newest_runs_count() {
    let done = Some(Conclusion::Success);
    let mut fork = run(9, 1, Some(Conclusion::Failure));
    fork.repository = Some("stranger/project".to_owned());
    let mut gone = run(10, 1, Some(Conclusion::Failure));
    gone.repository = None;
    let mut other_branch = run(11, 1, Some(Conclusion::Failure));
    other_branch.branch = Some("another".to_owned());
    let waits = run(12, 1, Some(Conclusion::ActionRequired));
    let mut spelled = run(3, 2, done);
    spelled.repository = Some("Someone/Project".to_owned());
    let mut skipped = run(1, 1, Some(Conclusion::Skipped));
    skipped.created_at = at(-1);
    let listed = vec![
        fork,
        gone,
        run(2, 1, done),
        other_branch,
        waits,
        spelled,
        skipped,
    ];
    let ids: Vec<u64> = counting(listed, "someone/project", "topic")
        .iter()
        .map(|run| run.id)
        .collect();
    assert_eq!(ids, [2, 3]);
}

#[test]
fn another_attempt_status_or_run_is_a_change() {
    let failed = Some(Conclusion::Failure);
    let before = [run(1, 1, failed), run(2, 2, None)];
    assert!(unchanged(&before, &before.clone()));
    let mut later = before.clone();
    later[0].attempt = 2;
    assert!(!unchanged(&before, &later));
    let mut ended = before.clone();
    ended[1].conclusion = failed;
    assert!(!unchanged(&before, &ended));
    assert!(!unchanged(&before, &before[..1]));
    assert!(!unchanged(&[], &before));
}
