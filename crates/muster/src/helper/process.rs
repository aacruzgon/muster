//! The helper's side: `muster helper`.

use core::time::Duration;
use std::io::{self, BufReader, Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use ureq::http;

use super::ipc::{self, Answer, Call, Failure, Hello, Timed, Welcome};
use super::upstream::{self, Upstream};
use super::{CONNECTION_IDLE, HelperError, IDLE_EXIT, MAX_BODY, MAX_CALLS, Place, is_same_user};
use crate::cli::HelperArgs;
use crate::client::{Limits, send_once};
use crate::config::{Environment, Settings};
use crate::error::CliError;

/// How long the helper waits for a command's first line, and again for its call and to pass
/// its answer on: a command that stops talking doesn't hold a place.
const COMMAND_WAIT: Duration = Duration::from_secs(5);

/// The longest attempt, whatever a command asks for: above any the CLI makes through the helper.
const MAX_ATTEMPT: Duration = Duration::from_secs(30);

/// The pause after a failed `accept`, such as one for want of descriptors.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);

/// `muster helper`: serves the user's commands until none has come for a while.
///
/// # Errors
/// When another helper runs, or the socket can't be set up safely.
pub(crate) fn run(env: &Environment, args: &HelperArgs) -> Result<(), CliError> {
    detach()
        .and_then(|()| {
            let options = Options {
                idle: args.idle.unwrap_or(IDLE_EXIT),
                connection_idle: args.connection_idle.unwrap_or(CONNECTION_IDLE),
                verbose: args.verbose,
            };
            serve(env, options)
        })
        .map_err(|e| CliError::command(e.exit_code(), e))
}

/// Leaves what the command that started this process gave it: its descriptors but the standard
/// three (a pipe or a lock another process waits for the end of), its session, its directory and
/// its signal mask. Then hides the process, whose memory will hold tokens: no core file, and on
/// Linux no other process of the user's may read it.
fn detach() -> Result<(), HelperError> {
    // Read whole before any is closed: the listing has one of its own, gone by then. Nothing
    // else is open yet, so none closed here belongs to anything in this process.
    let inherited: Vec<i32> = std::fs::read_dir("/dev/fd")
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(|fd| *fd > 2)
        .collect();
    for fd in inherited {
        let _ = nix::unistd::close(fd);
    }
    // Refused to a process group's leader, as one started by hand in a shell is: that one
    // stays in its terminal.
    let _ = nix::unistd::setsid();
    let _ = std::env::set_current_dir("/");
    let _ = nix::sys::signal::SigSet::empty().thread_set_mask();
    let _ = nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_CORE, 0, 0);
    crate::token_fd::hide().map_err(HelperError::NotHidden)
}

/// What `muster helper`'s flags set.
#[derive(Debug, Clone, Copy)]
pub(super) struct Options {
    pub(super) idle: Duration,
    pub(super) connection_idle: Duration,
    pub(super) verbose: bool,
}

/// What the helper's threads share.
struct Helper {
    env: Environment,
    program: Program,
    options: Options,
    upstream: Mutex<Upstream>,
    state: Mutex<State>,
    /// Notified when a call ends.
    ended: Condvar,
    /// A byte here wakes the thread that waits for commands.
    wake: UnixStream,
}

struct State {
    /// Commands being served.
    calls: usize,
    /// When the last call ended, or the helper started.
    last: Instant,
    /// Set once the helper is to take no more calls and end.
    retiring: bool,
}

/// The program this process runs, as its file was when it started.
struct Program {
    path: Option<PathBuf>,
    file: Option<(u64, u64, i64, i64)>,
}

impl Program {
    fn now(path: Option<PathBuf>) -> Self {
        let file = path.as_ref().and_then(Self::identity);
        Self { path, file }
    }

    fn identity(path: &PathBuf) -> Option<(u64, u64, i64, i64)> {
        let file = std::fs::metadata(path).ok()?;
        Some((file.dev(), file.ino(), file.mtime(), file.mtime_nsec()))
    }

    /// Whether another program is there now, as after a deploy, or none.
    fn was_replaced(&self) -> bool {
        self.path.as_ref().and_then(Self::identity) != self.file
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A thread that panicked left nothing half-done in either: counts and a pool.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Takes the lock and the socket, and serves commands until none has come for
/// [`Options::idle`], or the helper is to retire.
pub(super) fn serve(env: &Environment, options: Options) -> Result<(), HelperError> {
    // Before anything is made: a home that is gone by now isn't made again.
    Settings::server(env).map_err(HelperError::Config)?;
    let place = Place::of(env).ok_or(HelperError::NoStateDir)?;
    let held = place.take_lock()?;
    let (listener, file) = place.listen(&held)?;
    let (wake, woken) = UnixStream::pair()
        .and_then(|(wake, woken)| {
            wake.set_nonblocking(true)?;
            woken.set_nonblocking(true)?;
            Ok((wake, woken))
        })
        .map_err(|source| HelperError::Setup {
            path: place.socket(),
            source,
        })?;
    let helper = Arc::new(Helper {
        env: env.clone(),
        program: Program::now(env.program.clone()),
        options,
        upstream: Mutex::new(Upstream::new(options.connection_idle)),
        state: Mutex::new(State {
            calls: 0,
            last: Instant::now(),
            retiring: false,
        }),
        ended: Condvar::new(),
        wake,
    });
    let served = helper.accept_until_done(&listener, &woken);
    // In this order: once the lock is free another helper may listen, so the socket's file goes
    // before the listener, and the lock last. A command in the queue is hung up on, and uses
    // its own connection.
    drop(file);
    drop(listener);
    let state = lock(&helper.state);
    let _none = helper
        .ended
        .wait_while(state, |state| state.calls > 0)
        .unwrap_or_else(PoisonError::into_inner);
    drop(held);
    served
}

impl Helper {
    fn accept_until_done(
        self: &Arc<Self>,
        listener: &UnixListener,
        mut woken: &UnixStream,
    ) -> Result<(), HelperError> {
        while let Some(wait) = self.wait() {
            let mut fds = [
                PollFd::new(listener.as_fd(), PollFlags::POLLIN),
                PollFd::new(woken.as_fd(), PollFlags::POLLIN),
            ];
            // Rounded up, so that it doesn't end just short of the time and come round again.
            let wait =
                PollTimeout::try_from(wait + Duration::from_millis(1)).unwrap_or(PollTimeout::MAX);
            match poll(&mut fds, wait) {
                Ok(_) | Err(nix::errno::Errno::EINTR) => {}
                Err(e) => return Err(HelperError::Wait(e)),
            }
            let _ = woken.read(&mut [0; 64]);
            match listener.accept() {
                Ok((stream, _)) => self.take(stream),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => std::thread::sleep(ACCEPT_PAUSE),
            }
        }
        Ok(())
    }

    /// How long to wait for a command; none when the helper is done.
    fn wait(&self) -> Option<Duration> {
        let state = lock(&self.state);
        if state.retiring {
            return None;
        }
        if state.calls > 0 {
            return Some(self.options.idle);
        }
        self.options
            .idle
            .checked_sub(state.last.elapsed())
            .filter(|left| !left.is_zero())
    }

    /// Serves the command at the other end of `stream` on a thread of its own, or hangs up when
    /// too many are being served.
    fn take(self: &Arc<Self>, stream: UnixStream) {
        {
            let mut state = lock(&self.state);
            if state.calls >= MAX_CALLS {
                return;
            }
            state.calls += 1;
        }
        let place = InUse(Arc::clone(self));
        // With no thread to be had the closure is dropped, and with it the place and the stream.
        let _ = std::thread::Builder::new().spawn(move || {
            // A command that hangs up, or says what it shouldn't, is served no further.
            let _ = place.0.talk(&stream);
        });
    }

    /// The exchange [`ipc`] describes.
    fn talk(&self, stream: &UnixStream) -> io::Result<()> {
        // On macOS an accepted socket is as the listener is.
        stream.set_nonblocking(false)?;
        if !is_same_user(stream) {
            return Ok(());
        }
        let soon = || Instant::now() + COMMAND_WAIT;
        let mut input = BufReader::new(Timed::new(stream, soon()));
        let hello: Hello = ipc::receive(&mut input)?;
        if self.program.was_replaced() {
            self.retire();
        }
        let ready = hello.muster_helper == ipc::VERSION && !lock(&self.state).retiring;
        let welcome = Welcome {
            muster_helper: ipc::VERSION,
            ready,
            capabilities: vec![ipc::ATTEMPT.to_owned()],
        };
        ipc::send(&mut Timed::new(stream, soon()), None, &welcome, &[])?;
        if !ready {
            return Ok(());
        }
        input.get_mut().until(soon());
        let call: Call = ipc::receive(&mut input)?;
        let body = match call.body {
            Some(length) if length > MAX_BODY => return Ok(()),
            Some(length) => Some(ipc::receive_body(&mut input, length)?),
            None => None,
        };
        let answered = self.answer(stream, &call, body.as_deref());
        lock(&self.state).last = Instant::now();
        answered
    }

    /// Makes `call`'s attempt, and tells the command at the other end of `stream` how it ended.
    fn answer(&self, stream: &UnixStream, call: &Call, body: Option<&[u8]>) -> io::Result<()> {
        let mut out = Timed::new(stream, Instant::now() + COMMAND_WAIT);
        // Read again each time, so that a changed file is followed at once.
        let server = Settings::server(&self.env).ok();
        let known = server
            .is_some_and(|server| server.socket_path().is_none() && server.as_str() == call.origin);
        if !known || !call.path.starts_with("/v1/") {
            return out.write_all(&[ipc::DECLINED]);
        }
        let mut request = http::Request::builder()
            .method(call.method.as_str())
            .uri(format!("{}{}", call.origin, call.path));
        for (name, value) in &call.headers {
            request = request.header(name, value);
        }
        let limits = Limits {
            whole: call.whole.min(MAX_ATTEMPT),
            connect: call.connect.min(MAX_ATTEMPT),
        };
        let began = Instant::now();
        let agent = lock(&self.upstream).agent(&call.origin);
        upstream::begin(stream.try_clone()?);
        let sent = send_once(&agent, request, body, limits);
        let did = upstream::end();
        if self.options.verbose {
            let how = match &sent {
                Ok(response) => response.status().as_u16().to_string(),
                Err(e) => format!("failed ({e})"),
            };
            // Whoever reads this may be gone, which is no reason to fail a command.
            let _ = writeln!(
                io::stderr(),
                "{} {} {how} {} {:?}",
                call.method,
                call.path.split('?').next().unwrap_or_default(),
                if did.open { "new" } else { "reused" },
                began.elapsed(),
            );
        }
        out.until(Instant::now() + COMMAND_WAIT);
        match sent {
            Ok(response) => {
                let (head, body) = response.into_parts();
                let answer = Answer {
                    status: head.status.as_u16(),
                    headers: head
                        .headers
                        .iter()
                        .map(|(name, value)| {
                            let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
                            (name.as_str().to_owned(), value)
                        })
                        .collect(),
                    body: body.len(),
                };
                ipc::send(&mut out, Some(ipc::ANSWER), &answer, &body)
            }
            // Nobody is there to tell, and it says nothing of the server.
            Err(_) if did.abandoned => Ok(()),
            Err(e) => {
                lock(&self.upstream).forget();
                if !did.write {
                    // It couldn't connect. That may be this process's own trouble, as when a
                    // sandbox it was started in has no network, so the next command starts
                    // another.
                    self.retire();
                }
                if did.write || matches!(e, ureq::Error::Timeout(_)) {
                    ipc::send(&mut out, Some(ipc::FAILED), &Failure::from(&e), &[])
                } else {
                    out.write_all(&[ipc::DECLINED])
                }
            }
        }
    }

    /// Has the helper end once the calls it serves have.
    fn retire(&self) {
        lock(&self.state).retiring = true;
        let _ = (&self.wake).write(b"r");
    }
}

/// One command's place among [`MAX_CALLS`], given back when dropped.
struct InUse(Arc<Helper>);

impl Drop for InUse {
    fn drop(&mut self) {
        lock(&self.0.state).calls -= 1;
        self.0.ended.notify_all();
        // The wait for the next command was set while this one was served.
        let _ = (&self.0.wake).write(b"e");
    }
}
