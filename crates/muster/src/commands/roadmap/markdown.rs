//! `muster roadmap --markdown`: the plan as a block of Markdown, and where it goes in a file
//! (docs/living-roadmap.md, "The file docs/roadmap.md").
//!
//! The block has phases, gates, titles, ids and counts. It names no agent and no machine, and has
//! no note or report, since the file is public where the repository is. A title is still somebody's
//! text: the caller runs the repository's own check over the file, as over any other change.

use core::fmt::Write as _;

use jiff::Timestamp;
use muster_api::{RoadmapNodeView, RoadmapView};
use muster_core::{DisplayStatus, DriftKind, PhaseState};

use super::text::{counts, date, indent, no_current};
use crate::commands::shared::format::one_line;

/// The line before the block.
const BEGIN: &str = "<!-- muster roadmap: begin -->";
/// The line after it.
const END: &str = "<!-- muster roadmap: end -->";

/// A file the block can't go into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(super) enum MarkerError {
    /// One of the two lines isn't there.
    #[error("it has no line `{0}`")]
    Missing(&'static str),
    /// One of them is there more than once.
    #[error("it has the line `{0}` more than once")]
    Twice(&'static str),
    /// The end comes first.
    #[error("its line `{END}` comes before `{BEGIN}`")]
    Order,
}

/// The block for a project that has a roadmap, its two marker lines included.
pub(super) fn block(v: &RoadmapView, read_at: Timestamp) -> String {
    let mut text = String::new();
    // Writing to a `String` can't fail.
    let _ = write(&mut text, v, read_at);
    text
}

fn write(out: &mut String, v: &RoadmapView, read_at: Timestamp) -> core::fmt::Result {
    writeln!(out, "{BEGIN}\n")?;
    let current = match &v.current {
        Some(c) => format!("Phase {} of {} is current: `{}`.", c.number, v.gates, c.id),
        None => format!("Now {}.", no_current(v)),
    };
    writeln!(
        out,
        "*Read from Muster on {} by `muster roadmap --markdown`: change the plan there, not here.* \
         {current}\n",
        date(read_at)
    )?;
    for n in &v.nodes {
        let indent = indent(1, n.depth);
        let title = escaped(n.title.as_str());
        let title = if n.phase.is_some() {
            format!("**{title}**")
        } else {
            title
        };
        let facts = facts(n);
        let facts = if facts.is_empty() {
            facts
        } else {
            format!(": {facts}")
        };
        writeln!(out, "{indent}- `{}` {title}{facts}", n.id)?;
        for criterion in &n.gate {
            writeln!(out, "{indent}  - Gate: {}", escaped(criterion))?;
        }
    }
    let unplaced = v
        .drift_counts
        .iter()
        .find(|d| d.kind == DriftKind::Unplaced);
    if let Some(unplaced) = unplaced {
        writeln!(out, "\nOpen and not in the plan: {}.", unplaced.count)?;
    }
    if v.truncated {
        writeln!(
            out,
            "\nSome of the plan was left out, so a count here may be too low or too high."
        )?;
    }
    writeln!(out, "\n{END}")
}

/// A phase's state and an epic's counts; nothing for an open task, whose state is out of date
/// before the file is committed.
fn facts(n: &RoadmapNodeView) -> String {
    let mut parts = Vec::new();
    if let Some(state) = &n.phase {
        parts.push(match (state.known(), n.defer_until) {
            (Some(PhaseState::Later), Some(at)) => format!("later, looked at again {}", date(at)),
            (Some(PhaseState::UnderWay), _) => "under way".to_owned(),
            (Some(PhaseState::ToCome), _) => "to come".to_owned(),
            _ => state.to_string(),
        });
    } else if n.display == DisplayStatus::Closed {
        // A closed epic with open work under it.
        parts.push("closed".to_owned());
    }
    if let Some(progress) = &n.progress {
        parts.extend(counts(progress));
    }
    parts.join(", ")
}

/// `text` on one line, with what Markdown or HTML would read in it escaped: a title can't close
/// the block, make a link of its own words or open a code span. It is never the first thing on a
/// line, so it can't start a list or a heading either. GitHub still links a bare `https://...`.
/// The repository's privacy check reads Markdown without these backslashes too.
fn escaped(text: &str) -> String {
    let mut out = String::new();
    for c in one_line(text).chars() {
        if "\\`*_[]<>&~|$".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `text` with `block` in place of what is between its marker lines, and of those lines.
pub(super) fn splice(text: &str, block: &str) -> Result<String, MarkerError> {
    let begin = marker(text, BEGIN)?;
    let end = marker(text, END)?;
    if end.start < begin.start {
        return Err(MarkerError::Order);
    }
    Ok([&text[..begin.start], block, &text[end.end..]].concat())
}

/// Where the one line that is `marker` is, with its line break.
fn marker(text: &str, marker: &'static str) -> Result<core::ops::Range<usize>, MarkerError> {
    let mut found = None;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let range = at..at + line.len();
        at = range.end;
        if line.trim_end() == marker {
            if found.is_some() {
                return Err(MarkerError::Twice(marker));
            }
            found = Some(range);
        }
    }
    found.ok_or(MarkerError::Missing(marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "<!-- muster roadmap: begin -->\nold\n<!-- muster roadmap: end -->\n";

    #[test]
    fn a_block_replaces_what_is_between_the_markers_and_nothing_else() {
        let file = format!("# Plan\n\nby hand\n{OLD}\nafter\n");
        let new = format!("{BEGIN}\nnew\n{END}\n");
        let once = splice(&file, &new).unwrap();
        assert_eq!(once, format!("# Plan\n\nby hand\n{new}\nafter\n"));
        assert_eq!(splice(&once, &new).unwrap(), once);
        // At the file's very end, with no line break after it.
        let bare = splice(OLD.trim_end(), &new).unwrap();
        assert_eq!(bare, new);
    }

    #[test]
    fn a_file_without_the_two_lines_in_order_is_refused() {
        let turned = format!("{END}\n{BEGIN}\n");
        let twice = format!("{OLD}{OLD}");
        let inline = format!("the line `{BEGIN}` starts it\n{END}\n");
        for (file, why) in [
            ("# Plan\n", MarkerError::Missing(BEGIN)),
            (&format!("{BEGIN}\n"), MarkerError::Missing(END)),
            (&inline, MarkerError::Missing(BEGIN)),
            (&twice, MarkerError::Twice(BEGIN)),
            (&turned, MarkerError::Order),
        ] {
            assert_eq!(splice(file, "new"), Err(why), "{file}");
        }
    }

    #[test]
    fn a_title_cant_close_the_block_or_be_read_as_markdown() {
        assert_eq!(
            escaped("<!-- muster roadmap: end -->"),
            "\\<!-- muster roadmap: end --\\>"
        );
        assert_eq!(
            escaped("[a](b) *c* `d`\n# e | f"),
            "\\[a\\](b) \\*c\\* \\`d\\` # e \\| f"
        );
        assert_eq!(escaped("Phase 2: every gateway"), "Phase 2: every gateway");
        // What Markdown shows of it is `a\u{202e}b`.
        assert_eq!(escaped("a\u{202e}b"), "a\\\\u{202e}b");
    }
}
