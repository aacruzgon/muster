//! The text form of a plan, of its drift, of what has changed in it and of a change to it. Nothing parses it: `--json` has
//! it all. A title is one line here, whatever it holds.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};

use jiff::Timestamp;
use muster_api::{
    DriftView, Growing, MovedView, NamedTaskView, PlanChangeView, ProgressView, RoadmapChanges,
    RoadmapNodeView, RoadmapView,
};
use muster_core::{
    BlockedOn, DECISION_BYTES, DEFAULT_GATE, DisplayStatus, DriftKind, Outcome, PhaseState,
    PlanChangeKind, TaskId, readable,
};

use crate::commands::shared::format::{link_text, one_line, who};

/// How many of the next tasks, and of the tasks of one kind of drift, a line names.
const NAMED: usize = 3;

/// The widest a node's title column gets, in characters.
const WIDEST: usize = 72;

/// The longest a dry run's text may be. Its reader may pass it on as a decision's question, which
/// holds [`DECISION_BYTES`] with its options, so this leaves 1 KiB for those.
const DRY_RUN_BYTES: usize = DECISION_BYTES - 1024;

/// How much of a plan is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum How {
    /// A line for each phase, and the current one opened as far as somebody can act on it. What is
    /// held, or waits on a person, shows wherever it is.
    Brief,
    /// Every node the answer has.
    Full,
    /// Every node the answer has, which is a part of the plan, and nothing of the rest.
    Part,
    /// Only where the plan and the work disagree.
    Drift,
    /// Only the phases, or the part asked for, and under them what has changed since a date.
    Since,
}

/// A plan, as `how` says.
pub(super) fn plan(out: &mut dyn Write, v: &RoadmapView, how: How) -> io::Result<()> {
    if let (None, Some(at)) = (&v.root, v.at) {
        let (project, open) = (&v.project, v.open);
        let at = day(at);
        return writeln!(out, "{project} had no roadmap on {at} · {open} open");
    }
    let Some(root) = &v.root else {
        return writeln!(
            out,
            "{project} has no roadmap · {} open\n\
             start one: muster --project {project} roadmap init TITLE --adopt",
            v.open,
            project = v.project,
        );
    };
    writeln!(out, "{}", headline(v))?;
    if how == How::Drift {
        drift(out, v)?;
        return left_out(out, v);
    }
    if how == How::Since {
        writeln!(out)?;
        nodes(out, v, how)?;
        what_changed(out, v)?;
        return left_out(out, v);
    }
    // What to do about a plan is said of the one there is.
    if v.gates == 0 && v.at.is_none() {
        let has_phase = v.nodes.iter().any(|n| n.phase.is_some());
        let hint = if has_phase {
            "give a phase a gate: muster edit PHASE --acceptance TEXT".to_owned()
        } else {
            format!(
                "add a phase: muster --project {} create TITLE --kind epic --parent {} \
                 --acceptance TEXT",
                v.project, root.id
            )
        };
        writeln!(out, "{hint}")?;
    }
    writeln!(out)?;
    nodes(out, v, how)?;
    if how != How::Part {
        writeln!(out)?;
        let next: Vec<String> = v.next.iter().take(NAMED).map(named).collect();
        let next = if next.is_empty() {
            "nothing is ready".to_owned()
        } else {
            next.join(" · ")
        };
        writeln!(out, "next      {next}")?;
        writeln!(out, "drift     {}", drift_line(v))?;
    }
    left_out(out, v)
}

/// A line if the answer isn't whole, so that no count passes for one that is.
fn left_out(out: &mut dyn Write, v: &RoadmapView) -> io::Result<()> {
    if v.truncated {
        writeln!(
            out,
            "some of the plan was left out, so a count here may be too low or too high"
        )?;
    }
    Ok(())
}

/// `app roadmap · Phase 2 of 3 is current · 3 in flight · 1 on you · 3 unplaced`, or of a date
/// `app roadmap on 2026-12-01 · ...`.
fn headline(v: &RoadmapView) -> String {
    let on = v.at.map(|at| format!(" on {}", day(at)));
    let on = on.unwrap_or_default();
    let mut parts = vec![format!("{} roadmap{on}", v.project), phase_of(v)];
    for (count, what) in [
        (v.in_flight, "in flight"),
        (v.on_person, "on you"),
        (count_of(v, DriftKind::Unplaced), "unplaced"),
    ] {
        if count > 0 {
            parts.push(format!("{count} {what}"));
        }
    }
    parts.join(" · ")
}

/// Which phase is the current one.
fn phase_of(v: &RoadmapView) -> String {
    match &v.current {
        Some(current) => format!("Phase {} of {} is current", current.number, v.gates),
        None => no_current(v).to_owned(),
    }
}

/// Why no phase is the current one.
pub(super) const fn no_current(v: &RoadmapView) -> &'static str {
    if v.gates > 0 {
        "every gate passed"
    } else {
        "no phase has a gate"
    }
}

fn count_of(v: &RoadmapView, kind: DriftKind) -> u32 {
    let of_kind = v.drift_counts.iter().find(|d| d.kind == kind);
    of_kind.map_or(0, |d| d.count)
}

/// `app-46 Drop counters`.
pub(super) fn named(t: &NamedTaskView) -> String {
    format!("{} {}", t.id, one_line(t.title.as_str()))
}

// ---- the nodes ------------------------------------------------------------------------------

/// What the lines of a plan are drawn from.
struct Tree<'a> {
    nodes: BTreeMap<&'a TaskId, &'a RoadmapNodeView>,
    /// For each epic, how many tasks under it are open and waiting.
    waiting: BTreeMap<&'a TaskId, u32>,
    current: Option<&'a TaskId>,
}

impl<'a> Tree<'a> {
    fn of(v: &'a RoadmapView) -> Self {
        let mut tree = Self {
            nodes: v.nodes.iter().map(|n| (&n.id, n)).collect(),
            waiting: BTreeMap::new(),
            current: v.current.as_ref().map(|c| &c.id),
        };
        for n in &v.nodes {
            if n.progress.is_none() && n.display == DisplayStatus::Waiting {
                for above in tree.above(n) {
                    *tree.waiting.entry(&above.id).or_default() += 1;
                }
            }
        }
        tree
    }

    /// What `n` is under, from its parent up, as far as the answer has it.
    fn above(&self, n: &'a RoadmapNodeView) -> Vec<&'a RoadmapNodeView> {
        let mut found: Vec<&'a RoadmapNodeView> = Vec::new();
        let mut at = n;
        // A parent is nearer the root, so this ends whatever the answer holds.
        while let Some(parent) = at.parent.as_ref().and_then(|p| self.nodes.get(p).copied())
            && parent.depth < at.depth
        {
            found.push(parent);
            at = parent;
        }
        found
    }

    /// Whether `n` has a line of its own in the brief form.
    fn is_shown(&self, n: &'a RoadmapNodeView) -> bool {
        if n.depth <= 1 && n.progress.is_some() {
            return true;
        }
        let above = self.above(n);
        let phase = above.last().copied();
        // What is parked, and what is under a closed phase, is only counted.
        if phase.is_some_and(|p| {
            matches!(
                p.phase.as_ref().and_then(Growing::known),
                Some(PhaseState::Later | PhaseState::Passed | PhaseState::Dropped)
            )
        }) {
            return false;
        }
        let in_current = phase.is_none_or(|p| Some(&p.id) == self.current);
        match n.display.known() {
            _ if n.progress.is_some() => in_current,
            Some(DisplayStatus::Claimed | DisplayStatus::OnPerson) | None => true,
            Some(DisplayStatus::Ready | DisplayStatus::Blocked) => in_current,
            Some(_) => false,
        }
    }
}

/// A line for each node that `how` shows, its facts in a column of their own, and under a phase
/// its gate: the current phase's, or in the full forms each one's.
fn nodes(out: &mut dyn Write, v: &RoadmapView, how: How) -> io::Result<()> {
    let tree = Tree::of(v);
    let mut shown: BTreeSet<&TaskId> = BTreeSet::new();
    let top = v.nodes.iter().map(|n| n.depth).min();
    for n in &v.nodes {
        let is_shown = match how {
            How::Brief => tree.is_shown(n),
            How::Since => Some(n.depth) == top,
            How::Full | How::Part | How::Drift => true,
        };
        if is_shown {
            shown.insert(&n.id);
            shown.extend(tree.above(n).iter().map(|above| &above.id));
        }
    }
    let shown: Vec<&RoadmapNodeView> = v.nodes.iter().filter(|n| shown.contains(&n.id)).collect();
    if shown.is_empty() {
        return writeln!(out, "nothing is planned yet");
    }
    let least = shown.iter().map(|n| n.depth).min().unwrap_or(0);
    let indent = |n: &RoadmapNodeView| indent(least, n.depth);
    let left = |n: &RoadmapNodeView| {
        let title = one_line(n.title.as_str());
        format!("{}{} {}  {title}", indent(n), mark(n), n.id)
    };
    let widths = shown.iter().map(|n| left(n).chars().count());
    let width = widths.max().unwrap_or(0).min(WIDEST);
    for n in &shown {
        let waiting = tree.waiting.get(&n.id).copied().unwrap_or(0);
        let line = format!("{:<width$}  {}", left(n), facts(n, waiting, v.since));
        writeln!(out, "{}", line.trim_end())?;
        let has_gate = match how {
            How::Brief => tree.current == Some(&n.id),
            How::Since => false,
            How::Full | How::Part | How::Drift => true,
        };
        if has_gate {
            for (i, criterion) in n.gate.iter().enumerate() {
                let label = if i == 0 { "gate" } else { "" };
                let criterion = one_line(criterion);
                writeln!(out, "{}  {label:<4}  {}. {criterion}", indent(n), i + 1)?;
            }
        }
    }
    Ok(())
}

/// Two spaces for each level from `least` down to `depth`, and no more than 16 times.
pub(super) fn indent(least: u32, depth: u32) -> String {
    (least..depth).take(16).map(|_| "  ").collect()
}

/// A node's mark: a phase's state, `▸` for an open epic, and for a task the glyph `muster-ui`
/// gives its display status.
fn mark(n: &RoadmapNodeView) -> char {
    if let Some(state) = &n.phase {
        return match state.known() {
            Some(PhaseState::Passed) => '✓',
            Some(PhaseState::Dropped) => '✕',
            Some(PhaseState::Later) => '◷',
            Some(PhaseState::Standing) => '∞',
            Some(PhaseState::UnderWay) => '▸',
            Some(PhaseState::ToCome) => ' ',
            _ => '?',
        };
    }
    match n.display.known() {
        Some(DisplayStatus::Closed) if n.outcome.as_ref().is_some_and(|o| *o != Outcome::Done) => {
            '✕'
        }
        Some(DisplayStatus::Closed) => '✓',
        Some(DisplayStatus::Deferred) => '◷',
        _ if n.progress.is_some() => '▸',
        Some(DisplayStatus::Claimed) => '◑',
        Some(DisplayStatus::OnPerson) => '◆',
        Some(DisplayStatus::Ready) => '○',
        Some(DisplayStatus::Waiting) => '◌',
        Some(DisplayStatus::Blocked) => '■',
        _ => '?',
    }
}

/// What a line says of its node after the title, with how many tasks an epic has gained since
/// `since`.
fn facts(n: &RoadmapNodeView, waiting: u32, since: Option<Timestamp>) -> String {
    let mut parts = Vec::new();
    if let Some(state) = &n.phase {
        parts.push(match state.known() {
            Some(PhaseState::Later) => until("look again", n),
            Some(PhaseState::UnderWay) => "under way".to_owned(),
            Some(PhaseState::ToCome) => "to come".to_owned(),
            _ => state.to_string(),
        });
    }
    if let Some(progress) = &n.progress {
        parts.extend(counts(progress));
        if let (Some(added @ 1..), Some(since)) = (progress.added, since) {
            parts.push(format!("+{added} since {}", since.strftime("%b %-d")));
        }
        let is_standing = n.phase.as_ref().is_some_and(|s| *s == PhaseState::Standing);
        let any = progress.done + progress.dropped + progress.open;
        if n.display != DisplayStatus::Closed && !progress.cut {
            if any == 0 {
                parts.push("empty".to_owned());
            } else if progress.open == 0 && !is_standing {
                parts.push("all closed, still open".to_owned());
            } else if progress.open > 0 && waiting >= progress.open {
                parts.push("all waiting".to_owned());
            }
        }
    } else {
        parts.push(task_state(n));
    }
    if let Some(run) = &n.run {
        // The first round of a step is the usual one, so only a later one is numbered.
        parts.push(match run.round {
            0 | 1 => run.step.clone(),
            round => format!("{} {round}", run.step),
        });
    }
    parts.join(" · ")
}

fn task_state(n: &RoadmapNodeView) -> String {
    match n.display.known() {
        Some(DisplayStatus::Claimed) => n
            .claimed_by
            .as_ref()
            .map_or_else(|| "claimed".to_owned(), ToString::to_string),
        Some(DisplayStatus::OnPerson) => "on you".to_owned(),
        Some(DisplayStatus::Deferred) => until("deferred until", n),
        Some(DisplayStatus::Blocked) => match &n.blocked_on {
            Some(on) if *on == BlockedOn::External => "blocked on something outside".to_owned(),
            Some(on) => format!("blocked on a {on}"),
            None => "blocked".to_owned(),
        },
        Some(DisplayStatus::Closed) => n
            .outcome
            .as_ref()
            .map_or_else(|| "closed".to_owned(), ToString::to_string),
        _ => n.display.to_string(),
    }
}

/// `look again 2027-03-01`, the date in UTC.
fn until(what: &str, n: &RoadmapNodeView) -> String {
    n.defer_until
        .map_or_else(|| what.to_owned(), |at| format!("{what} {}", date(at)))
}

/// A time's date in UTC.
pub(super) fn date(at: Timestamp) -> String {
    at.strftime("%Y-%m-%d").to_string()
}

/// A time as somebody gave it: the date alone when it is that date's start.
fn day(at: Timestamp) -> String {
    let date = date(at);
    if format!("{date}T00:00:00Z") == at.to_string() {
        date
    } else {
        at.to_string()
    }
}

/// `9 done`, `2 dropped` and `9 open`, those there are.
pub(super) fn counts(p: &ProgressView) -> Vec<String> {
    let mut parts = Vec::new();
    for (count, what) in [(p.done, "done"), (p.dropped, "dropped"), (p.open, "open")] {
        if count > 0 {
            parts.push(format!("{count} {what}"));
        }
    }
    if p.cut {
        parts.push("some not counted".to_owned());
    }
    parts
}

// ---- drift ----------------------------------------------------------------------------------

/// A kind of drift in a few words.
fn drift_name(kind: DriftKind) -> &'static str {
    match kind {
        DriftKind::Unplaced => "unplaced",
        DriftKind::DoneButOpen => "all closed but open",
        DriftKind::OpenUnderClosed => "open under a closed epic",
        DriftKind::Stale => "stale",
        DriftKind::Empty => "empty",
        DriftKind::Ahead => "ahead of its phase",
        DriftKind::Order => "before its blocker",
        // A kind added to this build's core without its words here.
        _ => "other",
    }
}

/// What to do about a kind of drift.
fn drift_cure(kind: DriftKind) -> &'static str {
    match kind {
        DriftKind::Unplaced => "place it: muster roadmap place ID --under EPIC --reason TEXT",
        DriftKind::DoneButOpen => "close it, a phase once its gate holds: muster close ID",
        DriftKind::OpenUnderClosed => "move it, or reopen the epic: muster reopen EPIC --why TEXT",
        DriftKind::Stale => "do it, place it under Later, or drop it",
        DriftKind::Empty => "plan it, or drop it",
        DriftKind::Ahead => "nothing, if it was meant",
        DriftKind::Order => "move one of the two",
        _ => "see --json",
    }
}

/// How much there is of each kind: `3 unplaced, 1 stale`.
pub(super) fn drift_counts(v: &RoadmapView) -> Vec<String> {
    v.drift_counts
        .iter()
        .map(|d| match d.kind.known() {
            Some(kind) => format!("{} {}", d.count, drift_name(*kind)),
            None => format!("{} {}", d.count, d.kind),
        })
        .collect()
}

/// `3 unplaced · 1 all closed but open: app-20 · 1 stale: app-48`.
fn drift_line(v: &RoadmapView) -> String {
    if v.drift_counts.is_empty() {
        return "none".to_owned();
    }
    let kinds = v.drift_counts.iter().zip(drift_counts(v));
    let parts = kinds.map(|(of, text)| {
        // The headline counts the unplaced, and `--drift` names them.
        if of.kind == DriftKind::Unplaced {
            return text;
        }
        let tasks: Vec<String> = v
            .drift
            .iter()
            .filter(|d| d.kind == of.kind)
            .map(|d| d.task.to_string())
            .collect();
        let first = tasks[..tasks.len().min(NAMED)].join(", ");
        if tasks.is_empty() {
            text
        } else if tasks.len() > NAMED {
            format!("{text}: {first} and {} more", tasks.len() - NAMED)
        } else {
            format!("{text}: {first}")
        }
    });
    parts.collect::<Vec<_>>().join(" · ")
}

/// Every drift, by kind, with what to do about it: but of a date, when that is over.
fn drift(out: &mut dyn Write, v: &RoadmapView) -> io::Result<()> {
    if v.drift.is_empty() {
        return writeln!(out, "no drift: the plan and the work agree");
    }
    let titles: BTreeMap<&TaskId, &RoadmapNodeView> = v
        .nodes
        .iter()
        .chain(&v.unplaced)
        .map(|n| (&n.id, n))
        .collect();
    let mut last = None;
    for d in &v.drift {
        if last != Some(&d.kind) {
            last = Some(&d.kind);
            let count = v.drift_counts.iter().find(|c| c.kind == d.kind);
            let count = count.map_or(0, |c| c.count);
            let (name, cure) = d.kind.known().map_or_else(
                || (d.kind.to_string(), "see --json"),
                |kind| (drift_name(*kind).to_owned(), drift_cure(*kind)),
            );
            let cure =
                v.at.map_or_else(|| format!(": {cure}"), |_| format!(": {cure}"));
            writeln!(out, "\n{count} {name}{cure}")?;
        }
        let title = titles.get(&d.task).map(|n| one_line(n.title.as_str()));
        let title = title.unwrap_or_default();
        let line = format!("  {}  {title}{}", d.task, about(d));
        writeln!(out, "{}", line.trim_end())?;
    }
    Ok(())
}

/// What else a drift is about, such as `  (app-21? it is linked to app-41, which is there)`.
fn about(d: &DriftView) -> String {
    let text = match (d.kind.known(), &d.about, &d.epic) {
        (Some(DriftKind::Unplaced), Some(linked), Some(epic)) => {
            format!("{epic}? it is linked to {linked}, which is there")
        }
        (Some(DriftKind::Unplaced), None, Some(epic)) => format!("{epic}?"),
        (Some(DriftKind::OpenUnderClosed), Some(epic), _) => format!("under {epic}"),
        (Some(DriftKind::Ahead), Some(phase), _) => format!("in {phase}"),
        (Some(DriftKind::Order), Some(blocker), _) => format!("waits on {blocker}"),
        (_, Some(other), _) => other.to_string(),
        _ => return String::new(),
    };
    format!("  ({text})")
}

// ---- what has changed -----------------------------------------------------------------------

/// Each change since `since`, by kind, with when, who and why.
fn what_changed(out: &mut dyn Write, v: &RoadmapView) -> io::Result<()> {
    let since = v.since.map(day).unwrap_or_default();
    if v.changes.is_empty() {
        return writeln!(out, "\nnothing has changed since {since}");
    }
    writeln!(out, "\nsince {since}")?;
    let mut last = None;
    for c in &v.changes {
        if last != Some(&c.kind) {
            last = Some(&c.kind);
            let count = v.changes.iter().filter(|other| other.kind == c.kind);
            writeln!(out, "\n{} {}", count.count(), c.kind)?;
        }
        let title = one_line(c.title.as_str());
        writeln!(out, "  {}  {title}{}", c.id, where_to(c))?;
        let who = who(&c.actor);
        // It may be a whole report's start, and hold what somebody pasted into that.
        let why = c.reason.as_deref().map(|why| one_line(&readable(why)));
        let why = why.unwrap_or_default();
        let why = if why.trim().is_empty() {
            String::new()
        } else {
            format!(": {}", first(&why))
        };
        writeln!(out, "    {} {who}{why}", date(c.at))?;
    }
    Ok(())
}

/// Where a change put its task, such as `, from app-3 Phase 2 to app-5 Later`.
fn where_to(c: &PlanChangeView) -> String {
    let (from, to) = (c.from.as_ref().map(named), c.to.as_ref().map(named));
    match c.kind.known() {
        Some(PlanChangeKind::Added) => to.map(|to| format!(", to {to}")).unwrap_or_default(),
        Some(PlanChangeKind::Moved) => {
            let nothing = || "no epic".to_owned();
            let (from, to) = (from.unwrap_or_else(nothing), to.unwrap_or_else(nothing));
            format!(", from {from} to {to}")
        }
        Some(PlanChangeKind::Replaced) => {
            let with: Vec<String> = c.with.iter().map(named).collect();
            format!(", by {}", with.join(" and "))
        }
        _ => String::new(),
    }
}

/// The start of a reason, which may be a whole report's.
fn first(text: &str) -> String {
    const SHOWN: usize = 160;
    if text.chars().count() <= SHOWN {
        return text.to_owned();
    }
    let start: String = text.chars().take(SHOWN).collect();
    format!("{}…", start.trim_end())
}

// ---- a change -------------------------------------------------------------------------------

/// What a change did, or would do. A dry run too long for a decision's question is cut to its
/// counts and the phases it touches.
pub(super) fn changes(out: &mut dyn Write, c: &RoadmapChanges) -> io::Result<()> {
    let lines = change_lines(c);
    let mut text = format!("{}\n", change_head(c, lines.is_empty()));
    for line in &lines {
        text.push_str(line);
        text.push('\n');
    }
    if c.dry_run && text.len() > DRY_RUN_BYTES {
        text = short(c);
    }
    out.write_all(text.as_bytes())
}

/// `dry run, nothing written: app roadmap, 2 moved, 1 closed (the radio isn't chosen yet)`.
fn change_head(c: &RoadmapChanges, nothing: bool) -> String {
    let mut counts = Vec::new();
    if c.root.is_some() {
        counts.push("a root named".to_owned());
    }
    for (count, what) in [
        (c.moved.len(), "moved"),
        (c.ranked.len(), "ranked"),
        (c.gated.len(), "given a gate"),
        (c.links.len(), "linked"),
        (c.closed.len(), "closed"),
    ] {
        if count > 0 {
            counts.push(format!("{count} {what}"));
        }
    }
    if nothing || counts.is_empty() {
        counts = vec!["nothing to change".to_owned()];
    }
    let dry = if c.dry_run {
        "dry run, nothing written: "
    } else {
        ""
    };
    let reason = one_line(&c.reason);
    format!(
        "{dry}{} roadmap, {} ({reason})",
        c.project,
        counts.join(", ")
    )
}

fn change_lines(c: &RoadmapChanges) -> Vec<String> {
    let line = |what: &str, text: String| format!("  {what:<9} {text}");
    let mut lines = Vec::new();
    if let Some(root) = &c.root {
        let new = if root.created { ", a new epic" } else { "" };
        let before = root.before.as_ref().map(|b| format!(", instead of {b}"));
        let title = one_line(root.title.as_str());
        let before = before.unwrap_or_default();
        lines.push(line("root", format!("{} {title}{new}{before}", root.id)));
    }
    lines.extend(c.moved.iter().map(|m| line("moved", moved(m))));
    if !c.ranked.is_empty() {
        let ids: Vec<String> = c.ranked.iter().map(|t| t.id.to_string()).collect();
        let text = format!("{}, which keep their order", ids.join(", "));
        lines.push(line("ranked", text));
    }
    let gated = c.gated.iter();
    lines.extend(gated.map(|t| line("gate", format!("{}: {DEFAULT_GATE}", named(t)))));
    let standing = c.standing.iter();
    lines.extend(standing.map(|t| line("standing", format!("{}: {}", named(t), STANDING))));
    lines.extend(c.links.iter().map(|l| line("linked", link_text(l))));
    lines.extend(c.closed.iter().map(|t| {
        let text = format!("{}, superseded", named(t));
        line("closed", text)
    }));
    lines
}

/// What a phase without criteria is.
pub(in crate::commands) const STANDING: &str =
    "a standing phase, since it has no acceptance criteria: it has no gate and is never current";

/// `app-52 Title: from app-3 Phase 2 to app-5 Later`, with what it replaces.
fn moved(m: &MovedView) -> String {
    let spot = |epic: Option<&NamedTaskView>, phase: Option<&NamedTaskView>| match (epic, phase) {
        (Some(epic), Some(phase)) if epic.id != phase.id => {
            format!("{} › {}", named(phase), named(epic))
        }
        (Some(epic), _) => named(epic),
        (None, _) => "no epic".to_owned(),
    };
    // A phase is its own phase, which says nothing of where it is.
    let phase = |phase: &Option<NamedTaskView>| phase.clone().filter(|p| p.id != m.id);
    let (from_phase, to_phase) = (phase(&m.from_phase), phase(&m.to_phase));
    let to = spot(m.to.as_ref(), to_phase.as_ref());
    let same = m.from.as_ref().map(|t| &t.id) == m.to.as_ref().map(|t| &t.id);
    let place = if same {
        format!("in {to}")
    } else {
        format!(
            "from {} to {to}",
            spot(m.from.as_ref(), from_phase.as_ref())
        )
    };
    let title = one_line(m.title.as_str());
    let mut text = format!("{} {title}: {place}", m.id);
    if !m.replaces.is_empty() {
        let old: Vec<String> = m.replaces.iter().map(|t| t.id.to_string()).collect();
        text.push_str(", replacing ");
        text.push_str(&old.join(", "));
    }
    text
}

/// A dry run's counts and as many of the phases it touches as fit in [`DRY_RUN_BYTES`].
fn short(c: &RoadmapChanges) -> String {
    const MORE: &str = "  and more phases\n";
    const REST: &str = "too long to show here: --json has each change\n";
    let mut text = format!("{}\nit touches these phases:\n", change_head(c, false));
    let mut seen = BTreeSet::new();
    let moved = c.moved.iter().flat_map(|m| [&m.from_phase, &m.to_phase]);
    let phases = moved.flatten().chain(&c.gated).chain(&c.standing);
    for phase in phases {
        if !seen.insert(&phase.id) {
            continue;
        }
        let line = format!("  {}\n", named(phase));
        if text.len() + line.len() + MORE.len() + REST.len() > DRY_RUN_BYTES {
            text.push_str(MORE);
            break;
        }
        text.push_str(&line);
    }
    text + REST
}
