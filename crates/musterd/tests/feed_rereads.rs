//! A burst in the overlap costs a reader one reset, not one at each poll (GitHub #721), against
//! a real `surreal start` (4.0.1).
//!
//! Every reader of `musterd` that follows the feed (each `GET /v1/stream`, the notifier and
//! the search keeper) does it with a [`Follower`], which at each poll reads again from 5 s of
//! stamps before the newest it delivered (ADR 0004). A burst of large commits inside that
//! window was read again at each poll, with pages sized for the small commits around it, so
//! once a burst had made a page pass the reply limit, later polls could pass it again.
//!
//! The first test is the #705 re-audit's: a limit of 1 MiB, as in `muster-store`'s `reply_cap`
//! tests (production's is 64 MiB), and small renewals, 40 events of 60 KiB, then 150 small
//! renewals, read after they are written, with the burst at each of the re-audit's seven
//! positions. Only the limit and the events are scaled down 64 times from production; the
//! renewals are as large as production's, so there they are large next to the budget. The
//! second test has a limit of 8 MiB, under which a renewal is as small next to the budget as in
//! production, and the audit of #814's commits over the budget. The tests count what each
//! reader's polls cost (resets, `SHOW CHANGES` queries, bytes from the server), never
//! wall-clock time.
//!
//! Each test skips, with a message, when there is no `surreal` binary (`MUSTER_SURREAL_BIN`),
//! unless `MUSTER_REQUIRE_SURREAL=1`, which CI sets.

use core::time::Duration;
use std::collections::BTreeSet;
use std::sync::Arc;

use jiff::Timestamp;
use muster_core::{Priority, ProjectName, TaskKind, Title, Versionstamp};
use muster_store::{
    ConnectOptions, Connection, Credentials, FeedPaging, NewTask, Password, RequestHash, Store,
    StoredResponse, SurrealStore, WriteContext, migrate,
};
use muster_testkit::proxy::{FaultProxy, Request, RequestGate};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use musterd::feed::{Follower, Page};
use musterd::notifier::PAGE;

/// The first test's limit on one reply: the #705 re-audit's.
const CAP: usize = 1 << 20;

/// The second test's limit: a budget of 1 MiB, a thousand times a renewal's change set.
const LARGER_CAP: usize = 8 << 20;

/// The polls each reader makes after the writes: the first reads them, the rest read the
/// overlap again.
const POLLS: usize = 5;

/// How many small renewals come before the burst: the #705 re-audit's positions.
const POSITIONS: [usize; 7] = [140, 165, 190, 200, 215, 240, 300];

/// The burst: events of 60 KiB.
const BURST: usize = 40;

/// The small renewals after the burst.
const AFTER: usize = 150;

const RENEWAL: &str = "UPDATE task:['small', 1] SET rev += 1 RETURN NONE;";

const LARGE: &str = "CREATE event SET actor = 'admin', machine = 'musterd', verb = 'expired', \
    at = time::now(), after = { text: string::repeat('m', 61440) } RETURN NONE;";

fn options(address: &str, login: &Login) -> ConnectOptions {
    let mut options = ConnectOptions::new(
        format!("ws://{address}"),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: login.username.clone(),
            password: Password::new(login.password.clone()),
        },
    );
    // No read here comes near it, even on a loaded machine: a read is cut short only by a
    // page that failed.
    options.transaction_timeout = Duration::from_secs(60);
    options
}

fn response<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".into(),
        body: b"{}".to_vec(),
    }
}

/// A migrated server with task `small-1`; a store on it through a proxy that counts its
/// `SHOW CHANGES` queries, whose replies stop at [`CAP`]; and a store with the SDK's own limit,
/// for the reference.
struct Env {
    server: ScratchServer,
    proxy: FaultProxy,
    queries: Arc<RequestGate>,
    store: SurrealStore,
    reference: SurrealStore,
}

async fn env(cap: usize) -> Option<Env> {
    let server = ScratchServer::start_or_skip(Storage::Memory).await?;
    let admin = Connection::open(&options(&server.address(), server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let (proxy, queries) =
        FaultProxy::start_gated(server.addr(), Request::surreal_query("SHOW CHANGES"))
            .await
            .unwrap();
    // Counted, not held.
    queries.release(1 << 30);
    let mut capped = options(&proxy.address(), server.musterd().unwrap());
    capped.max_reply = cap;
    let store = SurrealStore::open(capped).await.unwrap();
    let reference = SurrealStore::open(options(&server.address(), server.musterd().unwrap()))
        .await
        .unwrap();
    let context = |key: &str| WriteContext {
        agent: "mac:writer".parse().unwrap(),
        idempotency: key.parse().unwrap(),
        request_hash: RequestHash([1; 32]),
        now: Timestamp::now(),
    };
    let _ = reference
        .create_project(
            &context("project"),
            "small".parse().unwrap(),
            ProjectName::new("small").unwrap(),
            &response,
        )
        .await
        .unwrap();
    let task = NewTask {
        project: "small".parse().unwrap(),
        title: Title::new("renewed").unwrap(),
        body: String::new(),
        kind: TaskKind::Task,
        priority: Priority::DEFAULT,
        labels: BTreeSet::new(),
        acceptance: vec![],
        files: vec![],
        blocks: vec![],
        parent: None,
    };
    let _ = reference
        .create_task(&context("task"), task, &response)
        .await
        .unwrap();
    Some(Env {
        server,
        proxy,
        queries,
        store,
        reference,
    })
}

/// `statement` `n` times, each its own commit, in one request.
async fn times(server: &ScratchServer, statement: &str, n: usize) {
    server.sql(&statement.repeat(n)).await.unwrap();
}

/// What one poll of a reader cost.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Cost {
    /// Calls that failed, with nothing read.
    failed: u32,
    /// Calls that returned what they read before a page failed.
    cut_short: u32,
    /// New connections the store opened: one for each reset.
    reconnects: u64,
    /// `SHOW CHANGES` queries sent.
    queries: u64,
    /// Bytes the server sent.
    bytes: u64,
    /// Commits delivered.
    delivered: usize,
}

impl Cost {
    /// Replies past the limit, as the reader saw them.
    fn resets(self) -> u32 {
        self.failed + self.cut_short
    }
}

/// A reader of the feed as `musterd`'s are: a [`Follower`] and paging of its own.
struct Reader {
    feed: Follower,
    paging: FeedPaging,
    delivered: Vec<Versionstamp>,
}

impl Reader {
    fn new(first: Versionstamp, paging: FeedPaging) -> Self {
        Self {
            feed: Follower::new(first, first),
            paging,
            delivered: Vec::new(),
        }
    }

    /// One poll, as a stream's: reads while it catches up, and ends at a short page or a
    /// failed call.
    async fn poll(&mut self, env: &Env) -> Cost {
        let before = (
            env.proxy.connections(),
            env.queries.arrived(),
            env.proxy.bytes_from_server(),
        );
        let mut cost = Cost::default();
        let delivered = self.delivered.len();
        loop {
            let since = self.feed.since();
            let Ok(page) = env
                .store
                .changes_since_paged(since, PAGE, &self.paging)
                .await
            else {
                cost.failed += 1;
                break;
            };
            let cut_short = self.paging.cut_short();
            cost.cut_short += u32::from(cut_short);
            let Page { fresh, end } = self.feed.sort_read(page, cut_short);
            for set in fresh {
                self.feed.delivered(set.versionstamp);
                self.delivered.push(set.versionstamp);
            }
            self.feed.finish(end);
            if self.feed.catching_up().is_none() {
                break;
            }
        }
        cost.reconnects = env.proxy.connections() - before.0;
        cost.queries = env.queries.arrived() - before.1;
        cost.bytes = env.proxy.bytes_from_server() - before.2;
        cost.delivered = self.delivered.len() - delivered;
        cost
    }
}

/// Every stamp at or after `first` that a reader with `paging` should deliver, read on the
/// reference store.
async fn reference(env: &Env, first: Versionstamp, paging: &FeedPaging) -> Vec<Versionstamp> {
    let thousand = core::num::NonZeroU32::new(1000).unwrap();
    let mut since = first;
    let mut all = Vec::new();
    loop {
        let sets = env
            .reference
            .changes_since_paged(since, thousand, paging)
            .await
            .unwrap();
        let n = sets.len();
        if let Some(last) = sets.last() {
            since = last.versionstamp.next().unwrap();
        }
        all.extend(sets.into_iter().map(|set| set.versionstamp));
        if n < 1000 {
            return all;
        }
    }
}

/// A public reader (a stream's) and a background one (the notifier's and the search keeper's)
/// from `first`, each polling [`POLLS`] times, with one renewal written before each poll after
/// the first if `probe`; then each polls until a poll passes no limit, and must have delivered
/// every commit once, in order. What each poll cost, for each.
///
/// Without `probe` no commit comes after the writes, so every reread reads the same window,
/// 5 s of stamps before the last of them, however long the polls take.
async fn follow(
    env: &Env,
    first: Versionstamp,
    what: &str,
    probe: bool,
) -> Vec<(&'static str, Vec<Cost>)> {
    let mut each = Vec::new();
    for (feed, paging) in [
        ("public", FeedPaging::new as fn() -> FeedPaging),
        ("background", FeedPaging::background),
    ] {
        let mut reader = Reader::new(first, paging());
        let mut costs = vec![reader.poll(env).await];
        for _ in 1..POLLS {
            if probe {
                times(&env.server, RENEWAL, 1).await;
            }
            costs.push(reader.poll(env).await);
        }
        // Until a poll with no reset, which reads to the head, so that every commit is
        // delivered before the reference is compared.
        for _ in 0..POLLS {
            if reader.poll(env).await.resets() == 0 {
                break;
            }
        }
        let want = reference(env, first, &paging()).await;
        assert_eq!(
            reader.delivered, want,
            "{feed}, {what}: every commit once, in order"
        );
        eprintln!("{}", line(feed, what, &costs));
        each.push((feed, costs));
    }
    each
}

fn line(feed: &str, what: &str, costs: &[Cost]) -> String {
    format!(
        "{feed:>10}, {what}: resets {:?}, delivered {:?}, queries {:?}, KiB {:?}",
        costs.iter().map(|c| c.resets()).collect::<Vec<_>>(),
        costs.iter().map(|c| c.delivered).collect::<Vec<_>>(),
        costs.iter().map(|c| c.queries).collect::<Vec<_>>(),
        costs.iter().map(|c| c.bytes / 1024).collect::<Vec<_>>(),
    )
}

/// Whether a poll after the first passed the limit, reconnected, or, with a commit written
/// before it (`probe`), delivered nothing.
fn repeats(costs: &[Cost], probe: bool) -> bool {
    costs[1..]
        .iter()
        .any(|c| c.resets() > 0 || c.reconnects > 0 || (probe && c.delivered == 0))
}

/// For each position of the burst, both readers each poll [`POLLS`] times after the writes.
/// The first poll may pass the limit once; no later poll passes it again, so none is a poll
/// that delivers nothing, and each reader delivers every commit once, in order.
#[tokio::test]
async fn a_burst_in_the_overlap_resets_a_reader_once_not_at_each_poll() {
    let Some(env) = env(CAP).await else {
        return;
    };
    let mut repeated = Vec::new();
    for small in POSITIONS {
        let first = Versionstamp::at(Timestamp::now()).unwrap();
        times(&env.server, RENEWAL, small).await;
        times(&env.server, LARGE, BURST).await;
        times(&env.server, RENEWAL, AFTER).await;
        let what = format!("{small} small first");
        for (feed, costs) in follow(&env, first, &what, true).await {
            assert!(costs[0].resets() <= 1, "{}", line(feed, &what, &costs));
            if repeats(&costs, true) {
                repeated.push(format!("{}; {costs:?}", line(feed, &what, &costs)));
            }
        }
    }
    assert!(
        repeated.is_empty(),
        "a reread of the overlap passed the limit again:\n{}",
        repeated.join("\n")
    );
}

/// A text of `kib` KiB, in halves: `string::repeat` makes at most 1 MiB.
fn text(kib: usize) -> String {
    format!(
        "string::repeat('m', {0}) + string::repeat('m', {0})",
        kib * 512
    )
}

/// An event of `kib` KiB.
fn event_of(kib: usize) -> String {
    format!(
        "CREATE event SET actor = 'admin', machine = 'musterd', verb = 'expired', \
         at = time::now(), after = {{ text: {} }} RETURN NONE;",
        text(kib)
    )
}

/// A commit of `task`'s alone of `kib` KiB: the renewed task with a body that large, then a
/// commit that empties it again.
fn task_of(kib: usize) -> String {
    format!(
        "UPDATE task:['small', 1] SET body = {} RETURN NONE; \
         UPDATE task:['small', 1] SET body = '' RETURN NONE;",
        text(kib)
    )
}

/// Under a limit of 8 MiB, where a renewal's change set is under a thousandth of the budget as
/// in production: 500 renewals, then commits over the budget or near it (the audit of #814's
/// cases), then 150 renewals, and no commit after them. No reread passes the limit. The
/// background reader's, whose one table holds every commit, reads the renewals many to a page,
/// at most [`REREAD_QUERIES`] queries a reread poll, and the public reader's costs at most a
/// tenth more than its first pass. (Its pages of `task` are as small as its pages of `event`,
/// which here keep reaching the event over the budget, so it reads the renewals before the
/// event one a page, on its first pass as on each reread: both tables' pages are one size,
/// GitHub #835.) Sizing a reread only by the commits over a thousandth of the budget cost 509
/// queries a background reread poll in the event case, which its bound catches; the public
/// bound doesn't (516, against a first pass of about as many).
///
/// A reread reads only the 5 s of stamps before the last commit, so a case puts the renewals
/// before its large commit in the reread window only if its writes take under 5 s. The event
/// cases' do; a `task` commit of 1.5 MiB alone often takes several seconds to write in a debug
/// build, so that case's window rarely holds the 500 renewals, and sometimes not the large
/// commit. It checks that no reread passes the limit or loses or repeats a commit, not what
/// reading small commits before a large one costs: the event case does that here, and
/// `muster-store`'s unit test `rereading_a_known_feed_…` with the large commit in either table.
#[tokio::test]
async fn at_production_scale_a_reread_reads_small_commits_many_to_a_page() {
    let Some(env) = env(LARGER_CAP).await else {
        return;
    };
    let mut wrong = Vec::new();
    for (what, large, n) in [
        ("one 1.5 MiB event", event_of(1536), 1),
        ("one 1.5 MiB task", task_of(1536), 1),
        ("40 events of 480 KiB", event_of(480), 40),
    ] {
        let first = Versionstamp::at(Timestamp::now()).unwrap();
        times(&env.server, RENEWAL, 500).await;
        times(&env.server, &large, n).await;
        times(&env.server, RENEWAL, AFTER).await;
        let what = format!("500 small, {what}");
        for (feed, costs) in follow(&env, first, &what, false).await {
            // Rereads from the third poll: the first is a first pass, which may pass the limit
            // once (#705), and the second then walks the span that failed one change set a page,
            // so it may cost as much as a first pass.
            let most = costs[2..].iter().map(|c| c.queries).max().unwrap_or(0);
            let bound = if feed == "background" {
                REREAD_QUERIES
            } else {
                costs[0].queries + costs[0].queries / 10
            };
            if repeats(&costs, false) || most > bound {
                wrong.push(line(feed, &what, &costs));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The most `SHOW CHANGES` queries a background reader's reread poll of the second test may send:
/// about 650 commits, most of them read many to a page.
const REREAD_QUERIES: u64 = 100;
