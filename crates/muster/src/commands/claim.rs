//! `muster claim [ID]`: claim a task, or the top ready one, and print the claim token.
//!
//! The token is the answer: it is printed here and nowhere else, and the claimer keeps it
//! (`rex-agent` stores it in the run's `meta.json`). A claim with no id takes the top
//! ready task of the project when one is named, else of every project; exit 2 means
//! nothing is ready.
//!
//! With `--token-socket M` the token is written to a socket instead, never on standard
//! output, which shows [`ON_SOCKET`] in its place. The socket was handed over while the
//! command line was parsed, before the claim's connection was made
//! (`token_fd.rs`). If the token can't be written there once the claim is made, a
//! new claim is released, since nobody holds its token, and the command fails (exit 1):
//! there is never a fall back to standard output.

use std::io;

use jiff::Timestamp;
use muster_api::{ClaimBody, ClaimResponse, NextClaimBody, ReleaseBody, TaskView};
use muster_core::{ClaimEpoch, ClaimMode, Lease, NoteKind, Repeat, TaskId};
use serde::Serialize;

use super::Context;
use super::shared::{self, Host, format};
use crate::cli::ClaimArgs;
use crate::error::CliError;
use crate::token_fd::TokenSocket;

/// What the output shows for the token when `--token-socket` carried it: in `token`
/// with `--json`, and on the `token:` line otherwise.
pub const ON_SOCKET: &str = "<on socket>";

/// The note a claim released because its token couldn't be delivered is released with.
const RELEASE_NOTE: &str = "`muster claim --token-socket` released this claim: its token couldn't be written to the caller's socket.";

/// Runs the command.
///
/// # Errors
/// What the request fails with: exit 3 when someone else holds the task, exit 2 when it
/// doesn't exist or nothing is ready. With `--token-socket`, exit 1 when the token can't
/// be written to the socket.
pub fn run(ctx: &Context, args: &ClaimArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(
    ctx: &Context,
    args: &ClaimArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    // Fail closed: a `--token-socket` with no socket handed over would print the token.
    if let (Some(m), None) = (args.token_socket, &args.token_out) {
        return Err(CliError::command(
            muster_core::ExitCode::BadInput,
            NoSocket(m),
        ));
    }
    let claimed: ClaimResponse = match &args.id {
        Some(id) => shared::post(
            ctx,
            &shared::task_path(id, "/claim"),
            &ClaimBody { lease: args.lease },
        )?,
        None => shared::post(
            ctx,
            "/claims",
            &NextClaimBody {
                project: shared::optional_project(ctx, host)?,
                labels: std::collections::BTreeSet::new(),
                lease: args.lease,
                by: None,
            },
        )?,
    };
    let Some(socket) = &args.token_out else {
        return host.emit(ctx.output, &claimed, |out| format::claimed(out, &claimed));
    };
    if let Err(e) = socket.deliver(&claimed.token) {
        return Err(undelivered(ctx, &claimed, socket, &e));
    }
    host.emit(ctx.output, &OnSocket::of(&claimed), |out| {
        format::claimed_showing(out, &claimed, ON_SOCKET)
    })
}

/// A claim's answer as `--json` prints it with `--token-socket`: [`ClaimResponse`]'s
/// fields in its order, [`ON_SOCKET`] in place of the token.
#[derive(Debug, Serialize)]
struct OnSocket<'a> {
    task: &'a TaskId,
    token: &'static str,
    epoch: &'a ClaimEpoch,
    lease_until: &'a Timestamp,
    lease: &'a Lease,
    mode: &'a ClaimMode,
    repeat: &'a Repeat,
}

impl<'a> OnSocket<'a> {
    fn of(c: &'a ClaimResponse) -> Self {
        let ClaimResponse {
            task,
            token: _,
            epoch,
            lease_until,
            lease,
            mode,
            repeat,
        } = c;
        Self {
            task,
            token: ON_SOCKET,
            epoch,
            lease_until,
            lease,
            mode,
            repeat,
        }
    }
}

/// The error for a claim whose token couldn't be written to `socket`, once a new claim
/// is released. A claim that was already the caller's isn't: it held the token before,
/// and releasing it would end the claim it works under.
fn undelivered(
    ctx: &Context,
    claimed: &ClaimResponse,
    socket: &TokenSocket,
    e: &io::Error,
) -> CliError {
    let (task, fd, kind) = (claimed.task.clone(), socket.sent_over(), e.kind());
    let lease_until = claimed.lease_until;
    let error = match claimed.repeat {
        Repeat::AlreadyYours => Undelivered::AlreadyYours {
            task,
            fd,
            kind,
            lease_until,
        },
        Repeat::New => {
            let body = ReleaseBody {
                token: claimed.token.clone(),
                note: Some(RELEASE_NOTE.to_owned()),
                note_kind: NoteKind::Progress,
            };
            match shared::post::<_, TaskView>(ctx, &shared::task_path(&task, "/release"), &body) {
                Ok(_) => Undelivered::Released { task, fd, kind },
                Err(release) => Undelivered::Stands {
                    task,
                    fd,
                    kind,
                    lease_until,
                    release: release.problem().detail().to_owned(),
                },
            }
        }
    };
    CliError::command(muster_core::ExitCode::BadInput, error)
}

/// `--token-socket` given, and no socket handed over: only a command line that
/// `Cli::parse_with_claim` didn't parse can be so, and nothing is claimed.
#[derive(Debug, thiserror::Error)]
#[error("--token-socket {0}: no socket was handed over, so nothing is claimed")]
struct NoSocket(i32);

/// Why `claim --token-socket` failed once the claim was made. None of them carries the
/// token.
#[derive(Debug, thiserror::Error)]
enum Undelivered {
    /// A new claim, released.
    #[error(
        "claimed {task}, but its token couldn't be written to the socket sent over \
         descriptor {fd} ({kind}), so the claim was released"
    )]
    Released {
        task: TaskId,
        fd: i32,
        kind: io::ErrorKind,
    },
    /// A new claim whose release failed too.
    #[error(
        "claimed {task}, but its token couldn't be written to the socket sent over \
         descriptor {fd} ({kind}), and releasing the claim failed ({release}): it stands \
         until {lease_until}, and only `muster claim {task} --token-socket M` by this agent \
         gives its token again"
    )]
    Stands {
        task: TaskId,
        fd: i32,
        kind: io::ErrorKind,
        lease_until: Timestamp,
        release: String,
    },
    /// The caller's own claim, renewed and left as it is.
    #[error(
        "{task} was already yours, but its token couldn't be written to the socket sent \
         over descriptor {fd} ({kind}); the claim stands until {lease_until}, and \
         `muster claim {task} --token-socket M` by this agent gives its token again"
    )]
    AlreadyYours {
        task: TaskId,
        fd: i32,
        kind: io::ErrorKind,
        lease_until: Timestamp,
    },
}

#[cfg(test)]
mod tests {
    use muster_api::ClaimResponse;
    use muster_core::{ClaimMode, ExitCode, Repeat, Status};

    use crate::commands::shared::testing::Rig;

    fn rig() -> Rig {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.create("uwb", "first");
        rig.create("uwb", "second");
        rig
    }

    #[test]
    fn claims_the_named_task_and_prints_the_token_once() {
        let rig = rig();
        let c: ClaimResponse = rig
            .run(&["--json", "claim", "uwb-2", "--lease", "30m"])
            .json();
        assert_eq!(c.task.to_string(), "uwb-2");
        assert_eq!(
            (c.mode, c.repeat, c.epoch.get()),
            (ClaimMode::Fresh, Repeat::New, 1)
        );
        assert_eq!(c.token.expose().len(), 64);
        assert!(
            c.lease_until.to_string().starts_with("2026-11-24T00:30:00"),
            "{}",
            c.lease_until
        );
        assert_eq!(rig.task(&c.task).status, Status::InProgress);
    }

    #[test]
    fn human_output_gives_the_token_on_a_line_of_its_own() {
        let rig = rig();
        let out = rig.run(&["claim", "uwb-1"]);
        let lines: Vec<&str> = out.out().lines().collect();
        assert!(
            lines[0].starts_with("claimed uwb-1 until 2026-11-24T00:15:00"),
            "{lines:?}"
        );
        assert!(lines[0].ends_with("(epoch 1)"), "{lines:?}");
        assert!(
            lines[1]
                .strip_prefix("token: ")
                .is_some_and(|t| t.len() == 64),
            "{lines:?}"
        );
    }

    #[test]
    fn the_text_forms_token_line_is_the_token_json_gives() {
        // A repeat claim by its holder answers with the same token, in either form.
        let rig = rig();
        let json = rig.claim_as("w-1", &"uwb-1".parse().unwrap());
        let out = rig.run(&["--agent", "w-1", "claim", "uwb-1"]);
        let token_lines: Vec<&str> = out
            .out()
            .lines()
            .filter_map(|l| l.strip_prefix("token: "))
            .collect();
        assert_eq!(token_lines, [json.token.expose()]);
        let wire: serde_json::Value = serde_json::from_str(
            rig.run(&["--json", "--agent", "w-1", "claim", "uwb-1"])
                .out(),
        )
        .unwrap();
        assert_eq!(wire["token"], json.token.expose());
    }

    #[test]
    fn with_no_id_it_claims_the_top_ready_task() {
        let rig = rig();
        rig.run(&["--project", "uwb", "create", "urgent", "-p", "0"])
            .out();
        let c: ClaimResponse = rig.run(&["--json", "--project", "uwb", "claim"]).json();
        assert_eq!(c.task.to_string(), "uwb-3");
        let c: ClaimResponse = rig.run(&["--json", "--project", "uwb", "claim"]).json();
        assert_eq!(c.task.to_string(), "uwb-1");
    }

    #[test]
    fn with_no_id_and_nothing_ready_it_is_exit_2() {
        let rig = Rig::new();
        rig.add_project("uwb");
        assert_eq!(
            rig.run(&["--project", "uwb", "claim"]).code(),
            ExitCode::NotFound
        );
        // Epics are never handed out.
        rig.run(&["--project", "uwb", "create", "e", "--kind", "epic"])
            .out();
        assert_eq!(
            rig.run(&["--project", "uwb", "claim"]).code(),
            ExitCode::NotFound
        );
    }

    #[test]
    fn a_task_someone_else_holds_is_exit_3_and_a_missing_one_exit_2() {
        let rig = rig();
        rig.claim_as("w-1", &"uwb-1".parse().unwrap());
        let out = rig.run(&["--agent", "w-2", "claim", "uwb-1"]);
        assert_eq!(out.code(), ExitCode::AlreadyClaimed);
        assert!(out.problem().detail().contains("mac:w-1"));
        assert_eq!(rig.run(&["claim", "uwb-9"]).code(), ExitCode::NotFound);
    }

    #[test]
    fn claiming_your_own_task_again_returns_the_same_token() {
        let rig = rig();
        let first = rig.claim_as("w-1", &"uwb-1".parse().unwrap());
        let again: ClaimResponse = rig
            .run(&["--json", "--agent", "w-1", "claim", "uwb-1"])
            .json();
        assert_eq!(again.repeat, Repeat::AlreadyYours);
        assert_eq!(again.token, first.token);
        let out = rig.run(&["--agent", "w-1", "claim", "uwb-1"]);
        assert!(out.out().contains("already yours"), "{}", out.out());
    }

    #[test]
    fn an_expired_claim_is_taken_over() {
        let rig = rig();
        rig.run(&["--agent", "w-1", "claim", "uwb-1", "--lease", "1m"])
            .out();
        rig.advance(jiff::SignedDuration::from_secs(120));
        let c: ClaimResponse = rig
            .run(&["--json", "--agent", "w-2", "claim", "uwb-1"])
            .json();
        assert_eq!((c.mode, c.epoch.get()), (ClaimMode::TakeOverExpired, 2));
        assert!(
            rig.run(&["--agent", "w-2", "claim", "uwb-1"])
                .out()
                .contains("already yours")
        );
    }

    /// `--token-socket`: the token goes to the caller's socket, and the output shows
    /// where.
    #[cfg(unix)]
    mod on_socket {
        use muster_api::ClaimResponse;
        use muster_core::{ClaimToken, ExitCode, Repeat, Status};

        use super::rig;
        use crate::cli::ClaimArgs;
        use crate::commands::claim::{ON_SOCKET, OnSocket, RELEASE_NOTE, execute, undelivered};
        use crate::commands::shared::testing::{Env, Rig};
        use crate::token_fd::open_socket;
        use crate::token_fd::tests::socket_reader;

        /// Runs `claim` with `args` and `--token-socket`: what it did, and what its caller
        /// read from the socket, `None` if no socket came.
        fn claim_over_socket(
            rig: &Rig,
            args: &[&str],
        ) -> (crate::commands::shared::testing::Outcome, Option<Vec<u8>>) {
            let (m, reader) = socket_reader(b"\n", true);
            let m = m.to_string();
            let mut all = args.to_vec();
            all.extend(["--token-socket", &m]);
            let out = rig.run(&all);
            (out, reader.join().unwrap())
        }

        /// The token on one line, as the socket gave it.
        fn token(read: Option<Vec<u8>>) -> String {
            let line = String::from_utf8(read.expect("a socket came")).unwrap();
            let token = line.strip_suffix('\n').expect("one line");
            assert_eq!(token.len(), 64, "{token:?}");
            token.to_owned()
        }

        #[test]
        fn the_token_goes_to_the_socket_and_the_json_shows_where() {
            let rig = rig();
            let (out, read) =
                claim_over_socket(&rig, &["--json", "--agent", "w-1", "claim", "uwb-1"]);
            let token = token(read);
            assert!(!out.out().contains(&token), "{}", out.out());
            let shown: serde_json::Value = out.json();
            assert_eq!(shown["token"], ON_SOCKET);
            assert_eq!(shown["task"], "uwb-1");
            assert_eq!(shown["repeat"], "new");
            assert_eq!(
                rig.task(&"uwb-1".parse().unwrap()).status,
                Status::InProgress
            );
            // It is the claim's own token.
            let renew = rig.run(&["--agent", "w-1", "renew", "uwb-1", "--token", &token]);
            assert_eq!(renew.code(), ExitCode::Ok);
        }

        #[test]
        fn the_text_form_shows_where_the_token_went() {
            let rig = rig();
            let (out, read) = claim_over_socket(&rig, &["claim", "uwb-1"]);
            let token = token(read);
            let lines: Vec<&str> = out.out().lines().collect();
            assert!(lines[0].starts_with("claimed uwb-1 until"), "{lines:?}");
            assert_eq!(lines[1], format!("token: {ON_SOCKET}"));
            assert!(!out.out().contains(&token));
        }

        #[test]
        fn a_claim_of_the_top_ready_task_takes_it_too() {
            let rig = rig();
            let (out, read) = claim_over_socket(&rig, &["--json", "--project", "uwb", "claim"]);
            token(read);
            let shown: serde_json::Value = out.json();
            assert_eq!(
                (&shown["task"], &shown["token"]),
                (&"uwb-1".into(), &ON_SOCKET.into())
            );
        }

        #[test]
        fn a_claim_refused_writes_nothing_to_the_socket() {
            let rig = rig();
            rig.claim_as("w-1", &"uwb-1".parse().unwrap());
            let (out, read) = claim_over_socket(&rig, &["--agent", "w-2", "claim", "uwb-1"]);
            assert_eq!(out.code(), ExitCode::AlreadyClaimed);
            // The socket came, and ended with nothing on it.
            assert_eq!(read, Some(Vec::new()));
            assert_eq!(out.stdout, "");
        }

        /// What `--json` prints is the claim's answer, byte for byte, but the token.
        #[test]
        fn the_json_is_the_claims_own_with_the_token_replaced() {
            let rig = rig();
            let c = rig.claim_as("w-1", &"uwb-1".parse().unwrap());
            let own = serde_json::to_string(&c).unwrap();
            let shown = serde_json::to_string(&OnSocket::of(&c)).unwrap();
            assert_eq!(shown, own.replace(c.token.expose(), ON_SOCKET));
        }

        /// The caller closed the socket it got before the claim's answer came: the
        /// token can't be delivered, so the new claim is released.
        #[test]
        fn a_new_claim_whose_token_cant_be_delivered_is_released() {
            let rig = rig();
            let (m, reader) = socket_reader(b"\n", false);
            let socket = open_socket(m).unwrap();
            assert_eq!(reader.join().unwrap(), Some(Vec::new()));
            socket.wait_for_the_callers_end();
            let args = ClaimArgs {
                id: Some("uwb-1".parse().unwrap()),
                lease: None,
                token_socket: Some(m),
                token_out: Some(socket),
            };
            let e = rig
                .execute_with(&Env::default(), |ctx, host| execute(ctx, &args, host))
                .unwrap_err();
            assert_eq!(e.exit_code(), ExitCode::BadInput);
            let detail = e.problem().detail().to_owned();
            assert!(detail.contains("so the claim was released"), "{detail}");
            assert!(detail.contains(&format!("descriptor {m}")), "{detail}");
            let task = rig.task(&"uwb-1".parse().unwrap());
            assert_eq!(task.status, Status::Open);
            let shown = rig.run(&["show", "uwb-1", "--notes"]);
            assert!(shown.out().contains(RELEASE_NOTE), "{}", shown.out());
        }

        /// A `--token-socket` with no socket handed over fails closed: nothing is
        /// claimed, and nothing printed.
        #[test]
        fn a_token_socket_without_its_socket_claims_nothing() {
            let rig = rig();
            let args = ClaimArgs {
                id: Some("uwb-1".parse().unwrap()),
                lease: None,
                token_socket: Some(9),
                token_out: None,
            };
            let e = rig
                .execute_with(&Env::default(), |ctx, host| execute(ctx, &args, host))
                .unwrap_err();
            assert_eq!(e.exit_code(), ExitCode::BadInput);
            assert!(e.problem().detail().contains("--token-socket 9"), "{e:?}");
            assert_eq!(rig.task(&"uwb-1".parse().unwrap()).status, Status::Open);
        }

        /// A claim that was already the caller's keeps its claim: the caller had its token.
        #[test]
        fn a_claim_already_yours_whose_token_cant_be_delivered_stands() {
            let rig = rig();
            let first = rig.claim_as("human", &"uwb-1".parse().unwrap());
            let (m, reader) = socket_reader(b"\n", false);
            let socket = open_socket(m).unwrap();
            reader.join().unwrap();
            socket.wait_for_the_callers_end();
            let args = ClaimArgs {
                id: Some("uwb-1".parse().unwrap()),
                lease: None,
                token_socket: Some(m),
                token_out: Some(socket),
            };
            let e = rig
                .execute_with(&Env::default(), |ctx, host| execute(ctx, &args, host))
                .unwrap_err();
            assert_eq!(e.exit_code(), ExitCode::BadInput);
            let detail = e.problem().detail().to_owned();
            assert!(detail.contains("was already yours"), "{detail}");
            assert!(
                detail.contains("--token-socket M` by this agent"),
                "{detail}"
            );
            assert!(!detail.contains(first.token.expose()), "{detail}");
            let again = rig.claim_as("human", &"uwb-1".parse().unwrap());
            assert_eq!(again.token, first.token);
            assert_eq!(again.repeat, Repeat::AlreadyYours);
        }

        /// A new claim whose release fails too stands, and the error says until when.
        #[test]
        fn a_claim_that_cant_be_released_either_says_it_stands() {
            let rig = rig();
            let c = rig.claim_as("human", &"uwb-1".parse().unwrap());
            // The token the release is sent with is dead, so the server refuses it.
            let dead = ClaimResponse {
                token: ClaimToken::from_hex("b".repeat(64)).unwrap(),
                repeat: Repeat::New,
                ..c.clone()
            };
            let (m, reader) = socket_reader(b"\n", false);
            let socket = open_socket(m).unwrap();
            reader.join().unwrap();
            let broken = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
            let e = undelivered(&rig.context(), &dead, &socket, &broken);
            assert_eq!(e.exit_code(), ExitCode::BadInput);
            let detail = e.problem().detail().to_owned();
            assert!(detail.contains("releasing the claim failed"), "{detail}");
            assert!(detail.contains(&c.lease_until.to_string()), "{detail}");
            assert!(!detail.contains(c.token.expose()), "{detail}");
            assert_eq!(rig.task(&c.task).status, Status::InProgress);
        }
    }
}
