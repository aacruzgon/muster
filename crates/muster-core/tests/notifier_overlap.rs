//! The notifier's overlap rule (ADR 0004), checked on a model of the change feed.
//!
//! SurrealDB takes a commit's versionstamp when the commit starts and shows its
//! changes when it finishes, so a lower stamp can become visible after a higher one
//! (docs/spikes/p0-4.md). The notifier delivers each change set as soon as it reads
//! it, starts every poll at an overlap before the newest stamp it has seen
//! ([`Versionstamp::saturating_sub`]), drops the stamps it has already delivered, and
//! keeps only the delivered stamps a later read can still reach. After a restart it
//! starts at the overlap before its saved cursor, with an empty set.
//!
//! The model: commits start at a clock that runs forward, several in one millisecond,
//! and each becomes visible some time later. The feed answers a page with the
//! visible change sets at or after `SINCE`, in stamp order, up to `LIMIT`, and each
//! page takes time, so commits keep appearing while a poll pages. From a fixed seed,
//! every run checks that:
//!
//! - every commit is delivered while its lateness, plus the time one poll takes, is
//!   within the overlap;
//! - a stamp is delivered twice only across a restart;
//! - the set of delivered stamps holds nothing below the next read's start.
//!
//! Two controls show the model can see each failure: a lateness beyond the overlap
//! loses commits, and a set bounded more tightly than the reads repeats them.

use std::collections::{BTreeMap, BTreeSet};

use jiff::SignedDuration;
use muster_core::Versionstamp;

const RUNS: usize = 300;
const COMMITS: usize = 300;
const OVERLAP: SignedDuration = SignedDuration::from_secs(5);
/// 2026-11-24, in Unix milliseconds.
const EPOCH_MS: u64 = 1_795_500_000_000;

/// xorshift64*, from a fixed seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in `lo..=hi`.
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo + 1)
    }
}

/// How a run is shaped.
#[derive(Clone, Copy)]
struct Shape {
    /// The longest a commit takes to become visible after its stamp, in ms.
    max_lateness: u64,
    /// One restart in this many polls, or never.
    restart_one_in: Option<u64>,
    /// How far below the newest stamp the notifier forgets delivered stamps; the
    /// rule is the overlap itself.
    forget_after: SignedDuration,
}

/// What a run saw.
#[derive(Default)]
struct Outcome {
    lost: usize,
    repeated_without_restart: usize,
    repeated_across_restart: usize,
}

/// The change feed: each commit's stamp and the instant (ms) it becomes visible.
struct Feed(BTreeMap<Versionstamp, u64>);

impl Feed {
    /// Commits a few milliseconds apart, several in one millisecond at times.
    fn new(rng: &mut Rng, max_lateness: u64) -> Self {
        let mut commits = BTreeMap::new();
        let (mut ms, mut counter) = (EPOCH_MS, 0_u64);
        for _ in 0..COMMITS {
            let step = rng.range(0, 40);
            if step == 0 {
                counter += 1;
            } else {
                ms += step;
                counter = 0;
            }
            // A few commits are as late as the shape allows; most are quick.
            let lateness = if rng.range(0, 9) == 0 {
                rng.range(0, max_lateness)
            } else {
                rng.range(0, 30)
            };
            commits.insert(Versionstamp::from_raw((ms << 16) + counter), ms + lateness);
        }
        Self(commits)
    }

    /// `SHOW CHANGES ... SINCE since LIMIT limit`, read at `now`.
    fn page(&self, since: Versionstamp, limit: usize, now: u64) -> Vec<Versionstamp> {
        self.0
            .range(since..)
            .filter(|&(_, &visible)| visible <= now)
            .map(|(&s, _)| s)
            .take(limit)
            .collect()
    }

    fn last_visible(&self) -> u64 {
        self.0.values().copied().max().unwrap()
    }
}

/// The notifier as ADR 0004 describes it.
struct Notifier {
    forget_after: SignedDuration,
    delivered: BTreeSet<Versionstamp>,
    newest: Option<Versionstamp>,
    /// The saved cursor: the last stamp delivered, plus one.
    cursor: Option<Versionstamp>,
}

impl Notifier {
    fn new(forget_after: SignedDuration) -> Self {
        Self {
            forget_after,
            delivered: BTreeSet::new(),
            newest: None,
            cursor: None,
        }
    }

    /// A restart: the set and the newest stamp are gone; the cursor was saved.
    fn restart(&mut self) {
        self.delivered.clear();
        self.newest = self.cursor;
    }

    /// One poll, starting at `now`; returns the stamps it delivered, and the time it
    /// finished.
    fn poll(&mut self, feed: &Feed, rng: &mut Rng, mut now: u64) -> (Vec<Versionstamp>, u64) {
        let start = self
            .newest
            .map_or(Versionstamp::ZERO, |n| n.saturating_sub(OVERLAP));
        let limit = usize::try_from(rng.range(5, 20)).unwrap();
        let mut since = start;
        let mut out = Vec::new();
        loop {
            let page = feed.page(since, limit, now);
            for &s in &page {
                if self.delivered.insert(s) {
                    out.push(s);
                }
                self.newest = self.newest.max(Some(s));
            }
            if page.len() < limit {
                break;
            }
            since = page.last().unwrap().next().unwrap();
            now += rng.range(0, 20);
        }
        if let Some(newest) = self.newest {
            let floor = newest.saturating_sub(self.forget_after);
            self.delivered.retain(|&s| s >= floor);
            // The set never holds a stamp the next read can't reach.
            if self.forget_after == OVERLAP {
                let next_start = newest.saturating_sub(OVERLAP);
                assert!(self.delivered.iter().all(|&s| s >= next_start));
            }
        }
        if let Some(&last) = out.last() {
            self.cursor = last.next();
        }
        (out, now)
    }
}

fn run(rng: &mut Rng, shape: Shape) -> Outcome {
    let feed = Feed::new(rng, shape.max_lateness);
    let mut notifier = Notifier::new(shape.forget_after);
    // Every delivery of each stamp, by restart generation.
    let mut deliveries: BTreeMap<Versionstamp, Vec<u32>> = BTreeMap::new();
    let mut generation = 0_u32;
    let mut now = EPOCH_MS;
    // Poll until well past the last commit's visibility.
    let end = feed.last_visible() + 3 * 5_000;
    while now <= end {
        if let Some(n) = shape.restart_one_in
            && rng.range(1, n) == 1
        {
            notifier.restart();
            generation += 1;
        }
        let (out, finished) = notifier.poll(&feed, rng, now);
        for s in out {
            deliveries.entry(s).or_default().push(generation);
        }
        now = finished + rng.range(50, 1_500);
    }
    let mut outcome = Outcome::default();
    for s in feed.0.keys() {
        match deliveries.get(s).map(Vec::as_slice) {
            None => outcome.lost += 1,
            Some([_]) => {}
            Some(gens) => {
                // Within one generation a stamp is never delivered twice.
                if gens.windows(2).any(|w| w[0] == w[1]) {
                    outcome.repeated_without_restart += 1;
                } else {
                    outcome.repeated_across_restart += 1;
                }
            }
        }
    }
    outcome
}

fn runs(seed: u64, shape: Shape) -> Outcome {
    let mut rng = Rng(seed);
    let mut total = Outcome::default();
    for _ in 0..RUNS {
        let o = run(&mut rng, shape);
        total.lost += o.lost;
        total.repeated_without_restart += o.repeated_without_restart;
        total.repeated_across_restart += o.repeated_across_restart;
    }
    total
}

#[test]
fn every_commit_is_delivered_once_while_lateness_is_within_the_overlap() {
    // Lateness up to 3 s (P0.4's worst was 0.78 s), and a poll's paging up to 1 s.
    let o = runs(
        0x9E37_79B9_7F4A_7C15,
        Shape {
            max_lateness: 3_000,
            restart_one_in: None,
            forget_after: OVERLAP,
        },
    );
    assert_eq!(o.lost, 0, "a commit was skipped");
    assert_eq!(o.repeated_without_restart, 0, "a stamp was delivered twice");
    assert_eq!(o.repeated_across_restart, 0);
}

#[test]
fn a_restart_repeats_only_across_the_restart_and_loses_nothing() {
    let o = runs(
        0xD1B5_4A32_D192_ED03,
        Shape {
            max_lateness: 3_000,
            restart_one_in: Some(4),
            forget_after: OVERLAP,
        },
    );
    assert_eq!(o.lost, 0, "a commit was skipped across a restart");
    assert_eq!(o.repeated_without_restart, 0, "a stamp was delivered twice");
    // The overlap after a restart does repeat; rex-agent drops those by event id.
    assert!(
        o.repeated_across_restart > 0,
        "no restart re-read its overlap"
    );
}

#[test]
fn control_lateness_beyond_the_overlap_loses_commits() {
    let o = runs(
        0x2545_F491_4F6C_DD1D,
        Shape {
            max_lateness: 9_000,
            restart_one_in: None,
            forget_after: OVERLAP,
        },
    );
    assert!(o.lost > 0, "the model can't see a skipped commit");
    assert_eq!(o.repeated_without_restart, 0);
}

#[test]
fn control_a_set_bounded_tighter_than_the_reads_repeats_stamps() {
    let o = runs(
        0x0123_4567_89AB_CDEF,
        Shape {
            max_lateness: 3_000,
            restart_one_in: None,
            forget_after: SignedDuration::from_secs(1),
        },
    );
    assert_eq!(o.lost, 0);
    assert!(
        o.repeated_without_restart > 0,
        "the model can't see a repeat"
    );
}
