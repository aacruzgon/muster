//! A throwaway `surreal start` for the tests that need the real server. Shared like
//! `runtime.rs`, and for the same reason it names neither `muster_store` nor
//! `muster-testkit`. T1's harness in `muster-testkit` replaces it later.

use core::sync::atomic::{AtomicU16, Ordering};
use core::time::Duration;
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

/// The SurrealDB 4.0.1 binary: `MUSTER_SURREAL`, or `~/.local/opt/surreal-4.0.1/surreal`.
pub(crate) fn surreal_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("MUSTER_SURREAL") {
        return PathBuf::from(path);
    }
    let home = std::env::var_os("HOME").expect("HOME is set");
    PathBuf::from(home).join(".local/opt/surreal-4.0.1/surreal")
}

static NEXT: AtomicU16 = AtomicU16::new(0);

/// A throwaway `surreal start` on 127.0.0.1, a port in 18100–18199, with its data under
/// `/tmp/muster-s1-<pid>/<n>/`. Dropping it kills the server by its pid and removes the
/// directory.
#[derive(Debug)]
pub(crate) struct Server {
    child: Child,
    /// The port it listens on.
    pub(crate) port: u16,
    /// Its root password.
    pub(crate) root_password: String,
    dir: PathBuf,
}

impl Server {
    /// Starts a server and waits until it accepts connections.
    ///
    /// # Panics
    ///
    /// When no port in the range is free or the server doesn't come up within 20 seconds.
    pub(crate) fn start() -> Self {
        let pid = std::process::id();
        for _ in 0..100 {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let offset = u16::try_from((u32::from(n) + pid) % 100).expect("below 100");
            let port = 18100 + offset;
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                continue; // someone else's
            }
            if let Some(server) = Self::try_start(pid, n, port) {
                return server;
            }
        }
        panic!("no free port in 18100-18199 for a test SurrealDB");
    }

    fn try_start(pid: u32, n: u16, port: u16) -> Option<Self> {
        let dir = PathBuf::from(format!("/tmp/muster-s1-{pid}/{n}"));
        std::fs::create_dir_all(&dir).expect("a data directory");
        let root_password = format!("root-s1-{pid}-{n}");
        let log = std::fs::File::create(dir.join("server.log")).expect("a log file");
        let mut child = Command::new(surreal_binary())
            .arg("start")
            .args(["--username", "root", "--password", &root_password])
            .args(["--bind", &format!("127.0.0.1:{port}")])
            .args(["--log", "info"])
            .arg(format!("surrealkv:{}", dir.join("db").display()))
            .stdin(Stdio::null())
            .stdout(log.try_clone().expect("a log handle"))
            .stderr(log)
            .spawn()
            .unwrap_or_else(|e| panic!("starting {}: {e}", surreal_binary().display()));
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                // Exited: most likely the port was taken in the meantime.
                let _ = std::fs::remove_dir_all(&dir);
                return None;
            }
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return Some(Self {
                    child,
                    port,
                    root_password,
                    dir,
                });
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
        let log = std::fs::read_to_string(dir.join("server.log")).unwrap_or_default();
        panic!("the test SurrealDB on port {port} didn't come up:\n{log}");
    }

    /// The WebSocket endpoint.
    pub(crate) fn endpoint(&self) -> String {
        format!("ws://127.0.0.1:{}", self.port)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // Stopped by its own pid: the child we started, never by name.
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
        if let Some(parent) = self.dir.parent() {
            // Removes `/tmp/muster-s1-<pid>` once its last server is gone; fails harmlessly
            // while another is still running.
            let _ = std::fs::remove_dir(parent);
        }
    }
}

/// A database user to define on the test database.
#[derive(Debug, Clone, Copy)]
pub(crate) struct User<'a> {
    /// Its name.
    pub(crate) name: &'a str,
    /// Its password: letters, digits and `-` only, since it is written into the statement.
    pub(crate) password: &'a str,
    /// `EDITOR`, `OWNER` or `VIEWER`.
    pub(crate) role: &'a str,
    /// Its `DURATION FOR TOKEN`, in SurrealQL (`1h`, `3s`).
    pub(crate) token: &'a str,
}

impl Server {
    /// A root connection to the server, on `namespace` and `database`, which it defines.
    pub(crate) async fn root(
        &self,
        namespace: &str,
        database: &str,
    ) -> surrealdb::Surreal<surrealdb::engine::any::Any> {
        let db = surrealdb::engine::any::connect(self.endpoint())
            .await
            .expect("a root connection");
        db.signin(surrealdb::opt::auth::Root {
            username: "root".to_owned(),
            password: self.root_password.clone(),
        })
        .await
        .expect("root signs in");
        db.query(format!(
            "DEFINE NAMESPACE IF NOT EXISTS {namespace}; USE NS {namespace}; \
             DEFINE DATABASE IF NOT EXISTS {database};"
        ))
        .await
        .and_then(surrealdb::IndexedResults::check)
        .expect("the namespace and database");
        db.use_ns(namespace)
            .use_db(database)
            .await
            .expect("use the test database");
        db
    }

    /// Defines `users` on `namespace`/`database` as root, as `musterd admin define-users`
    /// will (docs/security.md).
    pub(crate) async fn define_users(&self, namespace: &str, database: &str, users: &[User<'_>]) {
        let db = self.root(namespace, database).await;
        for u in users {
            assert!(
                u.password
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-'),
                "a test password is written into the statement"
            );
            db.query(format!(
                "DEFINE USER OVERWRITE {} ON DATABASE PASSWORD '{}' ROLES {} \
                 DURATION FOR TOKEN {}, FOR SESSION NONE;",
                u.name, u.password, u.role, u.token
            ))
            .await
            .and_then(surrealdb::IndexedResults::check)
            .expect("the user is defined");
        }
    }
}
