//! The claim lifecycle as a whole, over short sequences of every action by two
//! workers and an orchestrator: claim, renew, release, close and block with a token
//! (the worker's latest, or an older one of its own); close and block without one
//! or with `--force`; the reaper and `musterd admin expire-all`, unblock, reopen and
//! defer; a blocker reopening and closing; and the clock moving on.
//!
//! A model of the store applies each decision as docs/concurrency.md says, writing
//! the `last_claim` the decision carries as given: a claim's, a renewal's, the
//! reaper's, expire-all's and every holder action's, and it checks each against the value the docs
//! give (docs/data-model.md). Beside it, the test keeps its own
//! account of every token — live, revivable (its claim expired, nothing since) or
//! dead — from the rules in docs/lifecycle.md and ADR 0003, and checks after every
//! step that:
//!
//! - a token's action succeeds only while that token is live or revivable, so a
//!   released token never revives a task and an agent never acts on a task another
//!   holds;
//! - a revive restores only a revivable token, and a dead one is never left in
//!   `claim` or as an expired `last_claim`;
//! - the live holder of a live lease can always renew and release.
//!
//! Every sequence up to [`DEPTH`] steps runs, then [`RANDOM_RUNS`] longer ones from
//! a fixed seed.

use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    AgentId, Blocked, BlockedOn, ClaimDecision, ClaimEnd, ClaimEpoch, ClaimMode, ClaimToken,
    Closure, Credential, ExpiryDecision, HolderAction, HolderDecision, HolderRefusal, LastClaim,
    LeasePolicy, Outcome, Priority, Readiness, ReadinessFacts, RenewDecision, Revision, Status,
    Task, TaskKind, TaskParts, TaskState, Title, assess, decide_claim, decide_expire_all,
    decide_expiry, decide_holder_action, decide_renewal,
};

/// Every sequence of this many steps runs.
const DEPTH: usize = 4;
/// Then this many random sequences of [`RANDOM_LEN`] steps.
const RANDOM_RUNS: usize = 4000;
const RANDOM_LEN: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Who {
    A,
    B,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Claim(Who),
    Renew(Who),
    /// A worker renews, or closes, with the first token it was ever given, once it
    /// has been given a newer one: a stale holder.
    StaleRenew(Who),
    StaleClose(Who),
    Release(Who),
    CloseDone(Who),
    Block(Who),
    /// The orchestrator closes, with this outcome, with or without `--force`.
    OrchClose(Outcome, bool),
    /// The orchestrator blocks, with or without `--force`.
    OrchBlock(bool),
    Reap,
    /// `musterd admin expire-all`, after a restore: it ends a live lease too.
    ExpireAll,
    Unblock,
    Reopen,
    Defer,
    ClearDefer,
    /// The task's one blocker reopens, or closes again.
    ToggleBlocker,
    Wait(i64),
}

const STEPS: [Step; 26] = [
    Step::Claim(Who::A),
    Step::Claim(Who::B),
    Step::StaleRenew(Who::A),
    Step::StaleClose(Who::B),
    Step::Renew(Who::A),
    Step::Renew(Who::B),
    Step::Release(Who::A),
    Step::Release(Who::B),
    Step::CloseDone(Who::A),
    Step::CloseDone(Who::B),
    Step::Block(Who::A),
    Step::Block(Who::B),
    Step::OrchClose(Outcome::Done, true),
    Step::OrchClose(Outcome::Wontfix, false),
    Step::OrchClose(Outcome::Done, false),
    Step::OrchBlock(true),
    Step::OrchBlock(false),
    Step::Reap,
    Step::ExpireAll,
    Step::Unblock,
    Step::Reopen,
    Step::Defer,
    Step::ClearDefer,
    Step::ToggleBlocker,
    Step::Wait(10),
    Step::Wait(5),
];

/// The test's own account of a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Truth {
    /// The task's live claim, whether or not its lease ran out.
    Live,
    /// Its claim expired (the reaper ended it) and nothing since killed it.
    Revivable,
    /// Released, taken over, claimed since, or taken back: it may never act again.
    Dead,
}

#[derive(Debug, Clone)]
struct World {
    task: Task,
    blocker: Status,
    now: Timestamp,
    minted: u8,
    /// Every token each worker was given, oldest first; it presents the last.
    tokens: [Vec<ClaimToken>; 2],
    /// The account, by token, of every token ever minted.
    truth: Vec<(ClaimToken, Truth)>,
}

fn agent(w: Who) -> AgentId {
    match w {
        Who::A => "mac:a".parse().unwrap(),
        Who::B => "mac:b".parse().unwrap(),
    }
}

fn slot(w: Who) -> usize {
    match w {
        Who::A => 0,
        Who::B => 1,
    }
}

fn policy() -> LeasePolicy {
    LeasePolicy::default()
}

/// `l`, marked released: how a claim that ends, or an expired `last_claim` a block or
/// close takes back, is recorded.
fn released(l: &LastClaim) -> LastClaim {
    LastClaim {
        ended: ClaimEnd::Released,
        ..l.clone()
    }
}

/// An `Err` unless a decision's `last_claim` is the one the docs give.
fn expect_last(
    what: &str,
    got: Option<&LastClaim>,
    docs: Option<&LastClaim>,
) -> Result<(), String> {
    if got == docs {
        Ok(())
    } else {
        Err(format!("{what} left last_claim {got:?}, not {docs:?}"))
    }
}

impl World {
    fn new() -> Self {
        let t0: Timestamp = "2026-11-24T00:00:00Z".parse().unwrap();
        let task = Task::new(TaskParts {
            procedure: None,
            serves: None,
            decisions: Vec::new(),
            id: "uwb-17".parse().unwrap(),
            title: Title::new("t").unwrap(),
            body: String::new(),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            state: TaskState::Open,
            labels: BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            last_claim: None,
            claim_epoch: ClaimEpoch::NEVER,
            defer_until: None,
            rank: None,
            rev: Revision::FIRST,
            created_by: None,
            created_at: t0,
            updated_at: t0,
        })
        .unwrap();
        Self {
            task,
            blocker: Status::Closed,
            now: t0,
            minted: 0,
            tokens: [Vec::new(), Vec::new()],
            truth: Vec::new(),
        }
    }

    fn truth(&self, t: &ClaimToken) -> Truth {
        self.truth
            .iter()
            .find(|(k, _)| k == t)
            .map_or(Truth::Dead, |(_, v)| *v)
    }

    fn set(&mut self, t: &ClaimToken, v: Truth) {
        for (k, old) in &mut self.truth {
            if k == t {
                *old = v;
            }
        }
    }

    /// Kills every live or revivable token: a new claim, a take-back or a holder
    /// giving its claim up leaves none of them able to act.
    fn kill_all(&mut self) {
        for (_, v) in &mut self.truth {
            *v = Truth::Dead;
        }
    }

    fn blockers(&self) -> [Status; 1] {
        [self.blocker]
    }

    fn readiness(&self) -> Readiness {
        let blockers = self.blockers();
        assess(&ReadinessFacts {
            run_step: None,
            spawn_round: muster_core::SpawnRound::None,
            status: self.task.status(),
            kind: TaskKind::Task,
            claim: self.task.claim(),
            blocker_statuses: &blockers,
            defer_until: self.task.defer_until,
            parent_defer_until: None,
            now: self.now,
        })
    }

    /// Rebuilds the task with a new state and `last_claim`, as the store writes them.
    fn write(&mut self, state: TaskState, last_claim: Option<LastClaim>, epoch: ClaimEpoch) {
        let mut p = self.task.clone().into_parts();
        p.state = state;
        p.last_claim = last_claim;
        p.claim_epoch = epoch;
        p.updated_at = self.now;
        self.task = Task::new(p).expect("the store wrote a task that breaks an invariant");
    }

    fn state_for(&self, to: Status, outcome: Outcome) -> TaskState {
        match to {
            Status::Open => TaskState::Open,
            Status::Blocked => TaskState::Blocked(Blocked {
                reason: "r".into(),
                on: BlockedOn::Person,
                since: self.now,
            }),
            Status::Closed => TaskState::Closed(Closure {
                outcome,
                report: None,
            }),
            Status::InProgress => unreachable!("an action other than renew moved to in_progress"),
        }
    }

    fn mint(&mut self) -> ClaimToken {
        self.minted += 1;
        let hex = format!("{:064x}", self.minted);
        let t = ClaimToken::from_hex(hex).unwrap();
        self.truth.push((t.clone(), Truth::Live));
        t
    }

    /// Applies one step; an `Err` names the rule it broke.
    fn step(&mut self, s: Step) -> Result<(), String> {
        match s {
            Step::Claim(w) => self.claim(w),
            Step::Renew(w) => self.renew(self.latest(w)),
            Step::StaleRenew(w) => self.renew(self.stale(w)),
            Step::StaleClose(w) => self.holder(
                self.stale(w),
                HolderAction::Close(Outcome::Done),
                Outcome::Done,
            ),
            Step::Release(w) => self.holder(self.latest(w), HolderAction::Release, Outcome::Done),
            Step::CloseDone(w) => self.holder(
                self.latest(w),
                HolderAction::Close(Outcome::Done),
                Outcome::Done,
            ),
            Step::Block(w) => self.holder(self.latest(w), HolderAction::Block, Outcome::Done),
            Step::OrchClose(o, force) => self.orchestrator(HolderAction::Close(o), o, force),
            Step::OrchBlock(force) => self.orchestrator(HolderAction::Block, Outcome::Done, force),
            Step::Reap => self.expire(false),
            Step::ExpireAll => self.expire(true),
            Step::Unblock | Step::Reopen => {
                let from = if s == Step::Unblock {
                    Status::Blocked
                } else {
                    Status::Closed
                };
                if self.task.status() == from {
                    let last = self.task.last_claim().cloned();
                    let epoch = self.task.claim_epoch();
                    self.write(TaskState::Open, last, epoch);
                }
                Ok(())
            }
            Step::Defer | Step::ClearDefer => {
                if self.task.status() == Status::Open {
                    let mut p = self.task.clone().into_parts();
                    p.defer_until =
                        (s == Step::Defer).then(|| self.now + SignedDuration::from_mins(30));
                    self.task = Task::new(p).unwrap();
                }
                Ok(())
            }
            Step::ToggleBlocker => {
                self.blocker = if self.blocker == Status::Closed {
                    Status::Open
                } else {
                    Status::Closed
                };
                Ok(())
            }
            Step::Wait(mins) => {
                self.now += SignedDuration::from_mins(mins);
                Ok(())
            }
        }
    }

    fn claim(&mut self, w: Who) -> Result<(), String> {
        let blockers = self.blockers();
        let facts = ReadinessFacts {
            run_step: None,
            spawn_round: muster_core::SpawnRound::None,
            status: self.task.status(),
            kind: TaskKind::Task,
            claim: self.task.claim(),
            blocker_statuses: &blockers,
            defer_until: self.task.defer_until,
            parent_defer_until: None,
            now: self.now,
        };
        match decide_claim(&agent(w), &facts, self.task.last_claim()) {
            ClaimDecision::Take { mode, last_claim } => {
                let old = self.task.claim().cloned();
                if (mode == ClaimMode::TakeOverExpired) != old.is_some() {
                    return Err(format!("{mode:?} with claim {old:?}"));
                }
                if let Some(c) = &old
                    && (!c.is_expired(self.now) || c.agent == agent(w))
                {
                    return Err("took over a live lease, or the claimant's own".into());
                }
                self.kill_all();
                let token = self.mint();
                let epoch = self.task.claim_epoch().next().unwrap();
                // A takeover moves the old claim to `last_claim` as expired; a fresh
                // claim keeps it as it was.
                let docs = match &old {
                    Some(c) => Some(LastClaim::of(c, ClaimEnd::Expired)),
                    None => self.task.last_claim().cloned(),
                };
                if last_claim != docs {
                    return Err(format!("{mode:?} left last_claim {last_claim:?}"));
                }
                let claim = muster_core::Claim {
                    agent: agent(w),
                    token: token.clone(),
                    epoch,
                    claimed_at: self.now,
                    lease_until: self.now + policy().lease,
                    lease: None,
                };
                self.write(TaskState::InProgress(claim), last_claim, epoch);
                self.tokens[slot(w)].push(token);
                Ok(())
            }
            ClaimDecision::AlreadyYours => {
                let Some(mut c) = self.task.claim().cloned() else {
                    return Err("AlreadyYours on a task nobody holds".into());
                };
                if c.agent != agent(w) || self.truth(&c.token) != Truth::Live {
                    return Err("AlreadyYours for an agent that doesn't hold the task".into());
                }
                c.lease_until = self.now + policy().lease;
                if self.tokens[slot(w)].last() != Some(&c.token) {
                    return Err("AlreadyYours returned a token the claimant wasn't given".into());
                }
                let (last, epoch) = (self.task.last_claim().cloned(), self.task.claim_epoch());
                self.write(TaskState::InProgress(c), last, epoch);
                Ok(())
            }
            ClaimDecision::Refuse(_) => Ok(()),
        }
    }

    /// The reaper, deciding with [`decide_expiry`], or, with `all`, expire-all,
    /// deciding with [`decide_expire_all`]: the reaper ends a lease that ran out,
    /// expire-all any claim, and both end it the same way.
    fn expire(&mut self, all: bool) -> Result<(), String> {
        let ends = self
            .task
            .claim()
            .filter(|c| all || c.is_expired(self.now))
            .cloned();
        let decision = if all {
            decide_expire_all(&self.task)
        } else {
            decide_expiry(&self.task, self.now)
        };
        match (decision, ends) {
            (
                ExpiryDecision::Expire {
                    to,
                    holder,
                    last_claim,
                },
                Some(c),
            ) => {
                if to != Status::Open || holder != c.agent {
                    return Err(format!("expired to {to:?} for {holder}"));
                }
                // The claim moves to `last_claim` as expired, so it stays revivable.
                if last_claim != LastClaim::of(&c, ClaimEnd::Expired) {
                    return Err(format!("the expiry left last_claim {last_claim:?}"));
                }
                self.set(&c.token, Truth::Revivable);
                let epoch = self.task.claim_epoch();
                let state = self.state_for(to, Outcome::Done);
                self.write(state, Some(last_claim), epoch);
                Ok(())
            }
            (ExpiryDecision::Keep, None) => Ok(()),
            (d, ends) => Err(format!("{d:?} with claim to end {ends:?}")),
        }
    }

    /// The token a worker presents: the last it was given.
    fn latest(&self, w: Who) -> Option<ClaimToken> {
        self.tokens[slot(w)].last().cloned()
    }

    /// The first token a worker was given, once it holds a newer one.
    fn stale(&self, w: Who) -> Option<ClaimToken> {
        let given = &self.tokens[slot(w)];
        (given.len() > 1).then(|| given[0].clone())
    }

    fn renew(&mut self, token: Option<ClaimToken>) -> Result<(), String> {
        let Some(token) = token else {
            return Ok(());
        };
        let truth = self.truth(&token);
        let live_lease = self
            .task
            .claim()
            .is_some_and(|c| c.token == token && !c.is_expired(self.now));
        match decide_renewal(&token, &self.task, self.readiness(), self.now, &policy()) {
            RenewDecision::Extend { until } => {
                if truth != Truth::Live {
                    return Err(format!("a {truth:?} token extended a lease"));
                }
                let mut c = self.task.claim().cloned().ok_or("Extend without a claim")?;
                c.lease_until = until;
                let (last, epoch) = (self.task.last_claim().cloned(), self.task.claim_epoch());
                self.write(TaskState::InProgress(c), last, epoch);
                Ok(())
            }
            RenewDecision::Revive { until, last_claim } => {
                if truth != Truth::Revivable {
                    return Err(format!("a {truth:?} token revived the task"));
                }
                // The record was the revived claim, so none is left.
                if last_claim.is_some() {
                    return Err(format!("a revive left last_claim {last_claim:?}"));
                }
                let last = self
                    .task
                    .last_claim()
                    .cloned()
                    .ok_or("Revive without last_claim")?;
                let claim = muster_core::Claim {
                    agent: last.agent,
                    token: last.token,
                    epoch: last.epoch,
                    claimed_at: self.now,
                    lease_until: until,
                    lease: None,
                };
                self.set(&token, Truth::Live);
                let epoch = self.task.claim_epoch();
                self.write(TaskState::InProgress(claim), last_claim, epoch);
                Ok(())
            }
            RenewDecision::Lost(why) if live_lease => {
                Err(format!("the holder of a live lease lost it: {why}"))
            }
            RenewDecision::Lost(_) => Ok(()),
        }
    }

    /// A worker closing, blocking or releasing with a token it was given.
    fn holder(
        &mut self,
        token: Option<ClaimToken>,
        action: HolderAction,
        outcome: Outcome,
    ) -> Result<(), String> {
        let Some(token) = token else {
            return Ok(());
        };
        let truth = self.truth(&token);
        let live_lease = self
            .task
            .claim()
            .is_some_and(|c| c.token == token && !c.is_expired(self.now));
        let cred = Credential::Token(token.clone());
        let decision = decide_holder_action(action, &cred, &self.task, self.readiness(), self.now);
        let epoch = self.task.claim_epoch();
        match decision {
            Ok(HolderDecision::Apply { to, last_claim }) => {
                if truth != Truth::Live {
                    return Err(format!("a {truth:?} token's {action:?} applied"));
                }
                // The holder's claim ends, as released.
                let c = self
                    .task
                    .claim()
                    .ok_or("a token's Apply on a task nobody holds")?;
                expect_last(
                    &format!("{action:?}"),
                    last_claim.as_ref(),
                    Some(&LastClaim::of(c, ClaimEnd::Released)),
                )?;
                self.set(&token, Truth::Dead);
                let state = self.state_for(to, outcome);
                self.write(state, last_claim, epoch);
                Ok(())
            }
            Ok(HolderDecision::Revive { to, last_claim }) => {
                if truth != Truth::Revivable {
                    return Err(format!("a {truth:?} token revived the task to {action:?}"));
                }
                // Revived and ended in one transaction: the claim ends as released.
                let docs = self.task.last_claim().map(released);
                expect_last(
                    &format!("a revived {action:?}"),
                    last_claim.as_ref(),
                    docs.as_ref(),
                )?;
                self.set(&token, Truth::Dead);
                let state = self.state_for(to, outcome);
                self.write(state, last_claim, epoch);
                Ok(())
            }
            Ok(HolderDecision::ReleaseExpired { last_claim }) => {
                if truth != Truth::Revivable || action != HolderAction::Release {
                    return Err(format!("ReleaseExpired for a {truth:?} token's {action:?}"));
                }
                let docs = self.task.last_claim().map(released);
                expect_last("ReleaseExpired", Some(&last_claim), docs.as_ref())?;
                self.set(&token, Truth::Dead);
                let state = self.task.state().clone();
                self.write(state, Some(last_claim), epoch);
                Ok(())
            }
            Ok(d @ (HolderDecision::Force { .. } | HolderDecision::Supersede { .. })) => {
                Err(format!("{d:?} for a token"))
            }
            // A release kills a live or revivable token whatever the task's readiness.
            Err(e)
                if action == HolderAction::Release && (live_lease || truth == Truth::Revivable) =>
            {
                Err(format!("a {truth:?} token couldn't release: {e}"))
            }
            Err(_) => Ok(()),
        }
    }

    /// The orchestrator, with no token, or with `--force`.
    fn orchestrator(
        &mut self,
        action: HolderAction,
        outcome: Outcome,
        force: bool,
    ) -> Result<(), String> {
        let cred = if force {
            Credential::Force
        } else {
            Credential::NoToken
        };
        let decision = decide_holder_action(action, &cred, &self.task, self.readiness(), self.now);
        let epoch = self.task.claim_epoch();
        match decision {
            Ok(HolderDecision::Apply { to, last_claim }) => {
                if self.task.claim().is_some() {
                    return Err("an unforced or forced Apply on a held task".into());
                }
                // A block or close of a task nobody holds marks its last claim released.
                let docs = self.task.last_claim().map(released);
                expect_last(
                    &format!("an unheld {action:?}"),
                    last_claim.as_ref(),
                    docs.as_ref(),
                )?;
                // A take-back: a reaped holder can't revive the task afterwards.
                self.kill_all();
                let state = self.state_for(to, outcome);
                self.write(state, last_claim, epoch);
                Ok(())
            }
            Ok(HolderDecision::Force {
                to,
                holder,
                last_claim,
            }) => {
                let c = self
                    .task
                    .claim()
                    .cloned()
                    .ok_or("Force on a task nobody holds")?;
                if !force
                    || holder != c.agent
                    || last_claim != LastClaim::of(&c, ClaimEnd::Released)
                {
                    return Err(format!(
                        "a bad Force: force {force}, {holder}, {last_claim:?}"
                    ));
                }
                self.kill_all();
                let state = self.state_for(to, outcome);
                self.write(state, Some(last_claim), epoch);
                Ok(())
            }
            Ok(d) => Err(format!("{d:?} for the orchestrator")),
            Err(HolderRefusal::HeldBy { .. }) if !force && self.task.claim().is_some() => Ok(()),
            Err(e) if force && self.task.claim().is_some() => {
                Err(format!("--force on a held task was refused: {e}"))
            }
            Err(_) => Ok(()),
        }
    }

    /// The account and the task as stored agree.
    fn check(&self) -> Result<(), String> {
        if let Some(c) = self.task.claim()
            && self.truth(&c.token) != Truth::Live
        {
            return Err(format!("claim holds a {:?} token", self.truth(&c.token)));
        }
        if let Some(l) = self.task.last_claim()
            && l.ended == ClaimEnd::Expired
            && self.task.claim().is_none()
            && self.truth(&l.token) != Truth::Revivable
        {
            return Err(format!(
                "last_claim keeps a {:?} token as expired",
                self.truth(&l.token)
            ));
        }
        let live = self.truth.iter().filter(|(_, v)| *v != Truth::Dead).count();
        if live > 1 {
            return Err(format!("{live} tokens can act at once"));
        }
        Ok(())
    }
}

fn run(steps: &[Step]) -> Result<(), String> {
    let mut w = World::new();
    for (i, s) in steps.iter().enumerate() {
        w.step(*s)
            .and_then(|()| w.check())
            .map_err(|e| format!("step {i} {s:?} of {steps:?}: {e}"))?;
    }
    Ok(())
}

/// Depth-first over every sequence of `depth` steps, sharing prefixes.
fn exhaust(w: &World, trail: &mut Vec<Step>, depth: usize) -> Result<usize, String> {
    if depth == 0 {
        return Ok(1);
    }
    let mut n = 0;
    for s in STEPS {
        let mut next = w.clone();
        trail.push(s);
        next.step(s)
            .and_then(|()| next.check())
            .map_err(|e| format!("{trail:?}: {e}"))?;
        n += exhaust(&next, trail, depth - 1)?;
        trail.pop();
    }
    Ok(n)
}

#[test]
fn no_sequence_lets_a_dead_token_act_or_two_tokens_hold_a_task() {
    // Waits of 5 and 10 minutes reach a 15-minute lease's end exactly
    // (`lease_until == now`) and cross it. A second start, with A's claim already
    // made, buys the exhaustive sequences one more step after it.
    let mut claimed = World::new();
    claimed.step(Step::Claim(Who::A)).unwrap();
    for start in [World::new(), claimed] {
        let n = exhaust(&start, &mut Vec::new(), DEPTH).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(n, STEPS.len().pow(u32::try_from(DEPTH).unwrap()));
    }

    // xorshift64*, fixed seed.
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };
    for _ in 0..RANDOM_RUNS {
        let steps: Vec<Step> = (0..RANDOM_LEN)
            .map(|_| {
                let r = next();
                // One step in eight waits 20 minutes, so a lease runs out in one go.
                if r % 8 == 0 {
                    Step::Wait(20)
                } else {
                    STEPS[usize::try_from((r >> 8) % u64::try_from(STEPS.len()).unwrap()).unwrap()]
                }
            })
            .collect();
        run(&steps).unwrap_or_else(|e| panic!("{e}"));
    }
}

/// The scenarios the rules were written for, so a reader sees them run.
#[test]
fn the_take_back_and_release_scenarios_end_with_the_reaped_token_dead() {
    use Step::{Block, Claim, OrchBlock, OrchClose, Reap, Release, Renew, Reopen, Unblock, Wait};
    for steps in [
        // A's lease is reaped; the orchestrator blocks, then unblocks; A renews.
        &[
            Claim(Who::A),
            Wait(20),
            Reap,
            OrchBlock(false),
            Unblock,
            Renew(Who::A),
        ][..],
        // The same with `close --force --outcome done`, then a reopen.
        &[
            Claim(Who::A),
            Wait(20),
            Reap,
            OrchClose(Outcome::Done, true),
            Reopen,
            Renew(Who::A),
        ],
        // A releases the reaped claim, then a renewal arrives.
        &[
            Claim(Who::A),
            Wait(20),
            Reap,
            Release(Who::A),
            Renew(Who::A),
        ],
        // A hung but renewing worker is taken back with `block --force`.
        &[
            Claim(Who::A),
            OrchBlock(true),
            Unblock,
            Renew(Who::A),
            Block(Who::A),
        ],
        // B takes over A's expired lease; A renews and closes.
        &[
            Claim(Who::A),
            Wait(20),
            Claim(Who::B),
            Renew(Who::A),
            Step::CloseDone(Who::A),
        ],
    ] {
        run(steps).unwrap_or_else(|e| panic!("{e}"));
        let mut w = World::new();
        for s in steps {
            w.step(*s).unwrap();
        }
        assert!(
            w.task.claim().is_none_or(|c| c.agent != agent(Who::A)),
            "{steps:?}"
        );
    }
}

/// Expire-all ends a live lease, and the holder, still alive, revives it by
/// renewing, unless another agent claimed the task first.
#[test]
fn expire_all_ends_a_live_lease_that_its_holder_revives_unless_claimed_since() {
    use Step::{Claim, ExpireAll, Renew};
    for (steps, holder) in [
        (&[Claim(Who::A), ExpireAll, Renew(Who::A)][..], Who::A),
        (
            &[Claim(Who::A), ExpireAll, Claim(Who::B), Renew(Who::A)],
            Who::B,
        ),
    ] {
        run(steps).unwrap_or_else(|e| panic!("{e}"));
        let mut w = World::new();
        for s in &steps[..2] {
            w.step(*s).unwrap();
        }
        // The lease was live, yet the claim ended, as expired.
        assert_eq!(w.task.status(), Status::Open, "{steps:?}");
        assert_eq!(
            w.task.last_claim().map(|l| l.ended),
            Some(ClaimEnd::Expired),
            "{steps:?}"
        );
        for s in &steps[2..] {
            w.step(*s).unwrap();
        }
        assert_eq!(
            w.task.claim().map(|c| c.agent.clone()),
            Some(agent(holder)),
            "{steps:?}"
        );
    }
}
