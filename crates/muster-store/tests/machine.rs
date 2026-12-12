//! The machines' samples (GitHub #227) against a real `surreal start` (4.0.1) on `surrealkv:`,
//! as `musterd`, and the same calls on the testkit's `MemStore`, which must answer alike:
//! a sample is the token's machine's at `musterd`'s clock, every figure reads back as it was
//! written, a repeat of the request is replayed, one at the same instant replaces the other,
//! the read is by machine and then time from `since`, and the purge deletes only older ones.
//!
//! Each test skips, with a message, when there is no `surreal` binary, unless
//! `MUSTER_REQUIRE_SURREAL=1`, and then it fails.

#[path = "support/runtime.rs"]
mod runtime;
#[path = "support/s6.rs"]
#[expect(dead_code, reason = "these tests build each request themselves")]
mod s6;

use jiff::{SignedDuration, Timestamp};
use muster_core::{GpuReading, IdempotencyKey, MachineReading, MachineSample, MemoryLevel};
use muster_store::{RequestHash, Store, WriteContext, Written};
use muster_testkit::mem::{MemClock, MemStore};
use runtime::run;
use s6::{response, setup};

fn at(minutes: i64) -> Timestamp {
    let start: Timestamp = "2026-12-11T12:00:00Z".parse().unwrap();
    start + SignedDuration::from_mins(minutes)
}

/// A request from `agent` at `now`, its key `key`.
fn request(agent: &str, key: &str, now: Timestamp) -> WriteContext {
    WriteContext {
        agent: agent.parse().unwrap(),
        idempotency: IdempotencyKey::new(key).unwrap(),
        request_hash: RequestHash([7; 32]),
        now,
    }
}

/// A Linux reading with a GPU, with every optional figure but the macOS level.
fn linux(load: f64) -> MachineReading {
    MachineReading {
        cpus: 16,
        load,
        cpu_pressure: Some(12.5),
        memory_total_mib: 64_000,
        memory_available_mib: 20_000,
        memory_pressure: Some(0.25),
        memory_level: None,
        swap_total_mib: 8_192,
        swap_used_mib: 100,
        disk_total_mib: 1_900_000,
        disk_free_mib: 700_000,
        gpus: vec![GpuReading {
            busy_percent: 87,
            memory_used_mib: 6_000,
            memory_total_mib: 8_192,
        }],
    }
}

/// A macOS reading: no pressure figures, no GPU, a whole-number load.
fn macos() -> MachineReading {
    MachineReading {
        cpus: 11,
        load: 3.0,
        cpu_pressure: None,
        memory_total_mib: 18_432,
        memory_available_mib: 9_000,
        memory_pressure: None,
        memory_level: Some(MemoryLevel::Warn),
        swap_total_mib: 3_072,
        swap_used_mib: 2_465,
        disk_total_mib: 471_482,
        disk_free_mib: 60_054,
        gpus: Vec::new(),
    }
}

fn fresh(written: Written<MachineSample>) -> MachineSample {
    match written {
        Written::Fresh(sample) => sample,
        Written::Replayed(r) => panic!("replayed, not written: {r:?}"),
    }
}

/// The calls, on `store`; what each answered, in order, for the other store to match.
async fn exercise<S: Store>(store: &S) -> Vec<String> {
    let mut seen = Vec::new();
    // Two machines, written out of their read order.
    for (agent, key, minute, reading) in [
        ("mac:muster-host", "m1", 0, macos()),
        ("debian:muster-host", "d1", 1, linux(2.25)),
        ("debian:muster-host", "d2", 2, linux(4.5)),
        ("mac:muster-host", "m2", 3, macos()),
    ] {
        let sample = fresh(
            store
                .record_machine_sample(&request(agent, key, at(minute)), reading.clone(), &response)
                .await
                .unwrap(),
        );
        // The machine is the token's and the time musterd's, whatever agent sent it.
        assert_eq!(sample.machine.to_string(), agent.split(':').next().unwrap());
        assert_eq!(sample.at, at(minute));
        assert_eq!(sample.reading, reading);
        seen.push(format!("{sample:?}"));
    }
    // A repeat of a request is replayed and writes nothing.
    let repeat = store
        .record_machine_sample(
            &request("debian:muster-host", "d2", at(9)),
            linux(9.0),
            &response,
        )
        .await
        .unwrap();
    assert!(matches!(repeat, Written::Replayed(_)), "{repeat:?}");
    // Another sample of a machine at the same instant replaces it.
    let _ = fresh(
        store
            .record_machine_sample(
                &request("debian:human", "d3", at(2)),
                linux(6.75),
                &response,
            )
            .await
            .unwrap(),
    );

    let all = store.machine_samples(at(0)).await.unwrap();
    let order: Vec<(String, Timestamp)> =
        all.iter().map(|s| (s.machine.to_string(), s.at)).collect();
    assert_eq!(
        order,
        [
            ("debian".to_owned(), at(1)),
            ("debian".to_owned(), at(2)),
            ("mac".to_owned(), at(0)),
            ("mac".to_owned(), at(3)),
        ],
        "by machine, then time"
    );
    assert_eq!(all[0].reading, linux(2.25), "every figure as written");
    assert_eq!(
        all[1].reading,
        linux(6.75),
        "the later sample at that instant"
    );
    assert_eq!(all[2].reading, macos());
    seen.push(format!("{all:?}"));

    let since = store.machine_samples(at(2)).await.unwrap();
    assert_eq!(since.len(), 2, "from since, inclusive: {since:?}");
    seen.push(format!("{since:?}"));

    assert_eq!(store.purge_machine_samples(at(2)).await.unwrap(), 2);
    assert_eq!(store.purge_machine_samples(at(2)).await.unwrap(), 0);
    let left = store.machine_samples(at(0)).await.unwrap();
    assert_eq!(left, since, "only the older ones went");
    seen.push(format!("{left:?}"));
    seen
}

#[test]
fn samples_are_kept_read_and_purged_as_the_in_memory_store_does() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let surreal = exercise(&store).await;
        let mem = MemStore::new(MemClock::new(at(0)));
        assert_eq!(surreal, exercise(&mem).await);
    });
}
