//! How the notifier and `GET /v1/stream` follow the change feed (ADR 0004): where each read
//! starts, which change sets a page brings that are new, and when a catch-up goes back to
//! the overlap. Both readers share it, so both keep the same promise: no commit that becomes
//! visible within `OVERLAP - CATCH_UP_SPAN` (4 s) of its stamp is skipped, even when a burst
//! keeps every page full.
//!
//! A reader asks [`Follower::since`] where to read, reads one page ([`PAGE`]) there, hands it
//! to [`Follower::sort`], delivers the change sets that come back fresh, each with
//! [`Follower::delivered`], and then calls [`Follower::finish`]. A reader that fails part
//! way skips `finish`, and its next read goes back to the overlap.

use std::collections::BTreeSet;

use jiff::SignedDuration;
use muster_core::Versionstamp;
use muster_store::ChangeSet;

use crate::notifier::{CATCH_UP_SPAN, OVERLAP, PAGE};

/// A reader's place in the change feed.
#[derive(Debug)]
pub struct Follower {
    /// Where the first read starts, and the earliest any read starts: the overlap before a
    /// cursor, or the clock. Nothing stamped before it is delivered.
    first: Versionstamp,
    /// The newest stamp delivered.
    newest: Option<Versionstamp>,
    /// Where the next read starts while the reader catches up: past the last full page.
    catching_up: Option<Versionstamp>,
    /// The last stamp a catch-up delivers before it reads the overlap again:
    /// [`CATCH_UP_SPAN`] past `seen` when the last reading of the overlap began.
    bound: Versionstamp,
    /// The newest stamp any read of the feed has returned, delivered or not.
    seen: Versionstamp,
    /// The stamps delivered within the overlap before `newest`.
    delivered: BTreeSet<Versionstamp>,
}

/// One page, sorted: the change sets to deliver, and how the page ended.
#[derive(Debug)]
pub struct Page {
    /// The change sets not delivered yet, up to the bound, oldest first.
    pub fresh: Vec<ChangeSet>,
    /// How it ended, for [`Follower::finish`].
    pub end: PageEnd,
}

/// How a page ended.
#[derive(Debug, Clone, Copy)]
pub struct PageEnd {
    /// It held a change set past the bound.
    past_bound: bool,
    /// Where the next page starts, when this one was full.
    next: Option<Versionstamp>,
}

impl Follower {
    /// A follower whose first read starts at `first`. `seen` is the newest stamp known to
    /// have been read: a cursor, which a read returned before it was handed out, or with no
    /// cursor `first` itself, past which nothing has been read. A stamp no read has returned
    /// would let the first catch-up run past a commit that is still to become visible.
    pub fn new(first: Versionstamp, seen: Versionstamp) -> Self {
        Self {
            first,
            newest: None,
            catching_up: None,
            // The first read starts from `first` as a reading of the overlap does.
            bound: stamp_after(seen, CATCH_UP_SPAN),
            seen,
            delivered: BTreeSet::new(),
        }
    }

    /// The newest stamp delivered.
    pub fn newest(&self) -> Option<Versionstamp> {
        self.newest
    }

    /// Where the next read starts while the reader catches up; `None` when it reads the
    /// overlap next, at its next poll.
    pub fn catching_up(&self) -> Option<Versionstamp> {
        self.catching_up
    }

    /// Where the next read starts: past the last full page while the reader catches up,
    /// otherwise the overlap. Until [`Follower::finish`], the read after it reads the
    /// overlap.
    pub fn since(&mut self) -> Versionstamp {
        match self.catching_up.take() {
            Some(next) => next,
            None => self.reread(),
        }
    }

    /// Sorts a page read from [`Follower::since`]: drops the change sets already delivered,
    /// and those past the bound.
    ///
    /// A catch-up delivers nothing past the bound: at the first change set beyond it, it
    /// reads the overlap again at once, from `OVERLAP` before the newest stamp delivered,
    /// and the bound moves to [`CATCH_UP_SPAN`] past the newest stamp read so far (`seen`),
    /// which is past that change set, so the catch-up always moves on. No commit that
    /// becomes visible within `OVERLAP - CATCH_UP_SPAN` of its stamp `s` is skipped, and no
    /// clock is read. A read returns only stamps that exist when it is made, so once a read
    /// has returned a stamp past `s + visible`, `s` is visible to every read after it; until
    /// then `seen`, and with it every bound set and every stamp delivered, stays under
    /// `s + visible + CATCH_UP_SPAN`. The first reading of the overlap after that read (at
    /// the bound, or at a poll once a page comes back short) therefore starts at or before
    /// `s` and finds it. If no such read comes, the writes have stopped, the pages come back
    /// short, and each poll reads the overlap from before `s` until it is visible.
    pub fn sort(&mut self, page: Vec<ChangeSet>) -> Page {
        self.sort_read(page, false)
    }

    /// [`Follower::sort`] for a read that may have been cut short
    /// ([`muster_store::FeedPaging::cut_short`]): a page that failed, or a read that ran
    /// short of time, after it had the change sets it returned. Such a read counts as a full
    /// page, so the reader goes on past its last change set at once instead of reading the
    /// overlap again at the next poll, and each read after a failed page moves the reader on
    /// (GitHub #459).
    pub fn sort_read(&mut self, page: Vec<ChangeSet>, cut_short: bool) -> Page {
        let full = cut_short || page.len() >= usize::try_from(PAGE.get()).unwrap_or(usize::MAX);
        let last = page.last().map(|set| set.versionstamp);
        if let Some(last) = last {
            self.seen = self.seen.max(last);
        }
        let mut fresh: Vec<ChangeSet> = page
            .into_iter()
            .filter(|set| !self.delivered.contains(&set.versionstamp))
            .collect();
        let past_bound = fresh.iter().position(|set| set.versionstamp > self.bound);
        if let Some(at) = past_bound {
            fresh.truncate(at);
        }
        Page {
            fresh,
            end: PageEnd {
                past_bound: past_bound.is_some(),
                next: last.and_then(Versionstamp::next).filter(|_| full),
            },
        }
    }

    /// Records a change set delivered.
    pub fn delivered(&mut self, stamp: Versionstamp) {
        self.delivered.insert(stamp);
        self.newest = Some(self.newest.map_or(stamp, |n| n.max(stamp)));
    }

    /// Ends a page whose fresh change sets were all delivered: a page past the bound reads
    /// the overlap again at once, a full one goes on past its end, and a short one reads the
    /// overlap at the next poll.
    pub fn finish(&mut self, end: PageEnd) {
        if let Some(newest) = self.newest {
            let floor = newest.saturating_sub(OVERLAP);
            self.delivered.retain(|stamp| *stamp >= floor);
        }
        self.catching_up = if end.past_bound {
            Some(self.reread())
        } else {
            end.next
        };
    }

    /// Where a reading of the overlap starts, `OVERLAP` before the newest stamp delivered
    /// but never before `first`; the catch-up from it delivers up to [`CATCH_UP_SPAN`] past
    /// the newest stamp read.
    fn reread(&mut self) -> Versionstamp {
        self.bound = stamp_after(self.seen, CATCH_UP_SPAN);
        self.newest
            .map_or(self.first, |newest| newest.saturating_sub(OVERLAP))
            .max(self.first)
    }
}

/// The first stamp `by` after `stamp`'s millisecond, in stamp space.
pub(crate) fn stamp_after(stamp: Versionstamp, by: SignedDuration) -> Versionstamp {
    let by = u64::try_from(by.as_millis()).unwrap_or(0);
    let millis = stamp.unix_millis().saturating_add(by);
    Versionstamp::from_raw(millis.saturating_mul(1 << 16))
}

#[cfg(test)]
mod tests;
