//! What the UI remembers between runs on this machine, apart from its settings: when
//! the human last read each agent, so a strip whose newest note is newer is marked
//! unread. It is state, not configuration, so it lives in the state directory
//! (`$XDG_STATE_HOME/muster/ui-read.toml`, or `~/.local/state/muster/ui-read.toml`),
//! never on the server:
//!
//! ```toml
//! # muster-ui's read positions: when each agent was last read here.
//! [read]
//! "mac:m-o3" = "2026-12-11T07:25:48.504099369Z"
//! ```
//!
//! Opening an agent's task (a click on its strip) reads it up to its newest note. A
//! read position older than [`FORGET_AFTER`] is dropped when the file is written, and
//! at most [`MOST`] are kept, so the file stays small. It is written whole or not at
//! all, as `ui.toml` is ([`crate::config::write_atomic`]). A file that can't be read
//! starts empty: the worst it costs is strips marked unread.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use jiff::{SignedDuration, Timestamp};
use muster_core::AgentId;

/// The file's name in the state directory's `muster`.
pub const FILE: &str = "ui-read.toml";

/// How long a read position is kept after it was last moved.
pub const FORGET_AFTER: SignedDuration = SignedDuration::from_hours(30 * 24);

/// The most read positions kept: the newest.
pub const MOST: usize = 500;

/// Where the read positions are: `$XDG_STATE_HOME/muster`, else `~/.local/state/muster`,
/// or none when neither can be named. A relative `XDG_STATE_HOME` is ignored, as the
/// XDG specification says.
pub fn path(xdg_state_home: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    let dir = xdg_state_home
        .filter(|d| d.is_absolute())
        .or_else(|| home.map(|h| h.join(".local").join("state")))?;
    Some(dir.join("muster").join(FILE))
}

/// The path for this process's environment.
pub fn path_from_process() -> Option<PathBuf> {
    path(
        std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
}

/// When each agent was last read, by its name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reads {
    read: BTreeMap<String, Timestamp>,
}

impl Reads {
    /// The read positions kept at `path`; none when there is no file, or it can't be
    /// read, isn't TOML, or holds a value that isn't a time (that one is skipped).
    pub fn load(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(table) = text.parse::<toml::Table>() else {
            return Self::default();
        };
        let read = table
            .get("read")
            .and_then(toml::Value::as_table)
            .map(|t| {
                t.iter()
                    .filter_map(|(agent, at)| Some((agent.clone(), at.as_str()?.parse().ok()?)))
                    .collect()
            })
            .unwrap_or_default();
        Self { read }
    }

    /// When `agent` was last read here, if it was.
    pub fn get(&self, agent: &AgentId) -> Option<Timestamp> {
        self.read.get(&agent.to_string()).copied()
    }

    /// Reads `agent` up to `at`; true when that moved its position forward.
    pub fn mark(&mut self, agent: &AgentId, at: Timestamp) -> bool {
        match self.read.get_mut(&agent.to_string()) {
            Some(slot) if *slot >= at => false,
            Some(slot) => {
                *slot = at;
                true
            }
            None => {
                self.read.insert(agent.to_string(), at);
                true
            }
        }
    }

    /// Drops the positions older than [`FORGET_AFTER`] before `now`, then all but the
    /// newest [`MOST`].
    pub fn prune(&mut self, now: Timestamp) {
        let since = now.saturating_sub(FORGET_AFTER).unwrap_or(now);
        self.read.retain(|_, at| *at >= since);
        if self.read.len() > MOST {
            let mut ats: Vec<Timestamp> = self.read.values().copied().collect();
            ats.sort_unstable_by(|a, b| b.cmp(a));
            let keep_from = ats[MOST - 1];
            self.read.retain(|_, at| *at >= keep_from);
            // Ties at the edge could keep a few more; the oldest names go first.
            while self.read.len() > MOST {
                let oldest = self
                    .read
                    .iter()
                    .min_by_key(|(_, at)| **at)
                    .map(|(name, _)| name.clone());
                match oldest {
                    Some(name) => self.read.remove(&name),
                    None => break,
                };
            }
        }
    }

    /// How many agents have a position.
    pub fn len(&self) -> usize {
        self.read.len()
    }

    /// Whether no agent has a position.
    pub fn is_empty(&self) -> bool {
        self.read.is_empty()
    }

    /// The file's text.
    fn text(&self) -> String {
        let mut table = toml::Table::new();
        table.insert(
            "read".to_owned(),
            toml::Value::Table(
                self.read
                    .iter()
                    .map(|(agent, at)| (agent.clone(), toml::Value::from(at.to_string())))
                    .collect(),
            ),
        );
        format!("# muster-ui's read positions: when each agent was last read here.\n{table}")
    }

    /// Prunes as of `now`, then writes the positions to `path`, whole or not at all.
    ///
    /// # Errors
    /// When the file or its directory can't be written.
    pub fn save(&mut self, path: &Path, now: Timestamp) -> std::io::Result<()> {
        self.prune(now);
        crate::config::write_atomic(path, self.text().as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(name: &str) -> AgentId {
        name.parse().expect("an agent id")
    }

    fn at(s: &str) -> Timestamp {
        s.parse().expect("a time")
    }

    #[test]
    fn positions_only_move_forward_and_survive_a_write() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("state").join("muster").join(FILE);
        let mut reads = Reads::load(&path);
        assert!(reads.is_empty());
        let a = agent("mac:m-o3");
        assert!(reads.mark(&a, at("2026-12-11T07:00:00Z")));
        assert!(reads.mark(&a, at("2026-12-11T07:25:48.5Z")));
        assert!(!reads.mark(&a, at("2026-12-11T07:25:48.5Z")));
        assert!(!reads.mark(&a, at("2026-12-11T07:10:00Z")));
        reads
            .save(&path, at("2026-12-11T08:00:00Z"))
            .expect("saved");
        let again = Reads::load(&path);
        assert_eq!(again.get(&a), Some(at("2026-12-11T07:25:48.5Z")));
        assert_eq!(again, reads);
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.starts_with("# muster-ui's read positions"), "{text}");
    }

    #[test]
    fn old_and_surplus_positions_are_dropped() {
        let now = at("2026-12-11T00:00:00Z");
        let mut reads = Reads::default();
        reads.mark(&agent("mac:old"), now - SignedDuration::from_hours(31 * 24));
        reads.mark(&agent("mac:new"), now - SignedDuration::from_hours(29 * 24));
        reads.prune(now);
        assert_eq!(reads.get(&agent("mac:old")), None);
        assert!(reads.get(&agent("mac:new")).is_some());
        for i in 0..MOST + 20 {
            let mins = i64::try_from(i).expect("small");
            reads.mark(
                &agent(&format!("mac:a{i}")),
                now - SignedDuration::from_mins(mins),
            );
        }
        reads.prune(now);
        assert_eq!(reads.len(), MOST);
        // The newest stay.
        assert!(reads.get(&agent("mac:a0")).is_some());
        assert_eq!(reads.get(&agent("mac:new")), None);
    }

    #[test]
    fn a_broken_file_reads_as_none_and_a_bad_value_is_skipped() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join(FILE);
        std::fs::write(&path, "read = [").expect("written");
        assert!(Reads::load(&path).is_empty());
        std::fs::write(
            &path,
            "[read]\n\"mac:a\" = \"yesterday\"\n\"mac:b\" = \"2026-12-11T07:00:00Z\"\n",
        )
        .expect("written");
        let reads = Reads::load(&path);
        assert_eq!(reads.len(), 1);
        assert!(reads.get(&agent("mac:b")).is_some());
    }

    #[test]
    fn the_file_sits_in_the_state_directory() {
        let home = Some(PathBuf::from("/home/u"));
        assert_eq!(
            path(Some(PathBuf::from("/x/state")), home.clone()),
            Some(PathBuf::from("/x/state/muster/ui-read.toml"))
        );
        assert_eq!(
            path(Some(PathBuf::from("relative")), home.clone()),
            Some(PathBuf::from("/home/u/.local/state/muster/ui-read.toml"))
        );
        assert_eq!(path(None, None), None);
    }
}
