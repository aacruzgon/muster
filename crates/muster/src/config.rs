//! Where the CLI finds its settings, and what wins when two places disagree
//! (docs/cli-and-api.md, "Commands"; docs/operations.md, "Configuration").
//!
//! - **The file**, `~/.config/muster/config.toml`, holds the server's address, this
//!   machine's name and the path of its machine token. `XDG_CONFIG_HOME` moves the
//!   directory, as for any XDG program.
//! - **The agent** is `<machine>:<name>`: the machine from the file, the name from
//!   `--agent`, then `MUSTER_AGENT`, else `human`.
//! - **The agent's kind, launcher, run and orchestrator** are `MUSTER_AGENT_KIND`,
//!   `MUSTER_LAUNCHER`, `MUSTER_RUN` and `MUSTER_ORCHESTRATOR`, which a launcher sets for the
//!   agent it starts; `<machine>:human` is always `human` ([`agent_kind`], [`Launch`]).
//! - **The project** is `--project`, then the current repo's mapping, then
//!   `MUSTER_PROJECT`.
//! - **The claim token** is `--token`, then `MUSTER_TOKEN`, but `MUSTER_TOKEN` only
//!   for the task `MUSTER_TASK` names ([`EnvClaim`]).
//! - **The helper** (docs/cli-and-api.md, "The connection helper") is `MUSTER_HELPER`, then the
//!   file's `helper`, else `auto` ([`HelperMode`]).
//!
//! The process environment is read once, into an [`Environment`], so the rules above
//! are tested on plain values.

use core::fmt;
use std::ffi::OsString;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use muster_api::{MAX_AGENT_LAUNCHER_LEN, MAX_AGENT_RUN_LEN};
use muster_core::{AgentId, AgentKind, ClaimToken, ExitCode, IdError, Machine, ProjectKey, TaskId};
use serde::Deserialize;

use crate::error::CliError;

/// The agent name when neither `--agent` nor `MUSTER_AGENT` gives one: the human at
/// the terminal.
pub const HUMAN: &str = muster_core::Agent::HUMAN;

/// The environment variables the CLI reads, as they were at start-up.
#[derive(Debug, Default, Clone)]
pub struct Environment {
    /// `HOME`.
    pub home: Option<PathBuf>,
    /// `XDG_CONFIG_HOME`.
    pub xdg_config_home: Option<PathBuf>,
    /// `XDG_CACHE_HOME`.
    pub xdg_cache_home: Option<PathBuf>,
    /// `XDG_STATE_HOME`.
    pub xdg_state_home: Option<PathBuf>,
    /// `MUSTER_PROJECT`, as given.
    pub project: Option<String>,
    /// `MUSTER_AGENT`, as given: the name `--agent` doesn't give.
    pub agent: Option<String>,
    /// `MUSTER_TASK` and `MUSTER_TOKEN`.
    pub claim: EnvClaim,
    /// `MUSTER_AGENT_KIND`, as given.
    pub agent_kind: Option<String>,
    /// `MUSTER_LAUNCHER`, as given.
    pub launcher: Option<String>,
    /// `MUSTER_RUN`, as given.
    pub run: Option<String>,
    /// `MUSTER_ORCHESTRATOR`, as given.
    pub orchestrator: Option<String>,
    /// `MUSTER_HELPER`, as given.
    pub helper: Option<String>,
    /// Whether `SSL_CERT_FILE` or `SSL_CERT_DIR` is set: the roots an HTTPS server is checked
    /// against are then this process's own.
    pub own_roots: bool,
    /// This process's program, which a helper is started from. None, as in a test that makes
    /// its own environment, and none is started or used.
    pub program: Option<PathBuf>,
}

impl Environment {
    /// Reads the process's environment.
    pub fn from_process() -> Self {
        let text = |name: &str| {
            std::env::var_os(name).map(|v| {
                // A value that isn't Unicode can't be an id or a token: the lossy text
                // fails their parsers, and is never sent.
                v.into_string()
                    .unwrap_or_else(|raw: OsString| raw.to_string_lossy().into_owned())
            })
        };
        Self {
            home: std::env::var_os("HOME").map(PathBuf::from),
            xdg_config_home: std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
            xdg_cache_home: std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from),
            xdg_state_home: std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
            project: text("MUSTER_PROJECT"),
            agent: text("MUSTER_AGENT"),
            claim: EnvClaim::new(text("MUSTER_TASK"), text("MUSTER_TOKEN")),
            agent_kind: text("MUSTER_AGENT_KIND"),
            launcher: text("MUSTER_LAUNCHER"),
            run: text("MUSTER_RUN"),
            orchestrator: text("MUSTER_ORCHESTRATOR"),
            helper: text("MUSTER_HELPER"),
            own_roots: ["SSL_CERT_FILE", "SSL_CERT_DIR"]
                .iter()
                .any(|name| std::env::var_os(name).is_some()),
            program: std::env::current_exe().ok(),
        }
    }

    /// The directory of `config.toml` and the token: `$XDG_CONFIG_HOME/muster`, or
    /// `~/.config/muster`. A relative `XDG_CONFIG_HOME` is ignored, as the XDG
    /// specification says.
    ///
    /// # Errors
    /// When neither `XDG_CONFIG_HOME` nor `HOME` gives an absolute directory.
    pub fn config_dir(&self) -> Result<PathBuf, ConfigError> {
        if let Some(dir) = self.xdg_config_home.as_ref().filter(|p| p.is_absolute()) {
            return Ok(dir.join("muster"));
        }
        let home = self
            .home
            .as_ref()
            .filter(|p| p.is_absolute())
            .ok_or(ConfigError::NoConfigDir)?;
        Ok(home.join(".config").join("muster"))
    }

    /// The directory of what the CLI keeps between runs: `$XDG_CACHE_HOME/muster`, or
    /// `~/.cache/muster`. A relative directory is ignored, as the XDG specification says.
    /// None when neither gives an absolute directory: nothing is then cached.
    pub fn cache_dir(&self) -> Option<PathBuf> {
        let absolute = |dir: &Option<PathBuf>| dir.clone().filter(|p| p.is_absolute());
        absolute(&self.xdg_cache_home)
            .or_else(|| absolute(&self.home).map(|home| home.join(".cache")))
            .map(|dir| dir.join("muster"))
    }

    /// The directory of the CLI's state: `$XDG_STATE_HOME/muster`, or `~/.local/state/muster`,
    /// by the rules of [`Environment::cache_dir`].
    pub fn state_dir(&self) -> Option<PathBuf> {
        let absolute = |dir: &Option<PathBuf>| dir.clone().filter(|p| p.is_absolute());
        absolute(&self.xdg_state_home)
            .or_else(|| absolute(&self.home).map(|home| home.join(".local").join("state")))
            .map(|dir| dir.join("muster"))
    }

    /// Whether requests go through the helper: `MUSTER_HELPER`, else what the config file says
    /// (`file`), else [`HelperMode::Auto`]. An empty `MUSTER_HELPER` is unset.
    ///
    /// # Errors
    /// [`ConfigError::BadHelper`] when `MUSTER_HELPER` is none of the modes.
    pub fn helper_mode(&self, file: Option<HelperMode>) -> Result<HelperMode, ConfigError> {
        match self.helper.as_deref() {
            None | Some("") => Ok(file.unwrap_or_default()),
            Some("auto") => Ok(HelperMode::Auto),
            Some("off") => Ok(HelperMode::Off),
            Some("always") => Ok(HelperMode::Always),
            Some(other) => Err(ConfigError::BadHelper(other.to_owned())),
        }
    }
}

/// When a command's requests go through the connection helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HelperMode {
    /// For ordinary requests to a server on another machine.
    #[default]
    Auto,
    /// Never: every command opens its own connection.
    Off,
    /// As [`HelperMode::Auto`], and also for a server on this machine reached over TCP: for
    /// tests and measurements, since a local connection costs nothing to open.
    Always,
}

/// The claim `rex-agent` hands a worker spawned from a task: `MUSTER_TASK` names the
/// task and `MUSTER_TOKEN` is the claim's token.
///
/// The token is sent only for that task. A worker that closes or blocks another task,
/// such as a duplicate it found, would otherwise send its own claim's token there and
/// get "lease lost" or "unknown token" back instead of the answer for that task.
#[derive(Default, Clone)]
pub struct EnvClaim {
    /// The task `MUSTER_TASK` names; `None` when it is unset or isn't a task id.
    task: Option<TaskId>,
    /// `MUSTER_TOKEN`, as given, parsed only when it is going to be sent.
    token: Option<String>,
    /// Whether either variable is set, whatever its value.
    set: bool,
}

impl fmt::Debug for EnvClaim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Whether a token is set, never what it is.
        f.debug_struct("EnvClaim")
            .field("task", &self.task)
            .field("token", &self.token.as_ref().map(|_| ".."))
            .field("set", &self.set)
            .finish()
    }
}

/// A `MUSTER_TOKEN` that can't be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EnvTokenError {
    /// It is set, to nothing. An empty token is never sent.
    #[error("MUSTER_TOKEN is empty")]
    Empty,
    /// It isn't a claim token. The value is left out: it is a secret.
    #[error("MUSTER_TOKEN isn't a claim token (64 lowercase hex digits)")]
    Malformed,
}

impl EnvClaim {
    /// A claim from the two variables' values. A `MUSTER_TASK` that isn't a task id
    /// names no task, so its token is sent for none.
    pub fn new(task: Option<String>, token: Option<String>) -> Self {
        Self {
            set: task.is_some() || token.is_some(),
            task: task.and_then(|s| s.parse().ok()),
            token,
        }
    }

    /// The task `MUSTER_TASK` names, if it names one.
    pub const fn task(&self) -> Option<&TaskId> {
        self.task.as_ref()
    }

    /// Whether `MUSTER_TASK` or `MUSTER_TOKEN` is set at all, to anything: what a worker's
    /// environment has, and a person's shouldn't.
    pub const fn is_set(&self) -> bool {
        self.set
    }

    /// `MUSTER_TOKEN` if it is the claim on `id`: `None` when `MUSTER_TASK` names
    /// another task, or none, or `MUSTER_TOKEN` is unset.
    ///
    /// # Errors
    /// When it is the claim on `id` but is empty or isn't a claim token. That is the
    /// environment's mistake and is refused, not sent as `""` or ignored.
    pub fn token_for(&self, id: &TaskId) -> Result<Option<ClaimToken>, EnvTokenError> {
        if self.task.as_ref() != Some(id) {
            return Ok(None);
        }
        let Some(raw) = &self.token else {
            return Ok(None);
        };
        if raw.is_empty() {
            return Err(EnvTokenError::Empty);
        }
        ClaimToken::from_hex(raw.as_str())
            .map(Some)
            .map_err(|_: IdError| EnvTokenError::Malformed)
    }
}

/// The settings `config.toml` and the token file give.
#[derive(Debug)]
pub struct Settings {
    /// Where `musterd` listens.
    pub server: ServerUrl,
    /// This machine.
    pub machine: Machine,
    /// This machine's token, sent as `Authorization: Bearer`.
    pub token: MachineToken,
    /// Whether to use the connection helper, if the file says.
    pub helper: Option<HelperMode>,
}

/// The file's text. Unknown keys are errors, so a misspelling isn't silently ignored.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    /// The server, such as `http://musterd.example:7070`.
    server: String,
    /// This machine, such as `mac`.
    machine: Machine,
    /// The token file; `~/.config/muster/token` when absent. A `~/` prefix is this
    /// user's home, and another relative path is relative to the config directory.
    token_path: Option<PathBuf>,
    /// Whether to use the connection helper: `auto` (when absent), `off` or `always`.
    helper: Option<HelperMode>,
}

impl FileConfig {
    /// Parses the file's `text`, read from `path`, and the server it names.
    fn parse(
        text: &str,
        path: &Path,
        home: Option<&Path>,
    ) -> Result<(Self, ServerUrl), ConfigError> {
        let file: Self = toml::from_str(text).map_err(|source| ConfigError::ParseConfig {
            path: path.to_owned(),
            source,
        })?;
        if file.machine.as_str() == "musterd" {
            return Err(ConfigError::ReservedMachine);
        }
        let server =
            ServerUrl::with_home(&file.server, home).map_err(|source| ConfigError::Server {
                value: file.server.clone(),
                source,
            })?;
        Ok((file, server))
    }
}

/// The text of `config.toml` in `dir`, and its path.
fn config_text(dir: &Path) -> Result<(String, PathBuf), ConfigError> {
    let path = dir.join("config.toml");
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok((text, path)),
        Err(source) => Err(ConfigError::ReadConfig { path, source }),
    }
}

impl Settings {
    /// Reads `config.toml` and the token file it names.
    ///
    /// # Errors
    /// When the file is missing or doesn't parse, its server address is invalid,
    /// or the token file is missing, empty or readable by others.
    pub fn load(env: &Environment) -> Result<Self, ConfigError> {
        let dir = env.config_dir()?;
        let (text, path) = config_text(&dir)?;
        Self::from_text(&text, &path, &dir, env.home.as_deref())
    }

    /// The server `config.toml` names now, without reading the token: the only one the helper
    /// forwards to.
    ///
    /// # Errors
    /// As [`Settings::load`], but for the token file.
    pub(crate) fn server(env: &Environment) -> Result<ServerUrl, ConfigError> {
        let (text, path) = config_text(&env.config_dir()?)?;
        FileConfig::parse(&text, &path, env.home.as_deref()).map(|(_, server)| server)
    }

    /// Parses the file's `text`, read from `path`, and reads the token it names.
    fn from_text(
        text: &str,
        path: &Path,
        dir: &Path,
        home: Option<&Path>,
    ) -> Result<Self, ConfigError> {
        let (file, server) = FileConfig::parse(text, path, home)?;
        let token_path = match file.token_path {
            None => dir.join("token"),
            Some(p) => match (p.strip_prefix("~"), home) {
                (Ok(rest), Some(home)) => home.join(rest),
                _ => dir.join(p),
            },
        };
        Ok(Self {
            server,
            machine: file.machine,
            token: MachineToken::read(&token_path)?,
            helper: file.helper,
        })
    }
}

/// `musterd`'s address: an HTTP or HTTPS origin or an absolute Unix socket path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerUrl(String);

/// An invalid server address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ServerUrlError {
    /// Not a URL at all.
    #[error("not a URL")]
    NotAUrl,
    /// A scheme other than `http` or `https`.
    #[error("not an http or https address")]
    NotHttp,
    /// A path, query, fragment or credentials in the URL.
    #[error("has more than a host and port")]
    MoreThanAuthority,
    /// A socket path without a filename, or one that cannot be expanded.
    #[error("spell the unix socket as an absolute path or use ~/ with an absolute HOME")]
    SocketPath,
}

impl core::str::FromStr for ServerUrl {
    type Err = ServerUrlError;

    fn from_str(s: &str) -> Result<Self, ServerUrlError> {
        if cfg!(unix) && s.starts_with('/') {
            if Path::new(s).file_name().is_none() || s.ends_with('/') || s.contains('\0') {
                return Err(ServerUrlError::SocketPath);
            }
            return Ok(Self(s.to_owned()));
        }
        let uri: ureq::http::Uri = s.parse().map_err(|_| ServerUrlError::NotAUrl)?;
        let scheme = match uri.scheme_str() {
            Some(scheme @ ("http" | "https")) => scheme,
            Some(_) => return Err(ServerUrlError::NotHttp),
            None => return Err(ServerUrlError::NotAUrl),
        };
        let authority = uri.authority().ok_or(ServerUrlError::NotAUrl)?;
        if authority.as_str().contains('@')
            || s.contains('#')
            || uri.query().is_some()
            || !matches!(uri.path(), "" | "/")
        {
            return Err(ServerUrlError::MoreThanAuthority);
        }
        Ok(Self(format!("{scheme}://{authority}")))
    }
}

impl ServerUrl {
    fn with_home(value: &str, home: Option<&Path>) -> Result<Self, ServerUrlError> {
        if cfg!(unix)
            && let Some(rest) = value.strip_prefix("~/")
        {
            let home = home
                .filter(|dir| dir.is_absolute())
                .ok_or(ServerUrlError::SocketPath)?;
            let home = home.to_str().ok_or(ServerUrlError::SocketPath)?;
            return format!("{}/{rest}", home.trim_end_matches('/')).parse();
        }
        value.parse()
    }

    /// The filesystem destination, when this server is reached through a Unix socket.
    pub(crate) fn socket_path(&self) -> Option<&Path> {
        self.0.starts_with('/').then(|| Path::new(&self.0))
    }

    /// Whether the server is on this machine: a Unix socket, `localhost`, or a loopback address
    /// or another of this machine's own. Another name isn't looked up, and counts as remote.
    pub(crate) fn is_local(&self) -> bool {
        if self.socket_path().is_some() {
            return true;
        }
        let Ok(uri) = self.0.parse::<ureq::http::Uri>() else {
            return false;
        };
        let host = uri.host().unwrap_or_default();
        let name = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
        if name == "localhost" || name.ends_with(".localhost") {
            return true;
        }
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        let Ok(address) = bare.parse::<std::net::IpAddr>() else {
            return false;
        };
        let address = address.to_canonical();
        // Only an address of this machine can be bound, and binding sends nothing.
        address.is_loopback()
            || address.is_unspecified()
            || std::net::UdpSocket::bind((address, 0)).is_ok()
    }

    /// The address without a trailing slash.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ServerUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// This machine's token for `musterd`. `Debug` never prints it.
#[derive(Clone, PartialEq, Eq)]
pub struct MachineToken(String);

impl fmt::Debug for MachineToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MachineToken(..)")
    }
}

impl MachineToken {
    /// Reads the token file, refusing one that anyone but its owner can use.
    fn read(path: &Path) -> Result<Self, ConfigError> {
        read_token_file(path).map(|(token, _)| Self(token))
    }

    /// A token for a test, from its text.
    ///
    /// # Panics
    /// When the text isn't one word of visible ASCII.
    #[cfg(test)]
    pub fn from_text_for_test(text: &str) -> Self {
        Self(one_word(text, Path::new("token")).expect("a test token is one word"))
    }

    /// The token, for the `Authorization` header.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// A token from its file's text: surrounding whitespace is dropped, and what is left must be
/// visible ASCII, so it can be a header's value.
///
/// # Errors
/// When nothing is left, or what is left isn't one word of visible ASCII.
fn one_word(text: &str, path: &Path) -> Result<String, ConfigError> {
    let t = text.trim();
    if t.is_empty() {
        return Err(ConfigError::EmptyToken {
            path: path.to_owned(),
        });
    }
    if !t.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(ConfigError::BadToken {
            path: path.to_owned(),
        });
    }
    Ok(t.to_owned())
}

/// The token in the file at `path`, and the user who owns the file. One that anyone but its owner
/// can use is refused.
///
/// # Errors
/// When the file can't be read, isn't a regular one, is open to others or holds no token.
pub(crate) fn read_token_file(path: &Path) -> Result<(String, u32), ConfigError> {
    use std::os::unix::fs::MetadataExt as _;

    let read = |source| ConfigError::ReadToken {
        path: path.to_owned(),
        source,
    };
    let mut file = std::fs::File::open(path).map_err(read)?;
    // The file's own metadata, not the path's: no swap between check and read.
    let meta = file.metadata().map_err(read)?;
    if !meta.is_file() {
        return Err(read(io::Error::other("not a regular file")));
    }
    let mode = meta.mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(ConfigError::TokenFileOpen {
            path: path.to_owned(),
            mode,
        });
    }
    // A token is one short word: a file far larger than that isn't one.
    let mut text = String::new();
    (&mut file)
        .take(4096)
        .read_to_string(&mut text)
        .map_err(read)?;
    Ok((one_word(&text, path)?, meta.uid()))
}

/// Why the settings can't be used.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// `musterd` names server-generated events and may never identify a client.
    #[error("machine name musterd is reserved for the server")]
    ReservedMachine,
    /// Neither `XDG_CONFIG_HOME` nor `HOME` names a directory.
    #[error("no config directory: HOME and XDG_CONFIG_HOME are unset or relative")]
    NoConfigDir,
    /// `config.toml` can't be read.
    #[error("cannot read the config file {}", path.display())]
    ReadConfig {
        /// The file.
        path: PathBuf,
        /// Why.
        #[source]
        source: io::Error,
    },
    /// `config.toml` isn't what it should be.
    #[error("the config file {} is invalid", path.display())]
    ParseConfig {
        /// The file.
        path: PathBuf,
        /// What is wrong.
        #[source]
        source: toml::de::Error,
    },
    /// The file's `server` is invalid.
    #[error("the server {value:?} in the config file is invalid")]
    Server {
        /// As written.
        value: String,
        /// What is wrong.
        #[source]
        source: ServerUrlError,
    },
    /// The token file can't be read.
    #[error("cannot read the token file {}", path.display())]
    ReadToken {
        /// The file.
        path: PathBuf,
        /// Why.
        #[source]
        source: io::Error,
    },
    /// Anyone but the owner can use the token file.
    #[error("the token file {} is accessible to others (mode {mode:03o})", path.display())]
    TokenFileOpen {
        /// The file.
        path: PathBuf,
        /// Its permission bits.
        mode: u32,
    },
    /// The token file has no token.
    #[error("the token file {} is empty", path.display())]
    EmptyToken {
        /// The file.
        path: PathBuf,
    },
    /// The token file holds more than one word of visible ASCII.
    #[error("the token file {} doesn't hold a token", path.display())]
    BadToken {
        /// The file.
        path: PathBuf,
    },
    /// The machine's and the agent's names don't make an agent id.
    #[error("the agent name isn't valid")]
    BadAgent(#[source] IdError),
    /// `MUSTER_AGENT_KIND` names no kind the CLI knows.
    #[error("MUSTER_AGENT_KIND {0:?} isn't claude, codex, agy, human or other")]
    BadAgentKind(String),
    /// `MUSTER_HELPER` names no mode.
    #[error("MUSTER_HELPER {0:?} isn't auto, off or always")]
    BadHelper(String),
    /// `MUSTER_LAUNCHER` or `MUSTER_RUN` holds what its request header can't carry: a
    /// character outside printable ASCII, or more than its bound.
    #[error("{0} must be at most {1} printable ASCII characters")]
    BadLaunch(&'static str, usize),
    /// `MUSTER_ORCHESTRATOR` isn't an agent's id, `machine:name`.
    #[error("MUSTER_ORCHESTRATOR {0:?} isn't an agent id, such as mac:orch")]
    BadOrchestrator(String, #[source] IdError),
    /// `MUSTER_PROJECT` isn't a project key.
    #[error("MUSTER_PROJECT isn't a project key")]
    BadProject(#[source] IdError),
    /// A command that needs a project found none; it never guesses.
    #[error("no project: give --project, map this repo, or set MUSTER_PROJECT")]
    NoProject,
}

impl ConfigError {
    /// The exit code: a missing or unusable token is "not authorized" (8), anything
    /// else wrong with the settings is bad input (1).
    pub const fn exit_code(&self) -> ExitCode {
        match self {
            Self::ReadToken { .. }
            | Self::TokenFileOpen { .. }
            | Self::EmptyToken { .. }
            | Self::BadToken { .. } => ExitCode::Unauthorized,
            _ => ExitCode::BadInput,
        }
    }
}

/// The agent this invocation acts as: `<machine>:<name>`, where the name is `--agent`
/// or else `MUSTER_AGENT` ([`Environment::agent`]; the caller picks), else `human`.
///
/// # Errors
/// When the name isn't one an agent can have. clap checks `--agent`, not
/// `MUSTER_AGENT`, so this is where a bad `MUSTER_AGENT` is refused (exit 1).
pub fn agent_id(machine: Machine, name: Option<&str>) -> Result<AgentId, IdError> {
    AgentId::new(machine, name.unwrap_or(HUMAN))
}

/// The kind the CLI sends for `agent` (docs/cli-and-api.md, "The HTTP API"): `human` for
/// `<machine>:human`, the human at the terminal, whatever the environment says; otherwise
/// `MUSTER_AGENT_KIND`, which a launcher sets, or none, and the server records `other`. An
/// empty `MUSTER_AGENT_KIND` is unset.
///
/// # Errors
/// [`ConfigError::BadAgentKind`] when `MUSTER_AGENT_KIND` names no kind.
pub fn agent_kind(agent: &AgentId, env: &Environment) -> Result<Option<AgentKind>, ConfigError> {
    if agent.name() == HUMAN {
        return Ok(Some(AgentKind::Human));
    }
    match env.agent_kind.as_deref().filter(|k| !k.is_empty()) {
        None => Ok(None),
        Some("claude") => Ok(Some(AgentKind::Claude)),
        Some("codex") => Ok(Some(AgentKind::Codex)),
        Some("agy") => Ok(Some(AgentKind::Agy)),
        Some("human") => Ok(Some(AgentKind::Human)),
        Some("other") => Ok(Some(AgentKind::Other)),
        Some(other) => Err(ConfigError::BadAgentKind(other.to_owned())),
    }
}

/// What started the agent, as its launcher set it: `MUSTER_LAUNCHER` (`rex-agent`,
/// `muster-run` or another launcher's own name) and `MUSTER_RUN` (the launcher's id for the
/// run), sent as `Muster-Agent-Launcher` and `Muster-Agent-Run`, both free text; and
/// `MUSTER_ORCHESTRATOR`, the id of the agent that orchestrates it, sent as
/// `Muster-Agent-Orchestrator`. An empty one is unset.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Launch {
    /// `MUSTER_LAUNCHER`.
    pub launcher: Option<String>,
    /// `MUSTER_RUN`.
    pub run: Option<String>,
    /// `MUSTER_ORCHESTRATOR`: a whole id, `machine:name`, as it may be on another machine.
    pub orchestrator: Option<AgentId>,
}

impl Launch {
    /// The launcher, the run and the orchestrator `env` gives.
    ///
    /// # Errors
    /// [`ConfigError::BadLaunch`] when either holds a character outside printable ASCII,
    /// which a header can't carry as text, or is longer than the server takes
    /// ([`MAX_AGENT_LAUNCHER_LEN`], [`MAX_AGENT_RUN_LEN`]), and
    /// [`ConfigError::BadOrchestrator`] when `MUSTER_ORCHESTRATOR` isn't an agent's id: sent,
    /// the server would refuse every request.
    pub fn from_env(env: &Environment) -> Result<Self, ConfigError> {
        let text = |value: Option<&String>, name: &'static str, max: usize| match value
            .map(String::as_str)
            .filter(|v| !v.is_empty())
        {
            None => Ok(None),
            Some(v) if v.len() <= max && v.chars().all(|c| matches!(c, ' '..='~')) => {
                Ok(Some(v.to_owned()))
            }
            Some(_) => Err(ConfigError::BadLaunch(name, max)),
        };
        Ok(Self {
            launcher: text(
                env.launcher.as_ref(),
                "MUSTER_LAUNCHER",
                MAX_AGENT_LAUNCHER_LEN,
            )?,
            run: text(env.run.as_ref(), "MUSTER_RUN", MAX_AGENT_RUN_LEN)?,
            orchestrator: env
                .orchestrator
                .as_deref()
                .filter(|v| !v.is_empty())
                .map(|v| {
                    v.parse()
                        .map_err(|e| ConfigError::BadOrchestrator(v.to_owned(), e))
                })
                .transpose()?,
        })
    }
}

/// The project, in the documented order: `--project`, then the current repo's mapping
/// (`mapped`, which asks the server and is called only when `--project` is absent),
/// then `MUSTER_PROJECT`.
///
/// A source that is present but isn't a project key is an error, not a reason to try
/// the next: a mistyped `--project` must not fall back to another project.
///
/// # Errors
/// [`ConfigError::NoProject`] when no source names one, and whatever `mapped` fails
/// with.
pub fn resolve_project(
    flag: Option<&ProjectKey>,
    mapped: impl FnOnce() -> Result<Option<ProjectKey>, CliError>,
    env: &Environment,
) -> Result<ProjectKey, CliError> {
    if let Some(key) = flag {
        return Ok(key.clone());
    }
    if let Some(key) = mapped()? {
        return Ok(key);
    }
    match env.project.as_deref() {
        Some(text) => ProjectKey::new(text).map_err(|e| ConfigError::BadProject(e).into()),
        None => Err(ConfigError::NoProject.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn id(s: &str) -> TaskId {
        s.parse().unwrap()
    }

    fn claim(task: Option<&str>, token: Option<&str>) -> EnvClaim {
        EnvClaim::new(task.map(str::to_owned), token.map(str::to_owned))
    }

    #[test]
    fn muster_token_is_the_claim_on_muster_task_only() {
        let c = claim(Some("uwb-1"), Some(TOKEN));
        let t = c.token_for(&id("uwb-1")).unwrap().unwrap();
        assert_eq!(t.expose(), TOKEN);
        assert_eq!(c.token_for(&id("uwb-2")).unwrap(), None);
        // Without a task, or with one that isn't a task id, the token is for none.
        assert_eq!(
            claim(None, Some(TOKEN)).token_for(&id("uwb-1")).unwrap(),
            None
        );
        assert_eq!(
            claim(Some("uwb-01"), Some(TOKEN))
                .token_for(&id("uwb-1"))
                .unwrap(),
            None
        );
        assert_eq!(
            claim(Some("uwb-1"), None).token_for(&id("uwb-1")).unwrap(),
            None
        );
    }

    #[test]
    fn an_empty_or_malformed_muster_token_is_refused_for_its_task_not_sent() {
        let empty = claim(Some("uwb-1"), Some(""));
        assert_eq!(empty.token_for(&id("uwb-1")), Err(EnvTokenError::Empty));
        // It names no claim on another task, so it doesn't matter there.
        assert_eq!(empty.token_for(&id("uwb-2")), Ok(None));
        for bad in [" ", "abc", &TOKEN.to_uppercase(), &format!("{TOKEN}a")] {
            assert_eq!(
                claim(Some("uwb-1"), Some(bad)).token_for(&id("uwb-1")),
                Err(EnvTokenError::Malformed),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_refusal_never_contains_the_token() {
        let e = claim(Some("uwb-1"), Some(&format!("{TOKEN}a")))
            .token_for(&id("uwb-1"))
            .unwrap_err();
        assert!(!e.to_string().contains(TOKEN));
    }

    #[test]
    fn the_human_is_human_and_a_named_agent_takes_its_kind_from_the_environment() {
        let human: AgentId = "mac:human".parse().unwrap();
        let worker: AgentId = "mac:w1".parse().unwrap();
        let env = |kind: Option<&str>| Environment {
            agent_kind: kind.map(str::to_owned),
            ..Environment::default()
        };
        for kind in [None, Some("codex"), Some("robot")] {
            assert_eq!(
                agent_kind(&human, &env(kind)).unwrap(),
                Some(AgentKind::Human),
                "{kind:?}"
            );
        }
        assert_eq!(agent_kind(&worker, &env(None)).unwrap(), None);
        assert_eq!(agent_kind(&worker, &env(Some(""))).unwrap(), None);
        for (text, kind) in [
            ("claude", AgentKind::Claude),
            ("codex", AgentKind::Codex),
            ("agy", AgentKind::Agy),
            ("human", AgentKind::Human),
            ("other", AgentKind::Other),
        ] {
            assert_eq!(agent_kind(&worker, &env(Some(text))).unwrap(), Some(kind));
        }
        for bad in ["robot", "Claude", " codex", "antigravity", "AGY"] {
            let e = agent_kind(&worker, &env(Some(bad))).unwrap_err();
            assert!(matches!(e, ConfigError::BadAgentKind(_)), "{bad:?}");
            assert_eq!(e.exit_code(), ExitCode::BadInput);
        }
    }

    #[test]
    fn the_launcher_and_the_run_come_from_the_environment_as_printable_text() {
        let env = |launcher: Option<&str>, run: Option<&str>| Environment {
            launcher: launcher.map(str::to_owned),
            run: run.map(str::to_owned),
            ..Environment::default()
        };
        assert_eq!(
            Launch::from_env(&env(None, None)).unwrap(),
            Launch::default()
        );
        assert_eq!(
            Launch::from_env(&env(Some(""), Some(""))).unwrap(),
            Launch::default()
        );
        assert_eq!(
            Launch::from_env(&env(Some("muster-run"), Some("0123456789abcdef"))).unwrap(),
            Launch {
                launcher: Some("muster-run".into()),
                run: Some("0123456789abcdef".into()),
                orchestrator: None,
            }
        );
        assert_eq!(
            Launch::from_env(&env(Some("my launcher"), None))
                .unwrap()
                .launcher
                .as_deref(),
            Some("my launcher")
        );
        for (launcher, run, name) in [
            (Some("rex\nagent"), None, "MUSTER_LAUNCHER"),
            (None, Some("r\u{e9}sum\u{e9}"), "MUSTER_RUN"),
            (Some("ok"), Some("tab\there"), "MUSTER_RUN"),
        ] {
            let e = Launch::from_env(&env(launcher, run)).unwrap_err();
            assert!(
                matches!(e, ConfigError::BadLaunch(n, _) if n == name),
                "{e:?}"
            );
            assert_eq!(e.exit_code(), ExitCode::BadInput);
        }
        // Each is refused past the server's bound, and kept at it.
        let launcher = "l".repeat(MAX_AGENT_LAUNCHER_LEN);
        let run = "r".repeat(MAX_AGENT_RUN_LEN);
        assert_eq!(
            Launch::from_env(&env(Some(&launcher), Some(&run))).unwrap(),
            Launch {
                launcher: Some(launcher.clone()),
                run: Some(run.clone()),
                orchestrator: None,
            }
        );
        let e = Launch::from_env(&env(Some(&format!("{launcher}l")), None)).unwrap_err();
        assert!(
            matches!(e, ConfigError::BadLaunch("MUSTER_LAUNCHER", 128)),
            "{e:?}"
        );
        let e = Launch::from_env(&env(None, Some(&format!("{run}r")))).unwrap_err();
        assert!(
            matches!(e, ConfigError::BadLaunch("MUSTER_RUN", 256)),
            "{e:?}"
        );
    }

    #[test]
    fn the_orchestrator_is_an_agents_whole_id_or_unset() {
        let of = |orchestrator: Option<&str>| {
            Launch::from_env(&Environment {
                orchestrator: orchestrator.map(str::to_owned),
                ..Environment::default()
            })
        };
        assert_eq!(of(None).unwrap().orchestrator, None);
        assert_eq!(of(Some("")).unwrap().orchestrator, None);
        assert_eq!(
            of(Some("mac:orch-5e")).unwrap().orchestrator,
            Some("mac:orch-5e".parse().unwrap())
        );
        for bad in ["orch-5e", "mac:", "mac:or ch", "Mac:orch", "mac:orch\n"] {
            let e = of(Some(bad)).unwrap_err();
            assert!(
                matches!(&e, ConfigError::BadOrchestrator(v, _) if v == bad),
                "{e:?}"
            );
            assert!(e.to_string().contains("MUSTER_ORCHESTRATOR"), "{e}");
            assert_eq!(e.exit_code(), ExitCode::BadInput);
        }
    }

    #[test]
    fn the_config_directory_follows_xdg_then_home() {
        let mut env = Environment::default();
        assert!(matches!(env.config_dir(), Err(ConfigError::NoConfigDir)));
        env.home = Some("/home/a".into());
        assert_eq!(
            env.config_dir().unwrap(),
            Path::new("/home/a/.config/muster")
        );
        env.xdg_config_home = Some("/x".into());
        assert_eq!(env.config_dir().unwrap(), Path::new("/x/muster"));
        // A relative XDG_CONFIG_HOME is ignored.
        env.xdg_config_home = Some("rel".into());
        assert_eq!(
            env.config_dir().unwrap(),
            Path::new("/home/a/.config/muster")
        );
        env.home = Some("rel".into());
        assert!(matches!(env.config_dir(), Err(ConfigError::NoConfigDir)));
    }

    #[test]
    fn the_server_accepts_http_and_https_origins() {
        let ok = |s: &str| s.parse::<ServerUrl>().map(|u| u.0);
        assert_eq!(
            ok("http://musterd.example:7070"),
            Ok("http://musterd.example:7070".into())
        );
        assert_eq!(
            ok("http://musterd.example:7070/"),
            Ok("http://musterd.example:7070".into())
        );
        assert_eq!(ok("http://127.0.0.1:1"), Ok("http://127.0.0.1:1".into()));
        assert_eq!(ok("https://h:1"), Ok("https://h:1".into()));
        assert_eq!(ok("h:7070"), Err(ServerUrlError::NotAUrl));
        assert_eq!(ok("ftp://h:7070"), Err(ServerUrlError::NotHttp));
        assert_eq!(ok("host-a"), Err(ServerUrlError::NotAUrl));
        assert_eq!(ok(""), Err(ServerUrlError::NotAUrl));
        assert_eq!(ok("http://h:1/v1"), Err(ServerUrlError::MoreThanAuthority));
        assert_eq!(
            ok("http://h:1/?a=b"),
            Err(ServerUrlError::MoreThanAuthority)
        );
        assert_eq!(ok("http://u:p@h:1"), Err(ServerUrlError::MoreThanAuthority));
        assert_eq!(ok("https://h:1/#a"), Err(ServerUrlError::MoreThanAuthority));
    }

    #[cfg(unix)]
    #[test]
    fn the_server_accepts_an_absolute_or_home_relative_unix_socket() {
        let home = Some(Path::new("/home/me"));
        for (value, absolute) in [
            ("/run/musterd/api.sock", "/run/musterd/api.sock"),
            ("~/api/musterd.sock", "/home/me/api/musterd.sock"),
        ] {
            let server = ServerUrl::with_home(value, home).unwrap();
            assert_eq!(server.socket_path(), Some(Path::new(absolute)));
            assert_eq!(server.as_str(), absolute);
        }
        for value in ["api/musterd.sock", "/", "~/"] {
            assert!(ServerUrl::with_home(value, home).is_err());
        }
        assert_eq!(
            ServerUrl::with_home("~/api.sock", None),
            Err(ServerUrlError::SocketPath)
        );
    }

    #[test]
    fn the_agent_is_the_machine_and_the_name_or_human() {
        let mac: Machine = "mac".parse().unwrap();
        assert_eq!(
            agent_id(mac.clone(), Some("w-build-3"))
                .unwrap()
                .to_string(),
            "mac:w-build-3"
        );
        assert_eq!(
            agent_id(mac.clone(), None).unwrap().to_string(),
            "mac:human"
        );
        assert!(agent_id(mac, Some("-bad")).is_err());
    }

    fn key(s: &str) -> ProjectKey {
        ProjectKey::new(s).unwrap()
    }

    fn project(
        flag: Option<&str>,
        mapped: Option<&str>,
        env: Option<&str>,
    ) -> (Result<ProjectKey, CliError>, bool) {
        let asked = Cell::new(false);
        let env = Environment {
            project: env.map(str::to_owned),
            ..Environment::default()
        };
        let flag = flag.map(key);
        let got = resolve_project(
            flag.as_ref(),
            || {
                asked.set(true);
                Ok(mapped.map(key))
            },
            &env,
        );
        (got, asked.get())
    }

    #[test]
    fn the_project_is_the_flag_then_the_repo_mapping_then_the_environment() {
        assert_eq!(
            project(Some("a"), Some("b"), Some("c")).0.unwrap(),
            key("a")
        );
        assert_eq!(project(None, Some("b"), Some("c")).0.unwrap(), key("b"));
        assert_eq!(project(None, None, Some("c")).0.unwrap(), key("c"));
        // The flag settles it without asking the server.
        assert!(!project(Some("a"), Some("b"), None).1);
        assert!(project(None, None, Some("c")).1);
    }

    #[test]
    fn a_command_that_needs_a_project_and_finds_none_fails() {
        let (got, _) = project(None, None, None);
        assert!(matches!(got, Err(CliError::Config(ConfigError::NoProject))));
        assert_eq!(got.unwrap_err().exit_code(), ExitCode::BadInput);
    }

    #[test]
    fn a_muster_project_that_isnt_a_key_is_an_error_not_a_guess() {
        for bad in ["", "Uwb", "1x"] {
            let (got, _) = project(None, None, Some(bad));
            assert!(
                matches!(got, Err(CliError::Config(ConfigError::BadProject(_)))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_cache_directory_is_xdg_cache_home_else_home_dot_cache_and_never_relative() {
        let dir = |xdg: Option<&str>, home: Option<&str>| {
            Environment {
                xdg_cache_home: xdg.map(PathBuf::from),
                home: home.map(PathBuf::from),
                ..Environment::default()
            }
            .cache_dir()
        };
        let some = |p: &str| Some(PathBuf::from(p));
        assert_eq!(dir(Some("/x"), Some("/h")), some("/x/muster"));
        assert_eq!(dir(None, Some("/h")), some("/h/.cache/muster"));
        // A relative directory is ignored, as the XDG specification says.
        assert_eq!(dir(Some("x"), Some("/h")), some("/h/.cache/muster"));
        assert_eq!(dir(Some("x"), Some("h")), None);
        assert_eq!(dir(None, None), None);
    }

    #[test]
    fn the_state_directory_is_xdg_state_home_else_home_dot_local_state() {
        let dir = |xdg: Option<&str>, home: Option<&str>| {
            Environment {
                xdg_state_home: xdg.map(PathBuf::from),
                home: home.map(PathBuf::from),
                ..Environment::default()
            }
            .state_dir()
        };
        let some = |p: &str| Some(PathBuf::from(p));
        assert_eq!(dir(Some("/x"), Some("/h")), some("/x/muster"));
        assert_eq!(dir(Some("x"), Some("/h")), some("/h/.local/state/muster"));
        assert_eq!(dir(None, Some("h")), None);
    }

    #[test]
    fn the_helper_is_the_environments_then_the_files_then_auto() {
        let mode = |env: Option<&str>, file| {
            Environment {
                helper: env.map(str::to_owned),
                ..Environment::default()
            }
            .helper_mode(file)
        };
        assert_eq!(mode(None, None).unwrap(), HelperMode::Auto);
        assert_eq!(mode(Some(""), None).unwrap(), HelperMode::Auto);
        let off = Some(HelperMode::Off);
        assert_eq!(mode(None, off).unwrap(), HelperMode::Off);
        assert_eq!(mode(Some("auto"), off).unwrap(), HelperMode::Auto);
        assert_eq!(mode(Some("always"), off).unwrap(), HelperMode::Always);
        assert_eq!(mode(Some("off"), None).unwrap(), HelperMode::Off);
        for bad in ["on", "OFF", "0"] {
            let e = mode(Some(bad), None).unwrap_err();
            assert!(matches!(&e, ConfigError::BadHelper(v) if v == bad), "{e}");
            assert_eq!(e.exit_code(), ExitCode::BadInput);
        }
    }

    #[test]
    fn a_server_on_this_machine_is_local_and_another_isnt() {
        let local = |s: &str| s.parse::<ServerUrl>().unwrap().is_local();
        for here in [
            "http://127.0.0.1:7070",
            "http://127.8.8.8:7070",
            "http://localhost:7070",
            "http://LOCALHOST.:7070",
            "https://muster.localhost",
            "http://[::1]:7070",
            "http://[::ffff:127.0.0.1]:7070",
            "http://0.0.0.0:7070",
            "/run/musterd/api.sock",
        ] {
            assert!(local(here), "{here}");
        }
        // 192.0.2.0/24 and 2001:db8::/32 are for documentation, so no machine has them.
        for elsewhere in [
            "http://192.0.2.1:7070",
            "https://[2001:db8::1]:7070",
            "http://musterd.example:7070",
            "https://localhost.example.com",
        ] {
            assert!(!local(elsewhere), "{elsewhere}");
        }
    }

    #[test]
    fn a_mapping_that_fails_stops_the_lookup() {
        let env = Environment {
            project: Some("c".into()),
            ..Environment::default()
        };
        let got = resolve_project(None, || Err(CliError::NotBuilt { command: "x" }), &env);
        assert!(matches!(got, Err(CliError::NotBuilt { .. })));
    }

    #[cfg(unix)]
    mod files {
        use super::*;
        use std::os::unix::fs::PermissionsExt as _;

        fn write(dir: &Path, name: &str, text: &str, mode: u32) -> PathBuf {
            let path = dir.join(name);
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        }

        fn env_in(dir: &Path) -> Environment {
            Environment {
                xdg_config_home: Some(dir.to_owned()),
                ..Environment::default()
            }
        }

        /// A config directory with the given `config.toml` and token file.
        fn setup(config: &str, token: Option<(&str, u32)>) -> (tempfile::TempDir, Environment) {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("muster");
            std::fs::create_dir(&dir).unwrap();
            write(&dir, "config.toml", config, 0o644);
            if let Some((text, mode)) = token {
                write(&dir, "token", text, mode);
            }
            let env = env_in(tmp.path());
            (tmp, env)
        }

        const CONFIG: &str = "server = \"http://musterd.example:7070\"\nmachine = \"mac\"\n";

        #[test]
        fn the_reserved_server_machine_is_bad_input_before_reading_a_token() {
            let text = CONFIG.replace("machine = \"mac\"", "machine = \"musterd\"");
            let (_tmp, env) = setup(&text, None);
            let error = Settings::load(&env).unwrap_err();
            assert!(matches!(error, ConfigError::ReservedMachine), "{error}");
            assert_eq!(error.exit_code(), ExitCode::BadInput);
            assert_eq!(
                error.to_string(),
                "machine name musterd is reserved for the server"
            );
        }

        #[test]
        fn the_file_names_the_server_the_machine_and_the_default_token() {
            let (_tmp, env) = setup(CONFIG, Some((&format!("{TOKEN}\n"), 0o600)));
            let s = Settings::load(&env).unwrap();
            assert_eq!(s.server.as_str(), "http://musterd.example:7070");
            assert_eq!(s.machine.as_str(), "mac");
            assert_eq!(s.token.expose(), TOKEN);
            assert_eq!(format!("{:?}", s.token), "MachineToken(..)");
            assert_eq!(s.helper, None);
        }

        #[test]
        fn the_file_can_turn_the_helper_off_and_only_with_a_known_mode() {
            let with = |line: &str| setup(&format!("{CONFIG}{line}\n"), Some((TOKEN, 0o600)));
            let (_tmp, env) = with("helper = \"off\"");
            assert_eq!(Settings::load(&env).unwrap().helper, Some(HelperMode::Off));
            let (_tmp, env) = with("helper = \"on\"");
            let e = Settings::load(&env).unwrap_err();
            assert!(matches!(e, ConfigError::ParseConfig { .. }), "{e}");
        }

        #[test]
        fn the_server_is_read_without_the_token() {
            let (_tmp, env) = setup(CONFIG, None);
            let server = Settings::server(&env).unwrap();
            assert_eq!(server.as_str(), "http://musterd.example:7070");
        }

        #[test]
        fn token_path_moves_the_token_and_tilde_is_the_home_directory() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("muster");
            std::fs::create_dir(&dir).unwrap();
            write(tmp.path(), "elsewhere", TOKEN, 0o600);
            let at = |path: &str| format!("{CONFIG}token_path = \"{path}\"\n");
            let mut env = env_in(tmp.path());
            env.home = Some(tmp.path().to_owned());
            // `~/` is the home directory; a relative path starts in the config directory.
            for path in [
                "~/elsewhere",
                "../elsewhere",
                &tmp.path().join("elsewhere").display().to_string(),
            ] {
                write(&dir, "config.toml", &at(path), 0o644);
                let s = Settings::load(&env).unwrap_or_else(|e| panic!("{path}: {e}"));
                assert_eq!(s.token.expose(), TOKEN, "{path}");
            }
        }

        #[test]
        fn a_token_file_anyone_else_can_use_is_refused_as_not_authorized() {
            for mode in [0o640, 0o604, 0o660, 0o666, 0o700 | 0o010] {
                let (_tmp, env) = setup(CONFIG, Some((TOKEN, mode)));
                let e = Settings::load(&env).unwrap_err();
                assert!(
                    matches!(e, ConfigError::TokenFileOpen { mode: m, .. } if m == mode),
                    "{mode:o}: {e}"
                );
                assert_eq!(e.exit_code(), ExitCode::Unauthorized);
                assert!(!e.to_string().contains(TOKEN));
            }
            for mode in [0o600, 0o400] {
                let (_tmp, env) = setup(CONFIG, Some((TOKEN, mode)));
                assert!(Settings::load(&env).is_ok(), "{mode:o}");
            }
        }

        #[test]
        fn a_missing_empty_or_odd_token_file_is_not_authorized() {
            let (_tmp, env) = setup(CONFIG, None);
            let e = Settings::load(&env).unwrap_err();
            assert!(matches!(e, ConfigError::ReadToken { .. }), "{e}");
            assert_eq!(e.exit_code(), ExitCode::Unauthorized);
            for (text, empty) in [
                ("", true),
                (" \n", true),
                ("two words", false),
                ("tok\u{e9}n", false),
            ] {
                let (_tmp, env) = setup(CONFIG, Some((text, 0o600)));
                let e = Settings::load(&env).unwrap_err();
                assert_eq!(
                    matches!(e, ConfigError::EmptyToken { .. }),
                    empty,
                    "{text:?}: {e}"
                );
                assert_eq!(e.exit_code(), ExitCode::Unauthorized);
            }
        }

        #[test]
        fn a_missing_or_wrong_config_file_is_bad_input() {
            let tmp = tempfile::tempdir().unwrap();
            let e = Settings::load(&env_in(tmp.path())).unwrap_err();
            assert!(matches!(e, ConfigError::ReadConfig { .. }), "{e}");
            assert_eq!(e.exit_code(), ExitCode::BadInput);
            for text in [
                "",
                "server = \"http://h:1\"",
                "machine = \"mac\"",
                "server = \"ftp://h:1\"\nmachine = \"mac\"",
                "server = \"http://h:1\"\nmachine = \"Mac\"",
                "server = \"http://h:1\"\nmachine = \"mac\"\ntoken = \"x\"",
                "server = ",
            ] {
                let (_tmp, env) = setup(text, Some((TOKEN, 0o600)));
                let e = Settings::load(&env).unwrap_err();
                assert!(
                    matches!(
                        e,
                        ConfigError::ParseConfig { .. } | ConfigError::Server { .. }
                    ),
                    "{text:?}: {e}"
                );
                assert_eq!(e.exit_code(), ExitCode::BadInput, "{text:?}");
            }
        }
    }
}
