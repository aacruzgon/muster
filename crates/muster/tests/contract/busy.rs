//! A read `musterd` answers busy, as it does when every turn for pages is taken (GitHub
//! #464), is sent again before the CLI gives up with exit 5 (GitHub #495).

use super::rig::{Busy, MACHINE_TOKEN, Rig};

/// A rig with one task, `uwb-1`, and `times` busy answers in front of the reads whose
/// first line contains `matching`.
fn busy_rig(matching: &'static str, times: usize) -> (Rig, Busy) {
    let rig = Rig::new();
    rig.add_project("uwb");
    rig.create("uwb", "Fix the relay");
    let busy = Busy::before(rig.server(), matching, times);
    rig.point_at(&busy.url, MACHINE_TOKEN);
    (rig, busy)
}

#[test]
fn show_reads_through_a_page_answered_busy_twice() {
    let (rig, busy) = busy_rig("events=true", 2);
    let ran = rig.run(&["show", "uwb-1", "--notes", "--events"]);
    assert_eq!(busy.answered(), 2, "{ran:?}");
    assert_eq!(ran.code, 0, "{ran:?}");
    assert!(ran.stdout.contains("created"), "{ran:?}");
}

#[test]
fn list_reads_through_a_busy_answer() {
    let (rig, busy) = busy_rig("GET /v1/tasks", 1);
    let ran = rig.run(&["list"]);
    assert_eq!(busy.answered(), 1, "{ran:?}");
    assert_eq!(ran.code, 0, "{ran:?}");
    assert!(ran.stdout.contains("Fix the relay"), "{ran:?}");
}

/// Three busy answers in a row are the caller's: the read and its two repeats.
#[test]
fn a_read_that_stays_busy_is_exit_5_after_three_tries() {
    let (rig, busy) = busy_rig("GET /v1/tasks", usize::MAX);
    let ran = rig.run(&["list"]);
    assert_eq!(busy.answered(), 3, "{ran:?}");
    assert_eq!(ran.code, 5, "{ran:?}");
}
