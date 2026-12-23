//! Wireframe 12's world (`agents.json`), with none, one, two or four current
//! orchestrators. Each keeps other sessions and the paused `uwb`.

use muster_ui::snapshot::Snapshot;
use serde_json::{Value, json};

fn fixture() -> Snapshot {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/agents.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// Wireframe 12's world after `change`.
pub(crate) fn world(change: impl FnOnce(&mut Value)) -> Snapshot {
    let mut v = serde_json::to_value(fixture()).unwrap();
    change(&mut v);
    serde_json::from_value(v).unwrap()
}

/// The agent named `id` in the agents list.
pub(crate) fn agent<'v>(v: &'v mut Value, id: &str) -> &'v mut Value {
    v["agents"]["answered"]["agents"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|a| a["agent"] == id)
        .unwrap()
}

pub(crate) fn task<'v>(v: &'v mut Value, id: &str) -> &'v mut Value {
    v["tasks"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|t| t["id"] == id)
        .unwrap()
}

/// `id`'s task claimed by `holder`.
pub(crate) fn claim(v: &mut Value, id: &str, holder: &str) {
    let t = task(v, id);
    t["status"] = json!("in_progress");
    t["claim"] = json!({"agent": holder, "epoch": 1,
        "claimed_at": "2026-12-14T17:30:00Z", "lease_until": "2026-12-14T17:50:00Z"});
}

/// A moment `minutes` before the fixture's.
pub(crate) fn ago(minutes: i64) -> Value {
    let now: jiff::Timestamp = "2026-12-14T17:42:08Z".parse().unwrap();
    json!((now - jiff::SignedDuration::from_mins(minutes)).to_string())
}

/// `id` subscribed to `projects`, or to nothing.
pub(crate) fn watch(v: &mut Value, id: &str, projects: &[&str]) {
    agent(v, id)["watching"] = json!(projects);
}

/// The fixture as it is: `mac:orchestrator` (app) and `build-box:orchestrator`
/// (ops, web), three other sessions.
pub(crate) fn two(change: impl FnOnce(&mut Value)) -> Snapshot {
    world(change)
}

/// `mac:orchestrator` watches every listed project but `uwb`, and
/// `build-box:orchestrator` has no subscription.
pub(crate) fn one(change: impl FnOnce(&mut Value)) -> Snapshot {
    world(|v| {
        watch(v, "mac:orchestrator", &["app", "ops", "web"]);
        watch(v, "build-box:orchestrator", &[]);
        change(v);
    })
}

/// Nobody watches anything.
pub(crate) fn none(change: impl FnOnce(&mut Value)) -> Snapshot {
    world(|v| {
        for a in v["agents"]["answered"]["agents"].as_array_mut().unwrap() {
            a["watching"] = json!([]);
        }
        change(v);
    })
}

/// One more orchestrator, `id`, seen `seen` minutes ago and watching `project`.
fn add(v: &mut Value, id: &str, project: &str, seen: i64) {
    let (machine, name) = id.split_once(':').unwrap();
    let mut a = agent(v, "mac:orchestrator").clone();
    a["agent"] = json!(id);
    a["machine"] = json!(machine);
    a["name"] = json!(name);
    a["first_seen"] = ago(60);
    a["last_seen"] = ago(seen);
    a["watching"] = json!([project]);
    v["agents"]["answered"]["agents"]
        .as_array_mut()
        .unwrap()
        .push(a);
}

/// Two more beside the two: `mac:orch-3` watching app and `build-box:orch-4`
/// watching ops, neither of them first anywhere.
pub(crate) fn four(change: impl FnOnce(&mut Value)) -> Snapshot {
    world(|v| {
        add(v, "mac:orch-3", "app", 2);
        add(v, "build-box:orch-4", "ops", 4);
        change(v);
    })
}
