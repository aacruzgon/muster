//! Each definition, and each task's run, the round it serves and its decisions, against what
//! they name and against the task's events (docs/procedures.md, "Export, import and restore").
//!
//! - **A definition** reads as one, keeps `define`'s rules, and is the one its record is named
//!   for. [`super::runs`] checks that every run names one that exists.
//! - **`serves`** points at a task, and a run's **`awaits`** at a task that serves its current
//!   round. [`super::runs`] checks that a live run at a `task` step has one.
//! - **A run** stands (`step`, `round`, `ended`) where the task's newest procedure event says,
//!   and **its decisions** are those its newest decision event records, by number and whether
//!   each is answered. Every change of either writes such an event with all of it in `after`,
//!   an import writes one for what it brings, and the archive keeps the newest of each set, so
//!   this holds however old the task is. A task that lost its run or its decisions and kept
//!   the event is caught too.
//!
//! What is large (a run's evidence and report, a question's text) isn't read. All the tasks are
//! walked for those with a run, decisions or an event of either ([`super::pages`]), and these are
//! read [`PAGE`] at a time, each with its two events, which SurrealDB seeks through `event_task`.
//! Every task is named in the query's text for that: 4.0.1 seeks the index for a literal
//! `task = task:['uwb', 1]`, and scans the whole of `event` for each row of a subquery that says
//! `task = $parent.id` (measured: 1 ms against 11 ms at 5,000 events, and growing with them).

use std::collections::{HashMap, HashSet};

use muster_core::{EventVerb, ProcedureDef, TaskId};
use serde_json::{Value, json};

use super::pages::{Pages, Range, TASKS, array};
use super::{Failing, Finding, VerifyError, failing, first};
use crate::admin::sql::Sql;

/// The tables the check reads. It is skipped when one is missing, which is a finding itself.
pub(super) const TABLES: [&str; 3] = ["task", "event", "procedure"];

/// How many tasks one query reads with their events. Each takes about 700 bytes of the query, three
/// index seeks and up to 2 KB of the answer.
const PAGE: usize = 100;

/// How a definition, a run or a task's decisions disagree with the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcedureGap {
    /// A definition that doesn't read as one, or isn't the one its record is named for.
    Definition,
    /// A task that serves one that doesn't exist.
    Serves,
    /// A run that awaits a task which doesn't exist, or doesn't serve its current round.
    Awaits,
    /// A live run at a `task` step that awaits no task ([`super::runs`] finds it, reading each
    /// step's kind).
    Unawaited,
    /// A run that isn't where the task's newest procedure event left it, or has none.
    Run,
    /// Decisions that aren't those the task's newest decision event records, or have none.
    Decisions,
}

impl ProcedureGap {
    /// What is wrong, as a finding says it.
    pub(super) const fn describe(self) -> &'static str {
        match self {
            Self::Definition => {
                "procedure: a definition that doesn't read as one, breaks a rule or isn't the \
                 one its record is named for"
            }
            Self::Serves => "task: serves a task that doesn't exist",
            Self::Awaits => "task: awaits a task that doesn't exist or doesn't serve its run",
            Self::Unawaited => "task: a live run at a task step that awaits no task",
            Self::Run => {
                "task: step, round or ended other than its newest procedure event records, as \
                 in a torn export"
            }
            Self::Decisions => {
                "task: decisions other than its newest decision event records, as in a torn \
                 export"
            }
        }
    }
}

/// The records found to have one gap.
pub(super) struct Found {
    gap: ProcedureGap,
    failing: Failing,
}

impl Found {
    pub(super) const fn new(gap: ProcedureGap) -> Self {
        Self {
            gap,
            failing: Failing::none(),
        }
    }

    pub(super) fn add(&mut self, sample: impl FnOnce() -> String) {
        self.failing.add(sample);
    }

    pub(super) fn finding(self) -> Option<Finding> {
        let Self { gap, failing } = self;
        (failing.count > 0).then_some(Finding::Procedure { gap, failing })
    }
}

/// One finding for each way they disagree.
pub(super) async fn check(sql: &Sql) -> Result<Vec<Finding>, VerifyError> {
    let mut findings = vec![definitions(sql).await?.finding()];
    let dangling = "type::is_record(serves.task) AND !record::exists(serves.task)";
    let serves = failing(sql, "task", dangling).await?;
    findings.push(serves.map(|failing| Finding::Procedure {
        gap: ProcedureGap::Serves,
        failing,
    }));
    let mut awaits = Found::new(ProcedureGap::Awaits);
    let mut runs = Found::new(ProcedureGap::Run);
    let mut decisions = Found::new(ProcedureGap::Decisions);
    let mut pages = Pages::new("task", HELD, TASKS);
    while let Some(walked) = pages.next(sql).await? {
        for page in with_either(sql, &walked).await?.chunks(PAGE) {
            let rows = standing(sql, page).await?;
            check_awaited(sql, &rows, &mut awaits).await?;
            for row in &rows {
                let id = text(row, "id").ok_or(VerifyError::Answer)?;
                if !run_stands(row) {
                    runs.add(|| run_sample(id, row));
                }
                if !decisions_stand(row) {
                    decisions.add(|| id.to_owned());
                }
            }
        }
    }
    findings.extend([awaits.finding(), runs.finding(), decisions.finding()]);
    Ok(findings.into_iter().flatten().collect())
}

/// Whether a definition's record is the one it is named for.
const DEFINITION: &str = "name, definition, type::is_record(project) AND \
    id = type::record('procedure', [record::id(project), name, version]) AS named";

/// Reads every definition, one to an answer: one may be as large as a request.
async fn definitions(sql: &Sql) -> Result<Found, VerifyError> {
    let mut found = Found::new(ProcedureGap::Definition);
    let mut pages = Pages::new("procedure", DEFINITION, 1);
    while let Some(rows) = pages.next(sql).await? {
        for row in &rows {
            let id = text(row, "id").ok_or(VerifyError::Answer)?;
            let read = field(row, "definition").clone();
            let sound = serde_json::from_value::<ProcedureDef>(read).is_ok_and(|definition| {
                definition.validate().is_ok() && Some(&*definition.name) == text(row, "name")
            }) && row.get("named") == Some(&Value::Bool(true));
            if !sound {
                found.add(|| id.to_owned());
            }
        }
    }
    Ok(found)
}

/// `['a', 'b']`: the verbs `records` picks.
fn verbs(records: impl Fn(EventVerb) -> bool) -> String {
    let verbs = EventVerb::ALL.into_iter().filter(|verb| records(*verb));
    let verbs: Vec<String> = verbs.map(|verb| format!("'{}'", verb.as_str())).collect();
    format!("[{}]", verbs.join(", "))
}

/// Whether a task has a run or decisions.
const HELD: &str = "(type::is_object(procedure) OR type::is_array(decisions)) AS held";

/// Those of a page of tasks that have a run, decisions or an event of either, in its order.
async fn with_either(sql: &Sql, page: &[Value]) -> Result<Vec<String>, VerifyError> {
    let query = format!(
        "SELECT task FROM event WHERE {} AND verb IN {} GROUP BY task",
        Range::of(page)?.holds("task"),
        verbs(|verb| verb.records_run() || verb.records_decisions())
    );
    let recorded = first(sql, &query).await?;
    let recorded: HashSet<&str> = array(&recorded)?
        .iter()
        .filter_map(|row| text(row, "task"))
        .collect();
    let ids = page.iter().filter_map(|row| {
        let id = text(row, "id")?;
        let held = field(row, "held") == &Value::Bool(true);
        (held || recorded.contains(id)).then(|| id.to_owned())
    });
    Ok(ids.collect())
}

/// Where each of `page` stands, and what its newest event of each set records: the fields that
/// [`run_stands`] and [`decisions_stand`] read. A task that doesn't exist has no row.
async fn standing(sql: &Sql, page: &[String]) -> Result<Vec<Value>, VerifyError> {
    let results = sql.query(&standing_query(page)).await?;
    let [tasks, events] = results.as_slice() else {
        return Err(VerifyError::Answer);
    };
    let events: HashMap<&str, &Value> = array(events)?
        .iter()
        .filter_map(|of| Some((text(of, "id")?, of)))
        .collect();
    array(tasks)?
        .iter()
        .map(|task| {
            let of = text(task, "id").and_then(|id| events.get(id));
            let mut row = task.clone();
            for key in ["has_events", "run_event", "decision_event"] {
                row[key] = field(of.ok_or(VerifyError::Answer)?, key).clone();
            }
            Ok(row)
        })
        .collect()
}

/// The tasks' own fields, then their events, each task's found by its id as a literal.
fn standing_query(page: &[String]) -> String {
    let (run, decisions) = (
        verbs(EventVerb::records_run),
        verbs(EventVerb::records_decisions),
    );
    let events = page.iter().map(|id| {
        let newest = |fields: &str, verbs: &str| {
            format!(
                "(SELECT task_rev, task_seq, verb, {fields} FROM event WHERE task = {id} \
                 AND verb IN {verbs} ORDER BY task_rev DESC, task_seq DESC LIMIT 1)[0]"
            )
        };
        format!(
            "{{ id: {id}, has_events: (SELECT VALUE id FROM event WHERE task = {id} LIMIT 1) != [], \
             run_event: {}, decision_event: {} }}",
            newest(
                "after.step AS step, after.round AS round, after.ended AS ended",
                &run
            ),
            newest("after.decisions AS decisions", &decisions)
        )
    });
    format!(
        "SELECT id, type::is_object(procedure) AS follows, procedure.step AS step, \
         procedure.round AS round, procedure.ended AS ended, procedure.awaits AS awaits, \
         decisions.n AS numbers, decisions[WHERE answer != NONE].n AS answered FROM {}; \
         RETURN [{}];",
        page.join(", "),
        events.collect::<Vec<_>>().join(", ")
    )
}

fn text<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row.get(key)?.as_str()
}

/// A field, with an absent one and `null` alike.
fn field<'a>(row: &'a Value, key: &str) -> &'a Value {
    row.get(key).unwrap_or(&Value::Null)
}

/// Whether the task has any event. One with none is the history check's finding.
fn has_events(row: &Value) -> bool {
    field(row, "has_events") == &Value::Bool(true)
}

/// Whether the task's run stands where its newest procedure event says, or it has neither.
fn run_stands(row: &Value) -> bool {
    let event = field(row, "run_event");
    match (field(row, "follows") == &Value::Bool(true), event) {
        (false, event) => event.is_null(),
        (true, Value::Null) => !has_events(row),
        (true, event) => ["step", "round", "ended"]
            .into_iter()
            .all(|key| field(row, key) == field(event, key)),
    }
}

/// Whether the task's decisions are those its newest decision event records, or it has neither.
fn decisions_stand(row: &Value) -> bool {
    let answered = field(row, "answered").as_array();
    let held: Vec<Value> = field(row, "numbers")
        .as_array()
        .into_iter()
        .flatten()
        .map(|n| json!({"n": n, "answered": answered.is_some_and(|ns| ns.contains(n))}))
        .collect();
    match field(row, "decision_event") {
        Value::Null => held.is_empty() || !has_events(row),
        event => field(event, "decisions") == &Value::Array(held),
    }
}

/// How a finding names a run: where it stands, and what its newest event records.
fn run_sample(id: &str, row: &Value) -> String {
    let at = |of: &Value| {
        let step = text(of, "step").unwrap_or("no step");
        let ended = text(of, "ended").map_or_else(String::new, |end| format!(", {end}"));
        format!("{step} round {}{ended}", field(of, "round"))
    };
    let run = if field(row, "follows") == &Value::Bool(true) {
        at(row)
    } else {
        "no run".to_owned()
    };
    match field(row, "run_event") {
        Value::Null => format!("{id} ({run}; no procedure event)"),
        event => format!(
            "{id} ({run}; its {} event at rev {}: {})",
            text(event, "verb").unwrap_or("procedure"),
            field(event, "task_rev"),
            at(event)
        ),
    }
}

/// Checks each awaited task of `rows`: it exists, and serves the round its run is at.
async fn check_awaited(sql: &Sql, rows: &[Value], found: &mut Found) -> Result<(), VerifyError> {
    // An `awaits` that isn't a task's id is a run that doesn't read as one.
    let awaited: Vec<(&Value, String)> = rows
        .iter()
        .filter_map(|row| {
            let id: TaskId = text(row, "awaits")?.parse().ok()?;
            Some((row, format!("task:['{}', {}]", id.project, id.number)))
        })
        .collect();
    if awaited.is_empty() {
        return Ok(());
    }
    let ids: Vec<&str> = awaited.iter().map(|(_, id)| id.as_str()).collect();
    let query = format!("SELECT id, serves FROM {}", ids.join(", "));
    let answer = first(sql, &query).await?;
    let found_serving: HashMap<&str, &Value> = array(&answer)?
        .iter()
        .filter_map(|row| Some((text(row, "id")?, field(row, "serves"))))
        .collect();
    for (row, id) in &awaited {
        let sound = found_serving.get(id.as_str()).is_some_and(|serves| {
            field(serves, "task") == field(row, "id")
                && field(serves, "step") == field(row, "step")
                && field(serves, "round") == field(row, "round")
        });
        if !sound {
            let task = text(row, "id").ok_or(VerifyError::Answer)?;
            found.add(|| format!("{task} (awaits {id})"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(ended: &Value, event: &Value) -> Value {
        json!({"follows": true, "step": "ci", "round": 2, "ended": ended, "has_events": true,
               "run_event": event})
    }

    /// 4.0.1 seeks `event_task` for a literal id only (this module's docs).
    #[test]
    fn each_tasks_events_are_found_by_its_literal_id() {
        let page = ["task:['uwb', 1]".to_owned(), "task:['uwb', 2]".to_owned()];
        let query = standing_query(&page);
        for id in &page {
            let seek = format!("FROM event WHERE task = {id}");
            assert_eq!(query.matches(&seek).count(), 3, "{query}");
        }
        assert_eq!(query.matches("FROM event WHERE").count(), 6, "{query}");
    }

    #[test]
    fn a_run_stands_where_its_newest_event_says() {
        let null = Value::Null;
        let event = |step: &str, round: u32, ended: &Value| {
            json!({"verb": "step_passed", "task_rev": 7, "step": step, "round": round,
                   "ended": ended})
        };
        assert!(run_stands(&run(&null, &event("ci", 2, &null))));
        assert!(run_stands(&run(
            &json!("done"),
            &event("ci", 2, &json!("done"))
        )));
        for (ended, other) in [
            (null.clone(), event("build", 2, &null)),
            (null.clone(), event("ci", 1, &null)),
            (null.clone(), event("ci", 2, &json!("done"))),
            (json!("done"), event("ci", 2, &null)),
            (json!("done"), event("ci", 2, &json!("detached"))),
            (null.clone(), null.clone()),
        ] {
            assert!(!run_stands(&run(&ended, &other)), "{ended} {other}");
        }
        // A run that is gone, a task with neither, and one the history check names.
        let gone =
            json!({"follows": false, "has_events": true, "run_event": event("ci", 1, &null)});
        assert!(!run_stands(&gone));
        assert!(run_stands(&json!({"follows": false, "has_events": true})));
        assert!(run_stands(&json!({"follows": true, "has_events": false})));
        assert_eq!(
            run_sample(
                "task:['uwb', 1]",
                &run(&null, &event("build", 1, &json!("done")))
            ),
            "task:['uwb', 1] (ci round 2; its step_passed event at rev 7: build round 1, done)"
        );
        assert_eq!(
            run_sample("task:['uwb', 1]", &gone),
            "task:['uwb', 1] (no run; its step_passed event at rev 7: ci round 1)"
        );
        assert_eq!(
            run_sample("task:['uwb', 1]", &run(&null, &null)),
            "task:['uwb', 1] (ci round 2; no procedure event)"
        );
    }

    #[test]
    fn decisions_are_those_the_newest_event_records() {
        let row = |numbers: &Value, answered: &Value, event: &Value| {
            json!({"numbers": numbers, "answered": answered, "has_events": true,
                   "decision_event": event})
        };
        let event = json!({"decisions": [{"n": 1, "answered": true}, {"n": 2, "answered": false}]});
        assert!(decisions_stand(&row(&json!([1, 2]), &json!([1]), &event)));
        let null = Value::Null;
        for (numbers, answered) in [
            (json!([1, 2]), json!([])),
            (json!([1, 2]), json!([1, 2])),
            (json!([1]), json!([1])),
            (json!([1, 2, 3]), json!([1])),
            (null.clone(), null.clone()),
        ] {
            assert!(
                !decisions_stand(&row(&numbers, &answered, &event)),
                "{numbers} {answered}"
            );
        }
        assert!(!decisions_stand(&row(&json!([1]), &json!([]), &null)));
        assert!(decisions_stand(&row(&null, &null, &null)));
    }
}
