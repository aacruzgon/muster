//! That a plan's one read of a whole project's history is a range of an index, that the events since
//! a date are sought by theirs, and that the tasks which have changed since lead to the rest.

use core::num::NonZeroU32;
use core::time::Duration;

use muster_core::{
    Adopt, Credential, Destination, Outcome, PlanChangeKind, PlanReason, PlanTime, Priority,
    RoadmapChange, RoadmapRequest, RootEpic, Title,
};
use muster_testkit::surreal::{ScratchServer, Storage};
use serde_json::json;

use super::*;
use crate::migrate;
use crate::surreal::Connection;
use crate::surreal::tests::{as_user, ctx, mem_store, raw, raw_conn};
use crate::test_runtime::run;
use crate::{
    CloseRequest, ImportFile, NewTask, RoadmapWrite, Store as _, StoredResponse, WriteContext,
    Written,
};

/// Two projects of 30 tasks, each third one made for the one before it.
const SEED: &str = "
    FOR $name IN ['a', 'b'] {
        LET $project = type::record('project', $name);
        CREATE $project SET name = $name;
        FOR $n IN 1..31 {
            CREATE type::record('task', [$name, $n]) SET project = $project, title = 'task',
                serves = IF $n % 3 = 0 { { task: type::record('task', [$name, $n - 1]),
                    step: 'audit', round: 1 } } ELSE { NONE };
        };
    };
";

/// The tasks that runs made are read from `task_serves`, with the bounds bound: read from the
/// table, they would cost a plan the project's whole history.
#[test]
fn what_runs_made_is_read_from_its_index_and_of_one_project() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = as_user(&server, server.muster_admin().unwrap());
        let admin = Connection::open(&admin).await.unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        server.sql(SEED).await.unwrap();
        let editor = as_user(&server, server.musterd().unwrap());
        let conn = raw_conn(&Connection::open(&editor).await.unwrap());
        let project: ProjectKey = "a".parse().unwrap();

        let plan = conn.explain(serving_in(&project)).await;
        let scans: Vec<&str> = plan.lines().filter(|l| l.contains("Scan")).collect();
        assert!(
            matches!(scans[..], [scan] if scan.contains("IndexScan") && scan.contains("task_serves")),
            "{plan}"
        );
        let mut found = conn.run(serving_in(&project)).await.unwrap();
        let found = crate::read::rows(&mut found, 0).unwrap().into_iter();
        let found = found.map(|row| decode::<Serving>(row).unwrap().ids().unwrap());
        let found: BTreeSet<(TaskId, TaskId)> = found.collect();
        let id = |n: u32| -> TaskId { format!("a-{n}").parse().unwrap() };
        let made = (1..=10).map(|n| (id(3 * n), id(3 * n - 1)));
        assert_eq!(found, made.collect());
    });
}

/// Neither read of the past goes through a table: the events are sought by their tasks, as many as
/// one statement seeks, and the tasks by their project.
#[test]
fn what_has_changed_is_read_from_indexes() {
    run(|| async {
        let conn = raw(&mem_store().await);
        let project: ProjectKey = "a".parse().unwrap();
        let tasks = |n: u32| -> Vec<RecordId> {
            let id = |n: u32| format!("a-{n}").parse().unwrap();
            (1..=n).map(|n| task_record(&id(n))).collect()
        };
        let most = u32::try_from(crate::archive::SOUGHT).unwrap();
        let since = Timestamp::now();
        let changed = history::changed_in(project_record(&project), since).unwrap();
        for (index, stmt) in [
            // Of the indexes that begin with the project, whichever SurrealDB takes.
            ("access: [project:a", changed),
            (
                "index: event_task",
                history::events_of(tasks(1), since).unwrap(),
            ),
            (
                "index: event_task",
                history::events_of(tasks(most), since).unwrap(),
            ),
        ] {
            let plan = conn.explain(stmt).await;
            assert!(plan.contains(index), "{plan}");
            assert!(!plan.contains("TableScan"), "{plan}");
        }
    });
}

/// A plan that a test writes to, each write with a key of its own.
struct Writes {
    store: SurrealStore,
    count: u32,
}

fn response<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".to_owned(),
        body: Vec::new(),
    }
}

fn id(n: u32) -> TaskId {
    format!("a-{n}").parse().unwrap()
}

/// A time between what has happened and what comes next, by both clocks.
async fn moment() -> Timestamp {
    tokio::time::sleep(Duration::from_millis(50)).await;
    let at = Timestamp::now();
    tokio::time::sleep(Duration::from_millis(50)).await;
    at
}

impl Writes {
    /// To a project with nothing in it.
    async fn new() -> Self {
        let store = mem_store().await;
        let sql = "CREATE project:a SET name = 'a'";
        let _ = raw(&store).run_text(sql).await.unwrap();
        Self::to(store)
    }

    fn to(store: SurrealStore) -> Self {
        Self { store, count: 0 }
    }

    fn ctx(&mut self) -> WriteContext {
        self.count += 1;
        let key = format!("w-{}", self.count);
        ctx("mac:orch", &key, 7, Timestamp::now())
    }

    async fn create(&mut self, n: u32, kind: TaskKind, parent: Option<u32>) {
        let new = NewTask {
            project: id(1).project,
            title: Title::new(format!("Task {n}")).unwrap(),
            body: String::new(),
            kind,
            priority: Priority::DEFAULT,
            labels: BTreeSet::new(),
            acceptance: vec!["it holds".to_owned()],
            files: Vec::new(),
            blocks: Vec::new(),
            parent: parent.map(id),
        };
        let ctx = self.ctx();
        let made = self.store.create_task(&ctx, new, &response).await.unwrap();
        assert!(matches!(made, Written::Fresh(task) if task.id == id(n)));
    }

    async fn close(&mut self, n: u32, outcome: Outcome) {
        self.try_close(n, outcome).await.unwrap();
    }

    async fn try_close(&mut self, n: u32, outcome: Outcome) -> StoreResult<()> {
        let close = CloseRequest {
            task: id(n),
            credential: Credential::Force,
            outcome,
            duplicate_of: None,
            report: Some("no more".to_owned()),
        };
        let ctx = self.ctx();
        self.store.close(&ctx, close, &response).await.map(drop)
    }

    async fn change(&mut self, change: RoadmapChange) {
        self.try_change(change).await.unwrap();
    }

    async fn try_change(&mut self, change: RoadmapChange) -> StoreResult<()> {
        let write = RoadmapWrite {
            project: id(1).project,
            request: RoadmapRequest {
                reason: PlanReason::new("why").unwrap(),
                changes: vec![change],
            },
            dry_run: false,
            launcher: None,
        };
        let ctx = self.ctx();
        let changed = self.store.change_roadmap(&ctx, &write, &response).await;
        changed.map(drop)
    }

    /// Names `n` the root, with nothing put under it.
    async fn root(&mut self, n: u32) {
        let root = RoadmapChange::Root {
            epic: RootEpic::Existing(id(n)),
            adopt: Adopt::These(Vec::new()),
        };
        self.change(root).await;
    }

    /// A random write to the first `last` tasks, of which `epics` are epics. It may be refused.
    async fn any(&mut self, rng: &mut fastrand::Rng, last: u32, epics: &[u32]) {
        let (a, b) = (id(rng.u32(1..=last)), id(rng.u32(1..=last)));
        let epic = id(epics[rng.usize(..epics.len())]);
        let made = match rng.u8(..16) {
            n @ 0..7 => {
                let to = match n {
                    0..4 => Destination::Under(epic),
                    4 => Destination::After(b),
                    _ => Destination::Out,
                };
                self.try_change(RoadmapChange::Place { task: a, to }).await
            }
            7 => {
                let adopt = Adopt::These(Vec::new());
                let epic = RootEpic::Existing(epic);
                self.try_change(RoadmapChange::Root { epic, adopt }).await
            }
            8 => {
                let (old, with) = (vec![a], vec![b]);
                self.try_change(RoadmapChange::Replace { old, with }).await
            }
            9 | 10 => self.try_close(a.number.get(), Outcome::Done).await,
            11 => {
                let ctx = self.ctx();
                let why = "again".to_owned();
                let done = self.store.reopen(&ctx, &a, why, &response).await;
                done.map(drop)
            }
            // From what it is under, or from what blocks it: the seeds used here come to no blocker.
            12..15 => {
                let mut links = self.store.links(&a, NonZeroU32::MIN).await.unwrap();
                links.retain(|l| *l.to() == a);
                let Some(link) = rng.choice(links) else {
                    return;
                };
                let ctx = self.ctx();
                let done = self.store.unlink(&ctx, link, &response).await;
                done.map(drop)
            }
            _ => {
                let Ok(link) = Link::new(LinkKind::Blocks, a, b) else {
                    return;
                };
                let ctx = self.ctx();
                let done = self.store.link(&ctx, link, &response).await;
                done.map(drop)
            }
        };
        if let Err(e) = made {
            let is_refusal = !matches!(e, StoreError::Busy | StoreError::Unavailable(_));
            assert!(is_refusal, "{e:?}");
        }
    }

    async fn place(&mut self, n: u32, to: Destination) {
        self.change(RoadmapChange::Place { task: id(n), to }).await;
    }

    async fn read(&self, time: PlanTime, clocks: SignedDuration) -> Roadmap {
        self.read_under(None, time, clocks).await
    }

    async fn read_under(
        &self,
        under: Option<u32>,
        time: PlanTime,
        clocks: SignedDuration,
    ) -> Roadmap {
        let query = RoadmapQuery {
            project: id(1).project,
            view: PlanView::Plan {
                under: under.map(id),
                closed: true,
            },
            time,
        };
        read(&self.store, &query, Timestamp::now(), clocks)
            .await
            .unwrap()
    }
}

impl Writes {
    /// Holds the answer for what is under `n`, read with clocks that agree, to `whole`, which has
    /// all of the plan of `time`.
    async fn compare_part(&self, whole: &Roadmap, n: u32, time: PlanTime) {
        let mut part = self.read_under(Some(n), time, SignedDuration::ZERO).await;
        let nodes = core::mem::take(&mut part.nodes);
        assert_eq!(nodes[0].id, id(n), "{time:?}");
        for node in &nodes {
            assert!(whole.nodes.contains(node), "{n}, {time:?}: {node:?}");
        }
        let rest = Roadmap {
            nodes: Vec::new(),
            ..whole.clone()
        };
        assert_eq!(part, rest, "{n}, {time:?}");
    }
}

/// A plan as it was shown on a date, and what has changed in it since: two phases under a root, and
/// under the first a closed epic that has left the plan with all that is under it, which hasn't
/// changed.
async fn changed_plan() -> (Writes, Timestamp, Roadmap) {
    let mut plan = Writes::new().await;
    for (n, parent) in [
        (1, None),
        (2, Some(1)),
        (3, Some(1)),
        (4, Some(2)),
        (5, Some(4)),
    ] {
        plan.create(n, TaskKind::Epic, parent).await;
    }
    for (n, parent) in [
        (6, Some(5)),
        (7, Some(5)),
        (8, Some(2)),
        (9, Some(3)),
        (10, None),
    ] {
        plan.create(n, TaskKind::Task, parent).await;
    }
    plan.root(1).await;
    for n in [6, 7, 5, 4] {
        plan.close(n, Outcome::Done).await;
    }
    let shown = plan.read(PlanTime::Now, SignedDuration::ZERO).await;
    let date = moment().await;
    plan.place(4, Destination::Out).await;
    plan.place(8, Destination::Under(id(3))).await;
    plan.close(9, Outcome::Wontfix).await;
    plan.place(10, Destination::Under(id(2))).await;
    plan.create(11, TaskKind::Task, Some(2)).await;
    (plan, date, shown)
}

/// Work that hasn't changed is found by what it was under: with clocks that agree, only what has
/// changed since the date is read beside the plan, and the answer is the same as from every task
/// with every event.
#[test]
fn what_hasnt_changed_is_found_by_what_has() {
    run(|| async {
        let (plan, date, shown) = changed_plan().await;
        for time in [PlanTime::At(date), PlanTime::Since(date)] {
            let narrow = plan.read(time, SignedDuration::ZERO).await;
            let wide = plan.read(time, SignedDuration::from_hours(1)).await;
            assert_eq!(narrow, wide, "{time:?}");
        }
        let then = plan.read(PlanTime::At(date), SignedDuration::ZERO).await;
        let ids =
            |plan: &Roadmap| -> Vec<u32> { plan.nodes.iter().map(|n| n.id.number.get()).collect() };
        assert_eq!(ids(&then), ids(&shown));
        assert_eq!(ids(&then), [2, 4, 5, 6, 7, 8, 3, 9]);
        let since = plan.read(PlanTime::Since(date), SignedDuration::ZERO).await;
        let changes = since.changes.iter();
        let changes: Vec<_> = changes.map(|c| (c.kind, c.task.id.number.get())).collect();
        assert_eq!(
            changes,
            [
                (PlanChangeKind::Added, 11),
                (PlanChangeKind::Added, 10),
                (PlanChangeKind::Moved, 8),
                (PlanChangeKind::Moved, 4),
                (PlanChangeKind::Dropped, 9),
            ]
        );
        assert_eq!(since.changes[4].reason.as_deref(), Some("no more"));
    });
}

/// A root that was closed before another was named hasn't changed since, and neither has what is
/// under it: no event leads there but the new root's own, which names the one before it. So too
/// when the old root is read for the open work that is still under it.
#[test]
fn what_was_under_a_root_closed_before_another_was_named_is_read() {
    run(|| async {
        for has_open_work in [false, true] {
            let mut plan = Writes::new().await;
            plan.create(1, TaskKind::Epic, None).await;
            plan.create(2, TaskKind::Epic, Some(1)).await;
            plan.create(3, TaskKind::Task, Some(2)).await;
            let over = has_open_work.then_some(1);
            plan.create(4, TaskKind::Task, over).await;
            plan.root(1).await;
            for n in [3, 2, 1] {
                plan.close(n, Outcome::Done).await;
            }
            let shown = plan.read(PlanTime::Now, SignedDuration::ZERO).await;
            let date = moment().await;
            let next = RoadmapChange::Root {
                epic: RootEpic::New(Title::new("The next plan").unwrap()),
                adopt: Adopt::These(Vec::new()),
            };
            plan.change(next).await;

            let then = plan.read(PlanTime::At(date), SignedDuration::ZERO).await;
            let ids = |plan: &Roadmap| -> Vec<u32> {
                plan.nodes.iter().map(|n| n.id.number.get()).collect()
            };
            let want: &[u32] = if has_open_work { &[2, 3, 4] } else { &[2, 3] };
            assert_eq!(ids(&then), want, "open work: {has_open_work}");
            assert_eq!(ids(&then), ids(&shown));
            assert_eq!(then.root, shown.root);
        }
    });
}

/// What is beside the task asked for is read for its position alone. An older plan needs what is
/// under that too, which the phase's state and progress count.
#[test]
fn a_part_of_an_older_plan_counts_all_of_its_phase() {
    run(|| async {
        let mut plan = Writes::new().await;
        for (n, kind, parent) in [
            (1, TaskKind::Epic, None),
            (2, TaskKind::Epic, Some(1)),
            (3, TaskKind::Epic, Some(2)),
            (4, TaskKind::Task, Some(3)),
            (5, TaskKind::Task, Some(2)),
            (6, TaskKind::Epic, None),
        ] {
            plan.create(n, kind, parent).await;
        }
        plan.root(1).await;
        for n in [4, 3] {
            plan.close(n, Outcome::Done).await;
        }
        let date = moment().await;
        for n in [5, 2, 1] {
            plan.close(n, Outcome::Done).await;
        }
        plan.root(6).await;

        let at = PlanTime::At(date);
        let part = plan.read_under(Some(5), at, SignedDuration::ZERO).await;
        let whole = plan.read(at, SignedDuration::ZERO).await;
        let progress = part.current.as_ref().unwrap().progress;
        assert_eq!((progress.done, progress.open), (1, 1));
        assert_eq!(part.current, whole.current);
    });
}

/// As [`what_hasnt_changed_is_found_by_what_has`], on random plans. The root and the phases of each
/// are closed, and then another root is named and a little of the work goes on, so that most of what
/// an older plan had hasn't changed since. And what an answer says beside its nodes is the same when
/// it is asked for a part of the plan.
#[test]
fn a_random_past_is_the_same_from_what_has_changed_as_from_every_task() {
    run(|| async {
        let (mut compared, mut of_old_roots) = (0, 0);
        for case in 0..8 {
            let (all, old) = Box::pin(a_random_past(case)).await;
            compared += all;
            of_old_roots += old;
        }
        eprintln!("{compared} plans, {of_old_roots} with closed work under another root");
        assert!(compared == 24 && of_old_roots >= 12);
    });
}

/// A random project `a` of 14 tasks, its first four epics and the first of those its root. The
/// second is a phase, open as the root is, with the third in it, which is closed as most of the
/// rest is.
fn random_board(rng: &mut fastrand::Rng) -> ImportFile {
    let now = Timestamp::now();
    let mut file = ImportFile::default();
    let project = json!({"key": "a", "name": "A", "repos": [], "next_number": 15, "roadmap": id(1),
        "created_at": now});
    file.projects
        .push((1, serde_json::from_value(project).unwrap()));
    for n in 1..=14 {
        let is_closed = n == 3 || (n > 3 && rng.u8(..4) > 0);
        let mut task = json!({"id": id(n), "title": format!("Task {n}"), "claim_epoch": 0,
            "rev": 1, "created_at": now, "updated_at": now, "acceptance": ["it holds"],
            "status": if is_closed { "closed" } else { "open" },
            "kind": if n < 5 { "epic" } else { "task" }});
        if is_closed {
            task["outcome"] = json!("done");
        }
        file.tasks
            .push((file.tasks.len() + 2, serde_json::from_value(task).unwrap()));
        let mut links = Vec::new();
        if n == 2 || n == 3 {
            links.push((LinkKind::ParentOf, n - 1));
        } else if n > 3 && rng.u8(..5) > 0 {
            links.push((LinkKind::ParentOf, rng.u32(1..n.min(5))));
        }
        if n > 5 && rng.bool() {
            links.push((LinkKind::Blocks, rng.u32(5..n)));
        }
        for (kind, from) in links {
            let link = Link::new(kind, id(from), id(n)).unwrap();
            file.links.push((file.links.len() + 100, link));
        }
    }
    file
}

/// How many plans of a date were compared, and how many of them had another root than the one now,
/// with closed work under it.
async fn a_random_past(case: u32) -> (u32, u32) {
    let mut rng = fastrand::Rng::with_seed(0x7061_7374 + u64::from(case));
    let mut plan = Writes::to(mem_store().await);
    let (ctx, board) = (plan.ctx(), random_board(&mut rng));
    let _ = plan.store.import(&ctx, &board, &response).await.unwrap();
    let mut dates = vec![moment().await];
    for n in [4, 3, 2, 1] {
        // Refused to one that is closed.
        let _ = plan.try_close(n, Outcome::Done).await;
    }
    dates.push(moment().await);
    plan.create(15, TaskKind::Epic, None).await;
    plan.root(15).await;
    for is_dated in [true, false] {
        for _ in 0..3 {
            plan.any(&mut rng, 15, &[1, 2, 3, 4, 15]).await;
        }
        if is_dated {
            dates.push(moment().await);
        }
    }

    let now = plan.read(PlanTime::Now, SignedDuration::ZERO).await;
    let (mut compared, mut of_old_roots) = (0, 0);
    for (n, date) in dates.into_iter().enumerate() {
        for time in [PlanTime::At(date), PlanTime::Since(date)] {
            let narrow = plan.read(time, SignedDuration::ZERO).await;
            let wide = plan.read(time, SignedDuration::from_hours(1)).await;
            assert_eq!(narrow, wide, "case {case}, {time:?}");
            if time == PlanTime::At(date) {
                compared += 1;
                let has_closed = wide.nodes.iter().any(|n| n.outcome.is_some());
                of_old_roots += u32::from(wide.root != now.root && has_closed);
                // Every part of the plan whose phases were still open, and one of each other.
                let parts = if n == 0 { wide.nodes.len() } else { 1 };
                let mut asked: Vec<u32> = wide.nodes.iter().map(|n| n.id.number.get()).collect();
                rng.shuffle(&mut asked);
                for of in asked.into_iter().take(parts) {
                    plan.compare_part(&wide, of, time).await;
                }
            }
        }
    }
    (compared, of_old_roots)
}

/// With no time left the epics' events are read all the same, since without them there is no plan
/// to show. The other tasks that have changed, but for those read with the epics, are named as
/// unread, and the answer isn't whole.
#[test]
fn without_time_the_epics_events_are_read_and_the_rest_is_named() {
    run(|| async {
        let (mut plan, date, _) = changed_plan().await;
        // More than are read at once.
        let last = 11 + u32::try_from(crate::archive::SOUGHT).unwrap();
        for n in 12..=last {
            plan.create(n, TaskKind::Task, Some(2)).await;
        }
        let query = RoadmapQuery {
            project: id(1).project,
            view: PlanView::Summary,
            time: PlanTime::At(date),
        };
        let (query, now) = (&query, Timestamp::now());
        let history = plan.store.read(|tx| async move {
            let result = async {
                let enough = Instant::now() + Duration::from_secs(60);
                let (plan, roots) = facts(&tx, query, now, enough).await?;
                plan.history(roots, (date, date), Instant::now()).await
            }
            .await;
            (tx, result)
        });
        let history = history.await.unwrap();
        assert!(history.unread.contains(&id(last)), "{:?}", history.unread);
        let epics = (1..=5).map(id).collect();
        assert!(history.unread.is_disjoint(&epics), "{:?}", history.unread);
        let told: BTreeSet<&TaskId> = history.events.iter().map(|e| &e.task).collect();
        assert!(told.contains(&id(4)), "{told:?}");
        assert!(told.is_disjoint(&history.unread.iter().collect()));
        assert!(history.facts.truncated || !history.facts.cut.is_empty());
        let view = PlanView::Plan {
            under: None,
            closed: true,
        };
        let then = muster_core::dated_roadmap(&history.facts, &history, &view, query.time, now);
        let then = then.unwrap();
        assert!(then.truncated);
        let ids = then.nodes.iter().map(|n| n.id.clone());
        assert!(ids.collect::<BTreeSet<_>>().is_disjoint(&history.unread));
    });
}
