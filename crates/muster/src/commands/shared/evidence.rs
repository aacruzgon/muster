//! What the procedure commands share: `--evidence KEY=VALUE` typed by a definition, the run a
//! task follows and the definition version it pins, and a name made safe for a path.
//!
//! Evidence on the command line is text. On the wire an `int` field is a JSON number and every
//! other type a string (docs/procedures.md, "Definitions"), and the server refuses a field of
//! the wrong shape. So the CLI reads the definition the run pins, or the latest one for a
//! start, and sends a field the definition declares `int` as a number when its value is one.
//! Every other value, an undeclared field's included, goes as text, for the server to judge:
//! the rules stay in one place, `muster_core`.

use core::fmt::Write as _;
use std::collections::BTreeMap;

use muster_api::{Growing, ProcedureView, TaskView};
use muster_core::{Evidence, EvidenceKind, EvidenceValue, ProjectKey, TaskId};

use super::{CommandError, get};
use crate::cli::EvidenceArg;
use crate::commands::Context;
use crate::error::CliError;

/// Declared evidence fields and their types, as a view gives them.
pub type Rules = BTreeMap<String, Growing<EvidenceKind>>;

/// `given`, typed by `rules`: a field `rules` declares `int` whose value is an integer goes as
/// a number, everything else as text.
///
/// # Errors
/// [`CommandError::EvidenceTwice`] for a field given twice: one of the two would be dropped.
pub fn typed(rules: &Rules, given: &[EvidenceArg]) -> Result<Evidence, CliError> {
    let mut evidence = Evidence::new();
    for arg in given {
        let int = rules
            .get(&arg.key)
            .and_then(Growing::known)
            .is_some_and(|kind| *kind == EvidenceKind::Int);
        let value = match arg.value.parse::<i64>() {
            Ok(n) if int => EvidenceValue::Int(n),
            _ => EvidenceValue::Text(arg.value.clone()),
        };
        if evidence.insert(arg.key.clone(), value).is_some() {
            return Err(CommandError::EvidenceTwice {
                key: arg.key.clone(),
            }
            .into());
        }
    }
    Ok(evidence)
}

/// The fields a report of `step` may carry: the step's own, and the definition's head field,
/// which a step's evidence may hold beside them. None for a step the definition hasn't got.
pub fn step_rules(definition: &ProcedureView, step: &str) -> Rules {
    let mut rules = definition
        .definition
        .step
        .iter()
        .find(|s| s.name == step)
        .map(|s| s.evidence.clone())
        .unwrap_or_default();
    if let Some(head) = &definition.definition.head {
        rules
            .entry(head.clone())
            .or_insert(Growing::Known(EvidenceKind::Sha));
    }
    rules
}

/// The fields a run's start takes.
pub fn start_rules(definition: &ProcedureView) -> Rules {
    definition
        .definition
        .start
        .as_ref()
        .map(|s| s.evidence.clone())
        .unwrap_or_default()
}

/// The task as it is now, with its run.
///
/// # Errors
/// What the read fails with: exit 2 for a task that doesn't exist.
pub fn task(ctx: &Context, id: &TaskId) -> Result<TaskView, CliError> {
    Ok(ctx.client.task_detail(id, false, false)?.task)
}

/// A version of one of `project`'s procedures: `version`, or the latest.
///
/// # Errors
/// What the read fails with: exit 2 for a procedure or version the project hasn't got.
pub fn definition(
    ctx: &Context,
    project: &ProjectKey,
    name: &str,
    version: Option<u32>,
) -> Result<ProcedureView, CliError> {
    let query: Vec<(&'static str, String)> = version
        .map(|v| ("version", v.to_string()))
        .into_iter()
        .collect();
    get(
        ctx,
        &format!("/projects/{project}/procedures/{}", segment(name)),
        &query,
    )
}

/// The definition `task`'s run pins, if it has a run.
///
/// # Errors
/// What the read fails with.
pub fn pinned(ctx: &Context, task: &TaskView) -> Result<Option<ProcedureView>, CliError> {
    task.procedure
        .as_ref()
        .map(|run| definition(ctx, &task.id.project, &run.name, Some(run.version)))
        .transpose()
}

/// `text` as one segment of a path: every byte but a letter, a digit, `-`, `_` and `~`
/// percent-encoded, so a name with a `/`, a `?` or a `..` in it can't reach another route.
/// The server then refuses the name as unknown.
pub fn segment(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            // Writing to a `String` can't fail.
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use muster_core::ExitCode;

    use super::*;

    fn arg(text: &str) -> EvidenceArg {
        text.parse().unwrap()
    }

    fn rules(pairs: &[(&str, EvidenceKind)]) -> Rules {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), Growing::Known(*v)))
            .collect()
    }

    #[test]
    fn a_declared_int_goes_as_a_number_and_everything_else_as_text() {
        let rules = rules(&[
            ("pr", EvidenceKind::Int),
            ("note", EvidenceKind::Text),
            ("head", EvidenceKind::Sha),
        ]);
        let given = [
            arg("pr=17"),
            arg("note=303"),
            arg("head=1111111111111111111111111111111111111111"),
            arg("other=5"),
        ];
        let got = typed(&rules, &given).unwrap();
        assert_eq!(got["pr"], EvidenceValue::Int(17));
        // Digits, but declared text: a number would be refused.
        assert_eq!(got["note"], EvidenceValue::Text("303".into()));
        assert_eq!(
            got["head"],
            EvidenceValue::Text("1111111111111111111111111111111111111111".into())
        );
        // Undeclared: the server says so.
        assert_eq!(got["other"], EvidenceValue::Text("5".into()));
        // An int that isn't one goes as text, for the server to refuse.
        let got = typed(&rules, &[arg("pr=seventeen")]).unwrap();
        assert_eq!(got["pr"], EvidenceValue::Text("seventeen".into()));
    }

    #[test]
    fn a_field_given_twice_is_bad_input() {
        let e = typed(&Rules::new(), &[arg("a=1"), arg("a=2")]).unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::BadInput);
        assert!(e.problem().detail().contains("`a`"), "{:?}", e.problem());
    }

    #[test]
    fn evidence_is_key_equals_value_split_at_the_first_equals() {
        assert_eq!(
            arg("branch=a=b"),
            EvidenceArg {
                key: "branch".into(),
                value: "a=b".into()
            }
        );
        assert_eq!(arg("empty=").value, "");
        for bad in ["=1", "noequals", ""] {
            assert!(bad.parse::<EvidenceArg>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_segment_keeps_a_name_and_encodes_what_would_leave_the_route() {
        assert_eq!(segment("pr-2_x"), "pr-2_x");
        assert_eq!(segment("a/b?c d"), "a%2Fb%3Fc%20d");
        assert_eq!(segment(".."), "%2E%2E");
        assert_eq!(segment("é"), "%C3%A9");
    }
}
