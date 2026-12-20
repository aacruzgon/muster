//! Sequential specification for an isolated task, with a fixed duplicates edge (or none).
use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::history::{Completion, History, Model};
use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Action, AgentId, ClaimEnd, ClaimEpoch, ClaimMode, ClaimToken, Credential, LeaseLost, NotReady,
    Outcome, RenewMode, Repeat, RuleViolation, Status, Task, transition,
};

/// The identity of one lease across renewals and expiry.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Owner {
    /// The agent that claimed the task.
    pub agent: AgentId,
    /// The claim generation.
    pub epoch: ClaimEpoch,
    /// The token if any answer revealed it.
    pub token: Option<ClaimToken>,
}

/// Lease fields checked on every returned task and on the final read.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct State {
    /// Lifecycle status.
    pub status: Status,
    /// The outcome of a closed task.
    pub outcome: Option<Outcome>,
    /// The latest claim generation, including after the claim ends.
    pub epoch: ClaimEpoch,
    /// The current claim and its deadline.
    pub holder: Option<(Owner, Timestamp)>,
    /// The most recently ended claim and how it ended.
    pub last: Option<(Owner, ClaimEnd)>,
}

impl From<&Task> for State {
    fn from(t: &Task) -> Self {
        let owner = |agent: &AgentId, epoch, token: &ClaimToken| Owner {
            agent: agent.clone(),
            epoch,
            token: Some(token.clone()),
        };
        Self {
            status: t.status(),
            outcome: t.state().closure().map(|c| c.outcome),
            epoch: t.claim_epoch(),
            holder: t
                .claim()
                .map(|c| (owner(&c.agent, c.epoch, &c.token), c.lease_until)),
            last: t
                .last_claim()
                .map(|c| (owner(&c.agent, c.epoch, &c.token), c.ended)),
        }
    }
}

/// An operation on one task without changing graph edges.
#[derive(Clone, Debug)]
pub enum Op {
    /// Claim by id, including a repeat or takeover, asking for this lease length.
    Claim(AgentId, SignedDuration),
    /// Extend or revive this token, asking for this lease length. A renewal never
    /// shortens a live lease (#351).
    Renew(ClaimToken, SignedDuration),
    /// Give up this token.
    Release(ClaimToken),
    /// Close with the presented authority and outcome.
    Close(Credential, Outcome),
    /// Block with the presented authority.
    Block(Credential),
    /// Return a blocked task to open.
    Unblock,
    /// Return a closed task to open.
    Reopen,
    /// One task in a reaper or administrative pass.
    Expire {
        /// An administrative pass also ends live leases.
        all: bool,
    },
    /// Observe the stored lease fields.
    Read,
}

/// A request and the exact time passed to the store.
#[derive(Clone, Debug)]
pub struct Call {
    /// Server time used by this call, independent of the recorder's ticks.
    pub now: Timestamp,
    /// The operation invoked.
    pub op: Op,
}

/// The observable part of a store answer on this task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// Claim identity, deadline, takeover mode and repeat flag.
    Granted(Owner, Timestamp, ClaimMode, Repeat),
    /// New lease end and whether the token was revived.
    Renewed(Timestamp, RenewMode),
    /// The task returned by a lifecycle change or read.
    State(Box<State>),
    /// A pass reported ending this holder's claim.
    Expired(AgentId),
    /// The expiry check left this task alone.
    Kept,
    /// Absent from a regular pass, which can silently skip a busy task.
    NotReported,
    /// The write exhausted its conflict retries.
    Busy,
    /// The reason the presented token was refused.
    Lost(LeaseLost),
    /// The agent named by the refusal.
    Held(AgentId),
    /// The reason a claim was refused.
    NotReady(NotReady),
    /// A lifecycle rule refused this transition.
    Rule(RuleViolation),
    /// Closing as duplicate required a missing duplicates edge.
    MissingEdge,
}

/// Sequential model of a task with a fixed duplicates-edge configuration.
#[derive(Debug)]
pub struct LeaseLife {
    duplicate_edge: bool,
    // A lost claim reply has no token until a repeat or a task read reveals it. Bind the
    // fresh name for that epoch from the observations; every observation must then agree.
    tokens: BTreeMap<ClaimEpoch, ClaimToken>,
    contested_passes: BTreeSet<Timestamp>,
}

impl LeaseLife {
    /// Bind opaque tokens by epoch from observations in this task's subhistory. Regular
    /// passes are told apart by their `now`, so no two in one history may share one.
    pub fn observed(history: &History<Call, Answer>, duplicate_edge: bool) -> Self {
        let mut tokens = BTreeMap::new();
        let mut remember = |owner: &Owner| {
            if let Some(token) = &owner.token {
                tokens.entry(owner.epoch).or_insert_with(|| token.clone());
            }
        };
        for op in history.operations() {
            if let Completion::Returned { output, .. } = &op.completion {
                match output {
                    Answer::Granted(h, ..) => remember(h),
                    Answer::State(s) => {
                        if let Some((h, _)) = &s.holder {
                            remember(h);
                        }
                        if let Some((h, _)) = &s.last {
                            remember(h);
                        }
                    }
                    _ => {}
                }
            }
        }
        // A token can name only one generation. In epoch order, keep its first
        // binding. An observation reusing it in a later generation then mismatches,
        // even if that generation began with a claim whose reply was lost.
        let mut issued = HashSet::new();
        tokens.retain(|_, token| issued.insert(token.clone()));
        // A regular pass skips a task silently when its transaction stays busy, which only
        // a write that may have committed can cause. A refusal or Busy commits nothing, so
        // a pass it alone overlaps must still report a due lease.
        let contested_passes = history
            .operations()
            .iter()
            .filter(|pass| {
                matches!(pass.input.op, Op::Expire { all: false })
                    && history.operations().iter().any(|write| {
                        !matches!(write.input.op, Op::Read | Op::Expire { .. })
                            && match &write.completion {
                                Completion::Returned { output, .. } => !refused(output),
                                Completion::Unknown => true,
                            }
                            && pass.returned_at().is_none_or(|end| write.invoked < end)
                            && write.returned_at().is_none_or(|end| pass.invoked < end)
                    })
            })
            .map(|pass| pass.input.now)
            .collect();
        Self {
            duplicate_edge,
            tokens,
            contested_passes,
        }
    }

    fn claim(&self, s: &mut State, who: &AgentId, now: Timestamp, lease: SignedDuration) -> Answer {
        let until = now + lease;
        let mode = if let Some((h, end)) = &mut s.holder {
            if h.agent == *who {
                *end = until.max(*end);
                return Answer::Granted(h.clone(), *end, ClaimMode::Fresh, Repeat::AlreadyYours);
            }
            if *end > now {
                return Answer::Held(h.agent.clone());
            }
            s.last = Some((h.clone(), ClaimEnd::Expired));
            ClaimMode::TakeOverExpired
        } else {
            match s.status {
                Status::Blocked => return Answer::NotReady(NotReady::Blocked),
                Status::Closed => return Answer::NotReady(NotReady::Closed),
                _ => ClaimMode::Fresh,
            }
        };
        s.epoch = s.epoch.next().unwrap();
        let h = Owner {
            agent: who.clone(),
            epoch: s.epoch,
            token: self.tokens.get(&s.epoch).cloned(),
        };
        s.holder = Some((h.clone(), until));
        s.status = Status::InProgress;
        Answer::Granted(h, until, mode, Repeat::New)
    }

    fn apply(&self, s: &mut State, call: &Call) -> Result<Answer, Answer> {
        let now = call.now;
        match &call.op {
            Op::Claim(who, lease) => return Ok(self.claim(s, who, now, *lease)),
            Op::Renew(t, lease) => {
                let h = s.holding(t)?.clone();
                let (end, mode) = if let Some((_, end)) = s.holder {
                    (end.max(now + *lease), RenewMode::Extended)
                } else {
                    s.last = None;
                    (now + *lease, RenewMode::Revived)
                };
                s.holder = Some((h, end));
                s.status = Status::InProgress;
                return Ok(Answer::Renewed(end, mode));
            }
            Op::Release(t) => {
                s.last = Some((s.holding(t)?.clone(), ClaimEnd::Released));
                s.holder = None;
                s.status = Status::Open;
            }
            Op::Close(c, o) => self.settle(s, c, Action::Close(*o))?,
            Op::Block(c) => self.settle(s, c, Action::Block)?,
            Op::Unblock | Op::Reopen => {
                let action = if matches!(call.op, Op::Unblock) {
                    Action::Unblock
                } else {
                    Action::Reopen
                };
                s.status = transition(s.status, action).map_err(Answer::Rule)?;
                s.outcome = None;
            }
            Op::Expire { all } => {
                if let Some((h, end)) = &s.holder
                    && (*all || *end <= now)
                {
                    let expired = Answer::Expired(h.agent.clone());
                    s.last = Some((h.clone(), ClaimEnd::Expired));
                    s.holder = None;
                    // With #595, VoidRound would set a round flag on this task. Expiry of a
                    // void round would close as superseded here instead of reopening.
                    s.status = Status::Open;
                    return Ok(expired);
                }
                return Ok(Answer::Kept);
            }
            Op::Read => {}
        }
        Ok(Answer::State(Box::new(s.clone())))
    }

    fn settle(&self, s: &mut State, c: &Credential, action: Action) -> Result<(), Answer> {
        let from = match (c, &s.holder) {
            (Credential::Token(t), _) => {
                s.holding(t)?;
                Status::InProgress
            }
            (Credential::NoToken, Some((h, _))) => {
                return Err(Answer::Held(h.agent.clone()));
            }
            _ => s.status,
        };
        let to = match transition(from, action) {
            Err(RuleViolation::DoneNeedsClaim) if *c == Credential::Force => Status::Closed,
            r => r.map_err(Answer::Rule)?,
        };
        if let Action::Close(o) = action {
            if o == Outcome::Duplicate && !self.duplicate_edge {
                return Err(Answer::MissingEdge);
            }
            s.outcome = Some(o);
        }
        if let Some((h, _)) = s.holder.take() {
            s.last = Some((h, ClaimEnd::Released));
        }
        if let Some((_, ended)) = &mut s.last {
            *ended = ClaimEnd::Released;
        }
        s.status = to;
        Ok(())
    }
}

impl State {
    fn holding(&self, t: &ClaimToken) -> Result<&Owner, Answer> {
        let lost = match (&self.holder, &self.last) {
            (Some((h, _)), _) if h.token.as_ref() == Some(t) => return Ok(h),
            (Some(_), _) => LeaseLost::HeldByAnother,
            (_, Some((h, end))) if h.token.as_ref() == Some(t) => {
                if *end == ClaimEnd::Expired {
                    return Ok(h);
                }
                LeaseLost::Released
            }
            (_, Some(_)) => LeaseLost::ClaimedSince,
            _ => LeaseLost::UnknownToken,
        };
        Err(Answer::Lost(lost))
    }
}

impl Model for LeaseLife {
    type Input = Call;
    type Output = Answer;
    type State = State;
    fn init(&self) -> State {
        State {
            status: Status::Open,
            outcome: None,
            epoch: ClaimEpoch::NEVER,
            holder: None,
            last: None,
        }
    }
    fn step(&self, s: &State, c: &Call, a: &Answer) -> Option<State> {
        // expire_leases skips a busy candidate silently. expire_all reports Busy and
        // may already have committed earlier tasks; the recorder marks those unknown.
        if *a == Answer::Busy && !matches!(c.op, Op::Read | Op::Expire { .. }) {
            return Some(s.clone());
        }
        if *a == Answer::NotReported && matches!(c.op, Op::Expire { all: false }) {
            if self.contested_passes.contains(&c.now) {
                return Some(s.clone());
            }
            return self.step(s, c, &Answer::Kept);
        }
        let mut after = s.clone();
        let expected = self.apply(&mut after, c).unwrap_or_else(|refusal| refusal);
        (expected == *a).then_some(after)
    }
    fn step_unseen(&self, s: &State, c: &Call) -> Option<State> {
        let mut after = s.clone();
        self.apply(&mut after, c).ok()?;
        (after != *s).then_some(after)
    }
    fn changes_nothing(&self, c: &Call, a: &Answer) -> bool {
        matches!(c.op, Op::Read) || matches!(a, Answer::NotReported | Answer::Kept) || refused(a)
    }
}

/// An answer from a call that committed nothing: it gave up busy or was refused.
fn refused(a: &Answer) -> bool {
    matches!(
        a,
        Answer::Busy
            | Answer::Lost(_)
            | Answer::Held(_)
            | Answer::NotReady(_)
            | Answer::Rule(_)
            | Answer::MissingEdge
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{Client, Recorder, check};

    const LEASE: SignedDuration = SignedDuration::from_secs(60);

    fn call(seconds: i64, op: Op) -> Call {
        Call {
            now: Timestamp::UNIX_EPOCH + SignedDuration::from_secs(seconds),
            op,
        }
    }

    #[test]
    fn lost_claim_reply_expiry_and_revival_at_the_boundary() {
        let log = Recorder::new();
        let who: AgentId = "mac:worker".parse().unwrap();
        let token = ClaimToken::from_hex("1".repeat(64)).unwrap();
        let client = Client(0);
        let claim = call(0, Op::Claim(who.clone(), LEASE));
        log.invoke(client, claim.clone()).unknown();
        // A repeat binds the token of the unknown claim and keeps its epoch.
        log.invoke(client, claim).returned(Answer::Granted(
            Owner {
                agent: who.clone(),
                epoch: ClaimEpoch::NEVER.next().unwrap(),
                token: Some(token.clone()),
            },
            Timestamp::UNIX_EPOCH + LEASE,
            ClaimMode::Fresh,
            Repeat::AlreadyYours,
        ));
        log.invoke(client, call(59, Op::Expire { all: false }))
            .returned(Answer::Kept);
        log.invoke(client, call(60, Op::Expire { all: false }))
            .returned(Answer::Expired(who));
        log.invoke(client, call(61, Op::Renew(token.clone(), LEASE)))
            .returned(Answer::Renewed(call(121, Op::Read).now, RenewMode::Revived));
        let h = log.history();
        let model = LeaseLife::observed(&h, false);
        assert!(check(&model, &h).is_ok());
        log.invoke(client, call(62, Op::Renew(token, LEASE)))
            .returned(Answer::Lost(LeaseLost::Released));
        assert!(check(&model, &log.history()).is_err());
    }

    #[test]
    fn a_takeover_ends_the_old_claim_and_a_repeat_cannot_shorten_the_lease() {
        let log = Recorder::new();
        let a = Owner {
            agent: "mac:first".parse().unwrap(),
            epoch: ClaimEpoch::NEVER.next().unwrap(),
            token: Some(ClaimToken::from_hex("1".repeat(64)).unwrap()),
        };
        let b = Owner {
            agent: "mac:second".parse().unwrap(),
            epoch: a.epoch.next().unwrap(),
            token: Some(ClaimToken::from_hex("2".repeat(64)).unwrap()),
        };
        let end = call(120, Op::Read).now;
        for (n, who, mode, repeat, until) in [
            (0, &a, ClaimMode::Fresh, Repeat::New, call(60, Op::Read).now),
            (60, &b, ClaimMode::TakeOverExpired, Repeat::New, end),
            (55, &b, ClaimMode::Fresh, Repeat::AlreadyYours, end),
        ] {
            log.invoke(Client(0), call(n, Op::Claim(who.agent.clone(), LEASE)))
                .returned(Answer::Granted(who.clone(), until, mode, repeat));
        }
        log.invoke(Client(0), call(61, Op::Release(a.token.clone().unwrap())))
            .returned(Answer::Lost(LeaseLost::HeldByAnother));
        let mut state = State {
            status: Status::InProgress,
            outcome: None,
            epoch: b.epoch,
            holder: Some((b, end)),
            last: Some((a, ClaimEnd::Expired)),
        };
        log.invoke(Client(0), call(62, Op::Read))
            .returned(Answer::State(Box::new(state.clone())));
        let h = log.history();
        assert!(check(&LeaseLife::observed(&h, false), &h).is_ok());
        state.last = None;
        log.invoke(Client(0), call(62, Op::Read))
            .returned(Answer::State(Box::new(state)));
        let h = log.history();
        assert!(check(&LeaseLife::observed(&h, false), &h).is_err());
    }

    #[test]
    fn a_short_renewal_keeps_a_long_lease() {
        let owner = Owner {
            agent: "mac:worker".parse().unwrap(),
            epoch: ClaimEpoch::NEVER.next().unwrap(),
            token: Some(ClaimToken::from_hex("1".repeat(64)).unwrap()),
        };
        let longer = SignedDuration::from_secs(300);
        let end = call(300, Op::Read).now;
        let claim = call(0, Op::Claim(owner.agent.clone(), longer));
        let granted = Answer::Granted(owner.clone(), end, ClaimMode::Fresh, Repeat::New);
        let log = Recorder::new();
        log.invoke(Client(0), claim.clone())
            .returned(granted.clone());
        // The claim's answer binds its token to the epoch.
        let model = LeaseLife::observed(&log.history(), false);
        let claimed = model.step(&model.init(), &claim, &granted).unwrap();
        let renew = call(10, Op::Renew(owner.token.unwrap(), LEASE));
        let kept = Answer::Renewed(end, RenewMode::Extended);
        let shortened = Answer::Renewed(call(70, Op::Read).now, RenewMode::Extended);
        assert!(model.step(&claimed, &renew, &kept).is_some());
        assert!(model.step(&claimed, &renew, &shortened).is_none());
    }

    /// A regular pass that leaves a due lease alone is excused only by an overlapping
    /// write that may have committed, never by a refusal.
    #[test]
    fn only_a_committed_write_excuses_a_skipped_due_lease() {
        let owner = Owner {
            agent: "mac:worker".parse().unwrap(),
            epoch: ClaimEpoch::NEVER.next().unwrap(),
            token: Some(ClaimToken::from_hex("1".repeat(64)).unwrap()),
        };
        let wrong = ClaimToken::from_hex("2".repeat(64)).unwrap();
        for (overlap, answer, excused) in [
            (
                Op::Release(wrong),
                Answer::Lost(LeaseLost::HeldByAnother),
                false,
            ),
            (
                Op::Claim(owner.agent.clone(), SignedDuration::from_secs(1)),
                Answer::Granted(
                    owner.clone(),
                    Timestamp::UNIX_EPOCH + LEASE,
                    ClaimMode::Fresh,
                    Repeat::AlreadyYours,
                ),
                true,
            ),
        ] {
            let log = Recorder::new();
            log.invoke(Client(0), call(0, Op::Claim(owner.agent.clone(), LEASE)))
                .returned(Answer::Granted(
                    owner.clone(),
                    Timestamp::UNIX_EPOCH + LEASE,
                    ClaimMode::Fresh,
                    Repeat::New,
                ));
            let pass = log.invoke(Client(9), call(60, Op::Expire { all: false }));
            log.invoke(Client(1), call(1, overlap)).returned(answer);
            pass.returned(Answer::NotReported);
            let h = log.history();
            assert_eq!(check(&LeaseLife::observed(&h, false), &h).is_ok(), excused);
        }
    }

    #[test]
    fn a_lost_takeover_cannot_reuse_the_previous_holders_token() {
        let log = Recorder::new();
        let mut owner = Owner {
            agent: "mac:first".parse().unwrap(),
            epoch: ClaimEpoch::NEVER.next().unwrap(),
            token: Some(ClaimToken::from_hex("1".repeat(64)).unwrap()),
        };
        log.invoke(Client(0), call(0, Op::Claim(owner.agent.clone(), LEASE)))
            .returned(Answer::Granted(
                owner.clone(),
                Timestamp::UNIX_EPOCH + LEASE,
                ClaimMode::Fresh,
                Repeat::New,
            ));
        owner.agent = "mac:second".parse().unwrap();
        owner.epoch = owner.epoch.next().unwrap();
        log.invoke(Client(1), call(60, Op::Claim(owner.agent.clone(), LEASE)))
            .unknown();
        log.invoke(Client(1), call(61, Op::Claim(owner.agent.clone(), LEASE)))
            .returned(Answer::Granted(
                owner,
                call(121, Op::Read).now,
                ClaimMode::Fresh,
                Repeat::AlreadyYours,
            ));
        let h = log.history();
        assert!(check(&LeaseLife::observed(&h, false), &h).is_err());
    }

    #[test]
    fn every_holder_outcome_ends_the_claim_as_released() {
        let owner = Owner {
            agent: "mac:worker".parse().unwrap(),
            epoch: ClaimEpoch::NEVER.next().unwrap(),
            token: Some(ClaimToken::from_hex("1".repeat(64)).unwrap()),
        };
        for outcome in [
            Outcome::Done,
            Outcome::Duplicate,
            Outcome::Superseded,
            Outcome::Wontfix,
        ] {
            let log = Recorder::new();
            log.invoke(Client(0), call(0, Op::Claim(owner.agent.clone(), LEASE)))
                .returned(Answer::Granted(
                    owner.clone(),
                    Timestamp::UNIX_EPOCH + LEASE,
                    ClaimMode::Fresh,
                    Repeat::New,
                ));
            let token = owner.token.clone().unwrap();
            let closed = State {
                status: Status::Closed,
                outcome: Some(outcome),
                epoch: owner.epoch,
                holder: None,
                last: Some((owner.clone(), ClaimEnd::Released)),
            };
            log.invoke(
                Client(0),
                call(1, Op::Close(Credential::Token(token.clone()), outcome)),
            )
            .returned(Answer::State(Box::new(closed)));
            log.invoke(Client(0), call(2, Op::Renew(token, LEASE)))
                .returned(Answer::Lost(LeaseLost::Released));
            let h = log.history();
            assert!(check(&LeaseLife::observed(&h, true), &h).is_ok());
            assert_eq!(
                check(&LeaseLife::observed(&h, false), &h).is_err(),
                outcome == Outcome::Duplicate
            );
        }
    }

    #[test]
    fn done_from_open_requires_force() {
        let model = LeaseLife::observed(&History::default(), false);
        let open = model.init();
        let mut closed = open.clone();
        closed.status = Status::Closed;
        closed.outcome = Some(Outcome::Done);
        let answer = Answer::State(Box::new(closed));
        let close = |credential| call(0, Op::Close(credential, Outcome::Done));
        assert!(
            model
                .step(&open, &close(Credential::Force), &answer)
                .is_some()
        );
        assert!(
            model
                .step(&open, &close(Credential::NoToken), &answer)
                .is_none()
        );
        assert!(
            model
                .step(
                    &open,
                    &close(Credential::NoToken),
                    &Answer::Rule(RuleViolation::DoneNeedsClaim)
                )
                .is_some()
        );
    }
}
