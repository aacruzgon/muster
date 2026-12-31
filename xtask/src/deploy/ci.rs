//! The Mac's `musterd`, which `main`'s CI builds: nothing that links `SurrealDB` is built on the
//! Mac (docs/operations.md, "The Mac's `musterd`").
//!
//! The job `musterd` of `.github/workflows/macos.yml` builds it on every push to `main` and keeps
//! it as an artifact named after the commit. [`fetch`] takes the one built from exactly the commit
//! being deployed, through `gh` and the user's own sign-in, and checks it. There is no other
//! source: when it can't, the deploy stops before it has changed anything.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, bail};
use serde_json::Value;

/// The workflow's file name in `.github/workflows/`.
const WORKFLOW: &str = "macos.yml";
/// The only branch whose builds are installed.
const BRANCH: &str = "main";
/// What `musterd --version` must print, on a clean tree: xtask is built from the same commit, and
/// shares the workspace's version.
const VERSION: &str = concat!("musterd ", env!("CARGO_PKG_VERSION"));

/// Why CI has no `musterd` to install for a commit.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
enum Refusal {
    #[error(
        "GitHub lists no {WORKFLOW} run for a push of {commit} to {BRANCH}. Deploy the commit \
         that is {BRANCH}'s head on GitHub (git pull); the run of a push made just now takes a \
         moment to appear"
    )]
    NoRun { commit: String },
    #[error(
        "{BRANCH}'s macOS run for this commit isn't done ({status}). Wait for it with \
         `gh run watch {run}`, then deploy again"
    )]
    NotDone { run: u64, status: String },
    #[error(
        "{BRANCH}'s macOS run for this commit was cancelled, as a waiting run is when a newer \
         push replaces it. Deploy {BRANCH}'s newest commit (git pull). `gh run rerun {run}` \
         starts this run again, but it then replaces a newer commit's run that is waiting"
    )]
    Cancelled { run: u64 },
    #[error(
        "{BRANCH}'s macOS run for this commit ended as {conclusion}, not success. Read it with \
         `gh run view {run} --log-failed`"
    )]
    NotGreen { run: u64, conclusion: String },
    #[error(
        "{BRANCH}'s macOS run {run} for this commit has no artifact {name}: the commit is from \
         before CI built musterd, or the artifact was deleted. Deploy a newer commit (git pull)"
    )]
    NoArtifact { run: u64, name: String },
    #[error(
        "the artifact {name} of run {run} has expired. Deploy a newer commit of {BRANCH} (git \
         pull): GitHub starts a run again only in the 30 days after it first ran"
    )]
    Expired { run: u64, name: String },
}

/// The artifact's name for `commit`, as macos.yml writes it.
fn artifact_name(commit: &str) -> String {
    format!("musterd-aarch64-apple-darwin-{commit}")
}

/// `gh api`'s path for the runs of the workflow for a push of `commit`. `gh` fills in the
/// repository of the checkout it runs in.
fn runs_path(commit: &str) -> String {
    format!(
        "repos/{{owner}}/{{repo}}/actions/workflows/{WORKFLOW}/runs\
         ?head_sha={commit}&event=push&branch={BRANCH}"
    )
}

/// `gh api`'s path for the artifacts called `name` of `run`.
fn artifacts_path(run: &str, name: &str) -> String {
    format!("repos/{{owner}}/{{repo}}/actions/runs/{run}/artifacts?name={name}")
}

/// `gh`'s arguments that unpack the artifact `name` of `run` in `into`.
fn download_args<'a>(run: &'a str, name: &'a str, into: &'a str) -> [&'a str; 7] {
    ["run", "download", run, "--name", name, "--dir", into]
}

/// What [`fetch`] would do, for a dry run.
pub(super) fn plan(commit: &str, into: &Path) -> Vec<String> {
    let name = artifact_name(commit);
    vec![
        format!("gh api {}", runs_path(commit)),
        format!("gh api {}", artifacts_path("<run>", &name)),
        format!(
            "gh {}",
            download_args("<run>", &name, &into.to_string_lossy()).join(" ")
        ),
        format!(
            "check {} against musterd.sha256, and that its --version says {VERSION}",
            into.join("musterd").display()
        ),
    ]
}

/// Downloads the `musterd` that `main`'s CI built from `commit` into the directory `into`, which
/// it replaces, checks it, and returns its path. `gh` runs in `root`, the checkout.
pub(super) fn fetch(gh: &OsStr, root: &Path, commit: &str, into: &Path) -> anyhow::Result<PathBuf> {
    let name = artifact_name(commit);
    let run = green_run(&gh_json(gh, root, &runs_path(commit))?, commit)?;
    let id = run.to_string();
    artifact(&gh_json(gh, root, &artifacts_path(&id, &name))?, run, &name)?;

    match fs::remove_dir_all(into) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            return Err(error).with_context(|| format!("can't empty {}", into.display()));
        }
        _ => {}
    }
    let directory = into.to_str().context("the path isn't UTF-8")?;
    output(
        Command::new(gh)
            .current_dir(root)
            .args(download_args(&id, &name, directory)),
    )?;

    let binary = into.join("musterd");
    check_sum(&binary, &into.join("musterd.sha256"))?;
    // An artifact is a zip, which keeps no modes.
    make_executable(&binary)?;
    let version = output(Command::new(&binary).arg("--version"))
        .context("the musterd that CI built doesn't run on this machine")?;
    if version.trim() != VERSION {
        bail!(
            "the musterd that CI built says it is {:?}, and this commit's is {VERSION:?}",
            version.trim()
        );
    }
    Ok(binary)
}

/// The id of the successful run of the workflow for a push of `commit` to `main`, in the answer to
/// [`runs_path`]. The query asks for such runs only; each is checked all the same, since a pull
/// request's run, which anyone can start, must never count.
fn green_run(answer: &Value, commit: &str) -> Result<u64, Refusal> {
    let run = answer["workflow_runs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|run| {
            run["event"] == "push"
                && run["head_branch"] == BRANCH
                && run["head_sha"] == commit
                && run["path"] == format!(".github/workflows/{WORKFLOW}")
                && run["repository"]["full_name"].is_string()
                && run["head_repository"]["full_name"] == run["repository"]["full_name"]
        })
        .filter_map(|run| Some((run["id"].as_u64()?, run)))
        .max_by_key(|(id, _)| *id);
    let Some((id, run)) = run else {
        return Err(Refusal::NoRun {
            commit: commit.to_owned(),
        });
    };
    let text = |key: &str| run[key].as_str().unwrap_or("unknown").to_owned();
    if run["status"] != "completed" {
        return Err(Refusal::NotDone {
            run: id,
            status: text("status"),
        });
    }
    match text("conclusion").as_str() {
        "success" => Ok(id),
        "cancelled" => Err(Refusal::Cancelled { run: id }),
        conclusion => Err(Refusal::NotGreen {
            run: id,
            conclusion: conclusion.to_owned(),
        }),
    }
}

/// Whether `run` still has the artifact `name`, from the answer to [`artifacts_path`].
fn artifact(answer: &Value, run: u64, name: &str) -> Result<(), Refusal> {
    let mut found = answer["artifacts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|artifact| artifact["name"] == name)
        .peekable();
    let name = name.to_owned();
    if found.peek().is_none() {
        Err(Refusal::NoArtifact { run, name })
    } else if found.any(|artifact| artifact["expired"] == false) {
        Ok(())
    } else {
        Err(Refusal::Expired { run, name })
    }
}

/// Fails unless `file`'s SHA-256 is the one that `sum`, `shasum`'s output, begins with.
fn check_sum(file: &Path, sum: &Path) -> anyhow::Result<()> {
    let expected =
        fs::read_to_string(sum).with_context(|| format!("can't read {}", sum.display()))?;
    let actual = output(Command::new("shasum").args(["-a", "256"]).arg(file))?;
    let digest = |text: &str| text.split_whitespace().next().map(str::to_owned);
    match (digest(&expected), digest(&actual)) {
        (Some(expected), Some(actual)) if expected == actual => Ok(()),
        (expected, actual) => bail!(
            "{} isn't the file CI built: its SHA-256 is {}, and CI wrote {}",
            file.display(),
            actual.unwrap_or_default(),
            expected.unwrap_or_default()
        ),
    }
}

#[cfg(unix)]
fn make_executable(file: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(file, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("can't make {} executable", file.display()))
}

#[cfg(not(unix))]
fn make_executable(_file: &Path) -> anyhow::Result<()> {
    Ok(())
}

/// `gh api PATH`, run in `root`, as JSON.
fn gh_json(gh: &OsStr, root: &Path, path: &str) -> anyhow::Result<Value> {
    let answer = output(Command::new(gh).current_dir(root).args(["api", path]))?;
    serde_json::from_str(&answer).with_context(|| format!("gh api {path} didn't answer JSON"))
}

/// What `command` prints, or an error with what it said on stderr.
fn output(command: &mut Command) -> anyhow::Result<String> {
    let shown = super::Shown(command).to_string();
    let output = command
        .output()
        .with_context(|| format!("can't run {shown}"))?;
    if !output.status.success() {
        bail!(
            "{shown} failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    String::from_utf8(output.stdout).with_context(|| format!("{shown}: its output isn't UTF-8"))
}

#[cfg(all(test, unix))]
mod tests;
