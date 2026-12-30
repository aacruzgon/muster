//! Identifiers. Each is parsed once, at the boundary, and is valid from then on
//! (docs/development/rust-style.md, rule 5).

use core::fmt;
use core::num::NonZeroU32;
use core::str::FromStr;

use serde::{Deserialize, Serialize};

/// Why a string isn't a valid identifier.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum IdError {
    /// The string is empty.
    #[error("identifier is empty")]
    Empty,
    /// The string is longer than the identifier allows.
    #[error("identifier is longer than {max} characters")]
    TooLong {
        /// The longest length allowed.
        max: usize,
    },
    /// The string isn't the identifier's fixed length.
    #[error("identifier must be exactly {expected} characters")]
    WrongLength {
        /// The length required.
        expected: usize,
    },
    /// The string has a character the identifier doesn't allow.
    #[error("identifier contains {found:?}, which isn't allowed")]
    BadCharacter {
        /// The first character that isn't allowed.
        found: char,
    },
    /// The string must start with a letter and doesn't.
    #[error("identifier must start with a letter")]
    MustStartWithLetter,
    /// A two-part identifier is missing its separator.
    #[error("identifier is missing its {separator:?} separator")]
    MissingSeparator {
        /// The separator expected between the parts.
        separator: char,
    },
    /// A task number isn't a positive integer written without a sign or leading zero.
    #[error("task number isn't a positive integer")]
    BadNumber,
}

fn check_slug(s: &str, max: usize, extra: &[char]) -> Result<(), IdError> {
    let mut chars = s.chars();
    let first = chars.next().ok_or(IdError::Empty)?;
    if s.chars().count() > max {
        return Err(IdError::TooLong { max });
    }
    if !first.is_ascii_lowercase() {
        return Err(IdError::MustStartWithLetter);
    }
    for c in chars {
        if !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || extra.contains(&c)) {
            return Err(IdError::BadCharacter { found: c });
        }
    }
    Ok(())
}

macro_rules! string_id {
    ($(#[$doc:meta])* $name:ident, $check:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            /// Parses and validates `s`.
            ///
            /// # Errors
            /// When `s` breaks one of the identifier's rules.
            pub fn new(s: impl Into<String>) -> Result<Self, IdError> {
                let s = s.into();
                let check: fn(&str) -> Result<(), IdError> = $check;
                check(&s)?;
                Ok(Self(s))
            }

            /// The identifier as text.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = IdError;
            fn try_from(s: String) -> Result<Self, IdError> {
                Self::new(s)
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> Self {
                id.0
            }
        }

        impl FromStr for $name {
            type Err = IdError;
            fn from_str(s: &str) -> Result<Self, IdError> {
                Self::new(s)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

string_id!(
    /// A project's key and task-id prefix, such as `uwb`: 1 to 16 lowercase letters,
    /// digits or `-`, starting with a letter.
    ProjectKey,
    |s| check_slug(s, 16, &[])
);

string_id!(
    /// A machine that runs Muster clients, such as `mac` or `debian`: the names in
    /// `~/.config/rex-agent/hosts.json`. 1 to 32 lowercase letters, digits or `-`,
    /// starting with a letter.
    Machine,
    |s| check_slug(s, 32, &[])
);

string_id!(
    /// A client-chosen key that makes a write safe to retry: 1 to 128 visible ASCII
    /// characters (docs/concurrency.md, "Retries and timeouts").
    IdempotencyKey,
    |s| {
        if s.is_empty() {
            return Err(IdError::Empty);
        }
        if s.len() > 128 {
            return Err(IdError::TooLong { max: 128 });
        }
        match s.chars().find(|c| !c.is_ascii_graphic()) {
            Some(found) => Err(IdError::BadCharacter { found }),
            None => Ok(()),
        }
    }
);

string_id!(
    /// An event's record id, assigned by `musterd`: 1 to 64 lowercase letters and
    /// digits. Notices carry it, so a receiver can drop a notice it has already seen
    /// (ADR 0004: delivery is at least once).
    EventId,
    |s| {
        if s.is_empty() {
            return Err(IdError::Empty);
        }
        if s.len() > 64 {
            return Err(IdError::TooLong { max: 64 });
        }
        match s
            .chars()
            .find(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        {
            Some(found) => Err(IdError::BadCharacter { found }),
            None => Ok(()),
        }
    }
);

/// A task's number within its project, from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TaskNumber(NonZeroU32);

impl TaskNumber {
    /// The first number in a project.
    pub const FIRST: Self = Self(NonZeroU32::MIN);

    /// Wraps a number that is already known to be positive.
    pub const fn new(n: NonZeroU32) -> Self {
        Self(n)
    }

    /// The number.
    pub const fn get(self) -> u32 {
        self.0.get()
    }

    /// The number after this one, or `None` past `u32::MAX`.
    #[must_use]
    pub fn next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }
}

impl fmt::Display for TaskNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A task's id: the array `[project, number]` in the database, written `uwb-17`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TaskId {
    /// The project the task belongs to.
    pub project: ProjectKey,
    /// The task's number within the project.
    pub number: TaskNumber,
}

impl FromStr for TaskId {
    type Err = IdError;
    fn from_str(s: &str) -> Result<Self, IdError> {
        let (project, number) = s
            .rsplit_once('-')
            .ok_or(IdError::MissingSeparator { separator: '-' })?;
        // One spelling (rule 16): `[1-9][0-9]*`, so no sign and no leading zero.
        let canonical = number.starts_with(|c: char| matches!(c, '1'..='9'))
            && number.bytes().all(|b| b.is_ascii_digit());
        if !canonical {
            return Err(IdError::BadNumber);
        }
        let n: NonZeroU32 = number.parse().map_err(|_| IdError::BadNumber)?;
        Ok(Self {
            project: ProjectKey::new(project)?,
            number: TaskNumber::new(n),
        })
    }
}

impl TryFrom<String> for TaskId {
    type Error = IdError;
    fn try_from(s: String) -> Result<Self, IdError> {
        s.parse()
    }
}

impl From<TaskId> for String {
    fn from(id: TaskId) -> Self {
        id.to_string()
    }
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.project, self.number)
    }
}

/// An agent: `machine:name`, such as `mac:w-build-3` or `debian:me-82`. The
/// name follows `rex-agent`'s worker names and Claude Code's session names: 1 to 48
/// letters, digits, `.`, `_` or `-`, starting with a letter or digit.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AgentId {
    machine: Machine,
    name: String,
}

impl AgentId {
    /// Builds an agent id from its parts.
    ///
    /// # Errors
    /// When `name` breaks the naming rule.
    pub fn new(machine: Machine, name: impl Into<String>) -> Result<Self, IdError> {
        let name = name.into();
        let mut chars = name.chars();
        let first = chars.next().ok_or(IdError::Empty)?;
        if name.chars().count() > 48 {
            return Err(IdError::TooLong { max: 48 });
        }
        if !first.is_ascii_alphanumeric() {
            return Err(IdError::BadCharacter { found: first });
        }
        if let Some(found) = chars.find(|c| !(c.is_ascii_alphanumeric() || "._-".contains(*c))) {
            return Err(IdError::BadCharacter { found });
        }
        Ok(Self { machine, name })
    }

    /// The machine the agent runs on.
    pub fn machine(&self) -> &Machine {
        &self.machine
    }

    /// The agent's name on its machine.
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl FromStr for AgentId {
    type Err = IdError;
    fn from_str(s: &str) -> Result<Self, IdError> {
        let (machine, name) = s
            .split_once(':')
            .ok_or(IdError::MissingSeparator { separator: ':' })?;
        Self::new(Machine::new(machine)?, name)
    }
}

impl TryFrom<String> for AgentId {
    type Error = IdError;
    fn try_from(s: String) -> Result<Self, IdError> {
        s.parse()
    }
}

impl From<AgentId> for String {
    fn from(id: AgentId) -> Self {
        id.to_string()
    }
}

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.machine, self.name)
    }
}

/// The secret that proves who holds a claim: 32 random bytes, written as 64 lowercase
/// hex digits. `Debug` never prints it. `musterd` generates tokens; this type only
/// carries them.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ClaimToken(String);

impl ClaimToken {
    /// Parses a token from its hex form.
    ///
    /// # Errors
    /// When `s` isn't 64 lowercase hex digits.
    pub fn from_hex(s: impl Into<String>) -> Result<Self, IdError> {
        let s = s.into();
        if s.len() != 64 {
            return Err(IdError::WrongLength { expected: 64 });
        }
        if let Some(found) = s.chars().find(|c| !matches!(c, '0'..='9' | 'a'..='f')) {
            return Err(IdError::BadCharacter { found });
        }
        Ok(Self(s))
    }

    /// The token's hex form, for sending to its holder.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ClaimToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClaimToken(..)")
    }
}

impl TryFrom<String> for ClaimToken {
    type Error = IdError;
    fn try_from(s: String) -> Result<Self, IdError> {
        Self::from_hex(s)
    }
}

impl From<ClaimToken> for String {
    fn from(t: ClaimToken) -> Self {
        t.0
    }
}

/// Counts a task's claims: every claim increments it, so "nobody claimed the task
/// since" is a comparison of epochs (docs/decisions/0003-claims-are-leases-with-epochs.md).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct ClaimEpoch(u32);

impl ClaimEpoch {
    /// A task that has never been claimed.
    pub const NEVER: Self = Self(0);

    /// The epoch of the next claim, or `None` past `u32::MAX`.
    #[must_use]
    pub fn next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }

    /// The count.
    pub const fn get(self) -> u32 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_ids_round_trip_and_reject_bad_input() {
        let id: TaskId = "uwb-17".parse().unwrap();
        assert_eq!(id.project.as_str(), "uwb");
        assert_eq!(id.number.get(), 17);
        assert_eq!(id.to_string(), "uwb-17");
        // A project key may contain '-': the number is after the last one.
        assert_eq!(
            "green-field-3".parse::<TaskId>().unwrap().project.as_str(),
            "green-field"
        );
        assert_eq!(
            "uwb".parse::<TaskId>(),
            Err(IdError::MissingSeparator { separator: '-' })
        );
        assert_eq!("uwb-0".parse::<TaskId>(), Err(IdError::BadNumber));
        assert_eq!("uwb-x".parse::<TaskId>(), Err(IdError::BadNumber));
        assert_eq!("Uwb-1".parse::<TaskId>(), Err(IdError::MustStartWithLetter));
    }

    #[test]
    fn a_task_number_has_one_spelling() {
        for bad in ["uwb-+17", "uwb-017", "uwb- 17", "uwb-17 ", "uwb-"] {
            assert_eq!(bad.parse::<TaskId>(), Err(IdError::BadNumber), "{bad:?}");
        }
        assert_eq!("uwb-10".parse::<TaskId>().unwrap().number.get(), 10);
    }

    #[test]
    fn a_short_token_is_reported_as_the_wrong_length() {
        for len in [0, 10, 63, 65] {
            assert_eq!(
                ClaimToken::from_hex("a".repeat(len)),
                Err(IdError::WrongLength { expected: 64 }),
                "{len}"
            );
        }
    }

    #[test]
    fn agent_ids_need_a_machine_and_a_valid_name() {
        let a: AgentId = "mac:w-build-3".parse().unwrap();
        assert_eq!(a.machine().as_str(), "mac");
        assert_eq!(a.name(), "w-build-3");
        assert_eq!(a.to_string(), "mac:w-build-3");
        assert!("w-build-3".parse::<AgentId>().is_err());
        assert!("mac:".parse::<AgentId>().is_err());
        assert!("mac:-x".parse::<AgentId>().is_err());
        assert!("mac:a b".parse::<AgentId>().is_err());
    }

    #[test]
    fn claim_tokens_are_64_hex_digits_and_never_debug_printed() {
        let t = ClaimToken::from_hex("a".repeat(64)).unwrap();
        assert_eq!(format!("{t:?}"), "ClaimToken(..)");
        assert_eq!(t.expose(), "a".repeat(64), "its holder is sent the whole");
        assert!(ClaimToken::from_hex("A".repeat(64)).is_err());
        assert!(ClaimToken::from_hex("a".repeat(63)).is_err());
    }

    #[test]
    fn epochs_and_numbers_stop_at_their_limit() {
        assert_eq!(ClaimEpoch::NEVER.get(), 0);
        assert_eq!(ClaimEpoch::NEVER.next().map(ClaimEpoch::get), Some(1));
        assert_eq!(ClaimEpoch(u32::MAX).next(), None);
        assert_eq!(TaskNumber::FIRST.next().map(TaskNumber::get), Some(2));
    }
}
