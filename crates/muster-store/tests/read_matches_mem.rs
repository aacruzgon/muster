//! The store's reads answer as `MemStore` does for the same data (docs/roadmap.md, T0 and K2;
//! the trait's documentation is the contract both follow).
//!
//! A scenario runs through `MemStore`'s writes: tasks of every kind and state, every edge, a
//! claim, notes, a close, a reopen, a block, a deferral. Its tasks, edges, notes and events
//! are then written into SurrealDB as they are (`support/seed.rs`), and each read is asked of
//! both stores.
//!
//! `task.created_at` and `updated_at` are `VALUE time::now()` in the schema, so SurrealDB
//! keeps its own and the two are set equal before tasks are compared. Tasks are written in
//! the order `MemStore` created them, so their ages agree in the order `ready` sorts by.

#[path = "support/runtime.rs"]
mod runtime;
#[path = "support/seed.rs"]
mod seed;

use core::num::NonZeroU32;
use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    BlockedOn, ClaimToken, Credential, IdempotencyKey, Lease, Link, LinkKind, NoteKind, Outcome,
    Priority, ProjectKey, ProjectName, Serves, Task, TaskId, TaskKind, Title,
};
use muster_store::{
    BlockRequest, ClaimRequest, ClaimTarget, CloseRequest, ImportFile, NewNote, NewTask,
    ProjectGraphQuery, ReadyQuery, RequestHash, ShowRequest, Store, StoredResponse, TaskFilter,
    TaskHead, WriteContext, Written, survivors,
};
use muster_testkit::mem::{MemClock, MemStore};
use runtime::run;
use seed::{env, project, put};

fn tid(s: &str) -> TaskId {
    s.parse().unwrap()
}

fn key(s: &str) -> ProjectKey {
    s.parse().unwrap()
}

fn rsp<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "text/plain".to_owned(),
        body: Vec::new(),
    }
}

fn fresh<T>(w: Written<T>) -> T {
    match w {
        Written::Fresh(v) => v,
        Written::Replayed(r) => panic!("replayed: {r:?}"),
    }
}

/// `MemStore` with its clock, and a counter that gives each write its own key.
struct Mem {
    store: MemStore,
    clock: MemClock,
    n: u8,
}

impl Mem {
    fn ctx(&mut self, who: &str) -> WriteContext {
        self.n += 1;
        self.clock.advance(SignedDuration::from_secs(7)).unwrap();
        WriteContext {
            agent: who.parse().unwrap(),
            idempotency: IdempotencyKey::new(format!("k{}", self.n)).unwrap(),
            request_hash: RequestHash([self.n; 32]),
            now: self.clock.now(),
        }
    }

    async fn create(&mut self, project: &str, title: &str, f: impl FnOnce(&mut NewTask)) -> Task {
        let mut t = NewTask {
            project: key(project),
            title: Title::new(title).unwrap(),
            body: format!("body of {title}"),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            labels: BTreeSet::new(),
            acceptance: vec!["it works".to_owned()],
            files: vec!["crates/x.rs".to_owned()],
            blocks: Vec::new(),
            parent: None,
        };
        f(&mut t);
        let ctx = self.ctx("mac:orch");
        fresh(self.store.create_task(&ctx, t, &rsp).await.unwrap())
    }

    async fn link(&mut self, kind: LinkKind, from: &str, to: &str) {
        let ctx = self.ctx("mac:orch");
        let l = Link::new(kind, tid(from), tid(to)).unwrap();
        let _ = fresh(self.store.link(&ctx, l, &rsp).await.unwrap());
    }

    /// Imports the project `project` with one task, which serves a round of `of`'s: the only way
    /// to such a task with no procedure to run.
    async fn import_served(&mut self, project: &str, of: &str) {
        let of = self.store.task(&tid(of)).await.unwrap();
        let mut home = self.store.project(&of.id.project).await.unwrap();
        home.key = key(project);
        let mut parts = of.clone().into_parts();
        parts.id = tid(&format!("{project}-1"));
        parts.serves = Some(Serves {
            task: of.id,
            step: "audit".to_owned(),
            round: 1,
        });
        let file = ImportFile {
            projects: vec![(1, home)],
            tasks: vec![(2, Task::new(parts).unwrap())],
            ..ImportFile::default()
        };
        let ctx = self.ctx("mac:orch");
        let _ = fresh(self.store.import(&ctx, &file, &rsp).await.unwrap());
    }

    async fn claim(&mut self, who: &str, task: &str) -> ClaimToken {
        let ctx = self.ctx(who);
        let request = ClaimRequest {
            target: ClaimTarget::Task(tid(task)),
            lease: Lease::new(SignedDuration::from_mins(15)).unwrap(),
        };
        fresh(self.store.claim(&ctx, request, &rsp).await.unwrap()).token
    }
}

/// `t` with its stored times set to one instant, so tasks compare apart from them.
fn timeless(t: &Task) -> Task {
    let mut p = t.clone().into_parts();
    let epoch: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
    p.created_at = epoch;
    p.updated_at = epoch;
    Task::new(p).unwrap()
}

fn timeless_all(tasks: &[Task]) -> Vec<Task> {
    tasks.iter().map(timeless).collect()
}

/// The graph of each project, from each frontier, at each number of hops, and as each deferral
/// ends, is the same from both stores.
async fn project_graphs_match(store: &impl Store, mem: &MemStore, now: Timestamp) {
    use muster_core::DisplayStatus as D;
    let mut seen = BTreeSet::new();
    for at in [
        now,
        now + SignedDuration::from_mins(90),
        now + SignedDuration::from_hours(3),
    ] {
        for name in ["pj", "other", "empty"] {
            for frontier in [&D::FRONTIER[..], &D::ALL[..], &[D::Deferred, D::Blocked]] {
                for hops in [0, 1, 2, 6] {
                    let query = ProjectGraphQuery {
                        project: key(name),
                        frontier: frontier.iter().copied().collect(),
                        hops,
                    };
                    let want = mem.project_graph(&query, at).await.unwrap();
                    let got = store.project_graph(&query, at).await.unwrap();
                    assert_eq!(got, want, "{query:?} at {at}");
                    seen.extend(want.tasks.iter().map(|t| t.display));
                }
            }
        }
    }
    // Every display status was there to be judged.
    assert_eq!(seen, D::ALL.into(), "{seen:?}");
    let typo = ProjectGraphQuery {
        project: key("typo"),
        frontier: D::FRONTIER.into(),
        hops: 2,
    };
    assert_eq!(
        store
            .project_graph(&typo, now)
            .await
            .unwrap_err()
            .to_string(),
        mem.project_graph(&typo, now).await.unwrap_err().to_string()
    );
}

/// The scenario's second half: a deferred parent with a child and a grandchild, a blocker
/// that closes, a block that is lifted, a lease that runs out unreaped, a release with a note,
/// a close forced and reopened, a deferral set and cleared (its event's `null`), notes on
/// several tasks, and a live claim taken last.
#[expect(
    clippy::too_many_lines,
    reason = "one write after another, each a state the reads must agree on"
)]
async fn more(mem: &mut Mem) {
    mem.create("pj", "deferred parent", |t| {
        t.priority = Priority::try_from(3).unwrap();
    })
    .await; // 12
    mem.create("pj", "child of the deferred", |t| {
        t.parent = Some(tid("pj-12"));
        t.labels = ["b"].map(str::to_owned).into();
    })
    .await; // 13
    mem.create("pj", "grandchild", |t| t.parent = Some(tid("pj-13")))
        .await; // 14
    mem.create("pj", "a blocker that closes", |_| {}).await; // 15
    mem.create("pj", "freed by its blocker", |t| {
        t.priority = Priority::try_from(1).unwrap();
    })
    .await; // 16
    mem.create("pj", "blocked, then unblocked", |_| {}).await; // 17
    mem.create("pj", "a lease that runs out", |t| {
        t.priority = Priority::URGENT;
    })
    .await; // 18
    mem.create("pj", "released with a note", |_| {}).await; // 19
    mem.create("pj", "forced closed and reopened", |_| {}).await; // 20
    mem.create("pj", "deferred and cleared", |_| {}).await; // 21
    mem.create("pj", "claimed last", |_| {}).await; // 22
    mem.create("other", "a second elsewhere", |t| {
        t.labels = ["a"].map(str::to_owned).into();
    })
    .await; // other-2
    mem.link(LinkKind::Blocks, "pj-13", "other-2").await;
    mem.link(LinkKind::Blocks, "pj-15", "pj-16").await;

    let ctx = mem.ctx("mac:orch");
    let until = mem.clock.now() + SignedDuration::from_hours(1);
    let _ = fresh(
        mem.store
            .defer(&ctx, &tid("pj-12"), Some(until), &rsp)
            .await
            .unwrap(),
    );
    let ctx = mem.ctx("mac:orch");
    let _ = fresh(
        mem.store
            .close(
                &ctx,
                CloseRequest {
                    task: tid("pj-15"),
                    credential: Credential::NoToken,
                    outcome: Outcome::Superseded,
                    duplicate_of: None,
                    report: None,
                },
                &rsp,
            )
            .await
            .unwrap(),
    );
    let ctx = mem.ctx("mac:orch");
    let _ = fresh(
        mem.store
            .block(
                &ctx,
                BlockRequest {
                    task: tid("pj-17"),
                    credential: Credential::NoToken,
                    on: BlockedOn::External,
                    reason: "waiting on CI".to_owned(),
                },
                &rsp,
            )
            .await
            .unwrap(),
    );
    let ctx = mem.ctx("mac:orch");
    let _ = fresh(mem.store.unblock(&ctx, &tid("pj-17"), &rsp).await.unwrap());
    let stuck = mem.create("other", "waits for a part", |_| {}).await.id;
    let ctx = mem.ctx("mac:orch");
    let request = BlockRequest {
        task: stuck,
        credential: Credential::NoToken,
        on: BlockedOn::External,
        reason: "a part".to_owned(),
    };
    let _ = fresh(mem.store.block(&ctx, request, &rsp).await.unwrap());
    let _ = mem.claim("mac:w3", "pj-18").await;
    let w4 = mem.claim("debian:w4", "pj-19").await;
    let ctx = mem.ctx("debian:w4");
    let _ = fresh(
        mem.store
            .release(
                &ctx,
                &tid("pj-19"),
                &w4,
                Some(NewNote {
                    kind: NoteKind::Progress,
                    body: "halfway; handing it back".to_owned(),
                }),
                &rsp,
            )
            .await
            .unwrap(),
    );
    let _ = mem.claim("mac:w5", "pj-20").await;
    let ctx = mem.ctx("mac:orch");
    let _ = fresh(
        mem.store
            .close(
                &ctx,
                CloseRequest {
                    task: tid("pj-20"),
                    credential: Credential::Force,
                    outcome: Outcome::Done,
                    duplicate_of: None,
                    report: Some("merged by hand".to_owned()),
                },
                &rsp,
            )
            .await
            .unwrap(),
    );
    let ctx = mem.ctx("mac:orch");
    let _ = fresh(
        mem.store
            .reopen(
                &ctx,
                &tid("pj-20"),
                "the merge was reverted".to_owned(),
                &rsp,
            )
            .await
            .unwrap(),
    );
    let ctx = mem.ctx("mac:orch");
    let until = mem.clock.now() + SignedDuration::from_hours(5);
    let _ = fresh(
        mem.store
            .defer(&ctx, &tid("pj-21"), Some(until), &rsp)
            .await
            .unwrap(),
    );
    let ctx = mem.ctx("mac:orch");
    let _ = fresh(
        mem.store
            .defer(&ctx, &tid("pj-21"), None, &rsp)
            .await
            .unwrap(),
    );
    for (who, task, kind, body) in [
        ("mac:orch", "pj-2", NoteKind::Question, "which crate?"),
        ("mac:w1", "pj-2", NoteKind::Finding, "this one"),
        ("debian:w2", "pj-16", NoteKind::Progress, "unblocked now"),
        ("mac:orch", "other-1", NoteKind::Report, "elsewhere, noted"),
    ] {
        let ctx = mem.ctx(who);
        let _ = fresh(
            mem.store
                .add_note(&ctx, &tid(task), kind, body.to_owned(), &rsp)
                .await
                .unwrap(),
        );
    }
    // pj-18's 15-minute lease runs out unreaped, so a claim could take it over; pj-6's too.
    mem.clock.advance(SignedDuration::from_mins(20)).unwrap();
    let _ = mem.claim("mac:w6", "pj-22").await;
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario, then every read asked of both stores"
)]
fn every_read_answers_as_memstore_does_for_the_same_data() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        let t0: Timestamp = "2026-11-24T00:00:00Z".parse().unwrap();
        let clock = MemClock::new(t0);
        let mut mem = Mem {
            store: MemStore::new(clock.clone()),
            clock,
            n: 0,
        };
        for (k, name) in [("pj", "Project"), ("other", "Other"), ("empty", "Empty")] {
            let ctx = mem.ctx("mac:setup");
            let _ = fresh(
                mem.store
                    .create_project(&ctx, key(k), ProjectName::new(name).unwrap(), &rsp)
                    .await
                    .unwrap(),
            );
            project(&server, k).await;
        }

        // The scenario.
        mem.create("pj", "an epic", |t| t.kind = TaskKind::Epic)
            .await; // pj-1
        mem.create("pj", "plain", |t| {
            t.labels = ["a"].map(str::to_owned).into();
        })
        .await; // 2
        mem.create("pj", "urgent child", |t| {
            t.priority = Priority::URGENT;
            t.parent = Some(tid("pj-1"));
            t.labels = ["a", "b"].map(str::to_owned).into();
        })
        .await; // 3
        mem.create("pj", "blocks the next", |_| {}).await; // 4
        mem.create("pj", "is blocked", |_| {}).await; // 5
        mem.create("pj", "to claim", |t| {
            t.priority = Priority::try_from(1).unwrap();
        })
        .await; // 6
        mem.create("pj", "to close", |_| {}).await; // 7
        mem.create("pj", "to block", |_| {}).await; // 8
        mem.create("pj", "to defer", |_| {}).await; // 9
        mem.create("pj", "to reopen", |_| {}).await; // 10
        mem.create("pj", "dup", |_| {}).await; // 11
        mem.create("other", "elsewhere", |_| {}).await; // other-1
        mem.link(LinkKind::Blocks, "pj-4", "pj-5").await;
        mem.link(LinkKind::RelatesTo, "pj-2", "pj-3").await;
        mem.link(LinkKind::Duplicates, "pj-11", "pj-2").await;
        mem.link(LinkKind::Blocks, "pj-2", "pj-9").await;
        mem.link(LinkKind::RelatesTo, "pj-10", "other-1").await;

        let token = mem.claim("mac:w1", "pj-6").await;
        let ctx = mem.ctx("mac:w1");
        let _ = fresh(
            mem.store
                .add_note(
                    &ctx,
                    &tid("pj-6"),
                    NoteKind::Finding,
                    "found it".to_owned(),
                    &rsp,
                )
                .await
                .unwrap(),
        );
        let ctx = mem.ctx("mac:w1");
        let _ = fresh(
            mem.store
                .add_note(
                    &ctx,
                    &tid("pj-6"),
                    NoteKind::Question,
                    "is it \"quoted\"?\nand a line".to_owned(),
                    &rsp,
                )
                .await
                .unwrap(),
        );
        let w2 = mem.claim("debian:w2", "pj-7").await;
        let ctx = mem.ctx("debian:w2");
        let _ = fresh(
            mem.store
                .close(
                    &ctx,
                    CloseRequest {
                        task: tid("pj-7"),
                        credential: Credential::Token(w2),
                        outcome: Outcome::Done,
                        duplicate_of: None,
                        report: Some("all done".to_owned()),
                    },
                    &rsp,
                )
                .await
                .unwrap(),
        );
        let ctx = mem.ctx("mac:orch");
        let _ = fresh(
            mem.store
                .block(
                    &ctx,
                    BlockRequest {
                        task: tid("pj-8"),
                        credential: Credential::NoToken,
                        on: BlockedOn::Person,
                        reason: "needs a decision".to_owned(),
                    },
                    &rsp,
                )
                .await
                .unwrap(),
        );
        let defer_to = mem.clock.now() + SignedDuration::from_hours(2);
        let ctx = mem.ctx("mac:orch");
        let _ = fresh(
            mem.store
                .defer(&ctx, &tid("pj-9"), Some(defer_to), &rsp)
                .await
                .unwrap(),
        );
        let ctx = mem.ctx("mac:orch");
        let _ = fresh(
            mem.store
                .close(
                    &ctx,
                    CloseRequest {
                        task: tid("pj-10"),
                        credential: Credential::NoToken,
                        outcome: Outcome::Wontfix,
                        duplicate_of: None,
                        report: None,
                    },
                    &rsp,
                )
                .await
                .unwrap(),
        );
        let ctx = mem.ctx("mac:orch");
        let _ = fresh(
            mem.store
                .reopen(&ctx, &tid("pj-10"), "it came back".to_owned(), &rsp)
                .await
                .unwrap(),
        );
        let _ = token;
        more(&mut mem).await;

        // Mirror MemStore's state into SurrealDB, tasks in creation order.
        let all = mem.store.tasks(&TaskFilter::default()).await.unwrap();
        let mut by_age: Vec<&Task> = all.iter().collect();
        by_age.sort_by_key(|t| (t.created_at, t.id.clone()));
        for t in &by_age {
            let _ = put(&server, t).await;
        }
        for t in &all {
            for l in mem.store.links(&t.id, NonZeroU32::MIN).await.unwrap() {
                // Each edge is seen from both ends: write it once, from its `from` end.
                if l.from() == &t.id {
                    seed::relate(
                        &server,
                        l.kind(),
                        &l.from().to_string(),
                        &l.to().to_string(),
                    )
                    .await;
                }
            }
            // Each note's place is its `note_added` event's: the notes and those events are
            // both in commit order, so they pair off one for one.
            let events = mem.store.events(&t.id).await.unwrap();
            let places = events
                .iter()
                .filter(|e| e.verb == muster_core::EventVerb::NoteAdded)
                .map(|e| e.task.as_ref().unwrap().position);
            let notes = mem.store.notes(&t.id).await.unwrap();
            assert_eq!(places.clone().count(), notes.len(), "{}", t.id);
            for (n, at) in notes.iter().zip(places) {
                seed::note(&server, n, at).await;
            }
            for e in events {
                let machine = mem.store.event_machine(&e.id).unwrap();
                seed::event(&server, &e, machine.as_str()).await;
            }
        }
        let now = mem.clock.now();

        project_graphs_match(&store, &mem.store, now).await;

        // task, one by one, and the ones that aren't there.
        for t in &all {
            assert_eq!(
                timeless(&store.task(&t.id).await.unwrap()),
                timeless(t),
                "{}",
                t.id
            );
            for depth in [1, 2, 3, u32::MAX] {
                let d = NonZeroU32::new(depth).unwrap();
                assert_eq!(
                    store.graph(&t.id, d).await.unwrap(),
                    mem.store.graph(&t.id, d).await.unwrap(),
                    "{} graph, depth {depth}",
                    t.id
                );
            }
            assert_eq!(
                store.links(&t.id, NonZeroU32::MIN).await.unwrap(),
                mem.store.links(&t.id, NonZeroU32::MIN).await.unwrap(),
                "{} links",
                t.id
            );
            for depth in [2, 3, 100] {
                let d = NonZeroU32::new(depth).unwrap();
                assert_eq!(
                    store.links(&t.id, d).await.unwrap(),
                    mem.store.links(&t.id, d).await.unwrap(),
                    "{} links, depth {depth}",
                    t.id
                );
            }
            assert_eq!(
                store.notes(&t.id).await.unwrap(),
                mem.store.notes(&t.id).await.unwrap(),
                "{} notes",
                t.id
            );
            assert_eq!(
                store.events(&t.id).await.unwrap(),
                mem.store.events(&t.id).await.unwrap(),
                "{} events",
                t.id
            );
            let (mut got, mut want) = (
                store.show(&t.id, &ShowRequest::WHOLE).await.unwrap(),
                mem.store.show(&t.id, &ShowRequest::WHOLE).await.unwrap(),
            );
            got.task = timeless(&got.task);
            want.task = timeless(&want.task);
            assert_eq!(got, want, "{} show", t.id);
        }
        for missing in ["pj-99", "nope-1"] {
            let id = tid(missing);
            assert_eq!(
                store.task(&id).await.unwrap_err().to_string(),
                mem.store.task(&id).await.unwrap_err().to_string()
            );
            assert_eq!(
                store.notes(&id).await.unwrap_err().to_string(),
                mem.store.notes(&id).await.unwrap_err().to_string()
            );
            assert_eq!(
                store.events(&id).await.unwrap_err().to_string(),
                mem.store.events(&id).await.unwrap_err().to_string()
            );
            assert_eq!(
                store
                    .show(&id, &ShowRequest::WHOLE)
                    .await
                    .unwrap_err()
                    .to_string(),
                mem.store
                    .show(&id, &ShowRequest::WHOLE)
                    .await
                    .unwrap_err()
                    .to_string()
            );
            assert_eq!(
                store
                    .links(&id, NonZeroU32::MIN)
                    .await
                    .unwrap_err()
                    .to_string(),
                mem.store
                    .links(&id, NonZeroU32::MIN)
                    .await
                    .unwrap_err()
                    .to_string()
            );
        }

        // tasks, with each filter, and a project that doesn't exist.
        let filters = [
            TaskFilter::default(),
            TaskFilter {
                project: Some(key("pj")),
                ..TaskFilter::default()
            },
            TaskFilter {
                project: Some(key("empty")),
                ..TaskFilter::default()
            },
            TaskFilter {
                statuses: BTreeSet::from([
                    muster_core::Status::Closed,
                    muster_core::Status::Blocked,
                ]),
                ..TaskFilter::default()
            },
            TaskFilter {
                labels: ["a"].map(str::to_owned).into(),
                ..TaskFilter::default()
            },
            TaskFilter {
                labels: ["a", "b"].map(str::to_owned).into(),
                ..TaskFilter::default()
            },
            TaskFilter {
                claimed_by: Some("mac:w1".parse().unwrap()),
                ..TaskFilter::default()
            },
            // An expired claim the reaper hasn't ended is still the holder's.
            TaskFilter {
                claimed_by: Some("mac:w3".parse().unwrap()),
                ..TaskFilter::default()
            },
            TaskFilter {
                claimed_by: Some("debian:w4".parse().unwrap()),
                ..TaskFilter::default()
            },
            TaskFilter {
                project: Some(key("pj")),
                statuses: BTreeSet::from([
                    muster_core::Status::Open,
                    muster_core::Status::InProgress,
                ]),
                labels: ["b"].map(str::to_owned).into(),
                ..TaskFilter::default()
            },
        ];
        for f in &filters {
            assert_eq!(
                timeless_all(&store.tasks(f).await.unwrap()),
                timeless_all(&mem.store.tasks(f).await.unwrap()),
                "{f:?}"
            );
        }
        let typo = TaskFilter {
            project: Some(key("typo")),
            ..TaskFilter::default()
        };
        assert_eq!(
            store.tasks(&typo).await.unwrap_err().to_string(),
            mem.store.tasks(&typo).await.unwrap_err().to_string()
        );

        // ready, for each project and label set, at the scenario's end and as each deferral
        // ends (pj-12's within the hour, pj-9's after two), at several limits.
        for at in [
            now,
            now + SignedDuration::from_mins(50),
            now + SignedDuration::from_mins(90),
            now + SignedDuration::from_hours(3),
        ] {
            for project in [
                None,
                Some(key("pj")),
                Some(key("other")),
                Some(key("empty")),
            ] {
                for labels in [&[][..], &["a"][..], &["a", "b"][..]] {
                    for max in [1, 2, 100] {
                        let q = ReadyQuery {
                            project: project.clone(),
                            labels: labels.iter().map(|s| (*s).to_owned()).collect(),
                            limit: NonZeroU32::new(max).unwrap(),
                        };
                        assert_eq!(
                            timeless_all(&store.ready(&q, at).await.unwrap()),
                            timeless_all(&mem.store.ready(&q, at).await.unwrap()),
                            "{q:?} at {at}"
                        );
                    }
                }
            }
        }
        let q = ReadyQuery {
            project: Some(key("typo")),
            labels: BTreeSet::new(),
            limit: NonZeroU32::MIN,
        };
        assert_eq!(
            store.ready(&q, now).await.unwrap_err().to_string(),
            mem.store.ready(&q, now).await.unwrap_err().to_string()
        );
        // Something was ready, and something wasn't, so the comparison had a say.
        let ready = mem
            .store
            .ready(
                &ReadyQuery {
                    project: None,
                    labels: BTreeSet::new(),
                    limit: NonZeroU32::new(100).unwrap(),
                },
                now,
            )
            .await
            .unwrap();
        assert!((3..all.len()).contains(&ready.len()), "{}", ready.len());
    });
}

/// What a lookup of similar tasks reads (docs/duplicate-tasks.md): each task without its large
/// fields, the edges a hop of `duplicates` follows, and the task a closed duplicate leads to, the
/// same from both stores, whatever shape the edges make.
#[test]
fn the_reads_of_similar_tasks_answer_as_memstore_does_and_end_on_a_loop() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        let clock = MemClock::new("2026-11-24T00:00:00Z".parse().unwrap());
        let mut mem = Mem {
            store: MemStore::new(clock.clone()),
            clock,
            n: 0,
        };
        let ctx = mem.ctx("mac:setup");
        let name = ProjectName::new("Project").unwrap();
        let _ = fresh(
            mem.store
                .create_project(&ctx, key("pj"), name, &rsp)
                .await
                .unwrap(),
        );
        project(&server, "pj").await;
        for n in 1..=10 {
            mem.create("pj", &format!("task {n}"), |t| {
                if n == 9 {
                    t.labels = ["audit", "ci"].map(str::to_owned).into();
                }
            })
            .await;
        }
        // 1 -> 2 -> 3 -> 1 is a loop with no way out; 4 -> 5 -> 6 -> 4 leads out from 6 to 10 and
        // to 9; 7 -> 8, which is open, and 7 -> 1.
        for (from, to) in [
            (1, 2),
            (2, 3),
            (3, 1),
            (4, 5),
            (5, 6),
            (6, 4),
            (6, 10),
            (6, 9),
            (7, 8),
            (7, 1),
        ] {
            mem.link(
                LinkKind::Duplicates,
                &format!("pj-{from}"),
                &format!("pj-{to}"),
            )
            .await;
        }
        for (n, outcome) in (1..=7)
            .map(|n| (n, Outcome::Duplicate))
            .chain([(10, Outcome::Wontfix)])
        {
            let ctx = mem.ctx("mac:orch");
            let request = CloseRequest {
                task: tid(&format!("pj-{n}")),
                credential: Credential::NoToken,
                outcome,
                duplicate_of: None,
                report: None,
            };
            let _ = fresh(mem.store.close(&ctx, request, &rsp).await.unwrap());
        }
        // An audit by its `serves` alone, with no label, that a duplicate leads to.
        mem.import_served("zz", "pj-8").await;
        project(&server, "zz").await;
        mem.link(LinkKind::Duplicates, "pj-6", "zz-1").await;
        let all = mem.store.tasks(&TaskFilter::default()).await.unwrap();
        for t in &all {
            let mut parts = t.clone().into_parts();
            let serves = parts.serves.take();
            let _ = put(&server, &Task::new(parts).unwrap()).await;
            if let Some(s) = serves {
                let (task, of) = (seed::rid(&t.id), seed::rid(&s.task));
                let set = format!(
                    "UPDATE {task} SET serves = {{ task: {of}, step: '{}', round: {} }};",
                    s.step, s.round
                );
                server.sql(&set).await.unwrap();
            }
        }
        for t in &all {
            for l in mem.store.links(&t.id, NonZeroU32::MIN).await.unwrap() {
                if l.from() == &t.id {
                    let (from, to) = (l.from().to_string(), l.to().to_string());
                    seed::relate(&server, l.kind(), &from, &to).await;
                }
            }
        }

        // A task that doesn't exist is left out, and the answer is in id order.
        let mut ids: Vec<TaskId> = all.iter().rev().map(|t| t.id.clone()).collect();
        ids.push(tid("pj-99"));
        ids.push(tid("nope-1"));
        let heads = store.task_heads(&ids).await.unwrap();
        // Temporary: both reads in one answer.
        let serving = |heads: Vec<TaskHead>| -> Vec<String> {
            let audits = heads.into_iter().filter(TaskHead::is_audit);
            audits.map(|h| h.id.to_string()).collect()
        };
        let targets = store.duplicate_targets(&ids).await.unwrap();
        let both = [
            serving(heads.clone()),
            serving(targets.into_iter().map(|(_, to)| to).collect()),
        ];
        assert_eq!(both, [["pj-9", "zz-1"], ["pj-9", "zz-1"]]);
        assert_eq!(heads, all.iter().map(TaskHead::of).collect::<Vec<_>>());
        assert_eq!(heads, mem.store.task_heads(&ids).await.unwrap());
        let audits = |heads: &[TaskHead]| -> Vec<String> {
            let audits = heads.iter().filter(|h| h.is_audit());
            audits.map(|h| h.id.to_string()).collect()
        };
        assert_eq!(audits(&heads), ["pj-9", "zz-1"]);
        assert_eq!(heads.iter().filter(|h| h.is_closed_duplicate()).count(), 7);

        let ids: Vec<TaskId> = all.iter().map(|t| t.id.clone()).collect();
        let targets = store.duplicate_targets(&ids).await.unwrap();
        assert_eq!(targets.len(), 11);
        let to: Vec<TaskHead> = targets.iter().map(|(_, to)| to.clone()).collect();
        assert_eq!(audits(&to), ["pj-9", "zz-1"]);
        assert_eq!(targets, mem.store.duplicate_targets(&ids).await.unwrap());
        assert_eq!(store.duplicate_targets(&[]).await.unwrap(), []);

        let duplicates = &ids[..7];
        let found = survivors(&store, duplicates).await.unwrap();
        assert_eq!(found, survivors(&mem.store, duplicates).await.unwrap());
        let named: Vec<(String, String)> = found
            .iter()
            .map(|(from, to)| (from.to_string(), to.id.to_string()))
            .collect();
        let want = [
            ("pj-4", "pj-9"),
            ("pj-5", "pj-9"),
            ("pj-6", "pj-9"),
            ("pj-7", "pj-8"),
        ];
        assert_eq!(named, want.map(|(a, b)| (a.to_owned(), b.to_owned())));
    });
}
