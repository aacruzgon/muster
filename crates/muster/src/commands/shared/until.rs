//! `--until`: the one reading of a date or a time, for `defer` and `watch`, and for `roadmap`'s
//! `--at` and `--since`.
//!
//! A date (`2026-12-01`) is the start of that day, **midnight UTC**: `musterd`'s own
//! clock, the same on both machines, whatever time zone this one is in. A time is RFC 3339
//! (`2026-12-01T09:00:00Z`, or with an offset: `2026-12-01T11:00:00+02:00`).

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;

use super::CommandError;

/// The instant `text` names.
///
/// # Errors
/// [`CommandError::Until`] when it is neither an RFC 3339 time nor a `YYYY-MM-DD` date.
pub fn parse(text: &str) -> Result<Timestamp, CommandError> {
    // `Date` also reads a date-time and drops the time, so only text that is exactly the
    // date it reads (`YYYY-MM-DD`) counts as a date.
    let as_date = || {
        let date: Date = text.parse().ok().filter(|d: &Date| d.to_string() == text)?;
        TimeZone::UTC.to_timestamp(date.at(0, 0, 0, 0)).ok()
    };
    rfc_3339(text)
        .and_then(|()| text.parse::<Timestamp>())
        .or_else(|source| as_date().ok_or(source))
        .map_err(|source| CommandError::Until {
            value: text.to_owned(),
            source,
        })
}

/// Whether `text` has RFC 3339's shape, `YYYY-MM-DDTHH:MM:SS[.fff](Z|+HH:MM)`: `jiff`
/// alone also reads `20261201T093000Z`, `2026-12-01 09:30Z`, `2026-12-01T09Z` and a
/// `[zone]` after the offset, which the docs refuse. `jiff` then checks the ranges.
fn rfc_3339(text: &str) -> Result<(), jiff::Error> {
    let digits = |s: &[u8]| !s.is_empty() && s.iter().all(u8::is_ascii_digit);
    let b = text.as_bytes();
    let head = b.len() >= 19
        && [
            &b[0..4],
            &b[5..7],
            &b[8..10],
            &b[11..13],
            &b[14..16],
            &b[17..19],
        ]
        .iter()
        .all(|part| digits(part))
        && (b[4], b[7], b[13], b[16]) == (b'-', b'-', b':', b':')
        && matches!(b[10], b'T' | b't');
    let mut rest = b.get(19..).unwrap_or_default();
    if let Some(fraction) = rest.strip_prefix(b".") {
        let n = fraction.iter().take_while(|c| c.is_ascii_digit()).count();
        rest = if n == 0 { b"." } else { &fraction[n..] };
    }
    let offset = matches!(rest, b"Z" | b"z")
        || (rest.len() == 6
            && matches!(rest[0], b'+' | b'-')
            && digits(&rest[1..3])
            && rest[3] == b':'
            && digits(&rest[4..6]));
    if head && offset {
        Ok(())
    } else {
        Err(jiff::Error::from_args(format_args!(
            "`{text}` isn't YYYY-MM-DDTHH:MM:SS with Z or an offset"
        )))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use proptest::test_runner::{Config as ProptestConfig, RngAlgorithm, RngSeed};

    use super::*;

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn a_date_is_midnight_utc_and_a_time_is_rfc_3339() {
        assert_eq!(parse("2026-12-01").unwrap(), ts("2026-12-01T00:00:00Z"));
        assert_eq!(
            parse("2026-12-01T09:30:00Z").unwrap(),
            ts("2026-12-01T09:30:00Z")
        );
        assert_eq!(
            parse("2026-12-01T09:30:00+02:00").unwrap(),
            ts("2026-12-01T07:30:00Z")
        );
        assert_eq!(
            parse("2026-12-01t09:30:00.5z").unwrap(),
            ts("2026-12-01T09:30:00.5Z")
        );
        // Midnight UTC is the same instant wherever the machine is: it is not read in
        // the local zone.
        assert_eq!(
            parse("2026-12-01").unwrap(),
            parse("2026-12-01T00:00:00+00:00").unwrap()
        );
        assert_ne!(
            parse("2026-12-01").unwrap(),
            parse("2026-12-01T00:00:00-05:00").unwrap()
        );
    }

    #[test]
    fn text_that_is_neither_is_refused_with_what_was_given() {
        for bad in [
            "",
            "tomorrow",
            "2026-13-01",
            "2026-02-30",
            "2026-12-01T09:30:00",
            "12/01/2026",
            "2026-12-1",
            " 2026-12-01",
            // What `jiff` reads and RFC 3339 doesn't (#39's audit).
            "20261201T093000Z",
            "2026-12-01 09:30:00Z",
            "2026-12-01T09:30Z",
            "2026-12-01T09Z",
            "2026-12-01T09:30:00+0200",
            "2026-12-01T09:30:00+02:00[Europe/Paris]",
            "2026-12-01T09:30:00.Z",
            "2026-12-01T09:30:00\u{e9}",
            "2026-12-01T09:30:0\u{e9}",
        ] {
            let e = parse(bad).unwrap_err();
            assert!(
                matches!(&e, CommandError::Until { value, .. } if value == bad),
                "{bad}"
            );
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            rng_algorithm: RngAlgorithm::ChaCha,
            rng_seed: RngSeed::Fixed(0x00C3),
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// A timestamp's own text is read back as itself.
        #[test]
        fn a_timestamps_own_text_is_read_back_as_itself(secs in 0_i64..4_000_000_000) {
            let t = Timestamp::from_second(secs).unwrap();
            prop_assert_eq!(parse(&t.to_string()).unwrap(), t);
        }

        /// A date is exactly the day's first second in UTC.
        #[test]
        fn a_date_is_the_start_of_its_day_in_utc(days in 0_i64..40_000) {
            let t = Timestamp::from_second(days * 86_400).unwrap();
            let date = TimeZone::UTC.to_datetime(t).date();
            prop_assert_eq!(parse(&date.to_string()).unwrap(), t);
        }
    }
}
