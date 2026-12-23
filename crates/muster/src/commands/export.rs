//! `muster export`: projects, tasks (without claim tokens), edges and notes as JSONL
//! (roadmap **B1**).
//!
//! Calls `GET /v1/export` and writes one [`ExportLine`] JSON object per line to standard
//! output, whether or not `--json` is given, each as it arrives: the CLI holds one line at a
//! time, however large the database (GitHub #392). An empty database writes nothing and
//! exits 0. An export that breaks off after it started has written some lines and exits
//! non-zero (6), so a caller keeps the output only on exit 0.

use std::io::{self, Write as _};

use muster_api::ExportLine;

use super::Context;
use super::shared::{self, CommandError, Host};
use crate::client::NdjsonError;
use crate::error::CliError;

/// How much output is gathered before it is written: an export has a million lines at N4's
/// scale, and standard output, a line writer, would write each on its own.
const OUTPUT_BUFFER: usize = 64 * 1024;

/// Runs the command.
///
/// # Errors
/// An explicit `--project` is bad input (exit 1). Otherwise the request can fail
/// or the output write can fail (other than a broken pipe).
pub fn run(ctx: &Context) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, host))
}

pub(super) fn execute(ctx: &Context, host: &mut Host<'_>) -> Result<(), CliError> {
    // Only the flag asks for a narrower export. Ignore the repo mapping and MUSTER_PROJECT.
    if ctx.project.is_some() {
        return Err(CommandError::ProjectExportUnsupported.into());
    }
    let mut out = io::BufWriter::with_capacity(OUTPUT_BUFFER, &mut *host.stdout);
    let read = ctx
        .client
        .stream_ndjson::<ExportLine>("/export", &[], |line| writeln!(out, "{line}"));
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

#[cfg(test)]
mod tests {
    use muster_api::{ClaimResponse, ExportLine};
    use muster_core::ExitCode;

    use crate::commands::shared::testing::{Env, Rig};

    #[test]
    fn explicit_project_refuses_export_before_contacting_the_server() {
        let rig = Rig::behind_proxy();
        for args in [
            ["export", "--project", "uwb"],
            ["--json", "export", "--project=uwb"],
            ["--project", "uwb", "export"],
            ["--json", "--project=uwb", "export"],
        ] {
            let run = rig.run(&args);
            assert_eq!(run.code(), ExitCode::BadInput);
            assert!(
                run.problem()
                    .detail()
                    .contains("per-project export isn't built yet")
            );
            assert_eq!(run.stdout, "");
        }
        assert_eq!(rig.proxy().connections(), 0);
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
