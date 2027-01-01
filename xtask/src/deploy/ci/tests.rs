//! [`fetch`] against a stand-in for `gh`, which answers from files, records its calls and
//! "downloads" a folder, as `gh run download` does: without the files' modes.

use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde_json::{Value, json};

use super::{Refusal, VERSION, artifact, artifact_name, fetch, green_run, plan};
use crate::deploy::tests::script;

const COMMIT: &str = "1111111111111111111111111111111111111111";

/// The run of `main`'s push of [`COMMIT`], as GitHub's API gives it, cut to the fields used.
fn main_run() -> Value {
    json!({
        "id": 42, "event": "push", "head_branch": "main", "head_sha": COMMIT,
        "path": ".github/workflows/macos.yml", "status": "completed", "conclusion": "success",
        "repository": {"full_name": "me/muster"}, "head_repository": {"full_name": "me/muster"},
    })
}

/// [`main_run`] with `changes` made to it.
fn run_with(changes: Value) -> Value {
    let mut run = main_run();
    let Value::Object(changes) = changes else {
        panic!("not an object: {changes}")
    };
    run.as_object_mut().unwrap().extend(changes);
    run
}

fn runs(runs: &[Value]) -> Value {
    json!({"total_count": runs.len(), "workflow_runs": runs})
}

/// A checkout, a stand-in `gh` and the artifact it downloads.
struct GitHub {
    home: tempfile::TempDir,
}

impl GitHub {
    /// `musterd` is the body of the script that stands in for the binary CI built.
    fn new(runs: &Value, musterd: &str) -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let built = root.join("artifact");
        fs::create_dir(&built).unwrap();
        script(&built.join("musterd"), musterd);
        let sum = Command::new("shasum")
            .args(["-a", "256", "musterd"])
            .current_dir(&built)
            .output()
            .unwrap();
        assert!(sum.status.success(), "{sum:?}");
        fs::write(built.join("musterd.sha256"), sum.stdout).unwrap();
        fs::write(root.join("runs.json"), runs.to_string()).unwrap();
        let artifacts = json!({"artifacts": [{"name": artifact_name(COMMIT), "expired": false}]});
        fs::write(root.join("artifacts.json"), artifacts.to_string()).unwrap();
        script(
            &root.join("gh"),
            "echo \"$*\" >> calls\n\
             case \"$1 $2\" in\n\
             'api '*/artifacts*) cat artifacts.json ;;\n\
             'api '*) cat runs.json ;;\n\
             'run download') mkdir -p \"$7\" && cp artifact/* \"$7\" && chmod 644 \"$7\"/* ;;\n\
             esac",
        );
        Self { home }
    }

    /// One whose `main` run is green, with a `musterd` that says it is `version`.
    fn green(version: &str) -> Self {
        Self::new(&runs(&[main_run()]), &format!("echo '{version}'"))
    }

    fn downloads(&self) -> PathBuf {
        self.home.path().join("target/ci-musterd")
    }

    fn fetch(&self) -> anyhow::Result<PathBuf> {
        let root = self.home.path();
        fetch(root.join("gh").as_os_str(), root, COMMIT, &self.downloads())
    }

    /// `gh`'s calls, in order.
    fn calls(&self) -> Vec<String> {
        let calls = fs::read_to_string(self.home.path().join("calls")).unwrap_or_default();
        calls.lines().map(str::to_owned).collect()
    }
}

#[test]
fn the_musterd_of_the_green_run_is_downloaded_and_runs() {
    let github = GitHub::green(VERSION);
    // What an earlier deploy left there is replaced.
    fs::create_dir_all(github.downloads()).unwrap();
    fs::write(github.downloads().join("old"), "").unwrap();

    let binary = github.fetch().unwrap();

    assert_eq!(binary, github.downloads().join("musterd"));
    assert!(!github.downloads().join("old").exists());
    let status = Command::new(&binary).arg("--version").status().unwrap();
    assert!(status.success(), "it is executable: {status}");
    let name = artifact_name(COMMIT);
    assert_eq!(
        github.calls(),
        [
            format!(
                "api repos/{{owner}}/{{repo}}/actions/workflows/macos.yml/runs\
                 ?head_sha={COMMIT}&event=push&branch=main"
            ),
            format!("api repos/{{owner}}/{{repo}}/actions/runs/42/artifacts?name={name}"),
            format!(
                "run download 42 --name {name} --dir {}",
                github.downloads().display()
            ),
        ]
    );
}

/// A pull request's run is the one that matters: anyone can open one, from a branch of any name.
#[test]
fn only_a_run_of_mains_push_of_this_commit_counts() {
    let others = [
        json!({"event": "pull_request"}),
        json!({"event": "workflow_dispatch"}),
        json!({"head_branch": "agent/other"}),
        json!({"head_sha": "2222222222222222222222222222222222222222"}),
        json!({"path": ".github/workflows/other.yml"}),
        json!({"head_repository": {"full_name": "someone/muster"}}),
        json!({"head_repository": null, "repository": null}),
    ];
    for change in others {
        // Newer than main's, so it would be the one taken.
        let mut other = run_with(change.clone());
        other["id"] = json!(43);
        let refused = green_run(&runs(std::slice::from_ref(&other)), COMMIT);
        let commit = COMMIT.to_owned();
        assert_eq!(refused, Err(Refusal::NoRun { commit }), "{change}");
        let beside = green_run(&runs(&[other, main_run()]), COMMIT);
        assert_eq!(beside, Ok(42), "{change}");
    }
}

#[test]
fn a_run_that_is_not_done_or_not_green_is_refused_before_a_download() {
    let cases = [
        (
            json!({"status": "in_progress", "conclusion": null}),
            "gh run watch 42",
        ),
        (
            json!({"status": "queued", "conclusion": null}),
            "isn't done (queued)",
        ),
        (
            json!({"conclusion": "cancelled"}),
            "`gh run rerun 42` starts this run again, but it then replaces a newer commit's run \
             that is waiting",
        ),
        (json!({"conclusion": "failure"}), "ended as failure"),
    ];
    for (change, says) in cases {
        let github = GitHub::new(&runs(&[run_with(change)]), "exit 0");
        let error = github.fetch().unwrap_err().to_string();
        assert!(error.contains(says), "{error}");
        assert_eq!(github.calls().len(), 1, "{:#?}", github.calls());
    }
}

#[test]
fn a_missing_or_expired_artifact_is_refused() {
    let name = artifact_name(COMMIT);
    let one = |name: &str, expired: bool| json!({"name": name, "expired": expired});
    let check = |artifacts: Value| artifact(&json!({"artifacts": artifacts}), 42, &name);
    let missing = Err(Refusal::NoArtifact {
        run: 42,
        name: name.clone(),
    });
    let expired = Err(Refusal::Expired {
        run: 42,
        name: name.clone(),
    });
    assert_eq!(check(json!([])), missing);
    assert_eq!(check(json!([one("mutants-1", false)])), missing);
    assert_eq!(check(json!([one(&name, true)])), expired);
    // What to do about each: starting the run again can't bring an expired one back, since GitHub
    // allows that for fewer days than it keeps the artifact.
    let says = |refused: Result<(), Refusal>| refused.unwrap_err().to_string();
    assert!(says(missing).contains("or the artifact was deleted"));
    assert!(!says(expired).contains("gh run rerun"));
    // A run started again keeps the expired one of its first attempt.
    assert_eq!(check(json!([one(&name, true), one(&name, false)])), Ok(()));
}

#[test]
fn a_binary_with_another_checksum_is_refused_and_never_run() {
    let github = GitHub::new(&runs(&[main_run()]), "touch \"$0.ran\"");
    let sum = github.home.path().join("artifact/musterd.sha256");
    for wrong in [format!("{}  musterd\n", "0".repeat(64)), String::new()] {
        fs::write(&sum, &wrong).unwrap();
        let error = github.fetch().unwrap_err().to_string();
        assert!(error.contains("isn't the file CI built"), "{error}");
        assert!(
            github.downloads().join("musterd").is_file(),
            "it was downloaded"
        );
        assert!(
            !github.downloads().join("musterd.ran").exists(),
            "{wrong:?}"
        );
    }
}

#[test]
fn a_binary_of_another_version_or_that_does_not_run_is_refused() {
    let error = GitHub::green("musterd 0.0.1").fetch().unwrap_err();
    assert!(error.to_string().contains("0.0.1"), "{error}");
    let broken = GitHub::new(&runs(&[main_run()]), "echo no such library >&2; exit 1");
    let error = format!("{:#}", broken.fetch().unwrap_err());
    assert!(error.contains("doesn't run on this machine"), "{error}");
    assert!(error.contains("no such library"), "{error}");
}

#[test]
fn what_gh_says_when_it_fails_is_in_the_error() {
    let github = GitHub::green(VERSION);
    script(
        &github.home.path().join("gh"),
        "echo 'run gh auth login' >&2; exit 4",
    );
    let error = github.fetch().unwrap_err().to_string();
    assert!(error.contains("run gh auth login"), "{error}");
    let root = github.home.path();
    let missing = fetch(
        OsStr::new("/nonexistent/gh"),
        root,
        COMMIT,
        &github.downloads(),
    );
    let error = missing.unwrap_err().to_string();
    assert!(error.contains("can't run /nonexistent/gh api"), "{error}");
}

/// The dry run prints what the deploy would run.
#[test]
fn a_dry_run_shows_the_download() {
    let github = GitHub::green(VERSION);
    github.fetch().unwrap();
    let mut shown = plan(COMMIT, &github.downloads());
    let check = shown.pop().unwrap();
    assert!(check.contains("musterd.sha256") && check.contains(VERSION));
    // On both sides, since the temporary directory's name may hold the run's number too.
    let any_run = |line: String| line.replace("42", "<run>");
    let shown: Vec<_> = shown.into_iter().map(any_run).collect();
    let ran = github.calls().into_iter();
    let ran: Vec<_> = ran.map(|call| any_run(format!("gh {call}"))).collect();
    assert_eq!(shown, ran);
}
