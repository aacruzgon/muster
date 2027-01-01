//! A Beads `issues.jsonl` as one new project (docs/cli-and-api.md, "Beads files").

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use muster_api::{BeadsDependency, BeadsIssue};
use muster_core::{
    AgentId, Blocked, BlockedOn, Closure, LinkKind, Note, NoteKind, Outcome, TaskId, TaskKind,
    TaskState,
};
use serde::Deserialize;

use super::draft::{Converted, Draft, Drafted, Fitted, fit, named, one_line};
use super::{MAX_TASKS, bad_input, parse, refused};
use crate::error::ApiResult;

/// The most labels, dependencies, comments and lines of acceptance criteria in one file, all
/// together. Each takes many times its size in memory, and the limits on what an import writes
/// apply only once the whole file is read.
const MAX_ENTRIES: usize = 200_000;

/// One line of the file, as far as it matters here.
#[derive(Debug)]
pub(super) enum Line {
    Issue(Box<BeadsIssue>),
    /// A record that isn't work, by the name its count is reported under.
    Skipped(&'static str),
}

/// Which record a line is. An export from before the field holds only issues.
#[derive(Deserialize)]
struct Tag {
    #[serde(rename = "_type")]
    record: Option<String>,
}

/// Every line of the file, with its number. Blank ones are passed over.
///
/// # Errors
/// At the first line that isn't a Beads record, or that takes the file over a limit.
pub(super) fn read(bytes: &[u8]) -> ApiResult<Vec<(usize, Line)>> {
    let bytes = bytes.strip_prefix("\u{feff}".as_bytes()).unwrap_or(bytes);
    let mut lines = Vec::new();
    let mut issues = 0;
    let mut entries = 0;
    for (i, raw) in bytes.split(|b| *b == b'\n').enumerate() {
        if raw.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let line = one(raw).map_err(|why| refused(i + 1, why))?;
        // Counted here, before the rest of the file is in memory: a parsed issue is many times
        // the size of a short line.
        if let Line::Issue(issue) = &line {
            issues += 1;
            entries += issue.labels.len()
                + issue.dependencies.len()
                + issue.comments.len()
                + issue
                    .acceptance_criteria
                    .as_deref()
                    .map_or(0, |text| text.lines().count());
        }
        if issues > MAX_TASKS {
            let why = format!("an import takes at most {MAX_TASKS} tasks");
            return Err(refused(i + 1, why));
        }
        if entries > MAX_ENTRIES {
            let why = format!(
                "a Beads file holds at most {MAX_ENTRIES} labels, dependencies, comments and \
                 lines of acceptance criteria"
            );
            return Err(refused(i + 1, why));
        }
        lines.push((i + 1, line));
    }
    Ok(lines)
}

fn one(raw: &[u8]) -> Result<Line, String> {
    match parse::<Tag>(raw)?.record.as_deref() {
        None | Some("issue") => {}
        Some("memory") => return Ok(Line::Skipped("memories")),
        Some(other) => return Err(format!("unknown Beads record {:?}", named(other))),
    }
    let issue: BeadsIssue = parse(raw)?;
    let skipped = if issue.status.as_deref() == Some("tombstone") {
        "deleted issues"
    } else if issue.ephemeral {
        "ephemeral issues"
    } else if issue.is_template {
        "templates"
    } else if matches!(
        issue.issue_type.as_deref(),
        Some("agent" | "role" | "message")
    ) {
        "agent, role and message records"
    } else {
        return Ok(Line::Issue(Box::new(issue)));
    };
    Ok(Line::Skipped(skipped))
}

/// The project the file makes. `importer` writes the notes that carry the comments.
///
/// # Errors
/// A repeated id, a title that is empty, or a file over an import's limits.
pub(super) fn convert(
    lines: Vec<(usize, Line)>,
    importer: &AgentId,
    mut draft: Draft,
) -> ApiResult<Converted> {
    let mut issues = Vec::new();
    for (line, record) in lines {
        match record {
            Line::Issue(issue) => issues.push((line, *issue)),
            Line::Skipped(sort) => draft.skip(sort),
        }
    }
    if issues.is_empty() {
        return Err(bad_input("the file has no issues to import"));
    }
    let mut known = BTreeSet::new();
    for (line, issue) in &issues {
        if !known.insert(issue.id.as_str()) {
            return Err(refused(
                *line,
                format!("duplicate issue {}", named(&issue.id)),
            ));
        }
    }
    // Beads' ids are random, so the numbers follow the order the issues were made in, and
    // `ready` still offers the oldest first. The sort keeps the file's order for a tie.
    let mut order: Vec<&(usize, BeadsIssue)> = issues.iter().collect();
    order.sort_by_key(|(_, issue)| issue.created_at);

    let mut ids: HashMap<&str, TaskId> = HashMap::new();
    for (line, issue) in &order {
        let drafted = task(issue, &known, &draft).map_err(|why| refused(*line, why))?;
        let id = draft.task(*line, drafted)?;
        for comment in &issue.comments {
            let note = Note {
                task: id.clone(),
                author: importer.clone(),
                kind: NoteKind::Progress,
                body: format!("Beads comment by {}:\n\n{}", comment.author, comment.text),
                created_at: comment.created_at,
                source: None,
            };
            draft.note(*line, note)?;
        }
        ids.insert(&issue.id, id);
    }
    for (line, issue) in &issues {
        link(*line, issue, &ids, &mut draft)?;
    }
    draft.finish(None)
}

/// How a dependency type reads in Muster, from the issue it is on.
enum Edge {
    /// The other issue has to close first.
    BlockedBy,
    /// The other issue is the parent.
    ChildOf,
    Duplicates,
    Related,
}

fn edge(dependency: &BeadsDependency) -> Edge {
    match dependency.kind.as_str() {
        // The last two wait on more than a close (a failure, a gate's children). A plain
        // `blocks` may make the task ready late, and never early.
        "blocks" | "conditional-blocks" | "waits-for" => Edge::BlockedBy,
        "parent-child" => Edge::ChildOf,
        "duplicates" => Edge::Duplicates,
        _ => Edge::Related,
    }
}

fn link(
    line: usize,
    issue: &BeadsIssue,
    ids: &HashMap<&str, TaskId>,
    draft: &mut Draft,
) -> ApiResult<()> {
    let Some(this) = ids.get(issue.id.as_str()) else {
        return Ok(());
    };
    let mut parent: Option<&TaskId> = None;
    let name = named(&issue.id);
    for dependency in &issue.dependencies {
        let (kind, other) = (&dependency.kind, &dependency.depends_on_id);
        let Some(that) = ids.get(other.as_str()) else {
            let what = format!(
                "{name}'s {} dependency on {}, which isn't among the imported issues",
                named(kind),
                named(other)
            );
            draft.leave_out(line, &what);
            continue;
        };
        match edge(dependency) {
            Edge::BlockedBy => draft.link(line, LinkKind::Blocks, that, this)?,
            Edge::Duplicates => draft.link(line, LinkKind::Duplicates, this, that)?,
            Edge::Related => draft.link(line, LinkKind::RelatesTo, this, that)?,
            // Beads allows several parents, and a task has one.
            Edge::ChildOf if parent.is_some_and(|first| first != that) => {
                let what = format!(
                    "{} as another parent of {name}: the tasks are linked as related",
                    named(other)
                );
                draft.leave_out(line, &what);
                draft.link(line, LinkKind::RelatesTo, this, that)?;
            }
            Edge::ChildOf => {
                parent = Some(that);
                draft.link(line, LinkKind::ParentOf, that, this)?;
            }
        }
    }
    Ok(())
}

fn task(issue: &BeadsIssue, known: &BTreeSet<&str>, draft: &Draft) -> Result<Drafted, String> {
    let (title, whole) = match fit(&issue.title)? {
        Fitted::Whole(title) => (title, None),
        Fitted::Cut(title) => (title, Some(one_line(&issue.title))),
    };
    let mut labels: BTreeSet<String> = issue
        .labels
        .iter()
        .map(|label| label.trim())
        .filter(|label| !label.is_empty())
        .map(str::to_owned)
        .collect();
    let kind = match given(issue.issue_type.as_deref()) {
        None | Some("task") => TaskKind::Task,
        Some("bug") => TaskKind::Bug,
        Some("epic") => TaskKind::Epic,
        Some("chore") => TaskKind::Chore,
        // Muster has no such kind, so the label says it.
        Some(other) => {
            labels.insert(other.to_owned());
            TaskKind::Task
        }
    };
    Ok(Drafted {
        title,
        body: body(issue, whole),
        kind,
        priority: issue.priority,
        state: state(issue, known, draft),
        labels,
        acceptance: issue
            .acceptance_criteria
            .as_deref()
            .map(criteria)
            .unwrap_or_default(),
        defer_until: issue.defer_until,
        created_by: creator(issue),
    })
}

/// The agent that created the issue, if Beads names one. It takes any name, and one that is no
/// agent id goes in the body.
fn creator(issue: &BeadsIssue) -> Option<AgentId> {
    given(issue.created_by.as_deref())?.parse().ok()
}

/// `text`, unless it is absent or blank, which Beads doesn't tell apart.
fn given(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|text| !text.is_empty())
}

/// Where the task stands. No claim comes across, so work in progress is open again, and a
/// status that keeps an issue out of Beads' ready work keeps the task out of Muster's.
fn state(issue: &BeadsIssue, known: &BTreeSet<&str>, draft: &Draft) -> TaskState {
    let blocked = |on, reason: String| {
        TaskState::Blocked(Blocked {
            reason,
            on,
            since: issue.updated_at.unwrap_or(draft.now()),
        })
    };
    let status = given(issue.status.as_deref()).unwrap_or("open");
    match status {
        "closed" => TaskState::Closed(Closure {
            outcome: outcome(issue, known),
            report: given(issue.close_reason.as_deref()).map(str::to_owned),
        }),
        // A gate is a wait for something outside, never work to hand out.
        _ if issue.issue_type.as_deref() == Some("gate") => {
            blocked(BlockedOn::External, "an open gate in Beads".to_owned())
        }
        "open" | "in_progress" | "hooked" => TaskState::Open,
        "blocked" => blocked(BlockedOn::External, "blocked in Beads".to_owned()),
        "deferred" if issue.defer_until.is_some() => TaskState::Open,
        "deferred" => blocked(
            BlockedOn::Person,
            "deferred in Beads, with no date".to_owned(),
        ),
        // Pinned, or a status its users added: only a person knows whether it is ready.
        other => blocked(BlockedOn::Person, format!("status {other} in Beads")),
    }
}

fn outcome(issue: &BeadsIssue, known: &BTreeSet<&str>) -> Outcome {
    let mut replaced = false;
    for dependency in &issue.dependencies {
        match dependency.kind.as_str() {
            "duplicates" if known.contains(dependency.depends_on_id.as_str()) => {
                return Outcome::Duplicate;
            }
            // A duplicate has to point at its original, so without that it is only replaced.
            "duplicates" | "supersedes" => replaced = true,
            _ => {}
        }
    }
    if replaced {
        Outcome::Superseded
    } else {
        Outcome::Done
    }
}

/// The issue's text, and a last line with what has no field of its own in Muster.
fn body(issue: &BeadsIssue, title: Option<String>) -> String {
    let mut parts: Vec<String> = title.into_iter().collect();
    parts.extend(given(issue.description.as_deref()).map(str::to_owned));
    for (heading, text) in [("Design", &issue.design), ("Notes", &issue.notes)] {
        if let Some(text) = given(text.as_deref()) {
            parts.push(format!("## {heading}\n\n{text}"));
        }
    }
    let no_agent = creator(issue).is_none();
    let mut origin = format!("Beads issue {}", issue.id);
    let facts = [
        ("created", issue.created_at.map(|at| at.to_string())),
        ("created by", issue.created_by.clone().filter(|_| no_agent)),
        ("closed", issue.closed_at.map(|at| at.to_string())),
        ("assignee", issue.assignee.clone()),
        ("external ref", issue.external_ref.clone()),
        ("due", issue.due_at.map(|at| at.to_string())),
    ];
    for (name, value) in facts {
        if let Some(value) = given(value.as_deref()) {
            // Writing to a string can't fail.
            let _ = write!(origin, "; {name} {value}");
        }
    }
    parts.push(origin);
    parts.join("\n\n")
}

/// Acceptance criteria as Beads holds them, in one text: a list is one criterion an item,
/// and any other text is one criterion.
fn criteria(text: &str) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        if let Some(item) = list_item(line) {
            items.push(item.trim().to_owned());
        } else if let Some(last) = items.last_mut()
            && line.starts_with(char::is_whitespace)
        {
            last.push(' ');
            last.push_str(line.trim());
        } else {
            return given(Some(text)).map(str::to_owned).into_iter().collect();
        }
    }
    items.retain(|item| !item.is_empty());
    items
}

/// The text of a list item, without its marker and checkbox.
fn list_item(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    let rest = if digits > 0 {
        line[digits..].strip_prefix(['.', ')'])?
    } else {
        line.strip_prefix(['-', '*', '+'])?
    };
    let item = rest.strip_prefix([' ', '\t'])?.trim_start();
    let unmarked = ["[ ] ", "[x] ", "[X] "]
        .iter()
        .find_map(|mark| item.strip_prefix(mark));
    Some(unmarked.unwrap_or(item))
}
