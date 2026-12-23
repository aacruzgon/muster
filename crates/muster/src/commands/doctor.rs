//! `muster doctor`: server health and diagnostics from the CLI's own host.

use std::io::{self, Write};
use std::net::IpAddr;
use std::path::Path;
use std::process::Command;

use jiff::Timestamp;
use muster_api::{CheckLevel, DoctorReport, Growing, ServerStatus};
use muster_core::ExitCode;
pub use muster_core::doctor::CLOCK_SKEW_TOLERANCE;

use super::shared::{self, Host};
use super::{Context, Output};
use crate::client::ClientError;
use crate::config::ServerUrl;
use crate::error::CliError;

const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Runs the reachability and server health checks.
///
/// # Errors
/// The client's connection, authorization or version error, or exit 1 if a reported
/// check failed. Warnings are printed with a successful exit.
pub fn run(ctx: &Context) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, host))
}

#[derive(Debug)]
struct LocalCheck {
    check: &'static str,
    level: CheckLevel,
    detail: String,
}

fn execute(ctx: &Context, host: &mut Host<'_>) -> Result<(), CliError> {
    let before = Timestamp::now();
    let status = match shared::get::<ServerStatus>(ctx, "/status", &[]) {
        Ok(status) => Some(status),
        Err(error @ CliError::Client(ClientError::Unreachable { .. })) => {
            let Some(detail) = down_server(ctx.server()) else {
                return Err(error);
            };
            return Err(CliError::command(
                ExitCode::Unreachable,
                io::Error::other(detail),
            ));
        }
        // A database outage makes /status fail even while the HTTP server can
        // explain it through /doctor.
        Err(CliError::Client(ClientError::Server(problem)))
            if problem.code() == ExitCode::Unreachable =>
        {
            None
        }
        Err(error) => return Err(error),
    };
    let after = Timestamp::now();
    let server = shared::get::<DoctorReport>(ctx, "/doctor", &[])?;
    let mut local_checks = Vec::new();
    if let Some(status) = status {
        local_checks.push(LocalCheck {
            check: "server",
            level: CheckLevel::Ok,
            detail: format!(
                "musterd {}, API v{}, schema {}, SurrealDB {}, CLI {} (minimum {})",
                status.server_version,
                status.api_version,
                status.schema_version,
                status.surrealdb_version,
                CLI_VERSION,
                status.min_cli_version,
            ),
        });
        local_checks.push(clock_skew(status.now, before, after));
    } else {
        local_checks.push(LocalCheck {
            check: "server",
            level: CheckLevel::Ok,
            detail: format!("musterd answered the doctor request (CLI {CLI_VERSION})"),
        });
    }
    host.emit(ctx.output, &server, |out| {
        human(out, &server, &local_checks)
    })?;
    if ctx.output == Output::Json {
        for local in &local_checks {
            if local.level == CheckLevel::Warn {
                let _ = writeln!(
                    io::stderr().lock(),
                    "warn {}: {}",
                    local.check,
                    local.detail
                );
            }
        }
    }
    if server
        .checks
        .iter()
        .any(|check| check.level == CheckLevel::Fail)
    {
        return Err(CliError::command(
            ExitCode::BadInput,
            io::Error::other("a doctor check failed"),
        ));
    }
    Ok(())
}

fn clock_skew(server: Timestamp, before: Timestamp, after: Timestamp) -> LocalCheck {
    let tolerance = CLOCK_SKEW_TOLERANCE;
    let lower = server.duration_since(after);
    let upper = server.duration_since(before);
    let (level, detail) = if lower > tolerance {
        (
            CheckLevel::Warn,
            format!("server clock is at least {lower} ahead"),
        )
    } else if upper < -tolerance {
        (
            CheckLevel::Warn,
            format!("server clock is at least {} behind", -upper),
        )
    } else {
        (
            CheckLevel::Ok,
            format!(
                "server clock is within {} s of the CLI clock",
                tolerance.as_secs()
            ),
        )
    };
    LocalCheck {
        check: "clock_skew",
        level,
        detail,
    }
}

fn human(
    out: &mut dyn Write,
    server: &DoctorReport,
    local_checks: &[LocalCheck],
) -> io::Result<()> {
    fn line(out: &mut dyn Write, level: CheckLevel, name: &str, detail: &str) -> io::Result<()> {
        let level = match level {
            CheckLevel::Ok => "ok",
            CheckLevel::Warn => "warn",
            CheckLevel::Fail => "fail",
        };
        writeln!(out, "{level:<4} {name}: {detail}")
    }

    for check in local_checks {
        line(out, check.level, check.check, &check.detail)?;
    }
    for check in &server.checks {
        let name = match &check.check {
            Growing::Unknown(name) => format!("{name} (unknown)"),
            known @ Growing::Known(_) => known.to_string(),
        };
        line(out, check.level, &name, &check.detail)?;
    }
    Ok(())
}

fn command(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
}

/// Whether `server` is this host: `local` mode's Unix socket, loopback, or one of this
/// host's own addresses or names.
fn is_local(server: &ServerUrl) -> bool {
    if server.socket_path().is_some() {
        return true;
    }
    let Some(host) = server
        .as_str()
        .strip_prefix("http://")
        .and_then(|authority| {
            if let Some(ipv6) = authority.strip_prefix('[') {
                ipv6.split_once(']').map(|(host, _)| host)
            } else {
                authority.split(':').next()
            }
        })
    else {
        return false;
    };

    if host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
        return true;
    }
    if host.parse::<IpAddr>().is_ok() {
        return command("hostname", &["-I"])
            .is_some_and(|names| names.split_whitespace().any(|ip| ip == host));
    }
    [command("hostname", &[]), command("hostname", &["-f"])]
        .into_iter()
        .flatten()
        .any(|name| {
            name.trim()
                .trim_end_matches('.')
                .eq_ignore_ascii_case(host.trim_end_matches('.'))
        })
}

fn down_server(server: &ServerUrl) -> Option<String> {
    if !cfg!(target_os = "linux") || !Path::new("/run/systemd/system").is_dir() || !is_local(server)
    {
        return None;
    }
    let unit = command(
        "systemctl",
        &[
            "--user",
            "show",
            "musterd",
            "-p",
            "SubState",
            "-p",
            "ExecMainStatus",
            "-p",
            "InvocationID",
        ],
    )?;
    let diagnosis = startup_diagnosis(&unit)?;
    if diagnosis == StartupDiagnosis::Credentials {
        return Some("musterd is restarting with status 243/CREDENTIALS and cannot read ~/.config/muster/musterd.pass".to_owned());
    }
    let invocation = property(&unit, "InvocationID").filter(|value| !value.is_empty());
    let journal = invocation
        .and_then(|invocation| {
            command(
                "journalctl",
                &[
                    "--user",
                    "--unit=musterd",
                    "--boot",
                    "--no-pager",
                    "--output=cat",
                    &format!("_SYSTEMD_INVOCATION_ID={invocation}"),
                ],
            )
        })
        .unwrap_or_default();
    let report = drift_details(&journal);
    Some(if report.is_empty() {
        "musterd failed with status 78; see journalctl --user -u musterd for its startup error"
            .to_owned()
    } else {
        format!(
            "musterd found the schema drifted (status 78): {}",
            report.join("; ")
        )
    })
}

#[derive(Debug, PartialEq, Eq)]
enum StartupDiagnosis {
    Config,
    Credentials,
}

fn property<'a>(output: &'a str, key: &str) -> Option<&'a str> {
    output
        .lines()
        .filter_map(|line| line.split_once('='))
        .find_map(|(name, value)| (name == key).then_some(value))
}

fn startup_diagnosis(output: &str) -> Option<StartupDiagnosis> {
    match (
        property(output, "SubState")?,
        property(output, "ExecMainStatus")?,
    ) {
        ("failed", "78") => Some(StartupDiagnosis::Config),
        ("auto-restart", "243") => Some(StartupDiagnosis::Credentials),
        _ => None,
    }
}

fn drift_details(journal: &str) -> Vec<String> {
    journal
        .lines()
        .filter_map(|line| {
            let value = serde_json::from_str::<serde_json::Value>(line).ok()?;
            let fields = value.get("fields")?;
            (fields.get("message")?.as_str()? == "schema drift")
                .then(|| fields.get("difference")?.as_str().map(str::to_owned))
                .flatten()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use jiff::SignedDuration;

    use super::*;

    #[test]
    fn a_unix_socket_and_loopback_are_this_host() {
        let local = |server: &str| is_local(&server.parse().unwrap());
        if cfg!(unix) {
            assert!(local("/home/me/.local/state/musterd/api/musterd.sock"));
        }
        assert!(local("http://127.0.0.1:7070"));
        assert!(local("http://localhost:7070"));
    }

    #[test]
    fn unknown_checks_are_marked_in_human_output_and_kept_in_json() {
        let wire = serde_json::json!({
            "checks": [{"check": "future_probe", "level": "warn", "detail": "new detail"}]
        });
        let report: DoctorReport = serde_json::from_value(wire.clone()).unwrap();
        let mut rendered = Vec::new();
        human(&mut rendered, &report, &[]).unwrap();
        assert_eq!(
            String::from_utf8(rendered).unwrap(),
            "warn future_probe (unknown): new detail\n"
        );
        assert_eq!(
            serde_json::to_value(report).unwrap()["checks"],
            wire["checks"]
        );
    }

    #[test]
    fn skew_warns_strictly_outside_two_seconds_allowing_for_transport() {
        let client: Timestamp = "2026-12-09T00:00:00Z".parse().unwrap();
        let after = client + SignedDuration::from_millis(100);
        for (milliseconds, level) in [
            (-2001, CheckLevel::Warn),
            (-2000, CheckLevel::Ok),
            (2100, CheckLevel::Ok),
            (2101, CheckLevel::Warn),
        ] {
            assert_eq!(
                clock_skew(
                    client + SignedDuration::from_millis(milliseconds),
                    client,
                    after
                )
                .level,
                level
            );
        }
    }

    #[test]
    fn status_and_current_invocation_logs_explain_startup_failures() {
        assert_eq!(
            startup_diagnosis("ExecMainStatus=78\nSubState=failed\n"),
            Some(StartupDiagnosis::Config)
        );
        assert_eq!(
            startup_diagnosis("SubState=auto-restart\nExecMainStatus=243\n"),
            Some(StartupDiagnosis::Credentials)
        );
        assert_eq!(
            startup_diagnosis("SubState=running\nExecMainStatus=243\n"),
            None
        );
        assert_eq!(
            drift_details(concat!(
                "{\"fields\":{\"message\":\"schema drift\",\"difference\":\"missing task_status\"}}\n",
                "{\"fields\":{\"message\":\"musterd can't serve\",\"status\":78}}\n",
            )),
            ["missing task_status"]
        );
    }
}
