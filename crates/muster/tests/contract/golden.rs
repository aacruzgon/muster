//! The golden files: where they are, how a document is made comparable, and the one
//! writer.
//!
//! A golden is the redacted document a command printed, pretty-printed, in
//! `tests/golden/` at the workspace root (`<command>.json`; `errors/<exit>-<what>.json`
//! for what goes to stderr). `rex-agent`'s tests read the same files (house rule 19).
//! Rewrite them, and only them, with `MUSTER_UPDATE_GOLDENS=1 cargo test -p muster`; the
//! diff is then the review.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// The environment variable that makes a test write its golden instead of comparing.
const UPDATE: &str = "MUSTER_UPDATE_GOLDENS";

/// What a redacted claim token is: 64 hexadecimal digits, as a real one is.
pub(crate) const TOKEN: &str = "0000000000000000000000000000000000000000000000000000000000000000";
/// What a redacted event id is.
pub(crate) const EVENT_ID: &str = "event";

/// `tests/golden/` at the workspace root.
pub(crate) fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden")
}

/// Every golden on disk, by name (`claim`, `errors/3-claim-held`).
pub(crate) fn on_disk() -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let root = dir();
    let mut todo = vec![root.clone()];
    while let Some(d) = todo.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                todo.push(path);
            } else if let Some(name) = path
                .strip_prefix(&root)
                .ok()
                .and_then(|p| p.to_str())
                .and_then(|p| p.strip_suffix(".json"))
            {
                names.insert(name.to_owned());
            }
        }
    }
    names
}

/// The golden `name`, parsed.
///
/// # Panics
/// When there is none.
#[track_caller]
pub(crate) fn read(name: &str) -> Value {
    let path = dir().join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "no golden {}: {e}; write it with {UPDATE}=1",
            path.display()
        )
    });
    serde_json::from_str(&text).unwrap()
}

/// Compares `got` with the golden `name`, byte for byte, or writes it under [`UPDATE`].
#[track_caller]
pub(crate) fn check(name: &str, got: &Value) {
    let path = dir().join(format!("{name}.json"));
    let text = serde_json::to_string_pretty(got).unwrap() + "\n";
    if std::env::var_os(UPDATE).is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &text).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "no golden {}: {e}; write it with {UPDATE}=1",
            path.display()
        )
    });
    assert_eq!(
        text, want,
        "{name} differs from its golden; rewrite it with {UPDATE}=1 if that is meant"
    );
}

/// `value` with what differs from run to run replaced by the same constants every time:
/// claim tokens, event ids, the port of a loopback server and the cause an unreachable
/// server's last attempt ended in.
///
/// Instants are kept: the rig's clock is stopped and moved on by the same 10 ms before
/// every run, so they are the same on every run, and they are what some goldens are for
/// (`defer --until 2027-01-01` is `2027-01-01T00:00:00Z`; a 15-minute lease ends 15
/// minutes after the claim).
pub(crate) fn redact(value: &Value) -> Value {
    redact_at(value, None)
}

fn redact_at(value: &Value, key: Option<&str>) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), redact_at(v, Some(k))))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(|v| redact_at(v, key)).collect()),
        Value::String(text) => Value::String(redact_text(text, key)),
        other => other.clone(),
    }
}

fn redact_text(text: &str, key: Option<&str>) -> String {
    let is_token =
        key == Some("token") && text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit());
    // An event's own id is `^[a-z0-9]{1,64}$`, which no task id (`uwb-1`) is.
    let is_event_id = key == Some("id")
        && !text.contains('-')
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if is_token {
        TOKEN.to_owned()
    } else if is_event_id {
        EVENT_ID.to_owned()
    } else {
        without_cause(&without_port(text))
    }
}

/// `127.0.0.1:41533` as `127.0.0.1:PORT`.
fn without_port(text: &str) -> String {
    const HOST: &str = "127.0.0.1:";
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(HOST) {
        let (before, after) = rest.split_at(at + HOST.len());
        out.push_str(before);
        out.push_str("PORT");
        // Digits, or the word an earlier redaction put there.
        rest = after
            .strip_prefix("PORT")
            .unwrap_or_else(|| after.trim_start_matches(|c: char| c.is_ascii_digit()));
    }
    out.push_str(rest);
    out
}

/// What a server that never answered ends in, which is the last attempt's own failure:
/// `... within 3s: io: Connection refused (os error 61)` on one run, `...: timeout:
/// global` on the next, and another number on Linux. The deadline is what is promised.
fn without_cause(text: &str) -> String {
    match text.strip_prefix("no answer from ") {
        Some(rest) => match rest.split_once("s: ") {
            Some((before, _)) => format!("no answer from {before}s: <cause>"),
            None => text.to_owned(),
        },
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn what_differs_between_runs_is_replaced_by_constants_and_the_rest_is_kept() {
        let token = "ab".repeat(32);
        let got = redact(&json!({
            "token": token,
            "id": "uwb-3",
            "created_at": "2026-11-24T00:00:00.030Z",
            "history": [{"id": "9f8a", "at": "2026-11-24T01:02:03Z"}],
            "title": "2026-11-24 is a date, not an instant",
            "detail": "no answer from http://127.0.0.1:41533 within 3s: io: Connection refused (os error 61)",
            "other_token": token,
        }));
        assert_eq!(
            got,
            json!({
                "token": TOKEN,
                "id": "uwb-3",
                "created_at": "2026-11-24T00:00:00.030Z",
                "history": [{"id": EVENT_ID, "at": "2026-11-24T01:02:03Z"}],
                "title": "2026-11-24 is a date, not an instant",
                "detail": "no answer from http://127.0.0.1:PORT within 3s: <cause>",
                "other_token": token,
            })
        );
        // Redacting twice changes nothing.
        assert_eq!(redact(&got), got);
    }
}
