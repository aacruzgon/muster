//! Tests of the admin commands, run whole through `execute`, against scratch SurrealDB
//! servers and the admin socket. The tests that need a server skip without a `surreal`
//! binary, and fail without one when `MUSTER_REQUIRE_SURREAL=1` (docs/testing.md).

mod archive;
mod define_users;
mod expire;
mod migrate;
mod restore;
mod runs;
mod socket;
mod tokens;
mod verify;
mod verify_pages;

use std::fs::{self, File};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    AgentId, IdempotencyKey, Lease, Priority, ProjectKey, ProjectName, TaskId, TaskKind, Title,
};
use muster_store::{
    ClaimRequest, ClaimTarget, NewTask, RequestHash, Store, StoredResponse, SurrealStore,
    WriteContext, Written,
};
use muster_testkit::surreal::{
    DATABASE, Locator, NAMESPACE, Provision, ScratchConfig, ScratchServer, Storage,
};
use serde_json::Value;
use tempfile::TempDir;
use tokio::task::JoinHandle;

use super::define_users::USERS;
use super::env::Env;
use super::error::AdminError;
use super::socket as admin_socket;
use super::verify::Manifest;
use super::{Admin, execute};
use crate::AppState;
use crate::auth::MachineTokens;
use crate::config::Config;

/// A scratch directory standing for the PC's: `musterd.toml` and the password files, a home
/// and a runtime directory, and the environment that names them.
pub(super) struct Rig {
    pub(super) dir: TempDir,
    pub(super) env: Env,
    pub(super) config: PathBuf,
}

/// What a command printed and how it ended.
#[derive(Debug)]
pub(super) struct Ran {
    pub(super) result: Result<(), AdminError>,
    pub(super) out: String,
    pub(super) notes: String,
}

impl Ran {
    /// The output of a command that succeeded.
    pub(super) fn ok(self) -> String {
        match self.result {
            Ok(()) => self.out,
            Err(error) => panic!("{:#}\n{}", anyhow::Error::new(error), self.out),
        }
    }

    /// The error of a command that failed.
    pub(super) fn err(self) -> AdminError {
        match self.result {
            Ok(()) => panic!("succeeded: {}", self.out),
            Err(error) => error,
        }
    }
}

/// An error with its causes, as `musterd` prints it.
pub(super) fn chain(error: AdminError) -> String {
    format!("{:#}", anyhow::Error::new(error))
}

impl Rig {
    /// A rig whose configuration names the database at `address` (`host:port`).
    pub(super) fn new(address: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("musterd.toml");
        std::fs::write(
            &config,
            format!(
                "bind = \"127.0.0.1:7070\"\n\
                 allowed_peers = [\"host-b\"]\n\
                 machine_tokens = \"{}\"\n\
                 database_url = \"ws://{address}\"\n\
                 database_user = \"musterd\"\n",
                dir.path().join("state/machine-tokens.toml").display()
            ),
        )
        .unwrap();
        let env = Env {
            runtime_dir: Some(dir.path().join("run")),
            other_runtime_dirs: vec![dir.path().join("other-run")],
            home: Some(dir.path().join("home")),
            surreal_bin: Locator::from_env().resolve().ok(),
            root_password_file: dir.path().join("root.pass"),
        };
        Self { dir, env, config }
    }

    /// A rig for `server`, with its users' passwords in the password files when it has
    /// users, and its root password.
    pub(super) fn of(server: &ScratchServer) -> Self {
        let rig = Self::new(&server.address());
        rig.password("root.pass", &server.root().password);
        for (user, login) in USERS.into_iter().zip([
            server.musterd(),
            server.muster_admin(),
            server.muster_backup(),
        ]) {
            if let Some(login) = login {
                rig.password(user.password_file, &login.password);
            }
        }
        rig
    }

    /// Writes the password file `name`.
    pub(super) fn password(&self, name: &str, password: &str) {
        crate::tests::write_secret(&self.dir.path().join(name), format!("{password}\n"));
    }

    /// Runs `command` in the rig's environment.
    pub(super) async fn run(&self, command: Admin) -> Ran {
        let (mut out, mut notes) = (Vec::new(), Vec::new());
        let result = execute(&command, &self.config, &self.env, &mut out, &mut notes).await;
        Ran {
            result,
            out: String::from_utf8(out).unwrap(),
            notes: String::from_utf8(notes).unwrap(),
        }
    }

    /// The loaded configuration.
    pub(super) fn loaded(&self) -> Config {
        Config::load(&self.config).unwrap()
    }

    /// The admin socket's path in the rig's runtime directory.
    pub(super) fn socket(&self) -> PathBuf {
        admin_socket::path_in(&self.env).unwrap()
    }

    /// Where the pre-migration exports go.
    pub(super) fn exports(&self) -> Vec<PathBuf> {
        let directory = self.dir.path().join("home/.local/share/muster/exports");
        let mut found: Vec<PathBuf> = std::fs::read_dir(directory)
            .map(|entries| entries.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default();
        found.sort();
        found
    }

    /// A listener on the admin socket that accepts connections and does nothing with them,
    /// as a running `musterd`'s socket answers.
    pub(super) fn fake_socket(&self) -> std::os::unix::net::UnixListener {
        let path = self.socket();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::net::UnixListener::bind(path).unwrap()
    }

    /// An independent handle holding the exclusive lock, as a running server does.
    pub(super) fn hold_socket_lock(&self) -> File {
        let path = self.socket();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path.with_added_extension("lock"))
            .unwrap();
        lock.try_lock().unwrap();
        lock
    }

    /// Leaves a socket file that nothing has listened on.
    pub(super) fn stale_socket(&self) {
        let path = self.socket();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let socket =
            socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
        socket
            .bind(&socket2::SockAddr::unix(path).unwrap())
            .unwrap();
    }

    /// Serves the admin socket over `store` and `tokens`, as `musterd` does, and waits until
    /// it answers.
    pub(super) async fn serve<S: Store + 'static>(
        &self,
        state: AppState<S>,
        tokens: Arc<MachineTokens>,
    ) -> Served {
        let bound = admin_socket::bind(&self.socket()).await.unwrap();
        let task = tokio::spawn(async move { match bound.serve(state, tokens).await {} });
        Served { task }
    }

    /// Writes a manifest of the binary's schema with these counts.
    pub(super) fn manifest(&self, tasks: u64, events: u64) -> PathBuf {
        let path = self.dir.path().join(format!("m-{tasks}-{events}.json"));
        let manifest = Manifest {
            schema_version: muster_store::schema::latest(),
            tasks,
            events,
        };
        std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        path
    }
}

/// A served admin socket, stopped when dropped.
pub(super) struct Served {
    task: JoinHandle<Result<(), admin_socket::SocketError>>,
}

impl Served {
    /// Stops it and waits until it is gone, its socket with it.
    pub(super) async fn stop(mut self) {
        self.task.abort();
        (&mut self.task).await.ok();
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) async fn wait_until_it_answers(path: &Path) {
    for _ in 0..500 {
        if tokio::net::UnixStream::connect(path).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "the socket never accepted a connection at {}",
        path.display()
    );
}

/// A file's permission bits.
pub(super) fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// A server on memory storage provisioned as `provision`, or `None` to skip the test.
pub(super) async fn server(provision: Provision) -> Option<ScratchServer> {
    let mut config = ScratchConfig::new(Storage::Memory);
    config.provision = provision;
    ScratchServer::start_or_skip_with(&config).await
}

/// A provisioned server whose database `migrate` has brought up to date, and its rig.
pub(super) async fn migrated() -> Option<(ScratchServer, Rig)> {
    let server = server(Provision::Muster).await?;
    let rig = Rig::of(&server);
    rig.run(Admin::Migrate).await.ok();
    Some((server, rig))
}

/// The store, signed in as `musterd`.
pub(super) async fn store(rig: &Rig, server: &ScratchServer) -> SurrealStore {
    SurrealStore::open(muster_testkit::surreal::patient(store_options(rig, server)))
        .await
        .unwrap()
}

/// [`store`]'s options with production's deadline, for a test of what the deadline does.
pub(super) fn store_options(rig: &Rig, server: &ScratchServer) -> muster_store::ConnectOptions {
    let login = server.musterd().unwrap();
    muster_store::ConnectOptions::new(
        rig.loaded().database_url,
        NAMESPACE,
        DATABASE,
        muster_store::Credentials::Database {
            username: login.username.clone(),
            password: muster_store::Password::new(login.password.clone()),
        },
    )
}

// ---- Writes through a store ---------------------------------------------------------

pub(super) fn agent(name: &str) -> AgentId {
    name.parse().unwrap()
}

/// A request from `who` now, with a key no other request in the process uses.
pub(super) fn by(who: &str) -> WriteContext {
    static KEYS: AtomicU32 = AtomicU32::new(0);
    let n = KEYS.fetch_add(1, Ordering::Relaxed);
    WriteContext {
        agent: agent(who),
        idempotency: IdempotencyKey::new(format!("admin-test-{n:06}")).unwrap(),
        request_hash: RequestHash([5; 32]),
        now: Timestamp::now(),
    }
}

pub(super) fn answered<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".to_owned(),
        body: b"{}".to_vec(),
    }
}

pub(super) fn fresh<T: std::fmt::Debug>(written: Written<T>) -> T {
    match written {
        Written::Fresh(value) => value,
        Written::Replayed(response) => panic!("replayed: {response:?}"),
    }
}

pub(super) async fn project(store: &impl Store, key: &str) -> ProjectKey {
    let key: ProjectKey = key.parse().unwrap();
    let name = ProjectName::new(key.to_string()).unwrap();
    fresh(
        store
            .create_project(&by("mac:orch"), key.clone(), name, &answered)
            .await
            .unwrap(),
    );
    key
}

pub(super) fn new_task(project: &ProjectKey, title: &str) -> NewTask {
    NewTask {
        project: project.clone(),
        title: Title::new(title).unwrap(),
        body: "a brief".to_owned(),
        kind: TaskKind::Task,
        priority: Priority::DEFAULT,
        labels: ["server".to_owned()].into(),
        acceptance: vec!["it works".to_owned()],
        files: vec!["src/lib.rs".to_owned()],
        blocks: Vec::new(),
        parent: None,
    }
}

pub(super) async fn task(store: &impl Store, new: NewTask) -> TaskId {
    fresh(
        store
            .create_task(&by("mac:orch"), new, &answered)
            .await
            .unwrap(),
    )
    .id
}

/// Claims `id` for `who` with an hour's lease: live long after the test ends.
pub(super) async fn claim(store: &impl Store, who: &str, id: &TaskId) {
    let request = ClaimRequest {
        target: ClaimTarget::Task(id.clone()),
        lease: Lease::new(SignedDuration::from_hours(1)).unwrap(),
    };
    let _ = fresh(store.claim(&by(who), request, &answered).await.unwrap());
}

/// The rows a query returns, as root.
pub(super) async fn rows(server: &ScratchServer, query: &str) -> Value {
    server.sql(query).await.unwrap().remove(0)
}
