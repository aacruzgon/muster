//! Who is told about which changes besides a claim's holder (docs/notices.md, "Who is
//! told").

use std::collections::BTreeSet;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::ids::{AgentId, ProjectKey};
use crate::notice::{HolderOnly, NoticeKind};

/// An agent's subscription to a project's notices, or to every project's: the record
/// `subscription:[agent, project]`, so an agent has one per project and one for every
/// project (docs/data-model.md). Its notices wait in the agent's inbox, and are pushed
/// to it if it has a push target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    /// The agent that subscribed, and is told, such as `mac:alancruz-ad`.
    pub agent: AgentId,
    /// The project, or every project. A `health` notice belongs to no project, so this
    /// doesn't filter it.
    pub project: Option<ProjectKey>,
    /// The notices wanted: subscriber kinds only ([`Subscription::wanted`]).
    pub notices: BTreeSet<NoticeKind>,
    /// When it lapses; never, when absent.
    pub expires_at: Option<Timestamp>,
}

impl Subscription {
    /// The notices a subscription asking for `kinds` wants: [`NoticeKind::DEFAULT`] when
    /// it names none.
    ///
    /// # Errors
    /// [`HolderOnly`] for the first kind only a claim's holder is sent
    /// (`lease_expiring`, `taken_back`, `note_added`): they follow the claim (exit 1).
    pub fn wanted(kinds: BTreeSet<NoticeKind>) -> Result<BTreeSet<NoticeKind>, HolderOnly> {
        if let Some(kind) = kinds.iter().find(|k| !k.subscribable()) {
            return Err(HolderOnly(*kind));
        }
        Ok(if kinds.is_empty() {
            NoticeKind::DEFAULT.into()
        } else {
            kinds
        })
    }

    /// What adding this subscription to `current`, the one its agent has for the same project,
    /// leaves (`muster watch --add`): the kinds of both, until `current`'s end. One that has
    /// lapsed at `now` tells its agent nothing, so it counts as none: with none, this
    /// subscription as it is.
    #[must_use]
    pub fn added_to(mut self, current: Option<Self>, now: Timestamp) -> Self {
        if let Some(current) = current.filter(|c| c.expires_at.is_none_or(|end| end > now)) {
            self.notices.extend(current.notices);
            self.expires_at = current.expires_at;
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subscription_wants_subscriber_kinds_and_the_default_four_when_it_names_none() {
        assert_eq!(
            Subscription::wanted(BTreeSet::new()),
            Ok(NoticeKind::DEFAULT.into())
        );
        let chosen = BTreeSet::from([NoticeKind::Claimed, NoticeKind::Health]);
        assert_eq!(Subscription::wanted(chosen.clone()), Ok(chosen));
        for holder in [
            NoticeKind::LeaseExpiring,
            NoticeKind::TakenBack,
            NoticeKind::NoteAdded,
        ] {
            assert_eq!(
                Subscription::wanted(BTreeSet::from([NoticeKind::Ready, holder])),
                Err(HolderOnly(holder))
            );
        }
        assert_eq!(
            HolderOnly(NoticeKind::TakenBack).to_string(),
            "taken_back is sent to a claim's holder and can't be subscribed to"
        );
    }

    #[test]
    fn adding_keeps_a_live_subscriptions_kinds_and_end_and_starts_a_lapsed_one_afresh() {
        let now: Timestamp = "2026-11-24T12:00:00Z".parse().unwrap();
        let later: Timestamp = "2026-11-24T12:00:00.000000001Z".parse().unwrap();
        let watching = |notices: &[NoticeKind], expires_at| Subscription {
            agent: "mac:orch".parse().unwrap(),
            project: Some("uwb".parse().unwrap()),
            notices: notices.iter().copied().collect(),
            expires_at,
        };
        let added = watching(&[NoticeKind::Ready, NoticeKind::Closed], None);
        assert_eq!(added.clone().added_to(None, now), added);
        for end in [None, Some(later)] {
            let current = watching(&[NoticeKind::Health, NoticeKind::Ready], end);
            assert_eq!(
                added.clone().added_to(Some(current), now),
                watching(
                    &[NoticeKind::Ready, NoticeKind::Closed, NoticeKind::Health],
                    end
                )
            );
        }
        // A subscription lapses at its end, not after it.
        let lapsed = watching(&[NoticeKind::Health], Some(now));
        assert_eq!(added.clone().added_to(Some(lapsed), now), added);
    }
}
