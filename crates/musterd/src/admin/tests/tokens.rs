//! Machine-token storage and `token rotate` (docs/security.md, "Who can reach what"): the
//! file at mode 600, the old token refused at once, and no token logged.

use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use jiff::Timestamp;
use muster_core::{ExitCode, Machine};
use muster_testkit::mem::{MemClock, MemStore};
use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed};
use tower::ServiceExt;
use tracing_subscriber::fmt::MakeWriter;

use super::{Rig, chain, mode};
use crate::admin::error::AdminError;
use crate::admin::tokens::{load_machine_tokens, rotate};
use crate::admin::{Admin, TokenCommand};
use crate::auth::{Auth, FixedPeers, MachineTokens, TokenFileError, TokenHash, UserId};
use crate::{AppState, router};

fn machine(name: &str) -> Machine {
    name.parse().unwrap()
}

fn rotate_command(name: &str) -> Admin {
    Admin::Token(TokenCommand::Rotate {
        machine: machine(name),
    })
}

/// A token file holding the hashes of `old-mac` and `old-debian`, and the tokens it loads.
fn written(path: &Path) -> Arc<MachineTokens> {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        format!(
            "[machines]\nmac = \"{}\"\ndebian = \"{}\"\n",
            TokenHash::of("old-mac"),
            TokenHash::of("old-debian")
        ),
    )
    .unwrap();
    Arc::new(load_machine_tokens(path).unwrap())
}

/// The token a successful rotation printed.
fn printed(out: &str) -> &str {
    let token = out.strip_suffix('\n').unwrap();
    assert!(
        token.len() == 64
            && token
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
        "{out:?}"
    );
    token
}

fn state(rig: &Rig) -> AppState<MemStore> {
    let store = MemStore::new(MemClock::new(Timestamp::now()));
    AppState::new(Arc::new(store), rig.loaded())
}

#[tokio::test]
async fn rotating_writes_the_file_at_600_and_the_old_token_stops_working_at_once() {
    let rig = Rig::new("127.0.0.1:1");
    let path = rig.loaded().machine_tokens;
    let tokens = written(&path);
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    let state = state(&rig);
    // The API, checking the same tokens the admin socket swaps.
    let peer = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let config = rig.loaded();
    let auth = Arc::new(Auth::new(
        FixedPeers::new().with(peer, "alans-macbook-pro", Some(UserId(1))),
        &config.allowed_peers,
        config.bind,
        Arc::clone(&tokens),
    ));
    let app = router(state.clone(), auth);
    let ready = |token: &str| {
        let mut request = Request::builder()
            .uri("/v1/ready")
            .header("authorization", format!("Bearer {token}"))
            .header("Muster-Agent", "mac:w1")
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::new(peer, 40_000)));
        let app = app.clone();
        async move { app.oneshot(request).await.unwrap().status() }
    };
    let _served = rig.serve(state, Arc::clone(&tokens)).await;
    assert_eq!(ready("old-mac").await, StatusCode::OK);

    let ran = rig.run(rotate_command("mac")).await;
    assert!(ran.notes.contains("mac"), "{}", ran.notes);
    let notes = ran.notes.clone();
    let out = ran.ok();
    let new = printed(&out);
    assert!(!notes.contains(new), "{notes}");

    // At once, with no restart.
    assert_eq!(ready("old-mac").await, StatusCode::UNAUTHORIZED);
    assert_eq!(ready(new).await, StatusCode::OK);
    // The file says the same, at mode 600, with the hash and never the token.
    assert_eq!(mode(&path), 0o600);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains(new), "{text}");
    assert!(text.contains(&TokenHash::of(new).to_string()), "{text}");
    let reloaded = load_machine_tokens(&path).unwrap();
    assert_eq!(reloaded.verify(new), Some(machine("mac")));
    assert_eq!(reloaded.verify("old-mac"), None);
    // The other machine is untouched.
    for holder in [&reloaded, tokens.as_ref()] {
        assert_eq!(holder.verify("old-debian"), Some(machine("debian")));
    }
    // No leftover file beside it.
    let beside: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(beside, ["machine-tokens.toml"]);

    // A second rotation retires the first new token too.
    let out = rig.run(rotate_command("mac")).await.ok();
    assert_eq!(ready(new).await, StatusCode::UNAUTHORIZED);
    assert_eq!(ready(printed(&out)).await, StatusCode::OK);
}

#[tokio::test]
async fn the_first_token_creates_the_file_and_its_directory() {
    let rig = Rig::new("127.0.0.1:1");
    let path = rig.loaded().machine_tokens;
    assert!(!path.parent().unwrap().exists());
    // `musterd` starts with no file: no machine is let in.
    let tokens = Arc::new(load_machine_tokens(&path).unwrap());
    assert_eq!(tokens.machines(), Vec::<Machine>::new());
    let _served = rig.serve(state(&rig), Arc::clone(&tokens)).await;
    let out = rig.run(rotate_command("debian")).await.ok();
    assert_eq!(tokens.verify(printed(&out)), Some(machine("debian")));
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(path.parent().unwrap()), 0o700);
    assert_eq!(
        load_machine_tokens(&path).unwrap().machines(),
        [machine("debian")]
    );
}

/// `musterd` is the machine of the events the server makes itself (docs/data-model.md), so
/// no client may be given a token in its name.
#[tokio::test]
async fn the_servers_own_machine_is_never_given_a_token() {
    let rig = Rig::new("127.0.0.1:1");
    let path = rig.loaded().machine_tokens;
    let tokens = written(&path);
    let before = std::fs::read(&path).unwrap();
    let _served = rig.serve(state(&rig), Arc::clone(&tokens)).await;
    let ran = rig.run(rotate_command(muster_store::SERVER_MACHINE)).await;
    assert_eq!(ran.out, "");
    let error = ran.err();
    assert_eq!(error.exit_code(), ExitCode::BadInput, "{error}");
    assert!(chain(error).contains("reserved"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(tokens.machines(), [machine("debian"), machine("mac")]);
    // Nor by the call itself, whoever makes it.
    assert!(rotate(&path, &tokens, &machine(muster_store::SERVER_MACHINE)).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[tokio::test]
async fn a_file_that_cant_be_written_leaves_the_old_token_working() {
    let rig = Rig::new("127.0.0.1:1");
    let path = rig.loaded().machine_tokens;
    let tokens = written(&path);
    // A directory where the new file would be written, which can't be removed as a file.
    let blocked = path.parent().unwrap().join(".machine-tokens.toml.new");
    std::fs::create_dir(&blocked).unwrap();
    let _served = rig.serve(state(&rig), Arc::clone(&tokens)).await;
    let before = std::fs::read(&path).unwrap();
    let ran = rig.run(rotate_command("mac")).await;
    assert_eq!(ran.out, "");
    let error = ran.err();
    assert!(
        matches!(
            &error,
            AdminError::Refused { code: ExitCode::Internal, message }
                if message.contains("can't write")
        ),
        "{error}"
    );
    assert!(chain(error).contains("machine-tokens.toml"));
    assert_eq!(tokens.verify("old-mac"), Some(machine("mac")));
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn a_write_that_was_cut_off_is_started_over() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("machine-tokens.toml");
    let left = dir.path().join(".machine-tokens.toml.new");
    std::fs::write(&left, "half a file").unwrap();
    let tokens = written(&path);
    let token = rotate(&path, &tokens, &machine("mac")).unwrap();
    assert!(!left.exists());
    assert_eq!(
        load_machine_tokens(&path).unwrap().verify(token.expose()),
        Some(machine("mac"))
    );
    assert!(!format!("{token:?}").contains(token.expose()));
}

#[test]
fn loading_tells_a_missing_file_from_a_bad_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("machine-tokens.toml");
    let absent = load_machine_tokens(&path).unwrap();
    assert_eq!(absent.machines(), Vec::<Machine>::new());
    std::fs::write(&path, "[machines]\nmac = \"not a hash\"\n").unwrap();
    assert!(matches!(
        load_machine_tokens(&path),
        Err(TokenFileError::Parse(_))
    ));
    // Something that exists and can't be read is an error, not an empty set.
    let err = load_machine_tokens(dir.path()).unwrap_err();
    assert!(matches!(err, TokenFileError::Read { .. }), "{err:?}");
}

/// Everything `tracing` writes, kept.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn text(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

impl io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Captured {
    type Writer = Self;

    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

/// One thread runs the server and the command, so the subscriber set here sees both.
#[tokio::test(flavor = "current_thread")]
async fn no_log_line_holds_a_token() {
    // While only one subscriber is alive, `tracing` judges a log statement it meets for
    // the first time by the subscriber of the thread that meets it, and keeps the answer:
    // another test's thread has none, and the statement would stay off here too. With a
    // second one alive, it asks each.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let log = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(log.clone())
        .finish();
    let _logging = tracing::subscriber::set_default(subscriber);

    let rig = Rig::new("127.0.0.1:1");
    let tokens = written(&rig.loaded().machine_tokens);
    let _served = rig.serve(state(&rig), tokens).await;
    let out = rig.run(rotate_command("mac")).await.ok();
    let new = printed(&out);
    // The rotation was logged, so the log really was captured.
    let text = log.text();
    assert!(text.contains("rotated a machine token"), "{text}");
    assert!(!text.contains(new), "{text}");
    assert!(!text.contains(&TokenHash::of(new).to_string()), "{text}");
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(0xD5_0004),
        ..ProptestConfig::default()
    })]

    /// After any rotations, in any order, the file and the server hold the same hashes, each
    /// machine's newest token is the one that works, and every token is new.
    #[test]
    fn after_any_rotations_only_each_machines_newest_token_works(
        machines in prop::collection::vec(prop_oneof!["mac", "debian", "m[0-9]"], 1..8),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/machine-tokens.toml");
        let tokens = MachineTokens::default();
        let mut newest = BTreeMap::new();
        let mut retired = Vec::new();
        for name in &machines {
            let token = rotate(&path, &tokens, &machine(name)).unwrap();
            let token = token.expose().to_owned();
            prop_assert!(!retired.contains(&token));
            if let Some(old) = newest.insert(machine(name), token) {
                retired.push(old);
            }
            let file = load_machine_tokens(&path).unwrap();
            prop_assert_eq!(file.to_toml().unwrap(), tokens.to_toml().unwrap());
            for (holder, token) in &newest {
                let found = file.verify(token);
                prop_assert_eq!(found.as_ref(), Some(holder));
            }
            for token in &retired {
                prop_assert_eq!(file.verify(token), None);
            }
        }
        prop_assert_eq!(tokens.machines(), newest.into_keys().collect::<Vec<_>>());
    }
}
