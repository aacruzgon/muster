//! Who answers for a project (docs/ui/DESIGN.md, "12 Agents"): the first responder among the
//! agents that watch it. `muster-ui` and `muster roadmap --all` both ask here, so they name the
//! same one.

use core::cmp::Reverse;
use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp};

use crate::agent::{Agent, AgentKind};
use crate::ids::{AgentId, ProjectKey};

/// How recently an agent must have made a request to count as live. `last_seen` moves at most
/// once a minute.
pub const SEEN_WITHIN: SignedDuration = SignedDuration::from_mins(10);

/// The agent name `muster-ui` reads under.
pub const VIEWER: &str = "muster-ui";

/// The agent name a machine's load is reported as.
pub const REPORTER: &str = "muster-host";

/// An agent that watches projects, as its record and its live subscriptions say.
#[derive(Debug, Clone, Copy)]
pub struct Watcher<'a> {
    /// The agent.
    pub agent: &'a AgentId,
    /// Its first request.
    pub first_seen: Timestamp,
    /// Its latest recorded request.
    pub last_seen: Timestamp,
    /// The projects its subscriptions name.
    pub named: &'a BTreeSet<ProjectKey>,
    /// Whether one of them is for every project.
    pub every: bool,
}

/// Whether an agent last seen then is live at `now`: seen within [`SEEN_WITHIN`].
pub fn is_live(last_seen: Timestamp, now: Timestamp) -> bool {
    now.duration_since(last_seen) <= SEEN_WITHIN
}

/// Whether an agent is a person, a view or a machine's reporter, by its kind's wire name and its
/// own name: listed, never a responder.
pub fn is_person_or_view(kind: &str, name: &str) -> bool {
    kind == AgentKind::Human.as_str() || [Agent::HUMAN, VIEWER, REPORTER].contains(&name)
}

/// The first responder of `project`: of the agents that watch it, a live one before one that
/// isn't; among the live, one that names the project before one that watches every project, then
/// the one first seen earliest, then by id; among the rest, the one seen last, then by id. So it
/// doesn't flip with each minute's `last_seen`.
pub fn first_responder<'a>(
    watchers: impl IntoIterator<Item = Watcher<'a>>,
    project: &ProjectKey,
    now: Timestamp,
) -> Option<&'a AgentId> {
    watchers
        .into_iter()
        .filter(|w| w.every || w.named.contains(project))
        .min_by_key(|w| {
            let live = is_live(w.last_seen, now);
            (
                !live,
                live.then(|| (!w.named.contains(project), w.first_seen)),
                (!live).then_some(Reverse(w.last_seen)),
                w.agent,
            )
        })
        .map(|w| w.agent)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn at(ago: i64) -> Timestamp {
        Timestamp::from_second(NOW - ago).unwrap()
    }

    /// The first responder of `app` among agents given as (name, first seen ago, last seen ago,
    /// names `app`, watches every project).
    fn first(watchers: &[(&str, i64, i64, bool, bool)]) -> Option<String> {
        let app: ProjectKey = "app".parse().unwrap();
        let (names, none) = (BTreeSet::from([app.clone()]), BTreeSet::new());
        let ids: Vec<AgentId> = watchers
            .iter()
            .map(|(name, ..)| format!("mac:{name}").parse().unwrap())
            .collect();
        let of = |(agent, w): (_, &(&str, i64, i64, bool, bool))| Watcher {
            agent,
            first_seen: at(w.1),
            last_seen: at(w.2),
            named: if w.3 { &names } else { &none },
            every: w.4,
        };
        let forwards = first_responder(ids.iter().zip(watchers).map(of), &app, at(0));
        let backwards = first_responder(ids.iter().zip(watchers).rev().map(of), &app, at(0));
        assert_eq!(forwards, backwards, "the order they come in says nothing");
        forwards.map(|agent| agent.name().to_owned())
    }

    #[test]
    fn nobody_answers_for_a_project_that_nobody_watches() {
        assert_eq!(first(&[]), None);
        assert_eq!(first(&[("a", 9, 0, false, false)]), None);
        assert_eq!(first(&[("a", 9, 0, false, true)]).as_deref(), Some("a"));
    }

    #[test]
    fn a_live_watcher_comes_before_one_that_names_the_project_and_is_quiet() {
        let quiet = ("quiet", 9_000, 601, true, false);
        let live = ("live", 700, 600, false, true);
        assert_eq!(first(&[quiet, live]).as_deref(), Some("live"));
    }

    #[test]
    fn of_the_live_the_one_that_names_it_then_the_longest_running_then_by_id() {
        let every = ("every", 9_000, 0, false, true);
        let young = ("young", 100, 0, true, false);
        let old = ("old", 200, 300, true, false);
        assert_eq!(first(&[every, young]).as_deref(), Some("young"));
        assert_eq!(first(&[every, young, old]).as_deref(), Some("old"));
        let twin = ("ola", 200, 0, true, false);
        assert_eq!(first(&[twin, old]).as_deref(), Some("ola"));
    }

    #[test]
    fn of_the_quiet_the_one_seen_last_then_by_id() {
        let named = ("named", 9_000, 5_000, true, false);
        let later = ("later", 8_000, 4_000, false, true);
        assert_eq!(first(&[named, later]).as_deref(), Some("later"));
        let twin = ("a", 100, 4_000, true, false);
        assert_eq!(first(&[named, later, twin]).as_deref(), Some("a"));
    }

    #[test]
    fn a_person_a_view_and_a_reporter_never_answer() {
        for (kind, name) in [
            ("human", "me"),
            ("other", "human"),
            ("other", "muster-ui"),
            ("other", "muster-host"),
        ] {
            assert!(is_person_or_view(kind, name), "{kind} {name}");
        }
        assert!(!is_person_or_view("claude", "orch"));
    }
}
