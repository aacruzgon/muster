//! `muster import FILE` creates the projects in one Muster export, or one project from a Beads
//! file or a Markdown plan, which `musterd` converts.

use std::fs::File;
use std::io::Read as _;
use std::path::PathBuf;

use muster_api::{ExportLine, ImportFormat, MAX_IMPORT_BYTES, MAX_PLAN_BYTES};
use muster_core::{ExitCode, ProjectKey};

use super::Context;
use super::shared::{self, Host, repo};
use crate::cli::{self, ImportArgs};
use crate::client::{ClientError, ImportFailed, VersionError};
use crate::error::CliError;

#[derive(Debug, thiserror::Error)]
enum ImportFailure {
    #[error("import creates all projects named in the file. Leave out --project")]
    ExplicitProject,
    #[error(
        "the file names no Muster project. Name the one to create with --project; the \
         repository's mapping and MUSTER_PROJECT aren't used"
    )]
    NoProject,
    #[error("couldn't read {0}")]
    Read(PathBuf, #[source] std::io::Error),
    #[error("the file is over {0} bytes")]
    TooLarge(usize),
    #[error("the import may have committed ({why}). {check}")]
    Uncertain { why: String, check: String },
    #[error(
        "the import committed: the server answered with success, but this command couldn't \
         use the answer ({why}). Don't send the file again. Any links it skipped aren't \
         listed here"
    )]
    Committed { why: String },
    // Speaks for this command alone: an earlier one may have imported the file.
    #[error(
        "{why}. This command imported nothing, so sending the file again after a second is \
         safe. If an earlier import of this file may have committed, check first. {check}"
    )]
    Busy { why: String, check: String },
}

/// Imports a JSONL file and reports the counts and every omitted link.
///
/// # Errors
/// An explicit `--project` is bad input (exit 1) with a Muster export, and its absence is with
/// any other file. Reading the file or sending the
/// request can also fail, and the server can refuse the file.
pub fn run(ctx: &Context, args: &ImportArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(
    ctx: &Context,
    args: &ImportArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    let format = match args.from {
        cli::ImportFormat::Muster => ImportFormat::Muster,
        cli::ImportFormat::Beads => ImportFormat::Beads,
        cli::ImportFormat::Markdown => ImportFormat::Markdown,
    };
    let refused = match (format, &ctx.project) {
        (ImportFormat::Muster, Some(_)) => Some(ImportFailure::ExplicitProject),
        (ImportFormat::Beads | ImportFormat::Markdown, None) => Some(ImportFailure::NoProject),
        _ => None,
    };
    if let Some(why) = refused {
        return Err(CliError::command(ExitCode::BadInput, why));
    }
    let most = match format {
        ImportFormat::Markdown => MAX_PLAN_BYTES,
        ImportFormat::Muster | ImportFormat::Beads => MAX_IMPORT_BYTES,
    };
    let mut bytes = Vec::new();
    let path = host.dir.join(&args.file);
    File::open(&path)
        .and_then(|f| {
            f.take(u64::try_from(most).expect("16 MiB fits u64") + 1)
                .read_to_end(&mut bytes)
        })
        .map_err(|e| CliError::command(ExitCode::Internal, ImportFailure::Read(path, e)))?;
    if bytes.len() > most {
        return Err(CliError::command(
            ExitCode::BadInput,
            ImportFailure::TooLarge(most),
        ));
    }
    let check = match &ctx.project {
        Some(project) => recovery_of(Some(project)),
        None => recovery(&bytes),
    };
    let result = ctx.client.import(format, ctx.project.as_ref(), bytes);
    // A lost response may also have changed repository mappings.
    repo::forget(ctx, host);
    let report = result.map_err(|failed| failure(failed, check))?;
    host.emit(ctx.output, &report, |out| {
        writeln!(
            out,
            "Imported {} tasks, {} links, {} notes and {} procedure definitions.",
            report.tasks, report.links, report.notes, report.procedures
        )?;
        for link in &report.skipped_links {
            writeln!(
                out,
                "Skipped {} {} {} (missing task in another project).",
                link.from, link.kind, link.to
            )?;
        }
        for task in report.skipped_ranks.iter().take(0) {
            writeln!(
                out,
                "Left out the rank of {task} (the task it is under isn't imported)."
            )?;
        }
        for what in &report.left_out {
            writeln!(out, "Left out {what}.")?;
        }
        Ok(())
    })
}

/// What to say of an import that failed, with `check`, how to tell whether it committed.
fn failure(failed: ImportFailed, check: String) -> CliError {
    let ImportFailed {
        error,
        cut_off,
        status,
    } = failed;
    let code = error.exit_code();
    let succeeded = status.is_some_and(|s| (200..300).contains(&s));
    // `musterd` answers with success only once the import is in, and all its answers carry
    // the version headers: a success without them may be some other server's.
    let committed = succeeded
        && !matches!(
            error,
            ClientError::Version(VersionError::Missing { .. } | VersionError::Unreadable { .. })
        );
    // A 5xx that isn't `musterd`'s own problem, or one this CLI can't read, says nothing of
    // the import: a gateway answers 502 or 504 when `musterd` stops or stalls during one.
    let unexplained =
        status.is_some_and(|s| (500..600).contains(&s)) && !matches!(error, ClientError::Server(_));
    // No answer, and no attempt got as far as writing its request.
    let never_sent = !cut_off && matches!(error, ClientError::Unreachable { .. });
    let ours = match code {
        _ if committed => ImportFailure::Committed { why: why(&error) },
        ExitCode::Unreachable if !never_sent => ImportFailure::Uncertain {
            why: why(&error),
            check,
        },
        _ if unexplained => ImportFailure::Uncertain {
            why: why(&error),
            check,
        },
        // Each of these refuses one attempt and applies nothing, which says nothing of an
        // earlier attempt of this call that was cut off. A success that isn't known to be
        // `musterd`'s may be one too.
        ExitCode::Busy
        | ExitCode::VersionMismatch
        | ExitCode::Unauthorized
        | ExitCode::Internal
            if cut_off || succeeded =>
        {
            ImportFailure::Uncertain {
                why: why(&error),
                check,
            }
        }
        ExitCode::Busy => ImportFailure::Busy {
            why: why(&error),
            check,
        },
        _ => return error.into(),
    };
    CliError::command(code, ours)
}

/// The error in words: the server's `detail`, or the error and its causes.
fn why(error: &ClientError) -> String {
    if let ClientError::Server(problem) = error {
        return problem.detail().trim_end_matches('.').to_owned();
    }
    let mut why = error.to_string();
    let mut cause = std::error::Error::source(error);
    while let Some(e) = cause {
        why = format!("{why}: {e}");
        cause = e.source();
    }
    why
}

const RETRY: &str = "If unsure, retry the file. Only one import can create its projects.";

/// How to tell whether a Muster export landed.
fn recovery(bytes: &[u8]) -> String {
    let mut project = None;
    for raw in bytes.split_inclusive(|b| *b == b'\n') {
        match serde_json::from_slice::<ExportLine>(raw) {
            Ok(ExportLine::Task(t)) => {
                return format!(
                    "Run `muster show {}`. A new task with the file's title means the whole file landed. {RETRY}",
                    t.id
                );
            }
            Ok(ExportLine::Project(p)) if project.is_none() => project = Some(p.key),
            _ => (),
        }
    }
    recovery_of(project.as_ref())
}

/// How to tell whether a file landed that creates `project`.
fn recovery_of(project: Option<&ProjectKey>) -> String {
    project.map_or_else(|| RETRY.into(), |p| format!(
        "Run `muster project list`. If {p} is new, the whole file landed. An existing project would refuse the file. {RETRY}"))
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::{SocketAddr, TcpListener};

    use muster_api::Problem;
    use muster_testkit::net::RefusingPort;

    use super::*;
    use crate::commands::shared::testing::{Env, Rig};

    const BEADS: &str = include_str!("../../../../tests/fixtures/import/beads.jsonl");
    const PLAN: &str = include_str!("../../../../tests/fixtures/import/plan.md");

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
    fn a_file_that_names_no_project_needs_the_flag_and_only_the_flag_gives_it() {
        let rig = Rig::behind_proxy();
        rig.init_repo(None);
        std::fs::write(rig.work().join("plan.md"), PLAN).unwrap();
        let env = Env {
            project: Some("web".to_owned()),
            ..Env::default()
        };
        for from in ["beads", "markdown"] {
            let run = rig.run_in(&["import", "plan.md", "--from", from], "", &env);
            assert_eq!(run.code(), ExitCode::BadInput, "{from}");
            let problem = run.problem();
            assert!(problem.detail().contains("--project"), "{problem:?}");
            assert_eq!(run.stdout, "");
        }
        assert_eq!(rig.proxy().connections(), 0);
    }

    #[test]
    fn import_a_beads_file_and_a_plan_into_the_projects_named() {
        let rig = Rig::new();
        std::fs::write(rig.work().join("issues.jsonl"), BEADS).unwrap();
        std::fs::write(rig.work().join("plan.md"), PLAN).unwrap();
        let args = ["--project", "relay", "import", "issues.jsonl", "--from"];
        let run = rig.run(&[&args[..], &["beads"]].concat());
        let out = run.out();
        assert!(
            out.starts_with("Imported 10 tasks, 8 links, 1 notes and 0 procedure definitions.\n"),
            "{out}"
        );
        assert!(out.contains("\nLeft out 1 memories.\n"), "{out}");
        assert!(
            out.contains("\nLeft out line 1: rl-9x2's blocks dependency on rl-gone, which"),
            "{out}"
        );
        let bug = rig.task(&"relay-3".parse().unwrap());
        assert_eq!(bug.title.as_str(), "Relay drops frames under load");

        let args = ["import", "plan.md", "--from", "markdown", "--project=plan"];
        assert!(
            rig.run(&args)
                .out()
                .starts_with("Imported 10 tasks, 11 links,")
        );
        let again = rig.run(&args);
        assert_eq!(again.code(), ExitCode::BadInput);
        let detail = again.problem().detail().to_owned();
        assert!(detail.contains("project plan already exists"), "{detail}");

        // Read as the wrong format, a file is refused at its line.
        let args = ["import", "plan.md", "--from", "beads", "--project", "other"];
        let wrong = rig.run(&args);
        assert_eq!(wrong.code(), ExitCode::BadInput);
        let detail = wrong.problem().detail().to_owned();
        assert!(detail.contains("line 1: expected value"), "{detail}");
    }

    #[test]
    fn a_plan_over_its_limit_is_refused_before_contacting_the_server() {
        let rig = Rig::behind_proxy();
        std::fs::write(rig.work().join("plan.md"), "x".repeat(MAX_PLAN_BYTES + 1)).unwrap();
        let run = rig.run(&["import", "plan.md", "--from", "markdown", "--project=p"]);
        assert_eq!(run.code(), ExitCode::BadInput);
        assert!(run.problem().detail().contains("the file is over"));
        assert_eq!(rig.proxy().connections(), 0);
    }

    #[test]
    fn an_uncertain_import_of_a_plan_names_the_project_to_look_for() {
        let rig = Rig::new();
        std::fs::write(rig.work().join("plan.md"), PLAN).unwrap();
        rig.point_at(stand_in(answer(502, "", "oops")));
        let args = [
            "import",
            "plan.md",
            "--from",
            "markdown",
            "--project",
            "relay",
        ];
        let detail = rig.run(&args).problem().detail().to_owned();
        assert!(detail.contains("the import may have committed"), "{detail}");
        assert!(
            detail.contains("muster project list") && detail.contains("If relay is new"),
            "{detail}"
        );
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
        assert!(detail.contains("This command imported nothing"), "{detail}");
        assert!(detail.contains("safe"), "{detail}");
        assert!(
            !detail.contains("the import may have committed"),
            "{detail}"
        );
        assert!(!detail.contains("the server refused"), "{detail}");
        // The clock guard's own words are still there.
        assert!(detail.contains("clock is behind"), "{detail}");
    }

    #[test]
    fn a_busy_import_after_one_that_committed_speaks_only_for_itself() {
        // An earlier command imported the file, then `musterd` restarted.
        let rig = busy_rig(false);
        rig.clock_behind_feed(false);
        rig.run(&["import", "tasks.jsonl"]).out();
        rig.clock_behind_feed(true);
        let run = rig.run(&["import", "tasks.jsonl"]);
        assert_eq!(run.code(), ExitCode::Busy);
        let detail = run.problem().detail().to_owned();
        assert!(!detail.contains("Nothing was imported"), "{detail}");
        assert!(detail.contains("This command imported nothing"), "{detail}");
        assert!(
            detail.contains("If an earlier import of this file may have committed, check first"),
            "{detail}"
        );
        assert!(detail.contains("muster show uwb-"), "{detail}");
    }

    #[test]
    fn a_refusal_after_a_cut_off_attempt_says_it_may_have_committed() {
        for (status, code) in [
            (426, ExitCode::VersionMismatch),
            (401, ExitCode::Unauthorized),
            (500, ExitCode::Internal),
        ] {
            for cut_off in [false, true] {
                let failed = ImportFailed {
                    // As `musterd`'s own problem would be: an answer it explains.
                    error: ClientError::Server(Problem::new(code, "refused").unwrap()),
                    cut_off,
                    status: Some(status),
                };
                let problem = failure(failed, "Check.".to_owned()).problem();
                assert_eq!(problem.code(), code);
                assert_eq!(
                    problem.detail().contains("the import may have committed"),
                    cut_off,
                    "{}",
                    problem.detail()
                );
            }
        }
    }

    #[test]
    fn an_import_with_no_answer_says_it_may_have_committed_and_why() {
        let failed = ImportFailed {
            error: ClientError::Unreachable {
                server: "http://127.0.0.1:1".parse().unwrap(),
                deadline: std::time::Duration::from_secs(3),
                source: ureq::Error::ConnectionFailed,
            },
            cut_off: true,
            status: None,
        };
        let problem = failure(failed, "Check.".to_owned()).problem();
        assert_eq!(problem.code(), ExitCode::Unreachable);
        let cause = ureq::Error::ConnectionFailed.to_string();
        let detail = problem.detail();
        assert!(detail.contains("the import may have committed"), "{detail}");
        assert!(detail.contains(&cause), "{detail}");
    }

    #[test]
    fn an_import_with_nothing_sent_doesnt_say_it_may_have_committed() {
        let rig = Rig::new();
        std::fs::write(
            rig.work().join("tasks.jsonl"),
            include_bytes!("../../../../tests/golden/export.jsonl"),
        )
        .unwrap();
        let down = RefusingPort::hold();
        rig.point_at(down.addr());
        let run = rig.run(&["import", "tasks.jsonl"]);
        assert_eq!(run.code(), ExitCode::Unreachable);
        let detail = run.problem().detail().to_owned();
        assert!(detail.contains("no answer from"), "{detail}");
        assert!(!detail.contains("may have committed"), "{detail}");
        assert!(!detail.contains("muster show"), "{detail}");
    }

    #[test]
    fn a_503_or_a_gateway_answer_says_the_import_may_have_committed() {
        // Exit 6 from an answer: the request went out, whether or not one was cut off.
        let down = Problem::new(ExitCode::Unreachable, "database unavailable").unwrap();
        for error in [ClientError::Server(down), ClientError::Status(504)] {
            let failed = ImportFailed {
                error,
                cut_off: false,
                status: Some(503),
            };
            let problem = failure(failed, "Check.".to_owned()).problem();
            assert_eq!(problem.code(), ExitCode::Unreachable);
            let detail = problem.detail();
            assert!(detail.contains("the import may have committed"), "{detail}");
        }
    }

    /// Something that takes one request and gives `answer`, as it stands.
    fn stand_in(answer: String) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut length = 0;
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 2 {
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
                line.clear();
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            reader.get_mut().write_all(answer.as_bytes()).unwrap();
        });
        addr
    }

    #[test]
    fn a_success_answer_the_cli_cant_use_says_whether_the_import_committed() {
        let cli = env!("CARGO_PKG_VERSION");
        for (versions, code, says) in [
            // `musterd`'s own success: the import is in.
            (Some(("1", cli)), ExitCode::Internal, "the import committed"),
            (
                Some(("999", cli)),
                ExitCode::VersionMismatch,
                "the import committed",
            ),
            (
                Some(("1", "999.0.0")),
                ExitCode::VersionMismatch,
                "the import committed",
            ),
            // Not known to be `musterd`'s.
            (
                Some(("one", cli)),
                ExitCode::VersionMismatch,
                "the import may have committed",
            ),
            (
                None,
                ExitCode::VersionMismatch,
                "the import may have committed",
            ),
        ] {
            let headers = versions.map_or_else(String::new, |(api, min)| {
                format!("Muster-API-Version: {api}\r\nMuster-Min-CLI-Version: {min}\r\n")
            });
            let rig = Rig::new();
            std::fs::write(
                rig.work().join("tasks.jsonl"),
                include_bytes!("../../../../tests/golden/export.jsonl"),
            )
            .unwrap();
            rig.point_at(stand_in(format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n{headers}\r\n[]"
            )));
            let run = rig.run(&["import", "tasks.jsonl"]);
            assert_eq!(run.code(), code, "{versions:?}");
            assert_eq!(run.stdout, "");
            let detail = run.problem().detail().to_owned();
            assert!(detail.contains(says), "{versions:?}: {detail}");
            if says == "the import committed" {
                // The cause, and what the lost report would have listed.
                let cause = match code {
                    ExitCode::Internal => "isn't what the operation returns",
                    _ if versions == Some(("999", cli)) => "speaks API version 999",
                    _ => "999.0.0",
                };
                assert!(detail.contains(cause), "{versions:?}: {detail}");
                assert!(detail.contains("links it skipped"), "{detail}");
            }
        }
    }

    /// An import the stand-in answers with `answer`: its exit code and message.
    fn answered(answer: String) -> (ExitCode, String) {
        let rig = Rig::new();
        std::fs::write(
            rig.work().join("tasks.jsonl"),
            include_bytes!("../../../../tests/golden/export.jsonl"),
        )
        .unwrap();
        rig.point_at(stand_in(answer));
        let run = rig.run(&["import", "tasks.jsonl"]);
        assert_eq!(run.stdout, "");
        (run.code(), run.problem().detail().to_owned())
    }

    fn answer(status: u16, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
            body.len()
        )
    }

    /// A server from before the count of definitions committed the import all the same: its
    /// report is read and printed, and isn't taken for an answer the CLI can't use.
    #[test]
    fn an_older_servers_report_without_the_count_of_definitions_is_read() {
        let cli = env!("CARGO_PKG_VERSION");
        let headers = format!("Muster-API-Version: 1\r\nMuster-Min-CLI-Version: {cli}\r\n");
        let report = r#"{"tasks":2,"links":1,"notes":1,"skipped_links":[]}"#;
        let rig = Rig::new();
        std::fs::write(
            rig.work().join("tasks.jsonl"),
            include_bytes!("../../../../tests/golden/export.jsonl"),
        )
        .unwrap();
        rig.point_at(stand_in(answer(200, &headers, report)));
        assert_eq!(
            rig.run(&["import", "tasks.jsonl"]).out(),
            "Imported 2 tasks, 1 links, 1 notes and 0 procedure definitions.\n"
        );
    }

    /// Importing the other project's file later adds the link and not the rank, so both are said.
    #[test]
    fn a_rank_left_out_is_named_beside_its_link() {
        let cli = env!("CARGO_PKG_VERSION");
        let headers = format!("Muster-API-Version: 1\r\nMuster-Min-CLI-Version: {cli}\r\n");
        let report = r#"{"tasks":2,"links":1,"notes":1,"procedures":0,
            "skipped_links":[{"kind":"parent_of","from":"web-1","to":"uwb-2"}],
            "skipped_ranks":["uwb-2"]}"#;
        let rig = Rig::new();
        std::fs::write(
            rig.work().join("tasks.jsonl"),
            include_bytes!("../../../../tests/golden/export.jsonl"),
        )
        .unwrap();
        rig.point_at(stand_in(answer(200, &headers, report)));
        assert_eq!(
            rig.run(&["import", "tasks.jsonl"]).out(),
            "Imported 2 tasks, 1 links, 1 notes and 0 procedure definitions.\n\
             Skipped web-1 parent_of uwb-2 (missing task in another project).\n\
             Left out the rank of uwb-2 (the task it is under isn't imported).\n"
        );
    }

    #[test]
    fn a_5xx_that_isnt_musterds_own_says_the_import_may_have_committed() {
        let cli = env!("CARGO_PKG_VERSION");
        let ours = format!("Muster-API-Version: 1\r\nMuster-Min-CLI-Version: {cli}\r\n");
        let newer = format!("Muster-API-Version: 999\r\nMuster-Min-CLI-Version: {cli}\r\n");
        let zstd = format!("{ours}Content-Encoding: zstd\r\n");
        // A reverse proxy's own error page has no version headers.
        let mut cases: Vec<_> = [500, 502, 503, 504]
            .map(|status| (status, "", ExitCode::VersionMismatch))
            .into();
        cases.extend([
            (503, newer.as_str(), ExitCode::VersionMismatch),
            (503, zstd.as_str(), ExitCode::Internal),
            (500, ours.as_str(), ExitCode::Internal),
            (504, ours.as_str(), ExitCode::Unreachable),
        ]);
        for (status, headers, code) in cases {
            let (got, detail) = answered(answer(status, headers, "oops"));
            assert_eq!(got, code, "{status} {headers}: {detail}");
            assert!(
                detail.contains("the import may have committed"),
                "{status} {headers}: {detail}"
            );
            assert!(detail.contains("muster show uwb-"), "{detail}");
        }
        // Not a server's failure: nothing suggests the import ran.
        let (code, detail) = answered(answer(404, "", "oops"));
        assert_eq!(code, ExitCode::VersionMismatch);
        assert!(!detail.contains("may have committed"), "{detail}");
        // `musterd`'s own problem explains itself.
        let problem = Problem::new(ExitCode::Internal, "an invariant is broken").unwrap();
        let body = serde_json::to_string(&problem).unwrap();
        let (code, detail) = answered(answer(500, &ours, &body));
        assert_eq!(code, ExitCode::Internal);
        assert!(!detail.contains("may have committed"), "{detail}");
    }

    #[test]
    fn an_answer_the_cli_refuses_to_read_says_the_import_may_have_committed() {
        let headers = format!("X-Padding: {}\r\n", "a".repeat(100 * 1024));
        let (_, detail) = answered(answer(200, &headers, "{}"));
        assert!(detail.contains("the import may have committed"), "{detail}");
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
        assert!(!detail.contains("the server refused"), "{detail}");
    }
}
