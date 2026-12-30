//! Thresholds and windows for `muster doctor` and `musterd`'s health checks
//! (docs/operations.md, "Health and observability").
//!
//! Kept here so `musterd`, the `muster` CLI and `muster-ui` judge and display the same
//! limits.

use jiff::SignedDuration;

/// Hourly p95 server latency warning threshold for `ready` and `show` (N2: 50 ms).
pub const READ_LATENCY_P95: SignedDuration = SignedDuration::from_millis(50);

/// Hourly p99 server latency warning threshold for `ready` and `show` (100 ms).
pub const READ_LATENCY_P99: SignedDuration = SignedDuration::from_millis(100);

/// Hourly p95 server latency warning threshold for `claim` and `close` (N3: 100 ms).
pub const WRITE_LATENCY_P95: SignedDuration = SignedDuration::from_millis(100);

/// Hourly p99 server latency warning threshold for `claim` and `close` (200 ms).
pub const WRITE_LATENCY_P99: SignedDuration = SignedDuration::from_millis(200);

/// Hourly p95 notifier lag (commit to inbox) warning threshold (15 s).
pub const NOTIFIER_LAG_P95_WARN: SignedDuration = SignedDuration::from_secs(15);

/// Hourly p95 notifier lag (commit to inbox) failure threshold (60 s).
pub const NOTIFIER_LAG_P95_FAIL: SignedDuration = SignedDuration::from_secs(60);

/// Hourly p99 notifier lag (commit to inbox) warning threshold (60 s).
pub const NOTIFIER_LAG_P99_WARN: SignedDuration = SignedDuration::from_secs(60);

/// Working-set share of a process's N9 memory limit above which `memory` warns (80%).
pub const MEMORY_WARN_PERCENT: u8 = 80;

/// Working-set share of a process's N9 memory limit above which `memory` fails (95%).
pub const MEMORY_FAIL_PERCENT: u8 = 95;

/// Age of the newest hourly export or passing restore test above which its check warns (2 h).
pub const BACKUP_WARN_AGE: SignedDuration = SignedDuration::from_hours(2);

/// Age of the newest hourly export or passing restore test above which its check fails (6 h).
pub const BACKUP_FAIL_AGE: SignedDuration = SignedDuration::from_hours(6);

/// Age of the newest verified P7 backup copy above which `p7_copy` warns (26 h).
pub const P7_COPY_WARN_AGE: SignedDuration = SignedDuration::from_hours(26);

/// Age of the newest passing weekly decrypt drill above which `drill` fails (8 d).
pub const DRILL_FAIL_AGE: SignedDuration = SignedDuration::from_hours(8 * 24);

/// Age of the last monthly table compaction above which `compaction` warns (45 d).
pub const COMPACTION_WARN_AGE: SignedDuration = SignedDuration::from_hours(45 * 24);

/// Window of machine samples that `machine_pressure` and the UI's machines row inspect (1 h).
/// A machine silent for longer has stopped reporting, or sleeps, and drops out.
pub const MACHINES_HEARD_WITHIN: SignedDuration = SignedDuration::from_hours(1);

/// How long a run may wait at a step that names `checks`, and how long the reporters of
/// `[health] reporters` may go unseen, before `reporters` warns (15 min).
pub const REPORTERS_SEEN_WITHIN: SignedDuration = SignedDuration::from_mins(15);

/// Clock skew between a client host and `musterd` above which `clock_skew` warns (2 s).
pub const CLOCK_SKEW_TOLERANCE: SignedDuration = SignedDuration::from_secs(2);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machines_heard_within_is_one_hour() {
        assert_eq!(MACHINES_HEARD_WITHIN, SignedDuration::from_hours(1));
        assert_eq!(REPORTERS_SEEN_WITHIN, SignedDuration::from_mins(15));
    }

    #[test]
    fn the_drill_fails_after_8_days_and_compaction_warns_after_45() {
        assert_eq!(DRILL_FAIL_AGE, SignedDuration::from_hours(192));
        assert_eq!(COMPACTION_WARN_AGE, SignedDuration::from_hours(1_080));
    }
}
