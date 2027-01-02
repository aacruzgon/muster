//! `muster create`: a new task in the project.
//!
//! The project is the one command-line source that must be there: `--project`, the repo's
//! mapping or `MUSTER_PROJECT`. A task is never created in a project the CLI guessed.
//!
//! `--procedure NAME` starts a run of the project's procedure in the same write, its
//! `--evidence` typed by the procedure's latest version ([`evidence`]): a start the server
//! refuses creates no task.
//!
//! An epic put directly under a roadmap's root is a phase, and one without acceptance criteria a
//! standing phase, which is never the current one: the command says so, since it may not be meant.

use std::io::{self, Write};

use jiff::Timestamp;
use muster_api::{CreateTaskBody, CreatedTaskView};
use muster_core::{Evidence, Priority, TaskKind, Title};

use super::shared::{self, CommandError, Host, evidence, format, repo};
use super::{Context, Output, roadmap};
use crate::cli::{CreateArgs, KindArg};
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// Exit 1 for a refused title, body or link; what the request fails with.
pub fn run(ctx: &Context, args: &CreateArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(
    ctx: &Context,
    args: &CreateArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    let title = Title::new(args.title.as_str()).map_err(CommandError::Title)?;
    let priority = Priority::try_from(args.priority).map_err(CommandError::Priority)?;
    let body = host.text(args.body.as_deref())?.unwrap_or_default();
    let project = shared::project(ctx, host)?;
    let evidence = match &args.procedure {
        Some(name) => {
            let definition = evidence::definition(ctx, &project, name, None)?;
            evidence::typed(&evidence::start_rules(&definition), &args.evidence)?
        }
        None => Evidence::new(),
    };
    let body = CreateTaskBody {
        procedure: args.procedure.clone(),
        evidence,
        project,
        title,
        body,
        kind: kind(args.kind),
        priority,
        labels: args.label.iter().cloned().collect(),
        acceptance: args.acceptance.clone(),
        files: args.file.clone(),
        blocks: args.blocks.clone(),
        parent: args.parent.clone(),
    };
    let created: CreatedTaskView = shared::post(ctx, "/tasks", &body)?;
    host.emit(ctx.output, &created, |out| {
        format::done(out, "created", &created.task)
    })?;
    if ctx.output == Output::Human {
        // A warning that can't be written must not make a committed create fail.
        let _ = warn_similar(host.stderr, &created);
        if is_standing_phase(ctx, args, host) {
            let id = &created.task.id;
            let _ = writeln!(
                host.stderr,
                "{id} is {}\n  give it a gate: muster edit {id} --acceptance TEXT",
                roadmap::STANDING,
            );
        }
    }
    Ok(())
}

/// Whether the new task is a phase of a roadmap with no gate. Only an epic made under another and
/// without criteria can be, so nothing is asked of the server for any other. If the server doesn't
/// answer, nothing is said: the task is made.
fn is_standing_phase(ctx: &Context, args: &CreateArgs, host: &Host<'_>) -> bool {
    let Some(parent) = &args.parent else {
        return false;
    };
    args.kind == KindArg::Epic
        && args.acceptance.is_empty()
        && repo::fetch_projects(ctx, host, Timestamp::now())
            .is_ok_and(|projects| projects.iter().any(|p| p.roadmap.as_ref() == Some(parent)))
}

fn warn_similar(out: &mut dyn Write, created: &CreatedTaskView) -> io::Result<()> {
    let id = &created.task.id;
    for similar in &created.similar {
        let other = &similar.id;
        writeln!(
            out,
            "warning: {id} looks like {other} ({}): {}\n  inspect:        muster show {other}\n  the same work?  muster close {id} --duplicate-of {other}\n  related work?   muster link {id} relates_to {other}",
            similar.status,
            format::one_line(similar.title.as_str()),
        )?;
    }
    Ok(())
}

const fn kind(k: KindArg) -> TaskKind {
    match k {
        KindArg::Task => TaskKind::Task,
        KindArg::Bug => TaskKind::Bug,
        KindArg::Epic => TaskKind::Epic,
        KindArg::Chore => TaskKind::Chore,
        KindArg::Question => TaskKind::Question,
    }
}

#[cfg(test)]
mod tests {
    use muster_api::Growing;
    use muster_api::TaskView;
    use muster_core::{ExitCode, Status, TaskKind};

    use crate::commands::shared::testing::{Env, Rig};

    fn rig() -> Rig {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig
    }

    #[test]
    fn creates_a_task_with_every_field() {
        let rig = rig();
        rig.create("uwb", "the parent");
        rig.create("uwb", "the blocked");
        let t: TaskView = rig
            .run(&[
                "--json",
                "--project",
                "uwb",
                "create",
                "Fix the relay",
                "--body",
                "drops frames",
                "--kind",
                "bug",
                "-p",
                "0",
                "--label",
                "relay",
                "--label",
                "net",
                "--acceptance",
                "no drops",
                "--acceptance",
                "a test",
                "--file",
                "src/relay.rs",
                "--blocks",
                "uwb-2",
                "--parent",
                "uwb-1",
            ])
            .json();
        assert_eq!(t.id.to_string(), "uwb-3");
        assert_eq!(
            (t.kind, t.priority.get(), t.status),
            (
                Growing::Known(TaskKind::Bug),
                0,
                Growing::Known(Status::Open)
            )
        );
        assert_eq!(t.body, "drops frames");
        assert_eq!(
            t.labels.iter().map(String::as_str).collect::<Vec<_>>(),
            ["net", "relay"]
        );
        assert_eq!(t.acceptance, ["no drops", "a test"]);
        assert_eq!(t.files, ["src/relay.rs"]);
        let links = rig
            .run(&["--json", "show", "uwb-3"])
            .json::<muster_api::TaskDetail>()
            .links;
        assert_eq!(links.len(), 2, "{links:?}");
    }

    #[test]
    fn a_priority_out_of_range_is_bad_input_never_another_priority() {
        // clap refuses `-p 9`; behind it, the command refuses it too.
        let rig = rig();
        let args = crate::cli::CreateArgs {
            title: "t".to_owned(),
            body: None,
            kind: crate::cli::KindArg::Task,
            priority: 9,
            label: Vec::new(),
            acceptance: Vec::new(),
            file: Vec::new(),
            blocks: Vec::new(),
            parent: None,
            procedure: None,
            evidence: Vec::new(),
        };
        let env = Env {
            project: Some("uwb".to_owned()),
            ..Env::default()
        };
        let e = rig.execute_with(&env, |ctx, host| super::execute(ctx, &args, host));
        assert_eq!(e.unwrap_err().exit_code(), ExitCode::BadInput);
        let listed: muster_api::TaskList = rig.run(&["--json", "list"]).json();
        assert_eq!(listed.tasks.len(), 0);
    }

    #[test]
    fn a_body_of_dash_is_read_from_stdin() {
        let rig = rig();
        let out = rig.run_in(
            &["--json", "--project", "uwb", "create", "t", "--body", "-"],
            "line one\nline two\n",
            &Env::default(),
        );
        assert_eq!(out.json::<TaskView>().body, "line one\nline two\n");
    }

    #[test]
    fn prints_the_new_task_as_a_line() {
        let out = rig().run(&["--project", "uwb", "create", "First"]);
        assert_eq!(out.out(), "created uwb-1  p2  open  First\n");
        assert_eq!(out.stderr, "");
    }

    #[test]
    fn an_epic_under_the_root_with_no_criteria_is_said_to_be_a_standing_phase() {
        let rig = rig();
        let create = |args: &[&str]| {
            let words = ["--project", "uwb", "create"].iter().chain(args).copied();
            let made = rig.run(&words.collect::<Vec<_>>());
            made.out();
            made.stderr
        };
        rig.run(&["--project", "uwb", "roadmap", "init", "UWB"])
            .out();
        let upkeep = create(&["Upkeep", "--kind", "epic", "--parent", "uwb-1"]);
        assert!(upkeep.contains("uwb-2 is a standing phase"), "{upkeep}");
        assert!(
            upkeep.contains("muster edit uwb-2 --acceptance"),
            "{upkeep}"
        );
        // A phase with a gate, an epic below a phase, a task under the root and an epic under
        // nothing aren't.
        for args in [
            &[
                "Phase 1",
                "--kind",
                "epic",
                "--parent",
                "uwb-1",
                "--acceptance",
                "a",
            ][..],
            &["CI", "--kind", "epic", "--parent", "uwb-2"],
            &["A task", "--parent", "uwb-1"],
            &["Alone", "--kind", "epic"],
        ] {
            assert_eq!(create(args), "", "{args:?}");
        }
        // `--json` has one document, and nothing on stderr.
        let json = rig.run(&[
            "--json",
            "--project",
            "uwb",
            "create",
            "Later",
            "--kind",
            "epic",
            "--parent",
            "uwb-1",
        ]);
        assert_eq!(json.stderr, "");
    }

    #[test]
    fn without_a_project_it_fails_and_never_guesses() {
        let rig = rig();
        let out = rig.run(&["create", "orphan"]);
        assert_eq!(out.code(), ExitCode::BadInput);
        assert!(
            out.problem().detail().contains("project"),
            "{}",
            out.problem().detail()
        );
        // One project exists, and it is still not assumed.
        let listed: muster_api::TaskList = rig.run(&["--json", "list"]).json();
        assert_eq!(listed.tasks.len(), 0);
    }

    #[test]
    fn the_project_may_come_from_the_environment() {
        let rig = rig();
        let env = Env {
            project: Some("uwb".to_owned()),
            ..Env::default()
        };
        let t: TaskView = rig
            .run_in(&["--json", "create", "from env"], "", &env)
            .json();
        assert_eq!(t.id.to_string(), "uwb-1");
    }

    #[test]
    fn hidden_characters_in_a_similar_tasks_title_are_written_out() {
        let json = serde_json::json!({
            "schema": "muster.task/1", "id": "uwb-2", "title": "Relay", "body": "",
            "kind": "task", "priority": 2, "status": "open", "labels": [],
            "acceptance": [], "files": [], "claim_epoch": 0, "rev": 1,
            "created_at": "2026-11-24T00:00:00Z", "updated_at": "2026-11-24T00:00:00Z",
            "similar": [{"id": "uwb-1", "title": "Re\u{1b}[2J\u{202e}lay\nx", "status": "open"}]
        });
        let mut out = Vec::new();
        super::warn_similar(&mut out, &serde_json::from_value(json).unwrap()).unwrap();
        let said = String::from_utf8(out).unwrap();
        let first = "warning: uwb-2 looks like uwb-1 (open): Re\\u{1b}[2J\\u{202e}lay x\n";
        assert!(said.starts_with(first), "{said:?}");
    }

    #[test]
    fn a_refused_title_or_unknown_link_target_is_bad_input_or_not_found() {
        let rig = rig();
        for title in ["", "   "] {
            let out = rig.run(&["--project", "uwb", "create", title]);
            assert_eq!(out.code(), ExitCode::BadInput, "{title:?}");
        }
        let long = "x".repeat(201);
        assert_eq!(
            rig.run(&["--project", "uwb", "create", &long]).code(),
            ExitCode::BadInput
        );
        assert_eq!(
            rig.run(&["--project", "uwb", "create", "t", "--blocks", "uwb-9"])
                .code(),
            ExitCode::NotFound
        );
        assert_eq!(
            rig.run(&["--project", "nope", "create", "t"]).code(),
            ExitCode::NotFound
        );
    }
}
