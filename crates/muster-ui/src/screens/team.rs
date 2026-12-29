//! What the overview and the Agents tab both say of the team, worked out in one place
//! so they can't disagree (docs/ui/DESIGN.md, section 12): the attention line and whom
//! it names, how lately an orchestrator was seen, a project's warning and the paused
//! projects.

use jiff::Timestamp;
use muster_core::{AgentId, ProjectKey, TaskId};

use super::{chip, health_spans, idle_words, responder_words};
use crate::canvas::{Canvas, Pen, width};
use crate::model::{Member, Model, Orchestrator, ProjectTeam, Yours};
use crate::theme::Ink;
use crate::words::counted;

/// Teal while the orchestrator was seen lately, gray once quiet.
pub(super) fn ink(m: &Model<'_>, o: &Orchestrator) -> Ink {
    if o.member.live(m.now) {
        Ink::Agent
    } else {
        Ink::Fg2
    }
}

/// The projects an orchestrator's line names on the overview: those it is first
/// responder for; with none of them, those it watches where another answers first,
/// marked `2nd` (`true`), as the tab's chips are; with neither, `none`.
pub(super) fn answers(o: &Orchestrator) -> (bool, Vec<String>) {
    let words = |keys: &[ProjectKey]| keys.iter().map(ToString::to_string).collect();
    match (o.first.is_empty(), o.second.is_empty()) {
        (false, _) => (false, words(&o.first)),
        (true, false) => (true, words(&o.second)),
        (true, true) => (false, vec!["none".to_owned()]),
    }
}

/// The questions that wait on an agent, on the tasks `asked`, in the longest of these wordings
/// that fits `room` cells, the last whatever the room: `◇ 2 questions: app-7, app-9`,
/// `◇ 2 questions`, `◇ 2`.
pub(super) fn asked_words(asked: &[TaskId], room: u16) -> String {
    let mut tasks: Vec<String> = asked.iter().map(ToString::to_string).collect();
    tasks.dedup();
    let n = counted(asked.len(), "question");
    [format!("◇ {n}: {}", tasks.join(", ")), format!("◇ {n}")]
        .into_iter()
        .find(|words| cells(words) <= room)
        .unwrap_or_else(|| format!("◇ {}", asked.len()))
}

/// The first responder that an overview with one band names, as [`responder_words`] does.
pub(super) fn named_first<'m>(m: &'m Model<'_>) -> Option<&'m AgentId> {
    let only = m.team.only().map(|o| &o.member);
    if let Some(member) = only.filter(|member| member.last_seen.is_some()) {
        return Some(&member.agent);
    }
    match &m.crew {
        Yours::Known(crew) => crew.first_responder.as_ref().map(|r| &r.agent),
        _ => None,
    }
}

/// How long ago it was seen, in an overview line's words: `1m`, or `quiet 12m`.
pub(super) fn age(m: &Model<'_>, member: &Member) -> String {
    match member.last_seen {
        Some(at) if member.live(m.now) => m.ago(at),
        Some(at) => format!("quiet {}", m.ago(at)),
        None => String::new(),
    }
}

/// `active 1m ago`, or `quiet 3 d`.
pub(super) fn activity(m: &Model<'_>, member: &Member) -> String {
    match member.last_seen {
        Some(at) if member.live(m.now) => format!("active {} ago", m.ago(at)),
        Some(at) => format!("quiet {}", m.ago(at)),
        None => "not recorded".to_owned(),
    }
}

/// A clock time today, else the date.
pub(super) fn when(m: &Model<'_>, at: Timestamp) -> String {
    let day = |t: Timestamp| t.to_zoned_datetime(m.tz.clone()).date();
    if day(at) == day(m.now) {
        m.clock(at)
    } else {
        at.to_zoned_datetime(m.tz.clone())
            .strftime("%b %-d")
            .to_string()
    }
}

/// What the receipt warns of a project with active work that no live orchestrator
/// answers for ([`crate::model::Team::uncovered`]).
pub(super) fn warning(m: &Model<'_>, p: &ProjectTeam, first: Option<&Orchestrator>) -> String {
    match first {
        None => format!("{}: no first responder", p.key),
        Some(o) => format!(
            "{}: first responder quiet {}",
            p.key,
            o.member.last_seen.map_or_else(String::new, |at| m.ago(at))
        ),
    }
}

/// The paused projects with anything of theirs to list.
pub(super) fn paused<'m>(m: &'m Model<'_>) -> Vec<&'m ProjectTeam> {
    m.team
        .projects
        .iter()
        .filter(|p| p.paused && p.listed())
        .collect()
}

/// A paused project's first responder and when it was seen last.
pub(super) fn first_seen_last(m: &Model<'_>, p: &ProjectTeam) -> Option<(AgentId, Timestamp)> {
    p.first
        .as_ref()
        .and_then(|a| m.team.orchestrator(a))
        .and_then(|o| Some((o.member.agent.clone(), o.member.last_seen?)))
}

/// `uwb · 2 ready · 1st quiet since Dec 9`, one such run per paused project, with
/// `quiet` for "1st quiet".
pub(super) fn paused_words(m: &Model<'_>, paused: &[&ProjectTeam], quiet: &str) -> String {
    paused
        .iter()
        .map(|p| {
            let first = first_seen_last(m, p).map_or_else(
                || "1st none".to_owned(),
                |(_, at)| format!("{quiet} since {}", when(m, at)),
            );
            let ready = m.ready_in(&p.key, p.ready);
            let ready = ready.as_deref().unwrap_or("0");
            format!("{} · {ready} ready · {first}", p.key)
        })
        .collect::<Vec<_>>()
        .join("   ")
}

/// How an attention line's counts are drawn; each form of a list is shorter than the
/// one before it.
struct Form {
    /// Between two counts, and before `+N`.
    gap: &'static str,
    /// Between the health and the label.
    before: &'static str,
    label: &'static str,
    /// Whether the blocked say how many of them are on you, which the chip covers.
    on_you: bool,
    /// Whether the overview's line counts the claimed, the deferred and the closed
    /// today, which its board says too.
    history: bool,
}

const fn form(gap: &'static str, before: &'static str, label: &'static str) -> Form {
    Form {
        gap,
        before,
        label,
        on_you: true,
        history: true,
    }
}

const WHOLE: Form = form("   ", "    ", "1st responder ");
const CLOSE: Form = form(" ", "  ", "1st ");
const CLOSER: Form = form(" ", " ", "1st ");
const UNCOVERED_BY_CHIP: Form = Form {
    on_you: false,
    ..form(" ", " ", "1st ")
};
const BARE: Form = Form {
    on_you: false,
    history: false,
    ..form(" ", " ", "1st ")
};

/// The tab's forms; the first is only for a pane of 130 columns or more.
const TAB: [Form; 4] = [WHOLE, CLOSE, CLOSER, UNCOVERED_BY_CHIP];

/// The overview's forms: as the tab's, and last without what the board says too.
const OVERVIEW: [Form; 5] = [WHOLE, CLOSE, CLOSER, UNCOVERED_BY_CHIP, BARE];

/// The Agents tab's counts, between the chip and the name.
fn tab_counts(m: &Model<'_>, form: &Form) -> Vec<(String, Pen)> {
    let k = m.counts;
    let gap = form.gap;
    let (idle, idle_pen) = idle(m);
    let mut spans = vec![
        (format!("{} working", k.working), Pen::new(Ink::Fg)),
        (format!("{gap}idle "), Pen::new(Ink::Fg2)),
        (idle, idle_pen),
        (format!("{gap}ready "), Pen::new(Ink::Fg2)),
        (m.ready(), Pen::new(Ink::Fg)),
        (format!("{gap}blocked "), Pen::new(Ink::Fg2)),
        (k.blocked.to_string(), Pen::new(Ink::Fg)),
        (on_you(m, form), Pen::new(Ink::You)),
    ];
    spans.extend(end_of_counts(m, form));
    spans
}

/// The overview's counts, which the graph and the details show too.
fn overview_counts(m: &Model<'_>, form: &Form) -> Vec<(String, Pen)> {
    let k = m.counts;
    let gap = form.gap;
    let said = |label: &str, n: String| {
        [
            (format!("{gap}{label} "), Pen::new(Ink::Fg2)),
            (n, Pen::new(Ink::Fg)),
        ]
    };
    let count = |label: &str, n: usize| said(label, n.to_string());
    let mut spans = vec![(format!("{} working", k.working), Pen::new(Ink::Fg))];
    spans.extend(said("ready", m.ready()));
    if form.history {
        spans.extend(count("claimed", k.claimed));
    }
    spans.extend(count("blocked", k.blocked));
    spans.push((on_you(m, form), Pen::new(Ink::You)));
    if form.history {
        spans.extend(count("deferred", k.deferred));
        spans.extend(count("closed today", k.closed_today));
    }
    spans.extend(end_of_counts(m, form));
    spans
}

/// `(1 on you)` after the blocked, where the form says it.
fn on_you(m: &Model<'_>, form: &Form) -> String {
    if form.on_you && m.counts.blocked_on_you > 0 {
        format!(" ({} on you)", m.counts.blocked_on_you)
    } else {
        String::new()
    }
}

/// The health, and the label before the name.
fn end_of_counts(m: &Model<'_>, form: &Form) -> Vec<(String, Pen)> {
    let mut spans = vec![(format!("{}health ", form.gap), Pen::new(Ink::Fg2))];
    spans.extend(health_spans(m));
    spans.push((form.before.to_owned(), Pen::new(Ink::Fg2)));
    spans.push((form.label.to_owned(), Pen::new(Ink::Fg2)));
    spans
}

/// The idle workers as the overview counts and words them, in a short line's pen.
pub(super) fn idle(m: &Model<'_>) -> (String, Pen) {
    let (words, ink) = idle_words(m, true);
    let ink = match m.crew {
        Yours::Known(_) => Ink::Fg,
        _ => ink,
    };
    (words, Pen::new(ink))
}

/// Who the attention line names, and what follows the name.
struct Named {
    who: String,
    ink: Ink,
    /// The project the named one answers for, said only where it all fits.
    project: Option<ProjectKey>,
    /// The other current orchestrators, counted after the name.
    others: usize,
    /// How long ago it was seen, when there are no others to count.
    age: String,
}

impl Named {
    fn alone(who: String, ink: Ink, age: String) -> Self {
        Self {
            who,
            ink,
            project: None,
            others: 0,
            age,
        }
    }

    /// What follows the name in a form of `gap`.
    fn after(&self, gap: &str) -> String {
        if self.others > 0 {
            format!("{gap}+{}", self.others)
        } else {
            self.age.clone()
        }
    }
}

/// Who answers for what needs you, as the attention line names it.
fn named(m: &Model<'_>) -> Named {
    // Where who is 1st isn't known, the overview's words for it.
    if !m.team.responders_known() {
        let (words, ink) = responder_words(m, true);
        return Named::alone(words, ink, String::new());
    }
    let current: Vec<&Orchestrator> = m.team.current().collect();
    if current.is_empty() {
        return none_current(m);
    }
    let (named, project) = answering(m, &current);
    let live = named.member.live(m.now);
    let ink = if live { Ink::Agent } else { Ink::Fg2 };
    let who = named.member.agent.to_string();
    let others = current.len() - 1;
    // With one orchestrator alone there is no other to tell it from, so no project is
    // said: how long ago it was seen is, as the overview says it.
    if others == 0 {
        let quiet = if live { "" } else { "quiet " };
        let age = named.member.last_seen;
        let age = age.map_or_else(String::new, |at| format!(" · {quiet}{}", m.ago(at)));
        return Named::alone(who, ink, age);
    }
    Named {
        who,
        ink,
        project,
        others,
        age: String::new(),
    }
}

/// The attention line of the Agents tab.
pub(super) fn tab_line(m: &Model<'_>, c: &mut Canvas) {
    let forms = &TAB[usize::from(c.width() < 130)..];
    line(m, c, forms, tab_counts);
}

/// The attention line of the overview and of the screens that share it.
pub(super) fn overview_line(m: &Model<'_>, c: &mut Canvas) {
    line(m, c, &OVERVIEW, overview_counts);
}

/// The counts, and who answers for what needs you, on a screen's second row.
///
/// Where it doesn't all fit, the name is the last thing cut: `for <project>` goes
/// first, then the gaps close, then `(N on you)` goes, then the counts the board says
/// too, then the age.
fn line(
    m: &Model<'_>,
    c: &mut Canvas,
    forms: &[Form],
    counts: fn(&Model<'_>, &Form) -> Vec<(String, Pen)>,
) {
    let x = chip(m, c, 1, 1) + 3;
    let named = named(m);
    let width = c.width();
    let room = |form: &Form| {
        let taken: u16 = counts(m, form).iter().map(|(t, _)| cells(t)).sum();
        width.saturating_sub(x + taken + 1)
    };
    let Some(shortest) = forms.last() else {
        return;
    };
    // The longest form that holds the name whole, with what follows it or without.
    let holds = |after: bool| {
        forms.iter().find(|f| {
            let after = if after {
                named.after(f.gap)
            } else {
                String::new()
            };
            room(f) >= cells(&named.who) + cells(&after)
        })
    };
    let (form, after) = if let Some(form) = holds(true) {
        (form, named.after(form.gap))
    } else if named.others > 0 {
        // The count of the others stays, and the name is cut before it.
        (shortest, named.after(shortest.gap))
    } else {
        (holds(false).unwrap_or(shortest), String::new())
    };
    let room = room(form);
    let project = named
        .project
        .as_ref()
        .map(|p| format!(" for {p}"))
        .filter(|p| cells(&named.who) + cells(p) + cells(&after) <= room);

    let mut x = x;
    for (text, pen) in counts(m, form) {
        x = c.text(x, 1, &text, pen);
    }
    let x = c.text_in(
        x,
        1,
        &named.who,
        room.saturating_sub(cells(&after)),
        Pen::new(named.ink),
    );
    let x = project.map_or(x, |p| c.text(x, 1, &p, Pen::new(Ink::Fg2)));
    let after_ink = if named.others > 0 {
        Ink::Fg3
    } else {
        named.ink
    };
    c.text(x, 1, &after, Pen::new(after_ink));
}

/// With no current orchestrator there is none to name: how long since any was seen.
fn none_current(m: &Model<'_>) -> Named {
    let seen = m.team.orchestrators.iter();
    let last = seen.filter_map(|o| o.member.last_seen).max();
    let age = last.map_or_else(String::new, |at| format!(" · quiet {}", m.ago(at)));
    Named::alone("none current".to_owned(), Ink::Fg3, age)
}

/// Of the current orchestrators, the one the attention line names: the first
/// responder of the project of the top item that needs you, else the one seen last.
pub(super) fn answering<'o>(
    m: &Model<'_>,
    current: &[&'o Orchestrator],
) -> (&'o Orchestrator, Option<ProjectKey>) {
    let top = m.needs_you.first().and_then(|n| {
        let project = &n.id.project;
        let first = m
            .team
            .projects
            .iter()
            .find(|p| p.key == *project)?
            .first
            .as_ref()?;
        let named = current.iter().find(|o| o.member.agent == *first)?;
        Some((*named, Some(project.clone())))
    });
    top.unwrap_or_else(|| {
        let mut latest = current[0];
        for o in current {
            if o.member.last_seen > latest.member.last_seen {
                latest = o;
            }
        }
        (latest, None)
    })
}

fn cells(text: &str) -> u16 {
    u16::try_from(width(text)).unwrap_or(u16::MAX)
}
