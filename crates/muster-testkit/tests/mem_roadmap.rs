//! `MemStore`'s roadmap: what a change writes, and what reads it (docs/living-roadmap.md). The
//! rules themselves are `muster-core`'s tests'.

use std::collections::BTreeSet;
use std::num::NonZeroU32;

use jiff::Timestamp;
use muster_core::{
    Adopt, DEFAULT_GATE, Destination, EventVerb, ExitCode, HistoryEntry, Lease, Link, LinkKind,
    NoteKind, Outcome, PlanReason, PlanTime, PlanView, Priority, Project, ProjectName, Roadmap,
    RoadmapChange, RoadmapError, RoadmapRequest, RootEpic, Status, Task, TaskId, TaskKind, Title,
};
use muster_store::{
    ClaimRequest, ClaimTarget, ImportFile, NewTask, RequestHash, RoadmapChanged, RoadmapQuery,
    RoadmapWrite, ShowRequest, Store, StoreError, StoreResult, StoredResponse, WriteContext,
    Written,
};
use muster_testkit::mem::{MemClock, MemStore};
use serde_json::json;

fn t0() -> Timestamp {
    "2026-12-30T00:00:00Z".parse().unwrap()
}

/// `app-7`.
fn id(n: u32) -> TaskId {
    format!("app-{n}").parse().unwrap()
}

/// The write's context, for the request that `key` names.
fn ctx(key: &str) -> WriteContext {
    let mut hash = [0; 32];
    hash[..key.len()].copy_from_slice(key.as_bytes());
    WriteContext {
        agent: "mac:orch".parse().unwrap(),
        idempotency: key.parse().unwrap(),
        request_hash: RequestHash(hash),
        now: t0(),
    }
}

fn response<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".into(),
        body: b"{}".to_vec(),
    }
}

fn fresh<T>(written: Written<T>) -> T {
    match written {
        Written::Fresh(value) => value,
        Written::Replayed(r) => panic!("replayed: {r:?}"),
    }
}

/// A task's parent and its rank.
type Spot = (Option<String>, Option<String>);

/// A project `app` with two epics, `app-1` over `app-3` and `app-4`, `app-2` over `app-5`, and
/// `app-6` under nothing. No roadmap yet.
struct Plan(MemStore);

impl Plan {
    async fn new() -> Self {
        let plan = Self(MemStore::new(MemClock::new(t0())));
        let name = ProjectName::new("App").unwrap();
        let (key, by) = ("app".parse().unwrap(), ctx("app"));
        let made = plan.0.create_project(&by, key, name, &response);
        fresh(made.await.unwrap());
        for (n, parent) in [
            (1, None),
            (2, None),
            (3, Some(1)),
            (4, Some(1)),
            (5, Some(2)),
            (6, None),
        ] {
            let kind = if n <= 2 {
                TaskKind::Epic
            } else {
                TaskKind::Task
            };
            let task = NewTask {
                project: "app".parse().unwrap(),
                title: Title::new(format!("Task {n}")).unwrap(),
                body: String::new(),
                kind,
                priority: Priority::DEFAULT,
                labels: BTreeSet::new(),
                acceptance: Vec::new(),
                files: Vec::new(),
                blocks: Vec::new(),
                parent: parent.map(id),
            };
            let by = ctx(&format!("create-{n}"));
            let made = plan.0.create_task(&by, task, &response);
            assert_eq!(fresh(made.await.unwrap()).id, id(n));
        }
        plan
    }

    /// The same, with `app-7` as its roadmap's root over both epics.
    async fn started() -> Self {
        let plan = Self::new().await;
        plan.change("init", vec![init()]).await.unwrap();
        plan
    }

    async fn write(
        &self,
        key: &str,
        changes: Vec<RoadmapChange>,
        dry_run: bool,
    ) -> StoreResult<Written<RoadmapChanged>> {
        let write = RoadmapWrite {
            project: "app".parse().unwrap(),
            request: RoadmapRequest {
                reason: PlanReason::new("the radio isn't chosen").unwrap(),
                changes,
            },
            dry_run,
            launcher: None,
        };
        self.0.change_roadmap(&ctx(key), &write, &response).await
    }

    async fn change(&self, key: &str, changes: Vec<RoadmapChange>) -> StoreResult<RoadmapChanged> {
        self.write(key, changes, false).await.map(fresh)
    }

    async fn read(&self) -> Roadmap {
        let query = RoadmapQuery {
            project: "app".parse().unwrap(),
            view: PlanView::Plan {
                under: None,
                closed: true,
            },
            time: PlanTime::Now,
        };
        self.0.roadmap(&query, t0()).await.unwrap()
    }

    async fn order(&self) -> Vec<u32> {
        let nodes = self.read().await.nodes;
        nodes.iter().map(|n| n.id.number.get()).collect()
    }

    async fn task(&self, n: u32) -> Task {
        self.0.task(&id(n)).await.unwrap()
    }

    async fn rev(&self, n: u32) -> u32 {
        self.task(n).await.rev.get()
    }

    /// Where the task is: its parent and its rank.
    async fn spot(&self, n: u32) -> Spot {
        let links = self.0.links(&id(n), NonZeroU32::MIN).await.unwrap();
        let mut over = links.iter().filter(|l| l.kind() == LinkKind::ParentOf);
        let over = over.find(|l| *l.to() == id(n));
        let rank = self.task(n).await.rank;
        (
            over.map(|l| l.from().to_string()),
            rank.map(|r| r.as_str().to_owned()),
        )
    }

    /// Where each of the task's `placed` events says it went, oldest first.
    async fn spots(&self, n: u32) -> Vec<Spot> {
        let events = self.0.events(&id(n)).await.unwrap();
        let placed = events.iter().filter(|e| e.verb == EventVerb::Placed);
        let said = |e: &HistoryEntry, key: &str| {
            let after = e.after.as_ref().unwrap();
            after[key].as_str().map(str::to_owned)
        };
        placed
            .map(|e| (said(e, "parent"), said(e, "rank")))
            .collect()
    }

    /// The task's events of its newest commit.
    async fn newest(&self, n: u32) -> Vec<HistoryEntry> {
        let mut events = self.0.events(&id(n)).await.unwrap();
        let rev = |e: &HistoryEntry| e.task.as_ref().unwrap().position.task_rev;
        let last = rev(events.last().unwrap());
        events.retain(|e| rev(e) == last);
        events
    }
}

fn init() -> RoadmapChange {
    RoadmapChange::Root {
        epic: RootEpic::New(Title::new("App").unwrap()),
        adopt: Adopt::All,
    }
}

fn place(task: u32, to: Destination) -> RoadmapChange {
    RoadmapChange::Place { task: id(task), to }
}

#[tokio::test]
async fn starting_a_roadmap_creates_its_root_and_gates_its_phases_in_one_write() {
    let plan = Plan::new().await;
    assert_eq!(plan.read().await.root, None);
    let changed = plan.change("init", vec![init()]).await.unwrap();
    assert!(changed.decision.root.unwrap().created);
    let project = plan.0.project(&"app".parse().unwrap()).await.unwrap();
    assert_eq!(project.roadmap, Some(id(7)));
    assert_eq!(project.next_number.get(), 8);
    assert_eq!(plan.order().await, [1, 3, 4, 2, 5]);

    let root = plan.task(7).await;
    assert_eq!((root.kind, root.rev.get()), (TaskKind::Epic, 1));
    assert_eq!(root.created_by, Some("mac:orch".parse().unwrap()));
    let events = plan.newest(7).await;
    let verbs: Vec<_> = events.iter().map(|e| e.verb).collect();
    assert_eq!(verbs, [EventVerb::Created, EventVerb::Placed]);
    assert_eq!(events[1].before, Some(json!({"root": null})));
    let after = json!({"root": "app-7", "reason": "the radio isn't chosen"});
    assert_eq!(events[1].after, Some(after));

    // A phase has its place and its gate, each with its event.
    assert_eq!(plan.task(1).await.acceptance, [DEFAULT_GATE]);
    let events = plan.newest(1).await;
    let verbs: Vec<_> = events.iter().map(|e| e.verb).collect();
    assert_eq!(verbs, [EventVerb::Placed, EventVerb::Edited]);
    let rank = plan.task(1).await.rank.unwrap();
    assert_eq!(events[0].after.as_ref().unwrap()["parent"], "app-7");
    assert_eq!(events[0].after.as_ref().unwrap()["rank"], rank.as_str());
    let gate = json!({"acceptance": ["every task under this phase is closed"]});
    assert_eq!(events[1].after, Some(gate));

    let links = plan.0.links(&id(7), NonZeroU32::MIN).await.unwrap();
    assert_eq!(links.len(), 2);
}

#[tokio::test]
async fn a_move_writes_the_task_once_and_bumps_both_epics() {
    let plan = Plan::started().await;
    let revs = [plan.rev(1).await, plan.rev(2).await, plan.rev(5).await];
    let moved = place(3, Destination::Before(id(5)));
    plan.change("move", vec![moved]).await.unwrap();
    assert_eq!(plan.order().await, [1, 4, 2, 3, 5]);
    // Another move under either epic would conflict; what stayed in place isn't written.
    let now = [plan.rev(1).await, plan.rev(2).await, plan.rev(5).await];
    assert_eq!(now, [revs[0] + 1, revs[1] + 1, revs[2]]);
    let events = plan.newest(3).await;
    assert_eq!(events.len(), 1);
    // They have no event of their own, so the move's says where it left each.
    let before = json!({"parent": "app-1", "rank": null, "parent_rev": now[0]});
    assert_eq!(events[0].before, Some(before));
    assert_eq!(events[0].after.as_ref().unwrap()["parent_rev"], now[1]);

    let shown = plan.0.show(&id(3), &ShowRequest::WHOLE).await.unwrap();
    let place_of = shown.place.unwrap();
    assert_eq!((place_of.position.at, place_of.position.of), (1, 2));
    assert_eq!(place_of.after.unwrap().task.id, id(5));
    let shown = plan.0.show(&id(6), &ShowRequest::WHOLE).await.unwrap();
    assert_eq!(shown.place, None);
}

#[tokio::test]
async fn a_dry_run_says_the_same_and_writes_nothing() {
    let plan = Plan::started().await;
    let before = (
        plan.order().await,
        plan.rev(3).await,
        plan.0.request_count(),
    );
    let split = || {
        vec![
            place(6, Destination::After(id(3))),
            RoadmapChange::Replace {
                old: vec![id(4)],
                with: vec![id(6)],
            },
        ]
    };
    let dry = fresh(plan.write("plan", split(), true).await.unwrap());
    assert!(dry.write.dry_run);
    let after = (
        plan.order().await,
        plan.rev(3).await,
        plan.0.request_count(),
    );
    assert_eq!(after, before);
    // The key is still free: the change itself can have it.
    let done = plan.change("plan", split()).await.unwrap();
    assert_eq!(done.decision, dry.decision);
    assert_eq!(plan.order().await, [1, 3, 6, 4, 2, 5]);
    // A repeat of it answers what the first was sent, and moves nothing again.
    let again = plan.write("plan", split(), false).await.unwrap();
    assert!(matches!(again, Written::Replayed(_)), "{again:?}");
}

#[tokio::test]
async fn a_replace_closes_the_old_task_with_the_reason_and_what_waited_still_waits() {
    let plan = Plan::started().await;
    let blocks = Link::new(LinkKind::Blocks, id(3), id(5)).unwrap();
    fresh(plan.0.link(&ctx("link"), blocks, &response).await.unwrap());
    let split = RoadmapChange::Replace {
        old: vec![id(3)],
        with: vec![id(6), id(4)],
    };
    plan.change("split", vec![split]).await.unwrap();
    assert_eq!(plan.order().await, [1, 6, 3, 4, 2, 5]);
    let old = plan.task(3).await;
    let closure = old.state().closure().unwrap();
    assert_eq!(closure.outcome, Outcome::Superseded);
    assert_eq!(closure.report.as_deref(), Some("the radio isn't chosen"));
    let notes = plan.0.notes(&id(3)).await.unwrap();
    assert_eq!(notes[0].kind, NoteKind::Report);
    // app-5 waited for app-3 and now for both of these.
    let links = plan.0.links(&id(5), NonZeroU32::MIN).await.unwrap();
    for new in [4, 6] {
        let link = Link::new(LinkKind::Blocks, id(new), id(5)).unwrap();
        assert!(links.contains(&link), "app-{new}");
        let link = Link::new(LinkKind::RelatesTo, id(3), id(new)).unwrap();
        let of_old = plan.0.links(&id(3), NonZeroU32::MIN).await.unwrap();
        assert!(of_old.contains(&link), "app-{new}");
    }
    let events = plan.0.events(&id(4)).await.unwrap();
    let mut placed = events.iter().rev().filter(|e| e.verb == EventVerb::Placed);
    let newest = placed.next().unwrap().after.as_ref().unwrap();
    assert_eq!(newest["replaces"], json!(["app-3"]));
    let under = plan.task(1).await.rev.get();
    assert_eq!(
        (&newest["parent"], &newest["parent_rev"]),
        (&json!("app-1"), &json!(under))
    );
}

#[tokio::test]
async fn a_refused_change_writes_nothing_and_has_its_exit_code() {
    let plan = Plan::started().await;
    let claim = ClaimRequest {
        target: ClaimTarget::Task(id(3)),
        lease: Lease::new(jiff::SignedDuration::from_mins(15)).unwrap(),
    };
    let claimed = plan.0.claim(&ctx("claim"), claim, &response).await;
    let _ = fresh(claimed.unwrap());
    let order = plan.order().await;
    let first = place(5, Destination::Under(id(1)));
    let replace = |old, with| RoadmapChange::Replace {
        old: vec![id(old)],
        with: vec![id(with)],
    };
    for (n, change, want) in [
        (0, replace(3, 4), ExitCode::AlreadyClaimed),
        (1, place(99, Destination::Out), ExitCode::NotFound),
        (2, place(1, Destination::Under(id(1))), ExitCode::BadInput),
        (3, place(7, Destination::Out), ExitCode::BadInput),
    ] {
        let changes = vec![first.clone(), change];
        let refused = plan.change(&format!("refused-{n}"), changes).await;
        assert_eq!(refused.unwrap_err().exit_code(), want, "{n}");
    }
    assert_eq!(plan.order().await, order);
    // Moving held work is no change to who holds it.
    plan.change("held", vec![place(3, Destination::Under(id(2)))])
        .await
        .unwrap();
    assert_eq!(plan.task(3).await.status(), Status::InProgress);
}

/// `link` and `unlink` go on moving tasks as they did: a linked child follows the ranked ones,
/// an unlinked one leaves its rank behind, and neither puts a root under anything.
#[tokio::test]
async fn link_and_unlink_keep_a_rank_with_its_parent() {
    let plan = Plan::started().await;
    plan.change("rank", vec![place(4, Destination::Before(id(3)))])
        .await
        .unwrap();
    let parent_of = |from, to| Link::new(LinkKind::ParentOf, id(from), id(to)).unwrap();
    let unlinked = plan.0.unlink(&ctx("out"), parent_of(1, 4), &response).await;
    fresh(unlinked.unwrap());
    assert_eq!(plan.task(4).await.rank, None);
    let placed = |events: Vec<HistoryEntry>| {
        let last = events.into_iter().next_back().unwrap();
        assert_eq!(last.verb, EventVerb::Placed);
        (last.before.unwrap(), last.after.unwrap())
    };
    let nowhere = json!({"parent": null, "rank": null});
    let (before, after) = placed(plan.newest(4).await);
    assert_eq!(before["parent"], "app-1");
    assert!(before["rank"].is_string());
    let reason = json!({"parent": null, "rank": null, "reason": "unlinked from app-1"});
    assert_eq!(after, reason);
    let linked = plan.0.link(&ctx("in"), parent_of(1, 4), &response).await;
    fresh(linked.unwrap());
    let reason = |reason: &str| json!({"parent": "app-1", "rank": null, "reason": reason});
    let told = placed(plan.newest(4).await);
    assert_eq!(told, (nowhere.clone(), reason("linked under app-1")));
    let created = plan.0.events(&id(3)).await.unwrap();
    let created = created.into_iter().filter(|e| e.verb == EventVerb::Placed);
    let told = placed(created.collect());
    assert_eq!(told, (nowhere, reason("created under app-1")));
    assert_eq!(plan.order().await, [1, 3, 4, 2, 5]);
    let refused = plan.0.link(&ctx("root"), parent_of(2, 7), &response).await;
    assert!(
        matches!(&refused, Err(StoreError::Roadmap(RoadmapError::IsRoot(root))) if *root == id(7)),
        "{refused:?}"
    );
}

/// `verify` compares a task's parent and rank with what its newest `placed` event says
/// (docs/backup-and-recovery.md, "What catches a torn export"). Nothing can tear `MemStore`, so
/// this holds what the check relies on: every write that changes either says so, an import too.
#[tokio::test]
async fn a_tasks_newest_placed_event_says_where_it_is() {
    let plan = Plan::started().await;
    for (key, change) in [
        ("move", place(3, Destination::Under(id(2)))),
        ("order", place(5, Destination::After(id(3)))),
        ("in", place(6, Destination::Under(id(1)))),
    ] {
        plan.change(key, vec![change]).await.unwrap();
    }
    let out = Link::new(LinkKind::ParentOf, id(2), id(5)).unwrap();
    fresh(plan.0.unlink(&ctx("out"), out, &response).await.unwrap());

    // A file of another project puts it under one of its tasks.
    let app = plan.0.project(&"app".parse().unwrap()).await.unwrap();
    let lib = Project {
        key: "lib".parse().unwrap(),
        roadmap: None,
        ..app
    };
    let mut parts = plan.task(4).await.into_parts();
    parts.id = "lib-1".parse().unwrap();
    parts.rank = None;
    let over = Task::new(parts).unwrap();
    let link = Link::new(LinkKind::ParentOf, over.id.clone(), id(5)).unwrap();
    let file = ImportFile {
        projects: vec![(1, lib)],
        tasks: vec![(2, over)],
        links: vec![(3, link)],
        ..ImportFile::default()
    };
    fresh(plan.0.import(&ctx("lib"), &file, &response).await.unwrap());
    assert_eq!(plan.spot(5).await, (Some("lib-1".to_owned()), None));

    for n in 1..=7 {
        let said = plan.spots(n).await;
        assert_eq!(said.last(), Some(&plan.spot(n).await), "app-{n}");
    }
    // Without the newest, as in a torn export, the one before it says something else.
    for n in [3, 5] {
        let said = plan.spots(n).await;
        let before = said.iter().rev().nth(1);
        assert_ne!(before, Some(&plan.spot(n).await), "app-{n}");
    }
}

#[tokio::test]
async fn a_worker_launched_by_another_agent_is_refused_and_an_unknown_project_isnt_found() {
    let plan = Plan::started().await;
    let mut write = RoadmapWrite {
        project: "app".parse().unwrap(),
        request: RoadmapRequest {
            reason: PlanReason::new("mine").unwrap(),
            changes: vec![place(6, Destination::Under(id(1)))],
        },
        dry_run: false,
        launcher: Some("rex-agent".into()),
    };
    let refused = plan.0.change_roadmap(&ctx("w"), &write, &response).await;
    assert_eq!(refused.unwrap_err().exit_code(), ExitCode::BadInput);
    write.launcher = None;
    write.project = "nope".parse().unwrap();
    let refused = plan.0.change_roadmap(&ctx("p"), &write, &response).await;
    assert_eq!(refused.unwrap_err().exit_code(), ExitCode::NotFound);
}
