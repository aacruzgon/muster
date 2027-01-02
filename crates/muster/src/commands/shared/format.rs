//! The text form of what the API shows: a task line, a task list, one task in full, a
//! claim, a project. `--json` prints the `muster_api` view itself, so this is only for
//! people; nothing parses it.
//!
//! A value of a set that grew since this CLI was built (a status, a kind, a verb) is
//! shown by its name, marked `(unknown)` ([`muster_api::Growing`]).
//!
//! Text that agents and people wrote (a title, a body, a label, a criterion, a file hint, a
//! block's reason, a note, a report, a decision, a procedure's description) may hold what
//! somebody pasted into it, so the characters that a terminal acts on or that aren't seen are
//! written out ([`muster_core::readable`]). `--json` gives the text as it was written.
//!
//! Times are `musterd`'s, in UTC, as RFC 3339. Nothing here prints a claim token except
//! `claimed`, which is the one place the docs have a command print it.

use core::fmt::Write as _;
use std::io::{self, Write};

use muster_api::{
    ActorView, ClaimResponse, DecisionView, HistoryView, LinkView, NoteView, PlaceView,
    ProcedureView, ProjectView, RenewResponse, RepoView, RunSummary, RunView, SearchHitView,
    ServerStatus, TaskDetail, TaskView,
};
use muster_core::{
    ClaimEnd, ClaimMode, NoteKind, RenewMode, Repeat, SearchField, Status, TaskId, quoted,
    readable, written_out,
};

/// The longest status name, `in_progress`, so lists line up.
const STATUS_WIDTH: usize = 11;

/// `uwb-17  p1  in_progress  Title  (mac:w-build-3)`: the id, priority, status and title,
/// then who holds a task that is claimed. The widths pad the id and the status so a list
/// lines up; a single task is printed without padding.
fn line(t: &TaskView, id_width: usize, status_width: usize) -> String {
    let mut text = format!(
        "{id:<id_width$}  p{priority}  {status:<status_width$}  {title}",
        id = t.id,
        priority = t.priority.get(),
        status = t.status.to_string(),
        title = one_line(t.title.as_str()),
    );
    if let Some(claim) = &t.claim {
        // Writing to a `String` can't fail.
        let _ = write!(text, "  ({})", claim.agent);
    }
    text
}

/// Pads to the widest id of `tasks`.
fn width_of(tasks: &[&TaskView]) -> usize {
    tasks
        .iter()
        .map(|t| t.id.to_string().len())
        .max()
        .unwrap_or(0)
}

/// One task as a line, after the verb that was done to it: `closed uwb-17  p1 ...`.
pub(in crate::commands) fn done(
    out: &mut dyn Write,
    verb: &str,
    task: &TaskView,
) -> io::Result<()> {
    writeln!(out, "{verb} {}", line(task, 0, 0))
}

/// A list of tasks, one line each; nothing at all for none.
pub(in crate::commands) fn task_list(out: &mut dyn Write, tasks: &[TaskView]) -> io::Result<()> {
    let refs: Vec<&TaskView> = tasks.iter().collect();
    let width = width_of(&refs);
    tasks
        .iter()
        .try_for_each(|t| writeln!(out, "{}", line(t, width, STATUS_WIDTH)))
}

/// Search hits, one line each, best first; a task found only through its notes says so.
pub(in crate::commands) fn search_hits(
    out: &mut dyn Write,
    hits: &[SearchHitView],
) -> io::Result<()> {
    let refs: Vec<&TaskView> = hits.iter().map(|h| &h.task).collect();
    let width = width_of(&refs);
    for hit in hits {
        let only_notes = hit.matched.iter().all(|f| *f == SearchField::Notes);
        let marker = if only_notes && !hit.matched.is_empty() {
            "  (in a note)"
        } else {
            ""
        };
        writeln!(out, "{}{marker}", line(&hit.task, width, STATUS_WIDTH))?;
    }
    Ok(())
}

/// One task in full, with its links, and its notes and events when they were asked for.
/// `muster-ui` shows a task this way too, as `muster show` would.
///
/// # Errors
/// When `out` can't be written.
pub fn detail(out: &mut dyn Write, d: &TaskDetail) -> io::Result<()> {
    let t = &d.task;
    writeln!(out, "{}  {}", t.id, one_line(t.title.as_str()))?;
    writeln!(out, "  status    {}", t.status)?;
    if let Some(claim) = &t.claim {
        writeln!(
            out,
            "  claim     {} (epoch {}) until {}",
            claim.agent,
            claim.epoch.get(),
            claim.lease_until
        )?;
    }
    if let Some(blocked) = &t.blocked {
        writeln!(
            out,
            "  blocked   on {} since {}: {}",
            blocked.on,
            blocked.since,
            under(&blocked.reason, "            ")
        )?;
    }
    if let Some(until) = t.defer_until {
        writeln!(out, "  deferred  until {until}")?;
    }
    if let Some(outcome) = &t.outcome {
        writeln!(out, "  outcome   {outcome}")?;
    }
    writeln!(
        out,
        "  kind      {}\n  priority  {}",
        t.kind,
        t.priority.get()
    )?;
    if !t.labels.is_empty() {
        let labels: Vec<String> = t.labels.iter().map(|l| one_line(l)).collect();
        writeln!(out, "  labels    {}", labels.join(", "))?;
    }
    if let Some(place) = &d.place {
        writeln!(out, "  place     {}", place_text(place))?;
    }
    write!(out, "  created   {}", t.created_at)?;
    if let Some(by) = &t.created_by {
        write!(out, " by {by}")?;
    }
    writeln!(out, "\n  updated   {}", t.updated_at)?;
    if let Some(last) = &t.last_claim {
        write!(
            out,
            "  last claim  {} (epoch {})",
            last.agent,
            last.epoch.get()
        )?;
        // `ClaimEnd::Released` means only that the token can't be revived, including
        // when the claim ended by a close or block; showing ", released" on a closed or
        // blocked task reads as if it returned to ready.
        let show_end = last.ended != ClaimEnd::Released
            || !matches!(t.status.known(), Some(Status::Closed | Status::Blocked));
        if show_end {
            write!(out, ", {}", serde_text(&last.ended))?;
        }
        writeln!(out)?;
    }
    section(out, "", &t.body)?;
    list_section(out, "acceptance", &t.acceptance)?;
    list_section(out, "files", &t.files)?;
    if let Some(report) = &t.report {
        section(out, "report", report)?;
    }
    if let Some(serves) = &t.serves {
        writeln!(
            out,
            "\nserves {}: step {}, round {}",
            serves.task, serves.step, serves.round
        )?;
    }
    if let Some(run) = &t.procedure {
        run_block(out, run)?;
    }
    if !t.decisions.is_empty() {
        writeln!(out, "\ndecisions")?;
        t.decisions
            .iter()
            .try_for_each(|d| decision_block(out, d))?;
    }
    if !d.links.is_empty() {
        writeln!(out, "\nlinks")?;
        for link in &d.links {
            writeln!(out, "  {}", link_text(link))?;
        }
    }
    if let Some(notes) = &d.notes {
        writeln!(out, "\nnotes")?;
        for note in notes {
            note_block(out, note)?;
        }
    }
    if let Some(events) = &d.events {
        writeln!(out, "\nevents")?;
        for event in events {
            event_line(out, event)?;
        }
    }
    Ok(())
}

/// `Phase 2: every gateway › Frame path (4 of 7)`, or `a phase (2 of 4)` for a phase itself.
fn place_text(place: &PlaceView) -> String {
    let path: Vec<String> = place
        .path
        .iter()
        .map(|t| one_line(t.title.as_str()))
        .collect();
    let path = if path.is_empty() {
        "a phase".to_owned()
    } else {
        path.join(" › ")
    };
    format!("{path} ({} of {})", place.position.at, place.position.of)
}

/// `text`, [`readable`] and with each line break a space: a title may hold one.
pub(in crate::commands) fn one_line(text: &str) -> String {
    let lines = text.split(['\r', '\n']).filter(|l| !l.is_empty());
    readable(&lines.collect::<Vec<_>>().join(" ")).into_owned()
}

/// `text`, [`readable`] and with each line but the first after `indent`, so that none passes for
/// a field or a section of its own.
pub(crate) fn under(text: &str, indent: &str) -> String {
    let lines = readable(text);
    lines
        .lines()
        .collect::<Vec<_>>()
        .join(&format!("\n{indent}"))
}

/// A titled block of free text, indented; nothing for text that is blank.
fn section(out: &mut dyn Write, title: &str, text: &str) -> io::Result<()> {
    if text.trim().is_empty() {
        return Ok(());
    }
    writeln!(out)?;
    if !title.is_empty() {
        writeln!(out, "{title}")?;
    }
    for l in readable(text).lines() {
        writeln!(out, "  {l}")?;
    }
    Ok(())
}

fn list_section(out: &mut dyn Write, title: &str, items: &[String]) -> io::Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    writeln!(out, "\n{title}")?;
    items
        .iter()
        .try_for_each(|i| writeln!(out, "  - {}", under(i, "    ")))
}

fn note_block(out: &mut dyn Write, n: &NoteView) -> io::Result<()> {
    writeln!(out, "  {} {} ({}):", n.created_at, n.author, n.kind)?;
    if n.kind.known() == Some(&NoteKind::Outside) {
        // Where it was written: the link, which the withheld text would have had.
        if let Some(source) = &n.source {
            writeln!(out, "    {}", written_out(source.as_str()))?;
        }
        if !n.withheld {
            return quoted(&n.body).try_for_each(|l| writeln!(out, "    {l}"));
        }
    }
    readable(&n.body)
        .lines()
        .try_for_each(|l| writeln!(out, "    {l}"))
}

fn event_line(out: &mut dyn Write, e: &HistoryView) -> io::Result<()> {
    writeln!(out, "  {}  {}  {}", e.at, e.verb, who(&e.actor))
}

/// Who made a change.
pub(in crate::commands) fn who(actor: &ActorView) -> String {
    match actor {
        ActorView::Agent(agent) => agent.to_string(),
        ActorView::System(system) => system.to_string(),
    }
}

/// `pr v1 at ci, round 2`, and how the run ended if it did.
fn run_summary(run: &RunView) -> String {
    let mut text = format!(
        "{} v{} at {}, round {}",
        run.name, run.version, run.step, run.round
    );
    if let Some(ended) = &run.ended {
        let _ = write!(text, ", ended {ended}");
    }
    text
}

/// A task's run: where it is, its head, its authors, what it awaits, and each step's latest
/// accepted evidence, by whom and when.
fn run_block(out: &mut dyn Write, run: &RunView) -> io::Result<()> {
    writeln!(out, "\nrun {} since {}", run_summary(run), run.since)?;
    if let Some(head) = &run.head {
        writeln!(out, "  head      {head}")?;
    }
    if !run.authors.is_empty() {
        let authors: Vec<String> = run.authors.iter().map(ToString::to_string).collect();
        writeln!(out, "  authors   {}", authors.join(", "))?;
    }
    if let Some(awaits) = &run.awaits {
        writeln!(out, "  awaits    {awaits}")?;
    }
    if run.breaches > 0 {
        writeln!(out, "  breaches  {}", run.breaches)?;
    }
    if !run.start.is_empty() {
        writeln!(out, "  start     {}", fields(&run.start))?;
    }
    for (step, given) in &run.evidence {
        writeln!(
            out,
            "  {step} (round {}, by {} at {}): {}",
            given.round,
            given.by,
            given.at,
            fields(&given.fields)
        )?;
    }
    if let Some(report) = &run.report {
        section(out, "run report", report)?;
    }
    Ok(())
}

/// `head=3f2a pr=17`.
fn fields(evidence: &muster_core::Evidence) -> String {
    let pairs: Vec<String> = evidence
        .iter()
        .map(|(k, v)| match v {
            muster_core::EvidenceValue::Int(n) => format!("{k}={n}"),
            muster_core::EvidenceValue::Text(t) => format!("{k}={}", one_line(t)),
        })
        .collect();
    pairs.join(" ")
}

/// One decision: its number, addressee and asker, the question, the options, the answer.
fn decision_block(out: &mut dyn Write, d: &DecisionView) -> io::Result<()> {
    writeln!(
        out,
        "  #{} to {}, by {} at {}",
        d.n,
        String::from(d.to.clone()),
        d.by,
        d.at
    )?;
    // Marked, so no line of the question passes for the answer's.
    readable(&d.question)
        .lines()
        .try_for_each(|l| writeln!(out, "    > {l}"))?;
    if !d.options.is_empty() {
        let options: Vec<String> = d
            .options
            .iter()
            .map(|o| o.escape_debug().to_string())
            .collect();
        writeln!(out, "    options: {}", options.join(" | "))?;
    }
    match (&d.answer, &d.answered_by, &d.answered_at) {
        (Some(answer), by, at) => {
            let by = by.as_ref().map(ToString::to_string).unwrap_or_default();
            let at = at.map(|t| t.to_string()).unwrap_or_default();
            writeln!(out, "    answered by {by} at {at}:")?;
            readable(answer)
                .lines()
                .try_for_each(|l| writeln!(out, "      {l}"))
        }
        _ => writeln!(out, "    open"),
    }
}

/// A task after a step report, a start or a detach: its line, then where its run is.
pub(in crate::commands) fn stepped(
    out: &mut dyn Write,
    verb: &str,
    task: &TaskView,
) -> io::Result<()> {
    writeln!(out, "{verb} {}", line(task, 0, 0))?;
    if let Some(run) = &task.procedure {
        writeln!(out, "  run  {}", run_summary(run))?;
        if let Some(awaits) = &run.awaits {
            writeln!(out, "  awaits  {awaits}")?;
        }
    }
    Ok(())
}

/// A decision that was raised or answered.
pub(in crate::commands) fn decision(
    out: &mut dyn Write,
    verb: &str,
    task: &TaskId,
    d: &DecisionView,
) -> io::Result<()> {
    writeln!(out, "{verb} decision {} of {task}", d.n)?;
    decision_block(out, d)
}

/// One procedure version per line: name, version, project and description.
pub(in crate::commands) fn procedure_line(
    out: &mut dyn Write,
    p: &ProcedureView,
) -> io::Result<()> {
    let mut text = format!("{} v{}  {}", p.name, p.version, p.project);
    if !p.definition.description.is_empty() {
        let _ = write!(text, "  {}", one_line(&p.definition.description));
    }
    writeln!(out, "{text}")
}

/// One procedure version in full: who defined it, its start, and a line per step.
pub(in crate::commands) fn procedure(
    out: &mut dyn Write,
    verb: &str,
    p: &ProcedureView,
) -> io::Result<()> {
    let verb = if verb.is_empty() {
        String::new()
    } else {
        format!("{verb} ")
    };
    writeln!(
        out,
        "{verb}{} v{} in {}, by {} at {}",
        p.name, p.version, p.project, p.defined_by, p.defined_at
    )?;
    let d = &p.definition;
    if !d.description.is_empty() {
        // Deeper than a step and its checks, so that no line passes for one.
        writeln!(out, "  {}", under(&d.description, "      "))?;
    }
    if let Some(head) = &d.head {
        let back = d.on_new_head.as_deref().unwrap_or("-");
        writeln!(out, "  head {head}; a new head goes back to {back}")?;
    }
    let rules =
        |r: &std::collections::BTreeMap<String, muster_api::Growing<muster_core::EvidenceKind>>| {
            let pairs: Vec<String> = r
                .iter()
                .map(|(k, v)| format!("{k}:{}", serde_text(v)))
                .collect();
            pairs.join(" ")
        };
    if let Some(start) = d.start.as_ref().filter(|s| !s.evidence.is_empty()) {
        writeln!(out, "  start  {}", rules(&start.evidence))?;
    }
    for step in &d.step {
        let mut text = format!("  {}  {}", step.name, serde_text(&step.kind));
        if let Some(by) = &step.by {
            let _ = write!(text, " by {}", serde_text(by));
        }
        if !step.evidence.is_empty() {
            let _ = write!(text, "  {}", rules(&step.evidence));
        }
        if step.breach {
            text.push_str("  breach");
        }
        let _ = write!(text, "  next {}", step.next.as_deref().unwrap_or("(end)"));
        if let Some(on_fail) = &step.on_fail {
            let _ = write!(text, ", on fail {on_fail}");
        }
        writeln!(out, "{text}")?;
        if let Some(checks) = &step.checks {
            let checks: Vec<String> = checks.iter().map(|c| one_line(c)).collect();
            writeln!(out, "    checks: {}", checks.join(" | "))?;
        }
    }
    Ok(())
}

/// Live runs, one per line: the task, procedure, step, round and since when.
pub(in crate::commands) fn runs(out: &mut dyn Write, runs: &[RunSummary]) -> io::Result<()> {
    let width = runs
        .iter()
        .map(|r| r.task.to_string().len())
        .max()
        .unwrap_or(0);
    for r in runs {
        writeln!(
            out,
            "{task:<width$}  {}  {} round {}  since {}",
            r.name,
            r.step,
            r.round,
            r.since,
            task = r.task.to_string()
        )?;
    }
    Ok(())
}

/// `uwb-1 blocks uwb-2`.
pub(in crate::commands) fn link_text(l: &LinkView) -> String {
    format!("{} {} {}", l.from, l.kind, l.to)
}

/// What a claim answered: the task, until when, and the token, which is the one thing a
/// claimer needs to keep.
pub(in crate::commands) fn claimed(out: &mut dyn Write, c: &ClaimResponse) -> io::Result<()> {
    claimed_showing(out, c, c.token.expose())
}

/// What a claim answered, with `token` shown for its token: `claim --token-socket`
/// shows where the token went instead.
pub(in crate::commands) fn claimed_showing(
    out: &mut dyn Write,
    c: &ClaimResponse,
    token: &str,
) -> io::Result<()> {
    let how = match (c.repeat, c.mode) {
        (Repeat::AlreadyYours, _) => " (already yours; the lease is renewed)",
        (Repeat::New, ClaimMode::TakeOverExpired) => " (took over an expired claim)",
        _ => "",
    };
    writeln!(
        out,
        "claimed {} until {} (epoch {}){how}",
        c.task,
        c.lease_until,
        c.epoch.get()
    )?;
    writeln!(out, "token: {token}")
}

/// What a renewal answered.
pub(in crate::commands) fn renewed(
    out: &mut dyn Write,
    id: &TaskId,
    r: &RenewResponse,
) -> io::Result<()> {
    match r.mode {
        RenewMode::Extended => writeln!(out, "renewed {id} until {}", r.lease_until),
        RenewMode::Revived => writeln!(
            out,
            "revived the expired claim on {id} until {}",
            r.lease_until
        ),
    }
}

/// A note that was added.
pub(in crate::commands) fn noted(out: &mut dyn Write, n: &NoteView) -> io::Result<()> {
    writeln!(out, "noted {} ({})", n.task, n.kind)
}

/// One project per line: key, name, and what maps to it.
pub(in crate::commands) fn projects(out: &mut dyn Write, list: &[ProjectView]) -> io::Result<()> {
    let width = list
        .iter()
        .map(|p| p.key.to_string().len())
        .max()
        .unwrap_or(0);
    for p in list {
        let repos = match p.repos.len() {
            0 => String::new(),
            1 => "  (1 repo)".to_owned(),
            n => format!("  ({n} repos)"),
        };
        writeln!(
            out,
            "{key:<width$}  {name}{repos}",
            key = p.key,
            name = p.name
        )?;
    }
    Ok(())
}

/// A project that was added or mapped: its line, then what maps to it.
pub(in crate::commands) fn project(
    out: &mut dyn Write,
    verb: &str,
    p: &ProjectView,
) -> io::Result<()> {
    writeln!(out, "{verb} {}  {}", p.key, p.name)?;
    for repo in &p.repos {
        match repo {
            RepoView::Remote { url } => writeln!(out, "  remote  {url}")?,
            RepoView::Path { machine, path } => writeln!(out, "  path    {machine}:{path}")?,
        }
    }
    Ok(())
}

/// `muster status`: what the server answered.
pub(in crate::commands) fn status(
    out: &mut dyn Write,
    s: &ServerStatus,
    cli: &str,
) -> io::Result<()> {
    writeln!(
        out,
        "musterd {} is up (API v{}, schema {}, SurrealDB {})",
        s.server_version, s.api_version, s.schema_version, s.surrealdb_version
    )?;
    writeln!(
        out,
        "this CLI is {cli}; the server supports {} and newer",
        s.min_cli_version
    )?;
    writeln!(out, "the server's clock reads {}", s.now)
}

/// The wire spelling of a serde enum (`in_progress`, `parent_of`), which is also how
/// the command line spells it.
fn serde_text<T: serde::Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(s)) => s,
        Ok(other) => other.to_string(),
        Err(_) => "?".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use muster_api::RenewResponse;
    use muster_core::RenewMode;

    use super::*;

    fn text(f: impl FnOnce(&mut dyn Write) -> io::Result<()>) -> String {
        let mut out = Vec::new();
        f(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    /// What a newer server sends, which this CLI can't name, is shown by its name and
    /// marked, never refused and never shown as something else.
    #[test]
    fn a_value_this_cli_doesnt_know_is_shown_as_unknown() {
        let json = serde_json::json!({
            "task": {
                "schema": "muster.task/1", "id": "uwb-1", "title": "Fix it", "body": "",
                "kind": "spike", "priority": 2, "status": "frozen", "labels": [],
                "acceptance": [], "files": [], "claim_epoch": 0, "rev": 1,
                "outcome": "merged", "added_later": true,
                "blocked": {"reason": "r", "on": "a_machine", "since": "2026-11-24T00:00:00Z"},
                "created_at": "2026-11-24T00:00:00Z", "updated_at": "2026-11-24T00:00:00Z"
            },
            "links": [{"kind": "mirrors", "from": "uwb-1", "to": "uwb-2"}],
            "notes": [{"task": "uwb-1", "author": "mac:w1", "kind": "plan", "body": "b",
                       "created_at": "2026-11-24T00:00:00Z"}],
            "events": [{"id": "ev1", "actor": {"system": "notifier"}, "verb": "archived",
                        "at": "2026-11-24T00:00:00Z"}]
        });
        let d: TaskDetail = serde_json::from_value(json).unwrap();
        let shown = text(|o| detail(o, &d));
        for marked in [
            "status    frozen (unknown)",
            "on a_machine (unknown) since",
            "outcome   merged (unknown)",
            "kind      spike (unknown)",
            "uwb-1 mirrors (unknown) uwb-2",
            "(plan (unknown)):",
            "archived (unknown)  notifier (unknown)",
        ] {
            assert!(shown.contains(marked), "{marked:?} in\n{shown}");
        }
        assert!(
            text(|o| task_list(o, std::slice::from_ref(&d.task))).contains("frozen (unknown)"),
            "{shown}"
        );
        let note = &d.notes.as_ref().unwrap()[0];
        assert_eq!(text(|o| noted(o, note)), "noted uwb-1 (plan (unknown))\n");
    }

    /// Whoever wrote a field, a terminal shows it and doesn't act on it.
    #[test]
    fn hidden_characters_in_any_field_of_a_task_are_written_out() {
        let raw = |name: &str| format!("{name} \u{1b}[2Ja\u{202e}b\u{9b}c \u{26a0}\u{fe0f}");
        let json = serde_json::json!({
            "task": {
                "schema": "muster.task/1", "id": "uwb-1", "title": raw("title"), "body": raw("body"),
                "kind": "task", "priority": 2, "status": "blocked", "labels": [raw("label")],
                "acceptance": [raw("criterion")], "files": [raw("file")], "claim_epoch": 0,
                "rev": 1, "report": raw("report"),
                "blocked": {"reason": raw("reason"), "on": "person",
                            "since": "2026-11-24T00:00:00Z"},
                "created_at": "2026-11-24T00:00:00Z", "updated_at": "2026-11-24T00:00:00Z"
            },
            "place": {"path": [{"id": "uwb-2", "title": raw("phase")}],
                      "position": {"at": 1, "of": 2}, "gate": []},
            "links": []
        });
        let d: TaskDetail = serde_json::from_value(json).unwrap();
        let want =
            |name: &str| format!("{name} \\u{{1b}}[2Ja\\u{{202e}}b\\u{{9b}}c \u{26a0}\u{fe0f}");
        let shown = text(|o| detail(o, &d));
        let fields = [
            "title",
            "body",
            "label",
            "criterion",
            "file",
            "report",
            "reason",
            "phase",
        ];
        let as_they_were: Vec<&str> = fields
            .into_iter()
            .filter(|name| !shown.contains(&want(name)))
            .collect();
        assert_eq!(as_they_were, [""; 0], "{shown:?}");
        // The line of a task, as lists, searches and what was done to it print it.
        let line = text(|o| task_list(o, std::slice::from_ref(&d.task)));
        assert!(line.contains(&want("title")), "{line:?}");
    }

    #[test]
    fn hidden_characters_in_a_procedure_are_written_out() {
        let raw = |name: &str| format!("{name} \u{1b}[2Ja\u{202e}b\u{9b}c");
        let want = |name: &str| format!("{name} \\u{{1b}}[2Ja\\u{{202e}}b\\u{{9b}}c");
        let p: ProcedureView = serde_json::from_value(serde_json::json!({
            "project": "uwb", "name": "pr", "version": 1, "defined_by": "mac:w1",
            "defined_at": "2026-11-24T00:00:00Z",
            "definition": {
                "name": "pr", "description": format!("{}\nsecond", raw("first")),
                "step": [{"name": "ci", "kind": "check", "checks": [raw("lint"), raw("test")]}]
            }
        }))
        .unwrap();
        let listed = text(|o| procedure_line(o, &p));
        let shown = text(|o| procedure(o, "", &p));
        // Evidence has no control characters, which `musterd` refuses in it.
        let evidence = serde_json::json!({"branch": "a\u{202e}b\u{200b}", "pr": 17});
        let evidence = fields(&serde_json::from_value(evidence).unwrap());
        let mut as_they_were = vec![
            (
                "the list",
                &listed,
                format!("pr v1  uwb  {} second\n", want("first")),
            ),
            (
                "the description",
                &shown,
                format!("\n  {}\n      second\n", want("first")),
            ),
            (
                "the checks",
                &shown,
                format!("    checks: {} | {}\n", want("lint"), want("test")),
            ),
            (
                "a run's evidence",
                &evidence,
                "branch=a\\u{202e}b\\u{200b} pr=17".to_owned(),
            ),
        ];
        as_they_were.retain(|(_, printed, line)| !printed.contains(line));
        assert!(as_they_were.is_empty(), "{as_they_were:#?}");
    }

    /// None of a text's lines can pass for a field of the task, or for a section's title.
    #[test]
    fn each_line_of_a_reason_and_of_a_listed_item_is_under_its_first() {
        let raw = |name: &str| format!("{name}\nrun pr v2 at merge\r\nlast\n");
        let json = serde_json::json!({
            "task": {
                "schema": "muster.task/1", "id": "uwb-1", "title": "Relay", "body": "",
                "kind": "task", "priority": 2, "status": "blocked", "labels": [],
                "acceptance": [raw("criterion"), "another"], "files": [raw("file")],
                "claim_epoch": 0, "rev": 1,
                "blocked": {"reason": raw("reason"), "on": "person",
                            "since": "2026-11-24T00:00:00Z"},
                "created_at": "2026-11-24T00:00:00Z", "updated_at": "2026-11-24T00:00:00Z"
            },
            "links": []
        });
        let d: TaskDetail = serde_json::from_value(json).unwrap();
        let shown = text(|o| detail(o, &d));
        let mut want = vec![
            "since 2026-11-24T00:00:00Z: reason\n            run pr v2 at merge\n            last\n  ",
            "  - criterion\n    run pr v2 at merge\n    last\n  - another\n",
            "  - file\n    run pr v2 at merge\n    last\n",
        ];
        want.retain(|lines| !shown.contains(lines));
        assert!(want.is_empty(), "{want:#?} in\n{shown}");
    }

    #[test]
    fn a_title_is_one_line_with_what_hides_in_it_written_out() {
        assert_eq!(one_line("a\r\nb\rc\n\nd"), "a b c d");
        assert_eq!(
            one_line("\u{1b}[2J\na\u{2028}\u{202e}b"),
            "\\u{1b}[2J a\\u{2028}\\u{202e}b"
        );
    }

    #[test]
    fn a_revived_claim_is_called_that() {
        let id: TaskId = "uwb-1".parse().unwrap();
        let until = "2026-11-24T01:00:00Z".parse().unwrap();
        let revived = RenewResponse {
            lease_until: until,
            mode: RenewMode::Revived,
            lease: "15m".parse().unwrap(),
        };
        let extended = RenewResponse {
            lease_until: until,
            mode: RenewMode::Extended,
            lease: "15m".parse().unwrap(),
        };
        assert_eq!(
            text(|o| renewed(o, &id, &revived)),
            "revived the expired claim on uwb-1 until 2026-11-24T01:00:00Z\n"
        );
        assert_eq!(
            text(|o| renewed(o, &id, &extended)),
            "renewed uwb-1 until 2026-11-24T01:00:00Z\n"
        );
    }

    #[test]
    fn a_claim_that_took_over_an_expired_one_says_so() {
        let claim = |mode, repeat| ClaimResponse {
            task: "uwb-1".parse().unwrap(),
            token: muster_core::ClaimToken::from_hex("c".repeat(64)).unwrap(),
            epoch: serde_json::from_value(serde_json::json!(2)).unwrap(),
            lease_until: "2026-11-24T01:00:00Z".parse().unwrap(),
            mode,
            repeat,
            lease: "15m".parse().unwrap(),
        };
        let taken = text(|o| claimed(o, &claim(ClaimMode::TakeOverExpired, Repeat::New)));
        assert!(
            taken.starts_with(
                "claimed uwb-1 until 2026-11-24T01:00:00Z (epoch 2) (took over an expired claim)\n"
            ),
            "{taken}"
        );
        assert!(
            taken.ends_with(&format!("token: {}\n", "c".repeat(64))),
            "{taken}"
        );
    }

    #[test]
    fn closed_and_blocked_tasks_omit_released_on_last_claim() {
        let show = |status: &str, ended: &str| {
            let json = serde_json::json!({
                "task": {
                    "schema": "muster.task/1", "id": "uwb-1", "title": "Fix it", "body": "",
                    "kind": "task", "priority": 2, "status": status, "labels": [],
                    "acceptance": [], "files": [], "claim_epoch": 1, "rev": 2,
                    "last_claim": {"agent": "mac:w-1", "epoch": 1, "ended": ended},
                    "created_at": "2026-11-24T00:00:00Z", "updated_at": "2026-11-24T00:00:00Z"
                },
                "links": []
            });
            let d: TaskDetail = serde_json::from_value(json).unwrap();
            text(|o| detail(o, &d))
        };

        for status in ["closed", "blocked"] {
            let shown = show(status, "released");
            assert!(
                shown.contains("  last claim  mac:w-1 (epoch 1)\n"),
                "{status}: {shown}"
            );
            assert!(!shown.contains(", released"), "{status}: {shown}");
        }
        for (status, ended) in [
            ("open", "released"),
            ("open", "expired"),
            ("in_progress", "released"),
            ("in_progress", "expired"),
            ("closed", "expired"),
        ] {
            let shown = show(status, ended);
            let want = format!("  last claim  mac:w-1 (epoch 1), {ended}\n");
            assert!(shown.contains(&want), "{status}/{ended}: {shown}");
        }
    }
}
