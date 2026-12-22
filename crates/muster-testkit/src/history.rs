//! The linearizability checker for the concurrency suite (docs/testing.md, "History check"): a
//! history of requests and answers, and whether some order of the operations, consistent with
//! real time, explains every answer.
//!
//! - **Recording.** Racing clients share one [`Recorder`]. Each call is recorded twice: when it
//!   is invoked, before its request is sent ([`Recorder::invoke`]), and when its answer has
//!   arrived ([`Pending::returned`]). Both read one logical clock, an atomic counter, so two
//!   events never share a [`Tick`] and the order of ticks is the order in which the events
//!   happened: operation `a` precedes `b` in real time when `a` returned before `b` was
//!   invoked. The clients run in one test process, so a counter they share serves better than
//!   timestamps, which can tie.
//! - **An answer nobody saw.** A call that failed in a way that leaves its effect unknown (a
//!   timeout, a cut connection) is finished with [`Pending::unknown`]. It may have taken
//!   effect at any point after its invocation, or never: the checker may place it anywhere
//!   after its invocation, through [`Model::step_unseen`], or leave it out.
//! - **The model.** A [`Model`] is the sequential specification: from a state, whether an
//!   answer is one the object could give to an input, and the state after it. The model is
//!   the object's whole behaviour; the checker knows nothing else about it.
//! - **The check.** [`check`] searches for a linearization, depth first, with the Wing and Gong
//!   algorithm and Lowe's memo of the configurations (the operations placed, and the model's
//!   state) already found to lead nowhere. An operation can go next when no other operation
//!   still to place returned before it was invoked. An operation whose answer shows it changed
//!   nothing (a refused claim, a read: [`Model::changes_nothing`]) is placed as soon as it can
//!   go, without trying the others first: placing it earlier never stops a linearization that
//!   places it later, so the search doesn't branch on it. The search is deterministic: it
//!   tries the operations in the order they were invoked.
//! - **Locality.** A history is linearizable when its subhistory on each object is (Herlihy and
//!   Wing), so a history of many tasks is split by task ([`History::split_by`]) and each part
//!   checked against a model of one task, which keeps the search small.
//!
//! [`TaskClaims`] is the model of one task's claims and releases, the operations of the claim
//! race (docs/concurrency.md, "How a claim stays atomic").

pub mod lease;

use core::fmt;
use core::hash::Hash;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use muster_core::{AgentId, ClaimEpoch, ClaimToken, Repeat};

// ---------------------------------------------------------------------------------------------
// Histories
// ---------------------------------------------------------------------------------------------

/// A point on a history's one clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tick(pub u64);

/// A client of the object, the process or connection that made a call: for reports only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Client(pub u32);

/// How a call ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Completion<O> {
    /// Its answer arrived at `at`.
    Returned {
        /// When the answer arrived.
        at: Tick,
        /// The answer.
        output: O,
    },
    /// Nobody saw its answer: it may have taken effect at any point after its invocation, or
    /// never.
    Unknown,
}

/// One call: who made it, what it asked, when, and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operation<I, O> {
    /// Who made it.
    pub client: Client,
    /// What it asked.
    pub input: I,
    /// When it was invoked, before its request was sent.
    pub invoked: Tick,
    /// How it ended.
    pub completion: Completion<O>,
}

impl<I, O> Operation<I, O> {
    /// A call invoked at `invoked` whose answer, `output`, arrived at `returned`.
    ///
    /// # Panics
    ///
    /// When `returned` isn't after `invoked`.
    pub fn returned(client: Client, input: I, invoked: u64, returned: u64, output: O) -> Self {
        assert!(
            invoked < returned,
            "a call returns after it is invoked: {invoked} then {returned}"
        );
        Self {
            client,
            input,
            invoked: Tick(invoked),
            completion: Completion::Returned {
                at: Tick(returned),
                output,
            },
        }
    }

    /// A call invoked at `invoked` whose answer nobody saw.
    pub fn unknown(client: Client, input: I, invoked: u64) -> Self {
        Self {
            client,
            input,
            invoked: Tick(invoked),
            completion: Completion::Unknown,
        }
    }

    /// When its answer arrived, if it did.
    pub fn returned_at(&self) -> Option<Tick> {
        match self.completion {
            Completion::Returned { at, .. } => Some(at),
            Completion::Unknown => None,
        }
    }
}

/// The calls made on an object, in no particular order: their ticks order them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct History<I, O> {
    operations: Vec<Operation<I, O>>,
}

impl<I, O> Default for History<I, O> {
    fn default() -> Self {
        Self {
            operations: Vec::new(),
        }
    }
}

impl<I, O> History<I, O> {
    /// A history of `operations`.
    pub fn new(operations: Vec<Operation<I, O>>) -> Self {
        Self { operations }
    }

    /// The calls, in the order they were recorded or given.
    pub fn operations(&self) -> &[Operation<I, O>] {
        &self.operations
    }

    /// How many calls.
    pub fn len(&self) -> usize {
        self.operations.len()
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.operations.is_empty()
    }

    /// The history split into one per object: `split` names each call's object and what it
    /// asked of it. The whole is linearizable exactly when each part is on its own
    /// (linearizability is local), and the parts are far quicker to check.
    ///
    /// Locality holds only when every call acts on the one object `split` names, and its
    /// answer depends on that object alone. A claim of the next ready task, which picks among
    /// tasks, or a link, which reads and writes the graph across tasks, is not such a call: a
    /// history with them can't be split this way.
    pub fn split_by<K: Ord, J>(self, split: impl Fn(I) -> (K, J)) -> BTreeMap<K, History<J, O>> {
        let mut parts: BTreeMap<K, History<J, O>> = BTreeMap::new();
        for op in self.operations {
            let (key, input) = split(op.input);
            parts.entry(key).or_default().operations.push(Operation {
                client: op.client,
                input,
                invoked: op.invoked,
                completion: op.completion,
            });
        }
        parts
    }
}

// ---------------------------------------------------------------------------------------------
// Recording
// ---------------------------------------------------------------------------------------------

/// Records the calls of racing clients on one clock. Cloning it shares the record.
#[derive(Debug)]
pub struct Recorder<I, O> {
    shared: Arc<Shared<I, O>>,
}

impl<I, O> Clone for Recorder<I, O> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

#[derive(Debug)]
struct Shared<I, O> {
    clock: AtomicU64,
    operations: Mutex<Vec<Operation<I, O>>>,
}

impl<I, O> Default for Recorder<I, O> {
    fn default() -> Self {
        Self::new()
    }
}

impl<I, O> Recorder<I, O> {
    /// A recorder with no calls.
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                clock: AtomicU64::new(0),
                operations: Mutex::new(Vec::new()),
            }),
        }
    }

    fn tick(&self) -> Tick {
        Tick(self.shared.clock.fetch_add(1, Ordering::SeqCst))
    }

    /// Records that `client` is about to send `input`. Call it before the request is sent,
    /// and finish the call with [`Pending::returned`] once its answer has arrived.
    pub fn invoke(&self, client: Client, input: I) -> Pending<I, O> {
        Pending {
            recorder: self.clone(),
            call: Some((client, input, self.tick())),
        }
    }

    /// The calls finished so far. A call still pending isn't in it.
    pub fn history(&self) -> History<I, O>
    where
        I: Clone,
        O: Clone,
    {
        History::new(
            self.shared
                .operations
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
    }

    fn finish(&self, client: Client, input: I, invoked: Tick, completion: Completion<O>) {
        self.shared
            .operations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Operation {
                client,
                input,
                invoked,
                completion,
            });
    }
}

/// A call invoked and not yet finished. Dropping it unfinished, as a panicking client does,
/// records its answer as unknown.
#[derive(Debug)]
#[must_use = "finish the call with `returned` or `unknown`"]
pub struct Pending<I, O> {
    recorder: Recorder<I, O>,
    call: Option<(Client, I, Tick)>,
}

impl<I, O> Pending<I, O> {
    /// Records that the call's answer, `output`, has arrived. Call it as soon as the answer
    /// is in hand, before anything else the client does.
    pub fn returned(mut self, output: O) {
        if let Some((client, input, invoked)) = self.call.take() {
            let at = self.recorder.tick();
            self.recorder
                .finish(client, input, invoked, Completion::Returned { at, output });
        }
    }

    /// Records that nobody saw the call's answer: it may or may not have taken effect.
    pub fn unknown(mut self) {
        if let Some((client, input, invoked)) = self.call.take() {
            self.recorder
                .finish(client, input, invoked, Completion::Unknown);
        }
    }
}

impl<I, O> Drop for Pending<I, O> {
    fn drop(&mut self) {
        if let Some((client, input, invoked)) = self.call.take() {
            self.recorder
                .finish(client, input, invoked, Completion::Unknown);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The model and the check
// ---------------------------------------------------------------------------------------------

/// A sequential specification: the object's behaviour, one call at a time.
pub trait Model {
    /// What a call asks.
    type Input;
    /// What a call is answered.
    type Output;
    /// The object's state. The checker compares and hashes it to remember dead ends.
    type State: Clone + Eq + Hash;

    /// The state before any call.
    fn init(&self) -> Self::State;

    /// The state after `input` is answered `output` in `state`, or `None` when the object
    /// couldn't give that answer there.
    fn step(
        &self,
        state: &Self::State,
        input: &Self::Input,
        output: &Self::Output,
    ) -> Option<Self::State>;

    /// The state after `input` takes effect in `state` with an answer nobody saw, or `None`
    /// when it can't take effect there. A call whose answer is unknown may also never take
    /// effect; the checker tries that without asking.
    fn step_unseen(&self, state: &Self::State, input: &Self::Input) -> Option<Self::State>;

    /// Whether `output` shows that `input` changed nothing, in every state where it is a
    /// possible answer: a read, a refusal. The checker places such a call as soon as it can
    /// go and is a possible answer, without trying the other orders: placing it earlier never
    /// stops a linearization that places it later. `false`, the default, is always safe.
    fn changes_nothing(&self, input: &Self::Input, output: &Self::Output) -> bool {
        let _ = (input, output);
        false
    }
}

/// A linearization: the order the calls took effect in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Linearization {
    /// Indexes into the history's [`History::operations`], in the order they took effect.
    /// A call whose answer is unknown and that never took effect isn't in it.
    pub order: Vec<usize>,
}

/// No order explains the history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotLinearizable {
    /// The longest order the search found that explains a prefix of the history: indexes
    /// into its [`History::operations`].
    pub longest: Vec<usize>,
    /// The calls that could have gone next after [`Self::longest`] by real time, none of
    /// which the model allowed there.
    pub stuck: Vec<usize>,
}

impl NotLinearizable {
    /// The calls in `longest` and `stuck`, one per line, to read why the check failed.
    pub fn explain<I: fmt::Debug, O: fmt::Debug>(&self, history: &History<I, O>) -> String {
        let line = |i: &usize| {
            let op = &history.operations[*i];
            format!(
                "  #{i} {:?} at {:?}: {:?} -> {:?}",
                op.client, op.invoked, op.input, op.completion
            )
        };
        let longest: Vec<String> = self.longest.iter().map(line).collect();
        let stuck: Vec<String> = self.stuck.iter().map(line).collect();
        format!(
            "not linearizable. The longest explained prefix ({} calls):\n{}\nand none of these \
             could go next:\n{}",
            longest.len(),
            longest.join("\n"),
            stuck.join("\n")
        )
    }
}

/// The calls still to place, ordered for finding which can go next.
struct Remaining {
    /// Every call not yet placed, by invocation.
    by_invocation: BTreeSet<(Tick, usize)>,
    /// Every call not yet placed whose answer arrived, by its arrival.
    by_return: BTreeSet<(Tick, usize)>,
    /// The placed calls, as bits of a set, for the memo.
    placed: Vec<u64>,
}

impl Remaining {
    fn place<I, O>(&mut self, i: usize, op: &Operation<I, O>) {
        self.by_invocation.remove(&(op.invoked, i));
        if let Some(at) = op.returned_at() {
            self.by_return.remove(&(at, i));
        }
        self.placed[i / 64] |= 1 << (i % 64);
    }

    fn unplace<I, O>(&mut self, i: usize, op: &Operation<I, O>) {
        self.by_invocation.insert((op.invoked, i));
        if let Some(at) = op.returned_at() {
            self.by_return.insert((at, i));
        }
        self.placed[i / 64] &= !(1 << (i % 64));
    }

    /// The calls that can go next: those invoked before every call still to place had
    /// returned, in the order they were invoked.
    fn next(&self) -> Vec<usize> {
        let first_return = self.by_return.first().map(|(at, _)| *at);
        self.by_invocation
            .iter()
            .take_while(|(invoked, _)| first_return.is_none_or(|at| *invoked <= at))
            .map(|(_, i)| *i)
            .collect()
    }
}

/// One choice point of the search: the calls that could go next from it, and the state.
struct Frame<S> {
    /// The call placed to reach this frame, and the state before it, to undo it.
    placed: Option<(usize, S)>,
    state: S,
    choices: Vec<usize>,
    tried: usize,
}

/// Whether some order of `history`'s calls, consistent with real time, explains every answer
/// under `model`: the order found, or the longest explained prefix.
///
/// # Errors
///
/// [`NotLinearizable`] when no order does.
pub fn check<M: Model>(
    model: &M,
    history: &History<M::Input, M::Output>,
) -> Result<Linearization, NotLinearizable> {
    let ops = history.operations();
    let mut remaining = Remaining {
        by_invocation: ops
            .iter()
            .enumerate()
            .map(|(i, o)| (o.invoked, i))
            .collect(),
        by_return: ops
            .iter()
            .enumerate()
            .filter_map(|(i, o)| o.returned_at().map(|at| (at, i)))
            .collect(),
        placed: vec![0; ops.len().div_ceil(64)],
    };
    // Configurations (calls placed, state) from which no order explains the rest.
    let mut dead: HashSet<(Vec<u64>, M::State)> = HashSet::new();
    let mut order: Vec<usize> = Vec::new();
    let mut longest: (Vec<usize>, Vec<usize>) = (Vec::new(), Vec::new());
    let init = model.init();
    let mut stack = vec![Frame {
        placed: None,
        choices: choices(model, ops, &remaining, &init),
        state: init,
        tried: 0,
    }];
    while let Some(top) = stack.last_mut() {
        // Every call whose answer arrived is placed: the calls left, if any, are unknown
        // ones that never took effect.
        if remaining.by_return.is_empty() {
            return Ok(Linearization { order });
        }
        let mut next = None;
        while top.tried < top.choices.len() {
            let i = top.choices[top.tried];
            top.tried += 1;
            if let Some(after) = apply(model, &ops[i], &top.state) {
                remaining.place(i, &ops[i]);
                if dead.contains(&(remaining.placed.clone(), after.clone())) {
                    remaining.unplace(i, &ops[i]);
                } else {
                    next = Some((i, after));
                    break;
                }
            }
        }
        if let Some((i, after)) = next {
            let before = top.state.clone();
            order.push(i);
            if order.len() > longest.0.len() {
                longest = (order.clone(), Vec::new());
            }
            let choices = choices(model, ops, &remaining, &after);
            stack.push(Frame {
                placed: Some((i, before)),
                state: after,
                choices,
                tried: 0,
            });
        } else {
            // A dead end: remember it, and undo the call that led here.
            if order.len() == longest.0.len() && longest.1.is_empty() {
                longest.1 = remaining.next();
            }
            let Some(frame) = stack.pop() else {
                break;
            };
            dead.insert((remaining.placed.clone(), frame.state));
            if let Some((i, _)) = frame.placed {
                remaining.unplace(i, &ops[i]);
                order.pop();
            }
        }
    }
    Err(NotLinearizable {
        longest: longest.0,
        stuck: longest.1,
    })
}

/// The state after `op` takes effect in `state`, if its answer allows it there.
fn apply<M: Model>(
    model: &M,
    op: &Operation<M::Input, M::Output>,
    state: &M::State,
) -> Option<M::State> {
    match &op.completion {
        Completion::Returned { output, .. } => model.step(state, &op.input, output),
        Completion::Unknown => model.step_unseen(state, &op.input),
    }
}

/// The calls to try next from `state`: every call that can go next by real time, or only the
/// first of them whose answer changes nothing ([`Model::changes_nothing`]) and is possible in
/// `state`, since placing that one first loses nothing.
fn choices<M: Model>(
    model: &M,
    ops: &[Operation<M::Input, M::Output>],
    remaining: &Remaining,
    state: &M::State,
) -> Vec<usize> {
    let next = remaining.next();
    let unchanged = next.iter().copied().find(|i| match &ops[*i].completion {
        Completion::Returned { output, .. } => {
            model.changes_nothing(&ops[*i].input, output)
                && model.step(state, &ops[*i].input, output).is_some()
        }
        Completion::Unknown => false,
    });
    match unchanged {
        Some(i) => vec![i],
        None => next,
    }
}

// ---------------------------------------------------------------------------------------------
// The model of one task's claims
// ---------------------------------------------------------------------------------------------

/// A call on one task in the claim race.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TaskCall {
    /// `agent` claims the task (`Store::claim` by id), with a lease long enough that it
    /// never runs out during the test.
    Claim {
        /// Who claims.
        agent: AgentId,
    },
    /// `agent` releases the task, presenting `token` (`Store::release`).
    Release {
        /// Who releases.
        agent: AgentId,
        /// The token it presents.
        token: ClaimToken,
    },
}

/// How the store answered a [`TaskCall`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TaskAnswer {
    /// The claim was granted: a new claim, or the caller's own returned again.
    Granted {
        /// The claim's token.
        token: ClaimToken,
        /// The claim's epoch.
        epoch: ClaimEpoch,
        /// Whether the caller already held the task.
        repeat: Repeat,
    },
    /// Another agent holds the task: exit 3.
    AlreadyClaimed {
        /// The holder named.
        holder: AgentId,
    },
    /// The release ended the claim.
    Released,
    /// The token holds no claim of the task: exit 4.
    LeaseLost,
    /// A conflict outlasted the retries and nothing was written: exit 5.
    Busy,
}

/// The model of one task under claims and releases, with leases that never run out: an
/// `open` task is claimed with a new token at the next epoch; the holder's own claim returns
/// its token; anyone else's is refused naming the holder; a release with the holder's token
/// opens the task, and any other token is "lease lost". A busy answer changed nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct TaskClaims;

/// The state of one task in [`TaskClaims`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TaskState {
    /// The holder, if the task is claimed.
    pub holder: Option<Holder>,
    /// The task's `claim_epoch`: how many claims it has had.
    pub epoch: ClaimEpoch,
}

/// Who holds a task in [`TaskClaims`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Holder {
    /// The holding agent.
    pub agent: AgentId,
    /// Its token; `None` while it is known only from a claim whose answer nobody saw.
    pub token: Option<ClaimToken>,
}

impl Holder {
    fn holds(&self, token: &ClaimToken) -> bool {
        self.token.as_ref().is_none_or(|t| t == token)
    }
}

impl Model for TaskClaims {
    type Input = TaskCall;
    type Output = TaskAnswer;
    type State = TaskState;

    fn init(&self) -> TaskState {
        TaskState {
            holder: None,
            epoch: ClaimEpoch::NEVER,
        }
    }

    fn step(&self, state: &TaskState, input: &TaskCall, output: &TaskAnswer) -> Option<TaskState> {
        match (input, &state.holder, output) {
            (_, _, TaskAnswer::Busy) => Some(state.clone()),
            (
                TaskCall::Claim { agent },
                None,
                TaskAnswer::Granted {
                    token,
                    epoch,
                    repeat: Repeat::New,
                },
            ) => (Some(*epoch) == state.epoch.next()).then(|| TaskState {
                holder: Some(Holder {
                    agent: agent.clone(),
                    token: Some(token.clone()),
                }),
                epoch: *epoch,
            }),
            (
                TaskCall::Claim { agent },
                Some(holder),
                TaskAnswer::Granted {
                    token,
                    epoch,
                    repeat: Repeat::AlreadyYours,
                },
            ) => (holder.agent == *agent && holder.holds(token) && *epoch == state.epoch).then(
                || TaskState {
                    holder: Some(Holder {
                        agent: agent.clone(),
                        token: Some(token.clone()),
                    }),
                    epoch: *epoch,
                },
            ),
            (
                TaskCall::Claim { agent },
                Some(holder),
                TaskAnswer::AlreadyClaimed { holder: named },
            ) => (holder.agent != *agent && holder.agent == *named).then(|| state.clone()),
            (TaskCall::Release { agent, token }, Some(holder), TaskAnswer::Released) => {
                (holder.agent == *agent && holder.holds(token)).then_some(TaskState {
                    holder: None,
                    epoch: state.epoch,
                })
            }
            (TaskCall::Release { token, .. }, holder, TaskAnswer::LeaseLost) => holder
                .as_ref()
                .is_none_or(|h| h.token.as_ref() != Some(token))
                .then(|| state.clone()),
            _ => None,
        }
    }

    fn step_unseen(&self, state: &TaskState, input: &TaskCall) -> Option<TaskState> {
        match (input, &state.holder) {
            (TaskCall::Claim { agent }, None) => Some(TaskState {
                holder: Some(Holder {
                    agent: agent.clone(),
                    token: None,
                }),
                epoch: state.epoch.next()?,
            }),
            (TaskCall::Release { agent, token }, Some(holder))
                if holder.agent == *agent && holder.holds(token) =>
            {
                Some(TaskState {
                    holder: None,
                    epoch: state.epoch,
                })
            }
            // A claim of a held task and a release with another token change nothing.
            _ => Some(state.clone()),
        }
    }

    fn changes_nothing(&self, _: &TaskCall, output: &TaskAnswer) -> bool {
        matches!(
            output,
            TaskAnswer::AlreadyClaimed { .. } | TaskAnswer::LeaseLost | TaskAnswer::Busy
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------------------------
    // Two classic objects, a register and a queue, to test the checker on
    // -----------------------------------------------------------------------------------------

    /// A read/write register holding an integer, 0 at first.
    struct Register;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Rw {
        Read,
        Write(u32),
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum RwAnswer {
        Value(u32),
        Ok,
    }

    impl Model for Register {
        type Input = Rw;
        type Output = RwAnswer;
        type State = u32;
        fn init(&self) -> u32 {
            0
        }
        fn step(&self, state: &u32, input: &Rw, output: &RwAnswer) -> Option<u32> {
            match (input, output) {
                (Rw::Read, RwAnswer::Value(v)) => (v == state).then_some(*state),
                (Rw::Write(v), RwAnswer::Ok) => Some(*v),
                _ => None,
            }
        }
        fn step_unseen(&self, state: &u32, input: &Rw) -> Option<u32> {
            match input {
                Rw::Read => Some(*state),
                Rw::Write(v) => Some(*v),
            }
        }
        fn changes_nothing(&self, input: &Rw, _: &RwAnswer) -> bool {
            *input == Rw::Read
        }
    }

    /// A FIFO queue of integers; a dequeue of an empty queue answers `None`.
    struct Queue;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Q {
        Enq(u32),
        Deq,
    }

    impl Model for Queue {
        type Input = Q;
        type Output = Option<u32>;
        type State = Vec<u32>;
        fn init(&self) -> Vec<u32> {
            Vec::new()
        }
        fn step(&self, state: &Vec<u32>, input: &Q, output: &Option<u32>) -> Option<Vec<u32>> {
            match (input, output) {
                (Q::Enq(v), None) => {
                    let mut s = state.clone();
                    s.push(*v);
                    Some(s)
                }
                (Q::Deq, got) => (state.first() == got.as_ref()).then(|| {
                    let mut s = state.clone();
                    if !s.is_empty() {
                        s.remove(0);
                    }
                    s
                }),
                (Q::Enq(_), Some(_)) => None,
            }
        }
        fn step_unseen(&self, state: &Vec<u32>, input: &Q) -> Option<Vec<u32>> {
            let mut s = state.clone();
            match input {
                Q::Enq(v) => s.push(*v),
                Q::Deq if !s.is_empty() => {
                    s.remove(0);
                }
                Q::Deq => {}
            }
            Some(s)
        }
    }

    const A: Client = Client(0);
    const B: Client = Client(1);
    const C: Client = Client(2);

    fn w(c: Client, v: u32, from: u64, to: u64) -> Operation<Rw, RwAnswer> {
        Operation::returned(c, Rw::Write(v), from, to, RwAnswer::Ok)
    }

    fn r(c: Client, v: u32, from: u64, to: u64) -> Operation<Rw, RwAnswer> {
        Operation::returned(c, Rw::Read, from, to, RwAnswer::Value(v))
    }

    fn register(ops: Vec<Operation<Rw, RwAnswer>>) -> Result<Linearization, NotLinearizable> {
        check(&Register, &History::new(ops))
    }

    fn enq(c: Client, v: u32, from: u64, to: u64) -> Operation<Q, Option<u32>> {
        Operation::returned(c, Q::Enq(v), from, to, None)
    }

    fn deq(c: Client, v: Option<u32>, from: u64, to: u64) -> Operation<Q, Option<u32>> {
        Operation::returned(c, Q::Deq, from, to, v)
    }

    fn queue(ops: Vec<Operation<Q, Option<u32>>>) -> Result<Linearization, NotLinearizable> {
        check(&Queue, &History::new(ops))
    }

    #[test]
    fn an_empty_history_is_linearizable() {
        assert_eq!(register(vec![]).unwrap().order, Vec::<usize>::new());
    }

    #[test]
    fn calls_one_after_another_are_checked_in_their_order() {
        assert_eq!(
            register(vec![
                w(A, 1, 0, 1),
                r(B, 1, 2, 3),
                w(A, 2, 4, 5),
                r(B, 2, 6, 7)
            ])
            .unwrap()
            .order,
            [0, 1, 2, 3]
        );
        // The same calls, one after another, with a stale read: no order explains it.
        let e = register(vec![w(A, 1, 0, 1), r(B, 0, 2, 3)]).unwrap_err();
        assert_eq!(e.longest, [0]);
        assert_eq!(e.stuck, [1]);
    }

    #[test]
    fn a_read_of_a_value_never_written_is_not_linearizable() {
        assert!(register(vec![w(A, 1, 0, 3), r(B, 2, 1, 2)]).is_err());
    }

    /// A write overlapping two reads: the reads may see the old value and then the new one,
    /// but not the new one and then the old one (the "new-old inversion").
    #[test]
    fn reads_overlapping_a_write_may_see_either_value_but_never_go_back() {
        let ok = register(vec![w(A, 1, 0, 10), r(B, 0, 1, 2), r(C, 1, 3, 4)]).unwrap();
        assert_eq!(ok.order, [1, 0, 2]);
        let both_new = register(vec![w(A, 1, 0, 10), r(B, 1, 1, 2), r(C, 1, 3, 4)]);
        assert!(both_new.is_ok());
        let both_old = register(vec![w(A, 1, 0, 10), r(B, 0, 1, 2), r(C, 0, 3, 4)]);
        assert!(both_old.is_ok());
        let inversion = register(vec![w(A, 1, 0, 10), r(B, 1, 1, 2), r(C, 0, 3, 4)]);
        assert!(inversion.is_err());
    }

    /// Two concurrent writes, then reads after both: every read sees the same last write.
    #[test]
    fn after_two_overlapping_writes_every_later_read_sees_the_same_one() {
        let base = || vec![w(A, 1, 0, 5), w(B, 2, 1, 6)];
        for last in [1, 2] {
            let mut ops = base();
            ops.extend([r(C, last, 7, 8), r(A, last, 9, 10)]);
            assert!(register(ops).is_ok(), "both read {last}");
        }
        let mut ops = base();
        ops.extend([r(C, 1, 7, 8), r(A, 2, 9, 10)]);
        assert!(register(ops).is_err());
    }

    /// A write of the value the register already holds leaves the state as it is, but it is
    /// still a write: it may not be placed early without trying the other orders, since a
    /// later write it overlaps may need to come before it.
    #[test]
    fn a_write_of_the_value_already_held_is_still_a_write() {
        // B's write of 1 overlaps C's write of 2, and the read after C's sees 1: B went last.
        assert_eq!(
            register(vec![
                w(A, 1, 0, 1),
                w(B, 1, 2, 20),
                w(C, 2, 3, 4),
                r(A, 1, 5, 6)
            ])
            .unwrap()
            .order,
            [0, 2, 1, 3]
        );
    }

    /// A call invoked at the tick another returned overlaps it: neither precedes the other.
    #[test]
    fn calls_that_touch_at_one_tick_overlap() {
        assert!(register(vec![w(A, 1, 0, 3), r(B, 0, 3, 4)]).is_ok());
        assert!(register(vec![w(A, 1, 0, 3), r(B, 0, 4, 5)]).is_err());
    }

    /// Queue histories after Herlihy and Wing's: concurrent enqueues may be dequeued in either
    /// order, ordered ones only in theirs.
    #[test]
    fn herlihy_and_wing_queue_histories() {
        // enq(x) and enq(y) overlap: y may come out first.
        assert!(
            queue(vec![
                enq(A, 1, 0, 3),
                enq(B, 2, 1, 4),
                deq(A, Some(2), 5, 6)
            ])
            .is_ok()
        );
        // enq(x) returned before enq(y) began: x comes out first.
        assert!(
            queue(vec![
                enq(A, 1, 0, 1),
                enq(B, 2, 2, 3),
                deq(A, Some(2), 4, 5)
            ])
            .is_err()
        );
        // A enq(x), B enq(y), A deq -> x, B deq -> y, with B's enqueue overlapping A's dequeue
        // (the paper's own figures are in `herlihy_and_wing_figure_1`).
        assert!(
            queue(vec![
                enq(A, 1, 0, 2),
                enq(B, 2, 1, 5),
                deq(A, Some(1), 3, 4),
                deq(B, Some(2), 6, 7),
            ])
            .is_ok()
        );
        // And one that isn't: y is dequeued twice.
        assert!(
            queue(vec![
                enq(A, 1, 0, 2),
                enq(B, 2, 1, 5),
                deq(A, Some(2), 3, 6),
                deq(C, Some(2), 4, 7),
            ])
            .is_err()
        );
        // A dequeue that finds nothing, while an enqueue is in flight, is fine; after it
        // returned, it isn't.
        assert!(queue(vec![enq(A, 1, 0, 4), deq(B, None, 1, 2)]).is_ok());
        assert!(queue(vec![enq(A, 1, 0, 1), deq(B, None, 2, 3)]).is_err());
    }

    /// A write whose answer nobody saw may have taken effect at any point after its
    /// invocation, or never; but once a read saw it, later reads can't miss it.
    #[test]
    fn a_call_whose_answer_is_unknown_may_take_effect_once_or_never() {
        let lost = || Operation::unknown(A, Rw::Write(1), 0);
        assert_eq!(register(vec![lost(), r(B, 1, 5, 6)]).unwrap().order, [0, 1]);
        assert_eq!(register(vec![lost(), r(B, 0, 5, 6)]).unwrap().order, [1]);
        assert!(register(vec![lost(), r(B, 0, 5, 6), r(B, 1, 7, 8)]).is_ok());
        assert!(register(vec![lost(), r(B, 1, 5, 6), r(B, 0, 7, 8)]).is_err());
        // It can't take effect before it was invoked.
        assert!(register(vec![r(B, 1, 0, 1), Operation::unknown(A, Rw::Write(1), 2)]).is_err());
    }

    #[test]
    fn the_failure_names_the_longest_prefix_and_what_couldnt_follow() {
        let history = History::new(vec![w(A, 1, 0, 1), w(B, 2, 2, 3), r(C, 1, 4, 5)]);
        let e = check(&Register, &history).unwrap_err();
        assert_eq!(e.longest, [0, 1]);
        assert_eq!(e.stuck, [2]);
        let text = e.explain(&history);
        assert!(text.contains("#2 Client(2)"), "{text}");
    }

    // -----------------------------------------------------------------------------------------
    // Recording
    // -----------------------------------------------------------------------------------------

    #[test]
    fn the_recorder_ticks_once_per_event_and_a_dropped_call_is_unknown() {
        let recorder: Recorder<Rw, RwAnswer> = Recorder::new();
        let write = recorder.invoke(A, Rw::Write(1));
        let read = recorder.invoke(B, Rw::Read);
        write.returned(RwAnswer::Ok);
        read.returned(RwAnswer::Value(1));
        drop(recorder.invoke(C, Rw::Write(3)));
        let history = recorder.history();
        assert_eq!(
            history.operations(),
            [
                Operation::returned(A, Rw::Write(1), 0, 2, RwAnswer::Ok),
                Operation::returned(B, Rw::Read, 1, 3, RwAnswer::Value(1)),
                Operation::unknown(C, Rw::Write(3), 4),
            ]
        );
        assert!(check(&Register, &history).is_ok());
    }

    #[test]
    fn clients_on_many_threads_record_one_history() {
        let recorder: Recorder<Rw, RwAnswer> = Recorder::new();
        let register = Arc::new(Mutex::new(0_u32));
        std::thread::scope(|s| {
            for n in 0..8_u32 {
                let (recorder, register) = (recorder.clone(), Arc::clone(&register));
                s.spawn(move || {
                    for k in 0..200 {
                        if (n + k) % 3 == 0 {
                            let v = n * 1000 + k;
                            let call = recorder.invoke(Client(n), Rw::Write(v));
                            *register.lock().unwrap() = v;
                            call.returned(RwAnswer::Ok);
                        } else {
                            let call = recorder.invoke(Client(n), Rw::Read);
                            let v = *register.lock().unwrap();
                            call.returned(RwAnswer::Value(v));
                        }
                    }
                });
            }
        });
        let history = recorder.history();
        assert_eq!(history.len(), 1600);
        let found = check(&Register, &history).unwrap();
        assert_eq!(found.order.len(), 1600);
    }

    // -----------------------------------------------------------------------------------------
    // Generated histories
    // -----------------------------------------------------------------------------------------

    /// A history of `n` calls on a real register, each taking effect at a random instant
    /// between its invocation and its return, so it is linearizable by construction. Up to
    /// `overlap` calls are in flight at once.
    fn generated(rng: &mut fastrand::Rng, n: usize, overlap: u64) -> History<Rw, RwAnswer> {
        // Each call: (invoked, effect, returned), in units of 1/4 tick so they can be spread.
        let mut calls: Vec<(u64, u64, u64, Rw)> = (0..n)
            .map(|k| {
                let invoked = u64::try_from(k).unwrap() * 4 + rng.u64(0..4);
                let returned = invoked + 1 + rng.u64(0..overlap * 4);
                let effect = rng.u64(invoked..returned);
                let input = if rng.bool() {
                    Rw::Write(rng.u32(1..1000))
                } else {
                    Rw::Read
                };
                (invoked, effect, returned, input)
            })
            .collect();
        calls.sort_by_key(|c| c.1);
        let mut value = 0;
        let mut ops = Vec::new();
        for (k, (invoked, _, returned, input)) in calls.into_iter().enumerate() {
            let output = match &input {
                Rw::Read => RwAnswer::Value(value),
                Rw::Write(v) => {
                    value = *v;
                    RwAnswer::Ok
                }
            };
            let client = Client(u32::try_from(k).unwrap());
            ops.push(Operation::returned(
                client, input, invoked, returned, output,
            ));
        }
        rng.shuffle(&mut ops);
        History::new(ops)
    }

    #[test]
    fn generated_linearizable_histories_pass_and_a_changed_read_fails() {
        let mut rng = fastrand::Rng::with_seed(0x5eed);
        for round in 0..200 {
            let history = generated(&mut rng, 60, 1 + round % 8);
            let found = check(&Register, &history)
                .unwrap_or_else(|e| panic!("round {round}: {}", e.explain(&history)));
            assert_eq!(found.order.len(), history.len());
            // The check is deterministic: the same history, the same order.
            assert_eq!(check(&Register, &history).unwrap(), found);
            // A read that answers a value nobody wrote can't be explained.
            let mut ops = history.operations().to_vec();
            if let Some(read) = ops.iter_mut().find(|o| o.input == Rw::Read) {
                read.completion = match read.completion {
                    Completion::Returned { at, .. } => Completion::Returned {
                        at,
                        output: RwAnswer::Value(5000),
                    },
                    Completion::Unknown => Completion::Unknown,
                };
                assert!(
                    check(&Register, &History::new(ops)).is_err(),
                    "round {round}"
                );
            }
        }
    }

    /// Twenty clients claiming one task at once and one winning, a thousand times over:
    /// thousands of overlapping calls, checked quickly, since a refusal never branches.
    #[test]
    fn a_long_history_of_wide_races_checks_quickly() {
        let mut ops = Vec::new();
        let mut tick = 0;
        let mut epoch = ClaimEpoch::NEVER;
        for race in 0..1000_u32 {
            epoch = epoch.next().unwrap();
            let winner = race % 20;
            let token = token(race);
            for n in 0..20_u32 {
                let output = if n == winner {
                    granted(&token, epoch, Repeat::New)
                } else {
                    TaskAnswer::AlreadyClaimed {
                        holder: agent(winner),
                    }
                };
                ops.push(Operation::returned(
                    Client(n),
                    claim(n),
                    tick + u64::from(n),
                    tick + 40 + u64::from(n),
                    output,
                ));
            }
            ops.push(Operation::returned(
                Client(winner),
                release(winner, &token),
                tick + 70,
                tick + 71,
                TaskAnswer::Released,
            ));
            tick += 100;
        }
        let history = History::new(ops);
        let started = std::time::Instant::now();
        assert!(check(&TaskClaims, &history).is_ok());
        // Two winners in the last race: found, without trying every order of the losers.
        // The last race's winner is client 19; client 18 wins too.
        let mut ops = history.operations().to_vec();
        let loser = ops.len() - 3;
        assert_eq!(ops[loser].client, Client(18));
        let Some(at) = ops[loser].returned_at() else {
            panic!("every call returned");
        };
        ops[loser].completion = Completion::Returned {
            at,
            output: granted(&token(7777), epoch, Repeat::New),
        };
        assert!(check(&TaskClaims, &History::new(ops)).is_err());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
    }

    // -----------------------------------------------------------------------------------------
    // The model of one task's claims
    // -----------------------------------------------------------------------------------------

    fn agent(n: u32) -> AgentId {
        format!("mac:racer-{n:02}").parse().unwrap()
    }

    fn token(n: u32) -> ClaimToken {
        ClaimToken::from_hex(format!("{n:064x}")).unwrap()
    }

    fn epoch(n: u32) -> ClaimEpoch {
        (0..n).fold(ClaimEpoch::NEVER, |e, _| e.next().unwrap())
    }

    fn claim(n: u32) -> TaskCall {
        TaskCall::Claim { agent: agent(n) }
    }

    fn release(n: u32, token: &ClaimToken) -> TaskCall {
        TaskCall::Release {
            agent: agent(n),
            token: token.clone(),
        }
    }

    fn granted(token: &ClaimToken, epoch: ClaimEpoch, repeat: Repeat) -> TaskAnswer {
        TaskAnswer::Granted {
            token: token.clone(),
            epoch,
            repeat,
        }
    }

    fn refused(n: u32) -> TaskAnswer {
        TaskAnswer::AlreadyClaimed { holder: agent(n) }
    }

    fn claims(ops: Vec<Operation<TaskCall, TaskAnswer>>) -> Result<Linearization, NotLinearizable> {
        check(&TaskClaims, &History::new(ops))
    }

    fn op(
        n: u32,
        call: TaskCall,
        from: u64,
        to: u64,
        answer: TaskAnswer,
    ) -> Operation<TaskCall, TaskAnswer> {
        Operation::returned(Client(n), call, from, to, answer)
    }

    #[test]
    fn one_winner_and_refusals_that_name_it_are_linearizable() {
        let ok = claims(vec![
            op(1, claim(1), 0, 10, refused(0)),
            op(0, claim(0), 1, 9, granted(&token(1), epoch(1), Repeat::New)),
            op(2, claim(2), 2, 8, refused(0)),
        ])
        .unwrap();
        // The winner goes first, though it was invoked after a loser.
        assert_eq!(ok.order, [1, 0, 2]);
    }

    #[test]
    fn two_winners_of_one_task_are_not_linearizable() {
        assert!(
            claims(vec![
                op(
                    0,
                    claim(0),
                    0,
                    10,
                    granted(&token(1), epoch(1), Repeat::New)
                ),
                op(1, claim(1), 1, 9, granted(&token(2), epoch(1), Repeat::New)),
            ])
            .is_err()
        );
        // Not even at different epochs, with no release between them.
        assert!(
            claims(vec![
                op(
                    0,
                    claim(0),
                    0,
                    10,
                    granted(&token(1), epoch(1), Repeat::New)
                ),
                op(1, claim(1), 1, 9, granted(&token(2), epoch(2), Repeat::New)),
            ])
            .is_err()
        );
    }

    #[test]
    fn a_refusal_must_name_the_holder_and_come_after_the_claim() {
        let win = || op(0, claim(0), 5, 6, granted(&token(1), epoch(1), Repeat::New));
        assert!(claims(vec![win(), op(1, claim(1), 7, 8, refused(0))]).is_ok());
        assert!(claims(vec![win(), op(1, claim(1), 7, 8, refused(2))]).is_err());
        // Refused before the winner's claim was even sent: nobody held the task then.
        assert!(claims(vec![win(), op(1, claim(1), 0, 1, refused(0))]).is_err());
        // Refused by a task nobody ever claimed.
        assert!(claims(vec![op(1, claim(1), 0, 1, refused(0))]).is_err());
    }

    #[test]
    fn claims_after_a_release_take_the_next_epoch_with_a_new_token() {
        let first = || op(0, claim(0), 0, 1, granted(&token(1), epoch(1), Repeat::New));
        let let_go = || op(0, release(0, &token(1)), 2, 3, TaskAnswer::Released);
        assert!(
            claims(vec![
                first(),
                let_go(),
                op(1, claim(1), 4, 5, granted(&token(2), epoch(2), Repeat::New)),
            ])
            .is_ok()
        );
        // The epoch must move by one.
        assert!(
            claims(vec![
                first(),
                let_go(),
                op(1, claim(1), 4, 5, granted(&token(2), epoch(3), Repeat::New)),
            ])
            .is_err()
        );
        // A release with the old token afterwards is lease lost, and can't succeed.
        let after = |answer| {
            claims(vec![
                first(),
                let_go(),
                op(1, claim(1), 4, 5, granted(&token(2), epoch(2), Repeat::New)),
                op(0, release(0, &token(1)), 6, 7, answer),
            ])
        };
        assert!(after(TaskAnswer::LeaseLost).is_ok());
        assert!(after(TaskAnswer::Released).is_err());
    }

    #[test]
    fn the_holders_repeat_returns_its_token_at_its_epoch() {
        let first = || op(0, claim(0), 0, 1, granted(&token(1), epoch(1), Repeat::New));
        assert!(
            claims(vec![
                first(),
                op(
                    0,
                    claim(0),
                    2,
                    3,
                    granted(&token(1), epoch(1), Repeat::AlreadyYours)
                ),
            ])
            .is_ok()
        );
        assert!(
            claims(vec![
                first(),
                op(
                    0,
                    claim(0),
                    2,
                    3,
                    granted(&token(9), epoch(1), Repeat::AlreadyYours)
                ),
            ])
            .is_err()
        );
        // Another agent's repeat isn't one.
        assert!(
            claims(vec![
                first(),
                op(
                    1,
                    claim(1),
                    2,
                    3,
                    granted(&token(1), epoch(1), Repeat::AlreadyYours)
                ),
            ])
            .is_err()
        );
    }

    #[test]
    fn a_release_racing_a_claim_answers_as_one_order() {
        let first = || op(0, claim(0), 0, 1, granted(&token(1), epoch(1), Repeat::New));
        // The release went first, and the claim took the open task.
        assert!(
            claims(vec![
                first(),
                op(0, release(0, &token(1)), 2, 6, TaskAnswer::Released),
                op(1, claim(1), 3, 5, granted(&token(2), epoch(2), Repeat::New)),
            ])
            .is_ok()
        );
        // The claim went first, and was refused.
        assert!(
            claims(vec![
                first(),
                op(0, release(0, &token(1)), 2, 6, TaskAnswer::Released),
                op(1, claim(1), 3, 5, refused(0)),
            ])
            .is_ok()
        );
        // Refused once the release had returned: the task was open.
        assert!(
            claims(vec![
                first(),
                op(0, release(0, &token(1)), 2, 3, TaskAnswer::Released),
                op(1, claim(1), 4, 5, refused(0)),
            ])
            .is_err()
        );
    }

    #[test]
    fn busy_changes_nothing_and_an_unseen_claim_may_hold_the_task() {
        assert!(claims(vec![op(1, claim(1), 0, 1, TaskAnswer::Busy)]).is_ok());
        // A claim whose answer was lost, then others refused naming it, then its repeat
        // learning the token: one order explains it.
        let ops = vec![
            Operation::unknown(Client(0), claim(0), 0),
            op(1, claim(1), 2, 3, refused(0)),
            op(
                0,
                claim(0),
                4,
                5,
                granted(&token(1), epoch(1), Repeat::AlreadyYours),
            ),
            op(0, release(0, &token(1)), 6, 7, TaskAnswer::Released),
            op(1, claim(1), 8, 9, granted(&token(2), epoch(2), Repeat::New)),
        ];
        assert!(claims(ops).is_ok());
        // An unseen claim that never took effect: the next claim is epoch 1.
        let ops = vec![
            Operation::unknown(Client(0), claim(0), 0),
            op(1, claim(1), 2, 3, granted(&token(2), epoch(1), Repeat::New)),
        ];
        assert_eq!(claims(ops).unwrap().order, [1]);
    }

    #[test]
    fn a_history_of_many_tasks_splits_by_task() {
        let ops = vec![
            (
                1,
                op(0, claim(0), 0, 1, granted(&token(1), epoch(1), Repeat::New)),
            ),
            (
                2,
                op(1, claim(1), 2, 3, granted(&token(2), epoch(1), Repeat::New)),
            ),
            (1, op(1, claim(1), 4, 5, refused(0))),
        ];
        let keyed = |(task, o): (u32, Operation<TaskCall, TaskAnswer>)| Operation {
            client: o.client,
            input: (task, o.input),
            invoked: o.invoked,
            completion: o.completion,
        };
        let history = History::new(ops.into_iter().map(keyed).collect());
        let unsplit: Vec<_> = history
            .operations()
            .iter()
            .map(|o| Operation {
                client: o.client,
                input: o.input.1.clone(),
                invoked: o.invoked,
                completion: o.completion.clone(),
            })
            .collect();
        let parts = history.split_by(|(task, call)| (task, call));
        assert_eq!(parts.keys().copied().collect::<Vec<_>>(), [1, 2]);
        assert_eq!(parts[&1].len(), 2);
        for part in parts.values() {
            assert!(check(&TaskClaims, part).is_ok());
        }
        // As one task, the second grant would be a second winner.
        assert!(claims(unsplit).is_err());
    }

    // -----------------------------------------------------------------------------------------
    // Herlihy and Wing's histories, as the paper draws them
    // -----------------------------------------------------------------------------------------

    /// Figure 1 of Herlihy and Wing (1990), the FIFO queue histories H1 to H4, with each
    /// interval's ends in the figure's order. x is 1, y is 2 and z is 3.
    #[test]
    fn herlihy_and_wing_figure_1() {
        // H1, acceptable: B's E(y) lies within A's E(x); B dequeues x, then A dequeues y and
        // begins E(z), which never returns.
        assert!(
            queue(vec![
                enq(A, 1, 0, 3),
                enq(B, 2, 1, 2),
                deq(B, Some(1), 4, 5),
                deq(A, Some(2), 6, 7),
                Operation::unknown(A, Q::Enq(3), 8),
            ])
            .is_ok()
        );
        // H2, not acceptable: E(x) returned before E(y) began, yet y is dequeued first.
        assert!(
            queue(vec![
                enq(A, 1, 0, 1),
                enq(B, 2, 2, 4),
                deq(A, Some(2), 3, 5)
            ])
            .is_err()
        );
        // H3, acceptable: x is dequeued while its enqueue is still pending.
        assert!(
            queue(vec![
                Operation::unknown(A, Q::Enq(1), 0),
                deq(B, Some(1), 1, 2)
            ])
            .is_ok()
        );
        // H4, not acceptable: y is dequeued twice.
        assert!(
            queue(vec![
                enq(A, 1, 0, 2),
                enq(B, 2, 1, 3),
                deq(A, Some(2), 4, 6),
                deq(C, Some(2), 5, 7),
            ])
            .is_err()
        );
    }

    /// Figure 2 of Herlihy and Wing (1990), the register histories H5 and H6 (from Misra):
    /// B's W(1) overlaps A's R(1) and C's W(0), and C's W(0) follows A's R(1). B's read after
    /// its write may see 0 (H5), but not 1 (H6), since W(1) took effect before A's R(1) and
    /// C's W(0) after it.
    #[test]
    fn herlihy_and_wing_figure_2() {
        let h = |last| {
            vec![
                w(A, 0, 0, 1),
                w(B, 1, 2, 7),
                r(A, 1, 3, 4),
                w(C, 0, 5, 6),
                r(B, last, 8, 9),
            ]
        };
        assert!(register(h(0)).is_ok(), "H5");
        assert!(register(h(1)).is_err(), "H6");
    }

    // -----------------------------------------------------------------------------------------
    // The check against the definition, by brute force
    // -----------------------------------------------------------------------------------------

    /// The definition, by brute force: some order of the calls, each placed only when no call
    /// still to place returned before it was invoked, explains every answer, with each call
    /// whose answer is unknown placed once or never.
    fn brute<M: Model>(model: &M, ops: &[Operation<M::Input, M::Output>]) -> bool {
        fn go<M: Model>(
            model: &M,
            ops: &[Operation<M::Input, M::Output>],
            placed: u32,
            state: &M::State,
        ) -> bool {
            let left = |i: usize| placed & (1 << i) == 0;
            if (0..ops.len()).all(|i| !left(i) || ops[i].returned_at().is_none()) {
                return true;
            }
            (0..ops.len()).filter(|i| left(*i)).any(|i| {
                let may_go = (0..ops.len())
                    .filter(|j| left(*j))
                    .all(|j| ops[j].returned_at().is_none_or(|at| at >= ops[i].invoked));
                may_go
                    && apply(model, &ops[i], state)
                        .is_some_and(|next| go(model, ops, placed | (1 << i), &next))
            })
        }
        go(model, ops, 0, &model.init())
    }

    /// A random history of up to 7 calls on one task, from up to 3 agents, each call in
    /// flight for a random interval on distinct ticks, its answers those of a real task with
    /// each call taking effect at a random instant within its interval; then perhaps a call's
    /// answer lost, and perhaps one answer changed, so about half can't be explained.
    fn random_claims(rng: &mut fastrand::Rng) -> Vec<Operation<TaskCall, TaskAnswer>> {
        let n = rng.usize(1..=7);
        // Every tick distinct: shuffle 0..2n and pair them up as (invoked, returned).
        let mut ticks: Vec<u64> = (0..2 * n as u64).collect();
        rng.shuffle(&mut ticks);
        let mut spans: Vec<(u64, u64, u64)> = ticks
            .chunks(2)
            .map(|p| {
                let (inv, ret) = (p[0].min(p[1]), p[0].max(p[1]));
                // The effect, in half ticks, strictly inside the interval.
                (inv, 2 * inv + 1 + rng.u64(0..2 * (ret - inv) - 1), ret)
            })
            .collect();
        spans.sort_by_key(|s| s.1);
        let mut issued: Vec<(u32, ClaimToken)> = Vec::new();
        let mut holder: Option<(u32, ClaimToken)> = None;
        let mut now = ClaimEpoch::NEVER;
        let mut ops = Vec::new();
        for (k, (inv, _, ret)) in spans.into_iter().enumerate() {
            let me = rng.u32(0..3);
            let (call, answer) = if issued.is_empty() || rng.bool() {
                let answer = match &holder {
                    _ if rng.u32(0..8) == 0 => TaskAnswer::Busy,
                    None => {
                        now = now.next().unwrap();
                        let t = token(u32::try_from(issued.len()).unwrap() + 1);
                        issued.push((me, t.clone()));
                        holder = Some((me, t.clone()));
                        granted(&t, now, Repeat::New)
                    }
                    Some((h, t)) if *h == me => granted(t, now, Repeat::AlreadyYours),
                    Some((h, _)) => refused(*h),
                };
                (claim(me), answer)
            } else {
                // A token this agent was given, or one nobody was.
                let (who, t) = if rng.u32(0..4) == 0 {
                    (me, token(99))
                } else {
                    issued[rng.usize(0..issued.len())].clone()
                };
                let answer = match &holder {
                    _ if rng.u32(0..8) == 0 => TaskAnswer::Busy,
                    Some((h, ht)) if *h == who && *ht == t => {
                        holder = None;
                        TaskAnswer::Released
                    }
                    _ => TaskAnswer::LeaseLost,
                };
                (release(who, &t), answer)
            };
            let c = Client(u32::try_from(k).unwrap());
            ops.push(Operation::returned(c, call, inv, ret, answer));
        }
        if rng.u32(0..3) == 0 {
            let k = rng.usize(0..ops.len());
            ops[k].completion = Completion::Unknown;
        }
        if rng.bool() {
            let k = rng.usize(0..ops.len());
            if let Completion::Returned { at, .. } = ops[k].completion {
                let output = match rng.u32(0..6) {
                    0 => granted(&token(rng.u32(1..4)), epoch(rng.u32(1..4)), Repeat::New),
                    1 => granted(
                        &token(rng.u32(1..4)),
                        epoch(rng.u32(1..4)),
                        Repeat::AlreadyYours,
                    ),
                    2 => refused(rng.u32(0..3)),
                    3 => TaskAnswer::Released,
                    4 => TaskAnswer::LeaseLost,
                    _ => TaskAnswer::Busy,
                };
                ops[k].completion = Completion::Returned { at, output };
            }
        }
        rng.shuffle(&mut ops);
        ops
    }

    /// The check, its shortcut for calls that change nothing and its memo included, agrees
    /// with the definition on thousands of small claim histories: it never accepts one that
    /// no order explains, and never rejects one that some order does.
    #[test]
    fn the_check_agrees_with_brute_force_on_small_claim_histories() {
        let mut rng = fastrand::Rng::with_seed(0x9a11);
        let (mut ok, mut bad) = (0, 0);
        for round in 0..5_000 {
            let ops = random_claims(&mut rng);
            let history = History::new(ops.clone());
            let found = check(&TaskClaims, &history);
            assert_eq!(
                found.is_ok(),
                brute(&TaskClaims, &ops),
                "round {round}: {ops:#?}"
            );
            if found.is_ok() {
                ok += 1;
            } else {
                bad += 1;
            }
        }
        // Both verdicts were exercised, often.
        eprintln!("{ok} explained, {bad} not");
        assert!(ok > 1500 && bad > 500, "{ok} explained, {bad} not");
    }
}
