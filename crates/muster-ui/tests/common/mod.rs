//! Snapshots that more than one test file draws.

use jiff::SignedDuration;
use muster_api::MachineList;
use muster_core::{MachineReading, MachineSample};
use muster_ui::snapshot::{Answer, Snapshot};

/// The fixture `name`.
pub(crate) fn fixture(name: &str) -> Snapshot {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// A machine's samples, one a minute for the hour before `s` was taken, but for the
/// minutes ago `missing` names: `load` of 8 CPUs, with `available` and `free` MiB of its
/// 10 000 MiB of memory and of disk.
fn hour_of_samples(
    s: &Snapshot,
    machine: &str,
    load: f64,
    (available, free): (u64, u64),
    missing: impl Fn(i64) -> bool,
) -> Vec<MachineSample> {
    (0..60)
        .rev()
        .filter(|ago| !missing(*ago))
        .map(|ago| MachineSample {
            machine: machine.parse().unwrap(),
            at: s.taken_at - SignedDuration::from_secs(ago * 60 + 5),
            reading: MachineReading {
                cpus: 8,
                load,
                cpu_pressure: None,
                memory_total_mib: 10_000,
                memory_available_mib: available,
                memory_pressure: None,
                memory_level: None,
                swap_total_mib: 1_000,
                swap_used_mib: 700,
                disk_total_mib: 10_000,
                disk_free_mib: free,
                gpus: Vec::new(),
            },
        })
        .collect()
}

/// `name`'s snapshot with three machines: `busy`, short of CPU; `full`, short of memory
/// and disk and reporting with a gap of twelve minutes; `quiet`, silent for 24.
pub(crate) fn three_machines(name: &str) -> Snapshot {
    let mut s = fixture(name);
    let mut all = hour_of_samples(&s, "busy", 15.2, (5_000, 5_000), |_| false);
    all.extend(hour_of_samples(&s, "full", 2.0, (700, 600), |ago| {
        (22..34).contains(&ago)
    }));
    all.extend(hour_of_samples(&s, "quiet", 4.0, (5_000, 5_000), |ago| {
        ago < 24
    }));
    s.machines = Some(Answer::Answered(MachineList::of(&all)));
    s
}

/// `snapshot` with `more` claims on top of its own, each a copy of one of them under its
/// own task id and agent: a list too long for its column.
pub(crate) fn with_more_agents(snapshot: &Snapshot, more: usize) -> Snapshot {
    let mut v = serde_json::to_value(snapshot).unwrap();
    let claimed: Vec<String> = v["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["status"] == "in_progress")
        .map(|t| t["id"].as_str().unwrap().to_owned())
        .collect();
    for i in 0..more {
        let from = claimed[i % claimed.len()].clone();
        let (project, _) = from.split_once('-').unwrap();
        let id = serde_json::Value::from(format!("{project}-{}", 900 + i));
        let agent = serde_json::Value::from(format!("debian:extra-{i:02}"));
        let tasks = v["tasks"].as_array_mut().unwrap();
        // The fixtures number their filler tasks over some claimed ids: take the claimed one.
        let mut task = tasks
            .iter()
            .find(|t| t["id"] == *from && t["status"] == "in_progress")
            .unwrap()
            .clone();
        task["id"] = id.clone();
        task["claim"]["agent"] = agent.clone();
        tasks.push(task);
        let details = v["details"].as_array_mut().unwrap();
        let mut detail = details
            .iter()
            .find(|d| d["task"]["id"] == *from)
            .unwrap()
            .clone();
        detail["task"]["id"] = id.clone();
        if detail["task"]["claim"].is_object() {
            detail["task"]["claim"]["agent"] = agent.clone();
        }
        for note in detail["notes"].as_array_mut().into_iter().flatten() {
            note["task"] = id.clone();
            note["author"] = agent.clone();
        }
        details.push(detail);
    }
    serde_json::from_value(v).unwrap()
}

/// The agent-detail world with `orchestrator` recorded for mac:r4-notifier, and a later note
/// on its task by a worker started by hand, which the guess takes for an orchestrator.
pub(crate) fn orchestrated_by(orchestrator: Option<&str>) -> Snapshot {
    let mut v = serde_json::to_value(fixture("agent-detail")).unwrap();
    let agents = v["agents"]["answered"]["agents"].as_array_mut().unwrap();
    let r4 = agents
        .iter_mut()
        .find(|a| a["agent"] == "mac:r4-notifier")
        .unwrap();
    let mut by_hand = r4.clone();
    r4["orchestrator"] = serde_json::json!(orchestrator);
    by_hand["agent"] = "mac:m-ui-polish3".into();
    by_hand["name"] = "m-ui-polish3".into();
    by_hand["launcher"] = serde_json::Value::Null;
    by_hand["claims"] = serde_json::json!([]);
    agents.push(by_hand);
    let details = v["dossiers"]["details"].as_array_mut().unwrap();
    let detail = details
        .iter_mut()
        .find(|d| d["task"]["id"] == "mus-88")
        .unwrap();
    let notes = detail["notes"].as_array_mut().unwrap();
    notes.push(serde_json::json!({
        "task": "mus-88", "author": "mac:m-ui-polish3", "kind": "progress",
        "body": "The port is free now.", "created_at": "2026-12-08T17:22:08Z",
    }));
    // In commit order, as the server lists them.
    notes.sort_by_key(|n| n["created_at"].as_str().unwrap().to_owned());
    serde_json::from_value(v).unwrap()
}
