//! Wider races of the graph's writes than the parent file's (GitHub #105): rings that many links
//! close only together, bursts of every write that adds an edge, and what the cycle walk's lock
//! conflicts with. Written by the audit of GitHub #957 to break the argument in
//! docs/concurrency.md, "Why the walk's locks are enough".
use super::{
    Attempts, Gate, GaveUp, GaveUps, Link, LinkKind, Linked, NewTask, PROJECT, Priority,
    ProjectName, ScratchServer, Store, StoreError, StoreResult, SurrealStore, TaskId, TaskKind,
    Timestamp, Title, at, by_hand, clients, is_conflict, one, race_blocks, record, response, run,
    scale, setup,
};
use core::fmt::Write as _;
use muster_core::{Project, TaskNumber};
use muster_store::ImportFile;
use std::collections::{BTreeMap, BTreeSet};

type Edge = (TaskId, TaskId);

fn task(project: &str, number: u32) -> TaskId {
    format!("{project}-{number}").parse().unwrap()
}

/// Every edge of `table`.
async fn edges(server: &ScratchServer, table: &str) -> Vec<Edge> {
    let end = |v: &serde_json::Value| {
        let number = u32::try_from(v[1].as_u64().unwrap()).unwrap();
        task(v[0].as_str().unwrap(), number)
    };
    one(
        server,
        &format!("SELECT VALUE [record::id(in), record::id(out)] FROM {table};"),
    )
    .await
    .as_array()
    .unwrap()
    .iter()
    .map(|e| (end(&e[0]), end(&e[1])))
    .collect()
}

/// The edges left once those out of a task with no edge into it are dropped, again and again:
/// none, unless there is a cycle.
fn cycle_in(mut edges: Vec<Edge>) -> Vec<Edge> {
    loop {
        let entered: BTreeSet<TaskId> = edges.iter().map(|(_, to)| to.clone()).collect();
        let before = edges.len();
        edges.retain(|(from, _)| entered.contains(from));
        if edges.len() == before {
            return edges;
        }
    }
}

#[test]
fn the_cycle_check_sees_a_cycle_and_what_only_leads_to_one_or_from_one() {
    let edge = |from, to| (task("x", from), task("x", to));
    assert_eq!(cycle_in(vec![edge(1, 2), edge(2, 3), edge(1, 3)]), []);
    let ring = [edge(1, 2), edge(2, 3), edge(3, 1)];
    assert_eq!(cycle_in(ring.to_vec()), ring);
    let mut led_to = ring.to_vec();
    led_to.push(edge(4, 1));
    assert_eq!(cycle_in(led_to), ring);
}

// ---------------------------------------------------------------------------------------------
// Rings
// ---------------------------------------------------------------------------------------------

/// `n` links that close a ring of `2n` tasks only all together, for `n` of 2 to 8, all decided
/// before any commits: exactly one is refused, as the cycle the others make, every run. The
/// refused one may give up instead.
///
/// Giving up is limited over the test's runs together, not size by size. The more links race, the
/// likelier that one of them gives up: with 8, one write can lose to more commits than it has
/// attempts. A CI runner under load saw 7 busy answers in the 160 writes of 8 links, which is few,
/// but they fell in 5 of its 20 runs.
#[test]
fn rings_that_many_links_close_together_stay_open_every_time() {
    run(|| async {
        let Some((server, _store)) = setup().await else {
            return;
        };
        let racers = clients(&server, 8).await;
        let mut first = 1;
        let mut gave_ups = GaveUps::default();
        for n in 2..=8_usize {
            let size = 2 * n;
            let pairs: Vec<(usize, usize)> = (0..n).map(|k| (2 * k, 2 * k + 1)).collect();
            let mut short = 0;
            for run in 0..scale().rings {
                let ids: Vec<TaskId> = (first..).take(size).map(|i| task(PROJECT, i)).collect();
                first += u32::try_from(size).unwrap();
                let mut sql = String::new();
                for t in &ids {
                    let t = record(t);
                    write!(
                        sql,
                        "CREATE {t} SET project = project:{PROJECT}, title = 't';"
                    )
                    .unwrap();
                }
                for (_, to) in &pairs {
                    let (from, to) = (record(&ids[*to]), record(&ids[(to + 1) % size]));
                    write!(sql, "RELATE {from}->blocks->{to};").unwrap();
                }
                server.sql(&sql).await.unwrap();

                let answers: Vec<Option<Linked>> = race_blocks(&racers, &ids, &pairs)
                    .await
                    .into_iter()
                    .map(|(answer, _)| answer)
                    .collect();
                let gave_up: Vec<GaveUp> = answers
                    .iter()
                    .filter_map(|a| match a {
                        None => Some(GaveUp::TimedOut),
                        Some(Linked::Busy) => Some(GaveUp::Busy),
                        Some(Linked::Linked | Linked::Cycle) => None,
                    })
                    .collect();
                short += u32::from(!gave_up.is_empty());
                gave_ups.count(gave_up).await;
                let stored: BTreeSet<Edge> = edges(&server, "blocks").await.into_iter().collect();
                let landed: Vec<bool> = pairs
                    .iter()
                    .map(|(from, to)| stored.contains(&(ids[*from].clone(), ids[*to].clone())))
                    .collect();
                for (answer, landed) in answers.iter().zip(&landed) {
                    let right = match answer {
                        Some(Linked::Linked) => *landed,
                        Some(Linked::Cycle | Linked::Busy) => !landed,
                        None => true,
                    };
                    assert!(right, "{n} links, run {run}: {answers:?} left {landed:?}");
                }
                let open = landed.iter().filter(|l| !**l).count();
                assert!(open > 0, "{n} links, run {run}: the ring closed");
                let count = |a: Linked| answers.iter().filter(|x| **x == Some(a)).count();
                if count(Linked::Cycle) > 0 {
                    assert_eq!(open, 1, "{n} links, run {run}: no cycle to refuse");
                }
                if count(Linked::Linked) + count(Linked::Cycle) == n {
                    assert_eq!(open, 1, "{n} links, run {run}: {answers:?}");
                }
                server.sql("DELETE blocks;").await.unwrap();
            }
            let runs = scale().rings;
            eprintln!("a ring of {n} racing links: a racer gave up in {short} of {runs} runs");
            assert!(short < runs, "no ring of {n} links was judged whole");
        }
        gave_ups.report("rings of 2 to 8 racing links");
    });
}

// ---------------------------------------------------------------------------------------------
// Bursts
// ---------------------------------------------------------------------------------------------

/// The projects of a burst's tasks, and how many tasks each has.
const PROJECTS: [&str; 3] = ["pa", "pb", "pc"];
const TASKS: u32 = 4;
const WRITERS: usize = 10;

/// One write of a burst.
#[derive(Debug, Clone)]
enum GraphWrite {
    Link(Link),
    Unlink(Link),
    /// A task that blocks the first and is a child of the second.
    Create(TaskId, TaskId),
    /// A new project of two tasks, with edges `from -> its 1 -> its 2 -> to`.
    Import {
        project: String,
        from: TaskId,
        to: TaskId,
    },
}

impl GraphWrite {
    /// A write between two of `tasks`, or an unlink of one of `blocks`.
    fn random(rng: &mut fastrand::Rng, tasks: &[TaskId], blocks: &[Edge], project: &str) -> Self {
        let from = rng.usize(..tasks.len());
        let to = (from + rng.usize(1..tasks.len())) % tasks.len();
        let (from, to) = (tasks[from].clone(), tasks[to].clone());
        match rng.u32(0..100) {
            0..60 => Self::Link(Link::new(LinkKind::Blocks, from, to).unwrap()),
            60..75 => Self::Link(Link::new(LinkKind::ParentOf, from, to).unwrap()),
            75..85 if !blocks.is_empty() => {
                let (from, to) = blocks[rng.usize(..blocks.len())].clone();
                Self::Unlink(Link::new(LinkKind::Blocks, from, to).unwrap())
            }
            75..92 => Self::Create(from, to),
            _ => Self::Import {
                project: project.to_owned(),
                from,
                to,
            },
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Link(l) if l.kind() == LinkKind::Blocks => "blocks",
            Self::Link(_) => "parent",
            Self::Unlink(_) => "unlink",
            Self::Create(..) => "create",
            Self::Import { .. } => "import",
        }
    }

    /// Makes the write, holding it at `attempts`' gate.
    async fn make(self, store: &SurrealStore, attempts: &Attempts) -> StoreResult<()> {
        let ctx = at("mac:orch", Timestamp::now());
        let result = match self {
            Self::Link(link) => {
                let respond = |l: &Link| {
                    attempts.wrote();
                    response(l)
                };
                store.link(&ctx, link, &respond).await.map(drop)
            }
            Self::Unlink(link) => {
                let respond = |u: &()| {
                    attempts.wrote();
                    response(u)
                };
                store.unlink(&ctx, link, &respond).await.map(drop)
            }
            Self::Create(blocks, parent) => {
                let new = NewTask {
                    project: blocks.project.clone(),
                    title: Title::new("new").unwrap(),
                    body: String::new(),
                    kind: TaskKind::Task,
                    priority: Priority::DEFAULT,
                    labels: BTreeSet::new(),
                    acceptance: Vec::new(),
                    files: Vec::new(),
                    blocks: vec![blocks],
                    parent: Some(parent),
                };
                let respond = |t: &_| {
                    attempts.wrote();
                    response(t)
                };
                store.create_task(&ctx, new, &respond).await.map(drop)
            }
            Self::Import { project, from, to } => {
                let respond = |i: &_| {
                    attempts.wrote();
                    response(i)
                };
                let file = import_file(&project, &from, &to);
                store.import(&ctx, &file, &respond).await.map(drop)
            }
        };
        attempts.finished();
        result
    }
}

fn import_file(project: &str, from: &TaskId, to: &TaskId) -> ImportFile {
    let now = Timestamp::now();
    let mut file = ImportFile::default();
    file.projects.push((
        1,
        Project {
            key: project.parse().unwrap(),
            name: ProjectName::new(project).unwrap(),
            repos: Vec::new(),
            next_number: TaskNumber::new(3.try_into().unwrap()),
            roadmap: None,
            created_at: now,
        },
    ));
    let (one, two) = (task(project, 1), task(project, 2));
    for (line, id) in [(2, &one), (3, &two)] {
        let new = serde_json::json!({
            "id": id, "title": "imported", "status": "open", "claim_epoch": 0, "rev": 1,
            "created_at": now, "updated_at": now,
        });
        file.tasks
            .push((line, serde_json::from_value(new).unwrap()));
    }
    let blocks =
        |from: &TaskId, to: &TaskId| Link::new(LinkKind::Blocks, from.clone(), to.clone()).unwrap();
    file.links.push((4, blocks(&one, &two)));
    file.links.push((5, blocks(from, &one)));
    file.links.push((6, blocks(&two, to)));
    file
}

/// A write's answer, by name. Any error that no order of the writes explains fails the test.
fn answer(got: &StoreResult<()>) -> &'static str {
    match got {
        Ok(()) => "ok",
        Err(StoreError::Cycle) => "cycle",
        Err(StoreError::LinkExists) => "exists",
        Err(StoreError::SecondParent) => "second parent",
        // An unlink of an edge another writer took away.
        Err(StoreError::NotFound(_)) => "not found",
        // The file is good by itself, so it is its crossing edges that are refused.
        Err(StoreError::Import { .. }) => "refused",
        Err(e) => match GaveUp::from_error(e) {
            Some(GaveUp::Busy) => "busy",
            Some(GaveUp::TimedOut) => "timed out",
            None => panic!("{e:?}"),
        },
    }
}

/// Up to 8 `blocks` and 5 `parent_of` edges, all forwards in one random order of `tasks`, so
/// they hold no cycle, and no task gets two parents.
fn acyclic(rng: &mut fastrand::Rng, tasks: &[TaskId]) -> (Vec<Edge>, Vec<Edge>) {
    let mut order = tasks.to_vec();
    rng.shuffle(&mut order);
    let (mut blocks, mut parents) = (BTreeSet::new(), BTreeMap::new());
    for i in 0..13 {
        let (from, to) = (rng.usize(..order.len()), rng.usize(..order.len()));
        if from < to && i < 8 {
            let _ = blocks.insert((order[from].clone(), order[to].clone()));
        } else if from < to {
            let _ = parents.insert(order[to].clone(), order[from].clone());
        }
    }
    let parents = parents.into_iter().map(|(child, parent)| (parent, child));
    (blocks.into_iter().collect(), parents.collect())
}

/// Bursts of [`WRITERS`] at once, each making two random writes, over a dozen tasks of three
/// projects: whatever they are answered, neither graph is left with a cycle, nor a task with two
/// parents. In every other burst each first write is held until all have written, so all of
/// them decided on snapshots without the others' edges; in the rest they run free, so a write also
/// lands between another's `begin` and its walk.
#[test]
fn bursts_of_random_writes_leave_no_cycle_and_no_second_parent() {
    run(|| async {
        let Some((server, _store)) = setup().await else {
            return;
        };
        let seed = std::env::var("MUSTER_LINK_SEED")
            .map_or_else(|_| fastrand::u64(..), |s| s.parse().unwrap());
        eprintln!("bursts: MUSTER_LINK_SEED={seed}");
        let mut rng = fastrand::Rng::with_seed(seed);
        let writers = clients(&server, WRITERS).await;
        let mut sql = String::new();
        let mut tasks = Vec::new();
        for project in PROJECTS {
            write!(
                sql,
                "CREATE project:{project} SET name = '{project}', next_number = 100;"
            )
            .unwrap();
            for number in 1..=TASKS {
                let id = task(project, number);
                write!(
                    sql,
                    "CREATE {} SET project = project:{project}, title = 't';",
                    record(&id)
                )
                .unwrap();
                tasks.push(id);
            }
        }
        server.sql(&sql).await.unwrap();

        let mut tally: BTreeMap<String, u32> = BTreeMap::new();
        let mut gave_ups = GaveUps::default();
        for burst in 0..scale().bursts {
            let (blocks, parents) = acyclic(&mut rng, &tasks);
            let mut sql = "DELETE blocks; DELETE parent_of;".to_owned();
            for (table, edges) in [("blocks", &blocks), ("parent_of", &parents)] {
                for (from, to) in edges {
                    let (from, to) = (record(from), record(to));
                    write!(sql, "RELATE {from}->{table}->{to};").unwrap();
                }
            }
            server.sql(&sql).await.unwrap();

            let held = (burst % 2 == 0).then(|| Gate::new(WRITERS));
            let start = std::sync::Arc::new(tokio::sync::Barrier::new(WRITERS));
            let mut writing = Vec::new();
            for (n, store) in writers.iter().enumerate() {
                let (store, start) = (store.clone(), start.clone());
                let turns = [0, 1].map(|i| {
                    let project = format!("i{burst}w{n}n{i}");
                    GraphWrite::random(&mut rng, &tasks, &blocks, &project)
                });
                let gates = [Attempts::new(held.as_ref()), Attempts::new(None)];
                writing.push(tokio::spawn(async move {
                    start.wait().await;
                    let mut said = Vec::new();
                    for (write, attempts) in turns.into_iter().zip(gates) {
                        let name = write.name();
                        let got = write.make(&store, &attempts).await;
                        said.push((name, got));
                    }
                    said
                }));
            }
            let mut gave_up = Vec::new();
            for writer in writing {
                for (name, got) in writer.await.unwrap() {
                    let said = format!("{name} {}", answer(&got));
                    *tally.entry(said).or_default() += 1;
                    gave_up.extend(got.err().as_ref().and_then(GaveUp::from_error));
                }
            }
            // Busy is no fault here, with ten writers on a dozen tasks; one past its deadline may
            // still land, and `count` waits for it.
            gave_ups.count(gave_up).await;
            for table in ["blocks", "parent_of"] {
                let left = edges(&server, table).await;
                if table == "parent_of" {
                    let children: BTreeSet<&TaskId> = left.iter().map(|(_, to)| to).collect();
                    assert_eq!(children.len(), left.len(), "burst {burst}: two parents");
                }
                let cycle: Vec<String> = cycle_in(left)
                    .iter()
                    .map(|(from, to)| format!("{from}->{to}"))
                    .collect();
                assert!(cycle.is_empty(), "burst {burst}: {table} holds {cycle:?}");
            }
        }
        eprintln!("bursts: {tally:?}; {gave_ups:?}");
        for said in ["blocks ok", "blocks cycle", "unlink ok", "create ok"] {
            assert!(tally.contains_key(said), "no burst had '{said}': {tally:?}");
        }
    });
}

// ---------------------------------------------------------------------------------------------
// The lock
// ---------------------------------------------------------------------------------------------

/// When the other write commits, against the walk's transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum When {
    BeforeBegin,
    BeforeTheHop,
    /// As [`When::BeforeTheHop`], and the walk's transaction had read the record already.
    BeforeTheHopOfARecordRead,
    AfterTheHop,
}

/// What docs/concurrency.md's argument asks of SurrealDB, by hand: one hop of the walk over 1,200
/// tasks conflicts with a write to any of them that committed since it began, before the lock
/// or after it, though the walk's transaction never writes that task. The controls don't.
#[test]
fn the_walks_lock_conflicts_whenever_the_other_write_commits_since_it_began() {
    const REACHED: u32 = 1200;
    /// Not reached: the task the walk's transaction writes, and another.
    const WRITTEN: u32 = 3000;
    const OUTSIDE: u32 = 3001;
    const LOCK: &str = "FOR $reached IN $frontier { SELECT VALUE id FROM $reached FOR UPDATE; };";
    run(|| async {
        let Some((server, _store)) = setup().await else {
            return;
        };
        let numbers = format!("array::range(1, {})", REACHED + 1);
        server
            .sql(&format!(
                "INSERT INTO task array::map(array::concat({numbers}, [{WRITTEN}, {OUTSIDE}]), \
                 |$n| {{ id: type::record('task', ['{PROJECT}', $n]), \
                 project: project:{PROJECT}, title: 't' }}) RETURN NONE;"
            ))
            .await
            .unwrap();
        let db = by_hand(&server).await;
        for (lock, when, target, conflicts) in [
            (LOCK, When::AfterTheHop, 1, true),
            (LOCK, When::AfterTheHop, REACHED / 2, true),
            (LOCK, When::AfterTheHop, REACHED, true),
            (LOCK, When::BeforeTheHop, 1, true),
            (LOCK, When::BeforeTheHop, REACHED, true),
            (LOCK, When::BeforeTheHopOfARecordRead, 5, true),
            (LOCK, When::BeforeBegin, 9, false),
            (LOCK, When::AfterTheHop, OUTSIDE, false),
            ("", When::AfterTheHop, REACHED / 2, false),
            ("", When::BeforeTheHop, 1, false),
        ] {
            let case = format!("{when:?} of {target}, lock {:?}", !lock.is_empty());
            let target = record(&task(PROJECT, target));
            let other = format!("UPDATE {target} SET rev += 1 RETURN NONE;");
            if when == When::BeforeBegin {
                server.sql(&other).await.unwrap();
            }
            let tx = db.clone().begin().await.unwrap();
            let read = if when == When::BeforeTheHopOfARecordRead {
                format!("SELECT * FROM {target}")
            } else {
                "RETURN 1".to_owned()
            };
            let _ = tx.query(read).await.unwrap().check().unwrap();
            if matches!(when, When::BeforeTheHop | When::BeforeTheHopOfARecordRead) {
                server.sql(&other).await.unwrap();
            }
            let hop = format!(
                "LET $frontier = array::map({numbers}, \
                 |$n| type::record('task', ['{PROJECT}', $n])); \
                 {lock} RETURN array::flatten($frontier->blocks->task);"
            );
            let _ = tx.query(hop).await.unwrap().check().unwrap();
            if when == When::AfterTheHop {
                server.sql(&other).await.unwrap();
            }
            let write = format!(
                "UPDATE {} SET rev += 1 RETURN NONE",
                record(&task(PROJECT, WRITTEN))
            );
            let _ = tx.query(write).await.unwrap().check().unwrap();
            match tx.commit().await {
                Ok(_) => assert!(!conflicts, "{case}: committed"),
                Err(e) => assert!(conflicts && is_conflict(&e), "{case}: {e}"),
            }
        }
    });
}
