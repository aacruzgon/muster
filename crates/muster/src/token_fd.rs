//! The claim token passed on an inherited descriptor instead of the command line, the
//! environment or standard output: `--token-fd N` and `--token-socket M` for the token on
//! its way in, and `claim --token-socket M` for a new claim's token on its way out
//! (docs/cli-and-api.md, "Commands").
//!
//! A token in the command line or in the environment can be read by any other process
//! of the same user while the CLI runs (`/proc/<pid>/cmdline` and `/proc/<pid>/environ`
//! on Linux, `ps -E` on macOS). So can one on standard output when that is a pipe: on
//! Linux, opening `/proc/<pid>/fd/1` gives the reader a read end of the same pipe, and
//! needs only read access. These modes keep the token out of all three.
//!
//! - **`--token-fd N`**: the caller writes the token into an anonymous pipe before the
//!   CLI starts and passes the read end as descriptor `N`. The CLI reads it up to the
//!   first newline or the end, at most [`MAX_LEN`] bytes, and closes it.
//! - **`--token-socket M`**: `M` is the CLI's end of a Unix socket pair the caller made.
//!   The CLI makes a second socket pair of its own, sends one end to the caller over `M`
//!   (one newline byte carrying it as `SCM_RIGHTS`), closes `M` and that end, and reads
//!   the token from the end it kept, as for `--token-fd`, waiting at most
//!   [`SOCKET_WAIT`] for each read. The caller writes the token into the end it
//!   received, and only if that end's peer credentials (`SO_PEERCRED` on Linux,
//!   `LOCAL_PEERPID` and `LOCAL_PEERCRED` on macOS) name the CLI's pid and the caller's
//!   own uid. On macOS `LOCAL_PEERPID` is the last process to send or receive on the
//!   peer socket, not the one that made it; that is the CLI here, since only it ever
//!   holds the end it kept.
//! - **`claim --token-socket M`**: the same hand-over the other way. The CLI makes its
//!   socket pair and sends one end over `M`, and the caller, once that end's peer
//!   credentials pass the same check, writes one newline into it to say it has taken
//!   it. Only then does the CLI open the connection that makes the claim; it writes the
//!   new claim's token, and a newline, into the end it kept, never on standard output.
//!
//! On Linux the CLI makes itself non-dumpable (`PR_SET_DUMPABLE` 0) before it touches
//! any of these descriptors, and so `claim --token-socket` before it connects to the
//! server: from then on no other process of the user, only root, can open its
//! `/proc/<pid>/mem`, `fd` or `environ`, copy one of its descriptors with `pidfd_getfd`,
//! or attach to it. Between its `exec` and that call it is dumpable, and what another
//! process of the same user opens or copies in that window it keeps after the bit is
//! set: the kernel checks access only then.
//!
//! - **A copy of a descriptor** (`/proc/<pid>/fd/N`, `pidfd_getfd`): the audit of #558
//!   copied a `--token-fd` pipe in 20 of 20 trials and read the token from it. With
//!   `--token-socket` the token travels on a socket made after the bit is set, which no
//!   copy can reach, and a copy of `M` can only send the caller a socket of its own,
//!   which the peer-credential check refuses. For `claim --token-socket` the connection
//!   that brings the token from the server is made after the bit is set too, and a copy
//!   of standard output gets everything the claim prints but the token. That path is
//!   closed for `--token-socket` and open for `--token-fd`.
//! - **The memory** (`/proc/<pid>/mem` opened, or a debugger attached, in the window):
//!   it can read the token once the caller has written it, with no injection needed.
//!   Neither mode stops that.
//!
//! What a process may do in the window depends on Yama's `ptrace_scope`. At 0, any
//! process of the user may copy descriptors with `pidfd_getfd`, open `mem` or attach. At
//! 1, those need it to be an ancestor of the CLI (the caller, or one of its own), but
//! opening `/proc/<pid>/fd/N` doesn't (it needs only read access), so a `--token-fd` pipe
//! stays open to any process of the user while `--token-socket` leaves nothing to one
//! that isn't an ancestor (`/proc` can't reopen a socket). A `muster` binary the user
//! can't read starts non-dumpable from its `exec`, so it has no window at all; that holds
//! only when root owns it, and a root-owned execute-only install is a follow-up.
//!
//! macOS has no `/proc` and no `pidfd_getfd`, and lets a process of the same user attach
//! to another only with a signed debugger's rights or root's, as long as Developer Mode
//! (`DevToolsSecurity`) is off; with it on, the user's own `lldb` attaches to a `muster`
//! built without the hardened runtime. Nothing is set there: `ptrace(PT_DENY_ATTACH)`
//! would also turn away the user's own debugger, and nix has no safe call for it.
//!
//! The descriptors are inherited: nothing in this process owns them, and the CLI reads
//! the token, or for `claim` hands its socket over, while it parses its command line,
//! before it opens anything of its own. That is what lets [`read_fd`], [`read_socket`]
//! and [`open_socket`] close them through a raw number without `unsafe`, which the
//! workspace forbids. Standard input, output and error (0, 1 and 2)
//! are refused, never read or closed. Every failure is refused with a reason that never
//! repeats what was read, and there is no fallback to `MUSTER_TOKEN`. On a system that
//! isn't Unix every mode is always refused.

use core::fmt;
use core::time::Duration;
use std::io;

use muster_core::ClaimToken;

/// The most bytes read before a newline: a token is 64, so anything this long is no
/// token, and reading stops.
pub(crate) const MAX_LEN: usize = 256;

/// How long `--token-socket` waits for each read of the token once it has sent its
/// socket (`SO_RCVTIMEO`): a caller that writes nothing for this long is refused. The
/// caller is trusted, so a whole-read deadline isn't kept.
pub(crate) const SOCKET_WAIT: Duration = Duration::from_secs(30);

/// Why a descriptor gave no claim token. None of them repeats what was read: it may be a
/// real token with a typo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum TokenFdError {
    /// 0, 1 or 2: the command's own standard input, output or error.
    #[error(
        "descriptor {0} is standard {name}: pass the token on descriptor 3 or above",
        name = standard_name(*.0)
    )]
    Standard(i32),
    /// Nothing is open at that number.
    #[error("descriptor {0} isn't open")]
    NotOpen(i32),
    /// `/dev/fd` is missing (on Linux it is `/proc/self/fd`), so no descriptor can be
    /// opened by its number.
    #[error("descriptor {0} can't be read: there is no /dev/fd (is /proc mounted?)")]
    NoDevFd(i32),
    /// It is open but can't be read: a socket, or a descriptor open only for writing.
    #[error("descriptor {fd} can't be read: {kind}")]
    Unreadable {
        /// The descriptor.
        fd: i32,
        /// What opening or reading it failed with.
        kind: io::ErrorKind,
    },
    /// `--token-socket`'s descriptor couldn't take the socket: it isn't a Unix socket,
    /// or the caller closed its end.
    #[error("descriptor {fd} can't be sent the token's socket: {errno}")]
    NotSent {
        /// The descriptor.
        fd: i32,
        /// What sending failed with.
        errno: nix::errno::Errno,
    },
    /// The socket pair couldn't be made.
    #[error("the token's socket can't be made: {0}")]
    NoSocket(nix::errno::Errno),
    /// `claim --token-socket`'s caller wrote something other than the newline that
    /// says it took the token's socket, or closed it.
    #[error("descriptor {0}'s caller didn't take the token's socket")]
    NotTaken(i32),
    /// The caller wrote nothing for [`SOCKET_WAIT`].
    #[error("descriptor {0}'s caller wrote nothing for {secs} seconds", secs = SOCKET_WAIT.as_secs())]
    TimedOut(i32),
    /// It ended, or its first line did, before any byte.
    #[error("descriptor {0} gave no token")]
    Empty(i32),
    /// More than [`MAX_LEN`] bytes without a newline.
    #[error("descriptor {0} gave more than {MAX_LEN} bytes before a newline")]
    TooLong(i32),
    /// What it gave isn't 64 lowercase hex digits.
    #[error("what descriptor {0} gave isn't a claim token (64 lowercase hex digits)")]
    Malformed(i32),
    /// The process couldn't make itself non-dumpable, so the token isn't read.
    #[cfg(target_os = "linux")]
    #[error("this process can't hide its memory from other processes ({0}), so it reads no token")]
    NotHidden(io::ErrorKind),
    /// Not a Unix system.
    #[cfg(not(unix))]
    #[error("a token can be read from a descriptor only on a Unix system")]
    Unsupported,
}

fn standard_name(fd: i32) -> impl fmt::Display {
    match fd {
        0 => "input",
        1 => "output",
        _ => "error",
    }
}

/// Refuses a standard or negative descriptor before anything is done with it.
fn check_number(fd: i32) -> Result<(), TokenFdError> {
    if (0..=2).contains(&fd) {
        return Err(TokenFdError::Standard(fd));
    }
    if fd < 0 {
        return Err(TokenFdError::NotOpen(fd));
    }
    Ok(())
}

/// `--token-fd`: the token from inherited descriptor `fd`, an anonymous pipe the caller
/// wrote it into, read once this process is non-dumpable (on Linux).
///
/// `fd` is closed on every path past the number's check, unless it isn't open.
///
/// # Ownership
/// `fd` must be inherited and owned by nothing in this process: it is closed through its
/// number. The command line is parsed before anything else is opened, which holds that.
///
/// # Errors
/// [`TokenFdError`]: `fd` is 0, 1 or 2, isn't open or can't be read, the process can't
/// be made non-dumpable, or what `fd` gave isn't a claim token.
#[cfg(unix)]
pub(crate) fn read_fd(fd: i32) -> Result<ClaimToken, TokenFdError> {
    check_number(fd)?;
    let token = hide().and_then(|()| {
        // Opening `/dev/fd/N` is `dup(N)` on macOS and the BSDs. On Linux it opens the
        // same pipe again (a regular file from its start), and fails for a socket. A
        // non-dumpable process may still open its own.
        let file = std::fs::File::open(format!("/dev/fd/{fd}")).map_err(|e| open_error(fd, &e))?;
        from_reader(file, fd)
    });
    if token != Err(TokenFdError::NotOpen(fd)) {
        close_inherited(fd);
    }
    token
}

/// `--token-socket`: the token from a socket pair this process makes once it is
/// non-dumpable (on Linux), one end of which it sends over inherited descriptor `m`, the
/// CLI's end of the caller's socket pair ([the module](self)).
///
/// `m` is closed on every path past the number's check, unless it isn't open.
///
/// # Ownership
/// As for [`read_fd`].
///
/// # Errors
/// [`TokenFdError`]: `m` is 0, 1 or 2, isn't open or isn't a Unix socket whose peer is
/// still there, the process can't be made non-dumpable, the caller writes nothing for
/// [`SOCKET_WAIT`] (counted per read), or what it writes isn't a claim token.
#[cfg(unix)]
pub(crate) fn read_socket(m: i32) -> Result<ClaimToken, TokenFdError> {
    // Before its peer is sent: macOS refuses a socket option (EINVAL) once the peer has
    // closed it.
    let (stream, theirs) = hand_over(m)?;
    // The caller writes into the end it got, which carries its bytes to `stream`
    // whether or not the end is still in flight, so it needn't be kept.
    drop(theirs);
    from_reader(stream, m).map_err(|e| timed_out(e, m))
}

/// A read that ran out of [`SOCKET_WAIT`] as [`TokenFdError::TimedOut`].
#[cfg(unix)]
fn timed_out(e: TokenFdError, m: i32) -> TokenFdError {
    match e {
        TokenFdError::Unreadable {
            kind: io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut,
            ..
        } => TokenFdError::TimedOut(m),
        other => other,
    }
}

/// `claim --token-socket`: the socket a new claim's token is written into, made as for
/// [`read_socket`] once this process is non-dumpable (on Linux), its other end sent over
/// inherited descriptor `m`. It waits for the caller to take that end: the caller writes
/// one newline into it once it has checked the end's peer, at most [`SOCKET_WAIT`] after
/// it was sent. The command makes its claim only after this, so the connection that
/// carries the token's answer is opened by a process already hidden, and a caller that
/// isn't there is found out before anything is claimed.
///
/// The end sent is kept open here until the caller has written: on macOS the kernel's
/// collector of descriptors in flight can empty a socket whose only reference is in a
/// message, while any process passes descriptors, and the token written into it would
/// then never reach the caller.
///
/// `m` is closed on every path past the number's check, unless it isn't open.
///
/// # Ownership
/// As for [`read_fd`].
///
/// # Errors
/// [`TokenFdError`]: `m` is 0, 1 or 2, isn't open or isn't a Unix socket whose peer is
/// still there, the process can't be made non-dumpable, or the caller doesn't write its
/// newline within [`SOCKET_WAIT`], or writes something else.
#[cfg(unix)]
pub(crate) fn open_socket(m: i32) -> Result<TokenSocket, TokenFdError> {
    use std::io::Read as _;

    let (stream, theirs) = hand_over(m)?;
    let mut byte = [0_u8; 1];
    let taken = loop {
        match (&stream).read(&mut byte) {
            Ok(1) if byte[0] == b'\n' => break Ok(()),
            Ok(_) => break Err(TokenFdError::NotTaken(m)),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                break Err(timed_out(
                    TokenFdError::Unreadable {
                        fd: m,
                        kind: e.kind(),
                    },
                    m,
                ));
            }
        }
    };
    drop(theirs);
    taken.map(|()| TokenSocket { stream, m })
}

/// The hand-over both socket modes share: once non-dumpable, a new socket pair, with a
/// read timeout of [`SOCKET_WAIT`] on the end kept, the other end sent over `m`, and `m`
/// closed. It gives back both ends; the caller has its own copy of the one sent.
///
/// `m` is closed on every path past the number's check, unless it isn't open.
#[cfg(unix)]
fn hand_over(
    m: i32,
) -> Result<(std::os::unix::net::UnixStream, std::os::fd::OwnedFd), TokenFdError> {
    check_number(m)?;
    let mut closed = false;
    let ends = hide().and_then(|()| {
        let (kept, theirs) = socket_pair()?;
        // A fresh descriptor that got `m`'s number proves `m` wasn't open: sending over
        // it would send to this process's own socket, and closing it would close a
        // descriptor `kept` or `theirs` owns.
        {
            use std::os::fd::AsRawFd as _;
            if kept.as_raw_fd() == m || theirs.as_raw_fd() == m {
                return Err(TokenFdError::NotOpen(m));
            }
        }
        let stream = std::os::unix::net::UnixStream::from(kept);
        // Before its peer is sent: macOS refuses a socket option (EINVAL) once the peer
        // has closed it.
        stream
            .set_read_timeout(Some(SOCKET_WAIT))
            .map_err(|e| TokenFdError::Unreadable {
                fd: m,
                kind: e.kind(),
            })?;
        send_socket(m, &theirs)?;
        close_inherited(m);
        closed = true;
        Ok((stream, theirs))
    });
    if !closed && !matches!(ends, Err(TokenFdError::NotOpen(fd)) if fd == m) {
        close_inherited(m);
    }
    ends
}

/// The socket `claim --token-socket` writes the new claim's token into
/// ([`open_socket`]): the CLI's end of the pair whose other end the caller received.
#[cfg(unix)]
pub(crate) struct TokenSocket {
    stream: std::os::unix::net::UnixStream,
    /// The descriptor it was sent over, for messages.
    m: i32,
}

/// Not a Unix system: there is never one ([`open_socket`] is refused).
#[cfg(not(unix))]
pub(crate) struct TokenSocket(core::convert::Infallible);

impl fmt::Debug for TokenSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokenSocket(..)")
    }
}

#[cfg(unix)]
impl TokenSocket {
    /// The descriptor the socket was sent over.
    pub(crate) const fn sent_over(&self) -> i32 {
        self.m
    }

    /// Waits until the caller's end is gone ([`tests::wait_for_the_end`]).
    #[cfg(test)]
    pub(crate) fn wait_for_the_callers_end(&self) {
        use std::os::fd::AsRawFd as _;
        tests::wait_for_the_end(self.stream.as_raw_fd());
    }

    /// Writes `token` and a newline, then ends the socket's writing, so the caller sees
    /// the end after the line.
    ///
    /// # Errors
    /// What writing failed with: `BrokenPipe` when the caller closed its end, or never
    /// took it and is gone.
    pub(crate) fn deliver(&self, token: &ClaimToken) -> io::Result<()> {
        use std::io::Write as _;
        let mut line = Vec::with_capacity(token.expose().len() + 1);
        line.extend_from_slice(token.expose().as_bytes());
        line.push(b'\n');
        let written = (&self.stream).write_all(&line);
        line.fill(0);
        written?;
        // The line is in the socket: an end the caller has already closed changes nothing.
        let _ = self.stream.shutdown(std::net::Shutdown::Write);
        Ok(())
    }
}

#[cfg(not(unix))]
impl TokenSocket {
    /// Never called: there is no socket.
    pub(crate) fn sent_over(&self) -> i32 {
        match self.0 {}
    }

    /// Never called: there is no socket.
    ///
    /// # Errors
    /// None.
    pub(crate) fn deliver(&self, _token: &ClaimToken) -> io::Result<()> {
        match self.0 {}
    }
}

/// Every descriptor mode is refused here: see the module.
///
/// # Errors
/// Always [`TokenFdError::Unsupported`].
#[cfg(not(unix))]
pub(crate) fn read_fd(_fd: i32) -> Result<ClaimToken, TokenFdError> {
    Err(TokenFdError::Unsupported)
}

/// As [`read_fd`].
///
/// # Errors
/// Always [`TokenFdError::Unsupported`].
#[cfg(not(unix))]
pub(crate) fn read_socket(_m: i32) -> Result<ClaimToken, TokenFdError> {
    Err(TokenFdError::Unsupported)
}

/// As [`read_fd`].
///
/// # Errors
/// Always [`TokenFdError::Unsupported`].
#[cfg(not(unix))]
pub(crate) fn open_socket(_m: i32) -> Result<TokenSocket, TokenFdError> {
    Err(TokenFdError::Unsupported)
}

/// What opening `/dev/fd/<fd>` failed with, as a refusal.
#[cfg(unix)]
fn open_error(fd: i32, e: &io::Error) -> TokenFdError {
    match e.kind() {
        io::ErrorKind::NotFound if !std::path::Path::new("/dev/fd").exists() => {
            TokenFdError::NoDevFd(fd)
        }
        // macOS says EBADF, Linux ENOENT, for a number nothing is open at.
        io::ErrorKind::NotFound => TokenFdError::NotOpen(fd),
        _ if e.raw_os_error() == Some(nix::libc::EBADF) => TokenFdError::NotOpen(fd),
        kind => TokenFdError::Unreadable { fd, kind },
    }
}

/// A Unix stream socket pair, neither end inherited by a process this one starts.
#[cfg(unix)]
fn socket_pair() -> Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd), TokenFdError> {
    use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};
    // macOS has no `SOCK_CLOEXEC`; both ends are closed there before anything is started.
    #[cfg(target_os = "linux")]
    let flags = SockFlag::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = SockFlag::empty();
    #[cfg(all(test, target_os = "linux"))]
    tests::PAIRED_WHILE_DUMPABLE.store(
        nix::sys::prctl::get_dumpable().unwrap_or(true),
        core::sync::atomic::Ordering::SeqCst,
    );
    socketpair(AddressFamily::Unix, SockType::Stream, None, flags).map_err(TokenFdError::NoSocket)
}

/// Sends `theirs` over `m`: one newline byte, carrying it as `SCM_RIGHTS`.
#[cfg(unix)]
fn send_socket(m: i32, theirs: &std::os::fd::OwnedFd) -> Result<(), TokenFdError> {
    use std::os::fd::AsRawFd as _;

    use nix::errno::Errno;
    use nix::sys::socket::{ControlMessage, MsgFlags, UnixAddr, sendmsg};

    let fds = [theirs.as_raw_fd()];
    let byte = [io::IoSlice::new(b"\n")];
    loop {
        match sendmsg::<UnixAddr>(
            m,
            &byte,
            &[ControlMessage::ScmRights(&fds)],
            MsgFlags::empty(),
            None,
        ) {
            Ok(_) => return Ok(()),
            Err(Errno::EINTR) => {}
            Err(Errno::EBADF) => return Err(TokenFdError::NotOpen(m)),
            Err(errno) => return Err(TokenFdError::NotSent { fd: m, errno }),
        }
    }
}

/// Makes this process non-dumpable on Linux, so no other non-root process can open its
/// `/proc/<pid>/mem`, `fd` or `environ`, copy its descriptors, or attach to it, for the
/// rest of its life (an `exec` would make it dumpable again; the commands that read a
/// token start none that get it). It also leaves no core dump.
#[cfg(target_os = "linux")]
pub(crate) fn hide() -> Result<(), TokenFdError> {
    nix::sys::prctl::set_dumpable(false)
        .map_err(|e| TokenFdError::NotHidden(io::Error::from(e).kind()))
}

/// Nothing to set off Linux: see the module.
#[cfg(all(unix, not(target_os = "linux")))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the same signature as Linux's, which can fail"
)]
pub(crate) fn hide() -> Result<(), TokenFdError> {
    Ok(())
}

/// Closes inherited descriptor `fd`, so a process this one starts doesn't inherit it.
///
/// `nix::unistd::close` takes what can be turned into a raw descriptor; this is one that
/// nothing in this process owns ([the module](self), "Both descriptors are inherited").
#[cfg(unix)]
pub(crate) fn close_inherited(fd: i32) {
    struct Inherited(i32);
    impl std::os::fd::IntoRawFd for Inherited {
        fn into_raw_fd(self) -> std::os::fd::RawFd {
            self.0
        }
    }
    // What a failed close could say (EINTR, EIO) doesn't change what was read.
    let _ = nix::unistd::close(Inherited(fd));
}

/// The token in what `input` gives up to its first newline or its end, read a byte at a
/// time so that nothing past the newline is taken from a pipe another reader shares.
fn from_reader(mut input: impl io::Read, fd: i32) -> Result<ClaimToken, TokenFdError> {
    let mut line = Vec::with_capacity(MAX_LEN + 1);
    let mut byte = [0_u8; 1];
    loop {
        match input.read(&mut byte) {
            Ok(0) => break,
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) if line.len() == MAX_LEN => {
                line.fill(0);
                return Err(TokenFdError::TooLong(fd));
            }
            Ok(_) => line.push(byte[0]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                line.fill(0);
                return Err(TokenFdError::Unreadable { fd, kind: e.kind() });
            }
        }
    }
    let token = if line.is_empty() {
        Err(TokenFdError::Empty(fd))
    } else {
        core::str::from_utf8(&line)
            .ok()
            .and_then(|text| ClaimToken::from_hex(text).ok())
            .ok_or(TokenFdError::Malformed(fd))
    };
    line.fill(0);
    token
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn from(bytes: &[u8]) -> Result<ClaimToken, TokenFdError> {
        from_reader(bytes, 7)
    }

    /// Receives one descriptor over `ours`, as a caller does: `None` if none came, or,
    /// on Linux, if it came while this process (the CLI here) was still dumpable.
    #[cfg(unix)]
    fn receive(ours: &std::os::unix::net::UnixStream) -> Option<std::os::fd::RawFd> {
        use std::os::fd::AsRawFd as _;

        use nix::sys::socket::{ControlMessageOwned, MsgFlags, UnixAddr, recvmsg};

        let mut byte = [0_u8; 1];
        let mut space = nix::cmsg_space!([std::os::fd::RawFd; 1]);
        let mut iov = [io::IoSliceMut::new(&mut byte)];
        // Close-on-exec, as a caller's should be: a child another test starts keeps no
        // copy of it once it runs its program ([`wait_for_the_end`]).
        #[cfg(target_os = "linux")]
        let flags = MsgFlags::MSG_CMSG_CLOEXEC;
        #[cfg(not(target_os = "linux"))]
        let flags = MsgFlags::empty();
        let msg = recvmsg::<UnixAddr>(ours.as_raw_fd(), &mut iov, Some(&mut space), flags).ok()?;
        let Some(ControlMessageOwned::ScmRights(fds)) = msg.cmsgs().unwrap().next() else {
            return None;
        };
        // The CLI is this process: it hid itself before it sent the socket.
        #[cfg(target_os = "linux")]
        if nix::sys::prctl::get_dumpable().unwrap() {
            close_inherited(fds[0]);
            return None;
        }
        #[cfg(target_os = "linux")]
        let fd = fds[0];
        // macOS has no `MSG_CMSG_CLOEXEC`, and setting the flag after needs an `AsFd`,
        // which a received number gives only through `unsafe`: opening `/dev/fd/N` there
        // is `dup(N)`, and std opens close-on-exec. The copy shares the socket's open
        // file, so it reads as well; it is opened for writing only because macOS refuses
        // to open for reading a socket its collector of descriptors in flight reached
        // ([`open_socket`]), as it can one [`read_socket`] sent.
        #[cfg(not(target_os = "linux"))]
        let fd = {
            use std::os::fd::IntoRawFd as _;
            let copy = std::fs::OpenOptions::new()
                .write(true)
                .open(format!("/dev/fd/{}", fds[0]))
                .unwrap();
            close_inherited(fds[0]);
            copy.into_raw_fd()
        };
        Some(fd)
    }

    /// Waits until the peer of socket `fd` is gone: the end of the stream, which comes
    /// once every copy of the peer is closed. A child another test starts holds a copy
    /// of every descriptor of this process until it runs its program, so a test that
    /// needs its peer gone, not only closed here, waits for this (10 seconds at most).
    #[cfg(unix)]
    pub(crate) fn wait_for_the_end(fd: std::os::fd::RawFd) {
        use nix::sys::socket::{MsgFlags, recv};

        let deadline = std::time::Instant::now() + core::time::Duration::from_secs(10);
        let mut byte = [0_u8; 1];
        loop {
            match recv(fd, &mut byte, MsgFlags::MSG_PEEK | MsgFlags::MSG_DONTWAIT) {
                Ok(0) => return,
                Ok(_) => panic!("the peer wrote, and is still there"),
                Err(nix::errno::Errno::EAGAIN | nix::errno::Errno::EINTR) => {
                    assert!(std::time::Instant::now() < deadline, "the peer never went");
                    std::thread::sleep(core::time::Duration::from_millis(1));
                }
                Err(e) => panic!("{e}"),
            }
        }
    }

    /// That `writer`'s pipe has no reader left: writing to it fails with `BrokenPipe`
    /// once every copy of its read end is closed, a child's too ([`wait_for_the_end`]).
    #[cfg(unix)]
    fn assert_broken(writer: &mut io::PipeWriter) {
        use std::io::Write as _;

        let deadline = std::time::Instant::now() + core::time::Duration::from_secs(10);
        loop {
            match writer.write_all(b"m") {
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return,
                Err(e) => panic!("{e}"),
                Ok(()) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the pipe still has a reader"
                    );
                    std::thread::sleep(core::time::Duration::from_millis(10));
                }
            }
        }
    }

    /// The caller's side of `--token-socket`, in this process: the CLI's end of a socket
    /// pair, for [`read_socket`] to own and close, and a thread that receives the CLI's
    /// socket over the other end and writes `text` into it. The thread gives back
    /// whether a socket came.
    #[cfg(unix)]
    pub(crate) fn socket_caller(text: &str) -> (i32, std::thread::JoinHandle<bool>) {
        use std::os::fd::IntoRawFd as _;

        use nix::sys::socket::{MsgFlags, send};

        let (ours, cli) = std::os::unix::net::UnixStream::pair().unwrap();
        let text = text.to_owned();
        let caller = std::thread::spawn(move || {
            let Some(fd) = receive(&ours) else {
                return false;
            };
            let mut rest = text.as_bytes();
            while !rest.is_empty() {
                let n = send(fd, rest, MsgFlags::empty()).unwrap();
                rest = &rest[n..];
            }
            // Received by this thread and owned by nothing else.
            close_inherited(fd);
            true
        });
        (cli.into_raw_fd(), caller)
    }

    /// The caller's side of `claim --token-socket`, in this process: the CLI's end of a
    /// socket pair, for [`open_socket`] to own and close, and a thread that receives the
    /// CLI's socket over the other end, writes `ack` into it (a newline says it took it),
    /// and then reads it to its end, or without `read` closes it. The thread gives back
    /// what it read, `None` if no socket came.
    #[cfg(unix)]
    pub(crate) fn socket_reader(
        ack: &'static [u8],
        read: bool,
    ) -> (i32, std::thread::JoinHandle<Option<Vec<u8>>>) {
        use std::os::fd::IntoRawFd as _;

        use nix::sys::socket::{MsgFlags, recv, send};

        let (ours, cli) = std::os::unix::net::UnixStream::pair().unwrap();
        let reader = std::thread::spawn(move || {
            let fd = receive(&ours)?;
            assert_eq!(send(fd, ack, MsgFlags::empty()).unwrap(), ack.len());
            let mut got = Vec::new();
            let mut buf = [0_u8; 128];
            // Without the end after the line, this fails rather than waits for ever.
            let deadline = std::time::Instant::now() + core::time::Duration::from_secs(10);
            if read {
                loop {
                    match recv(fd, &mut buf, MsgFlags::MSG_DONTWAIT) {
                        Ok(0) => break,
                        Ok(n) => got.extend_from_slice(&buf[..n]),
                        Err(nix::errno::Errno::EAGAIN | nix::errno::Errno::EINTR) => {
                            assert!(
                                std::time::Instant::now() < deadline,
                                "the socket never ended after {} bytes",
                                got.len()
                            );
                            std::thread::sleep(core::time::Duration::from_millis(1));
                        }
                        Err(e) => panic!("{e}"),
                    }
                }
            }
            // Received by this thread and owned by nothing else.
            close_inherited(fd);
            Some(got)
        });
        (cli.into_raw_fd(), reader)
    }

    #[test]
    fn the_token_is_the_first_line_or_the_whole_input() {
        for input in [
            TOKEN.to_owned(),
            format!("{TOKEN}\n"),
            format!("{TOKEN}\nwhat follows is left alone"),
        ] {
            assert_eq!(from(input.as_bytes()).unwrap().expose(), TOKEN, "{input:?}");
        }
    }

    #[test]
    fn a_newline_stops_the_reading_and_the_rest_stays_unread() {
        let input = format!("{TOKEN}\nrest");
        let mut reader = input.as_bytes();
        from_reader(&mut reader, 7).unwrap();
        assert_eq!(reader, b"rest");
    }

    #[test]
    fn nothing_or_an_empty_first_line_is_no_token() {
        for input in [&b""[..], b"\n", b"\nabc"] {
            assert_eq!(from(input), Err(TokenFdError::Empty(7)), "{input:?}");
        }
    }

    #[test]
    fn an_over_long_line_stops_the_reading_at_the_cap() {
        let long = "a".repeat(MAX_LEN + 1);
        assert_eq!(from(long.as_bytes()), Err(TokenFdError::TooLong(7)));
        // An endless input is cut off, not read to its end.
        let endless = io::repeat(b'a');
        assert_eq!(from_reader(endless, 7), Err(TokenFdError::TooLong(7)));
        // Up to the cap it is read, and judged as a token.
        let at_cap = "a".repeat(MAX_LEN);
        assert_eq!(from(at_cap.as_bytes()), Err(TokenFdError::Malformed(7)));
    }

    #[test]
    fn what_isnt_a_claim_token_is_refused_and_never_repeated() {
        for input in [
            format!("{TOKEN}a"),
            format!("{TOKEN}\r\n"),
            format!(" {TOKEN}"),
            TOKEN.to_uppercase(),
            "abc".to_owned(),
        ] {
            let e = from(input.as_bytes()).unwrap_err();
            assert_eq!(e, TokenFdError::Malformed(7), "{input:?}");
            assert!(!e.to_string().contains(TOKEN), "{e}");
        }
        assert_eq!(from(&[0xff; 64]), Err(TokenFdError::Malformed(7)));
    }

    #[test]
    fn standard_descriptors_are_refused_and_left_open() {
        for fd in 0..=2 {
            assert_eq!(read_fd(fd).unwrap_err(), TokenFdError::Standard(fd));
            assert_eq!(read_socket(fd).unwrap_err(), TokenFdError::Standard(fd));
            assert_eq!(open_socket(fd).unwrap_err(), TokenFdError::Standard(fd));
        }
        assert!(
            read_fd(1)
                .unwrap_err()
                .to_string()
                .contains("standard output")
        );
        assert_eq!(read_fd(-1).unwrap_err(), TokenFdError::NotOpen(-1));
        assert_eq!(read_socket(-1).unwrap_err(), TokenFdError::NotOpen(-1));
        assert_eq!(open_socket(-1).unwrap_err(), TokenFdError::NotOpen(-1));
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_gives_the_token_and_is_closed_after() {
        use std::io::Write as _;
        use std::os::fd::IntoRawFd as _;

        let (reader, mut writer) = io::pipe().unwrap();
        writer.write_all(format!("{TOKEN}\n").as_bytes()).unwrap();
        // The read end is handed over as an inherited descriptor would be: owned by
        // nothing in this process, so `read_fd` may close it.
        let fd = reader.into_raw_fd();
        assert_eq!(read_fd(fd).unwrap().expose(), TOKEN);
        // Its read end is closed: the pipe has no reader left.
        assert_broken(&mut writer);
    }

    #[cfg(unix)]
    #[test]
    fn an_empty_pipe_is_no_token_and_is_closed_too() {
        use std::io::Write as _;
        use std::os::fd::IntoRawFd as _;

        let (reader, mut writer) = io::pipe().unwrap();
        let fd = reader.into_raw_fd();
        writer.write_all(b"\n").unwrap();
        assert_eq!(read_fd(fd), Err(TokenFdError::Empty(fd)));
        assert_broken(&mut writer);
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_pair_gives_the_token_over_a_socket_made_for_it() {
        let (m, caller) = socket_caller(&format!("{TOKEN}\n"));
        assert_eq!(read_socket(m).unwrap().expose(), TOKEN);
        assert!(caller.join().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_caller_that_writes_nothing_gives_no_token() {
        let (m, caller) = socket_caller("");
        assert_eq!(read_socket(m), Err(TokenFdError::Empty(m)));
        assert!(caller.join().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_is_no_socket_to_send_over_and_is_closed() {
        use std::io::Read as _;
        use std::os::fd::IntoRawFd as _;

        let modes: [fn(i32) -> Result<(), TokenFdError>; 2] =
            [|m| read_socket(m).map(drop), |m| open_socket(m).map(drop)];
        for hand_over in modes {
            let (mut reader, writer) = io::pipe().unwrap();
            let m = writer.into_raw_fd();
            let e = hand_over(m).unwrap_err();
            assert!(
                matches!(e, TokenFdError::NotSent { fd, errno: nix::errno::Errno::ENOTSOCK } if fd == m),
                "{e:?}"
            );
            // The write end was closed: the reader sees the end.
            let mut rest = Vec::new();
            reader.read_to_end(&mut rest).unwrap();
            assert_eq!(rest, Vec::<u8>::new());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_claims_socket_carries_the_token_and_then_its_end() {
        let (m, reader) = socket_reader(b"\n", true);
        let socket = open_socket(m).unwrap();
        assert_eq!(socket.sent_over(), m);
        socket
            .deliver(&ClaimToken::from_hex(TOKEN).unwrap())
            .unwrap();
        // The reader saw the end after the line, while the socket was still open here.
        assert_eq!(
            reader.join().unwrap().unwrap(),
            format!("{TOKEN}\n").into_bytes()
        );
        drop(socket);
    }

    #[cfg(unix)]
    #[test]
    fn a_claims_socket_whose_caller_closed_it_takes_no_token() {
        let (m, reader) = socket_reader(b"\n", false);
        let socket = open_socket(m).unwrap();
        assert_eq!(reader.join().unwrap(), Some(Vec::new()));
        socket.wait_for_the_callers_end();
        let e = socket
            .deliver(&ClaimToken::from_hex(TOKEN).unwrap())
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe, "{e}");
        assert!(!e.to_string().contains(TOKEN), "{e}");
    }

    /// macOS's collector of descriptors in flight empties a socket whose only reference
    /// is in a message when it runs, which any process passing descriptors sets off: the
    /// token must reach the caller all the same. A thread here passes and drops
    /// descriptors all the while (a Python test of a socket dropped once sent lost about
    /// half of its tokens so).
    #[cfg(unix)]
    #[test]
    fn a_claims_token_reaches_its_caller_while_descriptors_are_passed_around() {
        use std::os::fd::AsRawFd as _;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use nix::sys::socket::{ControlMessage, MsgFlags, UnixAddr, sendmsg};

        let stop = Arc::new(AtomicBool::new(false));
        let churn = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
                    let (c, _d) = std::os::unix::net::UnixStream::pair().unwrap();
                    let fds = [c.as_raw_fd()];
                    let _ = sendmsg::<UnixAddr>(
                        a.as_raw_fd(),
                        &[io::IoSlice::new(b"\n")],
                        &[ControlMessage::ScmRights(&fds)],
                        MsgFlags::empty(),
                        None,
                    );
                }
            })
        };
        let token = ClaimToken::from_hex(TOKEN).unwrap();
        let mut lost = 0;
        for _ in 0..300 {
            let (m, reader) = socket_reader(b"\n", true);
            let socket = open_socket(m).unwrap();
            socket.deliver(&token).unwrap();
            drop(socket);
            if reader.join().unwrap() != Some(format!("{TOKEN}\n").into_bytes()) {
                lost += 1;
            }
        }
        stop.store(true, Ordering::Relaxed);
        churn.join().unwrap();
        assert_eq!(lost, 0, "tokens lost of 300");
    }

    #[cfg(unix)]
    #[test]
    fn a_claims_socket_the_caller_doesnt_take_is_refused() {
        let (m, reader) = socket_reader(b"x", false);
        assert_eq!(open_socket(m).unwrap_err(), TokenFdError::NotTaken(m));
        reader.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_claims_socket_is_refused_when_the_callers_end_is_gone() {
        use std::os::fd::{AsRawFd as _, IntoRawFd as _};

        let (ours, cli) = std::os::unix::net::UnixStream::pair().unwrap();
        drop(ours);
        wait_for_the_end(cli.as_raw_fd());
        let m = cli.into_raw_fd();
        let e = open_socket(m).unwrap_err();
        assert!(
            matches!(e, TokenFdError::NotSent { fd, .. } if fd == m),
            "{e:?}"
        );
    }

    /// A socket [`receive`] gives a test reaches no child another test starts: it is
    /// close-on-exec, on macOS too.
    #[cfg(unix)]
    #[test]
    fn a_received_socket_is_close_on_exec() {
        use std::os::fd::AsRawFd as _;

        use nix::sys::socket::{ControlMessage, MsgFlags, UnixAddr, sendmsg};

        // `receive` takes only what a hidden CLI sent.
        hide().unwrap();
        let (ours, cli) = std::os::unix::net::UnixStream::pair().unwrap();
        let (sent, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        sendmsg::<UnixAddr>(
            cli.as_raw_fd(),
            &[io::IoSlice::new(b"\n")],
            &[ControlMessage::ScmRights(&[sent.as_raw_fd()])],
            MsgFlags::empty(),
            None,
        )
        .unwrap();
        let fd = receive(&ours).unwrap();
        let reached = std::process::Command::new("test")
            .args(["-e", &format!("/dev/fd/{fd}")])
            .status()
            .unwrap();
        close_inherited(fd);
        assert!(!reached.success(), "descriptor {fd} reached a child");
    }

    /// Whether this process was dumpable when [`socket_pair`] last made a pair.
    #[cfg(target_os = "linux")]
    pub(crate) static PAIRED_WHILE_DUMPABLE: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(true);

    /// Runs test `name` again, alone, in a new process of this test binary, and says
    /// whether this is that process. Dumpability is the process's: in this one another
    /// test may have cleared it already, which would let a check of it pass whatever the
    /// code under test did.
    #[cfg(target_os = "linux")]
    fn in_a_fresh_process(name: &str) -> bool {
        const FRESH: &str = "MUSTER_TOKEN_FD_TEST_FRESH";
        if std::env::var_os(FRESH).is_some() {
            assert!(
                nix::sys::prctl::get_dumpable().unwrap(),
                "a fresh test process starts dumpable"
            );
            return true;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--test-threads=1", "--nocapture"])
            .env(FRESH, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(text.contains("1 passed"), "{text}");
        false
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reading_a_token_from_a_pipe_makes_the_process_non_dumpable() {
        use std::io::Write as _;
        use std::os::fd::IntoRawFd as _;

        if !in_a_fresh_process(
            "token_fd::tests::reading_a_token_from_a_pipe_makes_the_process_non_dumpable",
        ) {
            return;
        }
        let (reader, mut writer) = io::pipe().unwrap();
        writer.write_all(TOKEN.as_bytes()).unwrap();
        drop(writer);
        read_fd(reader.into_raw_fd()).unwrap();
        assert!(!nix::sys::prctl::get_dumpable().unwrap());
    }

    /// The socket the token travels on is made once the process is non-dumpable, so no
    /// copy of it can be taken: no pair made while dumpable, and none sent before.
    #[cfg(target_os = "linux")]
    #[test]
    fn read_socket_hides_the_process_before_it_makes_its_pair() {
        use core::sync::atomic::Ordering;

        if !in_a_fresh_process(
            "token_fd::tests::read_socket_hides_the_process_before_it_makes_its_pair",
        ) {
            return;
        }
        let (m, caller) = socket_caller(&format!("{TOKEN}\n"));
        assert_eq!(read_socket(m).unwrap().expose(), TOKEN);
        assert!(
            caller.join().unwrap(),
            "the caller got no socket, or got it while the CLI was dumpable"
        );
        assert!(!PAIRED_WHILE_DUMPABLE.load(Ordering::SeqCst));
        assert!(!nix::sys::prctl::get_dumpable().unwrap());
    }

    /// `claim --token-socket`'s socket, like `--token-socket`'s, is made once the process
    /// is non-dumpable, and sent after.
    #[cfg(target_os = "linux")]
    #[test]
    fn open_socket_hides_the_process_before_it_makes_its_pair() {
        use core::sync::atomic::Ordering;

        if !in_a_fresh_process(
            "token_fd::tests::open_socket_hides_the_process_before_it_makes_its_pair",
        ) {
            return;
        }
        let (m, reader) = socket_reader(b"\n", true);
        let socket = open_socket(m).unwrap();
        assert!(!PAIRED_WHILE_DUMPABLE.load(Ordering::SeqCst));
        assert!(!nix::sys::prctl::get_dumpable().unwrap());
        socket
            .deliver(&ClaimToken::from_hex(TOKEN).unwrap())
            .unwrap();
        assert!(
            reader.join().unwrap().is_some(),
            "the caller got no socket, or got it while the CLI was dumpable"
        );
    }
}
