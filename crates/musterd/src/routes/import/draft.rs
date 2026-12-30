//! One new project, built from another tool's file: numbered tasks and the links between
//! them, within an import's limits, and what the file holds that doesn't come across.

use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use muster_core::{
    AgentId, ClaimEpoch, Link, LinkKind, Note, Priority, Project, ProjectKey, ProjectName,
    Revision, Task, TaskId, TaskKind, TaskNumber, TaskParts, TaskState, Title,
};
use muster_store::ImportFile;

use super::{Room, bad_input, refused, room_for_task};
use crate::error::{ApiError, ApiResult};

/// The most lines [`ImportFile`]'s report gives of what was left out, before a count of the
/// rest: the answer is stored for a retry and read by a person.
const MAX_LEFT_OUT: usize = 100;

/// The most characters the report gives of one name out of the file, which may be megabytes.
const MAX_NAME: usize = 100;

/// `text` as the report names it.
pub(super) fn named(text: &str) -> String {
    shown(text, MAX_NAME)
}

/// `text` out of a file, to be shown in a terminal: on one line, cut to `most` characters, and
/// with nothing a terminal would act on.
pub(super) fn shown(text: &str, most: usize) -> String {
    let mut chars = text.chars();
    let mut shown: String = chars
        .by_ref()
        .take(most)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if chars.next().is_some() {
        shown.push('…');
    }
    shown
}

/// A converted file, and what it left out.
#[derive(Debug, Default)]
pub(super) struct Converted {
    pub(super) file: ImportFile,
    pub(super) left_out: Vec<String>,
}

/// What a conversion says of one task. The rest is as for a new task.
#[derive(Debug)]
pub(super) struct Drafted {
    pub(super) title: Title,
    pub(super) body: String,
    pub(super) kind: TaskKind,
    pub(super) priority: Priority,
    pub(super) state: TaskState,
    pub(super) labels: BTreeSet<String>,
    pub(super) acceptance: Vec<String>,
    pub(super) defer_until: Option<Timestamp>,
    /// Who the file says created it. Never the importer, who only brings it across.
    pub(super) created_by: Option<AgentId>,
}

/// A title made of `text`, and whether all of it fitted.
#[derive(Debug)]
pub(super) enum Fitted {
    Whole(Title),
    /// Cut at the longest a title may be, so the body has to give the whole text.
    Cut(Title),
}

/// `text` as a title: on one line, and cut with an ellipsis if it is too long.
///
/// # Errors
/// When there is no text.
pub(super) fn fit(text: &str) -> Result<Fitted, String> {
    let line = one_line(text);
    let long = line.chars().count() > Title::MAX_CHARS;
    let title = if long {
        let mut cut: String = line.chars().take(Title::MAX_CHARS - 1).collect();
        cut.truncate(cut.trim_end().len());
        cut.push('…');
        cut
    } else {
        line
    };
    let title = Title::new(title).map_err(|e| e.to_string())?;
    Ok(if long {
        Fitted::Cut(title)
    } else {
        Fitted::Whole(title)
    })
}

/// `text` with every run of whitespace, line breaks included, as one space.
pub(super) fn one_line(text: &str) -> String {
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    line
}

/// The project as it is built. Its tasks are numbered from 1 in the order they are added.
#[derive(Debug)]
pub(super) struct Draft {
    project: ProjectKey,
    now: Timestamp,
    file: ImportFile,
    next: TaskNumber,
    room: Room,
    linked: BTreeSet<(LinkKind, TaskId, TaskId)>,
    skipped: BTreeMap<&'static str, usize>,
    left_out: Vec<String>,
    more: usize,
}

impl Draft {
    /// A draft of `project`, made at `now`.
    pub(super) fn new(project: ProjectKey, now: Timestamp) -> Self {
        Self {
            project,
            now,
            file: ImportFile::default(),
            next: TaskNumber::FIRST,
            room: Room::default(),
            linked: BTreeSet::new(),
            skipped: BTreeMap::new(),
            left_out: Vec::new(),
            more: 0,
        }
    }

    /// `musterd`'s clock at the import.
    pub(super) fn now(&self) -> Timestamp {
        self.now
    }

    /// Adds a task, read at `line`.
    ///
    /// # Errors
    /// When the file is over an import's limits.
    pub(super) fn task(&mut self, line: usize, task: Drafted) -> ApiResult<TaskId> {
        room_for_task(&self.file).map_err(|why| refused(line, why))?;
        self.room.take(line, 1)?;
        let id = TaskId {
            project: self.project.clone(),
            number: self.next,
        };
        self.next = self
            .next
            .next()
            .ok_or_else(|| bad_input("too many tasks"))?;
        let task = Task::new(TaskParts {
            procedure: None,
            serves: None,
            decisions: Vec::new(),
            id: id.clone(),
            title: task.title,
            body: task.body,
            kind: task.kind,
            priority: task.priority,
            state: task.state,
            labels: task.labels,
            acceptance: task.acceptance,
            files: Vec::new(),
            last_claim: None,
            claim_epoch: ClaimEpoch::NEVER,
            defer_until: task.defer_until,
            rev: Revision::FIRST,
            created_at: self.now,
            rank: None,
            created_by: task.created_by,
            updated_at: self.now,
        })
        .map_err(|e| ApiError::internal(format!("a drafted task doesn't add up: {e}")))?;
        self.file.tasks.push((line, task));
        Ok(id)
    }

    /// Adds a note, read at `line`.
    ///
    /// # Errors
    /// When the file is over an import's limits.
    pub(super) fn note(&mut self, line: usize, note: Note) -> ApiResult<()> {
        self.room.take(line, 1)?;
        self.file.notes.push((line, note));
        Ok(())
    }

    /// Links two of the draft's tasks, read at `line`. One it already has is passed over, and
    /// so is a `relates_to` it has the other way round, which says the same.
    ///
    /// # Errors
    /// When the file is over an import's limits, or both ends are one task.
    pub(super) fn link(
        &mut self,
        line: usize,
        kind: LinkKind,
        from: &TaskId,
        to: &TaskId,
    ) -> ApiResult<()> {
        let edge =
            Link::new(kind, from.clone(), to.clone()).map_err(|e| refused(line, e.to_string()))?;
        let there = |a: &TaskId, b: &TaskId| (kind, a.clone(), b.clone());
        if kind == LinkKind::RelatesTo && self.linked.contains(&there(to, from)) {
            return Ok(());
        }
        if self.linked.insert(there(from, to)) {
            self.room.take(line, 2)?;
            self.file.links.push((line, edge));
        }
        Ok(())
    }

    /// Reports one thing that doesn't come across.
    pub(super) fn leave_out(&mut self, line: usize, what: &str) {
        if self.left_out.len() < MAX_LEFT_OUT {
            self.left_out.push(format!("line {line}: {what}"));
        } else {
            self.more += 1;
        }
    }

    /// Counts a record of a sort that never comes across, named in the plural.
    pub(super) fn skip(&mut self, sort: &'static str) {
        *self.skipped.entry(sort).or_default() += 1;
    }

    /// The file to import, with the project called `name`, or its key.
    pub(super) fn finish(mut self, name: Option<ProjectName>) -> ApiResult<Converted> {
        let name = match name {
            Some(name) => name,
            None => ProjectName::new(self.project.as_str())
                .map_err(|e| ApiError::internal(format!("a key that is no name: {e}")))?,
        };
        self.file.projects.push((
            1,
            Project {
                key: self.project,
                name,
                repos: Vec::new(),
                next_number: self.next,
                roadmap: None,
                created_at: self.now,
            },
        ));
        let mut left_out: Vec<String> = self
            .skipped
            .iter()
            .map(|(sort, n)| format!("{n} {sort}"))
            .collect();
        left_out.append(&mut self.left_out);
        if self.more > 0 {
            left_out.push(format!("and {} more", self.more));
        }
        Ok(Converted {
            file: self.file,
            left_out,
        })
    }
}
