//! Positions in SurrealDB's change feed, and the clock rule that keeps them safe
//! (ADR 0004; docs/spikes/p0-4.md).
//!
//! A versionstamp is the wall clock: Unix milliseconds shifted left 16 bits, plus a
//! counter within the millisecond. SurrealDB takes it when a commit starts and shows
//! the commit's changes when it finishes, so a lower stamp can become visible after a
//! higher one. The notifier therefore re-reads an overlap, measured here in stamp
//! space, and drops the stamps it has already delivered.

use core::fmt;

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

/// A change-feed versionstamp: `unix_ms << 16`, plus a counter. Ordered as SurrealDB
/// orders commits. `SHOW CHANGES ... SINCE` includes its start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Versionstamp(u64);

impl Versionstamp {
    /// The start of the feed: `SINCE 0` reads everything still kept.
    pub const ZERO: Self = Self(0);

    /// The stamp as SurrealDB returns it.
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    /// The raw value, as `SHOW CHANGES ... SINCE` takes it.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// The first stamp of the millisecond `t` falls in (`unix_ms << 16`, counter 0),
    /// or `None` for an instant before the Unix epoch. Every commit started at or after
    /// `t` has a stamp at or above it while the clock runs forward.
    pub fn at(t: Timestamp) -> Option<Self> {
        // jiff's range ends in the year 9999, below 2^48 ms, so the shift keeps every bit.
        u64::try_from(t.as_millisecond())
            .ok()
            .map(|ms| Self(ms << 16))
    }

    /// The Unix millisecond the stamp was taken in.
    pub const fn unix_millis(self) -> u64 {
        self.0 >> 16
    }

    /// The stamp after this one: where a read resumes without repeating this change
    /// set. `None` past `u64::MAX`.
    #[must_use]
    pub fn next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }

    /// The first stamp `by` earlier, measured in stamp space: the millisecond
    /// `unix_millis() - by`, counter 0. This is where the notifier's overlap starts.
    /// It saturates at [`Versionstamp::ZERO`], the start of the feed, and a negative
    /// `by` counts as zero, so an overlap never reads ahead.
    #[must_use]
    pub fn saturating_sub(self, by: SignedDuration) -> Self {
        let back = by.as_millis().max(0);
        let ms = i128::from(self.unix_millis()) - back;
        // Negative is the saturation case; the other bound can't be passed, since `ms`
        // is at most `unix_millis()`.
        u64::try_from(ms).map_or(Self::ZERO, |ms| Self(ms << 16))
    }
}

impl fmt::Display for Versionstamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Whether `musterd`'s clock is safe to write by: a commit made now must get a stamp
/// above every stamp already in the feed, or a notifier past it would never see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
#[non_exhaustive]
pub enum ClockCheck {
    /// The clock is past the newest stamp; writes may go ahead.
    Ahead,
    /// The clock is behind the newest stamp, as after a step back and a SurrealDB
    /// restart: `musterd` refuses writes until the clock passes it.
    Behind {
        /// How far the clock must still move.
        by: SignedDuration,
    },
}

/// Judges one clock sample for the clock guard (ADR 0004). `now` must be in a later
/// millisecond than `newest`, the newest stamp in the feed or the notifier's saved
/// cursor, whichever is higher. The server can take a fresh sample if the clock is
/// about to pass the stamp. `None` means the feed is empty, which any clock at or
/// after the epoch passes.
pub fn check_clock(now: Timestamp, newest: Option<Versionstamp>) -> ClockCheck {
    let now_ms = i128::from(now.as_millisecond());
    let Some(newest) = newest else {
        return if now_ms >= 0 {
            ClockCheck::Ahead
        } else {
            ClockCheck::Behind {
                by: SignedDuration::from_millis_i128(-now_ms),
            }
        };
    };
    // A commit now gets at least `now_ms << 16`, which is above `newest` exactly when
    // `now_ms` is past `newest`'s millisecond.
    let newest_ms = i128::from(newest.unix_millis());
    if now_ms > newest_ms {
        ClockCheck::Ahead
    } else {
        // Both values are within 2^63 ms, far inside SignedDuration's range.
        ClockCheck::Behind {
            by: SignedDuration::from_millis_i128(newest_ms + 1 - now_ms),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(ms: i64) -> Timestamp {
        Timestamp::from_millisecond(ms).unwrap()
    }

    #[test]
    fn a_stamp_decodes_as_p0_4_recorded() {
        // docs/spikes/p0-4.md: 0x01a20c6406130000 >> 16 is 1,795,504,211,475 ms.
        let v = Versionstamp::from_raw(0x01a2_0c64_0613_0000);
        assert_eq!(v.unix_millis(), 1_795_504_211_475);
        assert_eq!(v.get(), 117_670_164_003_225_600);
        assert_eq!(v.to_string(), "117670164003225600");
        assert_eq!(Versionstamp::at(ts(1_795_504_211_475)), Some(v));
    }

    #[test]
    fn at_is_none_before_the_epoch() {
        assert_eq!(Versionstamp::at(ts(-1)), None);
        assert_eq!(Versionstamp::at(ts(0)), Some(Versionstamp::ZERO));
    }

    #[test]
    fn at_keeps_every_bit_at_the_end_of_jiffs_range() {
        let v = Versionstamp::at(Timestamp::MAX).unwrap();
        assert_eq!(
            i128::from(v.unix_millis()),
            i128::from(Timestamp::MAX.as_millisecond())
        );
    }

    #[test]
    fn next_resumes_after_a_change_set() {
        let v = Versionstamp::from_raw(117_670_123_744_854_016);
        assert_eq!(v.next().unwrap().get(), 117_670_123_744_854_017);
        assert_eq!(Versionstamp::from_raw(u64::MAX).next(), None);
    }

    #[test]
    fn the_overlap_is_measured_in_stamp_space() {
        // A stamp with a counter: the overlap starts at counter 0, `by` earlier.
        let v = Versionstamp::from_raw((1_000_000 << 16) + 5);
        let start = v.saturating_sub(SignedDuration::from_secs(5));
        assert_eq!(start.unix_millis(), 995_000);
        assert_eq!(start.get() & 0xffff, 0);
        // Every stamp of the overlap's first millisecond is inside it.
        assert!(start <= Versionstamp::from_raw(995_000 << 16));
        assert!(start < v);
    }

    #[test]
    fn the_overlap_saturates_at_the_start_of_the_feed() {
        let v = Versionstamp::from_raw(3 << 16);
        assert_eq!(
            v.saturating_sub(SignedDuration::from_secs(5)),
            Versionstamp::ZERO
        );
        assert_eq!(
            v.saturating_sub(SignedDuration::from_millis(3)),
            Versionstamp::ZERO
        );
    }

    #[test]
    fn a_negative_overlap_never_reads_ahead() {
        let v = Versionstamp::from_raw((10 << 16) + 7);
        let start = v.saturating_sub(SignedDuration::from_secs(-5));
        assert_eq!(start, Versionstamp::from_raw(10 << 16));
        assert!(start <= v);
    }

    #[test]
    fn the_clock_is_ahead_only_past_the_newest_stamps_millisecond() {
        let newest = Versionstamp::from_raw((1_000 << 16) + 3);
        assert_eq!(check_clock(ts(1_001), Some(newest)), ClockCheck::Ahead);
        // A sample in the same millisecond is still behind until a later sample passes it.
        assert_eq!(
            check_clock(ts(1_000), Some(newest)),
            ClockCheck::Behind {
                by: SignedDuration::from_millis(1)
            }
        );
        // A step back of 2 s.
        assert_eq!(
            check_clock(ts(-999), Some(newest)),
            ClockCheck::Behind {
                by: SignedDuration::from_millis(2_000)
            }
        );
    }

    #[test]
    fn an_empty_feed_passes_any_clock_after_the_epoch() {
        assert_eq!(check_clock(ts(0), None), ClockCheck::Ahead);
        assert_eq!(
            check_clock(ts(-5), None),
            ClockCheck::Behind {
                by: SignedDuration::from_millis(5)
            }
        );
    }
}
