//! The claim token read from an inherited file descriptor: `--token-fd N` and
//! `MUSTER_TOKEN_FD=N` (docs/cli-and-api.md, "Commands").
//!
//! A token in the command line or in the environment can be read by any other process
//! of the same user while the CLI runs (`/proc/<pid>/cmdline` and `/proc/<pid>/environ`
//! on Linux, `ps -E` on macOS). A caller that keeps the token to itself writes it into a
//! pipe instead and passes the read end as descriptor `N`: the token is then in neither.
//!
//! The CLI reads descriptor `N` up to the first newline or the end of the file, at most
//! [`MAX_LEN`] bytes, and closes it. Standard input, output and error (0, 1 and 2) are
//! refused, so the token never takes the place of a report on standard input. A
//! descriptor that isn't open, can't be read, gives nothing, gives too much or gives
//! something that isn't a claim token is refused: there is no fallback to
//! `MUSTER_TOKEN`.
//!
//! Two more ways in stay open to a process of the same user: the CLI's memory once the
//! token is in it (`/proc/<pid>/mem`, `gdb -p` where Yama's `ptrace_scope` is 0), and the
//! pipe itself, which `/proc/<pid>/fd/N` opens a second time for whoever reads it first.
//! On Linux the CLI therefore makes itself non-dumpable (`PR_SET_DUMPABLE` 0) before it
//! opens `N`: the kernel then lets no other process of the user, only root, open its
//! `mem`, `fd` or `environ`, or attach to it. The process was dumpable from its `exec`
//! until then, so a caller writes the token only once the CLI says it is ready: with
//! `--ready-fd M`, the CLI writes one newline to descriptor `M` and closes it after the
//! bit is set and before it reads. A caller without `--ready-fd` that writes the token
//! first leaves it in the pipe, open to `/proc/<pid>/fd/N`, for that short window.
//!
//! macOS has no `/proc`, and lets a process of the same user read another's memory only
//! with the debugging rights a signed debugger or root has, so nothing is set there:
//! `ptrace(PT_DENY_ATTACH)` would also stop the user's own debugger and crash reporter,
//! and nix offers no safe call for it. `--ready-fd` works there as on Linux.
//!
//! On a system that isn't Unix there are no inherited descriptors to name, and every
//! `--token-fd` is refused.

use core::fmt;
use std::io;

use muster_core::ClaimToken;

/// The most bytes read before a newline: a token is 64, so anything this long is no
/// token, and reading stops.
pub const MAX_LEN: usize = 256;

/// Why a descriptor gave no claim token. None of them repeats what was read: it may be a
/// real token with a typo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TokenFdError {
    /// 0, 1 or 2: the command's own standard input, output or error.
    #[error(
        "descriptor {0} is standard {name}: pass the token on descriptor 3 or above",
        name = standard_name(*.0)
    )]
    Standard(i32),
    /// Nothing is open at that number.
    #[error("descriptor {0} isn't open")]
    NotOpen(i32),
    /// It is open but can't be read: a socket, or a descriptor open only for writing.
    #[error("descriptor {fd} can't be read: {kind}")]
    Unreadable {
        /// The descriptor.
        fd: i32,
        /// What opening or reading it failed with.
        kind: io::ErrorKind,
    },
    /// It ended, or its first line did, before any byte.
    #[error("descriptor {0} gave no token")]
    Empty(i32),
    /// More than [`MAX_LEN`] bytes without a newline.
    #[error("descriptor {0} gave more than {MAX_LEN} bytes before a newline")]
    TooLong(i32),
    /// What it gave isn't 64 lowercase hex digits.
    #[error("what descriptor {0} gave isn't a claim token (64 lowercase hex digits)")]
    Malformed(i32),
    /// The readiness descriptor is the token's own.
    #[error("--ready-fd {0} is the descriptor the token is read from: give another")]
    ReadySame(i32),
    /// The readiness descriptor is a standard one, isn't open, or can't be written.
    #[error("--ready-fd {fd} can't be written: {kind}")]
    ReadyUnwritable {
        /// The descriptor.
        fd: i32,
        /// What opening or writing it failed with.
        kind: io::ErrorKind,
    },
    /// The process couldn't make itself non-dumpable, so the token isn't read.
    #[error("this process can't hide its memory from other processes ({0}), so it reads no token")]
    NotHidden(io::ErrorKind),
    /// Not a Unix system.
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

/// Reads the claim token from inherited descriptor `fd` and closes it, having first made
/// this process non-dumpable on Linux and, with `ready`, written one newline to that
/// descriptor and closed it ([the module](self)).
///
/// # Errors
/// [`TokenFdError`]: either descriptor is 0, 1 or 2 (it is left alone), `fd` isn't open
/// or can't be read, `ready` is `fd` or can't be written, the process can't be made
/// non-dumpable, or what `fd` gave isn't a claim token. An open `fd` is closed whatever
/// it gave.
#[cfg(unix)]
pub fn read(fd: i32, ready: Option<i32>) -> Result<ClaimToken, TokenFdError> {
    if (0..=2).contains(&fd) {
        return Err(TokenFdError::Standard(fd));
    }
    if fd < 0 {
        return Err(TokenFdError::NotOpen(fd));
    }
    if let Some(m) = ready {
        if m == fd {
            return Err(TokenFdError::ReadySame(fd));
        }
        if !(3..).contains(&m) {
            return Err(TokenFdError::ReadyUnwritable {
                fd: m,
                kind: io::ErrorKind::InvalidInput,
            });
        }
    }
    hide()?;
    // Opening `/dev/fd/N` is `dup(N)` on macOS and the BSDs, and on Linux opens the same
    // pipe or file again: either way it reads what `N` holds, and fails if `N` isn't
    // open, without `unsafe`, which the workspace forbids. A non-dumpable process may
    // still open its own.
    let file = std::fs::File::open(format!("/dev/fd/{fd}")).map_err(|e| match e.kind() {
        // macOS says EBADF, Linux ENOENT, for a number nothing is open at.
        io::ErrorKind::NotFound => TokenFdError::NotOpen(fd),
        _ if e.raw_os_error() == Some(nix::libc::EBADF) => TokenFdError::NotOpen(fd),
        kind => TokenFdError::Unreadable { fd, kind },
    })?;
    if let Some(m) = ready
        && let Err(kind) = signal_ready(m)
    {
        close(fd);
        return Err(TokenFdError::ReadyUnwritable { fd: m, kind });
    }
    let token = from_reader(file, fd);
    close(fd);
    token
}

/// Every `--token-fd` is refused here: see the module.
///
/// # Errors
/// Always [`TokenFdError::Unsupported`].
#[cfg(not(unix))]
pub fn read(_fd: i32, _ready: Option<i32>) -> Result<ClaimToken, TokenFdError> {
    Err(TokenFdError::Unsupported)
}

/// Makes this process non-dumpable on Linux, so no other non-root process can open its
/// `/proc/<pid>/mem`, `fd` or `environ`, or attach to it, for the rest of its life (an
/// `exec` would make it dumpable again; the commands that read a token start none that
/// get it). It also leaves no core dump.
#[cfg(target_os = "linux")]
fn hide() -> Result<(), TokenFdError> {
    nix::sys::prctl::set_dumpable(false)
        .map_err(|e| TokenFdError::NotHidden(io::Error::from(e).kind()))
}

/// Nothing to set off Linux: see the module.
#[cfg(all(unix, not(target_os = "linux")))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the same signature as Linux's, which can fail"
)]
fn hide() -> Result<(), TokenFdError> {
    Ok(())
}

/// Tells the caller the token may be written: one newline on descriptor `m`, which is
/// then closed, so a caller waiting for the end of the file sees it too.
#[cfg(unix)]
fn signal_ready(m: i32) -> Result<(), io::ErrorKind> {
    use std::io::Write as _;
    let written = std::fs::OpenOptions::new()
        .write(true)
        .open(format!("/dev/fd/{m}"))
        .and_then(|mut file| file.write_all(b"\n"))
        .map_err(|e| {
            if e.raw_os_error() == Some(nix::libc::EBADF) {
                io::ErrorKind::NotFound
            } else {
                e.kind()
            }
        });
    // Not open: nothing to close.
    if written != Err(io::ErrorKind::NotFound) {
        close(m);
    }
    written
}

/// Closes inherited descriptor `fd`, so a process this one starts doesn't inherit it.
///
/// `nix::unistd::close` takes what can be turned into a raw descriptor; this is one that
/// nothing in this process owns. The CLI reads the token while it parses its command
/// line, before it opens anything itself, so `fd`, which was open when `read` opened its
/// copy, is the one the caller passed down and no file of this process's.
#[cfg(unix)]
fn close(fd: i32) {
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
mod tests {
    use super::*;

    const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn from(bytes: &[u8]) -> Result<ClaimToken, TokenFdError> {
        from_reader(bytes, 7)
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
            assert_eq!(read(fd, None).unwrap_err(), TokenFdError::Standard(fd));
        }
        assert!(
            read(1, None)
                .unwrap_err()
                .to_string()
                .contains("standard output")
        );
        assert_eq!(read(-1, None).unwrap_err(), TokenFdError::NotOpen(-1));
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_gives_the_token_and_is_closed_after() {
        use std::io::Write as _;
        use std::os::fd::IntoRawFd as _;

        let (reader, mut writer) = io::pipe().unwrap();
        writer.write_all(format!("{TOKEN}\n").as_bytes()).unwrap();
        // The read end is handed over as an inherited descriptor would be: owned by
        // nothing in this process, so `read` may close it.
        let fd = reader.into_raw_fd();
        assert_eq!(read(fd, None).unwrap().expose(), TOKEN);
        // Its read end is closed: the pipe has no reader left.
        let e = writer.write_all(b"more").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe);
    }

    #[cfg(unix)]
    #[test]
    fn an_empty_pipe_is_no_token_and_is_closed_too() {
        use std::os::fd::IntoRawFd as _;

        let (reader, writer) = io::pipe().unwrap();
        drop(writer);
        let fd = reader.into_raw_fd();
        assert_eq!(read(fd, None), Err(TokenFdError::Empty(fd)));
    }

    #[cfg(unix)]
    #[test]
    fn ready_fd_gets_one_newline_before_the_token_is_read_and_is_closed() {
        use std::io::{Read as _, Write as _};
        use std::os::fd::IntoRawFd as _;

        let (token_reader, mut token_writer) = io::pipe().unwrap();
        let (mut ready_reader, ready_writer) = io::pipe().unwrap();
        token_writer.write_all(TOKEN.as_bytes()).unwrap();
        drop(token_writer);
        let (fd, m) = (token_reader.into_raw_fd(), ready_writer.into_raw_fd());
        assert_eq!(read(fd, Some(m)).unwrap().expose(), TOKEN);
        // One newline, then the end: the write end was closed.
        let mut said = Vec::new();
        ready_reader.read_to_end(&mut said).unwrap();
        assert_eq!(said, b"\n");
    }

    #[test]
    fn ready_fd_must_be_another_descriptor_and_no_standard_one() {
        assert_eq!(read(5, Some(5)), Err(TokenFdError::ReadySame(5)));
        for m in [0, 1, 2, -1] {
            assert!(
                matches!(read(5, Some(m)), Err(TokenFdError::ReadyUnwritable { fd, .. }) if fd == m),
                "{m}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reading_a_token_makes_the_process_non_dumpable() {
        use std::io::Write as _;
        use std::os::fd::IntoRawFd as _;

        let (reader, mut writer) = io::pipe().unwrap();
        writer.write_all(TOKEN.as_bytes()).unwrap();
        drop(writer);
        read(reader.into_raw_fd(), None).unwrap();
        assert!(!nix::sys::prctl::get_dumpable().unwrap());
    }
}
