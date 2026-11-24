//! `muster defer ID --until DATE | --clear`: hide an open task from ready until a date,
//! or clear that.
//!
//! `--until` takes an RFC 3339 time (`2026-12-01T09:00:00Z`) or a date (`2026-12-01`),
//! which is the start of that day in UTC, `musterd`'s own clock.

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use muster_api::{DeferBody, TaskView};

use super::Context;
use super::shared::{self, CommandError, Host, format};
use crate::cli::DeferArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// Exit 1 for an `--until` that isn't a time; what the request fails with.
pub fn run(ctx: &Context, args: &DeferArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

/// An RFC 3339 time, or a date as midnight UTC.
fn until(text: &str) -> Result<Timestamp, CommandError> {
    // `Date` also reads a date-time and drops the time, so only text that is exactly the
    // date it reads (`YYYY-MM-DD`) counts as a date.
    let as_date = || {
        let date: Date = text.parse().ok().filter(|d: &Date| d.to_string() == text)?;
        TimeZone::UTC.to_timestamp(date.at(0, 0, 0, 0)).ok()
    };
    text.parse::<Timestamp>()
        .or_else(|source| as_date().ok_or(source))
        .map_err(|source| CommandError::Until {
            value: text.to_owned(),
            source,
        })
}

pub(super) fn execute(
    ctx: &Context,
    args: &DeferArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    // clap's group makes exactly one of `--until` and `--clear` present.
    let until = args.until.as_deref().map(until).transpose()?;
    let task: TaskView = shared::post(
        ctx,
        &shared::task_path(&args.id, "/defer"),
        &DeferBody { until },
    )?;
    host.emit(ctx.output, &task, |out| {
        format::done(
            out,
            if until.is_some() {
                "deferred"
            } else {
                "undeferred"
            },
            &task,
        )
    })
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;
    use muster_api::{TaskList, TaskView};
    use muster_core::ExitCode;
    use proptest::prelude::*;
    use proptest::test_runner::{Config as ProptestConfig, RngAlgorithm, RngSeed};

    use super::until;
    use crate::commands::shared::testing::Rig;

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn until_takes_an_rfc_3339_time_or_a_date_as_midnight_utc() {
        assert_eq!(
            until("2026-12-01T09:30:00Z").unwrap(),
            ts("2026-12-01T09:30:00Z")
        );
        assert_eq!(
            until("2026-12-01T09:30:00+02:00").unwrap(),
            ts("2026-12-01T07:30:00Z")
        );
        assert_eq!(until("2026-12-01").unwrap(), ts("2026-12-01T00:00:00Z"));
        for bad in [
            "",
            "tomorrow",
            "2026-13-01",
            "2026-12-01T09:30:00",
            "12/01/2026",
        ] {
            assert!(until(bad).is_err(), "{bad}");
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            rng_algorithm: RngAlgorithm::ChaCha,
            rng_seed: RngSeed::Fixed(0x00C2),
            failure_persistence: None,
            ..ProptestConfig::default()
        })]
        #[test]
        fn a_timestamps_own_text_is_read_back_as_itself(secs in 0_i64..4_000_000_000) {
            let t = Timestamp::from_second(secs).unwrap();
            prop_assert_eq!(until(&t.to_string()).unwrap(), t);
        }
    }

    #[test]
    fn hides_a_task_from_ready_until_the_date_and_clear_brings_it_back() {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.create("uwb", "first");
        let t: TaskView = rig
            .run(&["--json", "defer", "uwb-1", "--until", "2027-01-01"])
            .json();
        assert_eq!(t.defer_until, Some(ts("2027-01-01T00:00:00Z")));
        let ready: TaskList = rig.run(&["--json", "--project", "uwb", "ready"]).json();
        assert_eq!(ready.tasks.len(), 0);
        let out = rig.run(&["defer", "uwb-1", "--clear"]);
        assert_eq!(out.out(), "undeferred uwb-1  p2  open  first\n");
        let ready: TaskList = rig.run(&["--json", "--project", "uwb", "ready"]).json();
        assert_eq!(ready.tasks.len(), 1);
        assert_eq!(
            rig.run(&["defer", "uwb-1", "--until", "2027-02-02T00:00:00Z"])
                .out(),
            "deferred uwb-1  p2  open  first\n"
        );
    }

    #[test]
    fn a_date_that_isnt_one_is_bad_input_and_a_missing_task_exit_2() {
        let rig = Rig::behind_proxy();
        rig.add_project("uwb");
        rig.create("uwb", "first");
        let before = rig.proxy().bytes_from_client();
        assert_eq!(
            rig.run(&["defer", "uwb-1", "--until", "soon"]).code(),
            ExitCode::BadInput
        );
        assert_eq!(rig.proxy().bytes_from_client(), before, "nothing was sent");
        assert_eq!(
            rig.run(&["defer", "uwb-9", "--clear"]).code(),
            ExitCode::NotFound
        );
    }

    #[test]
    fn only_an_open_task_can_be_deferred() {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.create("uwb", "first");
        rig.run(&["block", "uwb-1", "--on", "person", "--reason", "r"])
            .out();
        assert_eq!(
            rig.run(&["defer", "uwb-1", "--until", "2027-01-01"]).code(),
            ExitCode::BadInput
        );
    }
}
