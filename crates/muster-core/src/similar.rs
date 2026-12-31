//! When two tasks look like the same work, from their titles alone (docs/duplicate-tasks.md,
//! "What similar means"). The words of a title and their weights come from the search index,
//! whose analyzer this crate can't call; the rule is here.

use std::collections::{BTreeMap, BTreeSet};

use crate::{Outcome, Status};

/// The least [`similarity`] at which two titles are similar. The lowest pair of tasks known to
/// be the same work scores about 0.45 (docs/duplicate-tasks.md, "What similar means").
pub const SIMILAR_SCORE: f64 = 0.40;

/// The fewest terms two similar titles share.
pub const SIMILAR_TERMS: usize = 2;

/// How many similar tasks a create names.
pub const SIMILAR_NAMED: usize = 3;

/// How many tasks a lookup judges: those whose titles share the most weight with the new one.
/// In two replays of a project's tasks the best match was always among the first 10.
pub const SIMILAR_CANDIDATES: usize = 50;

/// The label of an audit task (docs/development/audit.md). An audit's title repeats the title
/// of the task it audits, so an audit is never similar to anything.
pub const AUDIT_LABEL: &str = "audit";

/// A title as the rule reads it: its distinct terms, each with its weight, and the numbers it
/// cites.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WeighedTitle {
    terms: BTreeMap<String, f64>,
    cites: BTreeSet<String>,
}

impl WeighedTitle {
    /// `title`, whose terms the search index weighs as `terms`: each term's weight is its
    /// rarity among the titles, over 0. A repeated term counts once.
    pub fn new(title: &str, terms: impl IntoIterator<Item = (String, f64)>) -> Self {
        Self {
            terms: terms.into_iter().collect(),
            cites: cited(title),
        }
    }

    fn weight(&self) -> f64 {
        self.terms.values().sum()
    }
}

/// The numbers `title` cites as `#N`, without leading zeros. A `#` before letters, or before
/// digits that letters follow (`#12ab`), cites none.
fn cited(title: &str) -> BTreeSet<String> {
    title
        .split('#')
        .skip(1)
        .filter_map(|rest| {
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            let (digits, after) = rest.split_at(end);
            let whole = !after.starts_with(|c: char| c.is_alphanumeric());
            (whole && !digits.is_empty()).then(|| digits.trim_start_matches('0').to_owned())
        })
        .collect()
}

/// How much of two titles' weight the terms they share carry: twice the weight of the shared
/// terms over the weight of both titles' terms, from 0 to 1. 0 for two titles with no term.
///
/// ```
/// use muster_core::{WeighedTitle, similarity};
///
/// let title = |terms: &[(&str, f64)]| {
///     WeighedTitle::new("", terms.iter().map(|&(t, w)| (t.to_owned(), w)))
/// };
/// let relay = title(&[("relay", 3.0), ("restart", 1.0)]);
/// let outage = title(&[("relay", 3.0), ("outag", 5.0)]);
/// assert_eq!(similarity(&relay, &outage), 0.5);
/// ```
pub fn similarity(a: &WeighedTitle, b: &WeighedTitle) -> f64 {
    let shared: f64 = a
        .terms
        .iter()
        .filter_map(|(term, weight)| b.terms.get(term).map(|other| weight + other))
        .sum();
    let both = a.weight() + b.weight();
    if both > 0.0 { shared / both } else { 0.0 }
}

/// The two titles' [`similarity`] if they are similar: it is [`SIMILAR_SCORE`] or more, they
/// share at least [`SIMILAR_TERMS`] terms, and they don't cite different numbers. Two titles
/// that both cite a `#N` and share none are about different things ("nits after #863", "nits
/// after #812").
///
/// The caller compares tasks of one project only, and no audits ([`is_audit`]).
pub fn similar_titles(a: &WeighedTitle, b: &WeighedTitle) -> Option<f64> {
    let shared = a.terms.keys().filter(|t| b.terms.contains_key(*t)).count();
    let other_numbers = !a.cites.is_empty() && !b.cites.is_empty() && a.cites.is_disjoint(&b.cites);
    let score = similarity(a, b);
    (score >= SIMILAR_SCORE && shared >= SIMILAR_TERMS && !other_numbers).then_some(score)
}

/// Whether a task is an audit, which is never similar to another: it has the label
/// [`AUDIT_LABEL`], or it `serves` a run.
pub fn is_audit(labels: &BTreeSet<String>, serves: bool) -> bool {
    serves || labels.contains(AUDIT_LABEL)
}

/// Whether a task with this status and outcome was closed as a duplicate, so the task its
/// `duplicates` edges lead to is named in its place.
pub fn is_closed_duplicate(status: Status, outcome: Option<Outcome>) -> bool {
    status == Status::Closed && outcome == Some(Outcome::Duplicate)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use proptest::test_runner::{Config as ProptestConfig, RngAlgorithm, RngSeed};

    use super::*;

    /// `title`, each of whose words, split at spaces, is a term of weight 1.
    fn plain(title: &str) -> WeighedTitle {
        WeighedTitle::new(title, title.split(' ').map(|word| (word.to_owned(), 1.0)))
    }

    fn weighed(terms: &[(&str, f64)]) -> WeighedTitle {
        WeighedTitle::new("", terms.iter().map(|&(t, w)| (t.to_owned(), w)))
    }

    #[test]
    fn a_title_is_similar_from_the_threshold_up() {
        // Two shared terms of weight 2, and as much again apart as puts the score at 0.40.
        let new = weighed(&[("relay", 1.0), ("fails", 1.0), ("load", 3.0)]);
        let at = weighed(&[("relay", 1.0), ("fails", 1.0), ("slow", 3.0)]);
        let below = weighed(&[("relay", 1.0), ("fails", 1.0), ("slow", 3.01)]);
        assert!((similarity(&new, &at) - SIMILAR_SCORE).abs() < 1e-12);
        assert_eq!(similar_titles(&new, &at), Some(similarity(&new, &at)));
        assert!(similarity(&new, &below) < SIMILAR_SCORE);
        assert_eq!(similar_titles(&new, &below), None);
    }

    #[test]
    fn a_rare_word_counts_for_more_than_a_common_one() {
        let new = weighed(&[("relay", 0.5), ("in", 0.1), ("okapi", 7.0)]);
        let rare = weighed(&[("okapi", 7.0), ("in", 0.1), ("gate", 2.0)]);
        let common = weighed(&[("relay", 0.5), ("in", 0.1), ("gate", 2.0)]);
        assert!(similar_titles(&new, &rare).is_some());
        assert_eq!(similar_titles(&new, &common), None);
    }

    #[test]
    fn one_shared_term_is_too_few_whatever_it_weighs() {
        let one = plain("relay");
        assert!((similarity(&one, &one) - 1.0).abs() < 1e-12);
        assert_eq!(similar_titles(&one, &one), None);
        assert!(similar_titles(&plain("relay fails"), &plain("fails relay")).is_some());
    }

    #[test]
    fn titles_that_cite_different_numbers_are_about_different_things() {
        for (a, b, similar) in [
            ("nits after #863", "nits after #812", false),
            ("nits after #863", "nits after #863", true),
            ("nits after #863", "nits after merge", true),
            (
                "nits after #863 (GitHub #9)",
                "nits after #812 (GitHub #9)",
                true,
            ),
            ("nits after #0863", "nits after #863", true),
            // Not a number, so it cites none.
            ("nits after #86a", "nits after #812", true),
            ("nits after # 863", "nits after #812", true),
            ("nits after #863's audit", "nits after #812's audit", false),
        ] {
            assert_eq!(
                similar_titles(&plain(a), &plain(b)).is_some(),
                similar,
                "{a} | {b}"
            );
        }
    }

    #[test]
    fn a_title_with_no_term_is_like_nothing() {
        assert!(similarity(&plain("relay"), &weighed(&[])).abs() < 1e-12);
        assert!(similarity(&weighed(&[]), &weighed(&[])).abs() < 1e-12);
        assert_eq!(similar_titles(&weighed(&[]), &weighed(&[])), None);
    }

    #[test]
    fn an_audit_is_one_by_its_label_or_by_what_it_serves() {
        let labels = |all: &[&str]| all.iter().map(|&l| l.to_owned()).collect();
        assert!(is_audit(&labels(&["ci", "audit"]), false));
        assert!(is_audit(&labels(&[]), true));
        assert!(!is_audit(&labels(&["audits", "ci"]), false));
    }

    #[test]
    fn only_a_task_closed_as_duplicate_is_a_closed_duplicate() {
        assert!(is_closed_duplicate(
            Status::Closed,
            Some(Outcome::Duplicate)
        ));
        assert!(!is_closed_duplicate(Status::Closed, Some(Outcome::Done)));
        assert!(!is_closed_duplicate(Status::Open, None));
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            rng_algorithm: RngAlgorithm::ChaCha,
            rng_seed: RngSeed::Fixed(0xD0B),
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// The score is from 0 to 1, the same both ways, 1 for a title and itself, and 0 when
        /// nothing is shared.
        #[test]
        fn the_score_is_a_share_and_the_same_both_ways(
            weights in prop::collection::vec(0.01_f64..20.0, 12),
            a in prop::collection::btree_set(0_usize..12, 1..8),
            b in prop::collection::btree_set(0_usize..12, 1..8),
        ) {
            let title = |terms: &BTreeSet<usize>| {
                WeighedTitle::new("", terms.iter().map(|&t| (format!("t{t}"), weights[t])))
            };
            let (x, y) = (title(&a), title(&b));
            let score = similarity(&x, &y);
            prop_assert!((0.0..=1.0 + 1e-9).contains(&score), "{}", score);
            prop_assert!((score - similarity(&y, &x)).abs() < 1e-9);
            prop_assert!((similarity(&x, &x) - 1.0).abs() < 1e-9);
            prop_assert_eq!(a.is_disjoint(&b), score.abs() < 1e-12);
            prop_assert_eq!(
                similar_titles(&x, &y).is_some(),
                score >= SIMILAR_SCORE && a.intersection(&b).count() >= SIMILAR_TERMS
            );
        }
    }
}
