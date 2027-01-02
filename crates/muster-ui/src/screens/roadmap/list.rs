//! The list of every project's roadmap, an entry each (docs/living-roadmap.md, "Every project's
//! roadmap"): where it is, who answers for it, and how true its plan still is. The projects with
//! somebody working or answering come first, then the paused ones, then those with no roadmap.

use muster_api::{ProgressView, RoadmapView};

use super::super::lines::{Line, cells};
use super::plan::{bar, kind_name, standing};
use super::{Options, Page, Row, unread};
use crate::canvas::{Pen, Plan, Target};
use crate::model::Model;
use crate::roadmaps::{Entry, entries};
use crate::snapshot::Answer;
use crate::theme::Ink;
use crate::words::counted;

/// Where the wide form's columns begin.
#[derive(Debug, Clone, Copy)]
struct Columns {
    answers: u16,
    phase: u16,
    progress: u16,
    /// How wide the bar there is, before its words.
    bar: u16,
    flight: u16,
    on_you: u16,
}

impl Columns {
    /// As the wireframe has them on its 167 columns: on a narrower pane the two counts are closer,
    /// and the rest share what is left.
    fn new(w: u16) -> Self {
        let wide = w >= 150;
        let (flight, on_you) = if wide { (41, 29) } else { (30, 19) };
        let flight = w.saturating_sub(flight);
        let progress = flight.saturating_sub((w * 38 / 167).max(26));
        Self {
            answers: progress * 28 / 88,
            phase: progress * 58 / 88,
            progress,
            bar: if wide { 15 } else { 8 },
            flight,
            on_you: w.saturating_sub(on_you),
        }
    }
}

/// A phase's counts in words, in the longest of these that fits `room`: `9 done · 2 dropped ·
/// 9 open`, `9 done · 9 open`, whose bar has the dropped, and `11/20`.
fn progress_words(p: &ProgressView, room: u16) -> String {
    let words = |parts: &[(u32, &str)]| {
        let parts = parts.iter().filter(|(n, _)| *n > 0);
        let parts: Vec<String> = parts.map(|(n, what)| format!("{n} {what}")).collect();
        parts.join(" · ")
    };
    let (done, open) = ((p.done, "done"), (p.open, "open"));
    [
        words(&[done, (p.dropped, "dropped"), open]),
        words(&[done, open]),
    ]
    .into_iter()
    .find(|words| cells(words) <= room)
    .unwrap_or_else(|| fraction(p))
}

/// How many of a phase's tasks are closed, of how many: `11/20`.
fn fraction(p: &ProgressView) -> String {
    let closed = p.done + p.dropped;
    format!("{closed}/{}", closed + p.open)
}

/// The list's lines.
pub(super) fn lines(page: &mut Page<'_, '_>, options: &Options) {
    let m = page.m;
    let n = counted(m.snapshot.projects.len(), "project");
    let how = if page.narrow {
        n
    } else {
        format!("{n} · one entry each, a click or ↵ opens it")
    };
    page.section("ROADMAPS", &how);
    if let Some((why, ink)) = unread(m.snapshot) {
        page.wrapped(0, &why, Pen::new(ink));
        // What the poll knows of each project is there all the same, but for a server with none.
        if m.snapshot.roadmaps == Some(Answer::TooOld) {
            return;
        }
    }
    if m.snapshot.projects.is_empty() {
        page.text(0, "no projects", Pen::new(Ink::Fg3));
        return;
    }
    if !page.narrow {
        columns(page);
    }
    let all = entries(m);
    let is_idle = |e: &&Entry<'_>| !e.has_roadmap() && e.open(m.snapshot) == 0;
    for entry in all.iter().filter(|e| options.expand || !is_idle(e)) {
        let lines = if page.narrow {
            narrow(m, entry, page.w)
        } else {
            wide(m, entry, page.w)
        };
        page.row(Row::Project(entry.project.key.clone()), lines);
        if page.narrow {
            page.blank();
        } else {
            page.rule();
        }
    }
    let idle = all.iter().filter(is_idle).count();
    if idle > 0 && !options.expand {
        let projects = counted(idle, "project");
        let said = format!("+ {projects} with nothing open and no roadmap  e");
        let line = Line::default().put(2, page.w, said, Pen::new(Ink::Fg3));
        page.row(Row::Rest, [line]);
    }
}

fn columns(page: &mut Page<'_, '_>) {
    let cols = Columns::new(page.w);
    let pen = Pen::new(Ink::Fg3);
    let mut line = Line::default().put(2, 10, "project", pen);
    for (at, what) in [
        (cols.answers, "answers for it"),
        (cols.phase, "current phase"),
        (cols.progress, "its progress"),
        (cols.flight, "in flight"),
        (cols.on_you, "on you"),
    ] {
        line = line.put(at, 14, what, pen);
    }
    page.push(line.right(page.w, "drift", pen));
}

/// The agent that answers for the project, how long since it was seen, and their ink.
fn answers(m: &Model<'_>, entry: &Entry<'_>) -> (String, String, Ink) {
    if !m.team.responders_known() {
        return ("not known".to_owned(), String::new(), Ink::Fg3);
    }
    let first = entry.team.and_then(|t| t.first.as_ref());
    let Some(agent) = first else {
        return ("no orchestrator".to_owned(), String::new(), Ink::Fg3);
    };
    let member = m.team.orchestrator(agent).map(|o| &o.member);
    let seen = member.and_then(|o| o.last_seen).map(|at| m.ago(at));
    let seen = seen.unwrap_or_default();
    if member.is_some_and(|o| o.live(m.now)) {
        (agent.to_string(), format!("1st, {seen}"), Ink::Agent)
    } else {
        (agent.to_string(), format!("quiet {seen}"), Ink::Fg2)
    }
}

/// The root's title, or the project's name where it has no roadmap.
fn title(entry: &Entry<'_>) -> String {
    let root = entry.view().and_then(|v| v.root.as_ref());
    root.map_or_else(
        || entry.project.name.to_string(),
        |root| root.title.as_str().to_owned(),
    )
}

/// What comes next, after what is wrong with what was read and that the project is paused; or the
/// command that makes a roadmap.
fn second(entry: &Entry<'_>, view: Option<&RoadmapView>) -> (String, Ink) {
    if let Some(why) = entry.read.and_then(|r| r.failure.as_ref()) {
        return (format!("▲ not read: {why}"), Ink::Warn);
    }
    let Some(view) = view else {
        return ("not read yet".to_owned(), Ink::Fg3);
    };
    if view.root.is_none() {
        let key = &entry.project.key;
        let start = format!("muster roadmap init TITLE --adopt --project {key}");
        return (start, Ink::Fg3);
    }
    let mut words = Vec::new();
    if view.truncated {
        words.push("▲ cut: a count may be off".to_owned());
    }
    if entry.paused() {
        words.push("paused".to_owned());
    }
    words.push(view.next.first().map_or_else(
        || "nothing ready".to_owned(),
        |next| format!("next {} {}", next.id, next.title.as_str()),
    ));
    let ink = if view.truncated { Ink::Warn } else { Ink::Fg3 };
    (words.join(" · "), ink)
}

/// How much drift there is, and how much of each kind.
fn drift(view: &RoadmapView) -> (u32, String) {
    let n = view.drift_counts.iter().map(|d| d.count).sum();
    let kinds: Vec<String> = view
        .drift_counts
        .iter()
        .map(|d| format!("{} {}", d.count, kind_name(&d.kind)))
        .collect();
    (n, kinds.join(" · "))
}

fn wide(m: &Model<'_>, entry: &Entry<'_>, w: u16) -> Vec<Line> {
    let cols = Columns::new(w);
    let key = &entry.project.key;
    let view = entry.view().filter(|v| v.root.is_some());
    let has = entry.has_roadmap();
    let ink = if has { Ink::Fg } else { Ink::Fg2 };
    let (first, seen, answer_ink) = answers(m, entry);
    let between = |from: u16, to: u16| to.saturating_sub(from + 1);
    let mut one = Line::default()
        .put(0, 1, "▸", Pen::new(Ink::Fg3))
        .put(2, 16, key.to_string(), Pen::bold(ink))
        .then(
            cols.answers.saturating_sub(1),
            format!(" {}", title(entry)),
            Pen::new(ink),
        )
        .put(
            cols.answers,
            between(cols.answers, cols.phase),
            first,
            Pen::new(answer_ink),
        );
    let room = between(cols.phase, cols.progress);
    let phase = match (has, view) {
        (false, _) => "no roadmap".to_owned(),
        (true, Some(view)) => standing(view),
        (true, None) => "not read yet".to_owned(),
    };
    one = one.put(cols.phase, room, phase, Pen::new(ink));
    let mut two = Line::default().put(
        cols.answers,
        between(cols.answers, cols.phase),
        seen,
        Pen::new(Ink::Fg3),
    );
    let open = || counted(entry.open(m.snapshot), "open task");
    let current = view.and_then(|v| v.current.as_ref());
    let under = match (has, current) {
        (false, _) => open(),
        (true, Some(current)) => current.title.as_str().to_owned(),
        (true, None) => String::new(),
    };
    two = two.put(cols.phase, room, under, Pen::new(Ink::Fg2));
    if let Some(current) = current {
        let p = &current.progress;
        let at = cols.progress + cols.bar + 1;
        let room = between(at, cols.flight);
        let words = progress_words(p, room);
        one = one.mark(cols.progress, cols.bar, bar(p));
        one = one.put(at, room, words, Pen::new(Ink::Fg2));
    }
    let (said, said_ink) = second(entry, entry.view());
    let mut kinds = String::new();
    if let Some(view) = view {
        if view.in_flight > 0 {
            let flight = format!("◑ {}", view.in_flight);
            one = one.put(cols.flight, 8, flight, Pen::bold(Ink::Fg));
        }
        if view.on_person > 0 {
            one = one
                .put(
                    cols.on_you,
                    8,
                    format!("◆ {}", view.on_person),
                    Pen::bold(Ink::You),
                )
                .hot(Target::Plan(Plan::OnYou(key.clone())));
        }
        let (n, by_kind) = drift(view);
        let ink = if n > 0 { Ink::Fg } else { Ink::Fg3 };
        // Its words below open it too, and are more to click on.
        let at = w.saturating_sub(6);
        let words = format!("{n:>6}");
        one = one.put(at, 6, words, Pen::new(ink));
        if n > 0 {
            one = one.hot(Target::Plan(Plan::Drift(key.clone())));
        }
        kinds = by_kind;
    }
    // What comes next goes before the kinds of drift, whose count is above them.
    if w < cols.progress + cells(&said).min(40) + cells(&kinds) + 1 {
        kinds.clear();
    }
    let to = w.saturating_sub(cells(&kinds) + 1);
    two = two.put(
        cols.progress,
        to.saturating_sub(cols.progress),
        said,
        Pen::new(said_ink),
    );
    if !kinds.is_empty() {
        two = two
            .put(to + 1, cells(&kinds), kinds, Pen::new(Ink::Fg3))
            .hot(Target::Plan(Plan::Drift(key.clone())));
    }
    vec![one, two]
}

fn narrow(m: &Model<'_>, entry: &Entry<'_>, w: u16) -> Vec<Line> {
    let key = &entry.project.key;
    let view = entry.view().filter(|v| v.root.is_some());
    let has = entry.has_roadmap();
    let ink = if has { Ink::Fg } else { Ink::Fg2 };
    let words = match (has, view) {
        (false, _) => "no roadmap".to_owned(),
        (true, Some(view)) => standing(view),
        (true, None) => "not read yet".to_owned(),
    };
    let mut one = Line::default()
        .put(0, 1, "▸", Pen::new(Ink::Fg3))
        .put(2, 12, key.to_string(), Pen::bold(ink))
        .then(w, format!("  {words}"), Pen::new(ink));
    let current = view.and_then(|v| v.current.as_ref());
    let count = current.map_or_else(String::new, |c| fraction(&c.progress));
    one = one.right(w, count.clone(), Pen::new(Ink::Fg2));
    if let Some(view) = view.filter(|v| v.on_person > 0) {
        let asks = format!("◆ {}", view.on_person);
        let at = w.saturating_sub(cells(&count) + cells(&asks) + 2);
        one = one
            .put(at, cells(&asks), asks, Pen::bold(Ink::You))
            .hot(Target::Plan(Plan::OnYou(key.clone())));
    }
    let (first, seen, answer_ink) = answers(m, entry);
    let mut end = Vec::new();
    match view {
        None if has => {}
        None => end.push(format!("{} open", entry.open(m.snapshot))),
        Some(view) => {
            if entry.paused() {
                end.push("paused".to_owned());
            } else if view.in_flight > 0 {
                end.push(format!("{} in flight", view.in_flight));
            }
            end.push(format!("drift {}", drift(view).0));
            end.extend(view.truncated.then(|| "▲ cut".to_owned()));
        }
    }
    let end = end.join(" · ");
    let to = w.saturating_sub(cells(&end) + 1);
    let who = if seen.starts_with("quiet") {
        format!("{first} {seen}")
    } else {
        first
    };
    let mut two = Line::default()
        .put(4, to.saturating_sub(4), who, Pen::new(answer_ink))
        .right(w, end, Pen::new(Ink::Fg3));
    if view.is_some_and(|v| !v.drift_counts.is_empty()) {
        two = two.hot(Target::Plan(Plan::Drift(key.clone())));
    }
    let mut lines = vec![one, two];
    if let Some(why) = entry.read.and_then(|r| r.failure.as_ref()) {
        let said = format!("▲ not read: {why}");
        lines.push(Line::default().put(4, w.saturating_sub(4), said, Pen::new(Ink::Warn)));
    }
    lines
}
