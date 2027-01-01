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
//! What is large (a run's evidence and report, a question's text) isn't read. The tasks are read a
//! page at a time, and beside each page its tasks' procedure and decision events, by the range of
//! their ids ([`super::pages`]).

use std::collections::{HashMap, HashSet};

use muster_core::{EventVerb, ProcedureDef, TaskId};
use serde_json::{Value, json};

use super::pages::{Pages, Range, TASKS, array, events_in};
use super::{Failing, Finding, VerifyError, failing, first};
use crate::admin::sql::Sql;

/// The tables the check reads. It is skipped when one is missing, which is a finding itself.
pub(super) const TABLES: [&str; 3] = ["task", "event", "procedure"];

/// How many awaited tasks one query reads.
const AWAITED: usize = 100;

/// What is read of each task: where its run stands, and its decisions, by number.
const TASK: &str = "type::is_object(procedure) AS follows, procedure.step AS step, \
    procedure.round AS round, procedure.ended AS ended, procedure.awaits AS awaits, \
    IF type::is_array(decisions) { decisions.n } ELSE { [] } AS numbers, \
    IF type::is_array(decisions) { decisions[WHERE answer != NONE].n } ELSE { [] } AS answered";

/// What is read of each procedure event and each decision event.
const EVENT: &str = "verb, after.step AS step, after.round AS round, after.ended AS ended, \
    after.decisions AS decisions";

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
    let mut pages = Pages::new("task", TASK, TASKS);
    while let Some(mut rows) = pages.next(sql).await? {
        add_events(sql, &mut rows).await?;
        for rows in rows.chunks(AWAITED) {
            check_awaited(sql, rows, &mut awaits).await?;
        }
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

/// The verbs `records` picks.
fn verbs(records: impl Fn(EventVerb) -> bool) -> Vec<&'static str> {
    let verbs = EventVerb::ALL.into_iter().filter(|verb| records(*verb));
    verbs.map(EventVerb::as_str).collect()
}

/// Gives each task of `page` what [`run_stands`] and [`decisions_stand`] read beside its own
/// fields: its newest event of each set, and whether it has any event.
async fn add_events(sql: &Sql, page: &mut [Value]) -> Result<(), VerifyError> {
    let (run, decision) = (
        verbs(EventVerb::records_run),
        verbs(EventVerb::records_decisions),
    );
    let mut newest: HashMap<(String, &str), Value> = HashMap::new();
    let range = Range::of(page)?;
    let either = [run.as_slice(), &decision].concat();
    events_in(sql, range, EVENT, &either, |event| {
        let (Some(task), Some(verb)) = (text(event, "task"), text(event, "verb")) else {
            return;
        };
        let set = if run.contains(&verb) {
            "run_event"
        } else {
            "decision_event"
        };
        // They come in the order of the task's history, so the last one is the newest.
        newest.insert((task.to_owned(), set), event.clone());
    })
    .await?;

    // Only a task that has a run or decisions and no event of them is asked whether it has others.
    let silent = |row: &Value| {
        let lacks =
            |set| text(row, "id").is_none_or(|id| !newest.contains_key(&(id.to_owned(), set)));
        let held = field(row, "numbers")
            .as_array()
            .is_some_and(|numbers| !numbers.is_empty());
        (field(row, "follows") == &Value::Bool(true) && lacks("run_event"))
            || (held && lacks("decision_event"))
    };
    let mut with_events = HashSet::new();
    if page.iter().any(silent) {
        let query = format!(
            "SELECT task FROM event WHERE {} GROUP BY task",
            range.holds("task")
        );
        let tasks = first(sql, &query).await?;
        let tasks = array(&tasks)?.iter().filter_map(|row| text(row, "task"));
        with_events.extend(tasks.map(str::to_owned));
    }
    for row in page {
        let id = text(row, "id").ok_or(VerifyError::Answer)?.to_owned();
        row["has_events"] = Value::Bool(with_events.contains(&id));
        for set in ["run_event", "decision_event"] {
            let event = newest.remove(&(id.clone(), set));
            row[set] = event.unwrap_or_default();
        }
    }
    Ok(())
}

fn text<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row.get(key)?.as_str()
}

/// A field, with an absent one and `null` alike.
fn field<'a>(row: &'a Value, key: &str) -> &'a Value {
    row.get(key).unwrap_or(&Value::Null)
}

/// Whether the task has any event, asked of one with neither. One with none is the history check's
/// finding.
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
