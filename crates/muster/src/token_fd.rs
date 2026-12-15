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

/// Reads the claim token from inherited descriptor `fd` and closes it.
///
/// # Errors
/// [`TokenFdError`]: the descriptor is 0, 1 or 2 (it is left alone), isn't open, can't
/// be read, or what it gave isn't a claim token. An open descriptor is closed whatever
/// it gave.
#[cfg(unix)]
pub fn read(fd: i32) -> Result<ClaimToken, TokenFdError> {
    if (0..=2).contains(&fd) {
        return Err(TokenFdError::Standard(fd));
    }
    if fd < 0 {
        return Err(TokenFdError::NotOpen(fd));
    }
    // Opening `/dev/fd/N` is `dup(N)` on macOS and the BSDs, and on Linux opens the same
    // pipe or file again: either way it reads what `N` holds, and fails if `N` isn't
    // open, without `unsafe`, which the workspace forbids.
    let file = std::fs::File::open(format!("/dev/fd/{fd}")).map_err(|e| match e.kind() {
        // macOS says EBADF, Linux ENOENT, for a number nothing is open at.
        io::ErrorKind::NotFound => TokenFdError::NotOpen(fd),
        _ if e.raw_os_error() == Some(nix::libc::EBADF) => TokenFdError::NotOpen(fd),
        kind => TokenFdError::Unreadable { fd, kind },
    })?;
    let token = from_reader(file, fd);
    close(fd);
    token
}

/// Every `--token-fd` is refused here: see the module.
///
/// # Errors
/// Always [`TokenFdError::Unsupported`].
#[cfg(not(unix))]
pub fn read(_fd: i32) -> Result<ClaimToken, TokenFdError> {
    Err(TokenFdError::Unsupported)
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
            assert_eq!(read(fd).unwrap_err(), TokenFdError::Standard(fd));
        }
        assert!(read(1).unwrap_err().to_string().contains("standard output"));
        assert_eq!(read(-1).unwrap_err(), TokenFdError::NotOpen(-1));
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
        assert_eq!(read(fd).unwrap().expose(), TOKEN);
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
        assert_eq!(read(fd), Err(TokenFdError::Empty(fd)));
    }
}
