//! The task lifecycle (docs/lifecycle.md) as one pure function: a status and an
//! action in, the next status or the rule it breaks out.

use core::fmt;

use serde::{Deserialize, Serialize};

use crate::task::{Outcome, Status};

/// How a claim takes its task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimMode {
    /// The task is `open`: nothing is taken over. A repeat claim by the holder
    /// reports this mode too, with [`crate::Repeat::AlreadyYours`] marking the repeat
    /// (claim step 5), since it takes nothing over either.
    Fresh,
    /// The task is `in_progress` but its lease has expired and the reaper hasn't
    /// released it yet (docs/concurrency.md, claim step 1).
    TakeOverExpired,
}

/// Something that changes a task's status, or could.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "action", content = "with")]
#[non_exhaustive]
pub enum Action {
    /// Take the task.
    Claim(ClaimMode),
    /// Extend a lease, or revive an expired one (ADR 0003).
    Renew,
    /// Give the task back.
    Release,
    /// The reaper ends a lease that ran out.
    Expire,
    /// Finish the task.
    Close(Outcome),
    /// Wait on something Muster can't see; a claim is given up.
    Block,
    /// Stop waiting.
    Unblock,
    /// Undo a close.
    Reopen,
    /// Hide the task from `ready` until a date, or clear that. Only from `open`.
    Defer,
    /// Change fields other than status.
    Edit,
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Claim(_) => "claim",
            Self::Renew => "renew",
            Self::Release => "release",
            Self::Expire => "expire",
            Self::Close(_) => "close",
            Self::Block => "block",
            Self::Unblock => "unblock",
            Self::Reopen => "reopen",
            Self::Defer => "defer",
            Self::Edit => "edit",
        })
    }
}

impl Action {
    /// Whether, from `from`, the action needs the claim token (or `--force`, for
    /// closing and blocking): renewing and releasing always, closing or blocking only
    /// while the task is claimed. [`crate::decide_holder_action`] applies this.
    pub const fn needs_token(self, from: Status) -> bool {
        match self {
            Self::Renew | Self::Release => true,
            Self::Close(_) | Self::Block => from.holds_claim(),
            Self::Claim(_)
            | Self::Expire
            | Self::Unblock
            | Self::Reopen
            | Self::Defer
            | Self::Edit => false,
        }
    }
}

/// An action the lifecycle doesn't allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RuleViolation {
    /// The action isn't allowed from this status.
    #[error("{action} isn't allowed on a task that is {from}")]
    NotAllowedFrom {
        /// The action attempted.
        action: Action,
        /// The task's status.
        from: Status,
    },
    /// Closing as `done` needs a claim or `--force`: only the holder, or `--force`,
    /// closes a task as `done`. Without either, the outcome must be `wontfix`,
    /// `duplicate` or `superseded`. [`transition`] checks statuses only, so it reports
    /// this for `open` and `blocked`, and [`crate::decide_holder_action`] lets
    /// `--force` through.
    #[error("closing as done needs a claim")]
    DoneNeedsClaim,
}

/// The status a task moves to when `action` is applied to it in status `from`.
///
/// This is the whole lifecycle table of docs/lifecycle.md. It checks statuses only;
/// readiness, leases, tokens and `--force` are checked by [`crate::assess`],
/// [`crate::decide_claim`] and [`crate::decide_holder_action`].
///
/// # Errors
/// The rule the action breaks.
pub fn transition(from: Status, action: Action) -> Result<Status, RuleViolation> {
    use Status::{Blocked, Closed, InProgress, Open};
    let to = match (action, from) {
        // A renewal from `open` revives a lease the reaper released (ADR 0003).
        (Action::Claim(ClaimMode::Fresh) | Action::Renew, Open)
        | (Action::Claim(ClaimMode::TakeOverExpired) | Action::Renew, InProgress) => InProgress,
        (Action::Release | Action::Expire, InProgress)
        | (Action::Unblock, Blocked)
        | (Action::Reopen, Closed)
        | (Action::Defer, Open) => Open,
        (Action::Close(_), InProgress) => Closed,
        (Action::Close(outcome), Open | Blocked) => {
            if outcome.closes_without_claim() {
                Closed
            } else {
                return Err(RuleViolation::DoneNeedsClaim);
            }
        }
        (Action::Block, Open | InProgress) => Blocked,
        (Action::Edit, s) => s,
        (action, from) => return Err(RuleViolation::NotAllowedFrom { action, from }),
    };
    Ok(to)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Status::{Blocked, Closed, InProgress, Open};

    const STATUSES: [Status; 4] = [Open, InProgress, Blocked, Closed];

    /// Every (action, from) pair the docs allow, with its result. Anything not
    /// listed must be refused.
    fn allowed() -> Vec<(Action, Status, Status)> {
        let mut v = vec![
            (Action::Claim(ClaimMode::Fresh), Open, InProgress),
            (
                Action::Claim(ClaimMode::TakeOverExpired),
                InProgress,
                InProgress,
            ),
            (Action::Renew, InProgress, InProgress),
            (Action::Renew, Open, InProgress),
            (Action::Release, InProgress, Open),
            (Action::Expire, InProgress, Open),
            (Action::Block, Open, Blocked),
            (Action::Block, InProgress, Blocked),
            (Action::Unblock, Blocked, Open),
            (Action::Reopen, Closed, Open),
            (Action::Defer, Open, Open),
        ];
        for o in [
            Outcome::Done,
            Outcome::Wontfix,
            Outcome::Duplicate,
            Outcome::Superseded,
        ] {
            v.push((Action::Close(o), InProgress, Closed));
            if o.closes_without_claim() {
                v.push((Action::Close(o), Open, Closed));
                v.push((Action::Close(o), Blocked, Closed));
            }
        }
        for s in STATUSES {
            v.push((Action::Edit, s, s));
        }
        v
    }

    #[test]
    fn the_table_is_exactly_the_documented_one() {
        let allowed = allowed();
        let actions = [
            Action::Claim(ClaimMode::Fresh),
            Action::Claim(ClaimMode::TakeOverExpired),
            Action::Renew,
            Action::Release,
            Action::Expire,
            Action::Close(Outcome::Done),
            Action::Close(Outcome::Wontfix),
            Action::Close(Outcome::Duplicate),
            Action::Close(Outcome::Superseded),
            Action::Block,
            Action::Unblock,
            Action::Reopen,
            Action::Defer,
            Action::Edit,
        ];
        let mut checked = 0;
        for action in actions {
            for from in STATUSES {
                let expected = allowed.iter().find(|(a, f, _)| *a == action && *f == from);
                match (transition(from, action), expected) {
                    (Ok(to), Some((_, _, want))) => {
                        assert_eq!(to, *want, "{action:?} from {from:?}");
                    }
                    (Err(_), None) => {}
                    (got, want) => {
                        panic!("{action:?} from {from:?}: got {got:?}, documented {want:?}");
                    }
                }
                checked += 1;
            }
        }
        assert_eq!(checked, actions.len() * STATUSES.len());
    }

    #[test]
    fn done_without_a_claim_names_its_rule() {
        assert_eq!(
            transition(Open, Action::Close(Outcome::Done)),
            Err(RuleViolation::DoneNeedsClaim)
        );
        assert_eq!(
            transition(Blocked, Action::Close(Outcome::Done)),
            Err(RuleViolation::DoneNeedsClaim)
        );
    }

    #[test]
    fn violations_read_in_wire_spelling() {
        let v = transition(InProgress, Action::Claim(ClaimMode::Fresh)).unwrap_err();
        assert_eq!(
            v.to_string(),
            "claim isn't allowed on a task that is in_progress"
        );
    }

    #[test]
    fn tokens_are_needed_exactly_where_a_claim_is_held_or_used() {
        assert!(Action::Renew.needs_token(Open));
        assert!(Action::Release.needs_token(InProgress));
        assert!(Action::Close(Outcome::Done).needs_token(InProgress));
        assert!(!Action::Close(Outcome::Wontfix).needs_token(Blocked));
        assert!(Action::Block.needs_token(InProgress));
        assert!(!Action::Block.needs_token(Open));
        assert!(!Action::Claim(ClaimMode::Fresh).needs_token(Open));
    }
}
