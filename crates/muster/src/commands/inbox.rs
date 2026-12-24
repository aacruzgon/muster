//! `muster inbox [--wait DURATION] [--peek]`: the calling agent's unread notices, oldest
//! first, at most 100, then the read position advanced through the last one shown
//! (docs/notices.md, "Fetching").
//!
//! `--peek` leaves the position where it was. `--wait` waits up to its duration for the
//! first notice when there is none; the request is then given that much more time, while
//! connecting is bounded as ever (N7). An empty inbox is exit 0.

use std::io::Write;

use muster_api::{Growing, InboxPage, InboxPosition, MarkReadBody, NoticeView};
use muster_core::NoticeKind;

use super::Context;
use super::shared::{self, Host};
use crate::cli::InboxArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// What the requests fail with.
pub fn run(ctx: &Context, args: &InboxArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

/// One notice as a line: `#1843 lease_expiring uwb-17: the lease ends in 4m`. A `health`
/// summary already starts with `health`, so its line names the kind once; a kind this
/// client doesn't know is shown by its name, marked `(unknown)`.
pub(super) fn line(notice: &NoticeView) -> String {
    match &notice.kind {
        Growing::Known(NoticeKind::Health) => format!("#{} {}", notice.number, notice.summary),
        Growing::Known(kind) => format!("#{} {kind} {}", notice.number, notice.summary),
        Growing::Unknown(name) => {
            format!("#{} {name} (unknown) {}", notice.number, notice.summary)
        }
    }
}

pub(super) fn execute(
    ctx: &Context,
    args: &InboxArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    let page: InboxPage = match args.wait {
        Some(wait) => {
            let extra = core::time::Duration::try_from(wait.get()).unwrap_or_default();
            ctx.client
                .waiting(extra)
                .read("/inbox", &[("wait", &wait.to_string())])?
        }
        None => ctx.client.read("/inbox", &[])?,
    };
    if !args.peek
        && let Some(last) = page.notices.last()
    {
        let _: InboxPosition = shared::post(
            ctx,
            "/inbox/read",
            &MarkReadBody {
                through: last.number,
            },
        )?;
    }
    host.emit(ctx.output, &page, |out: &mut dyn Write| {
        for notice in &page.notices {
            writeln!(out, "{}", line(notice))?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use muster_api::InboxPage;
    use muster_core::{ExitCode, NewNotice, NoticeKind};

    use crate::commands::shared::testing::Rig;

    fn notice(rig: &Rig, who: &str, kind: NoticeKind, task: &str, source: &str) -> NewNotice {
        NewNotice {
            agent: who.parse().unwrap(),
            kind,
            task: Some(task.parse().unwrap()),
            event: None,
            source: source.into(),
            created_at: rig.now(),
            detail: None,
            health: None,
        }
    }

    #[test]
    fn the_inbox_shows_unread_notices_and_moves_the_read_position_past_them() {
        let rig = Rig::new();
        let written = rig.store.deliver(vec![
            notice(&rig, "mac:w-1", NoticeKind::Closed, "uwb-3", "ev1"),
            notice(&rig, "mac:w-1", NoticeKind::NoteAdded, "uwb-3", "ev2"),
            notice(&rig, "mac:other", NoticeKind::Closed, "uwb-3", "ev1"),
        ]);
        let first = written[0].number;
        let peeked = rig.run(&["--agent", "w-1", "inbox", "--peek"]);
        assert_eq!(
            peeked.out(),
            format!(
                "#{first} closed uwb-3: closed\n#{} note_added uwb-3: another agent added a note\n",
                written[1].number
            )
        );
        // --peek moved nothing: the same notices again, then nothing.
        let page: InboxPage = rig.run(&["--json", "--agent", "w-1", "inbox"]).json();
        assert_eq!(page.notices.len(), 2);
        let again = rig.run(&["--agent", "w-1", "inbox"]);
        assert_eq!(again.code(), ExitCode::Ok);
        assert_eq!(again.out(), "");
        // Another agent's inbox is its own.
        let other: InboxPage = rig.run(&["--json", "--agent", "other", "inbox"]).json();
        assert_eq!(other.notices.len(), 1);
    }

    #[test]
    fn an_empty_wait_runs_out_and_answers_nothing() {
        let rig = Rig::new();
        let started = std::time::Instant::now();
        let out = rig.run(&["inbox", "--wait", "1s"]);
        assert_eq!(out.code(), ExitCode::Ok);
        assert!(started.elapsed() >= std::time::Duration::from_secs(1));
    }
}
