//! A burst in the overlap costs a reader one reset, not one at each poll (GitHub #721), against
//! a real `surreal start` (4.0.1).
//!
//! Every reader of `musterd` that follows the feed (each `GET /v1/stream`, the notifier and
//! the search keeper) does it with a [`Follower`], which at each poll reads again from 5 s of
//! stamps before the newest it delivered (ADR 0004). A burst of large commits inside that
//! window was read again at each poll, with pages sized for the small commits around it, so
//! once a burst had made a page pass the reply limit, later polls could pass it again.
//!
//! The limit here is 1 MiB, as in `muster-store`'s `reply_cap` tests: production's 64 MiB and
//! its commits scaled down 64 times. The burst is the #705 re-audit's: small renewals, 40
//! events of 60 KiB, then 150 small renewals, read after they are written, with the burst at
//! each of the re-audit's seven positions. The tests count what each reader's polls cost
//! (resets, `SHOW CHANGES` queries, bytes from the server), never wall-clock time.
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

/// The tests' limit on one reply.
const CAP: usize = 1 << 20;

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

async fn env() -> Option<Env> {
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
    capped.max_reply = CAP;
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

/// For each position of the burst, a public reader (a stream's) and a background one (the
/// notifier's and the search keeper's) each poll [`POLLS`] times after the writes, with one
/// renewal written before each poll after the first. The first poll may pass the limit once; no
/// later poll passes it again, so none is a poll that delivers nothing, and each reader
/// delivers every commit once, in order.
#[tokio::test]
async fn a_burst_in_the_overlap_resets_a_reader_once_not_at_each_poll() {
    let Some(env) = env().await else {
        return;
    };
    let mut repeated = Vec::new();
    for small in POSITIONS {
        let first = Versionstamp::at(Timestamp::now()).unwrap();
        times(&env.server, RENEWAL, small).await;
        times(&env.server, LARGE, BURST).await;
        times(&env.server, RENEWAL, AFTER).await;
        for (feed, paging) in [
            ("public", FeedPaging::new as fn() -> FeedPaging),
            ("background", FeedPaging::background),
        ] {
            let mut reader = Reader::new(first, paging());
            let mut costs = vec![reader.poll(&env).await];
            for _ in 1..POLLS {
                times(&env.server, RENEWAL, 1).await;
                costs.push(reader.poll(&env).await);
            }
            // Until a poll with no reset, which reads to the head, so that every commit is
            // delivered before the reference is compared.
            for _ in 0..POLLS {
                if reader.poll(&env).await.resets() == 0 {
                    break;
                }
            }
            let want = reference(&env, first, &paging()).await;
            assert_eq!(
                reader.delivered, want,
                "{feed}, {small} first: every commit once, in order"
            );
            let line = format!(
                "{feed:>10}, {small} small first: resets {:?}, delivered {:?}, queries {:?}, \
                 KiB {:?}",
                costs.iter().map(|c| c.resets()).collect::<Vec<_>>(),
                costs.iter().map(|c| c.delivered).collect::<Vec<_>>(),
                costs.iter().map(|c| c.queries).collect::<Vec<_>>(),
                costs.iter().map(|c| c.bytes / 1024).collect::<Vec<_>>(),
            );
            eprintln!("{line}");
            assert!(costs[0].resets() <= 1, "{line}");
            if costs[1..]
                .iter()
                .any(|c| c.resets() > 0 || c.reconnects > 0 || c.delivered == 0)
            {
                repeated.push(format!("{line}; {costs:?}"));
            }
        }
    }
    assert!(
        repeated.is_empty(),
        "a reread of the overlap passed the limit again:\n{}",
        repeated.join("\n")
    );
}
