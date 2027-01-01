//! `MemStore`'s behaviour, method by method (docs/lifecycle.md, docs/concurrency.md,
//! docs/data-model.md and the `Store` trait's documentation), and the property test that
//! random operations keep its invariants.

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Actor, AgentId, AgentKind, BlockedOn, ClaimEpoch, ClaimMode, ClaimToken, Credential, EventVerb,
    HealthChange, HealthLevel, Lease, LeaseLost, Link, LinkKind, NewNotice, NotReady, NoteKind,
    NoticeKind, NoticeNumber, NoticeShape, Outcome, Priority, Project, ProjectKey, ProjectName,
    PushTarget, RenewMode, Repeat, RepoMatch, RuleViolation, SearchField, SearchText,
    SearchTextError, Status, Subscription, SystemActor, Task, TaskId, TaskKind, Title,
    Versionstamp,
};
use muster_store::{
    AgentReport, BlockRequest, ClaimGranted, ClaimRequest, ClaimTarget, CloseRequest, EditGuard,
    InboxQuery, Missing, NewNote, NewTask, PushBacklog, PushSettled, ReadyQuery, RequestHash,
    Store, StoreError, StoreResult, StoredResponse, TaskFilter, TaskPatch, UNREAD_COUNTED,
    WriteContext, Written,
};
use muster_testkit::mem::{MemClock, MemStore};
use serde_json::json;

fn t0() -> Timestamp {
    "2026-11-24T00:00:00Z".parse().unwrap()
}

fn agent(s: &str) -> AgentId {
    s.parse().unwrap()
}

fn id(s: &str) -> TaskId {
    s.parse().unwrap()
}

fn key(s: &str) -> ProjectKey {
    s.parse().unwrap()
}

fn secs(n: i64) -> SignedDuration {
    SignedDuration::from_secs(n)
}

fn lease(n: i64) -> Lease {
    Lease::new(secs(n)).unwrap()
}

fn name(s: &str) -> ProjectName {
    s.parse().unwrap()
}

fn one() -> NonZeroU32 {
    NonZeroU32::MIN
}

fn many() -> NonZeroU32 {
    NonZeroU32::new(1000).unwrap()
}

/// A response that shows what the write returned, so a replay can be compared with it.
fn rsp<T: Debug>(t: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "text/plain".into(),
        body: format!("{t:?}").into_bytes(),
    }
}

fn fresh<T>(w: Written<T>) -> T {
    match w {
        Written::Fresh(v) => v,
        Written::Replayed(r) => panic!("replayed, not fresh: {r:?}"),
    }
}

fn new_task(title: &str) -> NewTask {
    NewTask {
        project: key("pj"),
        title: Title::new(title).unwrap(),
        body: String::new(),
        kind: TaskKind::Task,
        priority: Priority::DEFAULT,
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        blocks: Vec::new(),
        parent: None,
    }
}

fn labels(l: &[&str]) -> BTreeSet<String> {
    l.iter().map(|s| (*s).to_owned()).collect()
}

fn query() -> ReadyQuery {
    ReadyQuery {
        project: None,
        labels: BTreeSet::new(),
        limit: many(),
    }
}

/// A store, its clock and a project `pj`, with one helper per write that gives each call
/// its own idempotency key.
struct Fx {
    clock: MemClock,
    store: MemStore,
    n: AtomicU64,
}

impl Fx {
    async fn new() -> Self {
        let clock = MemClock::new(t0());
        let fx = Self {
            store: MemStore::new(clock.clone()),
            clock,
            n: AtomicU64::new(0),
        };
        let ctx = fx.ctx("mac:setup");
        let w = fx
            .store
            .create_project(&ctx, key("pj"), name("Project"), &rsp)
            .await
            .unwrap();
        let _ = fresh(w);
        fx
    }

    fn now(&self) -> Timestamp {
        self.clock.now()
    }

    fn advance(&self, n: i64) -> Timestamp {
        self.clock.advance(secs(n)).unwrap()
    }

    fn ctx_with(&self, who: &str, idempotency: &str, request: &str) -> WriteContext {
        let mut hash = [0_u8; 32];
        for (slot, b) in hash.iter_mut().zip(request.bytes()) {
            *slot = b;
        }
        WriteContext {
            agent: agent(who),
            idempotency: idempotency.parse().unwrap(),
            request_hash: RequestHash(hash),
            now: self.now(),
        }
    }

    fn ctx(&self, who: &str) -> WriteContext {
        let n = self.n.fetch_add(1, Ordering::Relaxed);
        self.ctx_with(who, &format!("auto-{n}"), &format!("request-{n}"))
    }

    async fn create(&self, who: &str, task: NewTask) -> StoreResult<Task> {
        let w = self.store.create_task(&self.ctx(who), task, &rsp).await?;
        Ok(fresh(w))
    }

    /// Creates tasks `pj-1`, `pj-2`, ... with these titles.
    async fn tasks(&self, titles: &[&str]) {
        for t in titles {
            self.create("mac:setup", new_task(t)).await.unwrap();
        }
    }

    async fn claim(&self, who: &str, task: &str, n: i64) -> StoreResult<ClaimGranted> {
        let request = ClaimRequest {
            target: ClaimTarget::Task(id(task)),
            lease: lease(n),
        };
        Ok(fresh(
            self.store.claim(&self.ctx(who), request, &rsp).await?,
        ))
    }

    async fn claim_next(&self, who: &str, q: ReadyQuery) -> StoreResult<ClaimGranted> {
        let request = ClaimRequest {
            target: ClaimTarget::NextReady(q),
            lease: lease(900),
        };
        Ok(fresh(
            self.store.claim(&self.ctx(who), request, &rsp).await?,
        ))
    }

    async fn renew(
        &self,
        who: &str,
        task: &str,
        token: &ClaimToken,
        n: i64,
    ) -> StoreResult<muster_store::Renewed> {
        let w = self
            .store
            .renew(&self.ctx(who), &id(task), token, lease(n), &rsp)
            .await?;
        Ok(fresh(w))
    }

    async fn release(
        &self,
        who: &str,
        task: &str,
        token: &ClaimToken,
        note: Option<&str>,
    ) -> StoreResult<Task> {
        let w = self
            .store
            .release(
                &self.ctx(who),
                &id(task),
                token,
                note.map(|body| NewNote {
                    kind: NoteKind::Progress,
                    body: body.to_owned(),
                }),
                &rsp,
            )
            .await?;
        Ok(fresh(w))
    }

    async fn close(
        &self,
        who: &str,
        task: &str,
        credential: Credential,
        outcome: Outcome,
        report: Option<&str>,
    ) -> StoreResult<Task> {
        let request = CloseRequest {
            task: id(task),
            credential,
            outcome,
            duplicate_of: None,
            report: report.map(str::to_owned),
        };
        Ok(fresh(
            self.store.close(&self.ctx(who), request, &rsp).await?,
        ))
    }

    async fn block(&self, who: &str, task: &str, credential: Credential) -> StoreResult<Task> {
        let request = BlockRequest {
            task: id(task),
            credential,
            on: BlockedOn::Person,
            reason: "needs a decision".into(),
        };
        Ok(fresh(
            self.store.block(&self.ctx(who), request, &rsp).await?,
        ))
    }

    async fn unblock(&self, who: &str, task: &str) -> StoreResult<Task> {
        Ok(fresh(
            self.store.unblock(&self.ctx(who), &id(task), &rsp).await?,
        ))
    }

    async fn reopen(&self, who: &str, task: &str) -> StoreResult<Task> {
        let w = self
            .store
            .reopen(&self.ctx(who), &id(task), "it came back".into(), &rsp)
            .await?;
        Ok(fresh(w))
    }

    async fn link(&self, who: &str, kind: LinkKind, from: &str, to: &str) -> StoreResult<Link> {
        let link = Link::new(kind, id(from), id(to)).unwrap();
        Ok(fresh(self.store.link(&self.ctx(who), link, &rsp).await?))
    }

    async fn unlink(&self, who: &str, kind: LinkKind, from: &str, to: &str) -> StoreResult<()> {
        let link = Link::new(kind, id(from), id(to)).unwrap();
        fresh(self.store.unlink(&self.ctx(who), link, &rsp).await?);
        Ok(())
    }

    async fn get(&self, task: &str) -> Task {
        self.store.task(&id(task)).await.unwrap()
    }

    async fn verbs(&self, task: &str) -> Vec<EventVerb> {
        self.store
            .events(&id(task))
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.verb)
            .collect()
    }
}

fn token(t: &ClaimGranted) -> Credential {
    Credential::Token(t.token.clone())
}

// ---------------------------------------------------------------------------------
// Creating, numbering and editing
// ---------------------------------------------------------------------------------

#[tokio::test]
async fn tasks_are_numbered_per_project_from_one_and_start_at_revision_one() {
    let fx = Fx::new().await;
    let ctx = fx.ctx("mac:a");
    let _ = fresh(
        fx.store
            .create_project(&ctx, key("other"), name("Other"), &rsp)
            .await
            .unwrap(),
    );
    let a = fx.create("mac:a", new_task("first")).await.unwrap();
    let b = fx.create("mac:a", new_task("second")).await.unwrap();
    let mut elsewhere = new_task("elsewhere");
    elsewhere.project = key("other");
    let c = fx.create("mac:a", elsewhere).await.unwrap();
    assert_eq!(
        [a.id.to_string(), b.id.to_string(), c.id.to_string()],
        ["pj-1", "pj-2", "other-1"]
    );
    assert_eq!(a.rev.get(), 1);
    assert_eq!(a.status(), Status::Open);
    assert_eq!(a.claim_epoch(), ClaimEpoch::NEVER);
    assert_eq!(a.created_at, t0());
    assert_eq!(a.created_by, Some(agent("mac:a")));
    let project = fx.store.project(&key("pj")).await.unwrap();
    assert_eq!(project.next_number.get(), 3);
    let events = fx.store.events(&a.id).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].verb, EventVerb::Created);
    assert_eq!(events[0].actor, Actor::Agent(agent("mac:a")));
}

#[tokio::test]
async fn a_task_in_a_missing_project_is_not_found_and_uses_no_number() {
    let fx = Fx::new().await;
    let mut lost = new_task("lost");
    lost.project = key("nope");
    let err = fx.create("mac:a", lost).await.unwrap_err();
    assert!(matches!(err, StoreError::NotFound(Missing::Project(p)) if p == key("nope")));
    // A create that fails after the number was read leaves the counter as it was.
    let mut bad = new_task("bad edge");
    bad.blocks = vec![id("pj-99")];
    let err = fx.create("mac:a", bad).await.unwrap_err();
    assert!(matches!(err, StoreError::NotFound(Missing::Task(t)) if t == id("pj-99")));
    assert_eq!(
        fx.store
            .project(&key("pj"))
            .await
            .unwrap()
            .next_number
            .get(),
        1
    );
    assert_eq!(
        fx.store.tasks(&TaskFilter::default()).await.unwrap().len(),
        0
    );
}

#[tokio::test]
async fn create_adds_its_blocks_and_parent_edges_by_the_rules_of_link() {
    let fx = Fx::new().await;
    fx.tasks(&["epic", "later"]).await;
    let mut sub = new_task("sub");
    sub.blocks = vec![id("pj-2")];
    sub.parent = Some(id("pj-1"));
    let sub = fx.create("mac:a", sub).await.unwrap();
    assert_eq!(sub.id, id("pj-3"));
    // The new task stays at revision 1; the tasks at the other ends moved to 2.
    assert_eq!(sub.rev.get(), 1);
    assert_eq!(fx.get("pj-1").await.rev.get(), 2);
    assert_eq!(fx.get("pj-2").await.rev.get(), 2);
    let edges = fx.store.links(&sub.id, one()).await.unwrap();
    let kinds: Vec<_> = edges
        .iter()
        .map(|l| (l.kind(), l.from().to_string()))
        .collect();
    assert_eq!(
        kinds,
        [
            (LinkKind::Blocks, "pj-3".to_owned()),
            (LinkKind::ParentOf, "pj-1".to_owned())
        ]
    );
    // The same id twice is the same edge twice.
    let mut twice = new_task("twice");
    twice.blocks = vec![id("pj-2"), id("pj-2")];
    let err = fx.create("mac:a", twice).await.unwrap_err();
    assert!(matches!(err, StoreError::LinkExists), "{err}");
}

#[tokio::test]
async fn edit_changes_fields_bumps_rev_and_records_what_changed() {
    let fx = Fx::new().await;
    let mut seed = new_task("old title");
    seed.labels = labels(&["x", "y"]);
    fx.create("mac:a", seed).await.unwrap();
    let patch = TaskPatch {
        title: Some(Title::new("new title").unwrap()),
        body: Some("the brief".into()),
        priority: Some(Priority::URGENT),
        add_labels: labels(&["z"]),
        remove_labels: labels(&["x"]),
        acceptance: Some(vec!["it works".into()]),
        files: Some(vec!["src/lib.rs".into()]),
    };
    let w = fx
        .store
        .edit_task(
            &fx.ctx("mac:a"),
            &id("pj-1"),
            patch,
            EditGuard::RespectClaim,
            &rsp,
        )
        .await
        .unwrap();
    let edited = fresh(w);
    assert_eq!(edited.title.as_str(), "new title");
    assert_eq!(edited.body, "the brief");
    assert_eq!(edited.priority, Priority::URGENT);
    assert_eq!(edited.labels, labels(&["y", "z"]));
    assert_eq!(edited.acceptance, ["it works"]);
    assert_eq!(edited.files, ["src/lib.rs"]);
    assert_eq!(edited.rev.get(), 2);
    let events = fx.store.events(&edited.id).await.unwrap();
    let e = &events[1];
    assert_eq!(e.verb, EventVerb::Edited);
    assert_eq!(e.before.as_ref().unwrap()["title"], "old title");
    assert_eq!(e.after.as_ref().unwrap()["title"], "new title");
    assert_eq!(e.task.as_ref().unwrap().position.task_rev.get(), 2);
}

#[tokio::test]
async fn edit_respects_another_agents_claim_unless_forced() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let _ = fx.claim("mac:holder", "pj-1", 900).await.unwrap();
    let patch = || TaskPatch {
        body: Some("changed".into()),
        ..TaskPatch::default()
    };
    let edit = |who: &'static str, guard| {
        let ctx = fx.ctx(who);
        let store = &fx.store;
        async move {
            store
                .edit_task(&ctx, &id("pj-1"), patch(), guard, &rsp)
                .await
        }
    };
    let err = edit("mac:other", EditGuard::RespectClaim)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, StoreError::AlreadyClaimed { holder } if *holder == agent("mac:holder"))
    );
    assert_eq!(fx.get("pj-1").await.body, "");
    // The holder edits its own task, and `--force` edits anyone's.
    let _ = fresh(edit("mac:holder", EditGuard::RespectClaim).await.unwrap());
    let forced = fresh(edit("mac:other", EditGuard::Force).await.unwrap());
    assert_eq!(forced.body, "changed");
    assert_eq!(forced.status(), Status::InProgress);
}

#[tokio::test]
async fn a_claim_whose_lease_ran_out_but_the_reaper_hasnt_ended_still_refuses_others_edits() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let _ = fx.claim("mac:holder", "pj-1", 60).await.unwrap();
    fx.advance(120);
    let lapsed = fx.get("pj-1").await;
    assert!(
        lapsed.claim().unwrap().is_expired(fx.now()),
        "the lease ran out"
    );
    let patch = TaskPatch {
        body: Some("changed".into()),
        ..TaskPatch::default()
    };
    let err = fx
        .store
        .edit_task(
            &fx.ctx("mac:other"),
            &id("pj-1"),
            patch.clone(),
            EditGuard::RespectClaim,
            &rsp,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err, StoreError::AlreadyClaimed { holder } if *holder == agent("mac:holder")),
        "{err}"
    );
    assert_eq!(
        fx.get("pj-1").await,
        lapsed,
        "a refused edit writes nothing"
    );
    // Once the reaper ends the claim, nobody holds the task, and the edit goes through.
    fx.store.expire_leases(fx.now()).await.unwrap();
    let w = fx
        .store
        .edit_task(
            &fx.ctx("mac:other"),
            &id("pj-1"),
            patch,
            EditGuard::RespectClaim,
            &rsp,
        )
        .await
        .unwrap();
    assert_eq!(fresh(w).body, "changed");
}

// ---------------------------------------------------------------------------------
// Idempotency
// ---------------------------------------------------------------------------------

#[tokio::test]
async fn a_repeated_key_with_the_same_request_returns_the_first_response_and_writes_nothing() {
    let fx = Fx::new().await;
    let ctx = fx.ctx_with("mac:a", "key-1", "POST /tasks {a}");
    let first = fx
        .store
        .create_task(&ctx, new_task("once"), &rsp)
        .await
        .unwrap();
    let first = fresh(first);
    let before = fx
        .store
        .changes_since(Versionstamp::ZERO, many())
        .await
        .unwrap();
    // The retry arrives later, with a body that would make a different task: the key and
    // the hash decide, not the body.
    fx.advance(5);
    let again = fx
        .store
        .create_task(
            &fx.ctx_with("mac:a", "key-1", "POST /tasks {a}"),
            new_task("twice"),
            &rsp,
        )
        .await
        .unwrap();
    let Written::Replayed(response) = again else {
        panic!("expected a replay");
    };
    assert_eq!(response, rsp(&first));
    assert_eq!(
        fx.store.tasks(&TaskFilter::default()).await.unwrap().len(),
        1
    );
    assert_eq!(
        fx.store
            .changes_since(Versionstamp::ZERO, many())
            .await
            .unwrap(),
        before
    );
    assert_eq!(
        fx.store
            .project(&key("pj"))
            .await
            .unwrap()
            .next_number
            .get(),
        2
    );
}

#[tokio::test]
async fn the_same_key_with_a_different_request_is_refused_and_writes_nothing() {
    let fx = Fx::new().await;
    let _ = fresh(
        fx.store
            .create_task(
                &fx.ctx_with("mac:a", "key-1", "request A"),
                new_task("a"),
                &rsp,
            )
            .await
            .unwrap(),
    );
    let err = fx
        .store
        .create_task(
            &fx.ctx_with("mac:a", "key-1", "request B"),
            new_task("b"),
            &rsp,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::KeyReused), "{err}");
    assert_eq!(
        fx.store.tasks(&TaskFilter::default()).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn two_agents_never_share_a_key() {
    let fx = Fx::new().await;
    for who in ["mac:a", "debian:a", "mac:b"] {
        let w = fx
            .store
            .create_task(
                &fx.ctx_with(who, "shared", "same request"),
                new_task("t"),
                &rsp,
            )
            .await
            .unwrap();
        assert!(matches!(w, Written::Fresh(_)), "{who}");
    }
    assert_eq!(
        fx.store.tasks(&TaskFilter::default()).await.unwrap().len(),
        3
    );
}

#[tokio::test]
async fn a_failed_write_stores_no_key_so_its_retry_runs_again() {
    let fx = Fx::new().await;
    let mut early = new_task("needs a blocker");
    early.blocks = vec![id("pj-2")];
    let ctx = || fx.ctx_with("mac:a", "key-1", "same request");
    let err = fx
        .store
        .create_task(&ctx(), early.clone(), &rsp)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::NotFound(_)), "{err}");
    assert_eq!(fx.store.request_count(), 1, "only the setup's project");
    fx.tasks(&["pj-2 now exists"]).await;
    early.blocks = vec![id("pj-1")];
    let made = fx.store.create_task(&ctx(), early, &rsp).await.unwrap();
    assert!(matches!(made, Written::Fresh(_)));
}

#[tokio::test]
async fn a_replayed_claim_returns_the_response_with_the_token_and_does_not_claim_again() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let request = || ClaimRequest {
        target: ClaimTarget::Task(id("pj-1")),
        lease: lease(900),
    };
    let ctx = fx.ctx_with("mac:a", "claim-1", "POST claim");
    let granted = fresh(
        fx.store
            .claim(&ctx, request(), &|g: &ClaimGranted| StoredResponse {
                status: 200,
                content_type: "text/plain".into(),
                body: g.token.expose().as_bytes().to_vec(),
            })
            .await
            .unwrap(),
    );
    fx.advance(30);
    let again = fx
        .store
        .claim(
            &fx.ctx_with("mac:a", "claim-1", "POST claim"),
            request(),
            &rsp,
        )
        .await
        .unwrap();
    let Written::Replayed(r) = again else {
        panic!("expected a replay")
    };
    assert_eq!(r.body, granted.token.expose().as_bytes());
    let task = fx.get("pj-1").await;
    assert_eq!(task.claim_epoch().get(), 1);
    assert_eq!(task.claim().unwrap().lease_until, t0() + secs(900));
}

#[tokio::test]
async fn purge_forgets_old_keys() {
    let fx = Fx::new().await;
    let make = |k: &'static str| {
        let ctx = fx.ctx_with("mac:a", k, "r");
        let store = &fx.store;
        async move { store.create_task(&ctx, new_task("t"), &rsp).await.unwrap() }
    };
    let _ = make("old").await;
    fx.advance(3600);
    let _ = make("new").await;
    // The setup's project key is as old as `old`.
    let purged = fx.store.purge_requests(t0() + secs(10)).await.unwrap();
    assert_eq!(purged, 2);
    assert_eq!(fx.store.request_count(), 1);
    // A purged key is a new key: the same request runs again.
    let w = make("old").await;
    assert!(matches!(w, Written::Fresh(_)));
}

// ---------------------------------------------------------------------------------
// Links
// ---------------------------------------------------------------------------------

#[tokio::test]
async fn link_bumps_both_ends_and_unlink_does_too() {
    let fx = Fx::new().await;
    fx.tasks(&["a", "b", "c"]).await;
    fx.link("mac:a", LinkKind::Blocks, "pj-1", "pj-2")
        .await
        .unwrap();
    assert_eq!(fx.get("pj-1").await.rev.get(), 2);
    assert_eq!(fx.get("pj-2").await.rev.get(), 2);
    assert_eq!(fx.get("pj-3").await.rev.get(), 1);
    // One `linked` event about each end, at that end's new revision, and the
    // untouched task has none.
    for end in ["pj-1", "pj-2"] {
        assert_eq!(fx.verbs(end).await, [EventVerb::Created, EventVerb::Linked]);
        let linked = &fx.store.events(&id(end)).await.unwrap()[1];
        assert_eq!(
            linked.after,
            Some(json!({"kind": "blocks", "from": "pj-1", "to": "pj-2"}))
        );
        assert_eq!(linked.task.as_ref().unwrap().position.task_rev.get(), 2);
    }
    assert_eq!(fx.verbs("pj-3").await, [EventVerb::Created]);
    fx.unlink("mac:a", LinkKind::Blocks, "pj-1", "pj-2")
        .await
        .unwrap();
    assert_eq!(fx.get("pj-1").await.rev.get(), 3);
    assert_eq!(fx.get("pj-2").await.rev.get(), 3);
    for end in ["pj-1", "pj-2"] {
        assert_eq!(
            fx.verbs(end).await,
            [EventVerb::Created, EventVerb::Linked, EventVerb::Unlinked]
        );
        let unlinked = &fx.store.events(&id(end)).await.unwrap()[2];
        assert_eq!(
            unlinked.before,
            Some(json!({"kind": "blocks", "from": "pj-1", "to": "pj-2"}))
        );
        assert_eq!(unlinked.after, None);
    }
    assert_eq!(fx.store.links(&id("pj-1"), many()).await.unwrap().len(), 0);
}

#[tokio::test]
async fn link_refuses_a_second_edge_a_second_parent_and_a_cycle() {
    let fx = Fx::new().await;
    fx.tasks(&["a", "b", "c", "d"]).await;
    fx.link("mac:a", LinkKind::Blocks, "pj-1", "pj-2")
        .await
        .unwrap();
    fx.link("mac:a", LinkKind::Blocks, "pj-2", "pj-3")
        .await
        .unwrap();
    let err = fx
        .link("mac:a", LinkKind::Blocks, "pj-1", "pj-2")
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::LinkExists), "{err}");
    let err = fx
        .link("mac:a", LinkKind::Blocks, "pj-3", "pj-1")
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::Cycle), "{err}");
    // Each kind keeps its own graph: the same path in `relates_to` is no cycle.
    fx.link("mac:a", LinkKind::RelatesTo, "pj-3", "pj-1")
        .await
        .unwrap();
    fx.link("mac:a", LinkKind::ParentOf, "pj-1", "pj-4")
        .await
        .unwrap();
    let err = fx
        .link("mac:a", LinkKind::ParentOf, "pj-2", "pj-4")
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::SecondParent), "{err}");
    let err = fx
        .link("mac:a", LinkKind::ParentOf, "pj-4", "pj-1")
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::Cycle), "{err}");
    let err = fx
        .link("mac:a", LinkKind::Blocks, "pj-1", "pj-9")
        .await
        .unwrap_err();
    assert!(
        matches!(err, StoreError::NotFound(Missing::Task(_))),
        "{err}"
    );
    // A refused link wrote nothing: the revision is that of the link that succeeded.
    assert_eq!(fx.get("pj-4").await.rev.get(), 2);
}

#[tokio::test]
async fn unlink_of_a_missing_edge_is_not_found() {
    let fx = Fx::new().await;
    fx.tasks(&["a", "b"]).await;
    let err = fx
        .unlink("mac:a", LinkKind::Blocks, "pj-1", "pj-2")
        .await
        .unwrap_err();
    assert!(
        matches!(err, StoreError::NotFound(Missing::Link(_))),
        "{err}"
    );
}

#[tokio::test]
async fn the_duplicates_edge_of_a_task_closed_as_duplicate_stays() {
    let fx = Fx::new().await;
    fx.tasks(&["survivor", "copy"]).await;
    // Closing as a duplicate needs the edge first.
    let err = fx
        .close(
            "mac:a",
            "pj-2",
            Credential::NoToken,
            Outcome::Duplicate,
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::DuplicateWithoutEdge), "{err}");
    assert_eq!(fx.get("pj-2").await.status(), Status::Open);
    fx.link("mac:a", LinkKind::Duplicates, "pj-2", "pj-1")
        .await
        .unwrap();
    fx.close(
        "mac:a",
        "pj-2",
        Credential::NoToken,
        Outcome::Duplicate,
        None,
    )
    .await
    .unwrap();
    let err = fx
        .unlink("mac:a", LinkKind::Duplicates, "pj-2", "pj-1")
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::DuplicateEdgeKept), "{err}");
    // Reopened, the edge may go.
    fx.reopen("mac:a", "pj-2").await.unwrap();
    fx.unlink("mac:a", LinkKind::Duplicates, "pj-2", "pj-1")
        .await
        .unwrap();
}

#[tokio::test]
async fn graph_follows_only_dependencies_in_both_directions() {
    let fx = Fx::new().await;
    fx.tasks(&["a", "b", "c", "d", "e", "f", "g"]).await;
    let mut edges = Vec::new();
    for (kind, from, to) in [
        (LinkKind::Blocks, "pj-1", "pj-2"),
        (LinkKind::Blocks, "pj-2", "pj-3"),
        (LinkKind::ParentOf, "pj-4", "pj-2"),
        // From its parent to what it blocks: neither up nor down from pj-2.
        (LinkKind::Blocks, "pj-4", "pj-3"),
        (LinkKind::RelatesTo, "pj-2", "pj-5"),
        (LinkKind::Duplicates, "pj-2", "pj-6"),
        (LinkKind::Blocks, "pj-5", "pj-6"),
        // Another blocker of what pj-2 blocks: neither up nor down from pj-2.
        (LinkKind::Blocks, "pj-7", "pj-3"),
        // Two hops down.
        (LinkKind::Blocks, "pj-3", "pj-5"),
    ] {
        edges.push(fx.link("mac:a", kind, from, to).await.unwrap());
    }
    let near = fx.store.graph(&id("pj-2"), one()).await.unwrap();
    assert_eq!(near.links, edges[..3]);
    assert!(!near.truncated);
    let all = fx.store.graph(&id("pj-2"), NonZeroU32::MAX).await.unwrap();
    // Down from pj-3 to pj-5 and on to pj-6; up stays at pj-1 and pj-4.
    assert_eq!(all.links, [0, 1, 8, 6, 2].map(|i: usize| edges[i].clone()));
    let titles: Vec<_> = all.tasks.iter().map(|t| t.title.as_str()).collect();
    assert_eq!(titles, ["a", "b", "c", "d", "e", "f"]);
    assert!(!all.truncated);
    let err = fx.store.graph(&id("pj-9"), one()).await.unwrap_err();
    assert!(matches!(err, StoreError::NotFound(_)));
}

#[tokio::test]
async fn links_reads_the_neighbourhood_to_a_depth() {
    let fx = Fx::new().await;
    fx.tasks(&["a", "b", "c", "d"]).await;
    fx.link("mac:a", LinkKind::Blocks, "pj-1", "pj-2")
        .await
        .unwrap();
    fx.link("mac:a", LinkKind::Blocks, "pj-2", "pj-3")
        .await
        .unwrap();
    fx.link("mac:a", LinkKind::RelatesTo, "pj-3", "pj-4")
        .await
        .unwrap();
    let reach = |depth: u32| {
        let store = &fx.store;
        async move {
            store
                .links(&id("pj-1"), NonZeroU32::new(depth).unwrap())
                .await
                .unwrap()
                .iter()
                .map(|l| format!("{} {} {}", l.from(), l.kind(), l.to()))
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(reach(1).await, ["pj-1 blocks pj-2"]);
    assert_eq!(reach(2).await, ["pj-1 blocks pj-2", "pj-2 blocks pj-3"]);
    assert_eq!(reach(9).await.len(), 3);
    let err = fx.store.links(&id("pj-9"), one()).await.unwrap_err();
    assert!(matches!(err, StoreError::NotFound(_)));
}

// ---------------------------------------------------------------------------------
// Claims
// ---------------------------------------------------------------------------------

#[tokio::test]
async fn a_claim_takes_an_open_task_with_a_token_and_epoch_one() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let g = fx.claim("mac:a", "pj-1", 900).await.unwrap();
    assert_eq!(g.epoch.get(), 1);
    assert_eq!(g.lease_until, t0() + secs(900));
    assert_eq!(g.mode, ClaimMode::Fresh);
    assert_eq!(g.repeat, Repeat::New);
    let task = fx.get("pj-1").await;
    assert_eq!(task.status(), Status::InProgress);
    let claim = task.claim().unwrap();
    assert_eq!(claim.agent, agent("mac:a"));
    assert_eq!(claim.token, g.token);
    assert_eq!(claim.claimed_at, t0());
    assert_eq!(task.claim_epoch().get(), 1);
    assert_eq!(task.rev.get(), 2);
    assert!(task.last_claim().is_none());
    assert_eq!(
        fx.verbs("pj-1").await,
        [EventVerb::Created, EventVerb::Claimed]
    );
}

#[tokio::test]
async fn no_event_and_no_response_but_the_claimers_carries_the_token() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let g = fx.claim("mac:a", "pj-1", 900).await.unwrap();
    let _ = fx.renew("mac:a", "pj-1", &g.token, 900).await.unwrap();
    fx.advance(1000);
    fx.store.expire_leases(fx.now()).await.unwrap();
    let _ = fx.renew("mac:a", "pj-1", &g.token, 900).await.unwrap();
    fx.release("mac:a", "pj-1", &g.token, Some("done for now"))
        .await
        .unwrap();
    let events = fx.store.events(&id("pj-1")).await.unwrap();
    let feed = fx
        .store
        .changes_since(Versionstamp::ZERO, many())
        .await
        .unwrap();
    let everything = format!(
        "{events:?}{feed:?}{:?}{:?}",
        fx.get("pj-1").await,
        fx.store.notes(&id("pj-1")).await.unwrap()
    );
    assert!(!everything.contains(g.token.expose()));
    let json = serde_json::to_string(&events).unwrap();
    assert!(!json.contains(g.token.expose()));
    // Tokens are 64 hex digits, and two claims never share one.
    let other = fx.claim("mac:b", "pj-1", 900).await.unwrap();
    assert_eq!(other.token.expose().len(), 64);
    assert_ne!(other.token, g.token);
}

#[tokio::test]
async fn a_live_claim_refuses_other_agents_with_the_holder_named() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let _ = fx.claim("mac:a", "pj-1", 900).await.unwrap();
    let err = fx.claim("mac:b", "pj-1", 900).await.unwrap_err();
    assert!(matches!(&err, StoreError::AlreadyClaimed { holder } if *holder == agent("mac:a")));
    let after = fx.get("pj-1").await;
    assert_eq!(after.claim_epoch().get(), 1);
    assert_eq!(after.rev.get(), 2);
}

#[tokio::test]
async fn a_claim_is_refused_for_what_core_says_isnt_ready() {
    let fx = Fx::new().await;
    let mut epic = new_task("epic");
    epic.kind = TaskKind::Epic;
    fx.create("mac:a", epic).await.unwrap();
    fx.tasks(&["blocker", "blocked", "deferred", "parent", "child"])
        .await;
    fx.link("mac:a", LinkKind::Blocks, "pj-2", "pj-3")
        .await
        .unwrap();
    let until = t0() + secs(3600);
    let _ = fresh(
        fx.store
            .defer(&fx.ctx("mac:a"), &id("pj-4"), Some(until), &rsp)
            .await
            .unwrap(),
    );
    fx.link("mac:a", LinkKind::ParentOf, "pj-5", "pj-6")
        .await
        .unwrap();
    let _ = fresh(
        fx.store
            .defer(&fx.ctx("mac:a"), &id("pj-5"), Some(until), &rsp)
            .await
            .unwrap(),
    );
    let why = |task: &'static str| {
        let fx = &fx;
        async move {
            match fx.claim("mac:a", task, 900).await.unwrap_err() {
                StoreError::NotReady(why) => why,
                other => panic!("{task}: {other}"),
            }
        }
    };
    assert_eq!(why("pj-1").await, NotReady::Epic);
    assert_eq!(why("pj-3").await, NotReady::WaitingOnBlockers { open: 1 });
    assert_eq!(why("pj-4").await, NotReady::Deferred { until });
    assert_eq!(why("pj-6").await, NotReady::ParentDeferred { until });
    // Closing the blocker, or the deferral passing, makes them ready.
    fx.close("mac:a", "pj-2", Credential::NoToken, Outcome::Wontfix, None)
        .await
        .unwrap();
    let _ = fx.claim("mac:a", "pj-3", 900).await.unwrap();
    fx.advance(3600);
    let _ = fx.claim("mac:a", "pj-4", 900).await.unwrap();
    let _ = fx.claim("mac:a", "pj-6", 900).await.unwrap();
    let err = fx.claim("mac:a", "pj-77", 900).await.unwrap_err();
    assert!(
        matches!(err, StoreError::NotFound(Missing::Task(_))),
        "{err}"
    );
}

#[tokio::test]
async fn a_lease_ends_at_lease_until_and_the_next_claim_takes_over_an_expired_one() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let a = fx.claim("mac:a", "pj-1", 60).await.unwrap();
    fx.advance(59);
    let err = fx.claim("mac:b", "pj-1", 900).await.unwrap_err();
    assert!(matches!(err, StoreError::AlreadyClaimed { .. }), "{err}");
    // At lease_until the lease has run out.
    fx.advance(1);
    let b = fx.claim("mac:b", "pj-1", 900).await.unwrap();
    assert_eq!(b.mode, ClaimMode::TakeOverExpired);
    assert_eq!(b.epoch.get(), 2);
    let task = fx.get("pj-1").await;
    let last = task.last_claim().unwrap();
    assert_eq!(last.agent, agent("mac:a"));
    assert_eq!(last.token, a.token);
    assert_eq!(last.ended, muster_core::ClaimEnd::Expired);
    // The takeover's `expired` event goes first, and shares the commit's revision.
    let events = fx.store.events(&id("pj-1")).await.unwrap();
    let verbs: Vec<_> = events.iter().map(|e| e.verb).collect();
    assert_eq!(
        verbs,
        [
            EventVerb::Created,
            EventVerb::Claimed,
            EventVerb::Expired,
            EventVerb::Claimed
        ]
    );
    let places: Vec<_> = events
        .iter()
        .map(|e| {
            let p = e.task.as_ref().unwrap().position;
            (p.task_rev.get(), p.seq)
        })
        .collect();
    assert_eq!(places, [(1, 0), (2, 0), (3, 0), (3, 1)]);
    // The `expired` event is the claimer's, whose request ended the old claim, and
    // shows the task going straight from the old holder to the new one.
    let expired = &events[2];
    assert_eq!(expired.actor, Actor::Agent(agent("mac:b")));
    assert_eq!(fx.store.event_machine(&expired.id).unwrap().as_str(), "mac");
    assert_eq!(expired.before.as_ref().unwrap()["claim"]["agent"], "mac:a");
    let after = expired.after.as_ref().unwrap();
    assert_eq!(after["status"], "in_progress");
    assert_eq!(after["claim"]["agent"], "mac:b");
    assert_eq!(after["claim"]["epoch"], 2);
    assert_eq!(events[3].before, Some(json!({"status": "in_progress"})));
    // The first holder's token can no longer revive anything: the epoch moved.
    let err = fx.renew("mac:a", "pj-1", &a.token, 900).await.unwrap_err();
    assert!(
        matches!(err, StoreError::LeaseLost(LeaseLost::HeldByAnother)),
        "{err}"
    );
}

#[tokio::test]
async fn claiming_again_as_the_holder_renews_and_returns_the_same_token() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let first = fx.claim("mac:a", "pj-1", 60).await.unwrap();
    fx.advance(30);
    let again = fx.claim("mac:a", "pj-1", 600).await.unwrap();
    assert_eq!(again.token, first.token);
    assert_eq!(again.epoch, first.epoch);
    assert_eq!(again.repeat, Repeat::AlreadyYours);
    // Nothing was taken over, so the mode is fresh; `repeat` marks the repeat.
    assert_eq!(again.mode, ClaimMode::Fresh);
    assert_eq!(again.lease_until, fx.now() + secs(600));
    // The same holds for its own expired, unreaped lease, which a takeover would end.
    fx.advance(700);
    let expired = fx.claim("mac:a", "pj-1", 600).await.unwrap();
    assert_eq!(expired.token, first.token);
    assert_eq!(expired.repeat, Repeat::AlreadyYours);
    assert_eq!(expired.mode, ClaimMode::Fresh);
    let task = fx.get("pj-1").await;
    assert_eq!(task.claim_epoch().get(), 1);
    assert_eq!(
        fx.verbs("pj-1").await,
        [EventVerb::Created, EventVerb::Claimed]
    );
}

#[tokio::test]
async fn a_claim_with_no_id_takes_the_best_ready_task_and_never_an_epic() {
    let fx = Fx::new().await;
    let mut epic = new_task("epic");
    epic.kind = TaskKind::Epic;
    epic.priority = Priority::URGENT;
    fx.create("mac:a", epic).await.unwrap();
    let mut low = new_task("low");
    low.priority = Priority::LOWEST;
    fx.create("mac:a", low).await.unwrap();
    fx.advance(1);
    let mut urgent_later = new_task("urgent but newer");
    urgent_later.priority = Priority::URGENT;
    fx.create("mac:a", urgent_later).await.unwrap();
    fx.advance(1);
    let mut urgent_newest = new_task("urgent and newest");
    urgent_newest.priority = Priority::URGENT;
    fx.create("mac:a", urgent_newest).await.unwrap();
    // Priority first, then age: the older urgent one.
    let order: Vec<String> = [
        fx.claim_next("mac:a", query()).await.unwrap().task,
        fx.claim_next("mac:a", query()).await.unwrap().task,
        fx.claim_next("mac:a", query()).await.unwrap().task,
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    assert_eq!(order, ["pj-3", "pj-4", "pj-2"]);
    // What is left is an epic: nothing ready.
    let err = fx.claim_next("mac:a", query()).await.unwrap_err();
    assert!(
        matches!(err, StoreError::NotFound(Missing::ReadyTask)),
        "{err}"
    );
}

#[tokio::test]
async fn a_claim_with_no_id_honours_the_project_and_labels() {
    let fx = Fx::new().await;
    let _ = fresh(
        fx.store
            .create_project(&fx.ctx("mac:a"), key("other"), name("Other"), &rsp)
            .await
            .unwrap(),
    );
    let mut a = new_task("in pj");
    a.labels = labels(&["x"]);
    fx.create("mac:a", a).await.unwrap();
    let mut b = new_task("in other");
    b.project = key("other");
    b.labels = labels(&["x", "y"]);
    fx.create("mac:a", b).await.unwrap();
    let by = |project: Option<&str>, l: &[&str]| ReadyQuery {
        project: project.map(key),
        labels: labels(l),
        limit: many(),
    };
    let got = fx.claim_next("mac:w", by(None, &["y"])).await.unwrap();
    assert_eq!(got.task, id("other-1"));
    let err = fx
        .claim_next("mac:w", by(Some("other"), &[]))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::NotFound(Missing::ReadyTask)));
    assert_eq!(
        fx.claim_next("mac:w", by(Some("pj"), &["x"]))
            .await
            .unwrap()
            .task,
        id("pj-1")
    );
}

// ---------------------------------------------------------------------------------
// Renewal
// ---------------------------------------------------------------------------------

#[tokio::test]
async fn a_renewal_extends_the_lease_bumps_rev_and_writes_no_event() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let g = fx.claim("mac:a", "pj-1", 60).await.unwrap();
    fx.advance(30);
    let r = fx.renew("mac:a", "pj-1", &g.token, 600).await.unwrap();
    assert_eq!(r.mode, RenewMode::Extended);
    assert_eq!(r.lease_until, fx.now() + secs(600));
    let task = fx.get("pj-1").await;
    assert_eq!(task.claim().unwrap().lease_until, r.lease_until);
    assert_eq!(task.rev.get(), 3);
    assert_eq!(
        fx.verbs("pj-1").await,
        [EventVerb::Created, EventVerb::Claimed]
    );
    // Another agent's token is not the holder's.
    let err = fx
        .renew("mac:b", "pj-1", &token_of("b"), 600)
        .await
        .unwrap_err();
    assert!(
        matches!(err, StoreError::LeaseLost(LeaseLost::HeldByAnother)),
        "{err}"
    );
}

#[tokio::test]
async fn a_shorter_renewal_keeps_a_longer_lease() {
    // The holder renews for 2 hours, then its launcher for 15 minutes: the 2 hours stand
    // (GitHub #351), and the lease runs out at their end, not before.
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let g = fx.claim("mac:a", "pj-1", 900).await.unwrap();
    let long = fx.renew("mac:a", "pj-1", &g.token, 7_200).await.unwrap();
    assert_eq!(long.lease_until, fx.now() + secs(7_200));
    fx.advance(60);
    let r = fx.renew("mac:a", "pj-1", &g.token, 900).await.unwrap();
    assert_eq!(r.mode, RenewMode::Extended);
    assert_eq!(r.lease_until, long.lease_until);
    let task = fx.get("pj-1").await;
    assert_eq!(task.claim().unwrap().lease_until, long.lease_until);
    // A repeat claim by the holder renews the same way.
    let again = fx.claim("mac:a", "pj-1", 900).await.unwrap();
    assert_eq!(again.lease_until, long.lease_until);
    // Nobody renews after that: the reaper ends the claim at the long lease's end.
    fx.advance(7_200 - 60 - 1);
    assert_eq!(fx.store.expire_leases(fx.now()).await.unwrap().len(), 0);
    fx.advance(1);
    assert_eq!(fx.store.expire_leases(fx.now()).await.unwrap().len(), 1);
    assert_eq!(fx.get("pj-1").await.status(), Status::Open);
}

fn token_of(c: &str) -> ClaimToken {
    ClaimToken::from_hex(c.repeat(64)).unwrap()
}

#[tokio::test]
async fn an_expired_claim_the_reaper_ended_is_revived_by_its_holder() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let g = fx.claim("mac:a", "pj-1", 60).await.unwrap();
    fx.advance(61);
    let reaped = fx.store.expire_leases(fx.now()).await.unwrap();
    assert_eq!(reaped.len(), 1);
    assert_eq!(fx.get("pj-1").await.status(), Status::Open);
    let r = fx.renew("mac:a", "pj-1", &g.token, 600).await.unwrap();
    assert_eq!(r.mode, RenewMode::Revived);
    let task = fx.get("pj-1").await;
    assert_eq!(task.status(), Status::InProgress);
    let claim = task.claim().unwrap();
    assert_eq!(
        (claim.token.clone(), claim.epoch),
        (g.token.clone(), g.epoch)
    );
    assert_eq!(claim.lease_until, fx.now() + secs(600));
    // `claimed_at` is when the claim was taken or last revived: the revive's `now`.
    assert_eq!(claim.claimed_at, fx.now());
    assert_ne!(claim.claimed_at, t0());
    assert!(
        task.last_claim().is_none(),
        "the record is the live claim again"
    );
    assert_eq!(task.claim_epoch(), g.epoch);
    assert_eq!(
        fx.verbs("pj-1").await,
        [
            EventVerb::Created,
            EventVerb::Claimed,
            EventVerb::Expired,
            EventVerb::Revived
        ]
    );
}

#[tokio::test]
async fn a_renewal_after_someone_else_claimed_and_released_is_lease_lost() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let a = fx.claim("mac:a", "pj-1", 60).await.unwrap();
    fx.advance(61);
    let b = fx.claim("mac:b", "pj-1", 600).await.unwrap();
    fx.release("mac:b", "pj-1", &b.token, None).await.unwrap();
    // A's claim is gone from last_claim, so its token is a stranger's.
    let err = fx.renew("mac:a", "pj-1", &a.token, 600).await.unwrap_err();
    assert!(
        matches!(err, StoreError::LeaseLost(LeaseLost::ClaimedSince)),
        "{err}"
    );
    assert_eq!(fx.get("pj-1").await.status(), Status::Open);
}

#[tokio::test]
async fn a_released_token_is_dead_though_nobody_claimed_since() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let g = fx.claim("mac:a", "pj-1", 600).await.unwrap();
    fx.release("mac:a", "pj-1", &g.token, None).await.unwrap();
    let err = fx.renew("mac:a", "pj-1", &g.token, 600).await.unwrap_err();
    assert!(
        matches!(err, StoreError::LeaseLost(LeaseLost::Released)),
        "{err}"
    );
    assert!(matches!(
        fx.store
            .renew(&fx.ctx("mac:a"), &id("pj-9"), &g.token, lease(5), &rsp)
            .await,
        Err(StoreError::NotFound(_))
    ));
}

#[tokio::test]
async fn a_holder_whose_blocker_reopened_while_its_lease_lapsed_is_refused_not_revived() {
    let fx = Fx::new().await;
    fx.tasks(&["blocker", "work"]).await;
    fx.close("mac:a", "pj-1", Credential::NoToken, Outcome::Wontfix, None)
        .await
        .unwrap();
    fx.link("mac:a", LinkKind::Blocks, "pj-1", "pj-2")
        .await
        .unwrap();
    let g = fx.claim("mac:a", "pj-2", 60).await.unwrap();
    fx.advance(61);
    fx.store.expire_leases(fx.now()).await.unwrap();
    fx.reopen("mac:a", "pj-1").await.unwrap();
    let err = fx.renew("mac:a", "pj-2", &g.token, 60).await.unwrap_err();
    assert!(
        matches!(&err, StoreError::LeaseLost(LeaseLost::NoLongerClaimable { why })
            if *why == NotReady::WaitingOnBlockers { open: 1 }),
        "{err}"
    );
}

// ---------------------------------------------------------------------------------
// Release, close, block, unblock, reopen, defer, notes
// ---------------------------------------------------------------------------------

#[tokio::test]
async fn release_gives_the_task_back_marks_the_claim_released_and_keeps_a_note() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let g = fx.claim("mac:a", "pj-1", 600).await.unwrap();
    let released = fx
        .release("mac:a", "pj-1", &g.token, Some("ran out of time"))
        .await
        .unwrap();
    assert_eq!(released.status(), Status::Open);
    let last = released.last_claim().unwrap();
    assert_eq!(
        (last.ended, last.token.clone()),
        (muster_core::ClaimEnd::Released, g.token.clone())
    );
    assert_eq!(released.claim_epoch(), g.epoch);
    let notes = fx.store.notes(&id("pj-1")).await.unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].body, "ran out of time");
    assert_eq!(notes[0].kind, NoteKind::Progress);
    assert_eq!(notes[0].author, agent("mac:a"));
    // The release and its note are one commit: one revision, places 0 and 1.
    let events = fx.store.events(&id("pj-1")).await.unwrap();
    let tail: Vec<_> = events[2..]
        .iter()
        .map(|e| {
            let p = e.task.as_ref().unwrap().position;
            (e.verb, p.task_rev.get(), p.seq)
        })
        .collect();
    assert_eq!(
        tail,
        [(EventVerb::Released, 3, 0), (EventVerb::NoteAdded, 3, 1)]
    );
    // Released, the task is claimable again, and the old token fails.
    let b = fx.claim("mac:b", "pj-1", 600).await.unwrap();
    assert_eq!(b.epoch.get(), 2);
    assert!(matches!(
        fx.release("mac:a", "pj-1", &g.token, None).await,
        Err(StoreError::LeaseLost(LeaseLost::HeldByAnother))
    ));
}

#[tokio::test]
async fn release_leaves_its_note_with_the_kind_the_request_names() {
    // `rex-agent close` releases "with the last report as a note"
    // (docs/rex-agent-integration.md), so a release can leave a `report` note.
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let g = fx.claim("mac:a", "pj-1", 600).await.unwrap();
    let note = NewNote {
        kind: NoteKind::Report,
        body: "the last report".into(),
    };
    let w = fx
        .store
        .release(&fx.ctx("mac:a"), &id("pj-1"), &g.token, Some(note), &rsp)
        .await
        .unwrap();
    assert_eq!(fresh(w).status(), Status::Open);
    let notes = fx.store.notes(&id("pj-1")).await.unwrap();
    assert_eq!(
        notes
            .iter()
            .map(|n| (n.kind, n.body.as_str()))
            .collect::<Vec<_>>(),
        [(NoteKind::Report, "the last report")]
    );
    let added = fx.store.events(&id("pj-1")).await.unwrap().pop().unwrap();
    assert_eq!(added.verb, EventVerb::NoteAdded);
    assert_eq!(added.after.unwrap()["kind"], "report");
}

#[tokio::test]
async fn releasing_a_claim_the_reaper_ended_succeeds_and_kills_its_token() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let g = fx.claim("mac:a", "pj-1", 60).await.unwrap();
    fx.advance(61);
    fx.store.expire_leases(fx.now()).await.unwrap();
    let after = fx.release("mac:a", "pj-1", &g.token, None).await.unwrap();
    assert_eq!(after.status(), Status::Open);
    assert_eq!(
        after.last_claim().unwrap().ended,
        muster_core::ClaimEnd::Released
    );
    assert_eq!(
        fx.verbs("pj-1").await.last().copied(),
        Some(EventVerb::Released)
    );
    // A renewal still in flight now loses.
    let err = fx.renew("mac:a", "pj-1", &g.token, 60).await.unwrap_err();
    assert!(
        matches!(err, StoreError::LeaseLost(LeaseLost::Released)),
        "{err}"
    );
    // A token that matches no claim at all is lease lost.
    let err = fx
        .release("mac:a", "pj-1", &token_of("c"), None)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::LeaseLost(_)), "{err}");
}

#[tokio::test]
async fn close_by_the_holder_records_outcome_and_report_and_bumps_dependants() {
    let fx = Fx::new().await;
    fx.tasks(&["work", "next", "elsewhere"]).await;
    fx.link("mac:a", LinkKind::Blocks, "pj-1", "pj-2")
        .await
        .unwrap();
    let g = fx.claim("mac:a", "pj-1", 600).await.unwrap();
    let (dependant, other) = (fx.get("pj-2").await.rev, fx.get("pj-3").await.rev);
    let closed = fx
        .close("mac:a", "pj-1", token(&g), Outcome::Done, Some("merged"))
        .await
        .unwrap();
    let closure = closed.state().closure().unwrap();
    assert_eq!(
        (closure.outcome, closure.report.as_deref()),
        (Outcome::Done, Some("merged"))
    );
    assert_eq!(
        closed.last_claim().unwrap().ended,
        muster_core::ClaimEnd::Released
    );
    assert!(closed.claim().is_none());
    assert_eq!(fx.get("pj-2").await.rev.get(), dependant.get() + 1);
    assert_eq!(fx.get("pj-3").await.rev, other);
    let e = fx.store.events(&id("pj-1")).await.unwrap();
    // The close's commit ends with the report kept as a note.
    let verbs: Vec<_> = e[e.len() - 2..].iter().map(|e| e.verb).collect();
    assert_eq!(verbs, [EventVerb::Closed, EventVerb::NoteAdded]);
    let last = &e[e.len() - 2];
    assert_eq!(last.after.as_ref().unwrap()["outcome"], "done");
    assert_eq!(last.after.as_ref().unwrap()["report"], "merged");
    // The dependant is ready now that its blocker is closed.
    let _ = fx.claim("mac:a", "pj-2", 60).await.unwrap();
}

#[tokio::test]
async fn closing_as_done_needs_a_claim_or_force_and_a_stale_token_is_lease_lost() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let err = fx
        .close("mac:a", "pj-1", Credential::NoToken, Outcome::Done, None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, StoreError::Rule(RuleViolation::DoneNeedsClaim)),
        "{err}"
    );
    let held = fx.claim("mac:holder", "pj-1", 600).await.unwrap();
    let err = fx
        .close("mac:o", "pj-1", Credential::NoToken, Outcome::Wontfix, None)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, StoreError::AlreadyClaimed { holder } if *holder == agent("mac:holder"))
    );
    let err = fx
        .close(
            "mac:o",
            "pj-1",
            Credential::Token(token_of("d")),
            Outcome::Done,
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::LeaseLost(_)), "{err}");
    // `--force` closes a task another agent holds, as done too; the holder is then lost.
    let forced = fx
        .close(
            "mac:o",
            "pj-1",
            Credential::Force,
            Outcome::Done,
            Some("merged"),
        )
        .await
        .unwrap();
    assert_eq!(forced.status(), Status::Closed);
    assert_eq!(
        forced.last_claim().unwrap().ended,
        muster_core::ClaimEnd::Released
    );
    let e = fx.store.events(&id("pj-1")).await.unwrap();
    let closed = e.iter().rfind(|e| e.verb == EventVerb::Closed).unwrap();
    assert_eq!(closed.actor, Actor::Agent(agent("mac:o")));
    assert_eq!(
        closed.before.as_ref().unwrap()["claim"]["agent"],
        "mac:holder"
    );
    let err = fx
        .renew("mac:holder", "pj-1", &held.token, 60)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::LeaseLost(_)), "{err}");
}

#[tokio::test]
async fn force_closes_an_unclaimed_task_as_done_and_marks_an_expired_last_claim_released() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let g = fx.claim("mac:a", "pj-1", 60).await.unwrap();
    fx.advance(61);
    fx.store.expire_leases(fx.now()).await.unwrap();
    let closed = fx
        .close(
            "mac:o",
            "pj-1",
            Credential::Force,
            Outcome::Done,
            Some("pr merged"),
        )
        .await
        .unwrap();
    assert_eq!(
        closed.last_claim().unwrap().ended,
        muster_core::ClaimEnd::Released
    );
    fx.reopen("mac:o", "pj-1").await.unwrap();
    // The reaped holder can't revive the task after the take-back.
    let err = fx.renew("mac:a", "pj-1", &g.token, 60).await.unwrap_err();
    assert!(
        matches!(err, StoreError::LeaseLost(LeaseLost::Released)),
        "{err}"
    );
}

#[tokio::test]
async fn a_holder_whose_lease_the_reaper_ended_can_still_close_the_task() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let g = fx.claim("mac:a", "pj-1", 60).await.unwrap();
    fx.advance(61);
    fx.store.expire_leases(fx.now()).await.unwrap();
    let closed = fx
        .close("mac:a", "pj-1", token(&g), Outcome::Done, None)
        .await
        .unwrap();
    assert_eq!(closed.status(), Status::Closed);
    // The claim was revived, then ended by the close: both are in the history.
    assert_eq!(
        fx.verbs("pj-1").await,
        [
            EventVerb::Created,
            EventVerb::Claimed,
            EventVerb::Expired,
            EventVerb::Revived,
            EventVerb::Closed
        ]
    );
    assert_eq!(
        closed.last_claim().unwrap().ended,
        muster_core::ClaimEnd::Released
    );
    // The revived claim ends in the same commit and its lease isn't known, so the
    // `revived` event shows no `lease_until`, and the close starts from it.
    let events = fx.store.events(&id("pj-1")).await.unwrap();
    let revived = json!({"status": "in_progress", "claim": {"agent": "mac:a", "epoch": 1}});
    assert_eq!(events[3].after.as_ref(), Some(&revived));
    assert_eq!(events[4].before.as_ref(), Some(&revived));
}

#[tokio::test]
async fn a_holder_whose_lease_the_reaper_ended_can_still_block_and_its_revive_shows_no_lease() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let g = fx.claim("mac:a", "pj-1", 60).await.unwrap();
    fx.advance(61);
    fx.store.expire_leases(fx.now()).await.unwrap();
    fx.advance(5);
    let blocked = fx.block("mac:a", "pj-1", token(&g)).await.unwrap();
    assert_eq!(blocked.status(), Status::Blocked);
    let events = fx.store.events(&id("pj-1")).await.unwrap();
    let tail: Vec<_> = events[3..].iter().map(|e| e.verb).collect();
    assert_eq!(tail, [EventVerb::Revived, EventVerb::Blocked]);
    let revived = events[3].after.as_ref().unwrap();
    assert_eq!(revived["claim"]["agent"], "mac:a");
    assert_eq!(revived["claim"]["epoch"], 1);
    assert!(
        revived["claim"].get("lease_until").is_none(),
        "no made-up lease: {revived}"
    );
    assert_eq!(events[4].before.as_ref(), Some(revived));
    assert_eq!(
        blocked.last_claim().unwrap().ended,
        muster_core::ClaimEnd::Released
    );
}

#[tokio::test]
async fn a_closing_report_is_also_kept_as_a_report_note_that_outlives_a_reopen() {
    // docs/lifecycle.md: reopening clears `outcome` and `report`, and "both stay in the
    // `closed` event and as a `report` note". The note is the close's, in its commit
    // (docs/data-model.md numbers a reopen's own events 0 and 1, so it writes none).
    let fx = Fx::new().await;
    fx.tasks(&["t", "untold"]).await;
    let g = fx.claim("mac:a", "pj-1", 60).await.unwrap();
    fx.close("mac:a", "pj-1", token(&g), Outcome::Done, Some("merged"))
        .await
        .unwrap();
    let notes = fx.store.notes(&id("pj-1")).await.unwrap();
    assert_eq!(
        notes
            .iter()
            .map(|n| (n.kind, n.body.as_str(), n.author.to_string()))
            .collect::<Vec<_>>(),
        [(NoteKind::Report, "merged", "mac:a".to_owned())]
    );
    let events = fx.store.events(&id("pj-1")).await.unwrap();
    let tail: Vec<_> = events[events.len() - 2..]
        .iter()
        .map(|e| {
            let p = e.task.as_ref().unwrap().position;
            (e.verb, p.task_rev, p.seq)
        })
        .collect();
    let rev = fx.get("pj-1").await.rev;
    assert_eq!(
        tail,
        [(EventVerb::Closed, rev, 0), (EventVerb::NoteAdded, rev, 1)]
    );
    // The reopen clears the closure; the report is still a note, beside the reason.
    let reopened = fx.reopen("mac:a", "pj-1").await.unwrap();
    assert!(reopened.state().closure().is_none());
    let notes = fx.store.notes(&id("pj-1")).await.unwrap();
    assert_eq!(
        notes
            .iter()
            .map(|n| (n.kind, n.body.as_str()))
            .collect::<Vec<_>>(),
        [
            (NoteKind::Report, "merged"),
            (NoteKind::Progress, "it came back")
        ]
    );
    // A close with no report writes no note.
    fx.close("mac:a", "pj-2", Credential::NoToken, Outcome::Wontfix, None)
        .await
        .unwrap();
    let untold = fx.store.notes(&id("pj-2")).await.unwrap();
    assert_eq!(untold.len(), 0, "{untold:?}");
}

#[tokio::test]
async fn block_and_unblock_follow_the_lifecycle_and_bump_dependants_and_children() {
    let fx = Fx::new().await;
    fx.tasks(&["work", "dependant", "child", "bystander"]).await;
    fx.link("mac:a", LinkKind::Blocks, "pj-1", "pj-2")
        .await
        .unwrap();
    fx.link("mac:a", LinkKind::ParentOf, "pj-1", "pj-3")
        .await
        .unwrap();
    let revs = [
        fx.get("pj-2").await.rev.get(),
        fx.get("pj-3").await.rev.get(),
        fx.get("pj-4").await.rev.get(),
    ];
    let g = fx.claim("mac:a", "pj-1", 600).await.unwrap();
    let blocked = fx.block("mac:a", "pj-1", token(&g)).await.unwrap();
    let b = blocked.state().blocked().unwrap();
    assert_eq!(
        (b.on, b.reason.as_str(), b.since),
        (BlockedOn::Person, "needs a decision", t0())
    );
    assert_eq!(
        blocked.last_claim().unwrap().ended,
        muster_core::ClaimEnd::Released
    );
    assert_eq!(fx.get("pj-2").await.rev.get(), revs[0] + 1);
    assert_eq!(fx.get("pj-3").await.rev.get(), revs[1] + 1);
    assert_eq!(fx.get("pj-4").await.rev.get(), revs[2]);
    let open = fx.unblock("mac:o", "pj-1").await.unwrap();
    assert_eq!(open.status(), Status::Open);
    assert!(open.state().blocked().is_none());
    let err = fx.unblock("mac:o", "pj-1").await.unwrap_err();
    assert!(
        matches!(err, StoreError::Rule(RuleViolation::NotAllowedFrom { .. })),
        "{err}"
    );
    // An unclaimed open task can be blocked by anyone, and a blocked task can't be claimed.
    fx.block("mac:o", "pj-4", Credential::NoToken)
        .await
        .unwrap();
    let err = fx.claim("mac:a", "pj-4", 60).await.unwrap_err();
    assert!(
        matches!(err, StoreError::NotReady(NotReady::Blocked)),
        "{err}"
    );
}

#[tokio::test]
async fn force_block_takes_a_task_back_from_a_holder_who_then_loses_it() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let g = fx.claim("mac:a", "pj-1", 600).await.unwrap();
    let err = fx
        .block("mac:o", "pj-1", Credential::NoToken)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::AlreadyClaimed { .. }), "{err}");
    fx.block("mac:o", "pj-1", Credential::Force).await.unwrap();
    fx.unblock("mac:o", "pj-1").await.unwrap();
    let err = fx.renew("mac:a", "pj-1", &g.token, 600).await.unwrap_err();
    assert!(
        matches!(err, StoreError::LeaseLost(LeaseLost::Released)),
        "{err}"
    );
    let err = fx
        .release("mac:a", "pj-1", &g.token, None)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::LeaseLost(_)), "{err}");
}

#[tokio::test]
async fn reopen_clears_the_outcome_keeps_the_reason_as_a_note_and_bumps_dependants_and_children() {
    let fx = Fx::new().await;
    fx.tasks(&["a", "dependant", "child"]).await;
    fx.link("mac:a", LinkKind::Blocks, "pj-1", "pj-2")
        .await
        .unwrap();
    fx.link("mac:a", LinkKind::ParentOf, "pj-1", "pj-3")
        .await
        .unwrap();
    fx.close(
        "mac:a",
        "pj-1",
        Credential::NoToken,
        Outcome::Wontfix,
        Some("no"),
    )
    .await
    .unwrap();
    let revs = [
        fx.get("pj-2").await.rev.get(),
        fx.get("pj-3").await.rev.get(),
    ];
    let task = fx.reopen("mac:a", "pj-1").await.unwrap();
    assert_eq!(task.status(), Status::Open);
    assert!(task.state().closure().is_none());
    assert_eq!(fx.get("pj-2").await.rev.get(), revs[0] + 1);
    assert_eq!(fx.get("pj-3").await.rev.get(), revs[1] + 1);
    let notes = fx.store.notes(&id("pj-1")).await.unwrap();
    assert_eq!(
        notes.iter().map(|n| n.body.as_str()).collect::<Vec<_>>(),
        ["no", "it came back"],
        "the closing report, kept as a note, then the reason"
    );
    // The reopen and its note are places 0 and 1 of one revision.
    let events = fx.store.events(&id("pj-1")).await.unwrap();
    let n = events.len();
    let tail: Vec<_> = events[n - 2..]
        .iter()
        .map(|e| {
            let p = e.task.as_ref().unwrap().position;
            (e.verb, p.task_rev.get(), p.seq)
        })
        .collect();
    assert_eq!(tail[0].0, EventVerb::Reopened);
    assert_eq!(tail[1].0, EventVerb::NoteAdded);
    assert_eq!((tail[0].1, tail[0].2, tail[1].2), (tail[1].1, 0, 1));
    // Only a closed task reopens.
    let err = fx.reopen("mac:a", "pj-1").await.unwrap_err();
    assert!(
        matches!(err, StoreError::Rule(RuleViolation::NotAllowedFrom { .. })),
        "{err}"
    );
}

#[tokio::test]
async fn defer_hides_a_task_until_its_instant_and_bumps_children_not_dependants() {
    let fx = Fx::new().await;
    fx.tasks(&["parent", "child", "dependant"]).await;
    fx.link("mac:a", LinkKind::ParentOf, "pj-1", "pj-2")
        .await
        .unwrap();
    fx.link("mac:a", LinkKind::Blocks, "pj-1", "pj-3")
        .await
        .unwrap();
    let child_rev = fx.get("pj-2").await.rev.get();
    let dependant_rev = fx.get("pj-3").await.rev.get();
    let until = t0() + secs(100);
    let deferred = fresh(
        fx.store
            .defer(&fx.ctx("mac:a"), &id("pj-1"), Some(until), &rsp)
            .await
            .unwrap(),
    );
    assert_eq!(deferred.defer_until, Some(until));
    assert_eq!(fx.get("pj-2").await.rev.get(), child_rev + 1);
    // A deferred task is still open, so it blocks its dependants exactly as before:
    // their readiness doesn't change, and neither does their `rev`.
    assert_eq!(fx.get("pj-3").await.rev.get(), dependant_rev);
    let ready = |now| {
        let store = &fx.store;
        async move {
            store
                .ready(&query(), now)
                .await
                .unwrap()
                .iter()
                .map(|t| t.id.to_string())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        ready(t0()).await.len(),
        0,
        "the parent's deferral hides the child too"
    );
    assert_eq!(ready(until).await, ["pj-1", "pj-2"]);
    let cleared = fresh(
        fx.store
            .defer(&fx.ctx("mac:a"), &id("pj-1"), None, &rsp)
            .await
            .unwrap(),
    );
    assert_eq!(cleared.defer_until, None);
    // Only an open task can be deferred.
    let _ = fx.claim("mac:a", "pj-1", 60).await.unwrap();
    let err = fx
        .store
        .defer(&fx.ctx("mac:a"), &id("pj-1"), Some(until), &rsp)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::Rule(_)), "{err}");
}

#[tokio::test]
async fn a_source_is_written_once_on_each_task() {
    let fx = Fx::new().await;
    fx.tasks(&["t", "u"]).await;
    let add = async |who: &str, task: &str, kind, body: &str, source: Option<&str>| {
        let source = source.map(|s| s.parse().unwrap());
        fresh(
            fx.store
                .add_note(&fx.ctx(who), &id(task), kind, body.into(), source, &rsp)
                .await
                .unwrap(),
        )
    };
    let first = add("mac:a", "pj-1", NoteKind::Comment, "one", Some("s")).await;
    assert_eq!(first.source.as_ref().unwrap().as_str(), "s");
    fx.advance(5);
    let again = add("mac:b", "pj-1", NoteKind::Finding, "two", Some("s")).await;
    assert_eq!(again, first);
    assert_eq!(fx.get("pj-1").await.rev.get(), 2);
    assert_eq!(
        fx.verbs("pj-1").await,
        [EventVerb::Created, EventVerb::NoteAdded]
    );
    let _ = add("mac:a", "pj-2", NoteKind::Comment, "one", Some("s")).await;
    let _ = add("mac:a", "pj-1", NoteKind::Comment, "edited", Some("s2")).await;
    for _ in 0..2 {
        let _ = add("mac:a", "pj-1", NoteKind::Progress, "no source", None).await;
    }
    let count = async |task: &str| fx.store.notes(&id(task)).await.unwrap().len();
    assert_eq!((count("pj-1").await, count("pj-2").await), (4, 1));
}

#[tokio::test]
async fn a_note_bumps_rev_and_has_its_own_event() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let w = fx
        .store
        .add_note(
            &fx.ctx("mac:a"),
            &id("pj-1"),
            NoteKind::Finding,
            "found it".into(),
            None,
            &rsp,
        )
        .await
        .unwrap();
    let note = fresh(w);
    assert_eq!(
        (note.kind, note.body.as_str(), note.created_at),
        (NoteKind::Finding, "found it", t0())
    );
    assert_eq!(fx.get("pj-1").await.rev.get(), 2);
    assert_eq!(
        fx.verbs("pj-1").await,
        [EventVerb::Created, EventVerb::NoteAdded]
    );
    let err = fx
        .store
        .add_note(
            &fx.ctx("mac:a"),
            &id("pj-9"),
            NoteKind::Finding,
            "x".into(),
            None,
            &rsp,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::NotFound(_)));
    fx.advance(5);
    let _ = fresh(
        fx.store
            .add_note(
                &fx.ctx("mac:b"),
                &id("pj-1"),
                NoteKind::Question,
                "why".into(),
                None,
                &rsp,
            )
            .await
            .unwrap(),
    );
    let bodies: Vec<_> = fx
        .store
        .notes(&id("pj-1"))
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.body)
        .collect();
    assert_eq!(bodies, ["found it", "why"], "oldest first");
}

// ---------------------------------------------------------------------------------
// Expiry
// ---------------------------------------------------------------------------------

#[tokio::test]
async fn the_reaper_ends_a_lease_at_its_instant_and_no_earlier() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let g = fx.claim("mac:a", "pj-1", 60).await.unwrap();
    let just_before = t0() + secs(59);
    assert_eq!(fx.store.expire_leases(just_before).await.unwrap().len(), 0);
    assert_eq!(fx.get("pj-1").await.status(), Status::InProgress);
    let ended = fx.store.expire_leases(g.lease_until).await.unwrap();
    assert_eq!(ended.len(), 1);
    assert_eq!(
        (ended[0].task.clone(), ended[0].holder.clone()),
        (id("pj-1"), agent("mac:a"))
    );
    let task = fx.get("pj-1").await;
    assert_eq!(task.status(), Status::Open);
    assert_eq!(
        task.claim_epoch(),
        g.epoch,
        "the epoch stays, so the holder can revive"
    );
    let last = task.last_claim().unwrap();
    assert_eq!(
        (last.token.clone(), last.ended),
        (g.token, muster_core::ClaimEnd::Expired)
    );
    // Nothing is left to end.
    assert_eq!(
        fx.store.expire_leases(g.lease_until).await.unwrap().len(),
        0
    );
}

#[tokio::test]
async fn the_reapers_events_name_the_reaper_and_the_machine_musterd() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let _ = fx.claim("mac:a", "pj-1", 60).await.unwrap();
    fx.advance(60);
    fx.store.expire_leases(fx.now()).await.unwrap();
    let events = fx.store.events(&id("pj-1")).await.unwrap();
    let expired = events
        .iter()
        .find(|e| e.verb == EventVerb::Expired)
        .unwrap();
    assert_eq!(expired.actor, Actor::System(SystemActor::Reaper));
    assert_eq!(expired.at, fx.now());
    assert_eq!(
        fx.store.event_machine(&expired.id).unwrap().as_str(),
        "musterd"
    );
    let claimed = events
        .iter()
        .find(|e| e.verb == EventVerb::Claimed)
        .unwrap();
    assert_eq!(fx.store.event_machine(&claimed.id).unwrap().as_str(), "mac");
    assert_eq!(expired.before.as_ref().unwrap()["claim"]["agent"], "mac:a");
    let p = expired.task.as_ref().unwrap().position;
    assert_eq!((p.task_rev.get(), p.seq), (3, 0));
}

#[tokio::test]
async fn the_reaper_returns_what_it_ended_in_task_id_order_and_bumps_each_rev() {
    let fx = Fx::new().await;
    let titles: Vec<String> = (1..=11).map(|n| format!("t{n}")).collect();
    let titles: Vec<&str> = titles.iter().map(String::as_str).collect();
    fx.tasks(&titles).await;
    // Claimed from the last to the first, so neither claim order nor text order
    // (`pj-10` < `pj-9`) is id order.
    for n in [11, 10, 9, 2, 1] {
        let _ = fx.claim("mac:a", &format!("pj-{n}"), 60).await.unwrap();
    }
    let revs = futures_revs(&fx, &["pj-1", "pj-2", "pj-9", "pj-10", "pj-11"]).await;
    fx.advance(60);
    let ended = fx.store.expire_leases(fx.now()).await.unwrap();
    assert_eq!(
        ended.iter().map(|e| e.task.to_string()).collect::<Vec<_>>(),
        ["pj-1", "pj-2", "pj-9", "pj-10", "pj-11"]
    );
    assert!(ended.iter().all(|e| e.holder == agent("mac:a")));
    let after = futures_revs(&fx, &["pj-1", "pj-2", "pj-9", "pj-10", "pj-11"]).await;
    assert_eq!(after, revs.iter().map(|r| r + 1).collect::<Vec<_>>());
}

#[tokio::test]
async fn the_reaper_skips_a_lease_renewed_since_and_ends_each_task_in_its_own_commit() {
    let fx = Fx::new().await;
    fx.tasks(&["a", "b", "c"]).await;
    let _ = fx.claim("mac:a", "pj-1", 60).await.unwrap();
    let kept = fx.claim("mac:b", "pj-2", 60).await.unwrap();
    let _ = fx.claim("mac:c", "pj-3", 60).await.unwrap();
    fx.advance(30);
    let _ = fx.renew("mac:b", "pj-2", &kept.token, 600).await.unwrap();
    fx.advance(30);
    let before = fx
        .store
        .changes_since(Versionstamp::ZERO, many())
        .await
        .unwrap()
        .len();
    let ended = fx.store.expire_leases(fx.now()).await.unwrap();
    let who: Vec<_> = ended.iter().map(|e| e.task.to_string()).collect();
    assert_eq!(who, ["pj-1", "pj-3"], "in id order");
    let feed = fx
        .store
        .changes_since(Versionstamp::ZERO, many())
        .await
        .unwrap();
    assert_eq!(feed.len(), before + 2, "one commit per task");
    assert_eq!(fx.get("pj-2").await.status(), Status::InProgress);
}

#[tokio::test]
async fn expire_all_ends_every_claim_live_leases_too_in_one_commit() {
    let fx = Fx::new().await;
    fx.tasks(&["live", "lapsed", "unheld", "closed"]).await;
    let live = fx.claim("mac:a", "pj-1", 3600).await.unwrap();
    let _ = fx.claim("mac:b", "pj-2", 10).await.unwrap();
    fx.close("mac:a", "pj-4", Credential::NoToken, Outcome::Wontfix, None)
        .await
        .unwrap();
    fx.advance(60);
    let before = fx
        .store
        .changes_since(Versionstamp::ZERO, many())
        .await
        .unwrap();
    let revs: Vec<_> = futures_revs(&fx, &["pj-3", "pj-4"]).await;
    let ended = fx.store.expire_all(fx.now()).await.unwrap();
    let ended: Vec<_> = ended
        .iter()
        .map(|e| (e.task.to_string(), e.holder.to_string()))
        .collect();
    assert_eq!(
        ended,
        [
            ("pj-1".to_owned(), "mac:a".to_owned()),
            ("pj-2".to_owned(), "mac:b".to_owned())
        ]
    );
    let after = fx
        .store
        .changes_since(Versionstamp::ZERO, many())
        .await
        .unwrap();
    assert_eq!(after.len(), before.len() + 1, "one transaction, one commit");
    let commit = after.last().unwrap();
    assert_eq!(commit.entries.len(), 2);
    for e in &commit.entries {
        assert_eq!(e.verb, EventVerb::Expired);
        assert_eq!(e.actor, Actor::System(SystemActor::Admin));
        assert_eq!(e.at, fx.now());
        assert_eq!(fx.store.event_machine(&e.id).unwrap().as_str(), "musterd");
    }
    assert_eq!(
        futures_revs(&fx, &["pj-3", "pj-4"]).await,
        revs,
        "unheld tasks aren't written"
    );
    let one = fx.get("pj-1").await;
    assert_eq!(one.status(), Status::Open);
    assert_eq!(one.claim_epoch(), live.epoch);
    assert_eq!(
        one.last_claim().unwrap().ended,
        muster_core::ClaimEnd::Expired
    );
    // Ended as expired, so a worker still alive revives its claim by renewing...
    let r = fx.renew("mac:a", "pj-1", &live.token, 600).await.unwrap();
    assert_eq!(r.mode, RenewMode::Revived);
    // ...and nobody holds anything, so a second run ends only what was revived since.
    assert_eq!(fx.store.expire_all(fx.now()).await.unwrap().len(), 1);
    assert_eq!(fx.store.expire_all(fx.now()).await.unwrap().len(), 0);
}

async fn futures_revs(fx: &Fx, tasks: &[&str]) -> Vec<u32> {
    let mut v = Vec::new();
    for t in tasks {
        v.push(fx.get(t).await.rev.get());
    }
    v
}

#[tokio::test]
async fn expire_all_with_nothing_held_writes_nothing() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let before = fx
        .store
        .changes_since(Versionstamp::ZERO, many())
        .await
        .unwrap();
    assert_eq!(fx.store.expire_all(fx.now()).await.unwrap().len(), 0);
    assert_eq!(
        fx.store
            .changes_since(Versionstamp::ZERO, many())
            .await
            .unwrap(),
        before
    );
}

#[tokio::test]
async fn a_task_claimed_by_a_new_agent_after_expire_all_stays_claimed() {
    let fx = Fx::new().await;
    fx.tasks(&["t"]).await;
    let old = fx.claim("mac:a", "pj-1", 600).await.unwrap();
    fx.store.expire_all(fx.now()).await.unwrap();
    let new = fx.claim("mac:b", "pj-1", 600).await.unwrap();
    assert_eq!(new.mode, ClaimMode::Fresh);
    assert_eq!(new.epoch.get(), 2);
    // The old holder's renewal now loses: nobody could revive over a new claim.
    let err = fx.renew("mac:a", "pj-1", &old.token, 60).await.unwrap_err();
    assert!(
        matches!(err, StoreError::LeaseLost(LeaseLost::HeldByAnother)),
        "{err}"
    );
}

// ---------------------------------------------------------------------------------
// The change feed
// ---------------------------------------------------------------------------------

#[tokio::test]
async fn every_commit_gets_a_stamp_above_the_last_even_when_the_clock_stands_still_or_steps_back() {
    let fx = Fx::new().await;
    fx.tasks(&["a", "b", "c"]).await;
    fx.clock.set(t0() - secs(3600));
    fx.tasks(&["d"]).await;
    let feed = fx
        .store
        .changes_since(Versionstamp::ZERO, many())
        .await
        .unwrap();
    assert_eq!(feed.len(), 4);
    let stamps: Vec<_> = feed.iter().map(|c| c.versionstamp).collect();
    assert!(stamps.windows(2).all(|w| w[0] < w[1]), "{stamps:?}");
    // Stamps are the wall clock: the first is in t0's millisecond.
    assert_eq!(
        stamps[0].unix_millis(),
        u64::try_from(t0().as_millisecond()).unwrap()
    );
    // Writes that touch no task (a project) are not in the feed.
    let _ = fresh(
        fx.store
            .create_project(&fx.ctx("mac:a"), key("other"), name("Other"), &rsp)
            .await
            .unwrap(),
    );
    assert_eq!(
        fx.store
            .changes_since(Versionstamp::ZERO, many())
            .await
            .unwrap()
            .len(),
        4
    );
}

#[tokio::test]
async fn changes_since_includes_its_start_orders_by_stamp_and_limits_commits() {
    let fx = Fx::new().await;
    fx.tasks(&["a", "b", "c", "d"]).await;
    fx.advance(1);
    // One commit with six events: the create, each link's event about both ends, and the place.
    let mut sub = new_task("with edges");
    sub.blocks = vec![id("pj-1")];
    sub.parent = Some(id("pj-2"));
    fx.create("mac:a", sub).await.unwrap();
    let all = fx
        .store
        .changes_since(Versionstamp::ZERO, many())
        .await
        .unwrap();
    assert_eq!(all.len(), 5);
    assert_eq!(
        all[4].entries.iter().map(|e| e.verb).collect::<Vec<_>>(),
        [
            EventVerb::Created,
            EventVerb::Linked,
            EventVerb::Linked,
            EventVerb::Linked,
            EventVerb::Linked,
            EventVerb::Placed
        ]
    );
    let from = all[2].versionstamp;
    let rest = fx.store.changes_since(from, many()).await.unwrap();
    assert_eq!(rest, all[2..], "SINCE includes its start");
    let past = from.next().unwrap();
    assert_eq!(
        fx.store.changes_since(past, many()).await.unwrap(),
        all[3..]
    );
    assert_eq!(
        fx.store
            .changes_since(Versionstamp::ZERO, NonZeroU32::new(2).unwrap())
            .await
            .unwrap(),
        all[..2]
    );
    // A write that changes a task and records no event (a lease extended) is a commit
    // with no entries; one that is refused is no commit.
    let g = fx.claim("mac:a", "pj-3", 60).await.unwrap();
    let _ = fx.renew("mac:a", "pj-3", &g.token, 60).await.unwrap();
    assert!(fx.claim("mac:b", "pj-3", 60).await.is_err());
    let feed = fx
        .store
        .changes_since(Versionstamp::ZERO, many())
        .await
        .unwrap();
    assert_eq!(feed.len(), 7);
    assert_eq!(feed[6].entries.len(), 0);
}

#[tokio::test]
async fn the_limit_is_capped_at_a_thousand_commits() {
    let fx = Fx::new().await;
    for _ in 0..1005 {
        fx.create("mac:a", new_task("t")).await.unwrap();
    }
    let got = fx
        .store
        .changes_since(Versionstamp::ZERO, NonZeroU32::new(u32::MAX).unwrap())
        .await
        .unwrap();
    assert_eq!(got.len(), 1000);
}

#[tokio::test]
async fn deferrals_ended_finds_open_tasks_whose_own_or_parents_deferral_ended_in_the_window() {
    let fx = Fx::new().await;
    fx.tasks(&["own", "parent", "child", "later", "closed"])
        .await;
    fx.link("mac:a", LinkKind::ParentOf, "pj-2", "pj-3")
        .await
        .unwrap();
    let defer = |task: &'static str, secs_from_now: i64| {
        let ctx = fx.ctx("mac:a");
        let store = &fx.store;
        let until = t0() + secs(secs_from_now);
        async move {
            store
                .defer(&ctx, &id(task), Some(until), &rsp)
                .await
                .unwrap()
        }
    };
    let _ = defer("pj-1", 10).await;
    let _ = defer("pj-2", 20).await;
    let _ = defer("pj-4", 100).await;
    let _ = defer("pj-5", 15).await;
    fx.close("mac:a", "pj-5", Credential::NoToken, Outcome::Wontfix, None)
        .await
        .unwrap();
    let ended = |a: i64, b: i64| {
        let store = &fx.store;
        async move {
            store
                .deferrals_ended(t0() + secs(a), t0() + secs(b))
                .await
                .unwrap()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(ended(0, 30).await, ["pj-1", "pj-2", "pj-3"]);
    assert_eq!(
        ended(10, 30).await,
        ["pj-2", "pj-3"],
        "the window is (after, until]"
    );
    assert_eq!(ended(0, 10).await, ["pj-1"], "...and includes until");
    assert_eq!(ended(20, 99).await.len(), 0);
    assert_eq!(ended(99, 100).await, ["pj-4"]);
}

// ---------------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------------

#[tokio::test]
async fn every_read_of_an_unknown_project_is_not_found_not_an_empty_list() {
    let fx = Fx::new().await;
    fx.tasks(&["relay"]).await;
    let typo = key("pjj");
    let missing =
        |e: StoreError| matches!(&e, StoreError::NotFound(Missing::Project(p)) if *p == typo);
    let ready = ReadyQuery {
        project: Some(typo.clone()),
        ..query()
    };
    assert!(missing(fx.store.ready(&ready, fx.now()).await.unwrap_err()));
    let filter = TaskFilter {
        project: Some(typo.clone()),
        ..TaskFilter::default()
    };
    assert!(missing(fx.store.tasks(&filter).await.unwrap_err()));
    let text = SearchText::new("relay").unwrap();
    assert!(missing(
        fx.store
            .search(Some(&typo), &text, many())
            .await
            .unwrap_err()
    ));
    assert!(missing(fx.store.project(&typo).await.unwrap_err()));
    let err = fx.claim_next("mac:a", ready.clone()).await.unwrap_err();
    assert!(missing(err));
    // A known project with nothing to show is an empty list, and a claim of its next
    // task finds no ready task.
    let empty = fx
        .store
        .create_project(&fx.ctx("mac:a"), key("empty"), name("Empty"), &rsp)
        .await
        .unwrap();
    let _ = fresh(empty);
    let ready = ReadyQuery {
        project: Some(key("empty")),
        ..query()
    };
    assert_eq!(fx.store.ready(&ready, fx.now()).await.unwrap(), []);
    let filter = TaskFilter {
        project: Some(key("empty")),
        ..TaskFilter::default()
    };
    assert_eq!(fx.store.tasks(&filter).await.unwrap(), []);
    assert_eq!(
        fx.store
            .search(Some(&key("empty")), &text, many())
            .await
            .unwrap(),
        []
    );
    assert!(matches!(
        fx.claim_next("mac:a", ready).await.unwrap_err(),
        StoreError::NotFound(Missing::ReadyTask)
    ));
}

#[tokio::test]
async fn tasks_lists_in_id_order_through_the_filters() {
    let fx = Fx::new().await;
    let _ = fresh(
        fx.store
            .create_project(&fx.ctx("mac:a"), key("aaa"), name("A"), &rsp)
            .await
            .unwrap(),
    );
    // Numbers across digit boundaries, so a text sort would put 10 before 9.
    for i in 0..11 {
        let mut t = new_task("t");
        t.labels = if i % 2 == 0 {
            labels(&["even"])
        } else {
            BTreeSet::new()
        };
        fx.create("mac:a", t).await.unwrap();
    }
    let mut other = new_task("in aaa");
    other.project = key("aaa");
    fx.create("mac:a", other).await.unwrap();
    let _ = fx.claim("mac:w", "pj-10", 60).await.unwrap();
    fx.close("mac:a", "pj-2", Credential::NoToken, Outcome::Wontfix, None)
        .await
        .unwrap();
    let list = |f: TaskFilter| {
        let store = &fx.store;
        async move {
            store
                .tasks(&f)
                .await
                .unwrap()
                .iter()
                .map(|t| t.id.to_string())
                .collect::<Vec<_>>()
        }
    };
    let everything = list(TaskFilter::default()).await;
    assert_eq!(everything[0], "aaa-1");
    assert_eq!(&everything[9..12], ["pj-9", "pj-10", "pj-11"]);
    let pj = list(TaskFilter {
        project: Some(key("pj")),
        ..TaskFilter::default()
    })
    .await;
    assert_eq!(pj.len(), 11);
    let closed_or_progress = list(TaskFilter {
        statuses: BTreeSet::from([Status::Closed, Status::InProgress]),
        ..TaskFilter::default()
    })
    .await;
    assert_eq!(closed_or_progress, ["pj-2", "pj-10"]);
    let even = list(TaskFilter {
        labels: labels(&["even"]),
        ..TaskFilter::default()
    })
    .await;
    assert_eq!(even.len(), 6);
    let mine = list(TaskFilter {
        claimed_by: Some(agent("mac:w")),
        ..TaskFilter::default()
    })
    .await;
    assert_eq!(mine, ["pj-10"]);
    let err = fx.store.task(&id("pj-99")).await.unwrap_err();
    assert!(matches!(err, StoreError::NotFound(Missing::Task(_))));
}

#[tokio::test]
async fn ready_lists_what_a_claim_could_take_by_priority_then_age_up_to_the_limit() {
    let fx = Fx::new().await;
    let mut p3 = new_task("p3");
    p3.priority = Priority::try_from(3).unwrap();
    fx.create("mac:a", p3).await.unwrap();
    fx.advance(1);
    let mut p1 = new_task("p1 old");
    p1.priority = Priority::try_from(1).unwrap();
    fx.create("mac:a", p1.clone()).await.unwrap();
    fx.advance(1);
    fx.create("mac:a", p1).await.unwrap();
    fx.tasks(&["blocker", "blocked"]).await;
    fx.link("mac:a", LinkKind::Blocks, "pj-4", "pj-5")
        .await
        .unwrap();
    let ids = |q: ReadyQuery| {
        let store = &fx.store;
        let now = fx.now();
        async move {
            store
                .ready(&q, now)
                .await
                .unwrap()
                .iter()
                .map(|t| t.id.to_string())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(ids(query()).await, ["pj-2", "pj-3", "pj-4", "pj-1"]);
    assert_eq!(
        ids(ReadyQuery {
            limit: NonZeroU32::new(2).unwrap(),
            ..query()
        })
        .await,
        ["pj-2", "pj-3"]
    );
    // A held task isn't ready; once its lease has run out it is, to be taken over.
    let _ = fx.claim("mac:a", "pj-2", 60).await.unwrap();
    assert_eq!(ids(query()).await, ["pj-3", "pj-4", "pj-1"]);
    fx.advance(60);
    assert_eq!(ids(query()).await, ["pj-2", "pj-3", "pj-4", "pj-1"]);
}

/// A task with a title and a body.
fn mk(title: &str, body: &str) -> NewTask {
    let mut t = new_task(title);
    t.body = body.into();
    t
}

async fn note(fx: &Fx, task: &str, body: &str) {
    let _ = fresh(
        fx.store
            .add_note(
                &fx.ctx("mac:a"),
                &id(task),
                NoteKind::Finding,
                body.into(),
                None,
                &rsp,
            )
            .await
            .unwrap(),
    );
}

/// The hits for `text` as `(task, where it matched)`.
async fn found(fx: &Fx, text: &str) -> Vec<(String, Vec<SearchField>)> {
    let text = SearchText::new(text).unwrap();
    fx.store
        .search(None, &text, many())
        .await
        .unwrap()
        .into_iter()
        .map(|h| (h.task.to_string(), h.matched.into_iter().collect()))
        .collect()
}

#[tokio::test]
async fn search_finds_a_task_whose_words_are_split_between_its_fields() {
    use SearchField::{Body, Notes, Title};
    let fx = Fx::new().await;
    // The review's case (Q4): "relay" in the title, "outage" in the body.
    fx.create("mac:a", mk("Relay restart", "after the outage"))
        .await
        .unwrap(); // 1
    fx.create("mac:a", mk("Relay restart", "after the upgrade"))
        .await
        .unwrap(); // 2: one word only
    fx.create("mac:a", mk("Relay restart", "")).await.unwrap(); // 3: one word, and a note
    note(&fx, "pj-3", "there was an outage").await;
    fx.create("mac:a", mk("Disk", "the relay was slow"))
        .await
        .unwrap(); // 4: words in the body and in two notes
    note(&fx, "pj-4", "an outage").await;
    note(&fx, "pj-4", "unrelated").await;
    fx.create("mac:a", mk("Relay outage", "")).await.unwrap(); // 5: both in the title
    fx.create("mac:a", mk("Quiet", "nothing")).await.unwrap(); // 6
    note(&fx, "pj-6", "the relay").await; // only one word, in a note
    note(&fx, "pj-6", "the outage").await; // the other, in another note

    let got = found(&fx, "relay outage").await;
    let mut ids: Vec<_> = got.iter().map(|(t, _)| t.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["pj-1", "pj-3", "pj-4", "pj-5", "pj-6"]);
    let matched = |task: &str| got.iter().find(|(t, _)| t == task).unwrap().1.clone();
    assert_eq!(matched("pj-1"), [Title, Body]);
    assert_eq!(matched("pj-3"), [Title, Notes]);
    assert_eq!(matched("pj-4"), [Body, Notes]);
    assert_eq!(matched("pj-5"), [Title]);
    assert_eq!(matched("pj-6"), [Notes]);

    // The order of the words, their case, a plural and a repeated word change nothing.
    for same in [
        "outage relay",
        "RELAY   Outage",
        "relays outages",
        "relay outage relay",
    ] {
        let mut again: Vec<_> = found(&fx, same).await.into_iter().map(|h| h.0).collect();
        again.sort_unstable();
        assert_eq!(again, ids, "{same}");
    }
    // A word nowhere in the task is no hit, whatever else it has.
    assert_eq!(found(&fx, "relay outage missing").await, []);
    // One word: every task that has it, wherever.
    assert_eq!(found(&fx, "outage").await.len(), 6 - 1);
}

#[tokio::test]
async fn search_ranks_by_the_sum_over_words_and_fields_then_by_id() {
    use SearchField::{Body, Title};
    let fx = Fx::new().await;
    fx.create("mac:a", mk("relay", "")).await.unwrap(); // 1
    fx.create("mac:a", mk("relay", "")).await.unwrap(); // 2: ties with 1
    fx.create("mac:a", mk("relay", "relay relay and other words here"))
        .await
        .unwrap(); // 3: two fields
    fx.create("mac:a", mk("other", "relay")).await.unwrap(); // 4: one short field
    fx.create("mac:a", mk("other", "nothing")).await.unwrap(); // 5: no hit
    let got = found(&fx, "relay").await;
    // A word in two fields scores in both; equal scores go by id; the limit applies
    // after the ranking. Which of the one-field hits ranks first is an approximation.
    assert_eq!(got[0], ("pj-3".to_owned(), vec![Title, Body]));
    let rest: Vec<_> = got[1..].iter().map(|h| h.0.as_str()).collect();
    assert_eq!(rest.len(), 3);
    let (a, b) = (
        rest.iter().position(|t| *t == "pj-1").unwrap(),
        rest.iter().position(|t| *t == "pj-2").unwrap(),
    );
    assert!(a < b, "a tie goes by id: {rest:?}");
    let text = SearchText::new("relay").unwrap();
    let top = fx.store.search(None, &text, one()).await.unwrap();
    assert_eq!(top.len(), 1);
    assert_eq!(top[0].task, id("pj-3"));
}

#[tokio::test]
async fn search_is_limited_to_a_project() {
    let fx = Fx::new().await;
    fx.create("mac:a", mk("relay packets", "")).await.unwrap();
    let other = fx
        .store
        .create_project(&fx.ctx("mac:a"), key("elsewhere"), name("Elsewhere"), &rsp)
        .await
        .unwrap();
    let _ = fresh(other);
    let text = SearchText::new("relay packets").unwrap();
    assert_eq!(fx.store.search(None, &text, many()).await.unwrap().len(), 1);
    let none = fx
        .store
        .search(Some(&key("elsewhere")), &text, many())
        .await
        .unwrap();
    assert_eq!(none, []);
}

#[tokio::test]
async fn text_with_no_word_is_refused_and_a_punctuation_word_among_words_is_dropped() {
    use SearchField::Title;
    let fx = Fx::new().await;
    fx.create("mac:a", mk("relay packets", "")).await.unwrap();
    fx.create("mac:a", mk("other", "")).await.unwrap();
    // Text with no letter or digit has no word to look for: it never reaches the store.
    for text in ["?! --", "?!", "..."] {
        assert_eq!(
            SearchText::new(text),
            Err(SearchTextError::NoWord),
            "{text:?}"
        );
    }
    // A word of punctuation among real words is dropped by the store, so
    // the real words alone decide: it neither matches everything nor nothing.
    let relay = vec![("pj-1".to_owned(), vec![Title])];
    for text in [
        "relay",
        "relay ?!",
        "?! relay",
        "relay -- ?! packets",
        "\"relay\"",
        "(relay)",
    ] {
        assert_eq!(found(&fx, text).await, relay, "{text:?}");
    }
    assert_eq!(found(&fx, "relay ?! nonsense").await, []);
}

#[tokio::test]
async fn stopwords_are_neither_searched_for_nor_found_and_text_of_only_them_is_refused() {
    use SearchField::{Body, Title};
    let fx = Fx::new().await;
    fx.create("mac:a", mk("Relay restart", "after the outage"))
        .await
        .unwrap();
    fx.create("mac:a", mk("other", "the end")).await.unwrap();
    // A stopword among real words is dropped, so the real words alone decide.
    let both = vec![("pj-1".to_owned(), vec![Title, Body])];
    for text in [
        "relay outage",
        "the relay in the outage",
        "Relay, THE outage!",
    ] {
        assert_eq!(found(&fx, text).await, both, "{text:?}");
    }
    // A stopword is in neither task's terms, so it doesn't make "other" a hit.
    assert_eq!(
        found(&fx, "the end").await,
        [("pj-2".to_owned(), vec![Body])]
    );
    // Text of stopwords alone never reaches the store.
    for text in ["the", "In the", "(a)"] {
        assert_eq!(
            SearchText::new(text),
            Err(SearchTextError::OnlyStopwords),
            "{text:?}"
        );
    }
}

#[tokio::test]
async fn events_come_back_in_commit_order_whatever_order_they_were_written_in() {
    let fx = Fx::new().await;
    fx.tasks(&["t", "u"]).await;
    let g = fx.claim("mac:a", "pj-1", 60).await.unwrap();
    // Other tasks' commits interleave; the task's own order is by revision, then place.
    let _ = fx.claim("mac:a", "pj-2", 60).await.unwrap();
    let _ = fx.renew("mac:a", "pj-1", &g.token, 60).await.unwrap();
    fx.release("mac:a", "pj-1", &g.token, Some("note"))
        .await
        .unwrap();
    let events = fx.store.events(&id("pj-1")).await.unwrap();
    let positions: Vec<_> = events
        .iter()
        .map(|e| e.task.as_ref().unwrap().position)
        .collect();
    assert!(positions.windows(2).all(|w| w[0] < w[1]), "{positions:?}");
    // The revision skips the renewal's, which wrote no event.
    let revs: Vec<_> = positions.iter().map(|p| p.task_rev.get()).collect();
    assert_eq!(revs, [1, 2, 4, 4]);
    let err = fx.store.events(&id("pj-9")).await.unwrap_err();
    assert!(matches!(err, StoreError::NotFound(_)));
}

// ---------------------------------------------------------------------------------
// Projects, subscriptions, agents, status
// ---------------------------------------------------------------------------------

#[tokio::test]
async fn projects_are_created_once_and_map_repositories() {
    let fx = Fx::new().await;
    let err = fx
        .store
        .create_project(&fx.ctx("mac:a"), key("pj"), name("again"), &rsp)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::ProjectExists(k) if k == key("pj")));
    let remote = RepoMatch::Remote {
        url: "git@example.com:a/b.git".parse().unwrap(),
    };
    let path = RepoMatch::Path {
        machine: "mac".parse().unwrap(),
        path: "/work/b".into(),
    };
    assert!(matches!(
        fx.store.project_for_repo(&remote).await,
        Err(StoreError::NotFound(Missing::RepoProject))
    ));
    for repo in [remote.clone(), path.clone(), remote.clone()] {
        let w = fx
            .store
            .map_repo(&fx.ctx("mac:a"), &key("pj"), repo, &rsp)
            .await
            .unwrap();
        let _ = fresh(w);
    }
    let project = fx.store.project(&key("pj")).await.unwrap();
    assert_eq!(
        project.repos,
        [remote.clone(), path.clone()],
        "a repeat adds nothing"
    );
    assert_eq!(
        fx.store.project_for_repo(&path).await.unwrap().key,
        key("pj")
    );
    assert_eq!(fx.store.projects().await.unwrap().len(), 1);
    let err = fx
        .store
        .map_repo(&fx.ctx("mac:a"), &key("nope"), remote, &rsp)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::NotFound(Missing::Project(_))));
    assert!(matches!(
        fx.store.project(&key("nope")).await,
        Err(StoreError::NotFound(Missing::Project(_)))
    ));
}

/// A second project, `other`, beside the fixture's `pj`.
async fn with_other(fx: &Fx) {
    let w = fx
        .store
        .create_project(&fx.ctx("mac:setup"), key("other"), name("Other"), &rsp)
        .await
        .unwrap();
    let _ = fresh(w);
}

fn remote(url: &str) -> RepoMatch {
    RepoMatch::Remote {
        url: url.parse().unwrap(),
    }
}

fn path(machine: &str, path: &str) -> RepoMatch {
    RepoMatch::Path {
        machine: machine.parse().unwrap(),
        path: path.into(),
    }
}

async fn project_of(fx: &Fx, repo: RepoMatch) -> StoreResult<Project> {
    fx.store.project_for_repo(&repo).await
}

async fn project_at(fx: &Fx, machine: &str, p: &str) -> StoreResult<Project> {
    project_of(fx, path(machine, p)).await
}

async fn map(fx: &Fx, project: &str, repo: RepoMatch) -> StoreResult<Project> {
    Ok(fresh(
        fx.store
            .map_repo(&fx.ctx("mac:a"), &key(project), repo, &rsp)
            .await?,
    ))
}

#[tokio::test]
async fn a_remote_maps_to_one_project() {
    let fx = Fx::new().await;
    with_other(&fx).await;
    map(&fx, "pj", remote("git@github.com:Org/Repo.git"))
        .await
        .unwrap();
    // Another project can't map the same remote, however it is spelled: the refusal
    // names the project that holds it, and nothing is written.
    for url in [
        "git@github.com:Org/Repo.git",
        "https://github.com/Org/Repo",
        "ssh://git@github.com:22/Org/Repo.git",
        // GitHub ignores case in the host and in the path.
        "https://GitHub.com/org/repo",
        "git@github.com:ORG/REPO",
    ] {
        let err = map(&fx, "other", remote(url)).await.unwrap_err();
        assert!(
            matches!(&err, StoreError::RepoMapped(holder) if *holder == key("pj")),
            "{url}: {err}"
        );
        assert_eq!(err.exit_code(), muster_core::ExitCode::BadInput);
    }
    let other = fx.store.project(&key("other")).await.unwrap();
    assert_eq!(other.repos, Vec::<RepoMatch>::new());
    // The same project may map it again, in another spelling, and gains nothing.
    let again = map(&fx, "pj", remote("https://github.com/org/repo.git"))
        .await
        .unwrap();
    assert_eq!(again.repos, [remote("git@github.com:Org/Repo.git")]);
    // A different repository is another matter.
    map(&fx, "other", remote("git@github.com:Org/Other.git"))
        .await
        .unwrap();
    // The lookup follows the same rule.
    let found = fx
        .store
        .project_for_repo(&remote("https://GITHUB.com/ORG/repo"))
        .await
        .unwrap();
    assert_eq!(found.key, key("pj"));
}

#[tokio::test]
async fn a_remote_on_a_case_sensitive_host_keeps_the_case_of_its_path() {
    let fx = Fx::new().await;
    with_other(&fx).await;
    map(&fx, "pj", remote("git@git.example.com:Org/Repo.git"))
        .await
        .unwrap();
    // A self-hosted server may tell `Org/Repo` and `org/repo` apart, so both can be
    // mapped, each to its project; the host's case alone is no difference.
    map(&fx, "other", remote("https://git.example.com/org/repo"))
        .await
        .unwrap();
    let err = map(&fx, "other", remote("https://GIT.example.com/Org/Repo"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::RepoMapped(holder) if holder == key("pj")));
    assert_eq!(
        project_of(&fx, remote("https://git.example.com/org/repo"))
            .await
            .unwrap()
            .key,
        key("other")
    );
    assert_eq!(
        project_of(&fx, remote("https://git.example.com/Org/Repo"))
            .await
            .unwrap()
            .key,
        key("pj")
    );
    assert!(matches!(
        project_of(&fx, remote("https://git.example.com/ORG/REPO")).await,
        Err(StoreError::NotFound(Missing::RepoProject))
    ));
}

#[tokio::test]
async fn a_path_maps_to_one_project_per_machine() {
    let fx = Fx::new().await;
    with_other(&fx).await;
    map(&fx, "pj", path("mac", "/work/b")).await.unwrap();
    let err = map(&fx, "other", path("mac", "/work/b")).await.unwrap_err();
    assert!(matches!(err, StoreError::RepoMapped(holder) if holder == key("pj")));
    // Another machine's path, and a path that differs in case, are other paths.
    map(&fx, "other", path("debian", "/work/b")).await.unwrap();
    map(&fx, "other", path("mac", "/work/B")).await.unwrap();
    assert_eq!(
        project_at(&fx, "mac", "/work/b").await.unwrap().key,
        key("pj")
    );
    assert_eq!(
        project_at(&fx, "debian", "/work/b").await.unwrap().key,
        key("other")
    );
    assert_eq!(
        project_at(&fx, "mac", "/work/B").await.unwrap().key,
        key("other")
    );
    // A refused mapping leaves nothing in the project that asked.
    let other = fx.store.project(&key("other")).await.unwrap();
    assert_eq!(
        other.repos,
        [path("debian", "/work/b"), path("mac", "/work/B")]
    );
}

#[tokio::test]
async fn subscriptions_are_one_per_agent_and_project_and_lapse() {
    let fx = Fx::new().await;
    let sub = |project: Option<&str>, expires: Option<i64>, notices: &[NoticeKind]| Subscription {
        agent: agent("mac:watcher"),
        project: project.map(key),
        notices: notices.iter().copied().collect(),
        expires_at: expires.map(|s| t0() + secs(s)),
    };
    let put = |s: Subscription| {
        let ctx = fx.ctx("mac:watcher");
        let store = &fx.store;
        async move { store.subscribe(&ctx, s, &rsp).await }
    };
    let _ = fresh(put(sub(None, None, &[NoticeKind::Ready])).await.unwrap());
    let _ = fresh(
        put(sub(Some("pj"), Some(100), &[NoticeKind::Closed]))
            .await
            .unwrap(),
    );
    // The same agent and project replaces.
    let _ = fresh(
        put(sub(Some("pj"), Some(100), &[NoticeKind::Blocked]))
            .await
            .unwrap(),
    );
    let err = put(sub(Some("nope"), None, &[])).await.unwrap_err();
    assert!(matches!(err, StoreError::NotFound(Missing::Project(_))));
    let live = fx.store.subscriptions(t0()).await.unwrap();
    assert_eq!(live.len(), 2);
    assert!(
        live.iter()
            .any(|s| s.notices == BTreeSet::from([NoticeKind::Blocked]))
    );
    let later = fx.store.subscriptions(t0() + secs(100)).await.unwrap();
    assert_eq!(later.len(), 1, "lapsed at its instant");
    let w = fx
        .store
        .unsubscribe(&fx.ctx("mac:watcher"), &agent("mac:watcher"), None, &rsp)
        .await
        .unwrap();
    let () = fresh(w);
    assert_eq!(fx.store.subscriptions(t0()).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_subscription_is_extended_while_it_is_live_and_made_when_it_isnt() {
    let fx = Fx::new().await;
    let sub = |notices: &[NoticeKind], expires_at| Subscription {
        agent: agent("mac:watcher"),
        project: Some(key("pj")),
        notices: notices.iter().copied().collect(),
        expires_at,
    };
    let add = |project: Option<&'static str>, kind: NoticeKind| {
        let ctx = fx.ctx("mac:watcher");
        let store = &fx.store;
        async move {
            let project = project.map(key);
            store
                .extend_subscription(&ctx, project.as_ref(), [kind].into(), &rsp)
                .await
        }
    };
    let made = fresh(add(Some("pj"), NoticeKind::Ready).await.unwrap());
    assert_eq!(made, sub(&[NoticeKind::Ready], None));
    let end = Some(t0() + secs(100));
    let _ = fx
        .store
        .subscribe(
            &fx.ctx("mac:watcher"),
            sub(&[NoticeKind::Health], end),
            &rsp,
        )
        .await
        .unwrap();
    let whole = fresh(add(Some("pj"), NoticeKind::Step).await.unwrap());
    assert_eq!(whole, sub(&[NoticeKind::Health, NoticeKind::Step], end));
    assert_eq!(fx.store.subscriptions(t0()).await.unwrap(), [whole]);
    // Every project's is another subscription, and a missing project's is none.
    let every = fresh(add(None, NoticeKind::Closed).await.unwrap());
    assert_eq!(every.project, None);
    let err = add(Some("nope"), NoticeKind::Closed).await.unwrap_err();
    assert!(matches!(err, StoreError::NotFound(Missing::Project(_))));
    assert_eq!(fx.store.subscriptions(t0()).await.unwrap().len(), 2);
}

/// A notice to `who` about task `task` from `source`.
fn notice(who: &str, kind: NoticeKind, task: &str, source: &str) -> NewNotice {
    NewNotice {
        agent: agent(who),
        kind,
        task: Some(id(task)),
        event: None,
        source: source.into(),
        created_at: t0(),
        detail: None,
        health: None,
    }
}

/// A `health` notice to `who`: no task, and its change.
fn health(who: &str, source: &str) -> NewNotice {
    NewNotice {
        agent: agent(who),
        kind: NoticeKind::Health,
        task: None,
        event: None,
        source: source.into(),
        created_at: t0(),
        detail: None,
        health: Some(HealthChange {
            check: "notifier_lag".into(),
            level: HealthLevel::Warn,
            was: HealthLevel::Ok,
            detail: "p95 22 s (120 notices)".into(),
        }),
    }
}

fn numbers(notices: &[muster_core::Notice]) -> Vec<u64> {
    notices.iter().map(|n| n.number.get()).collect()
}

fn page(who: &str, after: Option<u64>, limit: u32) -> InboxQuery {
    InboxQuery {
        agent: agent(who),
        after: after.map(NoticeNumber::new),
        limit: NonZeroU32::new(limit).unwrap(),
    }
}

#[tokio::test]
async fn notices_are_numbered_in_order_and_written_once() {
    let fx = Fx::new().await;
    let first = fx
        .store
        .write_notices(vec![
            notice(
                "mac:w1",
                NoticeKind::LeaseExpiring,
                "pj-1",
                "2026-11-24T00:05:00Z",
            ),
            notice("mac:boss", NoticeKind::Ready, "pj-2", "ev1"),
            notice("mac:w1", NoticeKind::NoteAdded, "pj-1", "ev2"),
        ])
        .await
        .unwrap();
    // One counter for every inbox, in the order given.
    assert_eq!(numbers(&first), [1, 2, 3]);
    assert_eq!(first[1].agent, agent("mac:boss"));
    // The overlap re-reading the same changes writes nothing; a repeat inside one batch is
    // written once; what differs in recipient, kind, task or source is new.
    let again = fx
        .store
        .write_notices(vec![
            notice(
                "mac:w1",
                NoticeKind::LeaseExpiring,
                "pj-1",
                "2026-11-24T00:05:00Z",
            ),
            notice("mac:boss", NoticeKind::Ready, "pj-2", "ev1"),
            notice("mac:boss", NoticeKind::Closed, "pj-3", "ev3"),
            notice("mac:boss", NoticeKind::Closed, "pj-3", "ev3"),
            notice("mac:w2", NoticeKind::Ready, "pj-2", "ev1"),
            notice("mac:boss", NoticeKind::Blocked, "pj-2", "ev1"),
            notice("mac:boss", NoticeKind::Ready, "pj-4", "ev1"),
            // A lease renewed and left to run out again warns again.
            notice(
                "mac:w1",
                NoticeKind::LeaseExpiring,
                "pj-1",
                "2026-11-24T00:20:00Z",
            ),
        ])
        .await
        .unwrap();
    assert_eq!(numbers(&again), [4, 5, 6, 7, 8]);
    assert_eq!(
        again.iter().map(|n| n.kind).collect::<Vec<_>>(),
        [
            NoticeKind::Closed,
            NoticeKind::Ready,
            NoticeKind::Blocked,
            NoticeKind::Ready,
            NoticeKind::LeaseExpiring
        ]
    );
    // A health notice names no task, and is written once all the same, within a write and
    // across them; another source is another notice.
    let told = fx
        .store
        .write_notices(vec![
            health("mac:op", "notifier_lag@t1"),
            health("mac:op", "notifier_lag@t1"),
        ])
        .await
        .unwrap();
    assert_eq!(numbers(&told), [9]);
    assert!(told.iter().all(|n| n.task.is_none() && n.health.is_some()));
    let again = fx
        .store
        .write_notices(vec![
            health("mac:op", "notifier_lag@t1"),
            health("mac:op", "notifier_lag@t2"),
        ])
        .await
        .unwrap();
    assert_eq!(numbers(&again), [10]);
    // An empty batch writes nothing and takes no number.
    assert_eq!(
        numbers(&fx.store.write_notices(vec![]).await.unwrap()),
        Vec::<u64>::new()
    );
    let next = fx
        .store
        .write_notices(vec![notice("mac:w1", NoticeKind::TakenBack, "pj-1", "ev9")])
        .await
        .unwrap();
    assert_eq!(numbers(&next), [11]);
}

#[tokio::test]
async fn unread_notices_are_counted_up_to_a_limit() {
    let fx = Fx::new().await;
    let deep: AgentId = "mac:deep".parse().unwrap();
    fx.store
        .touch_agent(
            AgentReport {
                agent: &deep,
                kind: AgentKind::Claude,
                model: None,
                launcher: None,
                run: None,
                orchestrator: None,
            },
            Timestamp::UNIX_EPOCH,
        )
        .await
        .unwrap();
    let notices = (0..UNREAD_COUNTED + 5)
        .map(|i| notice("mac:deep", NoticeKind::Ready, "pj-1", &i.to_string()))
        .collect();
    let _ = fx.store.write_notices(notices).await.unwrap();
    let unread = fx.store.unread_inboxes().await.unwrap().unwrap();
    let counts: Vec<_> = unread.iter().map(|i| i.unread).collect();
    assert_eq!(counts, [u64::from(UNREAD_COUNTED)]);
}

#[tokio::test]
async fn a_notice_that_doesnt_fit_its_kind_writes_nothing_of_its_batch() {
    let fx = Fx::new().await;
    let mut untasked = notice("mac:w1", NoticeKind::Ready, "pj-1", "ev1");
    untasked.task = None;
    let err = fx
        .store
        .write_notices(vec![
            notice("mac:w1", NoticeKind::Closed, "pj-1", "ev1"),
            untasked,
        ])
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::Notice(NoticeShape::NoTask(NoticeKind::Ready))
        ),
        "{err}"
    );
    assert_eq!(err.exit_code(), muster_core::ExitCode::Internal);
    let inbox = fx.store.inbox(&page("mac:w1", None, 100)).await.unwrap();
    assert_eq!(numbers(&inbox.notices), Vec::<u64>::new());
    // And took no number.
    let written = fx
        .store
        .write_notices(vec![notice("mac:w1", NoticeKind::Closed, "pj-1", "ev1")])
        .await
        .unwrap();
    assert_eq!(numbers(&written), [1]);
}

#[tokio::test]
async fn an_inbox_is_one_agents_notices_oldest_first_a_page_at_a_time() {
    let fx = Fx::new().await;
    let batch = (1..=5)
        .flat_map(|n| {
            [
                notice("mac:w1", NoticeKind::NoteAdded, "pj-1", &format!("a{n}")),
                notice("mac:w2", NoticeKind::NoteAdded, "pj-1", &format!("b{n}")),
            ]
        })
        .collect();
    let _ = fx.store.write_notices(batch).await.unwrap();
    // `mac:w1` has the odd numbers. Nothing read yet: the whole inbox, in pages.
    let first = fx.store.inbox(&page("mac:w1", None, 2)).await.unwrap();
    assert_eq!(numbers(&first.notices), [1, 3]);
    assert_eq!(first.read, NoticeNumber::NONE);
    assert!(first.more);
    let second = fx.store.inbox(&page("mac:w1", Some(3), 2)).await.unwrap();
    assert_eq!(numbers(&second.notices), [5, 7]);
    assert!(second.more);
    let last = fx.store.inbox(&page("mac:w1", Some(7), 2)).await.unwrap();
    assert_eq!(numbers(&last.notices), [9]);
    assert!(!last.more);
    // A page that ends at the last notice says no more follow.
    let exact = fx.store.inbox(&page("mac:w1", Some(5), 2)).await.unwrap();
    assert_eq!(numbers(&exact.notices), [7, 9]);
    assert!(!exact.more);
    // Reading moves nothing.
    let again = fx.store.inbox(&page("mac:w1", None, 100)).await.unwrap();
    assert_eq!(numbers(&again.notices), [1, 3, 5, 7, 9]);
    // An agent the store has never seen has an empty inbox and has read nothing.
    let stranger = fx
        .store
        .inbox(&page("mac:nobody", None, 100))
        .await
        .unwrap();
    assert_eq!(numbers(&stranger.notices), Vec::<u64>::new());
    assert_eq!(stranger.read, NoticeNumber::NONE);
    assert!(!stranger.more);
}

#[tokio::test]
async fn the_read_position_only_moves_forward_and_never_past_what_was_written() {
    let fx = Fx::new().await;
    let batch = (1..=4)
        .map(|n| notice("mac:w1", NoticeKind::NoteAdded, "pj-1", &format!("ev{n}")))
        .collect();
    let _ = fx.store.write_notices(batch).await.unwrap();
    let mark = |through: u64| {
        let ctx = fx.ctx("mac:w1");
        let store = &fx.store;
        async move {
            store
                .mark_inbox_read(&ctx, NoticeNumber::new(through), &rsp)
                .await
        }
    };
    assert_eq!(fresh(mark(2).await.unwrap()), NoticeNumber::new(2));
    let unread = fx.store.inbox(&page("mac:w1", None, 100)).await.unwrap();
    assert_eq!(unread.read, NoticeNumber::new(2));
    assert_eq!(numbers(&unread.notices), [3, 4]);
    // An explicit `after` shows notices already read.
    let all = fx.store.inbox(&page("mac:w1", Some(0), 100)).await.unwrap();
    assert_eq!(numbers(&all.notices), [1, 2, 3, 4]);
    // Never backwards: an older number leaves the position where it is.
    assert_eq!(fresh(mark(1).await.unwrap()), NoticeNumber::new(2));
    assert_eq!(fresh(mark(0).await.unwrap()), NoticeNumber::new(2));
    assert_eq!(fresh(mark(4).await.unwrap()), NoticeNumber::new(4));
    // A number no notice has had yet is refused (exit 1), and changes nothing.
    for beyond in [5, 99] {
        let err = mark(beyond).await.unwrap_err();
        assert!(
            matches!(err, StoreError::NoticeUnwritten(n) if n.get() == beyond),
            "{err}"
        );
        assert_eq!(err.exit_code(), muster_core::ExitCode::BadInput);
    }
    let empty = fx.store.inbox(&page("mac:w1", None, 100)).await.unwrap();
    assert_eq!(empty.read, NoticeNumber::new(4));
    assert_eq!(numbers(&empty.notices), Vec::<u64>::new());
    // Another agent's position is its own.
    let other = fx.store.inbox(&page("mac:w2", None, 100)).await.unwrap();
    assert_eq!(other.read, NoticeNumber::NONE);
    // The advance is an idempotent write: the same key and request answer as before.
    let ctx = fx.ctx_with("mac:w1", "read-1", "through-3");
    let _ = fresh(
        fx.store
            .mark_inbox_read(&ctx, NoticeNumber::new(3), &rsp)
            .await
            .unwrap(),
    );
    let repeat = fx
        .store
        .mark_inbox_read(&ctx, NoticeNumber::new(3), &rsp)
        .await
        .unwrap();
    assert!(matches!(repeat, Written::Replayed(_)));
}

#[tokio::test]
async fn a_raised_counter_numbers_the_next_notice_and_is_never_lowered() {
    let fx = Fx::new().await;
    assert_eq!(
        fx.store.notice_counter().await.unwrap(),
        NoticeNumber::FIRST
    );
    let _ = fx
        .store
        .write_notices(vec![notice("mac:w1", NoticeKind::Ready, "pj-1", "ev1")])
        .await
        .unwrap();
    assert_eq!(
        fx.store.notice_counter().await.unwrap(),
        NoticeNumber::new(2)
    );
    let clock_ms = 1_795_000_000_000;
    fx.store
        .raise_notice_counter(NoticeNumber::new(clock_ms))
        .await
        .unwrap();
    // Lowering it changes nothing.
    fx.store
        .raise_notice_counter(NoticeNumber::new(5))
        .await
        .unwrap();
    assert_eq!(
        fx.store.notice_counter().await.unwrap(),
        NoticeNumber::new(clock_ms)
    );
    let next = fx
        .store
        .write_notices(vec![notice("mac:w1", NoticeKind::Ready, "pj-1", "rev:7")])
        .await
        .unwrap();
    assert_eq!(numbers(&next), [clock_ms]);
    // The numbers between were never written, and can be read through.
    let read = fresh(
        fx.store
            .mark_inbox_read(&fx.ctx("mac:w1"), NoticeNumber::new(clock_ms), &rsp)
            .await
            .unwrap(),
    );
    assert_eq!(read.get(), clock_ms);
}

#[tokio::test]
async fn an_agent_sets_and_clears_its_own_push_target() {
    let fx = Fx::new().await;
    let set = |who: &str, target: Option<PushTarget>| {
        let ctx = fx.ctx(who);
        let store = &fx.store;
        async move { fresh(store.set_push(&ctx, target, &rsp).await.unwrap()) }
    };
    let rex: PushTarget = "rex".parse().unwrap();
    let hook: PushTarget = "webhook:ops".parse().unwrap();
    assert_eq!(fx.store.push_target(&agent("mac:w1")).await.unwrap(), None);
    assert_eq!(set("mac:w1", Some(rex.clone())).await, Some(rex.clone()));
    assert_eq!(set("mac:w2", Some(hook.clone())).await, Some(hook.clone()));
    assert_eq!(
        fx.store.push_target(&agent("mac:w1")).await.unwrap(),
        Some(rex)
    );
    // Setting it again replaces it; clearing it leaves the inbox only.
    assert_eq!(set("mac:w1", Some(hook.clone())).await, Some(hook.clone()));
    assert_eq!(set("mac:w1", None).await, None);
    assert_eq!(fx.store.push_target(&agent("mac:w1")).await.unwrap(), None);
    // Clearing what isn't set is no error, and each agent's target is its own.
    assert_eq!(set("mac:w1", None).await, None);
    assert_eq!(
        fx.store.push_target(&agent("mac:w2")).await.unwrap(),
        Some(hook)
    );
}

/// A page of `who`'s owed pushes after `after`, as (agent, number, tries).
async fn owed_page<S: Store>(
    store: &S,
    who: &str,
    after: u64,
    limit: u32,
) -> Vec<(String, u64, u32)> {
    store
        .pending_pushes(
            &agent(who),
            NoticeNumber::new(after),
            NonZeroU32::new(limit).unwrap(),
        )
        .await
        .unwrap()
        .into_iter()
        .map(|p| (p.notice.agent.to_string(), p.notice.number.get(), p.tries))
        .collect()
}

/// The recipients that owe a push, as (agent, first owed number).
async fn owing_now<S: Store>(store: &S) -> Vec<(String, u64)> {
    store
        .owing_recipients()
        .await
        .unwrap()
        .into_iter()
        .map(|o| (o.agent.to_string(), o.first.get()))
        .collect()
}

/// Each recipient's owed pushes are its own key range: an id that is a prefix of another's
/// never reads the other's, the bound is exclusive, and the first owed notice is the lowest
/// by number (as `muster-store`'s test of the same name).
#[tokio::test]
async fn a_recipients_owed_pushes_are_its_own_key_range() {
    let fx = Fx::new().await;
    // `mac:w1` is a prefix of the next two ids, and `mac:w`, which has no target, of all.
    let who = ["mac:w1", "mac:w10", "mac:w1-b", "mac:w"];
    let rex: PushTarget = "rex".parse().unwrap();
    for one in &who[..3] {
        let _ = fresh(
            fx.store
                .set_push(&fx.ctx(one), Some(rex.clone()), &rsp)
                .await
                .unwrap(),
        );
    }
    // Interleaved: w1 gets 1, 5, 9, 13; w10 2, 6, 10, 14; w1-b 3, 7, 11; w 4, 8, 12.
    let notices: Vec<NewNotice> = (0..14_usize)
        .map(|i| notice(who[i % 4], NoticeKind::Closed, "pj-1", &format!("s{i}")))
        .collect();
    let written = fx.store.write_notices(notices).await.unwrap();
    assert_eq!(numbers(&written), (1..=14).collect::<Vec<u64>>());
    let settle = |one: &'static str, ns: &'static [u64]| {
        let store = &fx.store;
        async move {
            let ns: Vec<NoticeNumber> = ns.iter().copied().map(NoticeNumber::new).collect();
            store
                .settle_pushes(&agent(one), &ns, PushSettled::Done)
                .await
                .unwrap();
        }
    };
    let numbers_of = |one: &str, rows: Vec<(String, u64, u32)>| -> Vec<u64> {
        assert!(rows.iter().all(|(owner, _, _)| owner == one), "{rows:?}");
        rows.into_iter().map(|(_, n, _)| n).collect()
    };
    settle("mac:w1", &[1]).await;
    assert_eq!(
        owing_now(&fx.store).await,
        [
            ("mac:w1".to_owned(), 5),
            ("mac:w1-b".to_owned(), 3),
            ("mac:w10".to_owned(), 2),
        ]
    );
    for (one, after, limit, want) in [
        ("mac:w1", 0, 100, &[5, 9, 13][..]),
        ("mac:w1-b", 0, 100, &[3, 7, 11]),
        ("mac:w10", 0, 100, &[2, 6, 10, 14]),
        ("mac:w", 0, 100, &[]),
        ("mac:w1", 4, 100, &[5, 9, 13]),
        ("mac:w1", 5, 100, &[9, 13]),
        ("mac:w1", 9, 1, &[13]),
        ("mac:w1", 13, 100, &[]),
        ("mac:w10", 9, 100, &[10, 14]),
    ] {
        let got = numbers_of(one, owed_page(&fx.store, one, after, limit).await);
        assert_eq!(got, want, "{one} after {after}");
    }
    settle("mac:w1", &[5]).await;
    settle("mac:w10", &[2, 6]).await;
    assert_eq!(
        owing_now(&fx.store).await,
        [
            ("mac:w1".to_owned(), 9),
            ("mac:w1-b".to_owned(), 3),
            ("mac:w10".to_owned(), 10),
        ]
    );
}

/// The recipients that owe a push, as (agent, first owed number, earliest owed creation time).
async fn owing_oldest<S: Store>(store: &S) -> Vec<(String, u64, Timestamp)> {
    store
        .owing_recipients()
        .await
        .unwrap()
        .into_iter()
        .map(|o| (o.agent.to_string(), o.first.get(), o.oldest))
        .collect()
}

/// A recipient's earliest owed creation time is the earliest by time, which after a clock
/// step back is not its first owed notice's, and counts only notices still owed (as
/// `muster-store`'s test of the same name).
#[tokio::test]
async fn the_oldest_owed_notice_is_the_earliest_by_time_among_those_still_owed() {
    let fx = Fx::new().await;
    let rex: PushTarget = "rex".parse().unwrap();
    let _ = fresh(
        fx.store
            .set_push(&fx.ctx("mac:w1"), Some(rex), &rsp)
            .await
            .unwrap(),
    );
    // The clock stepped back after the first: 2 is the oldest, then 3, then 1.
    let at = |source: &str, hours: i64| NewNotice {
        created_at: t0() - SignedDuration::from_hours(hours),
        ..notice("mac:w1", NoticeKind::Closed, "pj-1", source)
    };
    let written = fx
        .store
        .write_notices(vec![at("a", 0), at("b", 2), at("c", 1)])
        .await
        .unwrap();
    assert_eq!(numbers(&written), [1, 2, 3]);
    let hours_ago = |h: i64| t0() - SignedDuration::from_hours(h);
    let w1 = |first: u64, h: i64| vec![("mac:w1".to_owned(), first, hours_ago(h))];
    let settle = |n: u64| {
        let store = &fx.store;
        async move {
            store
                .settle_pushes(&agent("mac:w1"), &[NoticeNumber::new(n)], PushSettled::Done)
                .await
                .unwrap();
        }
    };
    assert_eq!(owing_oldest(&fx.store).await, w1(1, 2));
    settle(2).await;
    assert_eq!(owing_oldest(&fx.store).await, w1(1, 1));
    settle(1).await;
    assert_eq!(owing_oldest(&fx.store).await, w1(3, 1));
    settle(3).await;
    assert_eq!(owing_oldest(&fx.store).await, []);
}

#[tokio::test]
async fn a_push_is_owed_until_it_is_settled() {
    let fx = Fx::new().await;
    let rex: PushTarget = "rex".parse().unwrap();
    for who in ["mac:w1", "mac:w3"] {
        let _ = fresh(
            fx.store
                .set_push(&fx.ctx(who), Some(rex.clone()), &rsp)
                .await
                .unwrap(),
        );
    }
    let written = fx
        .store
        .write_notices(vec![
            notice("mac:w1", NoticeKind::Closed, "pj-1", "a"),
            notice("mac:w1", NoticeKind::Closed, "pj-1", "b"),
            notice("mac:w2", NoticeKind::Closed, "pj-1", "c"),
            notice("mac:w1", NoticeKind::Closed, "pj-1", "d"),
            notice("mac:w3", NoticeKind::Closed, "pj-1", "e"),
        ])
        .await
        .unwrap();
    assert_eq!(numbers(&written), [1, 2, 3, 4, 5]);
    let w1 = |n: u64, tries: u32| ("mac:w1".to_owned(), n, tries);
    let w3 = |n: u64, tries: u32| ("mac:w3".to_owned(), n, tries);
    // Only the notices of an agent with a push target are owed one; w2 has none. Each
    // recipient that owes one is listed once, in id order, with its first owed notice.
    assert_eq!(
        owing_now(&fx.store).await,
        [("mac:w1".to_owned(), 1), ("mac:w3".to_owned(), 5)]
    );
    assert_eq!(
        owed_page(&fx.store, "mac:w1", 0, 100).await,
        [w1(1, 0), w1(2, 0), w1(4, 0)]
    );
    assert_eq!(owed_page(&fx.store, "mac:w2", 0, 100).await, []);
    assert_eq!(owed_page(&fx.store, "mac:w3", 0, 100).await, [w3(5, 0)]);
    // A page at a time, in number order, after the last one read, and never another
    // recipient's: w3's follows w1's in key order, but not in w1's pages.
    assert_eq!(
        owed_page(&fx.store, "mac:w1", 0, 2).await,
        [w1(1, 0), w1(2, 0)]
    );
    assert_eq!(owed_page(&fx.store, "mac:w1", 2, 2).await, [w1(4, 0)]);
    assert_eq!(owed_page(&fx.store, "mac:w1", 4, 2).await, []);
    // Past every number a notice can have is an empty page, not an error.
    assert_eq!(owed_page(&fx.store, "mac:w1", u64::MAX, 2).await, []);
    let settle = |who: &'static str, ns: &'static [u64], settled: PushSettled| {
        let store = &fx.store;
        async move {
            let ns: Vec<NoticeNumber> = ns.iter().copied().map(NoticeNumber::new).collect();
            store
                .settle_pushes(&agent(who), &ns, settled)
                .await
                .unwrap();
        }
    };
    settle("mac:w1", &[1, 2], PushSettled::Failed).await;
    assert_eq!(
        owed_page(&fx.store, "mac:w1", 0, 100).await,
        [w1(1, 1), w1(2, 1), w1(4, 0)]
    );
    settle("mac:w1", &[1], PushSettled::Done).await;
    let gave_up = t0() + SignedDuration::from_hours(1);
    settle("mac:w1", &[2], PushSettled::GaveUp(gave_up)).await;
    assert_eq!(owed_page(&fx.store, "mac:w1", 0, 100).await, [w1(4, 0)]);
    // A notice no longer owed, one never owed and one that doesn't exist are passed over.
    settle("mac:w1", &[1, 2, 99], PushSettled::Failed).await;
    settle("mac:w2", &[3], PushSettled::GaveUp(gave_up)).await;
    assert_eq!(owed_page(&fx.store, "mac:w1", 0, 100).await, [w1(4, 0)]);
    // A recipient whose owed pushes are all settled owes none.
    settle("mac:w3", &[5], PushSettled::Done).await;
    assert_eq!(owing_now(&fx.store).await, [("mac:w1".to_owned(), 4)]);
    let backlog = fx.store.push_backlog(gave_up).await.unwrap();
    assert_eq!(
        backlog,
        PushBacklog {
            pending: 1,
            gave_up: vec![muster_store::GivenUpPushes {
                agent: agent("mac:w1"),
                count: 1,
                latest: gave_up,
            }]
        }
    );
    let later = fx
        .store
        .push_backlog(gave_up + SignedDuration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(
        later,
        PushBacklog {
            pending: 1,
            gave_up: vec![]
        }
    );
    // Every notice stays in its inbox whatever its push did.
    let inbox = fx.store.inbox(&page("mac:w1", None, 100)).await.unwrap();
    assert_eq!(numbers(&inbox.notices), [1, 2, 4]);
}

/// The case of `muster-store`'s test of the same name: each recipient's count and latest
/// time, within an inclusive window, whatever order the notices were given up in.
#[tokio::test]
async fn push_backlog_counts_each_recipient_and_takes_the_latest_time_within_the_window() {
    let fx = Fx::new().await;
    let rex: PushTarget = "rex".parse().unwrap();
    for who in ["mac:w1", "mac:w2"] {
        let _ = fresh(
            fx.store
                .set_push(&fx.ctx(who), Some(rex.clone()), &rsp)
                .await
                .unwrap(),
        );
    }
    let since = t0() + SignedDuration::from_hours(1);
    let at = |seconds| since + SignedDuration::from_secs(seconds);
    // mac:w1's latest is neither its first nor its last notice.
    for (who, source, seconds) in [
        ("mac:w1", "a", -1),
        ("mac:w1", "b", 10),
        ("mac:w1", "c", 0),
        ("mac:w2", "d", 20),
    ] {
        let written = fx
            .store
            .write_notices(vec![notice(who, NoticeKind::Closed, "pj-1", source)])
            .await
            .unwrap();
        fx.store
            .settle_pushes(
                &agent(who),
                &[written[0].number],
                PushSettled::GaveUp(at(seconds)),
            )
            .await
            .unwrap();
    }
    let mut backlog = fx.store.push_backlog(since).await.unwrap();
    assert_eq!(backlog.gave_up_count(), 3);
    backlog.gave_up.sort_by(|a, b| a.agent.cmp(&b.agent));
    let group = |who, count, latest| muster_store::GivenUpPushes {
        agent: agent(who),
        count,
        latest,
    };
    assert_eq!(
        backlog.gave_up,
        [group("mac:w1", 2, at(10)), group("mac:w2", 1, at(20))]
    );
}

#[tokio::test]
async fn agents_are_recorded_once_refreshed_each_minute_and_retired_when_unseen() {
    let fx = Fx::new().await;
    let a = agent("mac:a");
    let orchestrator = agent("debian:orch");
    let touch = |at: Timestamp, model: Option<&'static str>| {
        let store = &fx.store;
        let a = a.clone();
        let orchestrator = orchestrator.clone();
        async move {
            store
                .touch_agent(
                    AgentReport {
                        agent: &a,
                        kind: AgentKind::Claude,
                        model,
                        launcher: Some("rex-agent"),
                        run: Some("run-1"),
                        orchestrator: model.map(|_| &orchestrator),
                    },
                    at,
                )
                .await
                .unwrap();
        }
    };
    touch(t0(), Some("opus")).await;
    let first = fx.store.agent(&a).unwrap();
    assert_eq!((first.first_seen, first.last_seen), (t0(), t0()));
    assert_eq!(first.model.as_deref(), Some("opus"));
    assert_eq!(first.launcher.as_deref(), Some("rex-agent"));
    assert_eq!(first.run.as_deref(), Some("run-1"));
    assert_eq!(first.orchestrator.as_ref(), Some(&orchestrator));
    touch(t0() + secs(30), Some("sonnet")).await;
    assert_eq!(
        fx.store.agent(&a).unwrap().last_seen,
        t0(),
        "at most every minute"
    );
    touch(t0() + secs(60), Some("sonnet")).await;
    let refreshed = fx.store.agent(&a).unwrap();
    assert_eq!(refreshed.last_seen, t0() + secs(60));
    assert_eq!(refreshed.first_seen, t0());
    assert_eq!(refreshed.model.as_deref(), Some("sonnet"));
    assert_eq!(refreshed.orchestrator.as_ref(), Some(&orchestrator));
    touch(t0() + secs(70), None).await;
    // Retire: unseen since before the cutoff, once.
    fx.clock.set(t0() + secs(1000));
    assert_eq!(fx.store.retire_agents(t0()).await.unwrap().len(), 0);
    let retired = fx.store.retire_agents(t0() + secs(61)).await.unwrap();
    assert_eq!(retired, std::slice::from_ref(&a));
    assert_eq!(
        fx.store.agent(&a).unwrap().retired_at,
        Some(t0() + secs(1000))
    );
    assert_eq!(
        fx.store.retire_agents(t0() + secs(61)).await.unwrap().len(),
        0
    );
    // Seen again, it is back.
    touch(t0() + secs(2000), None).await;
    let back = fx.store.agent(&a).unwrap();
    assert_eq!(back.retired_at, None);
    assert_eq!(back.orchestrator, None, "it reports none now");
}

#[tokio::test]
async fn status_reports_the_stand_in() {
    let fx = Fx::new().await;
    let s = fx.store.status().await.unwrap();
    assert_eq!(s.schema_version.0, 1);
    assert!(s.surrealdb_version.contains("mem"));
}
