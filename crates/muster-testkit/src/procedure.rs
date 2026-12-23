//! Procedure runs at their limits, for the tests of what reads them.

use serde_json::{Map, Value, json};

/// A run as large as a valid definition lets one be, but for its report: the evidence of 16
/// steps and the start, 32 fields each of 200 of `character` and the head beside a step's own,
/// 64 heads and 64 authors. It is version 1 of `pr`, ended as `done` at the last of its steps,
/// which are named `0` to `15`, padded with zeros to 64 characters.
///
/// `a_runs_evidence_is_bounded_by_its_definition`, in `muster-core`, reaches the same size
/// through `decide_step`.
#[must_use]
pub fn largest_run(character: &str) -> Value {
    let text = character.repeat(200);
    let block = |head: Option<&str>| {
        let mut fields: Map<_, _> = (0..32)
            .map(|n| (format!("{n:0>64}"), json!(text)))
            .collect();
        if let Some(head) = head {
            fields.insert("head".to_owned(), json!(head));
        }
        fields
    };
    let heads: Vec<String> = (0..64).map(|n| format!("{n:064x}")).collect();
    let authors: Vec<String> = (0..64).map(|n| format!("m{n:0>31}:{n:0>48}")).collect();
    let mut evidence = Map::new();
    let mut rounds = Map::new();
    for (n, author) in authors.iter().take(16).enumerate() {
        let step = format!("{n:0>64}");
        evidence.insert(
            step.clone(),
            json!({"fields": block(Some(&heads[63])), "by": author, "round": 1,
                "at": "2026-11-24T12:00:00Z"}),
        );
        rounds.insert(step, json!(1));
    }
    json!({"name": "pr", "version": 1, "step": format!("{:0>64}", 15), "round": 1,
        "since": "2026-11-24T12:00:00Z", "rounds": rounds, "head": heads[63], "heads": heads,
        "start": block(None), "evidence": evidence, "authors": authors, "breaches": 0,
        "ended": "done"})
}
