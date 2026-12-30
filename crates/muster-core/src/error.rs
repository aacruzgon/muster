//! The CLI's exit codes (docs/cli-and-api.md), the one place they are defined
//! (docs/development/rust-style.md, rule 14).

use serde::{Deserialize, Serialize};

/// An exit code of the `muster` CLI, also carried as `code` in the API's problem
/// details.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
#[repr(u8)]
pub enum ExitCode {
    /// Done.
    Ok = 0,
    /// Bad input or a refused rule (cycle, bad status).
    BadInput = 1,
    /// Not found.
    NotFound = 2,
    /// Already claimed by someone else.
    AlreadyClaimed = 3,
    /// Lease lost: expired and taken, or claimed since.
    LeaseLost = 4,
    /// Busy: a conflict outlasted the retries.
    Busy = 5,
    /// Server unreachable or timed out.
    Unreachable = 6,
    /// CLI and server versions don't match.
    VersionMismatch = 7,
    /// Not authorized: a missing or wrong machine token, a Tailscale peer that isn't
    /// allowed, or an agent whose machine isn't the token's.
    Unauthorized = 8,
    /// Internal error: the server found a record that breaks an invariant. A bug in
    /// Muster, not the caller's fault; repeating or changing the command won't help.
    Internal = 9,
}

impl ExitCode {
    /// Every exit code, in order.
    pub const ALL: [Self; 10] = [
        Self::Ok,
        Self::BadInput,
        Self::NotFound,
        Self::AlreadyClaimed,
        Self::LeaseLost,
        Self::Busy,
        Self::Unreachable,
        Self::VersionMismatch,
        Self::Unauthorized,
        Self::Internal,
    ];

    /// The numeric code.
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// The exit code with this number, if there is one.
    pub const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::Ok,
            1 => Self::BadInput,
            2 => Self::NotFound,
            3 => Self::AlreadyClaimed,
            4 => Self::LeaseLost,
            5 => Self::Busy,
            6 => Self::Unreachable,
            7 => Self::VersionMismatch,
            8 => Self::Unauthorized,
            9 => Self::Internal,
            _ => return None,
        })
    }

    /// Whether repeating the same command later may succeed.
    pub const fn is_retryable(self) -> bool {
        matches!(self, Self::Busy | Self::Unreachable)
    }
}

/// A number that isn't one of the CLI's exit codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0} isn't a muster exit code")]
pub struct UnknownExitCode(pub u8);

impl TryFrom<u8> for ExitCode {
    type Error = UnknownExitCode;
    fn try_from(code: u8) -> Result<Self, UnknownExitCode> {
        Self::from_code(code).ok_or(UnknownExitCode(code))
    }
}

impl From<ExitCode> for u8 {
    fn from(c: ExitCode) -> Self {
        c.code()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_round_trip_and_match_the_documented_numbers() {
        for (i, c) in ExitCode::ALL.into_iter().enumerate() {
            assert_eq!(usize::from(c.code()), i);
            assert_eq!(ExitCode::from_code(c.code()), Some(c));
            assert_eq!(usize::from(u8::from(c)), i);
        }
        assert_eq!(ExitCode::try_from(10), Err(UnknownExitCode(10)));
    }

    #[test]
    fn only_busy_and_unreachable_are_retryable_and_an_internal_error_is_not() {
        let retryable: Vec<_> = ExitCode::ALL
            .into_iter()
            .filter(|c| c.is_retryable())
            .collect();
        assert_eq!(retryable, [ExitCode::Busy, ExitCode::Unreachable]);
        assert_eq!(ExitCode::Internal.code(), 9);
    }
}
