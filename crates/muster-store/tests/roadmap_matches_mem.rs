//! A project's roadmap reads and changes as `MemStore`'s does (docs/living-roadmap.md; the
//! trait's documentation is the contract both follow).
//!
//! Each case imports one random board of two projects into both stores: epics in epics, plain
//! tasks with others under them, ranks on some, every status, deferrals, questions, work that runs
//! made, all four kinds of link, and a roadmap for one project or both, or none. Then random writes
//! run against both, most of them changes to the plan, among the writes that move a task too and
//! those that change what a plan shows. Every answer is the same, a refusal by its words and a
//! change by its whole decision, and after each write so is the plan. At the end of a
//! case so are the plan's other views, the plans of some of the moments before and what has changed
//! since them, each task's place, rank and revision, and its history.
//!
//! Another test, of one project in `MemStore` alone, asks for the plan of every moment of a case,
//! and compares it with the one that was shown then.
//!
//! `MemStore` gives the core every task and link there is, and the SurrealDB store only what it
//! reads for the request, so this also holds that to be enough. The core's own tests hold it for
//! the list in `PlanFacts`.
//!
//! What a live run shows needs a definition, which `MemStore` doesn't keep: `roadmap.rs` has it.

#[path = "support/runtime.rs"]
mod runtime;

use core::num::NonZeroU32;
use std::collections::{BTreeSet, VecDeque};

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Adopt, BlockedOn, Credential, Destination, DisplayStatus, DriftKind, EditGuard, EventVerb,
    HistoryEntry, IdempotencyKey, Lease, Link, LinkKind, Outcome, PlanReason, PlanTime, PlanView,
    Priority, Project, ProjectKey, ProjectName, Rank, Roadmap, RoadmapChange, RoadmapRequest,
    RootEpic, Status, Task, TaskId, TaskKind, TaskNumber, Title,
};
use muster_store::{
    BlockRequest, ClaimRequest, ClaimTarget, CloseRequest, ConnectOptions, Connection, Credentials,
    ImportFile, NewTask, Password, RequestHash, RoadmapQuery, RoadmapWrite, ShowRequest, Store,
    StoreError, StoredResponse, SurrealStore, TaskPatch, WriteContext, Written, migrate,
};
use muster_testkit::mem::{MemClock, MemStore};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use runtime::run;
use serde_json::{Value, json};

const CASES: u32 = 10;
const STEPS: usize = 30;
/// How many tasks a board has of its first project, and of its second.
const TASKS: [u32; 2] = [26, 8];

fn as_user(server: &ScratchServer, login: &Login) -> ConnectOptions {
    muster_testkit::surreal::patient(ConnectOptions::new(
        format!("ws://{}", server.address()),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: login.username.clone(),
            password: Password::new(login.password.clone()),
        },
    ))
}

fn response<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".to_owned(),
        body: Vec::new(),
    }
}

fn fresh<T: core::fmt::Debug>(written: Written<T>) -> T {
    match written {
        Written::Fresh(value) => value,
        Written::Replayed(r) => panic!("replayed: {r:?}"),
    }
}

// ---------------------------------------------------------------------------------------------
// A board
// ---------------------------------------------------------------------------------------------

/// Two projects and the tasks a random write may name.
struct Board {
    projects: [ProjectKey; 2],
    tasks: Vec<TaskId>,
    /// Those that are epics, and the open ones that no run made: what a change that isn't refused
    /// mostly names.
    epics: Vec<TaskId>,
    open: Vec<TaskId>,
    /// The links there are.
    links: Vec<Link>,
}

impl Board {
    fn any(&self, rng: &mut fastrand::Rng) -> TaskId {
        self.tasks[rng.usize(..self.tasks.len())].clone()
    }

    /// One of `these` mostly, or any task.
    fn mostly(&self, rng: &mut fastrand::Rng, these: &[TaskId]) -> TaskId {
        if rng.u8(..8) == 0 || these.is_empty() {
            return self.any(rng);
        }
        these[rng.usize(..these.len())].clone()
    }

    fn some(&self, rng: &mut fastrand::Rng, these: &[TaskId]) -> Vec<TaskId> {
        let count = rng.usize(1..=2);
        (0..count).map(|_| self.mostly(rng, these)).collect()
    }

    /// Looks again at which tasks are what.
    async fn look(&mut self, mem: &MemStore) {
        self.epics.clear();
        self.open.clear();
        self.links.clear();
        for id in &self.tasks {
            let links = mem.links(id, NonZeroU32::MIN).await.unwrap();
            // Each is a link of two tasks: here with the one it is from.
            self.links
                .extend(links.into_iter().filter(|l| l.from() == id));
            let task = mem.task(id).await.unwrap();
            if task.kind == TaskKind::Epic {
                self.epics.push(id.clone());
            }
            if task.status() == Status::Open && task.serves.is_none() {
                self.open.push(id.clone());
            }
        }
    }
}

/// What a task is like: a third are epics, a third closed.
fn task(rng: &mut fastrand::Rng, id: &TaskId, earlier: &[TaskId], now: Timestamp) -> Value {
    let mut task = json!({
        "id": id, "title": format!("Task {id}"), "status": "open", "claim_epoch": 0, "rev": 1,
        "created_at": now, "updated_at": now, "priority": rng.u8(0..=3),
        "kind": if rng.u8(..3) == 0 { "epic" } else { "task" },
    });
    match rng.u8(..12) {
        0..3 => {
            task["status"] = json!("closed");
            task["outcome"] = json!("done");
        }
        3 => {
            task["status"] = json!("closed");
            task["outcome"] = json!("wontfix");
        }
        4 | 5 => {
            let on = if rng.bool() { "person" } else { "external" };
            task["status"] = json!("blocked");
            task["blocked"] = json!({"on": on, "reason": "waiting", "since": now});
        }
        _ => {}
    }
    if rng.u8(..5) == 0 {
        let by = SignedDuration::from_hours(if rng.bool() { -24 } else { 24 * 30 });
        task["defer_until"] = json!(now + by);
    }
    if rng.bool() {
        task["acceptance"] = json!([format!("{id} holds"), "and more"]);
    }
    if rng.u8(..6) == 0 {
        let to = if rng.bool() { "person" } else { "mac:orch" };
        task["decisions"] = json!([{"n": 1, "question": "?", "options": [], "to": to,
            "by": "mac:a", "at": now}]);
    }
    // What a run made for a round that is over, which an import closes.
    let served = earlier.iter().filter(|e| e.project == id.project);
    let served: Vec<&TaskId> = served.collect();
    if !served.is_empty() && rng.u8(..5) == 0 {
        let of = served[rng.usize(..served.len())];
        task["serves"] = json!({"task": of, "step": "audit", "round": 1});
        task["kind"] = json!("task");
    }
    task
}

/// Projects with how many tasks each has, the tasks and the links, as a file to import.
fn file<'a>(
    projects: impl Iterator<Item = (&'a ProjectKey, u32)>,
    tasks: Vec<(TaskId, Value)>,
    links: BTreeSet<(LinkKind, TaskId, TaskId)>,
    now: Timestamp,
) -> ImportFile {
    let mut file = ImportFile::default();
    for (n, (project, count)) in projects.enumerate() {
        let next = NonZeroU32::new(count + 1).unwrap();
        let project = Project {
            key: project.clone(),
            name: ProjectName::new("Board").unwrap(),
            repos: Vec::new(),
            next_number: TaskNumber::new(next),
            roadmap: None,
            created_at: now,
        };
        file.projects.push((n + 1, project));
    }
    for (_, task) in tasks {
        let line = file.tasks.len() + 3;
        let task = serde_json::from_value(task).unwrap();
        file.tasks.push((line, task));
    }
    for (kind, from, to) in links {
        let line = file.links.len() + 100;
        file.links.push((line, Link::new(kind, from, to).unwrap()));
    }
    file
}

/// A random board, as a file to import.
fn board(
    rng: &mut fastrand::Rng,
    case: u32,
    counts: [u32; 2],
    now: Timestamp,
) -> (Board, ImportFile) {
    let projects = ["a", "b"].map(|p| format!("{p}{case}").parse::<ProjectKey>().unwrap());
    let mut tasks: Vec<(TaskId, Value)> = Vec::new();
    let mut links = BTreeSet::new();
    for (project, count) in projects.iter().zip(counts) {
        for number in 1..=count {
            let id: TaskId = format!("{project}-{number}").parse().unwrap();
            let earlier: Vec<TaskId> = tasks.iter().map(|(id, _)| id.clone()).collect();
            let mut new = task(rng, &id, &earlier, now);
            if number == 1 {
                // The root, if the project has a roadmap.
                new = json!({"id": id, "title": "Root", "status": "open", "claim_epoch": 0,
                    "rev": 1, "created_at": now, "updated_at": now, "kind": "epic"});
            } else if rng.u8(..4) > 0 {
                // Under an earlier task, so there is no cycle: an epic three times in four.
                let epics = tasks.iter().filter(|(_, t)| t["kind"] == "epic");
                let mut under: Vec<&TaskId> = epics.map(|(id, _)| id).collect();
                if rng.u8(..4) == 0 {
                    under = earlier.iter().collect();
                }
                let parent = under[rng.usize(..under.len())].clone();
                links.insert((LinkKind::ParentOf, parent, id.clone()));
                if rng.u8(..4) == 0 {
                    // Of a few, so that some siblings have the same one.
                    new["rank"] = json!(["c", "i", "p"][rng.usize(..3)]);
                }
            }
            for _ in 0..rng.usize(..3) {
                if let Some(other) = rng.choice(&earlier) {
                    let kinds = [LinkKind::Blocks, LinkKind::RelatesTo, LinkKind::Duplicates];
                    links.insert((kinds[rng.usize(..3)], other.clone(), id.clone()));
                }
            }
            tasks.push((id, new));
        }
    }
    let ids: Vec<TaskId> = tasks.iter().map(|(id, _)| id.clone()).collect();
    let mut file = file(projects.iter().zip(counts), tasks, links, now);
    // The first has a roadmap in three cases of four, the second in half.
    for (n, (_, project)) in (0..).zip(&mut file.projects) {
        let root = format!("{}-1", project.key).parse().unwrap();
        project.roadmap = (rng.u8(..4) > n && counts[usize::from(n)] > 0).then_some(root);
    }
    let board = Board {
        projects,
        tasks: ids,
        epics: Vec::new(),
        open: Vec::new(),
        links: Vec::new(),
    };
    (board, file)
}

// ---------------------------------------------------------------------------------------------
// The writes
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Step {
    Change(RoadmapWrite),
    Create(NewTask),
    Link(Link),
    Unlink(Link),
    Claim(TaskId),
    Close(TaskId, Outcome),
    Reopen(TaskId),
    Block(TaskId),
    Defer(TaskId, Option<Timestamp>),
    Edit(TaskId, TaskPatch),
}

fn change(rng: &mut fastrand::Rng, board: &Board) -> RoadmapChange {
    match rng.u8(..20) {
        0 | 1 => RoadmapChange::Root {
            epic: if rng.u8(..3) == 0 {
                RootEpic::New(Title::new("New root").unwrap())
            } else {
                RootEpic::Existing(board.mostly(rng, &board.epics))
            },
            adopt: if rng.u8(..3) == 0 {
                Adopt::All
            } else {
                Adopt::These(board.some(rng, &board.epics))
            },
        },
        2..=6 => RoadmapChange::Replace {
            old: board.some(rng, &board.open),
            with: board.some(rng, &board.open),
        },
        _ => RoadmapChange::Place {
            task: board.any(rng),
            to: match rng.u8(..8) {
                0..4 => Destination::Under(board.mostly(rng, &board.epics)),
                4 | 5 => Destination::Before(board.any(rng)),
                6 => Destination::After(board.any(rng)),
                _ => Destination::Out,
            },
        },
    }
}

fn step_of(rng: &mut fastrand::Rng, board: &Board, now: Timestamp) -> Step {
    let link = |rng: &mut fastrand::Rng| {
        if rng.u8(..8) == 0 {
            // Over what is a root, mostly.
            let top = format!("{}-1", board.projects[rng.usize(..2)]);
            return Link::new(LinkKind::ParentOf, board.any(rng), top.parse().unwrap()).ok();
        }
        let (from, to) = (board.any(rng), board.any(rng));
        let kinds = [LinkKind::ParentOf, LinkKind::Blocks, LinkKind::RelatesTo];
        Link::new(kinds[rng.usize(..3)], from, to).ok()
    };
    match rng.u8(..24) {
        0 => Step::Create(NewTask {
            project: board.projects[rng.usize(..2)].clone(),
            title: Title::new("New").unwrap(),
            body: String::new(),
            kind: if rng.bool() {
                TaskKind::Epic
            } else {
                TaskKind::Task
            },
            priority: Priority::DEFAULT,
            labels: BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            blocks: Vec::new(),
            parent: Some(board.any(rng)),
        }),
        1 | 2 => link(rng).map_or_else(|| Step::Claim(board.any(rng)), Step::Link),
        3 | 4 if rng.u8(..8) > 0 && !board.links.is_empty() => {
            Step::Unlink(board.links[rng.usize(..board.links.len())].clone())
        }
        3 | 4 => link(rng).map_or_else(|| Step::Claim(board.any(rng)), Step::Unlink),
        5 => Step::Claim(board.mostly(rng, &board.open)),
        6 => Step::Close(board.any(rng), Outcome::Done),
        7 => Step::Close(board.any(rng), Outcome::Wontfix),
        8 => Step::Reopen(board.any(rng)),
        9 => Step::Block(board.any(rng)),
        10 => {
            let until = now + SignedDuration::from_hours(24 * 30);
            Step::Defer(board.any(rng), rng.bool().then_some(until))
        }
        11 => {
            let (task, mut patch) = (board.any(rng), TaskPatch::default());
            match rng.u8(..3) {
                0 => patch.title = Title::new(format!("Renamed {}", rng.u8(..))).ok(),
                1 => patch.priority = Priority::try_from(rng.u8(0..=3)).ok(),
                _ => {
                    let some = ["it holds", "and this"].map(String::from);
                    patch.acceptance = Some(some[..rng.usize(..3)].to_vec());
                }
            }
            Step::Edit(task, patch)
        }
        _ => Step::Change(RoadmapWrite {
            project: board.projects[usize::from(rng.u8(..8) == 0)].clone(),
            request: RoadmapRequest {
                reason: PlanReason::new("the plan changed").unwrap(),
                changes: (0..[1, 1, 2, 3][rng.usize(..4)])
                    .map(|_| change(rng, board))
                    .collect(),
            },
            dry_run: rng.u8(..5) == 0,
            launcher: (rng.u8(..20) == 0).then(|| "rex-agent".to_owned()),
        }),
    }
}

/// A change of `project` that is made for certain.
fn sure(project: &ProjectKey, change: RoadmapChange) -> Step {
    Step::Change(RoadmapWrite {
        project: project.clone(),
        request: RoadmapRequest {
            reason: PlanReason::new("a plan").unwrap(),
            changes: vec![change],
        },
        dry_run: false,
        launcher: None,
    })
}

/// What the first case starts with: a plan of two phases with a task each, of which the second's is
/// claimed, so that work is ahead of its phase.
fn opening(board: &Board, case: u32) -> VecDeque<Step> {
    let mut steps = VecDeque::new();
    if case == 0 {
        let project = &board.projects[0];
        let id = |n: u32| -> TaskId { format!("{project}-{}", TASKS[0] + n).parse().unwrap() };
        for parent in [None, None, Some(id(1)), Some(id(2))] {
            let phase = parent.is_none();
            steps.push_back(Step::Create(NewTask {
                project: project.clone(),
                title: Title::new("Planned").unwrap(),
                body: String::new(),
                kind: if phase {
                    TaskKind::Epic
                } else {
                    TaskKind::Task
                },
                priority: Priority::DEFAULT,
                labels: BTreeSet::new(),
                acceptance: if phase {
                    vec!["it holds".to_owned()]
                } else {
                    Vec::new()
                },
                files: Vec::new(),
                blocks: Vec::new(),
                parent,
            }));
        }
        let root = RoadmapChange::Root {
            epic: RootEpic::New(Title::new("Two phases").unwrap()),
            adopt: Adopt::These(vec![id(1), id(2)]),
        };
        steps.push_back(sure(project, root));
        steps.push_back(Step::Claim(id(4)));
    }
    steps
}

/// What `step` answers, in words that are the same from both stores.
async fn make(store: &impl Store, ctx: &WriteContext, step: Step) -> Result<String, String> {
    let done = match step {
        Step::Change(write) => {
            let changed = store.change_roadmap(ctx, &write, &response).await;
            changed.map(|c| format!("{:#?}", fresh(c).decision))
        }
        Step::Create(new) => {
            let made = store.create_task(ctx, new, &response).await;
            made.map(|t| fresh(t).id.to_string())
        }
        Step::Link(link) => store
            .link(ctx, link, &response)
            .await
            .map(|_| "linked".into()),
        Step::Unlink(link) => {
            let done = store.unlink(ctx, link, &response).await;
            done.map(|_| "unlinked".into())
        }
        Step::Claim(task) => {
            let request = ClaimRequest {
                target: ClaimTarget::Task(task),
                lease: Lease::new(SignedDuration::from_hours(1)).unwrap(),
            };
            let done = store.claim(ctx, request, &response).await;
            done.map(|_| "claimed".into())
        }
        Step::Close(task, outcome) => {
            let request = CloseRequest {
                task,
                credential: Credential::Force,
                outcome,
                duplicate_of: None,
                report: None,
            };
            let done = store.close(ctx, request, &response).await;
            done.map(|_| "closed".into())
        }
        Step::Reopen(task) => {
            let done = store.reopen(ctx, &task, "again".into(), &response).await;
            done.map(|_| "reopened".into())
        }
        Step::Block(task) => {
            let request = BlockRequest {
                task,
                credential: Credential::Force,
                on: BlockedOn::Person,
                reason: "which one?".into(),
            };
            let done = store.block(ctx, request, &response).await;
            done.map(|_| "blocked".into())
        }
        Step::Defer(task, until) => {
            let done = store.defer(ctx, &task, until, &response).await;
            done.map(|_| "deferred".into())
        }
        Step::Edit(task, patch) => {
            let guard = EditGuard::RespectClaim;
            let done = store.edit_task(ctx, &task, patch, guard, &response).await;
            done.map(|_| "edited".into())
        }
    };
    done.map_err(|e: StoreError| format!("{} {e}", e.exit_code() as u8))
}

// ---------------------------------------------------------------------------------------------
// What is compared
// ---------------------------------------------------------------------------------------------

/// The database gives a task its own times, so they are taken out.
fn timeless(mut roadmap: Roadmap) -> Roadmap {
    for node in roadmap.nodes.iter_mut().chain(&mut roadmap.unplaced) {
        node.updated_at = Timestamp::UNIX_EPOCH;
    }
    roadmap
}

async fn view(
    store: &impl Store,
    project: &ProjectKey,
    view: PlanView,
    now: Timestamp,
) -> Result<Roadmap, String> {
    let query = RoadmapQuery {
        project: project.clone(),
        view,
        time: PlanTime::Now,
    };
    let found = store.roadmap(&query, now).await;
    found.map(timeless).map_err(|e| e.to_string())
}

/// The whole plan of `time`.
async fn dated(
    store: &impl Store,
    project: &ProjectKey,
    time: PlanTime,
    now: Timestamp,
) -> Roadmap {
    let query = RoadmapQuery {
        project: project.clone(),
        view: whole(),
        time,
    };
    timeless(store.roadmap(&query, now).await.unwrap())
}

/// `shown`, the plan of `at` as it was shown then, without what isn't known of it afterwards.
fn remembered(mut shown: Roadmap, at: Timestamp) -> Roadmap {
    shown.at = Some(at);
    shown.in_flight = 0;
    let is_known = |kind: DriftKind| !matches!(kind, DriftKind::Stale | DriftKind::Ahead);
    shown.drift_counts.retain(|kind, _| is_known(*kind));
    shown.drift.retain(|d| is_known(d.kind));
    for drift in &mut shown.drift {
        if drift.kind == DriftKind::Unplaced {
            (drift.about, drift.epic) = (None, None);
        }
    }
    for node in shown.nodes.iter_mut().chain(&mut shown.unplaced) {
        node.holder = None;
        if let Some(progress) = &mut node.progress {
            progress.held = 0;
        }
    }
    if let Some(current) = &mut shown.current {
        current.progress.held = 0;
    }
    shown
}

fn whole() -> PlanView {
    PlanView::Plan {
        under: None,
        closed: true,
    }
}

/// What a task's history says, but for the ids each store gives its events.
fn told(events: Vec<HistoryEntry>) -> Vec<Value> {
    let told = |e: HistoryEntry| {
        let at = e.task.unwrap().position;
        json!([at.task_rev, at.seq, e.verb, e.before, e.after])
    };
    events.into_iter().map(told).collect()
}

fn ranked(task: &Task) -> (u32, Option<Rank>, String) {
    let state = format!("{} {:?}", task.status(), task.acceptance);
    (task.rev.get(), task.rank.clone(), state)
}

/// How often each kind of thing happened, so that the test can't quietly come to test less.
#[derive(Debug, Default)]
struct Seen {
    changed: u32,
    dry: u32,
    refused: u32,
    replaced: usize,
    roots: u32,
    carried: usize,
    placed: usize,
    compared: usize,
    drift: BTreeSet<String>,
    /// The kinds of change since a date.
    since: BTreeSet<String>,
}

/// The two stores, empty, and `MemStore`'s clock; `None` to skip.
async fn both() -> Option<(ScratchServer, SurrealStore, MemStore, MemClock)> {
    let server = ScratchServer::start_or_skip(Storage::Memory).await?;
    let admin = as_user(&server, server.muster_admin().unwrap());
    let admin = Connection::open(&admin).await.unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()));
    let store = store.await.unwrap();
    // The database's clock is the real one, so `MemStore`'s starts there too.
    let clock = MemClock::new(Timestamp::now());
    let mem = MemStore::new(clock.clone());
    Some((server, store, mem, clock))
}

impl Seen {
    fn drifts(&mut self, plan: &Roadmap) {
        let kinds = plan.drift.iter().map(|d| format!("{:?}", d.kind));
        self.drift.extend(kinds);
    }
}

#[test]
fn a_roadmap_is_read_and_changed_as_memstores_is() {
    run(|| async {
        let Some((_server, store, mem, clock)) = both().await else {
            return;
        };
        let mut seen = Seen::default();
        for case in 0..CASES {
            Box::pin(one_case(&store, &mem, &clock, case, &mut seen)).await;
        }
        eprintln!("{seen:?}");
        assert!(seen.changed >= 40 && seen.dry >= 5 && seen.refused >= 40);
        assert!(seen.replaced >= 5 && seen.roots >= 3 && seen.carried >= 5);
        assert!(seen.placed >= 60 && seen.drift.len() == 7, "{seen:?}");
        assert!(seen.compared >= 40, "{seen:?}");
        assert_eq!(seen.since.len(), 5, "{seen:?}");
    });
}

/// The write's context, a second after the last.
fn next_write(clock: &MemClock, name: &str) -> WriteContext {
    clock.advance(SignedDuration::from_secs(1)).unwrap();
    WriteContext {
        agent: "mac:orch".parse().unwrap(),
        idempotency: IdempotencyKey::new(name).unwrap(),
        request_hash: RequestHash([7; 32]),
        now: clock.now(),
    }
}

/// `plan` without whether the tasks in `served` are ready. On a date one of them waits while what
/// serves it is open, as for an audit; `MemStore` keeps no runs, so it doesn't know that they wait.
fn unjudged(mut plan: Roadmap, served: &BTreeSet<TaskId>) -> Roadmap {
    for node in plan.nodes.iter_mut().chain(&mut plan.unplaced) {
        if node.display == DisplayStatus::Ready && served.contains(&node.id) {
            node.display = DisplayStatus::Waiting;
        }
    }
    plan.next.retain(|task| !served.contains(&task.id));
    plan
}

/// The plan of a date is the one that was shown on it, at every step of a random history.
#[test]
fn the_plan_of_a_date_is_the_one_that_was_shown() {
    run(|| async {
        let clock = MemClock::new(Timestamp::now());
        let (mut compared, mut differed) = (0, 0);
        for case in 0..4 * CASES {
            let mem = MemStore::new(clock.clone());
            let mut rng = fastrand::Rng::with_seed(0x6461_7465 + u64::from(case));
            let ctx = next_write(&clock, "import");
            let (mut board, file) = board(&mut rng, case, [TASKS[0], 0], ctx.now);
            // Every write is about the first: where a task of another was isn't always known.
            board.projects[1] = board.projects[0].clone();
            let _ = fresh(mem.import(&ctx, &file, &response).await.unwrap());
            let mut shown = Vec::new();
            let mut opening = opening(&board, case);
            for n in 0..opening.len() + 2 * STEPS {
                board.look(&mem).await;
                let ctx = next_write(&clock, &format!("k-{n}"));
                let step = opening.pop_front();
                let step = step.unwrap_or_else(|| step_of(&mut rng, &board, ctx.now));
                let _ = make(&mem, &ctx, step).await;
                let plan = dated(&mem, &board.projects[0], PlanTime::Now, ctx.now).await;
                shown.push((ctx.now, plan));
            }
            let now = clock.now();
            let latest = shown.last().unwrap().1.clone();
            let mut served = BTreeSet::new();
            for id in &board.tasks {
                let task = mem.task(id).await.unwrap();
                served.extend(task.serves.map(|serves| serves.task));
            }
            for (at, mut plan) in shown {
                let time = PlanTime::At(at);
                let mut found = dated(&mem, &board.projects[0], time, now).await;
                differed += u32::from(plan.nodes != latest.nodes);
                // Which decisions were open then isn't known.
                (plan.on_person, found.on_person) = (0, 0);
                let (found, plan) = (
                    unjudged(found, &served),
                    unjudged(remembered(plan, at), &served),
                );
                assert_eq!(found, plan, "case {case}, at {at}");
                compared += 1;
            }
        }
        eprintln!("{compared} plans, {differed} of them unlike the last");
        assert!(compared >= 2_000 && differed >= 1_000);
    });
}

async fn one_case(
    store: &SurrealStore,
    mem: &MemStore,
    clock: &MemClock,
    case: u32,
    seen: &mut Seen,
) {
    let mut rng = fastrand::Rng::with_seed(0x706c_616e + u64::from(case));
    let mut n = 0;
    let mut context = || {
        n += 1;
        clock.advance(SignedDuration::from_secs(1)).unwrap();
        WriteContext {
            agent: "mac:orch".parse().unwrap(),
            idempotency: IdempotencyKey::new(format!("k-{case}-{n}")).unwrap(),
            request_hash: RequestHash([7; 32]),
            now: clock.now(),
        }
    };
    let ctx = context();
    let (mut board, file) = board(&mut rng, case, TASKS, ctx.now);
    for (name, imported) in [
        ("mem", mem.import(&ctx, &file, &response).await),
        ("surreal", store.import(&ctx, &file, &response).await),
    ] {
        fresh(imported.unwrap_or_else(|e| panic!("case {case}, {name}: {e:?}")));
    }
    let mut opening = opening(&board, case);
    let certain = opening.len();
    let mut dates = Vec::new();
    for n in 0..certain + STEPS {
        board.look(mem).await;
        let ctx = context();
        let step = opening.pop_front();
        let step = step.unwrap_or_else(|| step_of(&mut rng, &board, ctx.now));
        if let Step::Reopen(id) | Step::Claim(id) = &step
            && mem.task(id).await.unwrap().serves.is_some()
        {
            // `MemStore` keeps no runs, so it can't tell that the round is void.
            continue;
        }
        let want = make(mem, &ctx, step.clone()).await;
        let got = make(store, &ctx, step.clone()).await;
        assert_eq!(got, want, "case {case}, step {n}: {step:#?}");
        assert!(
            n >= certain || want.is_ok(),
            "case {case}, step {n}: {want:?}"
        );
        if n % 6 == 0 {
            dates.push(ctx.now);
        }
        match (&step, &want) {
            (Step::Change(write), Ok(_)) if write.dry_run => seen.dry += 1,
            (Step::Change(_), Ok(_)) => seen.changed += 1,
            (Step::Change(_), Err(_)) => seen.refused += 1,
            _ => {}
        }
        for project in &board.projects {
            let want = view(mem, project, whole(), ctx.now).await;
            let got = view(store, project, whole(), ctx.now).await;
            assert_eq!(got, want, "case {case}, after step {n}: {step:#?}");
            seen.drifts(&want.unwrap());
        }
        // What the step may have created.
        for project in &board.projects {
            let next = mem.project(project).await.unwrap().next_number.get();
            let id: TaskId = format!("{project}-{}", next - 1).parse().unwrap();
            if !board.tasks.contains(&id) {
                board.tasks.push(id);
            }
        }
    }
    for (date, project) in dates
        .iter()
        .flat_map(|d| board.projects.iter().map(move |p| (d, p)))
    {
        for time in [PlanTime::At(*date), PlanTime::Since(*date)] {
            let want = dated(mem, project, time, clock.now()).await;
            let got = dated(store, project, time, clock.now()).await;
            assert_eq!(got, want, "case {case}, {project} of {time:?}");
            let kinds = want.changes.iter().map(|c| format!("{:?}", c.kind));
            seen.since.extend(kinds);
        }
    }
    Box::pin(the_rest(store, mem, clock.now(), &board, seen)).await;
}

/// The plan's other views, on other days too, and every task's place and history.
async fn the_rest(
    store: &SurrealStore,
    mem: &MemStore,
    now: Timestamp,
    board: &Board,
    seen: &mut Seen,
) {
    let days = |n: i64| now + SignedDuration::from_hours(24 * n);
    for project in &board.projects {
        for at in [now, days(20), days(40)] {
            let open = PlanView::Plan {
                under: None,
                closed: false,
            };
            for of in [PlanView::Summary, open, whole()] {
                let want = view(mem, project, of.clone(), at).await;
                assert_eq!(view(store, project, of, at).await, want, "{project}");
                seen.drifts(&want.unwrap());
            }
        }
        for id in &board.tasks {
            let of = PlanView::Plan {
                under: Some(id.clone()),
                closed: true,
            };
            let want = view(mem, project, of.clone(), now).await;
            assert_eq!(view(store, project, of, now).await, want, "{project}: {id}");
        }
    }
    for id in &board.tasks {
        let want = mem.show(id, &ShowRequest::WHOLE).await.unwrap();
        let got = store.show(id, &ShowRequest::WHOLE).await.unwrap();
        assert_eq!(got.place, want.place, "{id}");
        assert_eq!(got.links, want.links, "{id}");
        assert_eq!(ranked(&got.task), ranked(&want.task), "{id}");
        let told_of = told(want.events.clone());
        assert_eq!(told(got.events), told_of, "{id}");
        seen.placed += usize::from(want.place.is_some());
        // `verify` holds a task to this. Both stores have it, since their histories are the same.
        let placed = want.events.iter().filter(|e| e.verb == EventVerb::Placed);
        let position = |e: &&HistoryEntry| e.task.as_ref().unwrap().position;
        if let Some(newest) = placed.max_by_key(position) {
            let after = newest.after.as_ref().unwrap();
            let mut over = want.links.iter().filter(|l| l.kind() == LinkKind::ParentOf);
            let over = over.find(|l| l.to() == id).map(|l| l.from().to_string());
            let rank = want.task.rank.as_ref().map(Rank::as_str);
            assert_eq!(after["parent"].as_str(), over.as_deref(), "{id}");
            assert_eq!(after["rank"].as_str(), rank, "{id}");
            seen.compared += 1;
        }
        for e in &want.events {
            let after = e.after.as_ref();
            seen.roots += u32::from(after.is_some_and(|a| a.get("root").is_some()));
            let replaced = after.and_then(|a| a["replaces"].as_array());
            seen.replaced += replaced.map_or(0, Vec::len);
            let linked = e.verb == EventVerb::Linked;
            let blocks = after.is_some_and(|a| a["kind"] == "blocks");
            seen.carried += usize::from(linked && blocks);
        }
    }
}

/// What the random boards come to too rarely, on a board made for it: a closed task under one that
/// a run made, which says where an unplaced one belongs and has a place beside another, and a
/// closed task that waited for one that is replaced.
#[test]
fn closed_work_that_a_plan_seldom_shows_is_read_as_memstore_reads_it() {
    run(|| async {
        let Some((_server, store, mem, clock)) = both().await else {
            return;
        };
        let now = clock.now();
        let projects = ["hand", "other"].map(|p| p.parse::<ProjectKey>().unwrap());
        let id = |n: u32| -> TaskId { format!("hand-{n}").parse().unwrap() };
        let mut tasks = Vec::new();
        for n in 1..=10 {
            let is_closed = [4, 5, 6, 9].contains(&n);
            let mut task = json!({"id": id(n), "title": format!("Task {n}"), "claim_epoch": 0,
                "rev": 1, "created_at": now, "updated_at": now, "acceptance": ["it holds"],
                "status": if is_closed { "closed" } else { "open" },
                "kind": if n < 3 { "epic" } else { "task" }});
            if is_closed {
                task["outcome"] = json!("done");
            }
            if n == 4 {
                task["serves"] = json!({"task": id(3), "step": "audit", "round": 1});
            }
            tasks.push((id(n), task));
        }
        let parents = [(1, 2), (2, 3), (4, 5), (4, 6), (2, 8), (2, 10)];
        let parents = parents.map(|(over, n)| (LinkKind::ParentOf, id(over), id(n)));
        let mut links = BTreeSet::from(parents);
        links.insert((LinkKind::RelatesTo, id(5), id(7)));
        links.insert((LinkKind::Blocks, id(8), id(9)));
        let file = file(projects.iter().zip([10, 0]), tasks, links, now);
        let context = |n: u32| WriteContext {
            agent: "mac:orch".parse().unwrap(),
            idempotency: IdempotencyKey::new(format!("h-{n}")).unwrap(),
            request_hash: RequestHash([7; 32]),
            now,
        };
        let _ = mem.import(&context(0), &file, &response).await.unwrap();
        let _ = store.import(&context(0), &file, &response).await.unwrap();
        let root = RoadmapChange::Root {
            epic: RootEpic::Existing(id(1)),
            adopt: Adopt::These(Vec::new()),
        };
        let replace = RoadmapChange::Replace {
            old: vec![id(8)],
            with: vec![id(10)],
        };
        let waited = store.task(&id(9)).await.unwrap().rev.get();
        for (n, change) in [(1, root), (2, replace)] {
            let step = sure(&projects[0], change);
            let want = make(&mem, &context(n), step.clone()).await.unwrap();
            assert_eq!(make(&store, &context(n), step).await, Ok(want));
        }

        let plan = view(&store, &projects[0], whole(), now).await.unwrap();
        let unplaced = plan.drift.iter().find(|d| d.task == id(7)).unwrap();
        assert_eq!(
            (&unplaced.about, &unplaced.epic),
            (&Some(id(5)), &Some(id(2)))
        );
        let part = PlanView::Plan {
            under: Some(id(5)),
            closed: true,
        };
        let part = view(&store, &projects[0], part, now).await.unwrap();
        let position = part.nodes[0].position.unwrap();
        assert_eq!((position.at, position.of), (1, 2));
        let after = store.task(&id(9)).await.unwrap().rev.get();
        assert_eq!(after, waited + 1);
        let board = Board {
            projects,
            tasks: (1..=10).map(id).collect(),
            epics: Vec::new(),
            open: Vec::new(),
            links: Vec::new(),
        };
        let mut seen = Seen::default();
        Box::pin(the_rest(&store, &mem, now, &board, &mut seen)).await;
    });
}
