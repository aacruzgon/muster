//! The throwaway SurrealDB: it starts, answers, survives `SIGKILL` with its data, mirrors
//! production's users, and is gone after `Drop`. Each test skips, with a message, when there is
//! no `surreal` binary, unless `MUSTER_REQUIRE_SURREAL=1` (CI), and then fails.

use std::net::TcpStream as StdTcpStream;
use std::path::PathBuf;
use std::time::Duration;

use muster_testkit::surreal::{
    DATABASE, NAMESPACE, Provision, ScratchConfig, ScratchServer, Storage, SurrealError,
};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn is_open(addr: std::net::SocketAddr) -> bool {
    StdTcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok()
}

/// Whether `pid` is still in the process table (running or unreaped zombie).
///
/// Uses POSIX `kill -0` rather than `/proc/{pid}`, which macOS lacks, and avoids `ps`,
/// which is setuid root on macOS and fails under sandboxes.
fn process_exists(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("running kill -0")
        .success()
}

#[tokio::test]
async fn starts_answers_a_query_and_is_gone_after_drop() {
    let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
        return;
    };
    let addr = server.addr();
    let pid = server.pid().expect("running");
    let scratch: PathBuf = server.scratch_dir().to_owned();
    let data = server.data_dir().expect("surrealkv keeps a data dir");
    assert!(addr.ip().is_loopback());
    assert!(is_open(addr), "the port answers while the server is up");

    let result = server.sql("RETURN 1 + 1").await.unwrap();
    assert_eq!(result, vec![json!(2)]);
    assert!(data.exists(), "the data is on disk while the server runs");
    assert!(process_exists(pid), "the process is running");

    drop(server);
    assert!(!is_open(addr), "the port is closed after drop");
    assert!(!data.exists(), "the data dir is removed");
    assert!(!scratch.exists(), "the scratch dir is removed");
    assert!(!process_exists(pid), "the process is gone and reaped");
}

#[tokio::test]
async fn memory_storage_has_no_data_dir_and_cannot_restart() {
    let Some(mut server) = ScratchServer::start_or_skip(Storage::Memory).await else {
        return;
    };
    assert!(server.data_dir().is_none());
    assert_eq!(server.sql("RETURN 7").await.unwrap(), vec![json!(7)]);
    server.kill().unwrap();
    assert!(matches!(
        server.restart().await,
        Err(SurrealError::NotRestartable)
    ));
}

#[tokio::test]
async fn two_servers_get_different_ports_and_passwords() {
    let Some(a) = ScratchServer::start_or_skip(Storage::Memory).await else {
        return;
    };
    let Some(b) = ScratchServer::start_or_skip(Storage::Memory).await else {
        return;
    };
    assert_ne!(a.addr().port(), b.addr().port());
    assert_ne!(a.root().password, b.root().password);
    // A's root login doesn't open B, and B's own does: the servers don't share credentials.
    assert!(matches!(
        b.signin_root(a.root()).await,
        Err(SurrealError::Answer { .. })
    ));
    b.signin_root(b.root()).await.unwrap();
}

/// Two servers started at the same instant are two servers, though `fastrand`, which picks
/// their ports, holds the same seed in both. It seeds itself from the clock and the thread's
/// number alone, so two test processes can come to the same one (GitHub #749): both servers
/// then took one port and one root password, and the second test's setup found the first's
/// server in place of its own and failed on it, "The namespace 'muster' already exists".
#[test]
fn servers_started_together_with_one_seed_are_not_taken_for_each_other() {
    let together = std::sync::Barrier::new(2);
    let start = || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        fastrand::seed(749);
        together.wait();
        runtime.block_on(ScratchServer::start_or_skip(Storage::Memory))
    };
    // Both are kept until both have started.
    let servers = std::thread::scope(|scope| {
        let both = [scope.spawn(start), scope.spawn(start)];
        both.map(|thread| thread.join().unwrap())
    });
    if let [Some(one), Some(other)] = servers {
        assert_ne!(one.addr(), other.addr(), "each on its own port");
        assert_ne!(
            one.root().password,
            other.root().password,
            "each with its own root password"
        );
    }
}

#[tokio::test]
async fn a_committed_write_survives_sigkill_and_a_restart_on_the_same_data() {
    let Some(mut server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
        return;
    };
    let (port, data) = (server.addr().port(), server.data_dir().unwrap());
    // The database is STRICT, as production's is, so the table is defined first.
    server
        .sql("DEFINE TABLE note SCHEMALESS; CREATE note:kept SET body = 'acknowledged'")
        .await
        .unwrap();
    let before = server.pid().unwrap();

    server.kill().unwrap();
    assert!(!server.is_running());
    assert!(server.pid().is_none());
    assert!(
        !is_open(server.addr()),
        "the killed server no longer answers"
    );
    assert!(data.exists(), "a kill leaves the data");
    assert!(matches!(server.kill(), Err(SurrealError::NotRunning)));

    server.restart().await.unwrap();
    assert_eq!(server.addr().port(), port, "the restart reuses the port");
    assert_ne!(server.pid().unwrap(), before);
    let rows = server
        .sql("SELECT VALUE body FROM note:kept")
        .await
        .unwrap();
    assert_eq!(rows, vec![json!(["acknowledged"])]);
    // The users defined at the first start are in the data, so they still sign in.
    let admin = server.muster_admin().unwrap().clone();
    assert_eq!(
        server.sql_as(&admin, "RETURN 1").await.unwrap(),
        vec![json!(1)]
    );
}

/// Another listener took the killed server's port, as another test's server can between a
/// kill and a restart. Its answers must not be taken for this server's: the restart fails
/// instead of handing back a server that isn't running.
#[tokio::test]
async fn a_restart_does_not_take_another_listener_on_its_port_for_the_server() {
    let Some(mut server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
        return;
    };
    server.kill().unwrap();
    let impostor = TcpListener::bind(server.addr()).await.unwrap();
    let answering = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = impostor.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0_u8; 4096];
                // One read is enough: the answer is the same whatever was asked.
                let _request = stream.read(&mut buf).await;
                stream
                    .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .ok();
            });
        }
    });
    let restarted = server.restart().await;
    answering.abort();
    assert!(
        matches!(restarted, Err(SurrealError::NotReady { .. })),
        "{restarted:?}"
    );
    assert!(!server.is_running());
}

#[tokio::test]
async fn restart_refuses_a_server_that_is_still_running() {
    let Some(mut server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
        return;
    };
    assert!(matches!(
        server.restart().await,
        Err(SurrealError::StillRunning)
    ));
}

#[tokio::test]
async fn a_failing_statement_is_reported_with_its_position() {
    let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
        return;
    };
    let error = server
        .sql("RETURN 1; THROW 'boom'; RETURN 3")
        .await
        .unwrap_err();
    assert!(
        matches!(&error, SurrealError::Query { index: 1, reported } if reported.contains("boom")),
        "{error:?}"
    );
}

#[tokio::test]
async fn token_sessions_work_as_they_do_against_production() {
    let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
        return;
    };
    let musterd = server.musterd().unwrap().clone();

    server.sql("DEFINE TABLE task SCHEMALESS").await.unwrap();

    // As S1's connection does: sign in as the database user, then work with its token
    // (`sql_as` signs in over `/signin` and sends the token as a bearer).
    server
        .sql_as(&musterd, "CREATE task:1 SET title = 'written by musterd'")
        .await
        .unwrap();
    assert_eq!(
        server
            .sql_as(&musterd, "SELECT VALUE title FROM ONLY task:1")
            .await
            .unwrap(),
        vec![json!("written by musterd")]
    );

    // The editor role can't define users, so a server that lost the role would show here.
    let denied = server
        .sql_as(
            &musterd,
            "DEFINE USER intruder ON DATABASE PASSWORD 'x' ROLES OWNER",
        )
        .await;
    assert!(denied.is_err(), "the editor must not define users");
}

#[tokio::test]
async fn each_database_user_has_only_its_role() {
    let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
        return;
    };
    let (admin, backup, musterd) = (
        server.muster_admin().unwrap().clone(),
        server.muster_backup().unwrap().clone(),
        server.musterd().unwrap().clone(),
    );
    // The owner defines things and the editor writes.
    server
        .sql_as(&admin, "DEFINE TABLE probe SCHEMALESS")
        .await
        .unwrap();
    server
        .sql_as(&musterd, "CREATE probe:1 SET n = 1")
        .await
        .unwrap();
    // The viewer reads and can't write.
    assert_eq!(
        server
            .sql_as(&backup, "SELECT VALUE n FROM probe")
            .await
            .unwrap(),
        vec![json!([1])]
    );
    // SurrealDB 4.0.1 refuses a viewer's write to an existing table silently: the statement
    // succeeds and changes nothing. Only a write that would create a table is an error. An
    // upgrade that changes either shows here.
    for write in [
        "CREATE probe:2 SET n = 2",
        "INSERT INTO probe { id: 3, n: 3 }",
        "UPSERT probe:4 SET n = 4",
        "UPDATE probe:1 SET n = 99",
        "DELETE probe:1",
    ] {
        assert_eq!(
            server.sql_as(&backup, write).await.unwrap(),
            vec![json!([])],
            "{write}"
        );
    }
    // The database is STRICT, so a write to an undefined table is refused before the role is
    // asked, for the viewer as for anyone.
    assert!(matches!(
        server.sql_as(&backup, "CREATE elsewhere:1 SET n = 1").await,
        Err(SurrealError::Query { index: 0, reported }) if reported.contains("does not exist")
    ));
    assert_eq!(
        server.sql("SELECT VALUE n FROM probe").await.unwrap(),
        vec![json!([1])],
        "nothing the viewer sent was written"
    );
    // A database user is bound to its namespace and database.
    assert!(matches!(
        server
            .signin_database("elsewhere", DATABASE, &musterd)
            .await,
        Err(SurrealError::Answer { .. })
    ));
    server
        .signin_database(NAMESPACE, DATABASE, &musterd)
        .await
        .unwrap();
}

#[tokio::test]
async fn bare_provisioning_defines_nothing_beyond_root() {
    let mut config = ScratchConfig::new(Storage::Memory);
    config.provision = Provision::Bare;
    let Some(server) = ScratchServer::start_or_skip_with(&config).await else {
        return;
    };
    assert!(server.musterd().is_none() && server.muster_admin().is_none());
    assert!(server.muster_backup().is_none());
    server.signin_root(server.root()).await.unwrap();
    // With `--no-defaults` and nothing provisioned, the datastore holds no namespace at all.
    let namespaces = server.sql("INFO FOR ROOT").await.unwrap();
    assert_eq!(namespaces[0]["namespaces"], json!({}), "{namespaces:?}");
}

#[tokio::test]
async fn dropping_a_killed_server_still_removes_its_data() {
    let Some(mut server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
        return;
    };
    let scratch = server.scratch_dir().to_owned();
    server.kill().unwrap();
    drop(server);
    assert!(!scratch.exists());
}

/// The server runs as production's unit runs it (docs/operations.md): its flags, the root
/// password only in its environment, a `STRICT` database, and users whose token and session
/// durations are written out.
///
/// It reads the server's command line from `/proc`, so it runs on Linux only; elsewhere it
/// skips, with a message, even under `MUSTER_REQUIRE_SURREAL=1`, since that variable says the
/// `surreal` binary must be there, not that every platform has `/proc`.
#[tokio::test]
async fn the_server_is_configured_as_production_is() {
    if !cfg!(target_os = "linux") {
        eprintln!(
            "skipping the_server_is_configured_as_production_is: it reads the server's command \
             line from /proc, which this platform doesn't have"
        );
        return;
    }
    let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
        return;
    };
    let pid = server.pid().unwrap();
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
    let args: Vec<String> = cmdline
        .split(|b| *b == 0)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    for flag in muster_testkit::surreal::SERVER_FLAGS {
        assert!(args.iter().any(|a| a == flag), "{flag} missing: {args:?}");
    }
    assert!(
        !args.iter().any(|a| a.contains(&server.root().password)),
        "the root password is on the command line: {args:?}"
    );
    // It works, so it was given: the sign-in above `start` used it.
    server.signin_root(server.root()).await.unwrap();

    let info = server.sql("INFO FOR NS; INFO FOR DB").await.unwrap();
    let database = info[0]["databases"][DATABASE].as_str().unwrap();
    assert!(database.contains(" STRICT"), "{database}");
    let users = info[1]["users"].as_object().unwrap();
    assert_eq!(users.len(), 3, "{users:?}");
    for (name, definition) in users {
        let definition = definition.as_str().unwrap();
        assert!(
            definition.contains(muster_testkit::surreal::USER_DURATIONS),
            "{name}: {definition}"
        );
    }
}
