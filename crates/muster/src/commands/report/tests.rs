//! What the tests of the reporter's parts share: the recorded answers, a clock that a test moves,
//! and a log that it reads. With the tests of what is in this file.

use std::path::PathBuf;

use super::judge::{self, Attempted, Snapshot, WorkflowRun};
use super::*;

/// A file of `tests/github/`.
pub(super) fn fixture(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/github")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// A recorded case, as the reporter would read it: the workflow runs that count, with the jobs
/// of the completed ones.
pub(super) fn recorded(case: &str) -> Snapshot {
    let jobs = |file: &str| {
        let page: github::JobsPage = serde_json::from_str(&fixture(file)).unwrap();
        page.jobs.into_iter().map(Into::into).collect::<Vec<_>>()
    };
    let page: github::RunsPage =
        serde_json::from_str(&fixture(&format!("{case}/runs.json"))).unwrap();
    let listed: Vec<WorkflowRun> = page.workflow_runs.into_iter().map(Into::into).collect();
    let branch = listed[0].branch.clone().unwrap();
    let rerun = case.contains("rerun");
    let runs = judge::counting(listed, "someone/project", &branch)
        .into_iter()
        .map(|run| {
            let (latest, all) = match (run.conclusion, rerun, run.id) {
                (None, ..) => (Vec::new(), Vec::new()),
                // The folder has only the macOS run's jobs.
                (_, true, 52_620_579_921) => (
                    jobs(&format!("{case}/jobs-latest.json")),
                    jobs(&format!("{case}/jobs-all.json")),
                ),
                (_, true, _) => (jobs("green/jobs-52631116414.json"), Vec::new()),
                (_, false, id) => (jobs(&format!("{case}/jobs-{id}.json")), Vec::new()),
            };
            Attempted {
                run,
                jobs: latest,
                all,
            }
        })
        .collect();
    Snapshot { draft: false, runs }
}

/// A clock that stands still unless a test moves it.
#[derive(Debug)]
pub(super) struct Stopped(Mutex<(Timestamp, Duration)>);

impl Stopped {
    pub(super) fn at(now: Timestamp) -> Arc<Self> {
        Arc::new(Self(Mutex::new((now, Duration::from_hours(1)))))
    }

    /// Time passes.
    pub(super) fn pass(&self, by: Duration) {
        let mut both = self.0.lock().unwrap();
        both.0 += by;
        both.1 += by;
    }

    /// The machine sleeps: only the wall clock goes on.
    pub(super) fn sleep(&self, by: Duration) {
        self.0.lock().unwrap().0 += by;
    }
}

impl Clock for Stopped {
    fn now(&self) -> Timestamp {
        self.0.lock().unwrap().0
    }

    fn steady(&self) -> Duration {
        self.0.lock().unwrap().1
    }

    fn wait(&self, wakes: &Receiver<Wake>, at_most: Duration) -> Option<Wake> {
        let wake = wakes.try_recv().ok();
        if wake.is_none() {
            self.pass(at_most);
        }
        wake
    }
}

/// What a [`Log`] wrote.
#[derive(Debug, Clone, Default)]
pub(super) struct Written(Arc<Mutex<Vec<u8>>>);

impl Written {
    pub(super) fn log(&self, clock: &Arc<Stopped>, secret: Option<&str>) -> Log {
        Log {
            out: Mutex::new(Box::new(self.clone())),
            clock: Arc::<Stopped>::clone(clock),
            secret: secret.map(str::to_owned),
        }
    }

    pub(super) fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    /// How many lines are about `event`.
    pub(super) fn count(&self, event: &str) -> usize {
        let has = |line: &&str| {
            let line: serde_json::Value = serde_json::from_str(line).unwrap();
            line["event"] == event
        };
        self.text().lines().filter(has).count()
    }
}

impl Write for Written {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn the_reporter_works_for_15_minutes_after_a_read_and_not_before_the_first() {
    let clock = Stopped::at("2026-12-29T12:00:00Z".parse().unwrap());
    let presence = Presence::default();
    assert!(!presence.working(&*clock));
    presence.read(&*clock);
    clock.pass(WORKING.saturating_sub(Duration::from_nanos(1)));
    assert!(presence.working(&*clock));
    clock.pass(Duration::from_nanos(1));
    assert!(!presence.working(&*clock));
    // The steady clock stands still while the machine sleeps, and what was read is as old.
    presence.read(&*clock);
    clock.sleep(WORKING);
    assert!(!presence.working(&*clock));
}

#[test]
fn a_dry_run_never_counts_as_working() {
    let clock = Stopped::at("2026-12-29T12:00:00Z".parse().unwrap());
    let presence = Presence {
        never: true,
        ..Presence::default()
    };
    presence.read(&*clock);
    assert!(!presence.working(&*clock));
}

#[test]
fn the_log_is_json_lines_without_the_token() {
    let clock = Stopped::at("2026-12-29T12:00:00Z".parse().unwrap());
    let written = Written::default();
    let log = written.log(&clock, Some("s3cret"));
    log.say(json!({"event": "x", "error": "it said s3cret"}));
    let line: serde_json::Value = serde_json::from_str(written.text().trim_end()).unwrap();
    assert_eq!(
        line,
        json!({"event": "x", "error": "it said ***", "at": "2026-12-29T12:00:00Z"})
    );
}

#[test]
fn only_a_subscription_that_names_step_brings_the_projects_steps() {
    let project: ProjectKey = "uwb".parse().unwrap();
    let brings = |subscriptions: serde_json::Value| {
        let list = serde_json::from_value(json!({"subscriptions": subscriptions})).unwrap();
        brings_steps(&list, &project)
    };
    let one = |project: Option<&str>, notices: &[&str]| {
        let mut one = json!({"agent": "pc:ci-reporter", "notices": notices});
        if let Some(project) = project {
            one["project"] = json!(project);
        }
        one
    };
    assert!(!brings(json!([])));
    assert!(brings(json!([one(Some("uwb"), &["ready", "step"])])));
    assert!(brings(json!([one(None, &["step"])])));
    assert!(!brings(json!([one(Some("uwb"), &["ready", "later"])])));
    assert!(!brings(json!([
        one(None, &["health"]),
        one(Some("app"), &["step"])
    ])));
}

#[test]
fn a_second_reporter_of_a_project_is_refused_while_the_first_runs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("uwb.lock");
    let first = take_lock(&path).unwrap();
    let e = take_lock(&path).unwrap_err();
    assert!(matches!(e, ReportError::Running(_)), "{e:?}");
    // Not by dropping it: another test may be starting a child, which has a copy of the
    // descriptor until its `exec`, and so of the lock.
    first.unlock().unwrap();
    take_lock(&path).unwrap();
}
