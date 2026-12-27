//! The CLI's side: finding the helper, starting one, and making an attempt through it.
//!
//! Nothing here may fail a command. Whatever is wrong with the helper before it begins to write
//! the request, the attempt is the caller's to make over its own connection. Once anything has
//! gone wrong, the rest of the process's requests are too.

use core::sync::atomic::{AtomicBool, Ordering};
use std::ffi::OsString;
use std::io::{self, BufReader, Read as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use ureq::http;

use super::ipc::{self, Answer, Call, Failure, Hello, Timed, Welcome};
use super::{Found, HANDSHAKE, MAX_BODY, Place, is_same_user};
use crate::client::{Limits, user_agent, wire};
use crate::config::{Environment, HelperMode, ServerUrl};

/// The way to the helper, for one client.
#[derive(Debug)]
pub(crate) struct Relay {
    place: Place,
    /// What a helper is started from, and the only environment it gets: where the CLI's
    /// configuration and state are.
    program: PathBuf,
    env: Vec<(&'static str, OsString)>,
    /// Set once the helper couldn't be used, so that nothing later waits for it.
    off: AtomicBool,
    /// Set once this process has tried to start a helper.
    started: AtomicBool,
}

/// How an attempt through the helper ended.
enum Outcome {
    /// With the server's answer, or with a failure to report as the attempt's own.
    Ended(Result<http::Response<Vec<u8>>, ureq::Error>),
    /// Without a byte sent to the server.
    NotMade,
}

impl Relay {
    /// The way to the helper for requests to `server`, or none: when it is turned off, the
    /// server is on this machine and `mode` doesn't ask for it all the same, the server's
    /// certificate is checked against this process's own roots, or `env` gives no place or
    /// program for a helper.
    pub(crate) fn to(server: &ServerUrl, mode: HelperMode, env: &Environment) -> Option<Self> {
        let wanted = match mode {
            HelperMode::Off => false,
            HelperMode::Auto => !server.is_local(),
            HelperMode::Always => server.socket_path().is_none(),
        };
        if !wanted || (env.own_roots && server.as_str().starts_with("https:")) {
            return None;
        }
        let directories = [
            ("HOME", &env.home),
            ("XDG_CONFIG_HOME", &env.xdg_config_home),
            ("XDG_STATE_HOME", &env.xdg_state_home),
        ];
        Some(Self {
            place: Place::of(env)?,
            program: env.program.clone()?,
            env: directories
                .into_iter()
                .filter_map(|(name, dir)| Some((name, dir.clone()?.into_os_string())))
                .collect(),
            off: AtomicBool::new(false),
            started: AtomicBool::new(false),
        })
    }

    /// Makes one attempt through the helper, within `limits`. None when no byte of it was sent
    /// to the server: the caller then makes it itself, in what is left of `limits`.
    ///
    /// When the helper has begun to write the request, or may have, this records it as
    /// [`wire`] does for a connection of the CLI's own.
    pub(crate) fn attempt(
        &self,
        origin: &str,
        request: &http::request::Builder,
        body: Option<&[u8]>,
        limits: Limits,
    ) -> Option<Result<http::Response<Vec<u8>>, ureq::Error>> {
        if self.off.load(Ordering::Relaxed) || body.is_some_and(|body| body.len() > MAX_BODY) {
            return None;
        }
        let until = Instant::now() + limits.whole;
        let call = call(origin, request, body, limits)?;
        let stream = self.connect()?;
        let ended = match converse(&stream, call, body.unwrap_or_default(), until) {
            Outcome::Ended(ended) => Some(ended),
            Outcome::NotMade => None,
        };
        if !matches!(ended, Some(Ok(_))) {
            self.off.store(true, Ordering::Relaxed);
        }
        ended
    }

    /// A connection to a helper of this user's, starting one for later commands if there is
    /// none.
    fn connect(&self) -> Option<UnixStream> {
        let connected = match self.place.find() {
            Found::Socket => connect(&self.place.socket()),
            Found::Nothing => Err(io::ErrorKind::NotFound.into()),
            Found::Unsafe => Err(io::ErrorKind::PermissionDenied.into()),
        };
        match connected {
            Ok(stream) if is_same_user(&stream) => Some(stream),
            // Nobody answers on the socket, or (on macOS) its queue is full: the lock tells
            // the process this starts which.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                self.start();
                None
            }
            _ => {
                self.off.store(true, Ordering::Relaxed);
                None
            }
        }
    }

    /// Starts a helper and doesn't wait for it. The one that gets the lock stays.
    fn start(&self) {
        if self.started.swap(true, Ordering::Relaxed) || self.place.started_lately() {
            return;
        }
        let child = Command::new(&self.program)
            .arg("helper")
            .env_clear()
            .envs(self.env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut child) = child {
            // `muster run` lives for hours: a helper that ends is not to stay a zombie until
            // it does. The thread ends with the process.
            let _ = std::thread::Builder::new().spawn(move || child.wait());
        }
    }
}

/// `request` as the helper is told it. None when it isn't one that goes through the helper.
fn call(
    origin: &str,
    request: &http::request::Builder,
    body: Option<&[u8]>,
    limits: Limits,
) -> Option<Call> {
    let path = request.uri_ref()?.path_and_query()?.as_str();
    if !path.starts_with("/v1/") {
        return None;
    }
    let mut headers = request
        .headers_ref()?
        .iter()
        .map(|(name, value)| Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned())))
        .collect::<Option<Vec<_>>>()?;
    headers.push((http::header::USER_AGENT.as_str().to_owned(), user_agent()));
    Some(Call {
        origin: origin.to_owned(),
        path: path.to_owned(),
        method: request.method_ref()?.as_str().to_owned(),
        headers,
        body: body.map(<[u8]>::len),
        whole: limits.whole,
        connect: limits.connect,
    })
}

/// Connects to the socket at `path`, waiting at most [`HANDSHAKE`].
fn connect(path: &Path) -> io::Result<UnixStream> {
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.connect_timeout(&socket2::SockAddr::unix(path)?, HANDSHAKE)?;
    // As the client's own Unix connector: a full queue can look like a connection.
    socket.peer_addr()?;
    Ok(socket.into())
}

/// The exchange [`ipc`] describes, over `stream`. The answer is waited for until `until`.
fn converse(stream: &UnixStream, mut call: Call, body: &[u8], until: Instant) -> Outcome {
    let shaken = until.min(Instant::now() + HANDSHAKE);
    let mut out = Timed::new(stream, shaken);
    let mut input = BufReader::new(Timed::new(stream, shaken));
    let hello = Hello {
        muster_helper: ipc::VERSION,
    };
    let welcome =
        ipc::send(&mut out, None, &hello, &[]).and_then(|()| ipc::receive::<Welcome>(&mut input));
    if !welcome.is_ok_and(|welcome| welcome.takes_an_attempt()) {
        return Outcome::NotMade;
    }
    // The call carries the request's credentials: nothing before this line did.
    call.whole = until.saturating_duration_since(Instant::now());
    out.until(until);
    input.get_mut().until(until);
    if ipc::send(&mut out, None, &call, body).is_err() {
        // The helper makes no attempt of a call it doesn't have whole.
        return Outcome::NotMade;
    }
    let mut writing = false;
    loop {
        let mut tag = [0];
        match input.read_exact(&mut tag) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                // The helper may be about to write.
                wire::record();
                return Outcome::Ended(Err(ureq::Error::Timeout(ureq::Timeout::Global)));
            }
            Err(_) if writing => return Outcome::Ended(Err(lost())),
            Err(_) => return Outcome::NotMade,
        }
        return match tag[0] {
            ipc::WRITING if !writing => {
                writing = true;
                wire::record();
                continue;
            }
            ipc::ANSWER if writing => Outcome::Ended(answer(&mut input)),
            ipc::FAILED => Outcome::Ended(Err(
                ipc::receive::<Failure>(&mut input).map_or_else(|_| lost(), Into::into)
            )),
            _ if writing => Outcome::Ended(Err(lost())),
            _ => Outcome::NotMade,
        };
    }
}

/// The server's answer, as the helper passes it on.
fn answer(input: &mut BufReader<Timed<'_>>) -> Result<http::Response<Vec<u8>>, ureq::Error> {
    let head: Answer = ipc::receive(input).map_err(|e| cut(&e))?;
    let body = ipc::receive_body(input, head.body).map_err(|e| cut(&e))?;
    let mut response = http::Response::builder().status(head.status);
    for (name, value) in head.headers {
        response = response.header(name, value);
    }
    response.body(body).map_err(|_| lost())
}

/// What an answer that broke off on its way from the helper is.
fn cut(e: &io::Error) -> ureq::Error {
    match e.kind() {
        io::ErrorKind::TimedOut => ureq::Error::Timeout(ureq::Timeout::Global),
        _ => lost(),
    }
}

/// An answer lost with the helper, in the words of one lost with the CLI's own connection.
fn lost() -> ureq::Error {
    ureq::Error::Io(io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "Peer disconnected",
    ))
}
