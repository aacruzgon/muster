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
    Priority, ProjectKey, ProjectName, Task, TaskId, TaskKind, Title,
};
use muster_store::{
    BlockRequest, ClaimRequest, ClaimTarget, CloseRequest, NewTask, ReadyQuery, RequestHash, Store,
    StoredResponse, TaskFilter, WriteContext, Written,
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
            for n in mem.store.notes(&t.id).await.unwrap() {
                seed::note(&server, &n).await;
            }
            for e in mem.store.events(&t.id).await.unwrap() {
                let machine = mem.store.event_machine(&e.id).unwrap();
                seed::event(&server, &e, machine.as_str()).await;
            }
        }
        let now = mem.clock.now();

        // task, one by one, and the ones that aren't there.
        for t in &all {
            assert_eq!(
                timeless(&store.task(&t.id).await.unwrap()),
                timeless(t),
                "{}",
                t.id
            );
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

        // ready, for each project and label set, at the scenario's end and two hours on
        // (when the deferral has ended), at several limits.
        for at in [now, now + SignedDuration::from_hours(3)] {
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
