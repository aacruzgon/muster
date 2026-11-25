//! Where S7 keeps its data and how it reaches the server `server.sh` started.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use surrealdb::Surreal;
use surrealdb::engine::remote::ws::{Client, Ws};
use surrealdb::opt::auth::{Database, Root};

pub const NAMESPACE: &str = "muster";
pub const DATABASE: &str = "main";

/// `$S7_DATA`, default `~/muster-scratch/s7`.
pub fn data_dir() -> PathBuf {
    std::env::var_os("S7_DATA").map_or_else(
        || PathBuf::from(std::env::var("HOME").unwrap()).join("muster-scratch/s7"),
        PathBuf::from,
    )
}

/// `$S7_RESULTS`, default `spikes/s7/results` beside this crate.
pub fn results_dir() -> PathBuf {
    std::env::var_os("S7_RESULTS").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("results"),
        PathBuf::from,
    )
}

pub fn address() -> String {
    format!(
        "127.0.0.1:{}",
        std::env::var("S7_PORT").unwrap_or_else(|_| "18777".to_owned())
    )
}

/// The database users' passwords, made once per data directory.
#[derive(Debug, Serialize, Deserialize)]
pub struct Users {
    pub musterd: String,
    pub muster_admin: String,
}

pub fn users() -> Result<Users> {
    let path = data_dir().join("users.json");
    if let Ok(text) = std::fs::read_to_string(&path) {
        return Ok(serde_json::from_str(&text)?);
    }
    let pass = || (0..32).map(|_| fastrand::alphanumeric()).collect::<String>();
    let users = Users {
        musterd: pass(),
        muster_admin: pass(),
    };
    std::fs::write(&path, serde_json::to_string(&users)?)?;
    Ok(users)
}

pub fn root_password() -> Result<String> {
    Ok(std::fs::read_to_string(data_dir().join("root.pass"))
        .context("root.pass: start the server with server.sh first")?
        .trim()
        .to_owned())
}

/// A connection signed in as root, on `muster`/`main` once they exist.
pub async fn root() -> Result<Surreal<Client>> {
    let db = Surreal::new::<Ws>(address()).await?;
    db.signin(Root {
        username: "root".to_owned(),
        password: root_password()?,
    })
    .await?;
    Ok(db)
}

/// A connection signed in as `musterd` (editor), as production's store connects.
pub async fn musterd() -> Result<Surreal<Client>> {
    let db = Surreal::new::<Ws>(address()).await?;
    db.signin(Database {
        namespace: NAMESPACE.to_owned(),
        database: DATABASE.to_owned(),
        username: "musterd".to_owned(),
        password: users()?.musterd,
    })
    .await?;
    db.use_ns(NAMESPACE).use_db(DATABASE).await?;
    Ok(db)
}

/// Production's store on the server, as `musterd`, with a call bound long enough for today's
/// slowest search to finish (it is over the 2 s bound at N4's scale).
pub async fn store() -> Result<muster_store::SurrealStore> {
    let mut options = muster_store::ConnectOptions::new(
        format!("ws://{}", address()),
        NAMESPACE,
        DATABASE,
        muster_store::Credentials::Database {
            username: "musterd".to_owned(),
            password: muster_store::Password::new(users()?.musterd),
        },
    );
    options.transaction_timeout = core::time::Duration::from_secs(600);
    Ok(muster_store::SurrealStore::open(options).await?)
}
