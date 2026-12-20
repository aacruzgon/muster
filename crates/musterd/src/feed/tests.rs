//! The follower's rule on made-up pages: where each read starts, and what each page
//! delivers.

use super::*;

/// The stamp `ms` milliseconds after `base`'s millisecond.
fn at(base: u64, ms: u64) -> Versionstamp {
    Versionstamp::from_raw((base + ms) << 16)
}

fn sets(stamps: impl IntoIterator<Item = Versionstamp>) -> Vec<ChangeSet> {
    stamps
        .into_iter()
        .map(|versionstamp| ChangeSet {
            projects: Vec::new(),
            versionstamp,
            entries: Vec::new(),
        })
        .collect()
}

/// Delivers what `page` sorts out as fresh, and returns their stamps.
fn deliver(follower: &mut Follower, page: Vec<ChangeSet>) -> Vec<Versionstamp> {
    let Page { fresh, end } = follower.sort(page);
    let stamps: Vec<Versionstamp> = fresh.iter().map(|set| set.versionstamp).collect();
    for stamp in &stamps {
        follower.delivered(*stamp);
    }
    follower.finish(end);
    stamps
}

const BASE: u64 = 1_800_000_000_000;

const NONE: [Versionstamp; 0] = [];

/// A reading of the overlap never starts before the first read did: with no cursor, the
/// change sets before the starting point aren't delivered, however close to it they are.
#[test]
fn a_reading_of_the_overlap_never_starts_before_the_first_read() {
    let start = at(BASE, 0);
    let mut follower = Follower::new(start, start);
    assert_eq!(follower.since(), start);
    let delivered = deliver(&mut follower, sets([at(BASE, 1)]));
    assert_eq!(delivered, [at(BASE, 1)]);
    assert_eq!(follower.catching_up(), None, "a short page");
    // `OVERLAP` before the newest stamp is before the start.
    assert_eq!(follower.since(), start);
}

/// A catch-up through full pages goes back to the overlap at the first change set more than
/// `CATCH_UP_SPAN` past the newest stamp read, and the bound then moves past that change
/// set, so the reading of the overlap delivers it.
#[test]
fn a_catch_up_goes_back_to_the_overlap_past_the_span() {
    let page = usize::try_from(PAGE.get()).unwrap();
    let cursor = at(BASE, 10_000);
    let mut follower = Follower::new(cursor.saturating_sub(OVERLAP), cursor);
    // A full page 10 ms apart, up to the bound: all delivered, and the next read goes on.
    let first: Vec<Versionstamp> = (1..=100).map(|i| at(BASE, 10_000 + 10 * i)).collect();
    assert_eq!(first.len(), page);
    assert_eq!(follower.since(), cursor.saturating_sub(OVERLAP));
    assert_eq!(deliver(&mut follower, sets(first.clone())), first);
    let next = first.last().unwrap().next().unwrap();
    assert_eq!(follower.catching_up(), Some(next));
    // The next full page lies past the bound: nothing delivered, the overlap read at once.
    assert_eq!(follower.since(), next);
    let second: Vec<Versionstamp> = (101..=200).map(|i| at(BASE, 10_000 + 10 * i)).collect();
    assert_eq!(deliver(&mut follower, sets(second.clone())), NONE);
    let overlap = first.last().unwrap().saturating_sub(OVERLAP);
    assert_eq!(follower.catching_up(), Some(overlap));
    // That reading finds the first page again, all delivered, and goes on past it to the
    // second, now under the bound.
    assert_eq!(follower.since(), overlap);
    assert_eq!(deliver(&mut follower, sets(first)), NONE);
    assert_eq!(follower.catching_up(), Some(next));
    assert_eq!(follower.since(), next);
    assert_eq!(deliver(&mut follower, sets(second.clone())), second);
}

/// A read cut short (a page that failed after the read had change sets) goes on from its last
/// change set at once, as a full page does; the same short page not cut short is the end of
/// the feed for now, and the next read goes back to the overlap at the next poll.
#[test]
fn a_read_cut_short_goes_on_past_its_last_change_set() {
    let start = at(BASE, 0);
    let short = [at(BASE, 1), at(BASE, 2)];

    let mut follower = Follower::new(start, start);
    let _ = follower.since();
    let Page { fresh, end } = follower.sort_read(sets(short), true);
    for set in &fresh {
        follower.delivered(set.versionstamp);
    }
    follower.finish(end);
    assert_eq!(follower.catching_up(), at(BASE, 2).next());

    let mut follower = Follower::new(start, start);
    let _ = follower.since();
    let Page { fresh, end } = follower.sort_read(sets(short), false);
    for set in &fresh {
        follower.delivered(set.versionstamp);
    }
    follower.finish(end);
    assert_eq!(follower.catching_up(), None);
}
