//! `muster import FILE` creates the projects in one Muster export.

use std::fs::File;
use std::io::Read as _;
use std::path::PathBuf;

use muster_api::{ExportLine, MAX_IMPORT_BYTES};
use muster_core::ExitCode;

use super::Context;
use super::shared::{self, Host, repo};
use crate::cli::{ImportArgs, ImportFormat};
use crate::client::{ClientError, ImportFailed};
use crate::error::CliError;

#[derive(Debug, thiserror::Error)]
enum ImportFailure {
    #[error("import creates all projects named in the file. Leave out --project")]
    ExplicitProject,
    #[error("couldn't read {0}")]
    Read(PathBuf, #[source] std::io::Error),
    #[error("the file is over {MAX_IMPORT_BYTES} bytes")]
    TooLarge,
    #[error("the import may have committed. {0}")]
    Uncertain(String, #[source] ClientError),
    #[error("{0}. Nothing was imported, so sending the file again after a second is safe")]
    BusyNothingApplied(String, #[source] ClientError),
}

/// Imports a JSONL file and reports the counts and every omitted link.
///
/// # Errors
/// An explicit `--project` is bad input (exit 1). Reading the file or sending the
/// request can also fail, and the server can refuse the file.
pub fn run(ctx: &Context, args: &ImportArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(
    ctx: &Context,
    args: &ImportArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    if ctx.project.is_some() {
        return Err(CliError::command(
            ExitCode::BadInput,
            ImportFailure::ExplicitProject,
        ));
    }
    if args.from == ImportFormat::Beads {
        return Err(CliError::NotBuilt {
            command: "import --from beads",
        });
    }
    let mut bytes = Vec::new();
    let path = host.dir.join(&args.file);
    File::open(&path)
        .and_then(|f| {
            f.take(u64::try_from(MAX_IMPORT_BYTES).expect("16 MiB fits u64") + 1)
                .read_to_end(&mut bytes)
        })
        .map_err(|e| CliError::command(ExitCode::Internal, ImportFailure::Read(path, e)))?;
    if bytes.len() > MAX_IMPORT_BYTES {
        return Err(CliError::command(
            ExitCode::BadInput,
            ImportFailure::TooLarge,
        ));
    }
    let check = recovery(&bytes);
    let result = ctx.client.import(bytes);
    // A lost response may also have changed repository mappings.
    repo::forget(ctx, host);
    let report = result.map_err(|failed| {
        let ImportFailed { error, cut_off } = failed;
        match error.exit_code() {
            ExitCode::Unreachable => CliError::command(
                ExitCode::Unreachable,
                ImportFailure::Uncertain(check, error),
            ),
            // Busy applies nothing, but an earlier attempt of this call that was cut off
            // may have committed before it, so the busy answer doesn't say it didn't.
            ExitCode::Busy if cut_off => {
                let text = format!("The server was busy: {}. {check}", said(&error));
                CliError::command(ExitCode::Busy, ImportFailure::Uncertain(text, error))
            }
            ExitCode::Busy => {
                let text = said(&error);
                CliError::command(
                    ExitCode::Busy,
                    ImportFailure::BusyNothingApplied(text, error),
                )
            }
            _ => error.into(),
        }
    })?;
    host.emit(ctx.output, &report, |out| {
        writeln!(
            out,
            "Imported {} tasks, {} links and {} notes.",
            report.tasks, report.links, report.notes
        )?;
        for link in &report.skipped_links {
            writeln!(
                out,
                "Skipped {} {} {} (missing task in another project).",
                link.from, link.kind, link.to
            )?;
        }
        Ok(())
    })
}

/// What the server said, as the problem's `detail`.
fn said(error: &ClientError) -> String {
    match error {
        ClientError::Server(problem) => problem.detail().to_owned(),
        other => other.to_string(),
    }
}

fn recovery(bytes: &[u8]) -> String {
    let mut project = None;
    let retry = "If unsure, retry the file. Only one import can create its projects.";
    for raw in bytes.split_inclusive(|b| *b == b'\n') {
        match serde_json::from_slice::<ExportLine>(raw) {
            Ok(ExportLine::Task(t)) => {
                return format!(
                    "Run `muster show {}`. A new task with the file's title means the whole file landed. {retry}",
                    t.id
                );
            }
            Ok(ExportLine::Project(p)) if project.is_none() => project = Some(p.key),
            _ => (),
        }
    }
    project.map_or_else(|| retry.into(), |p| format!(
        "Run `muster project list`. If {p} is new, the whole file landed. An existing project would refuse the file. {retry}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::shared::testing::{Env, Rig};

    #[test]
    fn explicit_project_refuses_import_before_contacting_the_server() {
        let rig = Rig::behind_proxy();
        std::fs::write(
            rig.work().join("tasks.jsonl"),
            include_bytes!("../../../../tests/golden/export.jsonl"),
        )
        .unwrap();
        for args in [
            &["--project", "uwb", "import", "tasks.jsonl"][..],
            &["--json", "--project=uwb", "import", "tasks.jsonl"],
            &["import", "--project", "uwb", "tasks.jsonl"],
            &["--json", "import", "--project=uwb", "tasks.jsonl"],
            &["import", "tasks.jsonl", "--project", "uwb"],
            &["--json", "import", "tasks.jsonl", "--project=uwb"],
            &["import", "missing.jsonl", "--project=web"],
            &["import", "tasks.jsonl", "--from", "beads", "--project=web"],
        ] {
            let run = rig.run(args);
            assert_eq!(run.code(), ExitCode::BadInput, "{args:?}");
            let problem = run.problem();
            assert!(problem.detail().contains("--project"));
            assert!(problem.detail().contains("projects named in the file"));
            assert_eq!(run.stdout, "");
        }
        assert_eq!(rig.proxy().connections(), 0);
    }

    #[test]
    fn import_ignores_the_environment_and_repo_mapping() {
        let source = Rig::new();
        source.add_project("uwb");
        let id = source.create("uwb", "from the file");
        let file = source.run(&["export"]);
        for mapped in [false, true] {
            let dest = Rig::new();
            dest.add_project("web");
            let mut env = Env::default();
            if mapped {
                dest.init_repo(None);
                dest.run(&["project", "map", "web", "--path"]).out();
            } else {
                env.project = Some("web".to_owned());
            }
            std::fs::write(dest.work().join("tasks.jsonl"), file.out()).unwrap();
            dest.run_in(&["import", "tasks.jsonl"], "", &env).out();
            assert_eq!(dest.task(&id).title.as_str(), "from the file");
        }
    }

    #[test]
    fn import_a_compressed_export_then_refuse_the_whole_file_on_repeat() {
        let source = Rig::new();
        source.add_project("uwb");
        let id = source.create("uwb", "import test");
        source
            .run(&["edit", "uwb-1", "--body", &"x".repeat(6000)])
            .out();
        let claim = source.claim_as("worker", &id);
        let dest = Rig::behind_proxy();
        dest.proxy()
            .lose_answer(muster_testkit::proxy::Request::containing(
                "POST /v1/import?from=muster ",
            ));
        std::fs::write(
            dest.work().join("tasks.jsonl"),
            source.run(&["export"]).out(),
        )
        .unwrap();
        let args = ["import", "tasks.jsonl", "--from", "muster"];
        assert!(dest.run(&args).out().contains("Imported 1"));
        let lost = dest.proxy().lost_answers();
        assert_eq!(lost.len(), 1);
        assert!(lost[0].starts_with(b"HTTP/1.1 200 "));
        assert!(dest.task(&id).claim.is_none());
        assert_eq!(dest.task(&id).body.len(), 6000);
        let renew = dest.run(&[
            "--agent",
            "worker",
            "renew",
            "uwb-1",
            "--token",
            claim.token.expose(),
        ]);
        assert_eq!(renew.code(), ExitCode::LeaseLost);
        let again = dest.run(&args);
        assert_eq!(again.code(), ExitCode::BadInput);
        assert!(again.problem().detail().contains("project uwb"));
    }

    fn busy_rig(proxy: bool) -> Rig {
        let rig = if proxy {
            Rig::behind_proxy()
        } else {
            Rig::new()
        };
        std::fs::write(
            rig.work().join("tasks.jsonl"),
            include_bytes!("../../../../tests/golden/export.jsonl"),
        )
        .unwrap();
        rig.clock_behind_feed(true);
        rig
    }

    #[test]
    fn a_busy_import_with_nothing_cut_off_says_nothing_was_applied() {
        let rig = busy_rig(false);
        let run = rig.run(&["import", "tasks.jsonl"]);
        assert_eq!(run.code(), ExitCode::Busy);
        let detail = run.problem().detail().to_owned();
        assert!(detail.contains("Nothing was imported"), "{detail}");
        assert!(detail.contains("safe"), "{detail}");
        assert!(!detail.contains("may have committed"), "{detail}");
        // The clock guard's own words are still there.
        assert!(detail.contains("clock is behind"), "{detail}");
    }

    #[test]
    fn a_busy_import_after_a_cut_off_attempt_says_it_may_have_committed() {
        // `musterd` stopped mid-import: the first attempt reached it and got no answer, and
        // the restarted server refuses the retry as busy until its clock guard has read.
        let rig = busy_rig(true);
        rig.proxy()
            .lose_answer(muster_testkit::proxy::Request::containing(
                "POST /v1/import?from=muster ",
            ));
        let run = rig.run(&["import", "tasks.jsonl"]);
        assert_eq!(run.code(), ExitCode::Busy);
        let detail = run.problem().detail().to_owned();
        assert!(detail.contains("the import may have committed"), "{detail}");
        assert!(detail.contains("muster show uwb-"), "{detail}");
        assert!(detail.contains("clock is behind"), "{detail}");
    }
}
