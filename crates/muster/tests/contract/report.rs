//! See `main.rs`. `muster report github` (docs/ci-events.md, "Testing"): over `musterd`'s routes
//! and the real store, with a stand-in `gh` that answers from files. Nothing here asks GitHub.
//!
//! Most of these run the binary, with `--once`. What takes time runs in this process instead, on
//! a clock that jumps ahead whenever nothing happens.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jiff::Timestamp;
use muster::cli::{Globals, ReportGithubArgs};
use muster::commands::Context;
use muster::commands::report::{Clock, Surroundings, Wake, direct, execute};
use muster::commands::shared::Host;
use muster::config::Environment;
use muster_testkit::script::write_executable;
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};

use super::procedures::{H1, H2, at_ci, defined, pass_build};
use super::rig::{Rig, Run, THROUGH_HELPER};

const TOKEN: &str = "stand-in-token-of-the-reporter";

/// Stands in for `gh`: logs its arguments and what it was given to sign in with, then answers
/// from the files beside it.
const GH: &str = r#"#!/bin/sh
here="$(dirname "$0")"
echo "$*" >> "$here/calls"
echo "${GH_TOKEN-none} ${GH_CONFIG_DIR-none} ${GITHUB_TOKEN-none} ${GH_HOST-none} ${GH_DEBUG-none}" >> "$here/given"
answer() {
  if [ -e "$here/$1" ]; then cat "$here/$1"; else echo "no answer $1 $GH_TOKEN" >&2; exit 1; fi
}
case "$*" in
  "event listen"*)
    if [ -e "$here/refused" ]; then cat "$here/refused" >&2; exit 1; fi
    echo $$ > "$here/listener"
    while [ ! -e "$here/attached" ]; do sleep 0.02; done
    cat "$here/attached" >&2
    printing="$here/printing-$$"
    while [ ! -e "$here/end" ]; do
      if [ -e "$here/event" ] && mv "$here/event" "$printing"; then
        cat "$printing"
        while [ -e "$here/hold-event" ]; do sleep 0.02; done
        rm "$printing"
      fi
      sleep 0.02
    done
    exit 0;;
  *" graphql "*"node(id:"*) all="$*"; answer "text-${all##* id=}";;
  *" graphql "*'after:$at'*) answer older;;
  *" graphql "*) answer pulls;;
  *"/collaborators/"*"/permission")
    all="$*"; login="${all##*/collaborators/}"; answer "may-${login%/permission}";;
  *"/issues/comments/"*) all="$*"; answer "comment-${all##*/}";;
  *"/actions/runs?"*)
    n=$(($(cat "$here/listed" 2>/dev/null || echo 0) + 1)); echo "$n" > "$here/listed"
    if [ -x "$here/before-$n" ]; then "$here/before-$n" >&2; fi
    answer runs;;
  *"/actions/runs/"*"/jobs?filter="*)
    all="$*"; run="${all##*/actions/runs/}"; jobs="jobs-${run%%/*}"
    if [ -e "$here/$jobs-page-${all##*page=}" ]; then jobs="$jobs-page-${all##*page=}"; fi
    answer "$jobs";;
  *"--method DELETE event-subscriptions/"*) printf 'HTTP/2.0 204 No Content\n\r\n';;
  *"event-subscriptions?"*) answer subscriptions;;
  *) echo "unexpected: $*" >&2; exit 2;;
esac
"#;

fn attached() -> String {
    github("listen-attached.txt")
}

/// A recorded file.
fn github(name: &str) -> String {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/github");
    std::fs::read_to_string(dir.join(name)).unwrap()
}

/// GitHub, as the stand-in shows it.
struct Hub {
    dir: tempfile::TempDir,
}

impl Hub {
    /// Pull request 17 of `someone/project` at [`H1`], with no workflow runs.
    fn new() -> Self {
        let hub = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        write_executable(&hub.gh(), GH);
        hub.put("attached", &attached());
        hub.pull(H1, &json!({}));
        hub.flows(H1, &[]);
        hub.answer("subscriptions", 200, &json!({"subscriptions": []}));
        hub
    }

    fn gh(&self) -> PathBuf {
        self.dir.path().join("gh")
    }

    /// Puts a file in place at once, so the stand-in never reads half of it.
    fn put(&self, name: &str, text: &str) {
        let temporary = self.dir.path().join("being-written");
        std::fs::write(&temporary, text).unwrap();
        std::fs::rename(temporary, self.dir.path().join(name)).unwrap();
    }

    fn remove(&self, name: &str) {
        std::fs::remove_file(self.dir.path().join(name)).unwrap();
    }

    /// An answer as `gh api --include` prints it.
    fn answer(&self, name: &str, status: u16, body: &Value) {
        self.put(
            name,
            &format!("HTTP/2.0 {status} X\nServer: x\r\n\r\n{body}"),
        );
    }

    /// The pull request at `head`, with `change` of its fields. Without one of them it has no
    /// comments.
    fn pull(&self, head: &str, change: &Value) {
        let none = json!({"pageInfo": {"more": false, "at": null}, "nodes": []});
        let mut pull = json!({
            "number": 17, "state": "OPEN", "isDraft": false, "isCrossRepository": false,
            "mergeable": "MERGEABLE", "headRefName": "fix-relay", "headRefOid": head,
            "comments": none, "reviews": none,
        });
        for (field, value) in change.as_object().unwrap() {
            pull[field] = value.clone();
        }
        let body = json!({"data": {"repository": {"id": "R", "p17": pull}}});
        self.answer("pulls", 200, &body);
    }

    /// The workflow runs on `head`: the one job of each that is a check, and how both ended,
    /// or `None` for a run that is still going.
    fn flows(&self, head: &str, flows: &[(&str, Option<&str>)]) {
        let mut runs = Vec::new();
        for (id, (check, conclusion)) in (1..).zip(flows) {
            let status = conclusion.map_or("in_progress", |_| "completed");
            runs.push(json!({
                "id": id, "workflow_id": id, "event": "pull_request", "head_branch": "fix-relay",
                "head_sha": head, "run_attempt": 1, "status": status, "conclusion": conclusion,
                "created_at": "2026-11-24T00:00:00Z", "updated_at": "2026-11-24T00:00:00Z",
                "head_repository": {"full_name": "someone/project"},
            }));
            let job = json!({"name": check, "run_attempt": 1, "status": status,
                             "conclusion": conclusion});
            self.answer(&format!("jobs-{id}"), 200, &json!({"jobs": [job]}));
        }
        self.answer("runs", 200, &json!({"workflow_runs": runs}));
    }

    /// The comments on the pull request, each with its text, and the accounts that may write.
    fn comments(&self, all: &[Value]) {
        let mut listed = Vec::new();
        for comment in all {
            let mut without = comment.clone();
            without.as_object_mut().unwrap().remove("body");
            listed.push(without);
            let name = format!("text-{}", comment["id"].as_str().unwrap());
            self.answer(&name, 200, &json!({"data": {"node": comment}}));
        }
        let page = json!({"pageInfo": {"more": false, "at": null}, "nodes": listed});
        self.pull(H1, &json!({"comments": page}));
        for (login, may) in [("owner", "admin"), ("stranger", "read")] {
            let answer = json!({"permission": may, "user": {"login": login}});
            self.answer(&format!("may-{login}"), 200, &answer);
        }
    }

    fn green(&self) {
        let done = Some("success");
        self.flows(H1, &[("check", done), ("check-macos", done)]);
    }

    fn lines(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join(name))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// How many calls had `part` among their arguments.
    fn called(&self, part: &str) -> usize {
        self.lines("calls")
            .iter()
            .filter(|c| c.contains(part))
            .count()
    }

    /// A file with the token, of this mode.
    fn token(&self, mode: u32) -> String {
        let path = self.dir.path().join(format!("token-{mode:o}"));
        std::fs::write(&path, format!("{TOKEN}\n")).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
        std::fs::set_permissions(&path, mode).unwrap();
        path.to_str().unwrap().to_owned()
    }

    /// `PATH` with the stand-in first.
    fn path(&self) -> String {
        let rest = std::env::var("PATH").unwrap();
        format!("{}:{rest}", self.dir.path().display())
    }

    /// Runs `muster report github args` as `ci-reporter`, with the stand-in.
    fn report(&self, r: &Rig, args: &[&str]) -> Run {
        self.report_with(r, args, &[])
    }

    fn report_with(&self, r: &Rig, args: &[&str], env: &[(&str, &str)]) -> Run {
        let mut all = vec![
            "--agent",
            "ci-reporter",
            "--project",
            "uwb",
            "report",
            "github",
        ];
        all.extend_from_slice(args);
        if !args.contains(&"--repo") {
            all.extend(["--repo", "someone/project"]);
        }
        let path = self.path();
        let mut with = vec![("PATH", path.as_str())];
        with.extend_from_slice(env);
        r.run_with(&all, "", &with)
    }
}

/// `uwb-1` with its run.
fn run_of(r: &Rig) -> Value {
    r.json(&["show", "uwb-1"])["task"]["procedure"].clone()
}

/// Whether Muster has ever seen the reporter.
fn seen(r: &Rig) -> bool {
    r.json(&["agents"])["agents"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["agent"] == "mac:ci-reporter")
}

/// The reason of the run's last failure.
fn failed_for(r: &Rig) -> String {
    let detail = r.json(&["show", "uwb-1", "--events"]);
    let events = detail["events"].as_array().unwrap();
    let failed = events.iter().rfind(|e| e["verb"] == "step_failed").unwrap();
    assert_eq!(failed["actor"]["agent"], "mac:ci-reporter");
    let after = failed["after"].to_string();
    assert!(after.contains(H1), "{after}");
    after
}

// ---- the binary, once --------------------------------------------------------------------

/// The reporter holds no task and names none, so its word on the checks isn't an author's. Its
/// requests are its own: none goes through the helper, whatever the configuration says.
#[test]
fn green_checks_pass_the_step() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    hub.green();
    let forwarded = r.forwarded().len();
    let did = hub.report(&r, &["--once", "--json"]);
    assert_eq!(r.forwarded().len(), forwarded);
    assert_eq!(forwarded > 0, THROUGH_HELPER);
    assert_eq!(
        did.document(),
        json!({
            "repository": "someone/project", "dry_run": false,
            "runs": [{
                "task": "uwb-1", "step": "ci", "pull_request": 17, "head": H1,
                "merge": "mergeable", "report": "pass",
                "checks": [
                    {"name": "check", "state": "green", "detail": "passed"},
                    {"name": "check-macos", "state": "green", "detail": "passed"},
                ],
            }],
        })
    );
    let run = run_of(&r);
    assert_eq!(run["step"], "audit");
    assert_eq!(run["evidence"]["ci"]["by"], "mac:ci-reporter");
    assert_eq!(run["evidence"]["ci"]["fields"], json!({"head": H1}));
    assert_eq!(run["authors"], json!(["mac:w-1"]));
    // The workflow runs were read twice, and never by another way than reading.
    assert_eq!(hub.called("/actions/runs?"), 2);
    assert_eq!(hub.called("--method"), 0);

    // Once more: the run is past its checks, and nothing is reported.
    let again = hub.report(&r, &["--once", "--json"]).document();
    assert_eq!(again["runs"][0]["report"], "nothing");
    assert_eq!(run_of(&r)["round"], run["round"]);
}

#[test]
fn a_red_check_sends_the_run_back_with_the_reason() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    hub.flows(
        H1,
        &[("check", Some("success")), ("check-macos", Some("failure"))],
    );
    let did = hub.report(&r, &["--once"]);
    assert_eq!(did.code, 0, "{did:?}");
    let why = format!("{H1}: check-macos failed; check passed");
    assert_eq!(
        did.stdout,
        format!(
            "uwb-1 at ci: pull request #17, head {H1}, mergeable\n  check: green, passed\n  \
             check-macos: red, failed\n  reported: fail ({why})\n"
        )
    );
    assert_eq!(run_of(&r)["step"], "build");
    assert!(failed_for(&r).contains(&why));
}

/// It leaves no trace in Muster: the agent isn't recorded, and nothing moves. And it may run
/// beside the reporter.
#[test]
fn a_dry_run_reports_nothing_and_leaves_no_trace() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    hub.green();
    let lock = r.state().join("muster/report-github/uwb.lock");
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let held = std::fs::File::create(&lock).unwrap();
    held.lock().unwrap();

    let did = hub.report(&r, &["--dry-run"]);
    assert_eq!(did.code, 0, "{did:?}");
    assert!(did.stdout.ends_with("  would report: pass\n"), "{did:?}");
    assert_eq!(run_of(&r)["step"], "ci");
    assert!(!seen(&r));

    let second = hub.report(&r, &["--once"]);
    assert_eq!(second.code, 1, "{second:?}");
    assert!(second.stderr.contains("another reporter"), "{second:?}");
    drop(held);
    assert_eq!(hub.report(&r, &["--once"]).code, 0);
    assert!(seen(&r));
}

#[test]
fn a_dry_run_names_a_check_that_never_reported() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    hub.flows(H1, &[("check", Some("success"))]);
    let did = hub.report(&r, &["--dry-run"]);
    let line = "check-macos: pending, has never reported, and every workflow run has completed";
    assert!(did.stdout.contains(line), "{did:?}");
    assert!(did.stdout.contains("would report: nothing"), "{did:?}");
}

/// The third workflow has a job of a required check's name, which it only shows once it is done.
#[test]
fn green_checks_dont_pass_the_step_beside_an_unfinished_workflow() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    let done = Some("success");
    hub.flows(
        H1,
        &[("check", done), ("check-macos", done), ("check", None)],
    );
    let did = hub.report(&r, &["--once"]);
    assert_eq!(did.code, 0, "{did:?}");
    assert!(did.stdout.contains("reported: nothing"), "{did:?}");
    assert_eq!(run_of(&r)["step"], "ci");
    hub.flows(
        H1,
        &[
            ("check", done),
            ("check-macos", done),
            ("check", Some("failure")),
        ],
    );
    assert_eq!(hub.report(&r, &["--once"]).code, 0);
    assert!(failed_for(&r).contains("check failed; check-macos passed"));
}

/// GitHub is asked for this head's runs of the `pull_request` event. What it lists besides,
/// red and with a check's name, isn't taken for one.
#[test]
fn runs_of_another_head_or_event_dont_count() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    let (done, red) = (Some("success"), Some("failure"));
    hub.flows(
        H1,
        &[
            ("check", done),
            ("check-macos", done),
            ("check", red),
            ("check", red),
        ],
    );
    let listed = std::fs::read_to_string(hub.dir.path().join("runs")).unwrap();
    let (_, body) = listed.split_once("\r\n\r\n").unwrap();
    let mut body: Value = serde_json::from_str(body).unwrap();
    body["workflow_runs"][2]["head_sha"] = json!(H2);
    body["workflow_runs"][3]["event"] = json!("push");
    hub.answer("runs", 200, &body);
    let did = hub.report(&r, &["--once"]);
    assert_eq!(did.code, 0, "{did:?}");
    assert_eq!(run_of(&r)["step"], "audit");
}

/// The check is the last of a list that takes more than one page. A list with no end is judged
/// by nothing.
#[test]
fn every_page_of_the_jobs_is_read_up_to_ten() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    hub.green();
    let job = |name: &str, conclusion: &str| json!({"name": name, "run_attempt": 1, "status": "completed", "conclusion": conclusion});
    let full = json!({"jobs": vec![job("lint", "success"); 100]});
    hub.answer("jobs-1", 200, &full);
    let did = hub.report(&r, &["--dry-run"]);
    assert_eq!(did.code, 9, "{did:?}");
    assert_eq!(did.stdout, "", "{did:?}");
    assert!(did.stderr.contains("more a workflow run's jobs"), "{did:?}");
    assert_eq!(hub.called("/actions/runs/1/jobs?"), 10);

    let last = json!({"jobs": [job("check", "failure")]});
    hub.answer("jobs-1-page-2", 200, &last);
    assert_eq!(hub.report(&r, &["--once"]).code, 0);
    assert!(failed_for(&r).contains("check failed; check-macos passed"));
}

/// `gh` has the token in its environment, with a private configuration and none of the caller's
/// ways to sign in or to print its requests. It is in no argument, and in nothing printed.
#[test]
fn only_gh_gets_the_token() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    hub.green();
    let file = hub.token(0o600);
    let env = [
        ("GITHUB_TOKEN", "another"),
        ("GH_HOST", "example.com"),
        ("GH_DEBUG", "api"),
    ];
    let did = hub.report_with(&r, &["--once", "--token-file", &file], &env);
    assert_eq!(did.code, 0, "{did:?}");
    let config = r.state().join("muster/report-github/gh");
    let given = format!("{TOKEN} {} none none none", config.display());
    let lines = hub.lines("given");
    assert!(
        !lines.is_empty() && lines.iter().all(|l| *l == given),
        "{lines:?}"
    );
    let mode = std::fs::metadata(&config).unwrap().permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o700
    );
    assert_eq!(hub.called(TOKEN), 0);
    assert!(!format!("{did:?}").contains(TOKEN), "{did:?}");
}

#[test]
fn a_token_that_is_open_to_others_is_refused_before_gh_runs() {
    let Some(r) = defined() else { return };
    let hub = Hub::new();
    let did = hub.report(&r, &["--once", "--token-file", &hub.token(0o640)]);
    assert_eq!(did.code, 8, "{did:?}");
    assert!(did.stderr.contains("accessible to others"), "{did:?}");
    assert_eq!(hub.lines("calls"), Vec::<String>::new());
}

#[test]
fn what_github_refuses_has_its_exit_code_and_never_shows_the_token() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    let file = hub.token(0o600);
    let fails = |code: i32, says: &str| {
        let did = hub.report(&r, &["--once", "--dry-run", "--token-file", &file]);
        assert_eq!(did.code, code, "{did:?}");
        assert!(did.stderr.contains(says), "{says}: {did:?}");
        assert!(!format!("{did:?}").contains(TOKEN), "{did:?}");
    };
    hub.answer(
        "pulls",
        401,
        &json!({"message": format!("Bad credentials {TOKEN}")}),
    );
    fails(8, "GitHub refused the token (401)");
    hub.answer("pulls", 502, &json!({}));
    fails(6, "HTTP 502");
    // No answer at all, and `gh` says something with the token in it.
    hub.remove("pulls");
    fails(6, "no answer from GitHub: no answer pulls ***");
}

#[test]
fn a_person_or_a_worker_cant_be_the_reporter() {
    let Some(r) = defined() else { return };
    let hub = Hub::new();
    let person = r.run(&["--project", "uwb", "report", "github", "--dry-run"]);
    assert_eq!(person.code, 1, "{person:?}");
    assert!(person.stderr.contains("a name of its own"), "{person:?}");
    for variable in ["MUSTER_TASK", "MUSTER_TOKEN"] {
        let worker = hub.report_with(&r, &["--dry-run"], &[(variable, "uwb-1")]);
        assert_eq!(worker.code, 1, "{worker:?}");
        assert!(worker.stderr.contains("a worker can't be"), "{worker:?}");
    }
    assert_eq!(hub.lines("calls"), Vec::<String>::new());
}

#[test]
fn the_repository_is_the_one_the_project_maps() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    hub.green();
    let path = hub.path();
    let report = || {
        let args = [
            "--agent",
            "ci-reporter",
            "--project",
            "uwb",
            "report",
            "github",
            "--once",
        ];
        r.run_with(&args, "", &[("PATH", &path)])
    };
    let none = report();
    assert_eq!(none.code, 1, "{none:?}");
    assert!(none.stderr.contains("maps no repository"), "{none:?}");
    r.init_repo("git@github.com:Someone/Project.git");
    r.json(&["project", "map", "uwb"]);
    let did = report();
    assert_eq!(did.code, 0, "{did:?}");
    assert_eq!(run_of(&r)["step"], "audit");
    assert!(hub.called("repos/someone/project/actions/runs?") > 0);
}

/// Another head is reported between the two reads of the workflow runs: what was judged is
/// thrown away, and nothing is reported of it.
#[test]
fn a_run_that_moves_between_the_reads_is_judged_again() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    hub.green();
    let muster = env!("CARGO_BIN_EXE_muster");
    let push =
        format!("#!/bin/sh\nexec '{muster}' --agent orch step head uwb-1 --head {H2} >/dev/null\n");
    write_executable(&hub.dir.path().join("before-2"), &push);
    let did = hub.report(&r, &["--once", "--json"]);
    assert_eq!(did.code, 0, "{did:?}");
    let run = run_of(&r);
    assert_eq!((&run["step"], &run["head"]), (&json!("ci"), &json!(H2)));
    assert_eq!(run["evidence"].get("ci"), None);
}

/// A second reporter, under another name, was first: its pass stands, and this one has nothing
/// to add.
#[test]
fn a_second_reporter_changes_nothing() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    hub.green();
    let muster = env!("CARGO_BIN_EXE_muster");
    let first = format!(
        "#!/bin/sh\nexec '{muster}' --agent other step pass uwb-1 ci --evidence head={H1} \
         >/dev/null\n"
    );
    write_executable(&hub.dir.path().join("before-2"), &first);
    let did = hub.report(&r, &["--once"]);
    assert_eq!(did.code, 0, "{did:?}");
    let run = run_of(&r);
    assert_eq!(run["evidence"]["ci"]["by"], "mac:other");
    assert_eq!(run["rounds"]["audit"], 1);
}

/// As systemd and launchd stop it: it exits 0, and leaves no `gh` behind.
#[test]
fn sigterm_ends_the_reporter_and_its_streams() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    let mut reporter = Command::new(env!("CARGO_BIN_EXE_muster"))
        .args([
            "--agent",
            "ci-reporter",
            "--project",
            "uwb",
            "report",
            "github",
        ])
        .args(["--repo", "someone/project"])
        .env_clear()
        .env("PATH", hub.path())
        .env("HOME", r.config_home())
        .env("XDG_CONFIG_HOME", r.config_home())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    until("a stream", || !hub.lines("listener").is_empty());
    let pid = |text: &str| Pid::from_raw(text.parse().unwrap());
    let listener = pid(&hub.lines("listener")[0]);
    kill(listener, None).unwrap();
    kill(pid(&reporter.id().to_string()), Signal::SIGTERM).unwrap();
    let mut log = String::new();
    let mut stderr = reporter.stderr.take().unwrap();
    std::io::Read::read_to_string(&mut stderr, &mut log).unwrap();
    assert_eq!(reporter.wait().unwrap().code(), Some(0), "{log}");
    assert_eq!(kill(listener, None), Err(Errno::ESRCH));
    assert!(log.trim_end().ends_with("\"event\":\"stopped\"}"), "{log}");
}

// ---- in this process, on a clock that jumps ----------------------------------------------

/// The rig's own time. While it may run, each wait that brings nothing takes its whole length.
struct Jumping<'r> {
    rig: &'r Rig,
}

/// What the test and the reporter share.
#[derive(Default)]
struct Time {
    both: Mutex<(Timestamp, Duration)>,
    runs: AtomicBool,
    ends: AtomicBool,
}

impl Time {
    /// So much time passes at once, by both clocks.
    fn jump(&self, by: Duration) {
        let mut both = self.both.lock().unwrap();
        both.0 += by;
        both.1 += by;
    }
}

impl Clock for Time {
    fn now(&self) -> Timestamp {
        self.both.lock().unwrap().0
    }

    fn steady(&self) -> Duration {
        self.both.lock().unwrap().1
    }

    fn wait(&self, wakes: &Receiver<Wake>, at_most: Duration) -> Option<Wake> {
        if self.ends.load(Ordering::SeqCst) {
            return Some(Wake::Stop);
        }
        if let Ok(wake) = wakes.recv_timeout(Duration::from_millis(20)) {
            return Some(wake);
        }
        if self.runs.load(Ordering::SeqCst) {
            self.jump(at_most);
        }
        None
    }
}

/// What the reporter logged.
#[derive(Clone, Default)]
struct Written(Arc<Mutex<Vec<u8>>>);

impl Written {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl std::io::Write for Written {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A reporter that runs in this process until the test is done with it.
struct Running {
    time: Arc<Time>,
    written: Written,
}

impl Running {
    /// How often `event` was logged.
    fn logged(&self, event: &str) -> usize {
        let text = self.written.text();
        let line = |l: &str| serde_json::from_str::<Value>(l).unwrap();
        text.lines().filter(|l| line(l)["event"] == event).count()
    }

    fn let_time_run(&self) {
        self.time.runs.store(true, Ordering::SeqCst);
    }
}

/// Ends the reporter when the test fails, too: the scope waits for it.
struct End<'t>(&'t Time, &'t Written);
impl Drop for End<'_> {
    fn drop(&mut self) {
        self.0.ends.store(true, Ordering::SeqCst);
        if std::thread::panicking() {
            eprintln!("{}", self.1.text());
        }
    }
}

impl Jumping<'_> {
    /// Runs `test` beside a reporter with the stand-in `gh`, then ends the reporter.
    fn report(&self, hub: &Hub, test: impl FnOnce(&Running)) {
        let home = PathBuf::from(self.rig.config_home());
        let environment = Environment {
            home: Some(home.clone()),
            xdg_config_home: Some(home),
            program: Some(env!("CARGO_BIN_EXE_muster").into()),
            ..Environment::default()
        };
        let globals = Globals {
            json: false,
            project: Some("uwb".parse().unwrap()),
            agent: Some("ci-reporter".to_owned()),
        };
        let args = ReportGithubArgs {
            repo: Some("someone/project".parse().unwrap()),
            token_file: Some(hub.token(0o600).into()),
            comments_since: Some("2026-11-24T00:00:00Z".parse().unwrap()),
            agent_logins: vec!["muster-agent[bot]".parse().unwrap()],
            once: false,
            dry_run: false,
        };
        let time = Arc::new(Time::default());
        *time.both.lock().unwrap() = (self.rig.now(), Duration::from_hours(1));
        let running = Running {
            time: Arc::clone(&time),
            written: Written::default(),
        };
        let around = Surroundings {
            gh: hub.gh(),
            clock: Arc::<Time>::clone(&time),
            log: Box::new(running.written.clone()),
            signals: false,
            poll: Duration::from_secs(1),
        };
        std::thread::scope(|scope| {
            let reporter = scope.spawn(move || {
                let ctx = direct(Context::load(&globals, &environment).unwrap());
                let dir = std::env::temp_dir();
                let mut host = Host {
                    stdin: &mut std::io::empty(),
                    stdout: &mut std::io::sink(),
                    stderr: &mut std::io::sink(),
                    dir: &dir,
                    cache: None,
                };
                execute(&ctx, &args, &mut host, around).map_err(|e| e.problem())
            });
            {
                let _end = End(&time, &running.written);
                test(&running);
            }
            reporter.join().unwrap().unwrap();
        });
        let log = running.written.text();
        assert!(!log.contains(TOKEN), "{log}");
    }
}

/// Waits for `what`, two minutes at most, which ends a hang and proves nothing.
#[track_caller]
fn until(what: &str, mut done: impl FnMut() -> bool) {
    let began = std::time::Instant::now();
    while !done() {
        assert!(began.elapsed() < Duration::from_mins(2), "never: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn listened(hub: &Hub) -> usize {
    hub.called("event listen")
}

/// The clock stands still, so no sweep finds the result: the event does. When the run has left
/// the step, its stream is ended and its subscription deleted, and nobody else's.
#[test]
fn an_event_brings_the_result_at_once_and_the_subscription_goes_with_the_step() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    let url = "https://github.com/someone/project/pull/17";
    let types = [
        "com.github.pull_request.state.changed.v1",
        "com.github.pull_request.head.changed.v1",
        "com.github.pull_request.check_suite.status.changed.v1",
        "com.github.pull_request.review.submitted.v1",
    ];
    let subscriptions = json!({"subscriptions": [
        {"id": "sub_theirs", "resource_url": url, "event_types": [types[2]]},
        {"id": "sub_ours", "resource_url": url, "event_types": types},
        {"id": "sub_other", "resource_url": format!("{url}0"), "event_types": types},
    ]});
    hub.answer("subscriptions", 200, &subscriptions);
    Jumping { rig: &r }.report(&hub, |reporter| {
        until("a stream", || listened(&hub) == 1);
        until("a read after it attached", || reporter.logged("wake") == 1);
        hub.green();
        hub.put("event", &github("event-check-suite.jsonl"));
        until("the pass", || run_of(&r)["step"] == "audit");
        until("the end of the subscription", || hub.called("DELETE") == 1);
        assert_eq!(
            hub.called("--method DELETE event-subscriptions/sub_ours"),
            1
        );
        assert_eq!(listened(&hub), 1);
    });
    let listen = hub.lines("calls");
    let listen = listen.iter().find(|c| c.starts_with("event")).unwrap();
    assert!(
        listen.contains(&format!("--follow --resource {url} --event ")),
        "{listen}"
    );
}

/// The preview is off for the account: each result comes with the sweep instead, and the log
/// says why once.
#[test]
fn without_event_streams_the_sweep_does_the_whole_job() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    hub.put("refused", &github("listen-refused-422.txt"));
    Jumping { rig: &r }.report(&hub, |reporter| {
        reporter.let_time_run();
        until("three tries", || listened(&hub) >= 3);
        assert_eq!(reporter.logged("stream_ended"), 1);
        assert_eq!(run_of(&r)["step"], "ci");
        hub.green();
        until("the pass", || run_of(&r)["step"] == "audit");
    });
}

/// The stream ends, and then the machine sleeps: each time there is a new one, and after the
/// sleep at once, though the steady clock hasn't moved.
#[test]
fn a_stream_is_started_again_after_it_ended_and_after_a_sleep() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    Jumping { rig: &r }.report(&hub, |reporter| {
        until("a stream", || reporter.logged("wake") >= 1);
        hub.put("end", "");
        until("its end", || reporter.logged("stream_ended") == 1);
        hub.remove("end");
        assert_eq!(listened(&hub), 1);
        reporter.let_time_run();
        until("another", || listened(&hub) == 2);
        reporter.time.runs.store(false, Ordering::SeqCst);
        until("a read after it attached", || reporter.logged("wake") >= 2);
        reporter.time.both.lock().unwrap().0 += Duration::from_hours(8);
        until("a third", || listened(&hub) == 3);
        assert_eq!(reporter.logged("woke"), 1);
    });
}

/// `check-macos` was skipped, since the pull request is a draft.
#[test]
fn a_stopped_check_sends_the_run_back_after_10_minutes() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    hub.pull(H1, &json!({"isDraft": true}));
    hub.flows(
        H1,
        &[("check", Some("success")), ("check-macos", Some("skipped"))],
    );
    Jumping { rig: &r }.report(&hub, |reporter| {
        let began = reporter.time.now();
        until("a judgement", || reporter.logged("judged") >= 1);
        assert_eq!(run_of(&r)["step"], "ci");
        reporter.let_time_run();
        until("the failure", || run_of(&r)["step"] == "build");
        let took = reporter.time.now().duration_since(began);
        assert!(took >= jiff::SignedDuration::from_mins(10) - jiff::SignedDuration::from_secs(1));
    });
    assert!(failed_for(&r).contains("check-macos was skipped: the pull request is a draft"));
}

/// Two `check` steps, the second of which goes back to the first.
const TWO_CHECKS: &str = r#"
name = "two"
description = "Two steps that wait for checks."
head = "head"
on_new_head = "lint"

[[step]]
name = "build"
kind = "work"
evidence = { pr = "int", head = "sha", branch = "text" }
next = "lint"

[[step]]
name = "lint"
kind = "check"
by = "not_author"
evidence = { head = "sha" }
checks = ["check"]
next = "full"
on_fail = "build"

[[step]]
name = "full"
kind = "check"
by = "not_author"
evidence = { head = "sha" }
checks = ["check-macos"]
next = "merge"
on_fail = "lint"

[[step]]
name = "merge"
kind = "record"
by = "not_author"
evidence = { merge = "sha", head = "sha" }
"#;

/// `lint` is green and `full` is red, and stays so. The run goes back once, comes to `full`
/// again, and stays there for hours, so that it shows as waiting. A re-run that passes ends that.
#[test]
fn two_steps_with_checks_dont_send_a_run_round_and_round() {
    let Some(r) = defined() else { return };
    std::fs::write(r.work().join("two.toml"), TWO_CHECKS).unwrap();
    r.json(&["--project", "uwb", "procedure", "define", "two.toml"]);
    r.json(&["--project", "uwb", "create", "Two", "--procedure", "two"]);
    pass_build(&r, &r.claim("w-1", "uwb-1"), H1);
    let hub = Hub::new();
    hub.remove("attached");
    hub.flows(
        H1,
        &[("check", Some("success")), ("check-macos", Some("failure"))],
    );
    Jumping { rig: &r }.report(&hub, |reporter| {
        until("all four initial judgements", || {
            reporter.logged("judged") >= 4
        });
        hub.put("attached", &attached());
        until("the attachment's judgement", || {
            reporter.logged("judged") >= 5
        });

        // Keep the listener between printing the first event and cleaning up its file.
        // Publish the second event in that interval, after the reporter has judged the first.
        hub.put("hold-event", "");
        for more in 1..=3 {
            hub.put("event", &github("event-check-suite.jsonl"));
            if more == 2 {
                hub.remove("hold-event");
            }
            until("another judgement", || {
                reporter.logged("judged") >= 5 + more
            });
        }
        assert_eq!(reporter.logged("reported"), 3);
        assert_eq!(run_of(&r)["step"], "full");
        let since = run_of(&r)["since"].clone();
        for _ in 0..5 {
            let judged = reporter.logged("judged");
            reporter.time.jump(Duration::from_hours(1));
            until("the sweep's judgement", || {
                reporter.logged("judged") > judged
            });
        }
        assert_eq!(reporter.logged("reported"), 3);
        assert_eq!(run_of(&r)["since"], since);
        hub.green();
        reporter.let_time_run();
        until("the pass", || run_of(&r)["step"] == "merge");
    });
}

/// `uwb-2` at `ci` too, with pull request 18 at [`H2`]. Its workflow run is the one returned, whose
/// jobs GitHub won't show.
fn beside_one_that_cant_be_read(r: &Rig, hub: &Hub) -> Value {
    let project = ["--project", "uwb"];
    let create = [
        "create",
        "Two",
        "--procedure",
        "pr",
        "--evidence",
        "issue=304",
    ];
    r.json(&[&project[..], &create].concat());
    let token = r.claim("w-2", "uwb-2");
    let head = format!("head={H2}");
    let pass = [
        "--agent", "w-2", "step", "pass", "uwb-2", "build", "--token", &token,
    ];
    let evidence = [
        "--evidence",
        "pr=18",
        "--evidence",
        &head,
        "--evidence",
        "branch=other",
    ];
    r.json(&[&pass[..], &evidence, &["--report", "done"]].concat());

    let none = json!({"pageInfo": {"more": false, "at": null}, "nodes": []});
    let pull = |number: u64, head: &str, branch: &str| {
        json!({"number": number, "state": "OPEN", "isDraft": false, "isCrossRepository": false,
               "comments": none, "reviews": none, "mergeable": "MERGEABLE", "headRefName": branch, "headRefOid": head})
    };
    let pulls = json!({"id": "R", "p17": pull(17, H1, "fix-relay"), "p18": pull(18, H2, "other")});
    hub.answer("pulls", 200, &json!({"data": {"repository": pulls}}));
    hub.answer("jobs-5", 404, &json!({"message": "Not Found"}));
    workflow_run(5, H2, "other", Some("success"))
}

fn workflow_run(id: u64, head: &str, branch: &str, conclusion: Option<&str>) -> Value {
    json!({"id": id, "workflow_id": id, "event": "pull_request", "head_branch": branch,
           "head_sha": head, "run_attempt": 1, "conclusion": conclusion,
           "status": conclusion.map_or("queued", |_| "completed"),
           "created_at": "2026-11-24T00:00:00Z", "updated_at": "2026-11-24T00:00:00Z",
           "head_repository": {"full_name": "someone/project"}})
}

/// One reading does all it can, prints that, and only then fails, naming the one it couldn't
/// read. That is the first of the two here, and the second.
#[test]
fn one_reading_does_the_rest_and_names_the_pull_request_it_couldnt_read() {
    for (bad, good) in [(18, "uwb-1"), (17, "uwb-2")] {
        let Some(r) = defined() else { return };
        at_ci(&r);
        let hub = Hub::new();
        let other = beside_one_that_cant_be_read(&r, &hub);
        let done = Some("success");
        // Each of the two that are the good one's has a check.
        let (head, branch) = if bad == 18 {
            (H1, "fix-relay")
        } else {
            (H2, "other")
        };
        let mut runs = vec![if bad == 18 {
            other
        } else {
            workflow_run(5, H1, "fix-relay", done)
        }];
        for (id, check) in (1..).zip(["check", "check-macos"]) {
            let job = json!({"name": check, "run_attempt": 1, "status": "completed",
                             "conclusion": done});
            hub.answer(&format!("jobs-{id}"), 200, &json!({"jobs": [job]}));
            runs.push(workflow_run(id, head, branch, done));
        }
        hub.answer("runs", 200, &json!({"workflow_runs": runs}));

        let step = || r.json(&["show", good])["task"]["procedure"]["step"].clone();
        let names = format!(
            "couldn't read pull request #{bad} (uwb-{}): GitHub refuses",
            bad - 16
        );
        let dry = hub.report(&r, &["--dry-run"]);
        assert_eq!(dry.code, 8, "{dry:?}");
        assert!(dry.stdout.starts_with(&format!("{good} at ci")), "{dry:?}");
        assert!(dry.stdout.ends_with("  would report: pass\n"), "{dry:?}");
        assert!(dry.stderr.contains(&names), "{dry:?}");
        assert_eq!(step(), "ci");

        let did = hub.report(&r, &["--once", "--json"]);
        assert_eq!(did.code, 8, "{did:?}");
        let printed: Value = serde_json::from_str(&did.stdout).unwrap();
        let runs = printed["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 1, "{did:?}");
        assert_eq!(
            (&runs[0]["task"], &runs[0]["report"]),
            (&json!(good), &json!("pass"))
        );
        assert!(did.stderr.contains(&names), "{did:?}");
        assert_eq!(step(), "audit");
    }
}

/// GitHub fails altogether once the first run has moved on: that is printed, and then the failure.
#[test]
fn what_was_reported_is_printed_even_if_github_then_fails() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    let mut runs = vec![beside_one_that_cant_be_read(&r, &hub)];
    let done = Some("success");
    for (id, check) in (1..).zip(["check", "check-macos"]) {
        let job = json!({"name": check, "run_attempt": 1, "status": "completed",
                         "conclusion": done});
        hub.answer(&format!("jobs-{id}"), 200, &json!({"jobs": [job]}));
        runs.push(workflow_run(id, H1, "fix-relay", done));
    }
    hub.answer("runs", 200, &json!({"workflow_runs": runs}));
    hub.answer("jobs-5", 502, &json!({}));
    let did = hub.report(&r, &["--once"]);
    assert_eq!(did.code, 6, "{did:?}");
    assert!(did.stderr.contains("HTTP 502"), "{did:?}");
    assert!(did.stdout.starts_with("uwb-1 at ci"), "{did:?}");
    assert!(did.stdout.ends_with("  reported: pass\n"), "{did:?}");
    assert_eq!(run_of(&r)["step"], "audit");
}

/// Neither can be read: one is refused, which gives the exit code, and one has an answer that is
/// no JSON. Both are named, and nothing is printed.
#[test]
fn every_pull_request_that_couldnt_be_read_is_named() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    let refused = beside_one_that_cant_be_read(&r, &hub);
    let garbled = workflow_run(1, H1, "fix-relay", Some("success"));
    hub.answer("runs", 200, &json!({"workflow_runs": [garbled, refused]}));
    hub.put("jobs-1", "HTTP/2.0 200 X\r\n\r\nno json");
    let did = hub.report(&r, &["--once"]);
    assert_eq!((did.code, did.stdout.as_str()), (8, ""), "{did:?}");
    for name in ["pull request #17 (uwb-1)", "pull request #18 (uwb-2)"] {
        assert!(did.stderr.contains(name), "{did:?}");
    }
}

#[test]
fn without_a_run_one_reading_says_so() {
    let Some(r) = defined() else { return };
    let did = Hub::new().report(&r, &["--once"]);
    let says = "no run waits for someone/project\n";
    assert_eq!((did.code, did.stdout.as_str()), (0, says), "{did:?}");
}

/// The jobs of one pull request's workflow run can't be read. The other is watched all the same,
/// and the reporter counts as working.
#[test]
fn one_pull_request_that_cant_be_read_doesnt_keep_the_others_waiting() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    let bad = beside_one_that_cant_be_read(&r, &hub);
    let run = workflow_run;
    let going = json!({"workflow_runs": [run(1, H1, "fix-relay", None), bad]});
    hub.answer("runs", 200, &going);
    // Whatever a stream prints is a wake.
    hub.put("attached", "");
    Jumping { rig: &r }.report(&hub, |reporter| {
        // The clock stands still and nothing wakes it, so this is the first reading, of both.
        until("it to be seen", || seen(&r));
        reporter.let_time_run();
        until("many failures", || reporter.logged("read_failed") >= 8);
        assert_eq!(run_of(&r)["step"], "ci");
        let done = Some("success");
        let ended = ["check", "check-macos"];
        let ended = (1..).zip(ended).map(|(id, check)| {
            let job = json!({"name": check, "run_attempt": 1, "status": "completed",
                             "conclusion": done});
            hub.answer(&format!("jobs-{id}"), 200, &json!({"jobs": [job]}));
            run(id, H1, "fix-relay", done)
        });
        let ended: Vec<_> = ended.chain([bad.clone()]).collect();
        hub.answer("runs", 200, &json!({"workflow_runs": ended}));
        until("the pass", || run_of(&r)["step"] == "audit");
    });
}

/// A push that nobody reported, once two reads agree. The audit is void, and the new head's
/// checks are judged.
#[test]
fn a_new_head_is_reported_and_then_judged() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    hub.green();
    Jumping { rig: &r }.report(&hub, |reporter| {
        until("the pass", || run_of(&r)["step"] == "audit");
        hub.pull(H2, &json!({}));
        hub.flows(H2, &[("check", Some("failure"))]);
        reporter.let_time_run();
        until("the failure", || run_of(&r)["step"] == "build");
    });
    let run = run_of(&r);
    assert_eq!(
        (&run["head"], &run["rounds"]["ci"]),
        (&json!(H2), &json!(2))
    );
    // The reporter wrote neither head, as far as the run is concerned.
    assert_eq!(run["authors"], json!(["mac:w-1"]));
}

/// The server says nothing when a subscription is removed, or loses the kind it is for: the
/// reporter finds out by itself.
#[test]
fn a_subscription_that_is_gone_from_the_server_is_made_again() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    let watch = |args: &[&str]| {
        let mut all = vec!["--agent", "ci-reporter", "--project", "uwb", "watch"];
        all.extend_from_slice(args);
        r.json(&all)
    };
    let hears_steps = || {
        let shown = watch(&["--show"]);
        let of = shown["subscriptions"].as_array().unwrap();
        of.iter()
            .any(|s| s["notices"].as_array().unwrap().contains(&json!("step")))
    };
    Jumping { rig: &r }.report(&hub, |reporter| {
        until("its subscription", hears_steps);
        watch(&["--off"]);
        assert!(!hears_steps());
        reporter.let_time_run();
        until("another", hears_steps);
        assert_eq!(reporter.logged("subscription_lost"), 1);
        watch(&["--notice", "ready"]);
        until("its kind again", hears_steps);
        assert_eq!(reporter.logged("subscription_lost"), 2);
    });
}

/// While GitHub can't be read the reporter only makes passive reads, so nothing makes it look
/// alive: not its polls, and not a notice. After a good read it subscribes, is seen, and moves
/// its inbox on.
#[test]
fn a_reporter_that_cant_read_github_isnt_seen() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    r.step_notice_for("mac:ci-reporter", "uwb-1");
    let unread = || {
        r.json(&["--agent", "ci-reporter", "inbox", "--peek"])["notices"]
            .as_array()
            .unwrap()
            .len()
    };
    let hub = Hub::new();
    let pulls = std::fs::read_to_string(hub.dir.path().join("pulls")).unwrap();
    hub.remove("pulls");
    Jumping { rig: &r }.report(&hub, |reporter| {
        reporter.let_time_run();
        until("its notice", || reporter.logged("wake") >= 1);
        until("many failures", || reporter.logged("read_failed") >= 8);
        assert!(!seen(&r));
        // The notice woke it once: it keeps its place without a write.
        assert_eq!(reporter.logged("wake"), 1);
        hub.put("pulls", &pulls);
        until("it to be seen", || seen(&r));
        until("its notice to be read", || unread() == 0);
    });
    let watches = r.json(&["--agent", "ci-reporter", "watch", "--show"]);
    assert_eq!(watches["subscriptions"][0]["notices"], json!(["step"]));
    assert_eq!(watches["subscriptions"][0]["project"], "uwb");
}

// ---- comments ----------------------------------------------------------------------------------

/// A word that only the comment from outside has.
const WORD: &str = "zebrafinch";
const SINCE: [&str; 2] = ["--comments-since", "2026-12-29T00:00:00Z"];
const AGENT: [&str; 2] = ["--agent-login", "muster-agent[bot]"];

/// A comment as GitHub gives it, `edited` by its author if it says so.
fn comment(
    id: u64,
    author: (&str, &str),
    written: &str,
    edited: Option<&str>,
    body: &str,
) -> Value {
    let by = json!({"__typename": author.0, "login": author.1});
    json!({
        "id": format!("IC_{id}"), "fullDatabaseId": id.to_string(), "isMinimized": false,
        "createdAt": written, "updatedAt": edited.unwrap_or(written), "lastEditedAt": edited,
        "author": by, "editor": edited.map(|_| by.clone()), "body": body,
    })
}

/// One of each kind: a person's, a stranger's, the App's and another bot's.
fn one_of_each() -> [Value; 4] {
    let at = |minute| format!("2026-12-29T22:{minute}:00Z");
    [
        comment(
            1,
            ("User", "owner"),
            &at(10),
            None,
            "Please keep the old flag.",
        ),
        comment(2, ("User", "stranger"), &at(11), None, WORD),
        comment(3, ("Bot", "muster-agent"), &at(12), None, "Audited."),
        comment(4, ("Bot", "dependabot"), &at(13), None, "Bumps x."),
    ]
}

/// `uwb-1`'s notes of these kinds.
fn notes_of(r: &Rig, kinds: &[&str]) -> Vec<Value> {
    let detail = r.json(&["show", "uwb-1", "--notes"]);
    let mut notes = detail["notes"].as_array().unwrap().clone();
    notes.retain(|n| kinds.contains(&n["kind"].as_str().unwrap()));
    notes
}

const RELAYED: [&str; 2] = ["comment", "outside"];

/// The holder is told of the person's and can read it. The stranger's is there without its text,
/// and nothing that the reporter prints has it.
#[test]
fn a_persons_comment_reaches_the_holder_and_a_strangers_text_reaches_nobody() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    hub.comments(&one_of_each());
    let once = [&["--once"][..], &SINCE, &AGENT].concat();
    let did = hub.report(&r, &once);
    assert_eq!(did.code, 0, "{did:?}");
    let line = |id: u64, minute: u64, sorted: &str| {
        format!(
            "uwb-1, pull request #17: issuecomment-{id} of 2026-12-29T22:{minute}:00Z: {sorted}\n"
        )
    };
    let all = [
        line(1, 10, "comment"),
        line(2, 11, "outside"),
        line(3, 12, "agent"),
        line(4, 13, "bot"),
    ];
    assert!(did.stdout.ends_with(&all.concat()), "{did:?}");
    assert!(!format!("{did:?}").contains(WORD), "{did:?}");

    let notes = notes_of(&r, &RELAYED);
    let page = "https://github.com/someone/project/pull/17";
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert_eq!(notes[0]["author"], "mac:ci-reporter");
    assert_eq!(
        notes[0]["source"],
        format!("{page}#issuecomment-1 2026-12-29T22:10:00Z")
    );
    assert_eq!(
        notes[0]["body"],
        format!(
            "GitHub comment by owner, who can write to this repository, 2026-12-29T22:10:00Z\n\
             {page}#issuecomment-1\nComment 1\n\nPlease keep the old flag."
        )
    );
    assert_eq!(notes[1]["withheld"], true);
    assert!(!notes[1].to_string().contains(WORD));
    let whole = r.json(&["show", "uwb-1", "--notes", "--outside"]);
    assert!(
        whole
            .to_string()
            .contains("UNTRUSTED, from outside:\\nGitHub")
    );
    assert!(whole.to_string().contains(WORD));

    // The bots weren't asked about, and nothing is read twice.
    assert_eq!(hub.called("/collaborators/"), 2);
    assert_eq!(hub.called("node(id:"), 2);
    let again = hub
        .report(&r, &[&once[..], &["--json"]].concat())
        .document();
    assert_eq!(notes_of(&r, &RELAYED), notes);
    let sorted = again["comments"].as_array().unwrap();
    assert!(
        sorted
            .iter()
            .all(|c| c["sorted"] == "agent" || c["sorted"] == "bot")
    );
    assert_eq!(hub.called("/collaborators/"), 2);
}

/// Without the option nothing about comments is asked or said, as before there was one.
#[test]
fn comments_are_relayed_only_if_the_reporter_is_told_to() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    hub.comments(&one_of_each());
    let did = hub.report(&r, &["--once", "--json"]).document();
    assert_eq!(did.get("comments"), None);
    assert_eq!(hub.called("comments("), 0);
    assert_eq!(notes_of(&r, &RELAYED), Vec::<Value>::new());
    let alone = hub.report(&r, &["--once", "--agent-login", "x"]);
    assert_eq!(alone.code, 1, "{alone:?}");
    assert!(alone.stderr.contains("--comments-since"), "{alone:?}");
}

/// It shows how each would be sorted. If GitHub won't say what an account may do, it says so and
/// fails.
#[test]
fn a_dry_run_shows_how_the_comments_would_be_sorted_and_writes_none() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    hub.comments(&one_of_each());
    let dry = [&["--dry-run", "--json"][..], &SINCE, &AGENT].concat();
    let did = hub.report(&r, &dry).document();
    let sorted = did["comments"].as_array().unwrap().iter();
    let sorted: Vec<_> = sorted.map(|c| c["sorted"].clone()).collect();
    assert_eq!(sorted, ["comment", "outside", "agent", "bot"]);
    assert_eq!(notes_of(&r, &RELAYED), Vec::<Value>::new());
    assert!(!seen(&r));
    assert!(
        !r.state()
            .join("muster/report-github/uwb.pulls.json")
            .exists()
    );

    hub.answer(
        "may-owner",
        403,
        &json!({"message": "Resource not accessible"}),
    );
    let refused = hub.report(&r, &dry);
    assert_eq!(refused.code, 8, "{refused:?}");
    assert!(
        refused.stderr.contains("what an account may do"),
        "{refused:?}"
    );
    assert!(refused.stdout.contains("\"waits\""), "{refused:?}");
}

/// The run is back at its work, which names no pull request any more: what the person writes then
/// matters most. The reporter is another one each time, as after a restart.
#[test]
fn a_run_that_went_back_to_work_still_gets_its_comments() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    hub.flows(H1, &[("check", Some("failure"))]);
    let once = [&["--once"][..], &SINCE, &AGENT].concat();
    assert_eq!(hub.report(&r, &once).code, 0);
    assert_eq!(run_of(&r)["step"], "build");
    hub.comments(&one_of_each()[..1]);
    assert_eq!(hub.report(&r, &once).code, 0);
    assert_eq!(notes_of(&r, &RELAYED).len(), 1);
}

/// In a reporter that goes on: an edit is another note, and a deletion is said once GitHub has the
/// comment no more, at the next sweep.
#[test]
fn an_edit_and_a_deletion_reach_the_task() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let hub = Hub::new();
    let owner = ("User", "owner");
    let written = "2026-12-29T22:10:00Z";
    hub.comments(&[comment(1, owner, written, None, "a")]);
    Jumping { rig: &r }.report(&hub, |reporter| {
        until("the comment", || notes_of(&r, &RELAYED).len() == 1);
        let edited = Some("2026-12-29T22:20:00Z");
        hub.comments(&[comment(1, owner, written, edited, "b")]);
        reporter.let_time_run();
        until("the edit", || notes_of(&r, &RELAYED).len() == 2);
        hub.answer("comment-1", 404, &json!({"message": "Not Found"}));
        hub.comments(&[]);
        until("the deletion", || notes_of(&r, &RELAYED).len() == 3);
    });
    let notes = notes_of(&r, &RELAYED);
    let says = |n: usize, what: &str| {
        let body = notes[n]["body"].as_str().unwrap();
        assert!(body.contains(what), "{what}: {body}");
    };
    says(
        1,
        "Edited: this replaces the note of 2026-12-29T22:10:00Z\n\nb",
    );
    says(2, "GitHub comment 1 was deleted\n");
    // Streams are for submitted reviews too, now that there is somebody to tell.
    let listen = hub.lines("calls");
    let listen = listen.iter().find(|c| c.starts_with("event")).unwrap();
    assert!(
        listen.contains("pull_request.review.submitted.v1"),
        "{listen}"
    );
}
