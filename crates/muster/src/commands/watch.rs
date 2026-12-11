//! `muster watch [--notice K] [--until DATE]` / `--off`: subscribe the calling agent to a
//! project's notices, or to every project's, or remove that subscription
//! (docs/notices.md, "Who is told").
//!
//! The project is found as for `ready`: with none given and no repository mapped, the
//! subscription is for every project. `--until` is read as `defer`'s.

use muster_api::{Growing, Method, SubscribeBody, SubscriptionView};
use muster_core::NoticeKind;

use super::Context;
use super::shared::{self, Host, until};
use crate::cli::{NoticeArg, WatchArgs};
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// Exit 1 for an `--until` that isn't a time; what the request fails with.
pub fn run(ctx: &Context, args: &WatchArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

/// A notice kind as the API spells it.
pub(super) const fn kind(k: NoticeArg) -> NoticeKind {
    match k {
        NoticeArg::Ready => NoticeKind::Ready,
        NoticeArg::Blocked => NoticeKind::Blocked,
        NoticeArg::Closed => NoticeKind::Closed,
        NoticeArg::Expired => NoticeKind::Expired,
        NoticeArg::Claimed => NoticeKind::Claimed,
        NoticeArg::Health => NoticeKind::Health,
    }
}

fn scope(view: &SubscriptionView) -> String {
    view.project
        .as_ref()
        .map_or_else(|| "every project".to_owned(), ToString::to_string)
}

pub(super) fn execute(
    ctx: &Context,
    args: &WatchArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    let project = shared::optional_project(ctx, host)?;
    if args.off {
        let query: Vec<(&str, &str)> = project
            .as_ref()
            .map(|p| vec![("project", p.as_str())])
            .unwrap_or_default();
        ctx.client
            .write_empty_with_query::<()>(Method::Delete, "/subscriptions", &query)?;
        let removed = SubscriptionView {
            agent: ctx.agent().clone(),
            project,
            notices: std::collections::BTreeSet::new(),
            expires_at: None,
        };
        return host.emit(ctx.output, &removed, |out| {
            writeln!(out, "stopped watching {}", scope(&removed))
        });
    }
    let expires_at = args.until.as_deref().map(until::parse).transpose()?;
    let body = SubscribeBody {
        project,
        notices: args.notice.iter().copied().map(kind).collect(),
        expires_at,
    };
    let view: SubscriptionView = shared::post(ctx, "/subscriptions", &body)?;
    host.emit(ctx.output, &view, |out| {
        let kinds: Vec<String> = view
            .notices
            .iter()
            .map(|k| match k {
                Growing::Known(k) => k.to_string(),
                Growing::Unknown(name) => format!("{name} (unknown)"),
            })
            .collect();
        write!(out, "watching {} for {}", scope(&view), kinds.join(", "))?;
        if let Some(at) = view.expires_at {
            write!(out, " until {at}")?;
        }
        writeln!(out)
    })
}

#[cfg(test)]
mod tests {
    use muster_api::{Growing, SubscriptionView};
    use muster_core::{ExitCode, NoticeKind};

    use crate::commands::shared::testing::{Env, Rig};

    #[test]
    fn watch_subscribes_the_caller_to_the_default_kinds_or_those_named() {
        let rig = Rig::new();
        rig.add_project("uwb");
        let view: SubscriptionView = rig
            .run(&["--json", "--agent", "orch", "--project", "uwb", "watch"])
            .json();
        assert_eq!(view.agent.to_string(), "mac:orch");
        assert_eq!(view.project.unwrap().to_string(), "uwb");
        assert_eq!(
            view.notices,
            NoticeKind::DEFAULT
                .into_iter()
                .map(Growing::Known)
                .collect()
        );
        let out = rig.run(&[
            "--agent",
            "op",
            "watch",
            "--notice",
            "health",
            "--notice",
            "claimed",
            "--until",
            "2027-01-01",
        ]);
        assert_eq!(
            out.out(),
            "watching every project for claimed, health until 2027-01-01T00:00:00Z\n"
        );
    }

    #[test]
    fn watch_off_removes_the_subscription() {
        let rig = Rig::new();
        rig.add_project("uwb");
        let _ = rig.run(&["--project", "uwb", "watch"]);
        let out = rig.run(&["--agent", "orch", "--project", "uwb", "watch", "--off"]);
        assert_eq!(out.out(), "stopped watching uwb\n");
        // Removing one that isn't there changes nothing, and is no error.
        let out = rig.run(&["watch", "--off"]);
        assert_eq!(out.out(), "stopped watching every project\n");
    }

    #[test]
    fn a_project_that_doesnt_exist_or_a_bad_date_is_refused() {
        let rig = Rig::new();
        assert_eq!(
            rig.run(&["--project", "nope", "watch"]).code(),
            ExitCode::NotFound
        );
        assert_eq!(
            rig.run_in(&["watch", "--until", "soon"], "", &Env::default())
                .code(),
            ExitCode::BadInput
        );
    }
}
