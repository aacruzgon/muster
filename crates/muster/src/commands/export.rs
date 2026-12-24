//! `muster export`: projects, procedure definitions, tasks (without claim tokens), edges and
//! notes as JSONL (roadmap **B1**).
//!
//! Calls `GET /v1/export` and writes one [`ExportLine`] JSON object per line to standard
//! output, whether or not `--json` is given, each as it arrives: the CLI holds one line at a
//! time, however large the database (GitHub #392). An empty database writes nothing and
//! exits 0. An export that breaks off after it started has written some lines and exits
//! non-zero (6), so a caller keeps the output only on exit 0.
//!
//! **It asks for the procedure definitions** (`?procedures=true`), which an import of a task
//! that follows one needs. A server from before procedures refuses a parameter it doesn't know
//! as bad input (422), and is asked once more without that one: it has no definitions, so the
//! file lacks nothing (docs/procedures.md, "Export").
//!
//! **`--project P` writes one project**, small enough to import. Only the flag narrows it,
//! never the repository's mapping or `MUSTER_PROJECT`, so a plain `muster export` is always the
//! whole database. The retry keeps the project: a server that can't narrow an export refuses
//! it, where leaving it out would write everything.

use std::io::{self, Write as _};

use muster_api::ExportLine;

use muster_core::ExitCode;

use super::Context;
use super::shared::{self, CommandError, Host};
use crate::client::{ClientError, NdjsonError};
use crate::error::CliError;

/// How much output is gathered before it is written: an export has a million lines at N4's
/// scale, and standard output, a line writer, would write each on its own.
const OUTPUT_BUFFER: usize = 64 * 1024;

/// Runs the command.
///
/// # Errors
/// The request can fail (an unknown `--project` is exit 2, and one the server can't narrow
/// to is bad input), or the output write (other than a broken pipe).
pub fn run(ctx: &Context) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, host))
}

pub(super) fn execute(ctx: &Context, host: &mut Host<'_>) -> Result<(), CliError> {
    // Only the flag asks for a narrower export. Ignore the repo mapping and MUSTER_PROJECT.
    let project = ctx.project.as_ref().map(ToString::to_string);
    let project = project.as_deref().map(|key| ("project", key));
    let mut out = io::BufWriter::with_capacity(OUTPUT_BUFFER, &mut *host.stdout);
    let mut ask = |procedures: Option<(&'static str, &'static str)>| {
        let query: Vec<_> = procedures.into_iter().chain(project).collect();
        ctx.client
            .stream_ndjson::<ExportLine>("/export", &query, |line| writeln!(out, "{line}"))
    };
    let mut read = ask(Some(("procedures", "true")));
    if matches!(&read, Err(NdjsonError::Client(e)) if refused_as_bad_input(e)) {
        read = ask(None);
    }
    let written = out.flush();
    let output = match (read, written) {
        (Err(NdjsonError::Client(e)), _) => return Err(e.into()),
        (Err(NdjsonError::Each(e)), _) | (Ok(()), Err(e)) => e,
        (Ok(()), Ok(())) => return Ok(()),
    };
    if output.kind() == io::ErrorKind::BrokenPipe {
        return Ok(());
    }
    Err(CommandError::Output(output).into())
}

/// Whether the server refused the request itself: a `bad-input` problem (422), as it answers a
/// query parameter it doesn't know, and answers before any line. A server that knows
/// `procedures` never refuses it, so sending the request again without it hides no other error.
fn refused_as_bad_input(error: &ClientError) -> bool {
    matches!(error, ClientError::Server(problem)
        if problem.code() == ExitCode::BadInput && problem.status() == 422)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::{SocketAddr, TcpListener};
    use std::sync::mpsc;

    use muster_api::{ClaimResponse, ExportLine, Problem};
    use muster_core::ExitCode;

    use crate::commands::shared::testing::{Env, Rig};

    /// `uwb`, whose task 2 a definition, a run and a decision, and `web`, whose task blocks
    /// `uwb-1`.
    const TWO_PROJECTS: &str = r#"{"record":"project","key":"uwb","name":"UWB","repos":[],"next_number":3,"created_at":"2026-12-13T00:00:00Z"}
{"record":"project","key":"web","name":"Web","repos":[],"next_number":2,"created_at":"2026-12-13T00:00:00Z"}
{"record":"procedure","project":"uwb","name":"pr","version":2,"definition":{"name":"pr","step":[{"name":"build","kind":"work"}]},"defined_by":"mac:orch","defined_at":"2026-12-13T00:00:00Z"}
{"record":"task","schema":"muster.task/1","id":"uwb-1","title":"First","body":"","kind":"task","priority":2,"status":"open","labels":[],"acceptance":[],"files":[],"claim_epoch":0,"rev":1,"created_at":"2026-12-13T00:00:00Z","updated_at":"2026-12-13T00:00:00Z"}
{"record":"task","schema":"muster.task/1","id":"uwb-2","title":"Second","body":"","kind":"task","priority":2,"status":"open","labels":[],"acceptance":[],"files":[],"claim_epoch":0,"rev":1,"created_at":"2026-12-13T00:00:00Z","updated_at":"2026-12-13T00:00:00Z","procedure":{"name":"pr","version":2,"step":"build","since":"2026-12-13T00:00:00Z","round":1,"rounds":{"build":1},"heads":[],"start":{},"evidence":{},"authors":[],"breaches":0},"decisions":[{"n":1,"question":"Which?","options":[],"to":"person","by":"mac:w","at":"2026-12-13T00:00:00Z"}]}
{"record":"task","schema":"muster.task/1","id":"web-1","title":"Third","body":"","kind":"task","priority":2,"status":"open","labels":[],"acceptance":[],"files":[],"claim_epoch":0,"rev":1,"created_at":"2026-12-13T00:00:00Z","updated_at":"2026-12-13T00:00:00Z"}
{"record":"link","kind":"blocks","from":"web-1","to":"uwb-1"}
{"record":"note","task":"web-1","author":"mac:w","kind":"finding","body":"elsewhere","created_at":"2026-12-13T00:00:00Z"}
"#;

    fn two_projects() -> Rig {
        let rig = Rig::new();
        std::fs::write(rig.work().join("all.jsonl"), TWO_PROJECTS).unwrap();
        rig.run(&["import", "all.jsonl"]).out();
        rig
    }

    fn records(out: &str) -> Vec<String> {
        out.lines()
            .map(|line| {
                let line: serde_json::Value = serde_json::from_str(line).unwrap();
                line["record"].as_str().unwrap().to_owned()
            })
            .collect()
    }

    #[test]
    fn an_export_carries_definitions_runs_and_decisions_into_an_import() {
        let rig = two_projects();
        let whole = rig.run(&["export"]).out().to_owned();
        assert_eq!(
            records(&whole),
            [
                "project",
                "project",
                "procedure",
                "task",
                "task",
                "task",
                "link",
                "note"
            ]
        );
        let copy = Rig::new();
        std::fs::write(copy.work().join("all.jsonl"), &whole).unwrap();
        let out = copy.run(&["import", "all.jsonl"]).out().to_owned();
        assert!(
            out.contains("Imported 3 tasks, 1 links and 1 notes."),
            "{out}"
        );
        let timeless = |out: &str| -> Vec<serde_json::Value> {
            out.lines()
                .map(|line| {
                    let mut line: serde_json::Value = serde_json::from_str(line).unwrap();
                    if line["record"] != "note" {
                        line.as_object_mut().unwrap().remove("created_at");
                    }
                    line.as_object_mut().unwrap().remove("updated_at");
                    line
                })
                .collect()
        };
        let again = copy.run(&["export"]).out().to_owned();
        assert_eq!(timeless(&again), timeless(&whole));
        let task = &timeless(&again)[4];
        assert_eq!(task["procedure"]["version"], 2);
        assert_eq!(task["decisions"][0]["question"], "Which?");
    }

    #[test]
    fn the_project_flag_exports_one_project_and_every_link_that_touches_it() {
        let rig = two_projects();
        for args in [
            ["export", "--project", "uwb"],
            ["--json", "export", "--project=uwb"],
            ["--project", "uwb", "export"],
        ] {
            let run = rig.run(&args);
            let kinds = records(run.out());
            assert_eq!(kinds, ["project", "procedure", "task", "task", "link"]);
            assert!(!run.out().contains("Third"), "{}", run.stdout);
        }
        let web = rig.run(&["export", "--project", "web"]);
        assert_eq!(records(web.out()), ["project", "task", "link", "note"]);
        let unknown = rig.run(&["export", "--project", "gone"]);
        assert_eq!(unknown.code(), ExitCode::NotFound);
        assert_eq!(unknown.stdout, "");
    }

    /// A server that answers each request with the next of `answers`, a status and a body, and
    /// hands over the target each asked for.
    fn stand_in(answers: Vec<(u16, String)>) -> (SocketAddr, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (asked, targets) = mpsc::channel();
        std::thread::spawn(move || {
            for (status, body) in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    assert!(reader.read_line(&mut head).unwrap() > 0, "{head}");
                }
                let target = head.split(' ').nth(1).unwrap().to_owned();
                asked.send(target).unwrap();
                let answer = format!(
                    "HTTP/1.1 {status} X\r\nConnection: close\r\nMuster-API-Version: 1\r\n\
                     Muster-Min-CLI-Version: 0.1.0\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(answer.as_bytes()).unwrap();
            }
        });
        (addr, targets)
    }

    fn problem(code: ExitCode) -> (u16, String) {
        let problem = Problem::new(code, "no such parameter").unwrap();
        (problem.status(), serde_json::to_string(&problem).unwrap())
    }

    /// The parameter is dropped only for a server that refuses it as bad input, once, and the
    /// project never is.
    #[test]
    fn a_server_from_before_procedures_is_asked_again_without_them_and_never_without_the_project() {
        let line = TWO_PROJECTS.lines().next().unwrap();
        let old = || problem(ExitCode::BadInput);
        let whole = (200, format!("{line}\n"));
        let asked = |answers: Vec<(u16, String)>, args: &[&str]| {
            let rig = Rig::new();
            let (addr, targets) = stand_in(answers);
            rig.point_at(addr);
            let run = rig.run(args);
            (run, targets.try_iter().collect::<Vec<_>>())
        };
        let (run, targets) = asked(vec![old(), whole.clone()], &["export"]);
        assert_eq!(run.out(), whole.1);
        assert_eq!(targets, ["/v1/export?procedures=true", "/v1/export"]);

        let project = ["export", "--project", "uwb"];
        let (run, targets) = asked(vec![old(), old()], &project);
        assert_eq!((run.code(), run.stdout.as_str()), (ExitCode::BadInput, ""));
        assert_eq!(
            targets,
            [
                "/v1/export?procedures=true&project=uwb",
                "/v1/export?project=uwb"
            ]
        );

        let missing = vec![problem(ExitCode::NotFound)];
        let (run, targets) = asked(missing, &project);
        assert_eq!(run.code(), ExitCode::NotFound);
        assert_eq!(targets.len(), 1, "{targets:?}");
    }

    #[test]
    fn environment_and_repo_mapping_still_export_every_project() {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.add_project("web");
        let env = Env {
            project: Some("uwb".to_owned()),
            ..Env::default()
        };
        assert_eq!(rig.run_in(&["export"], "", &env).out().lines().count(), 2);

        rig.init_repo(None);
        rig.run(&["project", "map", "uwb", "--path"]).out();
        assert_eq!(rig.run(&["export"]).out().lines().count(), 2);
    }

    #[test]
    fn empty_store_prints_nothing_and_exits_0() {
        let rig = Rig::new();
        assert_eq!(rig.run(&["export"]).out(), "");
        assert_eq!(rig.run(&["--json", "export"]).out(), "");
    }

    #[test]
    fn exports_projects_tasks_links_and_notes_without_claim_tokens() {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.create("uwb", "First");
        rig.create("uwb", "Second");
        let claim: ClaimResponse = rig
            .run(&["--json", "--agent", "w-1", "claim", "uwb-1"])
            .json();
        let token = claim.token.expose().to_owned();
        rig.run(&["link", "uwb-1", "blocks", "uwb-2"]).out();
        rig.run_in(
            &["note", "uwb-1", "--kind", "finding"],
            "a finding",
            &Env::default(),
        )
        .out();

        let plain_run = rig.run(&["export"]);
        let json_run = rig.run(&["--json", "export"]);
        let plain = plain_run.out();
        let json = json_run.out();
        assert_eq!(plain, json);
        assert!(!plain.contains(&token), "claim token leaked: {plain}");

        let parsed: Vec<ExportLine> = plain
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(parsed.len(), 5, "{parsed:?}");
        assert!(matches!(parsed[0], ExportLine::Project(_)));
        assert!(matches!(parsed[1], ExportLine::Task(_)));
        assert!(matches!(parsed[2], ExportLine::Task(_)));
        assert!(matches!(parsed[3], ExportLine::Link(_)));
        assert!(matches!(parsed[4], ExportLine::Note(_)));
    }

    #[test]
    fn preserves_unknown_fields_and_rejects_corrupt_ndjson() {
        use crate::client::Client;
        use crate::config::MachineToken;
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::net::{Ipv4Addr, TcpListener};

        fn stub_server(body: &'static str) -> String {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 {
                        if line == "\r\n" {
                            break;
                        }
                        line.clear();
                    }
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/x-ndjson\r\n\
                         Muster-API-Version: 1\r\nMuster-Min-CLI-Version: 0.1.0\r\n\
                         Content-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            });
            url
        }

        let extra_line = concat!(
            r#"{"record":"link","kind":"blocks","from":"uwb-1","to":"uwb-2","future_field":42}"#,
            "\n",
            r#"{"record":"future","payload":42}"#
        );
        let ok_url = stub_server(extra_line);
        let client = Client::new(
            ok_url.parse().unwrap(),
            MachineToken::from_text_for_test("tok"),
            "mac:w1".parse().unwrap(),
            None,
        );
        let mut lines = Vec::new();
        client
            .stream_ndjson::<ExportLine>("/export", &[], |line| {
                lines.push(line.to_owned());
                Ok(())
            })
            .unwrap();
        assert_eq!(lines, extra_line.lines().collect::<Vec<_>>());

        let bad_url = stub_server("{\"record\":\"link\"}\n");
        let client = Client::new(
            bad_url.parse().unwrap(),
            MachineToken::from_text_for_test("tok"),
            "mac:w1".parse().unwrap(),
            None,
        );
        let err = client
            .stream_ndjson::<ExportLine>("/export", &[], |_| Ok(()))
            .unwrap_err();
        let crate::client::NdjsonError::Client(err) = err else {
            panic!("{err:?}");
        };
        assert_eq!(err.exit_code(), ExitCode::Internal);
    }
}
