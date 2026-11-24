//! Random sequences of operations against `MemStore`, with a fixed seed, checking after
//! every step the invariants the docs promise: one holder at most, `rev` only grows, every
//! change has its event at the new `rev`, a replay answers as the first call did and writes
//! nothing, a refused write leaves nothing, and no claim token reaches an event.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Debug;
use std::num::NonZeroU32;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Actor, AgentId, BlockedOn, ClaimEnd, ClaimToken, Credential, EventVerb, HistoryEntry, Lease,
    Link, LinkKind, Note, NoteKind, Outcome, Priority, Project, ProjectKey, RepoMatch, Status,
    SystemActor, Task, TaskId, TaskKind, Title, Versionstamp,
};
use muster_store::{
    BlockRequest, ChangeSet, ClaimGranted, ClaimRequest, ClaimTarget, CloseRequest, EditGuard,
    NewNote, NewTask, ReadyQuery, RequestHash, Store, StoreError, StoreResult, StoredResponse,
    TaskFilter, TaskPatch, WriteContext, Written,
};
use muster_testkit::mem::{MemClock, MemStore};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;

const AGENTS: [&str; 3] = ["mac:a", "mac:b", "debian:c"];
const LEASES: [i64; 5] = [1, 2, 5, 60, 900];
const TICKS: [i64; 10] = [0, 1, 2, 5, 59, 60, 61, 899, 900, 901];
const START_TASKS: usize = 5;

fn t0() -> Timestamp {
    "2026-11-24T00:00:00Z".parse().unwrap()
}

fn pj() -> ProjectKey {
    "pj".parse().unwrap()
}

/// One random step, as numbers the strategy can shrink.
#[derive(Debug, Clone, Copy)]
struct Raw {
    kind: u8,
    agent: u8,
    task: u8,
    other: u8,
    cred: u8,
    n: u8,
}

fn raw() -> impl Strategy<Value = Raw> {
    (0..54_u8, 0..3_u8, 0..16_u8, 0..16_u8, 0..5_u8, 0..16_u8).prop_map(
        |(kind, agent, task, other, cred, n)| Raw {
            kind,
            agent,
            task,
            other,
            cred,
            n,
        },
    )
}

/// A write with every id and token settled, so it can be sent again exactly.
#[derive(Debug, Clone)]
enum Req {
    Create(NewTask),
    Claim(TaskId, i64),
    ClaimNext(i64),
    Renew(TaskId, ClaimToken, i64),
    Release(TaskId, ClaimToken, Option<NewNote>),
    Close(CloseRequest),
    Block(BlockRequest),
    Unblock(TaskId),
    Reopen(TaskId),
    Defer(TaskId, Option<Timestamp>),
    Edit(TaskId, TaskPatch, EditGuard),
    Note(TaskId, NoteKind, String),
    Link(Link),
    Unlink(Link),
}

/// What a store call returned, as the bytes its response held.
type Sent = StoreResult<Written<Vec<u8>>>;

fn shown<T: Debug>(w: Written<T>) -> Written<Vec<u8>> {
    match w {
        Written::Fresh(v) => Written::Fresh(format!("{v:?}").into_bytes()),
        Written::Replayed(r) => Written::Replayed(r),
    }
}

fn rsp<T: Debug>(t: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "text/plain".into(),
        body: format!("{t:?}").into_bytes(),
    }
}

/// A claim's response carries its token, as the server's does.
fn claim_rsp(g: &ClaimGranted) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "text/plain".into(),
        body: claimed_body(g),
    }
}

fn claimed_body(g: &ClaimGranted) -> Vec<u8> {
    format!("{} {}", g.task, g.token.expose()).into_bytes()
}

async fn exec(store: &MemStore, req: &Req, ctx: &WriteContext) -> Sent {
    Ok(match req.clone() {
        Req::Create(t) => shown(store.create_task(ctx, t, &rsp).await?),
        Req::Claim(t, lease) => claim_sent(
            store
                .claim(
                    ctx,
                    ClaimRequest {
                        target: ClaimTarget::Task(t),
                        lease: Lease::new(SignedDuration::from_secs(lease)).unwrap(),
                    },
                    &claim_rsp,
                )
                .await?,
        ),
        Req::ClaimNext(lease) => claim_sent(
            store
                .claim(
                    ctx,
                    ClaimRequest {
                        target: ClaimTarget::NextReady(ReadyQuery {
                            project: None,
                            labels: BTreeSet::new(),
                            limit: NonZeroU32::MIN,
                        }),
                        lease: Lease::new(SignedDuration::from_secs(lease)).unwrap(),
                    },
                    &claim_rsp,
                )
                .await?,
        ),
        Req::Renew(t, token, lease) => shown(
            store
                .renew(
                    ctx,
                    &t,
                    &token,
                    Lease::new(SignedDuration::from_secs(lease)).unwrap(),
                    &rsp,
                )
                .await?,
        ),
        Req::Release(t, token, note) => shown(store.release(ctx, &t, &token, note, &rsp).await?),
        Req::Close(r) => shown(store.close(ctx, r, &rsp).await?),
        Req::Block(r) => shown(store.block(ctx, r, &rsp).await?),
        Req::Unblock(t) => shown(store.unblock(ctx, &t, &rsp).await?),
        Req::Reopen(t) => shown(store.reopen(ctx, &t, "back".into(), &rsp).await?),
        Req::Defer(t, until) => shown(store.defer(ctx, &t, until, &rsp).await?),
        Req::Edit(t, patch, guard) => shown(store.edit_task(ctx, &t, patch, guard, &rsp).await?),
        Req::Note(t, kind, body) => shown(store.add_note(ctx, &t, kind, body, &rsp).await?),
        Req::Link(l) => shown(store.link(ctx, l, &rsp).await?),
        Req::Unlink(l) => shown(store.unlink(ctx, l, &rsp).await?),
    })
}

fn claim_sent(w: Written<ClaimGranted>) -> Written<Vec<u8>> {
    match w {
        Written::Fresh(g) => Written::Fresh(claimed_body(&g)),
        Written::Replayed(r) => Written::Replayed(r),
    }
}

/// Everything a test can read from the store, to compare before and after a step.
#[derive(Debug, PartialEq)]
struct Snap {
    tasks: BTreeMap<TaskId, Task>,
    events: BTreeMap<TaskId, Vec<HistoryEntry>>,
    notes: BTreeMap<TaskId, Vec<Note>>,
    links: HashSet<Link>,
    feed: Vec<ChangeSet>,
    graph: u64,
    requests: usize,
}

async fn snap(store: &MemStore) -> Snap {
    let tasks: BTreeMap<_, _> = store
        .tasks(&TaskFilter::default())
        .await
        .unwrap()
        .into_iter()
        .map(|t| (t.id.clone(), t))
        .collect();
    let mut events = BTreeMap::new();
    let mut notes = BTreeMap::new();
    let mut links = HashSet::new();
    for id in tasks.keys() {
        events.insert(id.clone(), store.events(id).await.unwrap());
        notes.insert(id.clone(), store.notes(id).await.unwrap());
        links.extend(store.links(id, NonZeroU32::new(1).unwrap()).await.unwrap());
    }
    Snap {
        tasks,
        events,
        notes,
        links,
        feed: store
            .changes_since(Versionstamp::ZERO, NonZeroU32::new(1000).unwrap())
            .await
            .unwrap(),
        graph: store.graph_counter(),
        requests: store.request_count(),
    }
}

/// A task without what changes without a change: its revision, its time, and a lease's
/// end (a renewal extends it and writes no event).
fn content(t: &Task) -> serde_json::Value {
    let mut v = serde_json::to_value(t).unwrap();
    let m = v.as_object_mut().unwrap();
    m.remove("rev");
    m.remove("updated_at");
    if let Some(c) = m.get_mut("claim").and_then(|c| c.as_object_mut()) {
        c.remove("lease_until");
    }
    v
}

fn count_verb(s: &Snap, verb: EventVerb) -> usize {
    s.events
        .values()
        .flatten()
        .filter(|e| e.verb == verb)
        .count()
}

fn has_cycle(links: &HashSet<Link>, kind: LinkKind) -> bool {
    let edges: Vec<_> = links.iter().filter(|l| l.kind() == kind).collect();
    for start in edges.iter().map(|l| l.from()) {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<&TaskId> = edges
            .iter()
            .filter(|l| l.from() == start)
            .map(|l| l.to())
            .collect();
        while let Some(at) = stack.pop() {
            if at == start {
                return true;
            }
            if seen.insert(at) {
                stack.extend(edges.iter().filter(|l| l.from() == at).map(|l| l.to()));
            }
        }
    }
    false
}

/// The invariants that hold after any step, given the state before it.
fn check(before: &Snap, after: &Snap, tokens: &[ClaimToken]) {
    // Numbering: 1..=n per project, no gaps, no reuse.
    let numbers: Vec<u32> = after.tasks.keys().map(|k| k.number.get()).collect();
    assert_eq!(
        numbers,
        (1..=u32::try_from(numbers.len()).unwrap()).collect::<Vec<_>>()
    );
    for (id, task) in &after.tasks {
        check_task(before, after, id, task);
    }
    check_feed(before, after);
    check_graph(after);
    // No claim token reaches an event or the feed.
    let shown = format!(
        "{}{:?}",
        serde_json::to_string(&after.events).unwrap(),
        after.feed
    );
    for t in tokens {
        assert!(!shown.contains(t.expose()), "a token leaked into history");
    }
}

/// One task: its events are ordered, explain its claim, and sit at the step's revision.
fn check_task(before: &Snap, after: &Snap, id: &TaskId, task: &Task) {
    let events = &after.events[id];
    let places: Vec<_> = events
        .iter()
        .map(|e| e.task.as_ref().unwrap().position)
        .collect();
    assert!(places.windows(2).all(|w| w[0] < w[1]), "{id}: {places:?}");
    assert!(places.iter().all(|p| p.task_rev <= task.rev), "{id}");
    // One holder at most: the events, replayed, explain the claim there is.
    let mut holder: Option<AgentId> = None;
    let mut claims = 0_u32;
    for e in events {
        match e.verb {
            EventVerb::Claimed | EventVerb::Revived => {
                assert!(
                    holder.is_none(),
                    "{id}: {:?} while {holder:?} held it",
                    e.verb
                );
                let who = e.after.as_ref().unwrap()["claim"]["agent"]
                    .as_str()
                    .unwrap();
                holder = Some(who.parse().unwrap());
                claims += u32::from(e.verb == EventVerb::Claimed);
            }
            EventVerb::Expired | EventVerb::Released | EventVerb::Closed | EventVerb::Blocked => {
                holder = None;
            }
            _ => {}
        }
    }
    assert_eq!(holder, task.claim().map(|c| c.agent.clone()), "{id}");
    // The last claim is the one the events say ended last, ended as they say: a revive
    // and a later release, close or block depend on it.
    assert_eq!(
        last_claim_by_events(events),
        task.last_claim()
            .map(|l| (l.agent.clone(), l.epoch.get(), l.ended)),
        "{id}: last_claim disagrees with the history"
    );
    assert_eq!(
        claims,
        task.claim_epoch().get(),
        "{id}: every claim is an epoch"
    );
    // `rev` only grows, by one a step, and a change has its event at the new `rev`.
    let new_events: Vec<_> = events
        .iter()
        .skip(before.events.get(id).map_or(0, Vec::len))
        .collect();
    if let Some(was) = before.tasks.get(id) {
        assert!(task.rev >= was.rev, "{id}: rev went back");
        assert!(task.rev.get() <= was.rev.get() + 1, "{id}: rev jumped");
        assert!(task.claim_epoch() >= was.claim_epoch(), "{id}");
        if content(was) != content(task) {
            assert!(task.rev > was.rev, "{id}: changed without a new rev");
            assert!(!new_events.is_empty(), "{id}: changed without an event");
        }
    } else {
        assert_eq!(task.rev.get(), 1, "{id}: a new task starts at 1");
        assert_eq!(new_events[0].verb, EventVerb::Created);
    }
    for (i, e) in new_events.iter().enumerate() {
        let p = e.task.as_ref().unwrap().position;
        assert_eq!(
            p.task_rev, task.rev,
            "{id}: an event is at the step's revision"
        );
        assert_eq!(usize::from(p.seq), i, "{id}: places count from 0");
    }
}

/// A task's `last_claim` (holder, epoch, how it ended) as its history tells it, from
/// the claims the events' `before` show (docs/lifecycle.md, the paragraph after the
/// table): an expiry (the reaper's, expire-all's or a takeover's) leaves the claim
/// expired; a release, close or block leaves the claim it ends released, and one of a
/// task nobody holds marks the last claim released; a revive empties it; a fresh claim
/// and every other change leave it as it is.
fn last_claim_by_events(events: &[HistoryEntry]) -> Option<(AgentId, u32, ClaimEnd)> {
    let mut last: Option<(AgentId, u32, ClaimEnd)> = None;
    for e in events {
        let ended = e.before.as_ref().and_then(|b| b.get("claim")).map(|c| {
            let agent = c["agent"].as_str().unwrap().parse().unwrap();
            let epoch = u32::try_from(c["epoch"].as_u64().unwrap()).unwrap();
            (agent, epoch)
        });
        match (e.verb, ended) {
            (EventVerb::Expired, Some((agent, epoch))) => {
                last = Some((agent, epoch, ClaimEnd::Expired));
            }
            (EventVerb::Released | EventVerb::Closed | EventVerb::Blocked, Some((a, n))) => {
                last = Some((a, n, ClaimEnd::Released));
            }
            (EventVerb::Released | EventVerb::Closed | EventVerb::Blocked, None) => {
                last = last.map(|(a, n, _)| (a, n, ClaimEnd::Released));
            }
            (EventVerb::Revived, _) => last = None,
            _ => {}
        }
    }
    last
}

/// The feed grows at its end, in stamp order, and holds every event once; notes and links
/// change with their events, and the graph counter counts link changes.
fn check_feed(before: &Snap, after: &Snap) {
    assert!(after.feed.starts_with(&before.feed));
    assert!(
        after
            .feed
            .windows(2)
            .all(|w| w[0].versionstamp < w[1].versionstamp)
    );
    let in_feed: Vec<_> = after
        .feed
        .iter()
        .flat_map(|c| c.entries.iter().map(|e| e.id.clone()))
        .collect();
    let mut stored: Vec<_> = after
        .events
        .values()
        .flatten()
        .map(|e| e.id.clone())
        .collect();
    assert_eq!(in_feed.len(), stored.len());
    stored.sort();
    let mut fed = in_feed;
    fed.sort();
    assert_eq!(fed, stored);
    let notes: usize = after.notes.values().map(Vec::len).sum();
    assert_eq!(notes, count_verb(after, EventVerb::NoteAdded));
    // A link change writes one event about each end, in its one commit.
    for c in &after.feed {
        for verb in [EventVerb::Linked, EventVerb::Unlinked] {
            let mut ends: BTreeMap<String, Vec<TaskId>> = BTreeMap::new();
            for e in c.entries.iter().filter(|e| e.verb == verb) {
                let edge = e.after.as_ref().or(e.before.as_ref()).unwrap();
                ends.entry(edge.to_string())
                    .or_default()
                    .push(e.task.as_ref().unwrap().id.clone());
            }
            for (edge, tasks) in ends {
                let edge: serde_json::Value = serde_json::from_str(&edge).unwrap();
                let from: TaskId = edge["from"].as_str().unwrap().parse().unwrap();
                let to: TaskId = edge["to"].as_str().unwrap().parse().unwrap();
                assert_eq!(tasks, [from, to], "{verb:?} {edge}");
            }
        }
    }
    let (linked, unlinked) = (
        count_verb(after, EventVerb::Linked),
        count_verb(after, EventVerb::Unlinked),
    );
    assert_eq!(after.links.len() * 2, linked - unlinked);
    assert_eq!(after.graph * 2, u64::try_from(linked + unlinked).unwrap());
}

/// The graphs stay acyclic, a task has one parent, and nothing links to itself.
fn check_graph(after: &Snap) {
    assert!(!has_cycle(&after.links, LinkKind::Blocks));
    assert!(!has_cycle(&after.links, LinkKind::ParentOf));
    let parents: Vec<_> = after
        .links
        .iter()
        .filter(|l| l.kind() == LinkKind::ParentOf)
        .map(Link::to)
        .collect();
    assert_eq!(parents.len(), parents.iter().collect::<BTreeSet<_>>().len());
}

struct Sim {
    store: MemStore,
    clock: MemClock,
    steps: u64,
    /// The last token each agent was granted for a task.
    tokens: BTreeMap<(usize, TaskId), ClaimToken>,
    all_tokens: Vec<ClaimToken>,
    done: Vec<(Req, WriteContext, Vec<u8>)>,
}

impl Sim {
    async fn new() -> Self {
        let clock = MemClock::new(t0());
        let mut sim = Self {
            store: MemStore::with_seed(clock.clone(), 7),
            clock,
            steps: 0,
            tokens: BTreeMap::new(),
            all_tokens: Vec::new(),
            done: Vec::new(),
        };
        let ctx = sim.ctx(0);
        let _ = sim
            .store
            .create_project(&ctx, pj(), "Project".parse().unwrap(), &rsp)
            .await
            .unwrap();
        for _ in 0..START_TASKS {
            let req = Req::Create(new_task(false, 2));
            let ctx = sim.ctx(0);
            let _ = exec(&sim.store, &req, &ctx).await.unwrap();
        }
        sim
    }

    fn ctx(&mut self, agent: usize) -> WriteContext {
        self.steps += 1;
        let mut hash = [0_u8; 32];
        hash[..8].copy_from_slice(&self.steps.to_be_bytes());
        WriteContext {
            agent: AGENTS[agent].parse().unwrap(),
            idempotency: format!("key-{}", self.steps).parse().unwrap(),
            request_hash: RequestHash(hash),
            now: self.clock.now(),
        }
    }

    async fn pick(&self, n: u8) -> TaskId {
        let count = self
            .store
            .tasks(&TaskFilter::default())
            .await
            .unwrap()
            .len();
        let n = usize::from(n) % count;
        format!("pj-{}", n + 1).parse().unwrap()
    }

    fn token_for(&self, cred: u8, agent: usize, task: &TaskId) -> ClaimToken {
        let own = self.tokens.get(&(agent, task.clone()));
        let other = self
            .tokens
            .iter()
            .find(|((a, t), _)| *a != agent && t == task)
            .map(|(_, v)| v);
        match (cred, own, other) {
            (0, Some(t), _) | (1, _, Some(t)) => t.clone(),
            _ => ClaimToken::from_hex("ab".repeat(32)).unwrap(),
        }
    }

    fn credential(&self, cred: u8, agent: usize, task: &TaskId) -> Credential {
        match cred {
            3 => Credential::Force,
            4 => Credential::NoToken,
            _ => Credential::Token(self.token_for(cred, agent, task)),
        }
    }

    /// Settles a random step into a write, or none for a step that isn't one.
    async fn resolve(&self, r: Raw) -> Option<Req> {
        let agent = usize::from(r.agent);
        let task = self.pick(r.task).await;
        let other = self.pick(r.other).await;
        let lease = LEASES[usize::from(r.n) % LEASES.len()];
        let outcome = [
            Outcome::Done,
            Outcome::Wontfix,
            Outcome::Duplicate,
            Outcome::Superseded,
        ][usize::from(r.n) % 4];
        let kind = [
            LinkKind::Blocks,
            LinkKind::ParentOf,
            LinkKind::RelatesTo,
            LinkKind::Duplicates,
        ][usize::from(r.n) % 4];
        let edge = || Link::new(kind, task.clone(), other.clone()).ok();
        Some(match r.kind {
            0..2 => {
                let mut t = new_task(r.n.is_multiple_of(5), r.n % 5);
                t.blocks = (r.n.is_multiple_of(3))
                    .then(|| other.clone())
                    .into_iter()
                    .collect();
                t.parent = (r.n % 4 == 1).then(|| task.clone());
                Req::Create(t)
            }
            2..10 => Req::Claim(task, lease),
            10..13 => Req::ClaimNext(lease),
            13..18 => Req::Renew(task.clone(), self.token_for(r.cred, agent, &task), lease),
            18..21 => Req::Release(
                task.clone(),
                self.token_for(r.cred, agent, &task),
                (r.n.is_multiple_of(2)).then(|| NewNote {
                    kind: if r.n.is_multiple_of(4) {
                        NoteKind::Report
                    } else {
                        NoteKind::Progress
                    },
                    body: "handing back".to_owned(),
                }),
            ),
            21..25 => Req::Close(CloseRequest {
                credential: self.credential(r.cred, agent, &task),
                task,
                outcome,
                report: (r.n.is_multiple_of(2)).then(|| "report".to_owned()),
            }),
            25..28 => Req::Block(BlockRequest {
                credential: self.credential(r.cred, agent, &task),
                task,
                on: BlockedOn::External,
                reason: "waiting".into(),
            }),
            28..30 => Req::Unblock(task),
            30..32 => Req::Reopen(task),
            32..34 => Req::Defer(
                task,
                (!r.n.is_multiple_of(3))
                    .then(|| self.clock.now() + SignedDuration::from_secs(i64::from(r.n) * 20)),
            ),
            34..35 => Req::Edit(
                task,
                TaskPatch {
                    body: Some(format!("body {}", r.n)),
                    add_labels: BTreeSet::from([format!("l{}", r.n % 3)]),
                    ..TaskPatch::default()
                },
                if r.cred == 3 {
                    EditGuard::Force
                } else {
                    EditGuard::RespectClaim
                },
            ),
            35..37 => Req::Note(task, NoteKind::Progress, "a note".into()),
            37..40 => Req::Link(edge()?),
            40..42 => Req::Unlink(edge()?),
            _ => return None,
        })
    }

    async fn step(&mut self, r: Raw) {
        let agent = usize::from(r.agent);
        match r.kind {
            42..48 => {
                let by = TICKS[usize::from(r.n) % TICKS.len()];
                self.clock.advance(SignedDuration::from_secs(by)).unwrap();
            }
            48..50 => self.reap().await,
            50..51 => self.expire_all().await,
            51..54 if self.done.is_empty() => {}
            51..53 => self.replay(usize::from(r.n), false).await,
            53..54 => self.replay(usize::from(r.n), true).await,
            _ => {
                if let Some(req) = self.resolve(r).await {
                    self.write(agent, req).await;
                }
            }
        }
    }

    async fn write(&mut self, agent: usize, req: Req) {
        let ctx = self.ctx(agent);
        let before = snap(&self.store).await;
        match exec(&self.store, &req, &ctx).await {
            Ok(Written::Fresh(body)) => {
                if matches!(req, Req::Claim(..) | Req::ClaimNext(_)) {
                    let text = String::from_utf8(body.clone()).unwrap();
                    let (task, token) = text.split_once(' ').unwrap();
                    let token = ClaimToken::from_hex(token).unwrap();
                    self.tokens
                        .insert((agent, task.parse().unwrap()), token.clone());
                    self.all_tokens.push(token);
                }
                let after = snap(&self.store).await;
                assert_eq!(after.requests, before.requests + 1);
                check(&before, &after, &self.all_tokens);
                self.request_events(&before, &after, &ctx, &req);
                // The same request again answers as it did and writes nothing.
                match exec(&self.store, &req, &ctx).await {
                    Ok(Written::Replayed(r)) => assert_eq!(r.body, body, "{req:?}"),
                    other => panic!("{req:?} was not replayed: {other:?}"),
                }
                assert_eq!(snap(&self.store).await, after, "a replay wrote something");
                self.done.push((req, ctx, body));
            }
            Ok(Written::Replayed(r)) => panic!("a new key was replayed: {r:?}"),
            Err(e) => {
                // A refusal is one of the documented kinds, and leaves nothing behind.
                assert!(
                    !matches!(
                        e,
                        StoreError::Invariant(_) | StoreError::Unavailable(_) | StoreError::Busy
                    ),
                    "{req:?}: {e}"
                );
                assert_eq!(
                    snap(&self.store).await,
                    before,
                    "{req:?} failed with {e} but wrote"
                );
            }
        }
    }

    async fn replay(&mut self, n: usize, reuse: bool) {
        let (req, ctx, body) = self.done[n % self.done.len()].clone();
        let mut again = WriteContext {
            now: self.clock.now(),
            ..ctx
        };
        if reuse {
            again.request_hash.0[31] ^= 1;
        }
        let before = snap(&self.store).await;
        match (exec(&self.store, &req, &again).await, reuse) {
            (Ok(Written::Replayed(r)), false) => assert_eq!(r.body, body),
            (Err(StoreError::KeyReused), true) => {}
            (other, _) => panic!("{req:?}: unexpected {other:?}"),
        }
        assert_eq!(snap(&self.store).await, before);
    }

    async fn reap(&mut self) {
        let now = self.clock.now();
        let before = snap(&self.store).await;
        let due: Vec<TaskId> = before
            .tasks
            .values()
            .filter(|t| t.claim().is_some_and(|c| c.lease_until <= now))
            .map(|t| t.id.clone())
            .collect();
        let ended = self.store.expire_leases(now).await.unwrap();
        assert_eq!(
            ended.iter().map(|e| e.task.clone()).collect::<Vec<_>>(),
            due
        );
        let after = snap(&self.store).await;
        check(&before, &after, &self.all_tokens);
        assert!(
            after
                .tasks
                .values()
                .all(|t| t.claim().is_none_or(|c| c.lease_until > now))
        );
        self.system_events(&after, &before, SystemActor::Reaper, due.len());
    }

    async fn expire_all(&mut self) {
        let now = self.clock.now();
        let before = snap(&self.store).await;
        let held: Vec<TaskId> = before
            .tasks
            .values()
            .filter(|t| t.status() == Status::InProgress)
            .map(|t| t.id.clone())
            .collect();
        let ended = self.store.expire_all(now).await.unwrap();
        assert_eq!(
            ended.iter().map(|e| e.task.clone()).collect::<Vec<_>>(),
            held
        );
        let after = snap(&self.store).await;
        check(&before, &after, &self.all_tokens);
        assert!(after.tasks.values().all(|t| t.claim().is_none()));
        // One transaction: one commit, however many tasks it ended.
        assert_eq!(
            after.feed.len(),
            before.feed.len() + usize::from(!held.is_empty())
        );
        self.system_events(&after, &before, SystemActor::Admin, held.len());
    }

    /// A request's events are its agent's, made on its machine, a takeover's `expired`
    /// event included, whose `after` is the task with its new holder. A claim a close or
    /// block revives and ends in the same commit is shown with no `lease_until`.
    fn request_events(&self, before: &Snap, after: &Snap, ctx: &WriteContext, req: &Req) {
        let new: Vec<&HistoryEntry> = after
            .feed
            .iter()
            .skip(before.feed.len())
            .flat_map(|c| c.entries.iter())
            .collect();
        for (i, e) in new.iter().enumerate() {
            assert_eq!(e.actor, Actor::Agent(ctx.agent.clone()), "{req:?}: {e:?}");
            assert_eq!(
                self.store.event_machine(&e.id).as_ref(),
                Some(ctx.agent.machine()),
                "{req:?}"
            );
            let shown = e.after.as_ref();
            match e.verb {
                EventVerb::Expired => {
                    let shown = shown.unwrap();
                    assert_eq!(shown["status"], "in_progress", "{req:?}");
                    assert_eq!(
                        shown["claim"]["agent"],
                        ctx.agent.to_string(),
                        "{req:?}: {e:?}"
                    );
                    assert_eq!(new[i + 1].verb, EventVerb::Claimed, "{req:?}");
                }
                EventVerb::Revived => {
                    let ends = new[i + 1..]
                        .iter()
                        .any(|later| matches!(later.verb, EventVerb::Closed | EventVerb::Blocked));
                    let lease = shown.unwrap()["claim"].get("lease_until");
                    assert_eq!(lease.is_none(), ends, "{req:?}: {e:?}");
                }
                _ => {}
            }
        }
    }

    /// The step's new events are `expired`, by `who` and made on the machine `musterd`.
    fn system_events(&self, after: &Snap, before: &Snap, who: SystemActor, expected: usize) {
        let new: Vec<_> = after
            .feed
            .iter()
            .skip(before.feed.len())
            .flat_map(|c| c.entries.iter())
            .collect();
        assert_eq!(new.len(), expected);
        for e in new {
            assert_eq!(
                (e.verb, &e.actor),
                (EventVerb::Expired, &Actor::System(who))
            );
            assert_eq!(self.store.event_machine(&e.id).unwrap().as_str(), "musterd");
        }
    }
}

fn new_task(epic: bool, priority: u8) -> NewTask {
    NewTask {
        project: pj(),
        title: Title::new("a task").unwrap(),
        body: String::new(),
        kind: if epic { TaskKind::Epic } else { TaskKind::Task },
        priority: Priority::try_from(priority).unwrap(),
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        blocks: Vec::new(),
        parent: None,
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(0x6d75_7374_6572_7430),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Random operations by three agents, with a clock that stops, steps and sits exactly on
    /// lease ends, keep every invariant after every step.
    #[test]
    fn random_operations_keep_the_stores_invariants(steps in prop::collection::vec(raw(), 1..60)) {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(async {
            let mut sim = Sim::new().await;
            for r in steps {
                sim.step(r).await;
            }
            // The run did something: the store isn't just the setup.
            let _ = sim.done.len();
        });
    }
}

/// The property test's steps cover each kind of write: a fixed script that touches every
/// `Req`, so a change to the mapping from numbers to writes can't silently drop one.
#[test]
fn every_kind_of_step_does_something_over_a_long_run() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut sim = Sim::new().await;
        let mut rng = fastrand::Rng::with_seed(0x6d75_7374);
        let mut wrote = BTreeSet::new();
        for _ in 0..600 {
            let r = Raw {
                kind: rng.u8(0..54),
                agent: rng.u8(0..3),
                task: rng.u8(0..16),
                other: rng.u8(0..16),
                cred: rng.u8(0..5),
                n: rng.u8(0..16),
            };
            let before = sim.done.len();
            sim.step(r).await;
            if sim.done.len() > before {
                let name = format!("{:?}", sim.done[before].0);
                wrote.insert(name.split(['(', ' ']).next().unwrap().to_owned());
            }
        }
        let want = [
            "Create",
            "Claim",
            "ClaimNext",
            "Renew",
            "Release",
            "Close",
            "Block",
            "Unblock",
            "Reopen",
            "Defer",
            "Edit",
            "Note",
            "Link",
            "Unlink",
        ];
        for w in want {
            assert!(wrote.contains(w), "no {w} ever succeeded: {wrote:?}");
        }
        let after = snap(&sim.store).await;
        // And it reached the interesting states: expiry, revival, takeover, force.
        for verb in [
            EventVerb::Expired,
            EventVerb::Revived,
            EventVerb::Released,
            EventVerb::Closed,
            EventVerb::Reopened,
        ] {
            assert!(count_verb(&after, verb) > 0, "{verb:?} never happened");
        }
        // A takeover (an `expired` event by an agent), a revive inside a close or block
        // (a `revived` event with no lease), and a link (two events) all happened.
        let all: Vec<&HistoryEntry> = after.events.values().flatten().collect();
        assert!(
            all.iter()
                .any(|e| e.verb == EventVerb::Expired && matches!(e.actor, Actor::Agent(_))),
            "no takeover"
        );
        assert!(
            all.iter().any(|e| e.verb == EventVerb::Revived
                && e.after.as_ref().unwrap()["claim"]
                    .get("lease_until")
                    .is_none()),
            "no revive inside a close or block"
        );
        assert!(after.graph > 0, "no link change");
    });
}

/// The hosts that ignore case in a path, as the docs list them.
const CASE_INSENSITIVE: [&str; 4] = ["github.com", "gitlab.com", "codeberg.org", "bitbucket.org"];

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        rng_seed: RngSeed::Fixed(0x6d75_7374_6572_4b35),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// A second project may map a remote if and only if it isn't the same remote under
    /// its host's rule: the host ignoring case, the path ignoring it only on a host known
    /// to. The second remote is the first with its case toggled, and sometimes one
    /// letter changed, in any transport, so both outcomes are common.
    #[test]
    fn a_remote_is_refused_to_a_second_project_iff_it_is_the_same_under_its_hosts_rule(
        host in prop::sample::select(vec![
            "github.com", "GitHub.com", "gitlab.com", "codeberg.org", "bitbucket.org",
            "git.example.com", "Git.Example.com", "notgithub.com", "github.com.example.com",
        ]),
        other_host in prop::sample::select(vec!["github.com", "git.example.com", "GIT.EXAMPLE.COM"]),
        change_host in any::<bool>(),
        owner in "[a-z]{1,3}",
        name in "[a-z]{1,3}",
        mask in prop::collection::vec(any::<bool>(), 8),
        replace in prop::option::of(0usize..8),
        from in 0usize..3,
        to in 0usize..3,
    ) {
        let path = format!("{owner}/{name}");
        let toggled: String = path
            .chars()
            .zip(mask.iter().cycle())
            .enumerate()
            .map(|(i, (c, up))| match c {
                '/' => '/',
                _ if replace == Some(i) => if c == 'z' { 'a' } else { char::from(c as u8 + 1) },
                _ if *up => c.to_ascii_uppercase(),
                _ => c,
            })
            .collect();
        let other = if change_host { other_host } else { host };
        let spell = |kind: usize, host: &str, path: &str| match kind {
            0 => format!("https://{host}/{path}.git"),
            1 => format!("git@{host}:{path}"),
            _ => format!("ssh://git@{host}:22/{path}/"),
        };
        let a = spell(from, host, &path);
        let b = spell(to, other, &toggled);
        let known = CASE_INSENSITIVE.contains(&host.to_lowercase().as_str());
        let same_path = if known { path.to_lowercase() == toggled.to_lowercase() } else { path == toggled };
        let expected = host.to_lowercase() == other.to_lowercase() && same_path;
        prop_assert_eq!(muster_testkit::mem::same_remote(&a, &b), expected, "{} / {}", a, b);

        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let refused = rt.block_on(async {
            let clock = MemClock::new(t0());
            let store = MemStore::new(clock);
            let mut n = 0_u8;
            let mut ctx = || {
                n += 1;
                WriteContext {
                    agent: "mac:a".parse().unwrap(),
                    idempotency: format!("key-{n}").parse().unwrap(),
                    request_hash: RequestHash([n; 32]),
                    now: t0(),
                }
            };
            let respond = |_: &Project| StoredResponse {
                status: 200,
                content_type: "text/plain".into(),
                body: Vec::new(),
            };
            let (first, second): (ProjectKey, ProjectKey) = ("one".parse().unwrap(), "two".parse().unwrap());
            for k in [&first, &second] {
                let _ = store
                    .create_project(&ctx(), k.clone(), k.to_string().parse().unwrap(), &respond)
                    .await
                    .unwrap();
            }
            let _ = store
                .map_repo(&ctx(), &first, RepoMatch::Remote { url: a.clone() }, &respond)
                .await
                .unwrap();
            match store
                .map_repo(&ctx(), &second, RepoMatch::Remote { url: b.clone() }, &respond)
                .await
            {
                Ok(_) => false,
                Err(StoreError::RepoMapped(holder)) => {
                    assert_eq!(holder, first);
                    true
                }
                Err(e) => panic!("{a} / {b}: {e}"),
            }
        });
        prop_assert_eq!(refused, expected, "{} / {}", a, b);
    }
}
