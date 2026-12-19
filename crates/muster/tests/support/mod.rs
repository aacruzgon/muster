//! Runs the real `muster` binary in a throwaway home with a valid configuration,
//! against a local server that records every request and answers each one at once
//! with a "not found" problem.
//!
//! The server is what lets these tests outlive the stubs: a command that isn't built
//! says so, and a built one asks the server, which answers in a millisecond. Either
//! way the command ran ([`Run::ran`]), and what a built command sent can be checked
//! ([`Run::sent`]), such as a claim token that must not travel with a request about
//! another task (issue #7).

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use muster_api::{API_VERSION, HEADER_API_VERSION, HEADER_MIN_CLI_VERSION, Problem};
use muster_core::ExitCode;

/// The machine token in the token file.
pub(crate) const MACHINE_TOKEN: &str = "machine-token-0123456789abcdef";

/// What a run did.
#[derive(Debug)]
pub(crate) struct Run {
    /// The exit code.
    pub(crate) code: Option<i32>,
    /// Standard error.
    pub(crate) stderr: String,
    /// Every request the server got during the run, as text: the request line, the
    /// headers and the body.
    pub(crate) requests: Vec<String>,
}

impl Run {
    /// The command line was accepted and the settings were good, so the command ran:
    /// it said it isn't built yet, or, once built, it asked the server.
    pub(crate) fn ran(&self) -> bool {
        self.stderr.contains("isn't built yet") || !self.requests.is_empty()
    }

    /// Whether any request carried `text`, in a header or in the body.
    pub(crate) fn sent(&self, text: &str) -> bool {
        self.requests.iter().any(|r| r.contains(text))
    }
}

/// A config directory, and the binary run against it and its server.
pub(crate) struct Muster {
    /// Holds the config directory for as long as the runs do.
    dir: tempfile::TempDir,
    /// The requests the server got since the last run began.
    log: Arc<Mutex<Vec<String>>>,
}

impl Muster {
    /// A home with a good `config.toml`, naming the recording server, and a token
    /// file of mode 600. Tests take parts away through [`Muster::config_dir`].
    pub(crate) fn configured() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (server, log) = serve();
        let m = Self { dir, log };
        let config = m.config_dir();
        std::fs::create_dir(&config).unwrap();
        std::fs::write(
            config.join("config.toml"),
            format!("server = \"{server}\"\nmachine = \"mac\"\n"),
        )
        .unwrap();
        let token = config.join("token");
        std::fs::write(&token, MACHINE_TOKEN).unwrap();
        set_mode(&token, 0o600);
        m
    }

    /// `$XDG_CONFIG_HOME/muster`, with `config.toml` and `token`.
    pub(crate) fn config_dir(&self) -> PathBuf {
        self.dir.path().join("muster")
    }

    /// The binary, with `args` and `env`, and every variable of the test process's
    /// own removed.
    pub(crate) fn command(&self, args: &[&str], env: &[(&str, &str)]) -> Command {
        self.command_of(env!("CARGO_BIN_EXE_muster"), args, env)
    }

    /// `program` in the environment [`Muster::command`] gives the binary: nothing of the
    /// test process's own (no `MUSTER_*`, no `XDG_*`), but a home and a config home.
    pub(crate) fn command_of(&self, program: &str, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .env_clear()
            .env("XDG_CONFIG_HOME", self.dir.path())
            .env("HOME", self.dir.path())
            .envs(env.iter().copied());
        cmd
    }

    /// Runs `muster args` with `env` set, and what it did.
    pub(crate) fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Run {
        self.run_command(self.command(args, env), "")
    }

    /// Runs `command`, made by [`Muster::command`] or [`Muster::command_of`], with `stdin`
    /// on its standard input, and what it did.
    pub(crate) fn run_command(&self, mut command: Command, stdin: &str) -> Run {
        command.stdout(Stdio::piped());
        self.run_command_keeping_stdout(command, stdin)
    }

    /// As [`Muster::run_command`], with the standard output `command` was given.
    pub(crate) fn run_command_keeping_stdout(&self, mut command: Command, stdin: &str) -> Run {
        self.log.lock().unwrap().clear();
        let mut child = command
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that exits without reading its input leaves this pipe broken.
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        let out = child.wait_with_output().unwrap();
        // The server records a request before it answers, and the binary waits for
        // the answer, so every request is in the log by the time the binary exits.
        let requests = core::mem::take(&mut *self.log.lock().unwrap());
        Run {
            code: out.status.code(),
            stderr: String::from_utf8(out.stderr).unwrap(),
            requests,
        }
    }
}

/// Sets a file's permission bits.
pub(crate) fn set_mode(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Starts the recording server: its address, and its log.
fn serve() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let log = Arc::new(Mutex::new(Vec::new()));
    let shared = Arc::clone(&log);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let log = Arc::clone(&shared);
            std::thread::spawn(move || {
                let _ = answer(stream, &log);
            });
        }
    });
    (address, log)
}

/// Reads one request, records it, and answers "not found" with this API's versions.
fn answer(stream: TcpStream, log: &Mutex<Vec<String>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut text = String::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            length = v.trim().parse().unwrap_or(0);
        }
        let end = line.trim_end().is_empty();
        text.push_str(&line);
        if end {
            break;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    text.push_str(&String::from_utf8_lossy(&body));
    log.lock().unwrap().push(text);
    let problem = serde_json::to_string(
        &Problem::new(ExitCode::NotFound, "the test server has nothing").unwrap(),
    )
    .unwrap();
    let mut out = stream;
    write!(
        out,
        "HTTP/1.1 404 Not Found\r\nConnection: close\r\n\
         Content-Type: application/problem+json\r\nContent-Length: {}\r\n\
         {HEADER_API_VERSION}: {API_VERSION}\r\n{HEADER_MIN_CLI_VERSION}: 0.1.0\r\n\r\n{problem}",
        problem.len()
    )
}
