//! `musterd admin expire-all`: ends every claim, live leases included, as expired, one task at
//! a time, each in a transaction of its own ([`muster_core::decide_expire_all`],
//! [`Store::expire_all`]), so a worker still alive revives its claim by renewing
//! (docs/backup-and-recovery.md, "Restore", step 7). A failure part way leaves the claims it
//! ended ended, and both ways print them before the error; running it again ends the rest.
//!
//! Over the admin socket, the running `musterd` does it, with its clock. With `--direct`,
//! it holds the exclusive admin lock and runs as `muster_admin` with this process's clock,
//! which is the same machine's. Either way a clock behind the change feed refuses the
//! write (ADR 0004).

use std::io::Write;

use jiff::Timestamp;
use muster_core::ClockCheck;
use muster_store::{Store, StoreError, SurrealStore};

use crate::admin::define_users::MUSTER_ADMIN;
use crate::admin::env::Env;
use crate::admin::error::AdminError;
use crate::admin::socket::{self, ExpiredClaim, Reply, Request, SocketError};
use crate::admin::{Setup, write_line};

/// `expire-all --direct`.
pub(crate) async fn direct(
    setup: &Setup,
    env: &Env,
    out: &mut impl Write,
) -> Result<(), AdminError> {
    let _lock = socket::lock_for_admin(env).await?;
    let password = setup.password(MUSTER_ADMIN)?;
    let store = SurrealStore::open(setup.connect_options(MUSTER_ADMIN, &password)).await?;
    in_step(store.clock().check)?;
    let (ended, failure) = match store.expire_all(Timestamp::now()).await {
        Ok(ended) => (ended, None),
        Err(StoreError::ExpireAllStopped { ended, source }) => (ended, Some(*source)),
        Err(error) => return Err(error.into()),
    };
    let claims: Vec<ExpiredClaim> = ended.into_iter().map(ExpiredClaim::from).collect();
    report(out, &claims)?;
    failure.map_or(Ok(()), |error| Err(error.into()))
}

/// Refuses to write while the clock is behind the change feed.
fn in_step(check: ClockCheck) -> Result<(), AdminError> {
    match check {
        ClockCheck::Ahead => Ok(()),
        // `Behind`, and anything a later core might say that isn't `Ahead`.
        _ => Err(AdminError::ClockBehind),
    }
}

/// `expire-all` over the admin socket.
pub(crate) async fn over_socket(env: &Env, out: &mut impl Write) -> Result<(), AdminError> {
    let path = socket::path_in(env)?;
    match socket::ask(&path, &Request::ExpireAll {}).await? {
        Reply::Expired { claims } => report(out, &claims),
        Reply::Stopped {
            claims,
            code,
            message,
        } => {
            report(out, &claims)?;
            Err(AdminError::Refused { code, message })
        }
        Reply::Failed { code, message } => Err(AdminError::Refused { code, message }),
        _ => Err(SocketError::Mismatched.into()),
    }
}

/// One line for each claim ended, and how many.
fn report(out: &mut impl Write, claims: &[ExpiredClaim]) -> Result<(), AdminError> {
    for claim in claims {
        write_line(
            out,
            format_args!("expired {}, held by {}", claim.task, claim.holder),
        )?;
    }
    match claims.len() {
        0 => write_line(out, format_args!("no task was claimed")),
        n => write_line(out, format_args!("claims ended: {n}")),
    }
}

#[cfg(test)]
mod tests {
    use jiff::SignedDuration;
    use muster_core::ExitCode;

    use super::*;

    #[test]
    fn a_clock_behind_the_feed_refuses_the_write() {
        assert!(in_step(ClockCheck::Ahead).is_ok());
        let error = in_step(ClockCheck::Behind {
            by: SignedDuration::from_secs(1),
        })
        .unwrap_err();
        assert!(matches!(error, AdminError::ClockBehind), "{error}");
        assert_eq!(error.exit_code(), ExitCode::Busy);
    }

    #[test]
    fn each_claim_ended_is_named_and_counted() {
        let claim = ExpiredClaim {
            task: "uwb-3".parse().unwrap(),
            holder: "mac:w1".parse().unwrap(),
        };
        let mut out = Vec::new();
        report(&mut out, &[claim]).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "expired uwb-3, held by mac:w1\nclaims ended: 1\n"
        );
        let mut out = Vec::new();
        report(&mut out, &[]).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "no task was claimed\n");
    }
}
