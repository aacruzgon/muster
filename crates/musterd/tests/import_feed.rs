//! Import recovery through both real background readers, without a route handoff.

use core::num::NonZeroU32;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use muster_core::{
    NoticeKind, Priority, Project, SearchText, Subscription, TaskId, TaskKind, Title, Versionstamp,
};
use muster_store::{
    ConnectOptions, Connection, Credentials, ImportFile, InboxQuery, NewTask, Password,
    RequestHash, Store, StoredResponse, SurrealStore, WriteContext, migrate,
};
use muster_testkit::surreal::{DATABASE, NAMESPACE, ScratchServer, Storage};
use musterd::{AppState, config::Config, notifier, search_index};
use serde_json::json;

fn context(key: &str) -> WriteContext {
    WriteContext {
        agent: "mac:writer".parse().unwrap(),
        idempotency: key.parse().unwrap(),
        request_hash: RequestHash([1; 32]),
        now: Timestamp::now(),
    }
}

fn response<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".into(),
        body: b"{}".to_vec(),
    }
}

async fn ordinary(store: &SurrealStore, key: &str) {
    let new = NewTask {
        project: "ordinary".parse().unwrap(),
        title: Title::new(key).unwrap(),
        body: String::new(),
        kind: TaskKind::Task,
        priority: Priority::DEFAULT,
        labels: BTreeSet::new(),
        acceptance: vec![],
        files: vec![],
        blocks: vec![],
        parent: None,
    };
    let _ = store
        .create_task(&context(key), new, &response)
        .await
        .unwrap();
}

async fn inbox(store: &SurrealStore) -> Vec<muster_core::Notice> {
    store
        .inbox(&InboxQuery {
            agent: "mac:reader".parse().unwrap(),
            after: None,
            limit: NonZeroU32::new(100).unwrap(),
        })
        .await
        .unwrap()
        .notices
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one end-to-end recovery scenario includes both background readers, idle polls and restart"
)]
async fn import_marker_recovers_search_and_adjacent_notices_once_even_after_restart() {
    let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
        return;
    };
    let options = |user: &muster_testkit::surreal::Login| {
        muster_testkit::surreal::patient(ConnectOptions::new(
            format!("ws://{}", server.address()),
            NAMESPACE,
            DATABASE,
            Credentials::Database {
                username: user.username.clone(),
                password: Password::new(user.password.clone()),
            },
        ))
    };
    let admin = Connection::open(&options(server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    // Past the overlap, so the keeper's start doesn't build again for a database younger
    // than it (search_index's identity check): only the import's marker may rebuild.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let store = Arc::new(
        SurrealStore::open(options(server.musterd().unwrap()))
            .await
            .unwrap(),
    );
    let dir = tempfile::tempdir().unwrap();
    let cursor = dir.path().join("cursor");
    let index = dir.path().join("index");
    let config = Config::parse(
        &format!(
            "bind = \"127.0.0.1:27001\"\nallowed_peers = [\"unused\"]\nmachine_tokens = \"{}\"\n\
        database_url = \"ws://{}\"\ndatabase_user = \"musterd\"\nnotifier_cursor = \"{}\"\n\
        search_index = \"{}\"\nnotifier_batch = \"PT0.01S\"\n",
            dir.path().join("tokens").display(),
            server.address(),
            cursor.display(),
            index.display()
        ),
        Path::new("musterd.toml"),
        None,
    )
    .unwrap();
    let state = AppState::new(Arc::clone(&store), config.clone());
    let keeper = tokio::spawn(search_index::run(state.clone()));
    let _ = tokio::time::timeout(Duration::from_secs(30), state.search().wait_ready())
        .await
        .unwrap()
        .unwrap();
    keeper.abort();
    let _ = keeper.await;
    // An already committed index exists, but none of the following writes will be handed
    // to it. This is a crash between the database commit and the import route's ask for a
    // build: the keeper finds the import's marker in the feed and builds the index again.
    drop(state);
    notifier::write_cursor(&cursor, Versionstamp::at(Timestamp::now()).unwrap()).unwrap();
    let _ = store
        .create_project(
            &context("project"),
            "ordinary".parse().unwrap(),
            "Ordinary".parse().unwrap(),
            &response,
        )
        .await
        .unwrap();
    let _ = store
        .subscribe(
            &context("subscribe"),
            Subscription {
                agent: "mac:reader".parse().unwrap(),
                project: None,
                notices: [NoticeKind::Ready].into_iter().collect(),
                expires_at: None,
            },
            &response,
        )
        .await
        .unwrap();
    ordinary(&store, "beforemarker").await;
    let now = Timestamp::now();
    let mut file = ImportFile::default();
    file.projects.push((
        1,
        Project {
            key: "imported".parse().unwrap(),
            name: "Imported".parse().unwrap(),
            repos: vec![],
            next_number: muster_core::TaskNumber::new(NonZeroU32::new(3).unwrap()),
            roadmap: None,
            created_at: now,
        },
    ));
    // Longer than search indexes: the word at its end is in no index.
    let body = format!("{}pastthecap", "recoveredtext ".repeat(6000));
    for n in 1..=2 {
        file.tasks.push((
            n + 1,
            serde_json::from_value(json!({
            "id": format!("imported-{n}"), "title":"importword", "body":&body,
                "status":"open", "claim_epoch":0, "rev":1, "created_at":now, "updated_at":now
            }))
            .unwrap(),
        ));
    }
    let _ = store
        .import(&context("import"), &file, &response)
        .await
        .unwrap();
    ordinary(&store, "aftermarker").await;
    let feed_store = Arc::new(
        SurrealStore::open(ConnectOptions {
            max_reply: 4096,
            ..options(server.musterd().unwrap())
        })
        .await
        .unwrap(),
    );
    let state =
        AppState::new(Arc::clone(&store), config.clone()).with_feed_store(Arc::clone(&feed_store));
    let keeper = tokio::spawn(search_index::run(state.clone()));
    let notices = tokio::spawn(notifier::run(state.clone()));
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(index) = state.search().fresh().await {
                let hits = index
                    .search(
                        None,
                        &SearchText::new("importword").unwrap(),
                        NonZeroU32::MAX,
                    )
                    .unwrap();
                if hits.len() == 2 && inbox(&store).await.len() == 2 {
                    // The keeper's build and the store's own indexes read the imported
                    // bodies as far as search indexes them.
                    let past = SearchText::new("pastthecap").unwrap();
                    assert_eq!(index.search(None, &past, NonZeroU32::MAX).unwrap(), []);
                    let found = store.search(None, &past, NonZeroU32::MAX).await.unwrap();
                    assert_eq!(found, []);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the marker recovers the import, and the adjacent commits notify");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let got: BTreeSet<TaskId> = inbox(&store)
        .await
        .into_iter()
        .map(|n| n.task.unwrap())
        .collect();
    assert_eq!(
        got,
        ["ordinary-1".parse().unwrap(), "ordinary-2".parse().unwrap()].into()
    );
    assert_eq!(
        inbox(&store).await.len(),
        2,
        "idle overlap reads add no notices"
    );
    notices.abort();
    let _ = notices.await;
    keeper.abort();
    let _ = keeper.await;
    drop(state);
    let restarted = AppState::new(Arc::clone(&store), config).with_feed_store(feed_store);
    let notices = tokio::spawn(notifier::run(restarted));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(inbox(&store).await.len(), 2, "a restart repeats no notice");
    notices.abort();
    let _ = notices.await;
}
