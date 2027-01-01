//! `muster roadmap --all`: every project's roadmap, an entry each (docs/living-roadmap.md, "Every
//! project's roadmap"), with the agent that answers for it, by the rule `muster-ui` uses
//! ([`muster_core::first_responder`]).
//!
//! The list is put together here, from the projects, the agents and a summary of each roadmap, so
//! its schema is here too.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};

use jiff::{SignedDuration, Timestamp};
use muster_api::{AgentList, AgentView, ProjectView, RoadmapView};
use muster_core::{AgentId, ProjectKey, ProjectName, Watcher, is_live, is_person_or_view};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::text::{counts, drift_counts, named, no_current};
use super::{read, server_time, show_only};
use crate::commands::shared::format::one_line;
use crate::commands::shared::{self, Host, repo};
use crate::commands::{Context, Output};
use crate::error::CliError;

/// Every project's roadmap: those with somebody working or answering first, then the paused ones,
/// then those with no roadmap, each by key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoadmapList {
    /// The entries.
    pub roadmaps: Vec<RoadmapEntry>,
}

/// One project in the list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoadmapEntry {
    /// The project's readable name.
    pub name: ProjectName,
    /// The agent that answers for it; absent when no orchestrator watches it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_responder: Option<FirstResponder>,
    /// Whether no worker holds a task of it and no live agent answers for it.
    pub paused: bool,
    /// Its roadmap's summary, with no `nodes`, `unplaced` or `drift`.
    pub roadmap: RoadmapView,
}

/// The agent that answers for a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirstResponder {
    /// The agent.
    pub agent: AgentId,
    /// Its latest recorded request.
    pub last_seen: Timestamp,
    /// Whether that was within the last 10 minutes.
    pub live: bool,
}

/// The JSON Schemas of what this module prints, by name, beside `muster-api`'s own.
pub(in crate::commands) fn schemas() -> Map<String, Value> {
    let schemas = json!({
        "RoadmapList": {
            "type": "object",
            "description": "Every project's roadmap (muster roadmap --all).",
            "required": ["roadmaps"],
            "properties": {
                "roadmaps": {
                    "type": "array",
                    "description": "Those with somebody working or answering first, then the \
                                    paused ones, then those with no roadmap, each by key",
                    "items": {"$ref": "#/components/schemas/RoadmapEntry"}
                }
            }
        },
        "RoadmapEntry": {
            "type": "object",
            "description": "One project in the list.",
            "required": ["name", "paused", "roadmap"],
            "properties": {
                "name": {"type": "string", "description": "The project's readable name"},
                "first_responder": {"$ref": "#/components/schemas/FirstResponder"},
                "paused": {
                    "type": "boolean",
                    "description": "Whether no worker holds a task of it and no live agent \
                                    answers for it"
                },
                "roadmap": {"$ref": "#/components/schemas/RoadmapView"}
            }
        },
        "FirstResponder": {
            "type": "object",
            "description": "The agent that answers for a project.",
            "required": ["agent", "last_seen", "live"],
            "properties": {
                "agent": {"type": "string", "description": "The agent, machine:name"},
                "last_seen": {
                    "type": "string",
                    "format": "date-time",
                    "description": "Its latest recorded request"
                },
                "live": {
                    "type": "boolean",
                    "description": "Whether that was within the last 10 minutes"
                }
            }
        }
    });
    match schemas {
        Value::Object(schemas) => schemas,
        _ => Map::new(),
    }
}

/// Lists them. With one project there is no list to show a person, only its roadmap; `--json`
/// gives the list whatever there is, so its shape doesn't depend on that.
pub(super) fn execute(ctx: &Context, host: &mut Host<'_>) -> Result<(), CliError> {
    let projects = repo::fetch_projects(ctx, host, Timestamp::now())?;
    if let ([only], Output::Human) = (&projects[..], ctx.output) {
        return show_only(ctx, only, host);
    }
    let agents: AgentList = shared::get(ctx, "/agents", &[])?;
    let now = server_time(ctx)?;
    let summary = [("summary", "true".to_owned())];
    let roadmaps = projects
        .into_iter()
        .map(|p| Ok((read(ctx, &p.key, &summary)?, p)))
        .collect::<Result<Vec<_>, CliError>>()?;
    let list = entries(roadmaps, &agents.agents, now);
    host.emit(ctx.output, &list, |out| lines(out, &list, now))
}

/// The list, from each project with its summary.
fn entries(
    roadmaps: Vec<(RoadmapView, ProjectView)>,
    agents: &[AgentView],
    now: Timestamp,
) -> RoadmapList {
    let none = BTreeSet::new();
    let mut watchers = Vec::new();
    // The projects where a worker holds a task: an agent that is neither a person or a view nor
    // one of the watchers.
    let mut active: BTreeSet<&ProjectKey> = BTreeSet::new();
    for a in agents.iter().filter(|a| a.retired_at.is_none()) {
        if is_person_or_view(&a.kind.to_string(), &a.name) {
            continue;
        }
        let watcher = Watcher {
            agent: &a.agent,
            first_seen: a.first_seen,
            last_seen: a.last_seen,
            named: a.watching.as_ref().unwrap_or(&none),
            every: a.watching_every_project == Some(true),
        };
        if a.launcher.is_none() && (watcher.every || !watcher.named.is_empty()) {
            watchers.push(watcher);
        } else {
            active.extend(a.claims.iter().map(|task| &task.project));
        }
    }
    let seen: BTreeMap<&AgentId, Timestamp> =
        watchers.iter().map(|w| (w.agent, w.last_seen)).collect();
    let mut entries: Vec<RoadmapEntry> = roadmaps
        .into_iter()
        .map(|(roadmap, project)| {
            let first = muster_core::first_responder(watchers.iter().copied(), &project.key, now);
            let first_responder = first.and_then(|agent| {
                let last_seen = *seen.get(agent)?;
                Some(FirstResponder {
                    agent: agent.clone(),
                    last_seen,
                    live: is_live(last_seen, now),
                })
            });
            let is_answered = first_responder.as_ref().is_some_and(|r| r.live);
            RoadmapEntry {
                name: project.name,
                first_responder,
                paused: !active.contains(&project.key) || !is_answered,
                roadmap,
            }
        })
        .collect();
    entries.sort_by(|a, b| {
        let place = |e: &RoadmapEntry| (e.roadmap.root.is_none(), e.paused);
        (place(a), &a.roadmap.project).cmp(&(place(b), &b.roadmap.project))
    });
    RoadmapList { roadmaps: entries }
}

/// Two lines for each project, and one for all those with nothing open and no roadmap.
fn lines(out: &mut dyn Write, list: &RoadmapList, now: Timestamp) -> io::Result<()> {
    if list.roadmaps.is_empty() {
        return writeln!(out, "no projects");
    }
    let is_idle = |e: &&RoadmapEntry| e.roadmap.root.is_none() && e.roadmap.open == 0;
    for e in list.roadmaps.iter().filter(|e| !is_idle(e)) {
        let r = &e.roadmap;
        let title = r
            .root
            .as_ref()
            .map_or_else(|| e.name.to_string(), |root| one_line(root.title.as_str()));
        writeln!(out, "{}  {title} · {}", r.project, answers(e, now))?;
        writeln!(out, "    {}", standing(e).join(" · "))?;
    }
    let idle = list.roadmaps.iter().filter(is_idle);
    let idle: Vec<String> = idle.map(|e| e.roadmap.project.to_string()).collect();
    if !idle.is_empty() {
        writeln!(out, "no roadmap and nothing open: {}", idle.join(", "))?;
    }
    Ok(())
}

/// Who answers for a project: `mac:orch, seen 2 min ago`, `mac:orch, quiet 5 d`.
fn answers(e: &RoadmapEntry, now: Timestamp) -> String {
    match &e.first_responder {
        None => "no orchestrator".to_owned(),
        Some(r) => {
            let ago = span(now.duration_since(r.last_seen));
            if r.live {
                format!("{}, seen {ago} ago", r.agent)
            } else {
                format!("{}, quiet {ago}", r.agent)
            }
        }
    }
}

/// A time in its largest whole unit, such as `5 d`.
fn span(time: SignedDuration) -> String {
    let secs = time.as_secs().max(0);
    match secs {
        0..60 => format!("{secs} s"),
        60..3_600 => format!("{} min", secs / 60),
        3_600..172_800 => format!("{} h", secs / 3_600),
        _ => format!("{} d", secs / 86_400),
    }
}

/// An entry's second line: where the plan is, what is going on, and what comes next.
fn standing(e: &RoadmapEntry) -> Vec<String> {
    let r = &e.roadmap;
    let mut parts = Vec::new();
    match (&r.root, &r.current) {
        (None, _) => parts.push(format!("no roadmap · {} open", r.open)),
        (Some(_), None) => parts.push(no_current(r).to_owned()),
        (Some(_), Some(c)) => {
            let title = one_line(c.title.as_str());
            parts.push(format!("Phase {} of {}: {title}", c.number, r.gates));
            parts.extend(counts(&c.progress));
            if c.progress.held > 0 {
                parts.push(format!("{} of them held", c.progress.held));
            }
        }
    }
    for (count, what) in [(r.in_flight, "in flight"), (r.on_person, "on you")] {
        if count > 0 {
            parts.push(format!("{count} {what}"));
        }
    }
    if r.root.is_some() {
        let kinds = drift_counts(r);
        parts.push(if kinds.is_empty() {
            "drift 0".to_owned()
        } else {
            let all: u32 = r.drift_counts.iter().map(|d| d.count).sum();
            format!("drift {all} ({})", kinds.join(", "))
        });
    }
    if e.paused {
        parts.push("paused".to_owned());
    }
    parts.push(if r.root.is_none() {
        format!(
            "start one: muster --project {} roadmap init TITLE --adopt",
            r.project
        )
    } else if let Some(next) = r.next.first() {
        format!("next {}", named(next))
    } else {
        "nothing ready".to_owned()
    });
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: &str = "2026-12-30T12:00:00Z";

    fn now() -> Timestamp {
        NOW.parse().unwrap()
    }

    fn project(key: &str) -> ProjectView {
        serde_json::from_value(json!({
            "key": key, "name": key.to_uppercase(), "repos": [], "next_number": 1,
            "created_at": "2026-11-24T00:00:00Z"
        }))
        .unwrap()
    }

    /// A project's summary: with a root and a current phase, or with neither.
    fn summary(key: &str, has_root: bool, open: u32) -> RoadmapView {
        let mut view = json!({
            "project": key, "open": open, "in_flight": 0, "on_person": 0, "gates": 0,
            "next": [], "drift_counts": []
        });
        if has_root {
            view["root"] = json!({"id": format!("{key}-1"), "title": format!("{key}'s plan")});
            view["gates"] = json!(3);
            view["in_flight"] = json!(3);
            view["on_person"] = json!(1);
            view["current"] = json!({
                "id": format!("{key}-3"), "title": "every gateway", "number": 2,
                "state": "under_way",
                "progress": {"done": 9, "dropped": 0, "open": 9, "held": 2}
            });
            view["next"] = json!([{"id": format!("{key}-46"), "title": "Drop counters"}]);
            view["drift_counts"] = json!([
                {"kind": "unplaced", "count": 3}, {"kind": "stale", "count": 1}
            ]);
        }
        serde_json::from_value(view).unwrap()
    }

    /// An agent last seen `minutes` ago, which watches `watching` and holds `claims`.
    fn agent(name: &str, minutes: i64, watching: &[&str], claims: &[&str]) -> AgentView {
        let last = now() - SignedDuration::from_mins(minutes);
        serde_json::from_value(json!({
            "agent": format!("mac:{name}"), "machine": "mac", "name": name, "kind": "claude",
            "first_seen": "2026-11-24T00:00:00Z", "last_seen": last, "claims": claims,
            "watching": watching, "watching_every_project": false
        }))
        .unwrap()
    }

    fn listed(projects: &[(&str, bool, u32)], agents: &[AgentView]) -> RoadmapList {
        let roadmaps = projects
            .iter()
            .map(|(key, root, open)| (summary(key, *root, *open), project(key)))
            .collect();
        entries(roadmaps, agents, now())
    }

    fn keys(list: &RoadmapList) -> Vec<String> {
        let keys = list.roadmaps.iter().map(|e| e.roadmap.project.to_string());
        keys.collect()
    }

    #[test]
    fn who_works_or_answers_comes_first_then_the_paused_then_those_with_no_roadmap() {
        let agents = [
            agent("orch", 2, &["web"], &[]),
            agent("old", 9_000, &["ops"], &[]),
            // A worker in a project that only a quiet orchestrator watches.
            agent("w-1", 50, &[], &["lib-7"]),
        ];
        let projects = [
            ("app", false, 2),
            ("lib", true, 1),
            ("ml", false, 0),
            ("ops", true, 1),
            ("web", true, 1),
        ];
        let list = listed(&projects, &agents);
        assert_eq!(keys(&list), ["lib", "web", "ops", "app", "ml"]);
        let paused: Vec<bool> = list.roadmaps.iter().map(|e| e.paused).collect();
        assert_eq!(paused, [false, false, true, true, true]);
        let first = |i: usize| list.roadmaps[i].first_responder.as_ref();
        assert_eq!(first(0), None);
        assert_eq!(first(1).map(|r| r.live), Some(true));
        assert_eq!(
            first(2).map(|r| r.agent.to_string()).as_deref(),
            Some("mac:old")
        );
    }

    #[test]
    fn a_person_a_launched_agent_and_a_retired_one_never_answer_nor_work_for_a_project() {
        let mut person = agent("human", 0, &["app"], &["app-2"]);
        person.kind = muster_core::AgentKind::Human.into();
        let mut launched = agent("w-1", 0, &["app"], &[]);
        launched.launcher = Some("rex-agent".to_owned());
        let mut retired = agent("gone", 0, &["app"], &[]);
        retired.retired_at = Some(now());
        // An orchestrator's own claim is no worker's.
        let quiet = agent("orch", 11, &["app"], &["app-3"]);
        let list = listed(&[("app", true, 1)], &[person, launched, retired, quiet]);
        let entry = &list.roadmaps[0];
        let first = entry.first_responder.as_ref().unwrap();
        assert_eq!((first.agent.name(), first.live), ("orch", false));
        assert!(entry.paused);
    }

    #[test]
    fn an_entry_is_two_lines_and_the_idle_projects_share_one() {
        let agents = [
            agent("orch", 2, &["app"], &[]),
            agent("old", 7_200, &["ops"], &[]),
        ];
        let projects = [
            ("app", true, 9),
            ("lib", false, 4),
            ("ml", false, 0),
            ("ops", true, 1),
            ("zoo", false, 0),
        ];
        let list = listed(&projects, &agents);
        let mut text = Vec::new();
        lines(&mut text, &list, now()).unwrap();
        let rest = "Phase 2 of 3: every gateway · 9 done · 9 open · 2 of them held · 3 in flight \
                    · 1 on you · drift 4 (3 unplaced, 1 stale)";
        assert_eq!(
            String::from_utf8(text).unwrap(),
            format!(
                "app  app's plan · mac:orch, seen 2 min ago\n    \
                 {rest} · next app-46 Drop counters\n\
                 ops  ops's plan · mac:old, quiet 5 d\n    \
                 {rest} · paused · next ops-46 Drop counters\n\
                 lib  LIB · no orchestrator\n    \
                 no roadmap · 4 open · paused · \
                 start one: muster --project lib roadmap init TITLE --adopt\n\
                 no roadmap and nothing open: ml, zoo\n"
            )
        );
    }

    #[test]
    fn a_time_is_told_in_its_largest_whole_unit() {
        for (secs, told) in [
            (-5, "0 s"),
            (59, "59 s"),
            (60, "1 min"),
            (3_599, "59 min"),
            (3_600, "1 h"),
            (172_799, "47 h"),
            (172_800, "2 d"),
        ] {
            assert_eq!(span(SignedDuration::from_secs(secs)), told);
        }
    }
}
