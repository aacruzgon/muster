//! `muster watch [--notice K] [--until DATE | --add]` / `--off` / `--show`: subscribe the
//! calling agent to a project's notices, or to every project's, remove that subscription, or
//! show the agent's subscriptions (docs/notices.md, "Who is told"). A subscription replaces
//! the one there is; with `--add` the server adds the kinds to it, in one transaction, and
//! answers the whole of it.
//!
//! The project is found as for `ready`: with none given and no repository mapped, the
//! subscription is for every project. `--until` is read as `defer`'s. `--show` lists every
//! subscription the agent has, whatever the project, and reads no project.

use muster_api::{Growing, Method, SubscribeBody, SubscriptionList, SubscriptionView};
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
        NoticeArg::Step => NoticeKind::Step,
        NoticeArg::Decision => NoticeKind::Decision,
        NoticeArg::Plan => NoticeKind::Plan,
        NoticeArg::Comment => NoticeKind::Comment,
    }
}

fn scope(view: &SubscriptionView) -> String {
    view.project
        .as_ref()
        .map_or_else(|| "every project".to_owned(), ToString::to_string)
}

/// `watching <scope> for <kinds>[ until <time>]`, as a subscription is printed.
fn describe(out: &mut dyn std::io::Write, view: &SubscriptionView) -> std::io::Result<()> {
    let kinds: Vec<String> = view
        .notices
        .iter()
        .map(|k| match k {
            Growing::Known(k) => k.to_string(),
            Growing::Unknown(name) => format!("{name} (unknown)"),
        })
        .collect();
    write!(out, "watching {} for {}", scope(view), kinds.join(", "))?;
    if let Some(at) = view.expires_at {
        write!(out, " until {at}")?;
    }
    writeln!(out)
}

pub(super) fn execute(
    ctx: &Context,
    args: &WatchArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    if args.show {
        let list: SubscriptionList = ctx.client.read("/subscriptions", &[])?;
        return host.emit(ctx.output, &list, |out| {
            if list.subscriptions.is_empty() {
                return writeln!(out, "{} watches nothing", ctx.agent());
            }
            list.subscriptions
                .iter()
                .try_for_each(|view| describe(out, view))
        });
    }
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
        add: args.add,
    };
    let view: SubscriptionView = shared::post(ctx, "/subscriptions", &body)?;
    host.emit(ctx.output, &view, |out| describe(out, &view))
}

#[cfg(test)]
mod tests {
    use clap::ValueEnum as _;
    use muster_api::{Growing, SubscriptionList, SubscriptionView};
    use muster_core::{ExitCode, NoticeKind};

    use crate::commands::shared::testing::{Env, Rig};

    #[test]
    fn every_kind_a_subscription_may_name_can_be_asked_for() {
        let named: std::collections::BTreeSet<String> = crate::cli::NoticeArg::value_variants()
            .iter()
            .map(|&k| super::kind(k).to_string())
            .collect();
        let subscribable = NoticeKind::ALL
            .into_iter()
            .filter(|k| k.subscribable())
            .map(|k| k.to_string())
            .collect();
        assert_eq!(named, subscribable);
    }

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
    fn add_keeps_the_kinds_and_the_end_there_are_and_shows_the_whole() {
        let rig = Rig::new();
        rig.add_project("uwb");
        let watch = |args: &[&str]| {
            let mut all = vec!["--agent", "orch", "--project", "uwb", "watch"];
            all.extend_from_slice(args);
            rig.run(&all).out().to_owned()
        };
        // With none to add to, it makes one: the default kinds, or those named.
        assert_eq!(
            watch(&["--add"]),
            "watching uwb for ready, blocked, closed, expired\n"
        );
        watch(&["--notice", "health", "--until", "2027-01-01"]);
        assert_eq!(
            watch(&["--add", "--notice", "step", "--notice", "ready"]),
            "watching uwb for ready, health, step until 2027-01-01T00:00:00Z\n"
        );
        // Without it, a subscription is replaced.
        assert_eq!(watch(&["--notice", "step"]), "watching uwb for step\n");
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
    fn show_lists_the_callers_own_subscriptions_and_changes_nothing() {
        let rig = Rig::new();
        rig.add_project("uwb");
        let none: SubscriptionList = rig
            .run(&["--json", "--agent", "orch", "watch", "--show"])
            .json();
        assert_eq!(none.subscriptions, Vec::new());
        assert_eq!(
            rig.run(&["--agent", "orch", "watch", "--show"]).out(),
            "mac:orch watches nothing\n"
        );
        rig.run(&["--agent", "orch", "--project", "uwb", "watch"]);
        rig.run(&[
            "--agent",
            "orch",
            "watch",
            "--notice",
            "health",
            "--until",
            "2027-01-01",
        ]);
        rig.run(&[
            "--agent",
            "w-1",
            "--project",
            "uwb",
            "watch",
            "--notice",
            "claimed",
        ]);
        // Every project's first, then each project's; never another agent's. A project
        // given, or not found, changes nothing: `--show` lists them all.
        let shown = rig.run(&["--agent", "orch", "--project", "nope", "watch", "--show"]);
        assert_eq!(
            shown.out(),
            "watching every project for health until 2027-01-01T00:00:00Z\n\
             watching uwb for ready, blocked, closed, expired\n"
        );
        let list: SubscriptionList = rig
            .run(&["--json", "--agent", "orch", "watch", "--show"])
            .json();
        assert_eq!(list.subscriptions.len(), 2);
        assert!(
            list.subscriptions
                .iter()
                .all(|s| s.agent.to_string() == "mac:orch")
        );
        assert_eq!(
            list.subscriptions[1].project.as_ref().unwrap().to_string(),
            "uwb"
        );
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
