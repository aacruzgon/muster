//! The search index's keeper over `MemStore` (docs/search-index.md): a start with no index
//! builds one, a write handed over is seen by the next search at once without moving the
//! recorded position, the feed brings a write no route handed over and moves it, a restart
//! after a crash between a database commit and the index's reads that write again, an index
//! whose position the feed no longer holds is built again, and with no `search_index` there is
//! no index. The store is the notifier's `Hooked` over `MemStore`, so a test can hold the feed's
//! reads back or make one fail.

use core::num::NonZeroU32;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    IdempotencyKey, NoteKind, Priority, SearchText, TaskId, TaskKind, Title, Versionstamp,
};
use muster_search::{Builder, SearchIndex, TaskText};
use muster_store::{NewTask, RequestHash, Store, StoredResponse, WriteContext, Written};
use muster_testkit::mem::{MemClock, MemStore};
use tokio::task::JoinHandle;

use super::{IndexState, Mark, NotReady, read_feed, run};
use crate::AppState;
use crate::config::Config;
use crate::feed::Follower;
use crate::notifier::PAGE;
use crate::notifier::tests::Hooked;

/// How long a test waits for what the keeper does on its own.
const PATIENCE: Duration = Duration::from_secs(30);

fn config(index: Option<&Path>) -> Config {
    let line = index.map_or(String::new(), |p| {
        format!("search_index = \"{}\"\n", p.display())
    });
    Config::parse(
        &format!(
            r#"
bind = "100.64.0.1:7070"
allowed_peers = ["host-b"]
machine_tokens = "/tmp/machine-tokens.toml"
database_url = "ws://127.0.0.1:8000"
database_user = "musterd"
{line}"#
        ),
        Path::new("musterd.toml"),
        None,
    )
    .unwrap()
}

fn rsp<T: std::fmt::Debug>(t: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "text/plain".into(),
        body: format!("{t:?}").into_bytes(),
    }
}

fn fresh<T>(w: Written<T>) -> T {
    match w {
        Written::Fresh(v) => v,
        Written::Replayed(_) => panic!("replayed"),
    }
}

/// A store and its clock, the index's directory, and the keeper running over them.
struct Fx {
    mem: Arc<MemStore>,
    /// The store the keeper reads, over `mem`.
    store: Arc<Hooked>,
    clock: MemClock,
    dir: tempfile::TempDir,
    keys: u64,
    state: AppState<Hooked>,
    running: Option<JoinHandle<anyhow::Result<()>>>,
}

impl Drop for Fx {
    fn drop(&mut self) {
        if let Some(running) = self.running.take() {
            running.abort();
        }
    }
}

impl Fx {
    async fn new() -> Self {
        let clock = MemClock::new(Timestamp::now());
        let mem = Arc::new(MemStore::new(clock.clone()));
        let store = Arc::new(Hooked::new(Arc::clone(&mem)));
        let dir = tempfile::tempdir().unwrap();
        let state = Self::state_over(&store, &clock, Some(&dir.path().join("search")));
        let mut fx = Self {
            mem,
            store,
            clock,
            dir,
            keys: 0,
            state,
            running: None,
        };
        let ctx = fx.ctx();
        let _ = fx
            .mem
            .create_project(&ctx, "uwb".parse().unwrap(), "uwb".parse().unwrap(), &rsp)
            .await
            .unwrap();
        fx
    }

    fn state_over(store: &Arc<Hooked>, clock: &MemClock, index: Option<&Path>) -> AppState<Hooked> {
        let now = clock.clone();
        AppState::new(Arc::clone(store), config(index)).with_clock(Arc::new(move || now.now()))
    }

    fn root(&self) -> std::path::PathBuf {
        self.dir.path().join("search")
    }

    fn ctx(&mut self) -> WriteContext {
        self.keys += 1;
        // Each write a millisecond on, so its stamp is past the last.
        self.clock.advance(SignedDuration::from_millis(1)).unwrap();
        WriteContext {
            agent: "mac:w1".parse().unwrap(),
            idempotency: IdempotencyKey::new(format!("k{}", self.keys)).unwrap(),
            request_hash: RequestHash([7; 32]),
            now: self.clock.now(),
        }
    }

    /// A task, written to the store only: no route handed it over.
    async fn task(&mut self, title: &str, body: &str) -> TaskId {
        let new = NewTask {
            project: "uwb".parse().unwrap(),
            title: Title::new(title).unwrap(),
            body: body.to_owned(),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            labels: BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            blocks: Vec::new(),
            parent: None,
        };
        let ctx = self.ctx();
        fresh(self.mem.create_task(&ctx, new, &rsp).await.unwrap()).id
    }

    async fn note(&mut self, id: &TaskId, body: &str) {
        let ctx = self.ctx();
        let _ = fresh(
            self.mem
                .add_note(&ctx, id, NoteKind::Progress, body.to_owned(), None, &rsp)
                .await
                .unwrap(),
        );
    }

    /// Starts a keeper over the store, with a handle of its own, as a new `musterd` would.
    fn start(&mut self) {
        self.start_polling(super::POLL);
    }

    /// The same, reading the feed every `poll`.
    fn start_polling(&mut self, poll: Duration) {
        if let Some(old) = self.running.take() {
            old.abort();
        }
        self.state = Self::state_over(&self.store, &self.clock, Some(&self.root()));
        self.state.search().set_poll(poll);
        self.running = Some(tokio::spawn(run(self.state.clone())));
    }

    /// Stops the keeper at once, as a crash would.
    async fn crash(&mut self) {
        if let Some(running) = self.running.take() {
            running.abort();
            let _ = running.await;
        }
        // The searches' handles let the index's files go too.
        self.state = Self::state_over(&self.store, &self.clock, Some(&self.root()));
    }

    async fn ready(&self) -> Arc<SearchIndex> {
        tokio::time::timeout(PATIENCE, self.state.search().wait_ready())
            .await
            .expect("the index is ready in time")
            .unwrap()
    }

    /// The index with every write handed over applied.
    async fn fresh_index(&self) -> Arc<SearchIndex> {
        self.state.search().fresh().await.unwrap()
    }
}

fn found(index: &SearchIndex, text: &str) -> Vec<String> {
    index
        .search(None, &SearchText::new(text).unwrap(), NonZeroU32::MAX)
        .unwrap()
        .into_iter()
        .map(|h| h.task.to_string())
        .collect()
}

/// Waits until a search of the index for `text` finds `want`, reading the keeper's index again
/// each time, as the feed brings what it brings.
async fn until_found(fx: &Fx, text: &str, want: &[&str]) {
    tokio::time::timeout(PATIENCE, async {
        loop {
            // Building again is no failure: the next try may find it.
            if let Ok(index) = fx.state.search().fresh().await
                && found(&index, text) == want
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{text:?} never found {want:?}"));
}

#[tokio::test]
async fn a_start_with_no_index_builds_one_and_a_write_handed_over_is_seen_at_once() {
    let mut fx = Fx::new().await;
    let relay = fx.task("Relay restart", "after the outage").await;
    fx.note(&relay, "the watchdog fired").await;
    let _ = fx.task("Radio check", "").await;
    // The feed isn't read in this test: what a search sees comes from the routes' writes.
    fx.start_polling(Duration::from_secs(3600));
    let index = fx.ready().await;
    assert_eq!(found(&index, "relay outage"), ["uwb-1"]);
    assert_eq!(found(&index, "watchdog"), ["uwb-1"]);
    let built = index.position().unwrap();

    // A write a route hands over: the next search sees it, with no wait for the feed, and the
    // commit made for it keeps the position the feed gave.
    let id = fx.task("Zebra crossing", "").await;
    fx.state.search().changed(&id);
    let index = fx.fresh_index().await;
    assert_eq!(found(&index, "zebra"), ["uwb-3"]);
    assert_eq!(index.position().unwrap(), built);
    fx.note(&relay, "a yak in the server room").await;
    fx.state.search().changed(&relay);
    assert_eq!(found(&*fx.fresh_index().await, "yak"), ["uwb-1"]);
    assert_eq!(fx.fresh_index().await.position().unwrap(), built);
}

#[tokio::test]
async fn the_feed_brings_a_write_no_route_handed_over_and_moves_the_position() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    fx.start();
    let before = fx.ready().await.position().unwrap();
    let id = fx.task("Walrus", "").await;
    fx.note(&id, "an otter too").await;
    until_found(&fx, "walrus otter", &["uwb-2"]).await;
    // Read from the feed, so the position moves past the write.
    tokio::time::timeout(PATIENCE, async {
        loop {
            if fx.fresh_index().await.position().unwrap() != before {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the position moves");
}

#[tokio::test]
async fn a_restart_reads_again_a_write_a_crash_left_out_of_the_index() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    fx.start();
    let index = fx.ready().await;
    let generation = index.index_dir().unwrap();
    drop(index);
    // The database commits; the process dies before the index does anything with it.
    fx.crash().await;
    let _ = fx.task("Lynx", "").await;
    // No poll of the feed: the open reads it to its end before the index serves, so the first
    // search sees a write the last `musterd` may have acknowledged.
    fx.start_polling(Duration::from_secs(3600));
    let index = fx.ready().await;
    assert_eq!(
        index.index_dir().unwrap(),
        generation,
        "opened, not built again"
    );
    drop(index);
    assert_eq!(found(&*fx.fresh_index().await, "lynx"), ["uwb-2"]);

    // A write handed over and committed to the index before a crash stays too.
    let id = fx.task("Ocelot", "").await;
    fx.state.search().changed(&id);
    assert_eq!(found(&*fx.fresh_index().await, "ocelot"), ["uwb-3"]);
    fx.crash().await;
    fx.start();
    let index = fx.ready().await;
    assert_eq!(found(&index, "ocelot"), ["uwb-3"]);
}

#[tokio::test]
async fn an_index_whose_position_the_feed_no_longer_holds_is_built_again() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    // An index of tasks the database doesn't have, at a position long out of the feed.
    {
        let mut b = Builder::start(&fx.root()).unwrap();
        b.add(&TaskText::new("uwb-7".parse().unwrap(), "zebra", ""))
            .unwrap();
        let old =
            muster_core::Versionstamp::at(Timestamp::now() - SignedDuration::from_hours(31 * 24))
                .unwrap();
        let mark = Mark {
            cursor: old.get(),
            built: old.get(),
        };
        let _ = b.finish(Some(&mark.text())).unwrap();
    }
    fx.start();
    let index = fx.ready().await;
    assert_eq!(found(&index, "zebra"), Vec::<String>::new());
    assert_eq!(found(&index, "relay"), ["uwb-1"]);
}

#[tokio::test]
async fn with_no_search_index_there_is_none() {
    let fx = Fx::new().await;
    let state = Fx::state_over(&fx.store, &fx.clock, None);
    let running = tokio::spawn(run(state.clone()));
    tokio::time::timeout(PATIENCE, async {
        while !matches!(state.search().state(), IndexState::Off) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(state.search().fresh().await.unwrap_err(), NotReady::Off);
    // It never ends, as no background task of `musterd` may.
    assert!(!running.is_finished());
    running.abort();
}

/// A read of the feed that fails after a page it delivered puts the follower back at the
/// recorded position: the page is read again and applied. Left where the delivered page put
/// it, the follower would go on past it, so the next commit would record a position past a
/// task that was never read, and no start would read it again (the audit of #478).
#[tokio::test]
async fn a_read_of_the_feed_that_fails_part_way_is_read_again_from_the_recorded_position() {
    let mut fx = Fx::new().await;
    fx.start_polling(Duration::from_millis(100));
    let built = fx.ready().await.position().unwrap();
    // The commits wait for one read: a full page holding the first of them, then a read that
    // fails.
    fx.store.feed_paused.store(true, Ordering::SeqCst);
    let first = fx.task("Narwhal", "").await;
    for n in 0..PAGE.get() + 10 {
        let _ = fx.task(&format!("Filler {n}"), "").await;
    }
    fx.store.fail_after_full.store(true, Ordering::SeqCst);
    fx.store.feed_paused.store(false, Ordering::SeqCst);
    until_found(&fx, "filler 105", &["uwb-107"]).await;
    assert!(
        !fx.store.fail_after_full.load(Ordering::SeqCst),
        "a read failed after a full page"
    );
    until_found(&fx, "narwhal", &[first.to_string().as_str()]).await;
    assert_ne!(fx.fresh_index().await.position().unwrap(), built);
}

/// A start reads the feed from the overlap before the recorded position, so a commit stamped
/// before it that became visible only after it was recorded is read (ADR 0004).
#[tokio::test]
async fn a_start_reads_the_feed_from_the_overlap_before_the_recorded_position() {
    let mut fx = Fx::new().await;
    let at = fx.clock.now();
    fx.clock.advance(SignedDuration::from_secs(10)).unwrap();
    fx.start_polling(Duration::from_secs(3600));
    let index = fx.ready().await;
    let generation = index.index_dir().unwrap();
    drop(index);
    fx.crash().await;
    // Stamped 2 s before the recorded position: inside the overlap.
    fx.clock.set(at + SignedDuration::from_secs(8));
    let id = fx.task("Lynx", "").await;
    fx.start_polling(Duration::from_secs(3600));
    assert_eq!(fx.ready().await.index_dir().unwrap(), generation, "opened");
    assert_eq!(
        found(&*fx.fresh_index().await, "lynx"),
        [id.to_string().as_str()]
    );
}

/// The operations tantivy's last commit of `index` counts: each commit takes one.
fn opstamp(index: &Arc<SearchIndex>) -> u64 {
    let meta = std::fs::read_to_string(index.index_dir().unwrap().join("meta.json")).unwrap();
    serde_json::from_str::<serde_json::Value>(&meta).unwrap()["opstamp"]
        .as_u64()
        .unwrap()
}

/// A search with no write handed over since the last commit commits nothing: each commit costs
/// an fsync and a reload of the reader, which would hold every search.
#[tokio::test]
async fn a_search_with_nothing_handed_over_commits_nothing() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    fx.start_polling(Duration::from_secs(3600));
    let before = opstamp(&fx.ready().await);
    for _ in 0..3 {
        assert_eq!(opstamp(&fx.fresh_index().await), before);
    }
    let id = fx.task("Zebra crossing", "").await;
    fx.state.search().changed(&id);
    let index = fx.fresh_index().await;
    assert!(opstamp(&index) > before);
    assert_eq!(found(&index, "zebra"), ["uwb-2"]);
}

/// An index of `zebra` alone (`uwb-7`, which the database doesn't have), at `cursor`.
fn stray_index(root: &Path, cursor: muster_core::Versionstamp) -> std::path::PathBuf {
    let mut b = Builder::start(root).unwrap();
    b.add(&TaskText::new("uwb-7".parse().unwrap(), "zebra", ""))
        .unwrap();
    let mark = Mark {
        cursor: cursor.get(),
        built: cursor.get(),
    };
    b.finish(Some(&mark.text())).unwrap().index_dir().unwrap()
}

/// An index whose position is older than the start of the database's change feed is of
/// another database, as a restore from an export makes (its feed starts when it was
/// restored), and is built again; one whose position the feed reaches back to is opened.
#[tokio::test]
async fn an_index_older_than_the_database_s_change_feed_is_built_again() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    let now = muster_core::Versionstamp::at(fx.clock.now()).unwrap();

    // The feed reaches back past the overlap before the position: the same database.
    let generation = stray_index(&fx.root(), now);
    *fx.store.feed_start.lock().unwrap() = Some(now.saturating_sub(SignedDuration::from_secs(60)));
    fx.start_polling(Duration::from_secs(3600));
    let index = fx.ready().await;
    assert_eq!(index.index_dir().unwrap(), generation, "opened");
    assert_eq!(found(&index, "zebra"), ["uwb-7"]);
    drop(index);
    fx.crash().await;

    // A restore: the feed starts after the position, and the index holds a task the
    // database doesn't.
    *fx.store.feed_start.lock().unwrap() = Some(now.saturating_sub(OVERLAP_LESS_A_SECOND));
    fx.start_polling(Duration::from_secs(3600));
    let index = fx.ready().await;
    assert_ne!(index.index_dir().unwrap(), generation, "built again");
    assert_eq!(found(&index, "zebra"), Vec::<String>::new());
    assert_eq!(found(&index, "relay"), ["uwb-1"]);
}

/// Within the overlap before a position: a feed that starts there doesn't hold every commit
/// a start reads again.
const OVERLAP_LESS_A_SECOND: SignedDuration = SignedDuration::from_secs(4);

/// The feed bringing an import's commit, stamped after the index's build began, builds the
/// index again: imported history is one commit the keeper doesn't read task by task, and a
/// crash may have lost the import route's ask. The new index holds the import and isn't built
/// again for the same commit.
#[tokio::test]
async fn an_import_the_feed_brings_builds_the_index_again_once() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    fx.start_polling(Duration::from_millis(100));
    let generation = fx.ready().await.index_dir().unwrap();
    fx.store.feed_paused.store(true, Ordering::SeqCst);
    fx.store
        .imported
        .lock()
        .unwrap()
        .insert("uwb-2".parse().unwrap());
    let id = fx.task("Walrus", "").await;
    fx.note(&id, "an imported note").await;
    assert_eq!(id.to_string(), "uwb-2");
    // Time moves on, as it does while the keeper builds.
    fx.clock.advance(SignedDuration::from_secs(1)).unwrap();
    fx.store.feed_paused.store(false, Ordering::SeqCst);
    until_found(&fx, "walrus imported", &["uwb-2"]).await;
    let built = fx.ready().await.index_dir().unwrap();
    assert_ne!(built, generation, "built again");
    // Several polls later, the same import hasn't built it again.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fx.ready().await.index_dir().unwrap(), built);
}

/// `Indexer::rebuild`, the import route's ask, builds the index again from the database.
#[tokio::test]
async fn a_rebuild_asked_for_builds_the_index_from_the_database() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    fx.start_polling(Duration::from_secs(3600));
    let generation = fx.ready().await.index_dir().unwrap();
    // Written and never handed over, nor read from the feed.
    let _ = fx.task("Yak shaving", "").await;
    assert_eq!(found(&*fx.fresh_index().await, "yak"), Vec::<String>::new());
    fx.clock.advance(SignedDuration::from_secs(1)).unwrap();
    fx.state.search().rebuild();
    until_found(&fx, "yak", &["uwb-2"]).await;
    assert_ne!(fx.ready().await.index_dir().unwrap(), generation);
}

/// Holds the next build once it has read `uwb`'s tasks; the returned gate lets it go on.
fn hold_the_build(fx: &Fx) -> Arc<tokio::sync::Semaphore> {
    fx.store.build_held.store(false, Ordering::SeqCst);
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    *fx.store.build_gate.lock().unwrap() = Some(Arc::clone(&gate));
    gate
}

/// Waits until the build is held after reading `uwb`'s tasks.
async fn build_is_held(fx: &Fx) {
    tokio::time::timeout(PATIENCE, async {
        while !fx.store.build_held.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the build reaches the gate");
}

/// A route writes and hands its task over while the build is held past the task's project,
/// then the build goes on: the first search of the new index finds the write, with no read of
/// the feed (the docs: a search sees every write `musterd` acknowledged before it; the audit
/// of #504).
async fn a_write_during_the_build_is_seen_by_the_first_search(
    fx: &mut Fx,
    gate: &tokio::sync::Semaphore,
) {
    build_is_held(fx).await;
    let id = fx.task("Yak shaving", "").await;
    fx.state.search().changed(&id);
    gate.add_permits(1);
    let _ = fx.ready().await;
    assert_eq!(
        found(&*fx.fresh_index().await, "yak"),
        [id.to_string().as_str()],
        "stale"
    );
}

/// The first start, with no index.
#[tokio::test]
async fn a_write_handed_over_during_the_first_build_is_seen_by_the_next_search() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    let gate = hold_the_build(&fx);
    fx.start_polling(Duration::from_secs(3600));
    a_write_during_the_build_is_seen_by_the_first_search(&mut fx, &gate).await;
}

/// A restore: the index is of another database, and built again.
#[tokio::test]
async fn a_write_handed_over_during_a_restore_s_build_is_seen_by_the_next_search() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    let now = muster_core::Versionstamp::at(fx.clock.now()).unwrap();
    let _ = stray_index(&fx.root(), now);
    *fx.store.feed_start.lock().unwrap() = Some(now.saturating_sub(OVERLAP_LESS_A_SECOND));
    let gate = hold_the_build(&fx);
    fx.start_polling(Duration::from_secs(3600));
    a_write_during_the_build_is_seen_by_the_first_search(&mut fx, &gate).await;
    assert_eq!(
        found(&*fx.fresh_index().await, "zebra"),
        Vec::<String>::new()
    );
}

/// An import's route asks for a build.
#[tokio::test]
async fn a_write_handed_over_during_an_import_s_build_is_seen_by_the_next_search() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    fx.start_polling(Duration::from_secs(3600));
    let generation = fx.ready().await.index_dir().unwrap();
    let gate = hold_the_build(&fx);
    fx.state.search().rebuild();
    a_write_during_the_build_is_seen_by_the_first_search(&mut fx, &gate).await;
    assert_ne!(
        fx.ready().await.index_dir().unwrap(),
        generation,
        "built again"
    );
}

/// A write handed over while the keeper waits to try a failed open again is seen by the first
/// search after the open, though the feed doesn't bring it.
#[tokio::test]
async fn a_write_handed_over_while_a_failed_open_waits_is_seen_by_the_next_search() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    fx.start_polling(Duration::from_secs(3600));
    let generation = fx.ready().await.index_dir().unwrap();
    fx.crash().await;
    // Where the feed starts can't be read, so the keeper builds, and the build fails.
    fx.store.feed_paused.store(true, Ordering::SeqCst);
    fx.store.failing_feed_start.store(true, Ordering::SeqCst);
    fx.store.failing_build.store(true, Ordering::SeqCst);
    fx.start_polling(Duration::from_secs(3600));
    tokio::time::timeout(PATIENCE, async {
        while !matches!(fx.state.search().state(), IndexState::Failed(_)) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the open fails");
    fx.store.failing_feed_start.store(false, Ordering::SeqCst);
    let id = fx.task("Yak shaving", "").await;
    fx.state.search().changed(&id);
    assert_eq!(fx.ready().await.index_dir().unwrap(), generation, "opened");
    assert_eq!(
        found(&*fx.fresh_index().await, "yak"),
        [id.to_string().as_str()],
        "stale"
    );
}

/// A read of a handed-over task's text that fails while a search waits answers that search
/// busy, and leaves the index serving with the task still pending: the next search reads it
/// again and finds it. The index doesn't fail, for 5 s of answers that it is unavailable.
#[tokio::test]
async fn a_failed_read_of_a_task_s_text_answers_busy_and_keeps_the_index_serving() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    fx.start_polling(Duration::from_secs(3600));
    let generation = fx.ready().await.index_dir().unwrap();
    let id = fx.task("Yak shaving", "").await;
    fx.state.search().changed(&id);
    *fx.store.failing_texts.lock().unwrap() = 1;
    assert_eq!(
        fx.state.search().fresh().await.unwrap_err(),
        NotReady::Behind
    );
    assert!(
        matches!(fx.state.search().state(), IndexState::Ready(_)),
        "still serving"
    );
    let index = fx.fresh_index().await;
    assert_eq!(found(&index, "yak"), [id.to_string().as_str()]);
    assert_eq!(index.index_dir().unwrap(), generation, "the same index");
}

/// The keeper reads the change feed through the feed's store, the notifier's connection in
/// `musterd serve`, never the requests', with paging of its own kept from one read to the
/// next: a reply past the SDK's limit resets the connection it came on (GitHub #459). Its
/// reads of the tasks' text stay on the requests' store.
#[tokio::test]
async fn the_keeper_reads_the_feed_through_the_feeds_store_with_paging_of_its_own() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    let requests = Arc::new(Hooked::new(Arc::clone(&fx.mem)));
    let now = fx.clock.clone();
    fx.state = AppState::new(Arc::clone(&requests), config(Some(&fx.root())))
        .with_clock(Arc::new(move || now.now()))
        .with_feed_store(Arc::clone(&fx.store));
    fx.state.search().set_poll(Duration::from_millis(50));
    fx.running = Some(tokio::spawn(run(fx.state.clone())));
    let _ = fx.ready().await;
    let _ = fx.task("Walrus", "").await;
    until_found(&fx, "walrus", &["uwb-2"]).await;
    let _ = fx.task("Otter", "").await;
    until_found(&fx, "otter", &["uwb-3"]).await;
    assert_eq!(
        requests.feed_reads(),
        0,
        "no read of the feed on the requests' store"
    );
    let pagings = fx
        .store
        .pagings
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert!(pagings.len() > 1, "{pagings:?}");
    assert!(pagings.iter().all(|&p| p == pagings[0]), "{pagings:?}");
}

/// Watches the keeper of `fx` from now on: whether it is ever `Failed`.
fn watch_for_failure(fx: &Fx) -> (JoinHandle<()>, Arc<AtomicBool>) {
    let failed = Arc::new(AtomicBool::new(false));
    let (state, seen) = (fx.state.clone(), Arc::clone(&failed));
    let watching = tokio::spawn(async move {
        loop {
            if matches!(state.search().state(), IndexState::Failed(_)) {
                seen.store(true, Ordering::SeqCst);
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
    (watching, failed)
}

/// A read of a task's text that fails while a start catches up from the feed leaves the task
/// pending, as it does once the index serves: the index opens and serves, and the first search
/// reads the task again. The open doesn't fail, for 5 s of answers that the index is
/// unavailable (the re-audit of #504).
#[tokio::test]
async fn a_failed_text_read_during_the_start_s_catch_up_leaves_the_task_pending() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    fx.start_polling(Duration::from_secs(3600));
    let generation = fx.ready().await.index_dir().unwrap();
    fx.crash().await;
    // Acknowledged by the last `musterd`, which stopped before the index took it in.
    let id = fx.task("Yak shaving", "").await;
    *fx.store.failing_texts.lock().unwrap() = 1;
    fx.start_polling(Duration::from_secs(3600));
    let (watching, failed) = watch_for_failure(&fx);
    assert_eq!(fx.ready().await.index_dir().unwrap(), generation, "opened");
    assert_eq!(
        found(&*fx.fresh_index().await, "yak"),
        [id.to_string().as_str()],
        "stale"
    );
    watching.abort();
    assert_eq!(
        *fx.store.failing_texts.lock().unwrap(),
        0,
        "the read failed"
    );
    assert!(!failed.load(Ordering::SeqCst), "the open failed");
}

/// An opened index whose change feed can't be read to its end at the start, as one holding a
/// change set past the SDK's reply limit, is built again rather than opened again every 5 s for
/// as long as the read fails: the new index holds what the feed couldn't bring, and serves.
#[tokio::test]
async fn an_opened_index_whose_feed_can_t_be_read_is_built_again_and_serves() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    fx.start_polling(Duration::from_secs(3600));
    let generation = fx.ready().await.index_dir().unwrap();
    fx.crash().await;
    let id = fx.task("Yak shaving", "").await;
    fx.store.failing_feed.store(true, Ordering::SeqCst);
    fx.start_polling(Duration::from_secs(3600));
    let (watching, failed) = watch_for_failure(&fx);
    assert_ne!(fx.ready().await.index_dir().unwrap(), generation, "built");
    assert_eq!(
        found(&*fx.fresh_index().await, "yak"),
        [id.to_string().as_str()],
        "stale"
    );
    // A route's write is seen, the feed still failing.
    let otter = fx.task("Otter", "").await;
    fx.state.search().changed(&otter);
    assert_eq!(
        found(&*fx.fresh_index().await, "otter"),
        [otter.to_string().as_str()]
    );
    watching.abort();
    assert!(!failed.load(Ordering::SeqCst), "the open failed");
}

/// The same when where the feed starts can't be read: the index is built again and serves.
#[tokio::test]
async fn an_index_whose_feed_start_can_t_be_read_is_built_again_and_serves() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    fx.start_polling(Duration::from_secs(3600));
    let generation = fx.ready().await.index_dir().unwrap();
    fx.crash().await;
    let id = fx.task("Yak shaving", "").await;
    fx.store.failing_feed_start.store(true, Ordering::SeqCst);
    fx.start_polling(Duration::from_secs(3600));
    let (watching, failed) = watch_for_failure(&fx);
    assert_ne!(fx.ready().await.index_dir().unwrap(), generation, "built");
    assert_eq!(
        found(&*fx.fresh_index().await, "yak"),
        [id.to_string().as_str()],
        "stale"
    );
    watching.abort();
    assert!(!failed.load(Ordering::SeqCst), "the open failed");
}

/// A start whose catch-up brings more tasks than a run of good text reads covers, while one
/// read in three fails, keeps the chunks it read: what the failed read left pending drains a
/// part at a time, and a search is soon answered with every task. Were each failed read to
/// throw away the chunks read before it, four chunks would never be read in one go, and every
/// search would be answered busy for as long as reads fail (the re-audit of #504, round 3).
#[tokio::test]
async fn a_backlog_drains_while_one_text_read_in_three_fails() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    fx.start_polling(Duration::from_secs(3600));
    let generation = fx.ready().await.index_dir().unwrap();
    fx.crash().await;
    // Acknowledged by the last `musterd`, which stopped before the index took them in: four
    // chunks of the keeper's reads.
    let mut backlog = Vec::new();
    for _ in 0..4 * super::READ_AT_ONCE {
        backlog.push(fx.task("Walrus", "").await.to_string());
    }
    backlog.sort();
    fx.store.failing_text_every.store(3, Ordering::SeqCst);
    fx.start_polling(Duration::from_secs(3600));
    assert_eq!(fx.ready().await.index_dir().unwrap(), generation, "opened");
    let mut busy = 0;
    let index = loop {
        match fx.state.search().fresh().await {
            Ok(index) => break index,
            Err(NotReady::Behind) if busy < 10 => busy += 1,
            Err(e) => panic!("still not served after {busy} busy answers: {e}"),
        }
    };
    let mut hits = found(&index, "walrus");
    hits.sort();
    assert_eq!(hits, backlog, "stale");
}

/// A failed text read's partial commit keeps the recorded position: a crash before the rest
/// of the backlog is read again loses nothing, even when the backlog is older than the overlap
/// before the newest change the catch-up read (the re-audit of #504, round 4).
#[tokio::test]
async fn a_partial_commit_keeps_the_recorded_position_across_a_crash() {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    fx.start_polling(Duration::from_secs(3600));
    let generation = fx.ready().await.index_dir().unwrap();
    fx.crash().await;
    let mut backlog = Vec::new();
    for _ in 0..4 * super::READ_AT_ONCE {
        backlog.push(fx.task("Walrus", "").await.to_string());
    }
    backlog.sort();
    // A later commit, past the overlap after the backlog: the position the catch-up reaches.
    fx.clock.advance(SignedDuration::from_secs(6)).unwrap();
    let _ = fx.task("Otter", "").await;
    // The third read fails: two chunks are committed, and the rest stay pending.
    fx.store.failing_text_every.store(3, Ordering::SeqCst);
    fx.start_polling(Duration::from_secs(3600));
    assert_eq!(fx.ready().await.index_dir().unwrap(), generation, "opened");
    // No search drains what is pending before the crash.
    fx.crash().await;
    fx.store.failing_text_every.store(0, Ordering::SeqCst);
    fx.start_polling(Duration::from_secs(3600));
    assert_eq!(
        fx.ready().await.index_dir().unwrap(),
        generation,
        "opened again"
    );
    let mut hits = found(&*fx.fresh_index().await, "walrus");
    hits.sort();
    assert_eq!(hits, backlog, "lost");
}

/// Starts a keeper over an index that serves, with the next `fail` reads of the feed failing,
/// or of where it starts if `start`: whether it opened that index, rather than build one.
async fn opened_after_failed_feed_reads(start: bool, fail: usize) -> bool {
    let mut fx = Fx::new().await;
    let _ = fx.task("Relay restart", "").await;
    fx.start_polling(Duration::from_secs(3600));
    let generation = fx.ready().await.index_dir().unwrap();
    fx.crash().await;
    let id = fx.task("Yak shaving", "").await;
    if start {
        fx.store.failing_feed_starts.store(fail, Ordering::SeqCst);
    } else {
        fx.store.failing_feed_reads.store(fail, Ordering::SeqCst);
    }
    fx.start_polling(Duration::from_secs(3600));
    let opened = fx.ready().await.index_dir().unwrap() == generation;
    assert_eq!(
        found(&*fx.fresh_index().await, "yak"),
        [id.to_string().as_str()],
        "stale"
    );
    assert_eq!(fx.store.failing_feed_reads.load(Ordering::SeqCst), 0);
    assert_eq!(fx.store.failing_feed_starts.load(Ordering::SeqCst), 0);
    opened
}

/// A start reads the change feed, and where it starts, up to [`super::FEED_TRIES`] times
/// before it builds the index instead: a read that fails one time fewer costs a second each,
/// and the index opens; one that fails that many times has the index built (the user's
/// decision of 2026-12-15).
#[tokio::test]
async fn a_start_reads_the_feed_three_times_before_it_builds() {
    assert_eq!(super::FEED_TRIES, 3);
    // The tries are a second apart (the same decision): two failed reads cost two seconds.
    let began = std::time::Instant::now();
    assert!(opened_after_failed_feed_reads(false, 2).await, "built");
    assert!(
        began.elapsed() >= Duration::from_secs(2),
        "{:?}",
        began.elapsed()
    );
    assert!(!opened_after_failed_feed_reads(false, 3).await, "opened");
    assert!(opened_after_failed_feed_reads(true, 2).await, "built");
    assert!(!opened_after_failed_feed_reads(true, 3).await, "opened");
}

/// Tests the re-audit of #504 (muster-271) wrote: a failed text read on the feed's path, and a
/// stress test of the guarantee, busy and never stale, across builds, restarts and failed reads.
mod audit {
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    use tokio::sync::RwLock;

    use super::*;

    /// A word no other write uses, of consonants the stemmer leaves alone.
    fn word(n: u64) -> String {
        const ALPHA: &[u8] = b"bcdfghjklmnpqrtvwxz";
        let mut s = String::from("zq");
        let mut n = n;
        loop {
            s.push(char::from(ALPHA[usize::try_from(n % 19).unwrap()]));
            n /= 19;
            if n == 0 {
                break;
            }
        }
        s
    }

    fn ctx(clock: &MemClock, key: String) -> WriteContext {
        clock.advance(SignedDuration::from_millis(1)).unwrap();
        WriteContext {
            agent: "mac:w1".parse().unwrap(),
            idempotency: IdempotencyKey::new(key).unwrap(),
            request_hash: RequestHash([7; 32]),
            now: clock.now(),
        }
    }

    fn new_task(title: &str) -> NewTask {
        NewTask {
            project: "uwb".parse().unwrap(),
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

    /// A failed read of the text of tasks the feed brought leaves the index serving: the follower
    /// goes back, and a later poll reads them again (the re-audit of #504).
    #[tokio::test]
    async fn a_failed_text_read_of_what_the_feed_brought_keeps_the_index_serving() {
        let mut fx = Fx::new().await;
        let _ = fx.task("Relay restart", "").await;
        fx.start_polling(Duration::from_millis(50));
        let generation = fx.ready().await.index_dir().unwrap();
        *fx.store.failing_texts.lock().unwrap() = 3;
        let _ = fx.task("Yak shaving", "").await;
        let failed = Arc::new(AtomicBool::new(false));
        let watching = {
            let (state, failed) = (fx.state.clone(), Arc::clone(&failed));
            tokio::spawn(async move {
                loop {
                    if matches!(state.search().state(), IndexState::Failed(_)) {
                        failed.store(true, Ordering::SeqCst);
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
        };
        until_found(&fx, "yak", &["uwb-2"]).await;
        watching.abort();
        assert!(!failed.load(Ordering::SeqCst), "the index failed");
        assert_eq!(
            *fx.store.failing_texts.lock().unwrap(),
            0,
            "the reads failed"
        );
        assert_eq!(fx.ready().await.index_dir().unwrap(), generation);
        assert!(matches!(fx.state.search().state(), IndexState::Ready(_)));
    }

    #[derive(Default, Debug)]
    struct Counts {
        ok: AtomicUsize,
        building: AtomicUsize,
        behind: AtomicUsize,
        failed: AtomicUsize,
        checked_words: AtomicUsize,
        first_after_new_index: AtomicUsize,
        first_after_restart: AtomicUsize,
        writes: AtomicUsize,
        rebuilds: AtomicUsize,
        restarts: AtomicUsize,
        text_faults: AtomicUsize,
        /// The keepers that have answered a search: 0 the first, `n` the one the `n`th
        /// restart started.
        answered: StdMutex<BTreeSet<usize>>,
    }

    /// One `musterd` process of the stress test: its state, and the keeper on a runtime of its
    /// own, so that a crash ends all its work, the blocking calls of the index too.
    struct Process {
        state: AppState<Hooked>,
        runtime: Option<tokio::runtime::Runtime>,
    }

    impl Process {
        fn start(state: AppState<Hooked>, poll: Duration) -> Self {
            state.search().set_poll(poll);
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            drop(runtime.spawn(run(state.clone())));
            Self {
                state,
                runtime: Some(runtime),
            }
        }

        /// Ends the keeper and waits for its blocking calls, which an aborted task leaves
        /// running: until they end, and every handle of the index is dropped, the index's lock
        /// is held, and the next keeper can't open it. The caller holds no search or write of
        /// this process in flight.
        async fn crash(mut self) {
            let runtime = self.runtime.take();
            tokio::task::spawn_blocking(move || drop(runtime))
                .await
                .unwrap();
        }
    }

    impl Drop for Process {
        fn drop(&mut self) {
            // A runtime can't be dropped where the test's tasks run.
            if let Some(runtime) = self.runtime.take() {
                runtime.shutdown_background();
            }
        }
    }

    /// Writers commit and hand over, as routes do, and only then count a write acknowledged;
    /// searchers check that every write acknowledged before their `fresh()` is in the index
    /// it answers with; meanwhile the index is built again for imports, the keeper is crashed
    /// and started again (no write or search in flight across a crash: a process's routes die
    /// with it), and text reads fail. Busy answers are fine; a stale `Ok` fails the test, and so
    /// does a failed index. A keeper is crashed only once it has answered, so every restarted
    /// keeper's answers are checked (GitHub #587).
    #[tokio::test(flavor = "multi_thread", worker_threads = 6)]
    async fn stress_rebuilds_and_failed_text_reads() {
        stress(true, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 6)]
    async fn stress_rebuilds_and_restarts() {
        stress(false, true).await;
    }

    /// Failed text reads across restarts: a restart's catch-up leaves pending what they left
    /// unread (the re-audit of #504, round 3).
    #[tokio::test(flavor = "multi_thread", worker_threads = 6)]
    async fn stress_rebuilds_failed_text_reads_and_restarts() {
        stress(true, true).await;
    }

    #[expect(
        clippy::too_many_lines,
        reason = "writers, searchers and the faults, which share the run's state, written out"
    )]
    async fn stress(faults: bool, restarts: bool) {
        let fx = Fx::new().await;
        let mem = Arc::clone(&fx.mem);
        let store = Arc::clone(&fx.store);
        let clock = fx.clock.clone();
        let root = fx.root();
        let start =
            |poll: Duration| Process::start(Fx::state_over(&store, &clock, Some(&root)), poll);
        let first = start(Duration::from_millis(200));
        let _ = tokio::time::timeout(PATIENCE, first.state.search().wait_ready())
            .await
            .unwrap();
        // `None` only while a crashed process makes way for the next.
        let live = Arc::new(RwLock::new(Some(first)));
        let acked: Arc<StdMutex<Vec<(TaskId, String)>>> = Arc::new(StdMutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let counts = Arc::new(Counts::default());
        let next = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut jobs = Vec::new();
        // Slower with restarts (GitHub #587): a new keeper reads the last seconds of writes again
        // before it serves, from a store that copies everything it holds at every write, and
        // at the faster pace it often doesn't finish before the next crash is due.
        let pace = Duration::from_millis(if restarts { 200 } else { 10 });
        for w in 0..4 {
            let (mem, clock, live, acked, stop, counts, next) = (
                Arc::clone(&mem),
                clock.clone(),
                Arc::clone(&live),
                Arc::clone(&acked),
                Arc::clone(&stop),
                Arc::clone(&counts),
                Arc::clone(&next),
            );
            jobs.push(tokio::spawn(async move {
                let mut mine: Vec<TaskId> = Vec::new();
                let mut n = 0_u64;
                while !stop.load(Ordering::SeqCst) {
                    n += 1;
                    let k = next.fetch_add(1, Ordering::SeqCst);
                    let w_ = word(k);
                    let held = live.read().await;
                    let id = if n.is_multiple_of(3) && !mine.is_empty() {
                        let id = mine[usize::try_from(k).unwrap() % mine.len()].clone();
                        let _ = mem
                            .add_note(
                                &ctx(&clock, format!("n{w}-{n}")),
                                &id,
                                NoteKind::Progress,
                                w_.clone(),
                                None,
                                &rsp,
                            )
                            .await
                            .unwrap();
                        id
                    } else {
                        let task = fresh(
                            mem.create_task(&ctx(&clock, format!("c{w}-{n}")), new_task(&w_), &rsp)
                                .await
                                .unwrap(),
                        );
                        mine.push(task.id.clone());
                        task.id
                    };
                    held.as_ref().unwrap().state.search().changed(&id);
                    acked.lock().unwrap().push((id, w_));
                    drop(held);
                    counts.writes.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(pace).await;
                }
            }));
        }
        for _ in 0..4 {
            let (live, acked, stop, counts) = (
                Arc::clone(&live),
                Arc::clone(&acked),
                Arc::clone(&stop),
                Arc::clone(&counts),
            );
            jobs.push(tokio::spawn(async move {
                let mut generation = None;
                let mut handle: Option<usize> = None;
                while !stop.load(Ordering::SeqCst) {
                    let snapshot: Vec<(TaskId, String)> = acked.lock().unwrap().clone();
                    // Held until the answer is checked: the index it holds goes with its
                    // process.
                    let held = live.read().await;
                    let handle_id = counts.restarts.load(Ordering::SeqCst);
                    match held.as_ref().unwrap().state.search().fresh().await {
                        Ok(index) => {
                            counts.ok.fetch_add(1, Ordering::SeqCst);
                            counts.answered.lock().unwrap().insert(handle_id);
                            let dir = index.index_dir().unwrap();
                            if generation.as_ref() != Some(&dir) {
                                if generation.is_some() {
                                    counts.first_after_new_index.fetch_add(1, Ordering::SeqCst);
                                }
                                generation = Some(dir);
                            }
                            if handle != Some(handle_id) {
                                if handle.is_some() {
                                    counts.first_after_restart.fetch_add(1, Ordering::SeqCst);
                                }
                                handle = Some(handle_id);
                            }
                            // The latest writes, most likely missing, and a sample of the rest.
                            let len = snapshot.len();
                            for (i, (id, w)) in snapshot.iter().enumerate() {
                                if i + 40 < len && !i.is_multiple_of(37) {
                                    continue;
                                }
                                let hits = found(&index, w);
                                assert!(
                                    hits.contains(&id.to_string()),
                                    "STALE: {id} ({w}) acknowledged before the search, not in its answer {hits:?}"
                                );
                                counts.checked_words.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                        Err(NotReady::Building) => {
                            counts.building.fetch_add(1, Ordering::SeqCst);
                        }
                        Err(NotReady::Behind) => {
                            counts.behind.fetch_add(1, Ordering::SeqCst);
                        }
                        Err(e) => {
                            if counts.failed.load(Ordering::SeqCst).is_multiple_of(500) {
                                eprintln!("failed at {:?}: {e} (restarts {})", Instant::now(), counts.restarts.load(Ordering::SeqCst));
                            }
                            counts.failed.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    drop(held);
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }));
        }
        // 40 s of faults, and then on until the run has seen what it must to prove anything:
        // how long that takes depends on the machine.
        let seen = || {
            counts.ok.load(Ordering::SeqCst) > 20
                && counts.first_after_new_index.load(Ordering::SeqCst) > 0
                && (!restarts || counts.first_after_restart.load(Ordering::SeqCst) > 0)
        };
        let began = Instant::now();
        let mut round = 0_u32;
        let window = Duration::from_secs(40);
        // A writer or searcher that has ended early has failed, a stale answer above all: the
        // run stops there, since it would wait for what they can no longer bring.
        while !jobs.iter().any(JoinHandle::is_finished)
            && (began.elapsed() < window || (!seen() && began.elapsed() < Duration::from_secs(600)))
        {
            round += 1;
            tokio::time::sleep(Duration::from_millis(250)).await;
            // The clock keeps time, as `musterd`'s does: the overlap a start reads again is 5 s
            // of commits, not every commit since the test began.
            clock.advance(SignedDuration::from_millis(250)).unwrap();
            // Past the window no fault is added but what the run hasn't seen yet: a starved
            // machine can't catch up from one crash or build before the next, and would never
            // serve.
            let late = began.elapsed() >= window;
            let unrebuilt = counts.first_after_new_index.load(Ordering::SeqCst) == 0
                && matches!(
                    live.read().await.as_ref().unwrap().state.search().state(),
                    IndexState::Ready(_)
                );
            match round % 24 {
                1 | 4 | 13 | 16 if faults && !late => {
                    *store.failing_texts.lock().unwrap() = 2;
                    counts.text_faults.fetch_add(1, Ordering::SeqCst);
                }
                8 if !late || unrebuilt => {
                    live.read().await.as_ref().unwrap().state.search().rebuild();
                    counts.rebuilds.fetch_add(1, Ordering::SeqCst);
                }
                // Only a keeper that has answered: one that hasn't is left for the next
                // round's turn.
                20 if restarts
                    && (!late || counts.restarts.load(Ordering::SeqCst) == 0)
                    && counts
                        .answered
                        .lock()
                        .unwrap()
                        .contains(&counts.restarts.load(Ordering::SeqCst)) =>
                {
                    let mut held = live.write().await;
                    // A write acknowledged and in no commit of the index, since no search is in
                    // flight to ask for one: only the next keeper's catch-up brings it back.
                    let lost = word(next.fetch_add(1, Ordering::SeqCst));
                    let task = fresh(
                        mem.create_task(
                            &ctx(&clock, format!("crash-{round}")),
                            new_task(&lost),
                            &rsp,
                        )
                        .await
                        .unwrap(),
                    );
                    held.as_ref().unwrap().state.search().changed(&task.id);
                    acked.lock().unwrap().push((task.id, lost));
                    // The old process is gone, its index's files let go, before the next starts.
                    held.take().unwrap().crash().await;
                    *held = Some(start(Duration::from_millis(if round % 48 == 20 {
                        3_600_000
                    } else {
                        200
                    })));
                    counts.restarts.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }
        }
        stop.store(true, Ordering::SeqCst);
        for job in jobs {
            job.await.unwrap();
        }
        eprintln!("stress: {counts:?}");
        assert!(
            seen(),
            "the run saw too little to prove anything: {counts:?}"
        );
        // No process finds the index still held by the one before it, or loses files to it.
        assert_eq!(counts.failed.load(Ordering::SeqCst), 0, "the index failed");
        // Every keeper that was crashed had answered; the last one answers below.
        let crashed = counts.restarts.load(Ordering::SeqCst);
        assert!(
            (0..crashed).all(|k| counts.answered.lock().unwrap().contains(&k)),
            "a keeper was crashed before any of its answers was checked: {counts:?}"
        );
        // Once the writes stop, the last keeper (a restarted one, if there were restarts)
        // serves, and every write acknowledged is in its index.
        let process = live.write().await.take().unwrap();
        *store.failing_texts.lock().unwrap() = 0;
        let index = tokio::time::timeout(PATIENCE, async {
            loop {
                if let Ok(index) = process.state.search().fresh().await {
                    return index;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the last keeper serves");
        for (id, w) in acked.lock().unwrap().iter() {
            assert!(
                found(&index, w).contains(&id.to_string()),
                "STALE: {id} ({w}) acknowledged, not in the last keeper's index"
            );
        }
        process.crash().await;
    }
}

/// A read cut short isn't the feed's end: the keeper reads its next page at once, past it
/// (GitHub #527).
#[tokio::test]
async fn the_keeper_reads_on_past_a_read_cut_short() {
    let mut fx = Fx::new().await;
    let mut tasks = BTreeSet::new();
    for title in ["one", "two", "three"] {
        tasks.insert(fx.task(title, "").await);
    }
    fx.store.cut_reads_at.store(1, Ordering::SeqCst);
    let mut feed = Follower::new(Versionstamp::ZERO, Versionstamp::ZERO);
    let read = read_feed(
        fx.store.as_ref(),
        &mut feed,
        &muster_store::FeedPaging::background(),
    )
    .await
    .unwrap();
    assert_eq!(read.changed, tasks);
    assert_eq!(feed.catching_up(), None, "and reads to the feed's end");
}
