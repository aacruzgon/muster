//! Projects (docs/data-model.md).

use core::fmt;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::ids::{Machine, ProjectKey, TaskId, TaskNumber};
use crate::remote::RepoRemote;

/// How a repository is recognised as belonging to a project. The mapping is held
/// by the server, so both machines share it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "by")]
#[non_exhaustive]
pub enum RepoMatch {
    /// The repository's `origin` remote URL, the same on every machine. It is parsed
    /// once, when it is read, so two spellings of one remote are the same mapping and
    /// text that isn't a remote can't be one.
    Remote {
        /// The URL.
        url: RepoRemote,
    },
    /// A checkout's absolute path on one machine.
    Path {
        /// The machine the path is on.
        machine: Machine,
        /// The path.
        path: String,
    },
}

/// A project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    /// The key and task-id prefix.
    pub key: ProjectKey,
    /// A readable name.
    pub name: ProjectName,
    /// The repositories that map to it.
    pub repos: Vec<RepoMatch>,
    /// The number the next task will get (`next_number` in the schema too).
    pub next_number: TaskNumber,
    /// The root epic of its roadmap, if it has one (docs/living-roadmap.md): one of its own,
    /// with no parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roadmap: Option<TaskId>,
    /// When it was created.
    pub created_at: Timestamp,
}

/// A project's readable name, as `muster project add KEY --name N` gives it: 1 to
/// [`ProjectName::MAX_CHARS`] characters, not only whitespace, with no control
/// characters.
///
/// The docs asked only for a non-empty name, so the rest is this type's choice: 100
/// characters is ample for a name shown beside a key in `muster project list`, and a
/// control character such as a newline would break that one-line listing. The
/// schema's `ASSERT` (docs/data-model.md) holds the same length, as `task.title`'s
/// holds [`crate::Title`]'s.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ProjectName(String);

/// A project name that can't be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ProjectNameError {
    /// The name is empty or only whitespace.
    #[error("project name is empty")]
    Empty,
    /// The name is longer than [`ProjectName::MAX_CHARS`] characters.
    #[error("project name is longer than 100 characters")]
    TooLong,
    /// The name holds a control character, such as a newline or a tab.
    #[error("project name holds a control character")]
    ControlCharacter,
}

impl ProjectName {
    /// The longest name allowed, in characters.
    pub const MAX_CHARS: usize = 100;

    /// Validates a name.
    ///
    /// # Errors
    /// When the name is empty, too long or holds a control character.
    pub fn new(s: impl Into<String>) -> Result<Self, ProjectNameError> {
        let s = s.into();
        if s.trim().is_empty() {
            return Err(ProjectNameError::Empty);
        }
        if s.chars().count() > Self::MAX_CHARS {
            return Err(ProjectNameError::TooLong);
        }
        if s.chars().any(char::is_control) {
            return Err(ProjectNameError::ControlCharacter);
        }
        Ok(Self(s))
    }

    /// The name's text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl core::str::FromStr for ProjectName {
    type Err = ProjectNameError;
    fn from_str(s: &str) -> Result<Self, ProjectNameError> {
        Self::new(s)
    }
}

impl TryFrom<String> for ProjectName {
    type Error = ProjectNameError;
    fn try_from(s: String) -> Result<Self, ProjectNameError> {
        Self::new(s)
    }
}

impl From<ProjectName> for String {
    fn from(n: ProjectName) -> Self {
        n.0
    }
}

impl fmt::Display for ProjectName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_one_to_a_hundred_characters_with_no_control_characters() {
        assert_eq!(
            ProjectName::new("UWB positioning").unwrap().as_str(),
            "UWB positioning"
        );
        assert_eq!(
            ProjectName::new("é".repeat(100))
                .unwrap()
                .as_str()
                .chars()
                .count(),
            100
        );
        assert_eq!(ProjectName::new(""), Err(ProjectNameError::Empty));
        assert_eq!(ProjectName::new(" \t "), Err(ProjectNameError::Empty));
        assert_eq!(
            ProjectName::new("é".repeat(101)),
            Err(ProjectNameError::TooLong)
        );
        assert_eq!(
            ProjectName::new("two\nlines"),
            Err(ProjectNameError::ControlCharacter)
        );
        assert_eq!(
            ProjectName::new("a\u{7f}"),
            Err(ProjectNameError::ControlCharacter)
        );
    }

    #[test]
    fn a_name_is_a_json_string_checked_on_the_way_in() {
        let n = ProjectName::new("Muster").unwrap();
        assert_eq!(serde_json::to_string(&n).unwrap(), r#""Muster""#);
        assert_eq!(
            serde_json::from_str::<ProjectName>(r#""Muster""#).unwrap(),
            n
        );
        assert!(serde_json::from_str::<ProjectName>(r#""""#).is_err());
        assert_eq!(n.to_string(), "Muster");
        assert_eq!("Muster".parse::<ProjectName>(), Ok(n));
    }

    /// A fixed-seed xorshift64* generator.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
    }

    #[test]
    fn a_name_is_accepted_if_and_only_if_it_keeps_every_rule() {
        let alphabet = ['a', 'Z', ' ', '\t', '\n', 'é', '中', '\u{7f}', '-'];
        let mut rng = Rng(0x2545_F491_4F6C_DD1D);
        let mut accepted = 0;
        for _ in 0..10_000 {
            let len = usize::try_from(rng.next() % 110).unwrap();
            let s: String = (0..len)
                .map(|_| alphabet[usize::try_from(rng.next() % 9).unwrap()])
                .collect();
            let want = if s.trim().is_empty() {
                Err(ProjectNameError::Empty)
            } else if s.chars().count() > ProjectName::MAX_CHARS {
                Err(ProjectNameError::TooLong)
            } else if s.chars().any(char::is_control) {
                Err(ProjectNameError::ControlCharacter)
            } else {
                accepted += 1;
                Ok(s.clone())
            };
            let got = ProjectName::new(s.clone()).map(String::from);
            assert_eq!(got, want, "{s:?}");
            // What is accepted comes back unchanged, through JSON too.
            if let Ok(n) = ProjectName::new(s.clone()) {
                let json = serde_json::to_string(&n).unwrap();
                assert_eq!(serde_json::from_str::<ProjectName>(&json).unwrap(), n);
            }
        }
        assert!(accepted > 100, "{accepted} accepted");
    }
}
