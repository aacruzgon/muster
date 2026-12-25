//! Counts in words that agree in number: `1 task`, `2 tasks`. Counts that can be one
//! take their noun from here, so none says `1 tasks` (GitHub #859). And lengths of time in
//! words, for the labels that state one of the UI's own constants.

use jiff::SignedDuration;

/// `noun` as `n` of it are said: `one` for 1, `many` for any other number, 0 included.
#[must_use]
pub const fn noun<'a>(n: usize, one: &'a str, many: &'a str) -> &'a str {
    if n == 1 { one } else { many }
}

/// `n` and a regular noun, which takes an `s` for any count but 1: `1 check`, `0 checks`.
#[must_use]
pub fn counted(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// `n` and a noun with its own plural: `1 expiry`, `3 expiries`.
#[must_use]
pub fn counted_as(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", noun(n, one, many))
}

/// A measured count, shown to the whole number, and its noun: `1 expiry` for anything that
/// rounds to 1, `0 expiries` for 0.4.
#[must_use]
pub fn counted_rounded(n: f64, one: &str, many: &str) -> String {
    let word = if (0.5..1.5).contains(&n) { one } else { many };
    format!("{:.0} {word}", n.round())
}

/// A length of time in its largest whole unit: `6 h`, `10 m`, `30 s`. A label that states a
/// constant is built from it with this or [`days`], so the two can't disagree.
#[must_use]
pub fn span(d: SignedDuration) -> String {
    let secs = d.as_secs();
    if secs != 0 && secs % 3600 == 0 {
        format!("{} h", secs / 3600)
    } else if secs != 0 && secs % 60 == 0 {
        format!("{} m", secs / 60)
    } else {
        format!("{secs} s")
    }
}

/// A length of time in whole days: `1 day`, `30 days`.
#[must_use]
pub fn days(d: SignedDuration) -> String {
    counted(usize::try_from(d.as_hours() / 24).unwrap_or(0), "day")
}

#[cfg(test)]
mod tests {
    use jiff::SignedDuration;

    use super::{counted, counted_as, counted_rounded, days, noun, span};

    #[test]
    fn a_length_of_time_is_in_its_largest_whole_unit() {
        assert_eq!(span(SignedDuration::from_hours(6)), "6 h");
        assert_eq!(span(SignedDuration::from_mins(10)), "10 m");
        assert_eq!(span(SignedDuration::from_secs(30)), "30 s");
        assert_eq!(span(SignedDuration::from_secs(90)), "90 s");
        assert_eq!(span(SignedDuration::ZERO), "0 s");
        assert_eq!(days(SignedDuration::from_hours(24)), "1 day");
        assert_eq!(days(SignedDuration::from_hours(24 * 30)), "30 days");
    }

    #[test]
    fn a_count_of_one_takes_the_singular_and_any_other_the_plural() {
        assert_eq!(counted(0, "task"), "0 tasks");
        assert_eq!(counted(1, "task"), "1 task");
        assert_eq!(counted(2, "task"), "2 tasks");
        assert_eq!(counted_as(1, "expiry", "expiries"), "1 expiry");
        assert_eq!(counted_as(0, "expiry", "expiries"), "0 expiries");
        assert_eq!(counted_as(7, "expiry", "expiries"), "7 expiries");
        assert_eq!(noun(1, "event", "events"), "event");
        assert_eq!(noun(2, "event", "events"), "events");
        assert_eq!(counted_rounded(1.0, "notice", "notices"), "1 notice");
        assert_eq!(counted_rounded(1.4, "notice", "notices"), "1 notice");
        assert_eq!(counted_rounded(0.5, "notice", "notices"), "1 notice");
        assert_eq!(counted_rounded(0.4, "notice", "notices"), "0 notices");
        assert_eq!(counted_rounded(214.0, "notice", "notices"), "214 notices");
    }
}
