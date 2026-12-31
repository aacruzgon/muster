//! A task's place among its siblings, as a text that sorts between its neighbours' (a
//! fractional index): a move writes one rank, and no sibling is renumbered.

use core::fmt;

use serde::{Deserialize, Serialize};

/// A task's rank: 1 to [`Rank::MAX_CHARS`] digits and lowercase letters, compared as text. It
/// never ends in `0`, since nothing sorts between `a` and `a0`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Rank(String);

/// A text that isn't a rank, or a place no rank fits in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RankError {
    /// The text is empty.
    #[error("rank is empty")]
    Empty,
    /// The text is longer than [`Rank::MAX_CHARS`] characters.
    #[error("rank is longer than 128 characters")]
    TooLong,
    /// The text holds something other than a digit or a lowercase letter.
    #[error("rank contains {found:?}, which isn't allowed")]
    BadCharacter {
        /// The first such character.
        found: char,
    },
    /// The text ends in `0`.
    #[error("rank ends in 0")]
    EndsInZero,
    /// The neighbours aren't in order, or are the same.
    #[error("the ranks to go between aren't in order")]
    OutOfOrder,
    /// Every rank between the neighbours is longer than [`Rank::MAX_CHARS`] characters.
    #[error("no rank of 128 characters fits there")]
    NoRoom,
}

const DIGITS: [u8; 36] = *b"0123456789abcdefghijklmnopqrstuvwxyz";
const BASE: u8 = 36;
/// How many digits a rank before the first or after the last sibling counts in. Halving what is
/// left instead would use up the 128 characters in a few hundred moves to the end; counting
/// takes over a million, four digits at a time.
const BLOCK: usize = 4;
/// The largest number a block holds.
const LAST: u32 = 36 * 36 * 36 * 36 - 1;

impl Rank {
    /// The longest rank, in characters.
    pub const MAX_CHARS: usize = 128;

    /// Validates a rank.
    ///
    /// # Errors
    /// The first rule the text breaks.
    pub fn new(s: impl Into<String>) -> Result<Self, RankError> {
        let s = s.into();
        if s.is_empty() {
            return Err(RankError::Empty);
        }
        if s.chars().count() > Self::MAX_CHARS {
            return Err(RankError::TooLong);
        }
        if let Some(found) = s
            .chars()
            .find(|c| !(c.is_ascii_digit() || c.is_ascii_lowercase()))
        {
            return Err(RankError::BadCharacter { found });
        }
        if s.ends_with('0') {
            return Err(RankError::EndsInZero);
        }
        Ok(Self(s))
    }

    /// The rank's text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// A rank after `low` and before `high`; with neither, the first rank there is, and with
    /// one, a rank that leaves room for many more on that side.
    ///
    /// # Errors
    /// [`RankError::OutOfOrder`] when `low` isn't before `high`, and [`RankError::NoRoom`] when
    /// no rank between them is short enough.
    pub fn between(low: Option<&Self>, high: Option<&Self>) -> Result<Self, RankError> {
        let digits = match (low.map(Self::digits), high.map(Self::digits)) {
            (None, None) => vec![BASE / 2],
            (Some(low), None) => after(&low),
            (None, Some(high)) => before(&high),
            (Some(low), Some(high)) if low < high => middle(&low, &high),
            (Some(_), Some(_)) => return Err(RankError::OutOfOrder),
        };
        if digits.len() > Self::MAX_CHARS {
            return Err(RankError::NoRoom);
        }
        let text = digits.iter().map(|d| char::from(DIGITS[usize::from(*d)]));
        Self::new(text.collect::<String>())
    }

    /// Its characters as the numbers 0 to 35.
    fn digits(&self) -> Vec<u8> {
        let value = |b: u8| match b {
            b'0'..=b'9' => b - b'0',
            // `new` lets nothing else in but `a` to `z`.
            _ => b - b'a' + 10,
        };
        self.0.bytes().map(value).collect()
    }
}

/// The number in the block of `digits` that starts at `at`, as if they went on in zeros.
fn block(digits: &[u8], at: usize) -> u32 {
    (at..at + BLOCK).fold(0, |n, i| {
        n * u32::from(BASE) + u32::from(digits.get(i).copied().unwrap_or(0))
    })
}

/// `digits` as far as `at`, as if they went on in zeros, and `n` in the block there, without the
/// zeros it ends in.
fn with_block(digits: &[u8], at: usize, n: u32) -> Vec<u8> {
    let mut out: Vec<u8> = digits.iter().copied().take(at).collect();
    out.resize(at, 0);
    let mut left = n;
    let mut last = [0; BLOCK];
    for digit in last.iter_mut().rev() {
        // Under 36, so it fits.
        *digit = u8::try_from(left % u32::from(BASE)).unwrap_or(0);
        left /= u32::from(BASE);
    }
    out.extend(last);
    while out.last() == Some(&0) {
        out.pop();
    }
    out
}

/// The next number up from `low`, in the first block that isn't full.
fn after(low: &[u8]) -> Vec<u8> {
    let mut at = 0;
    while block(low, at) == LAST {
        at += BLOCK;
    }
    with_block(low, at, block(low, at) + 1)
}

/// The next number down from `high`, in the first block that isn't zero. A rank can't be zero to
/// its end, so below 1 it goes on in the middle of the next digit.
fn before(high: &[u8]) -> Vec<u8> {
    let mut at = 0;
    // `high` doesn't end in zero, so some block isn't zero.
    while block(high, at) == 0 {
        at += BLOCK;
    }
    match block(high, at) {
        1 => {
            let mut out = vec![0; at + BLOCK];
            out.push(BASE / 2);
            out
        }
        n => with_block(high, at, n - 1),
    }
}

/// The digits halfway between `low` and `high`, with as few as it takes. `low` is before `high`.
fn middle(low: &[u8], high: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    // Past the digit where it goes below `high`, nothing bounds it from above.
    let mut high = Some(high);
    for i in 0.. {
        let l = low.get(i).copied().unwrap_or(0);
        let h = high.map_or(BASE, |high| high.get(i).copied().unwrap_or(0));
        if h > l + 1 {
            out.push(l.midpoint(h));
            break;
        }
        if h == l + 1 {
            if high.is_some_and(|high| high.len() > i + 1) {
                out.push(h);
                break;
            }
            high = None;
        }
        out.push(l);
    }
    out
}

impl TryFrom<String> for Rank {
    type Error = RankError;
    fn try_from(s: String) -> Result<Self, RankError> {
        Self::new(s)
    }
}

impl From<Rank> for String {
    fn from(r: Rank) -> Self {
        r.0
    }
}

impl fmt::Display for Rank {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rank(s: &str) -> Rank {
        Rank::new(s).unwrap()
    }

    fn between(low: Option<&str>, high: Option<&str>) -> Result<String, RankError> {
        let (low, high) = (low.map(rank), high.map(rank));
        Rank::between(low.as_ref(), high.as_ref()).map(String::from)
    }

    #[test]
    fn a_rank_is_1_to_128_digits_and_letters_that_dont_end_in_zero() {
        assert_eq!(Rank::new(""), Err(RankError::Empty));
        assert!(Rank::new("z".repeat(128)).is_ok());
        assert_eq!(Rank::new("z".repeat(129)), Err(RankError::TooLong));
        for (text, found) in [("iA", 'A'), ("i-1", '-'), ("é", 'é'), (" i", ' ')] {
            assert_eq!(Rank::new(text), Err(RankError::BadCharacter { found }));
        }
        assert_eq!(Rank::new("i0"), Err(RankError::EndsInZero));
        assert!(serde_json::from_str::<Rank>(r#""0""#).is_err());
        assert_eq!(serde_json::to_string(&rank("i1")).unwrap(), r#""i1""#);
    }

    #[test]
    fn a_rank_goes_between_its_neighbours() {
        for (low, high, want) in [
            (None, None, "i"),
            // At either end it counts.
            (Some("i"), None, "i001"),
            (Some("i001"), None, "i002"),
            (Some("i00z"), None, "i01"),
            (Some("i001k"), None, "i002"),
            (Some("zzzz"), None, "zzzz0001"),
            (None, Some("i"), "hzzz"),
            (None, Some("0001"), "0000i"),
            (None, Some("0000i"), "0000hzzz"),
            // Between two it halves.
            (Some("a"), Some("c"), "b"),
            (Some("a"), Some("b"), "ai"),
            (Some("a"), Some("b1"), "b"),
            (Some("a"), Some("a1"), "a0i"),
            (Some("az"), Some("b"), "azi"),
            (Some("i"), Some("i001"), "i000i"),
        ] {
            assert_eq!(between(low, high).as_deref(), Ok(want), "{low:?} {high:?}");
        }
        for (low, high) in [("b", "a"), ("a", "a")] {
            assert_eq!(between(Some(low), Some(high)), Err(RankError::OutOfOrder));
        }
    }

    /// Moves into the same gap: always next to the one that came before, or next to the one that
    /// was there, the two worst cases.
    #[test]
    fn one_gap_takes_hundreds_of_moves_and_then_says_there_is_no_room() {
        let (first, last) = (rank("a"), rank("b"));
        for up in [true, false] {
            let (mut low, mut high) = (first.clone(), last.clone());
            let mut moves = 0;
            let refused = loop {
                match Rank::between(Some(&low), Some(&high)) {
                    Ok(new) => {
                        assert!(low < new && new < high, "{low} {new} {high}");
                        moves += 1;
                        *(if up { &mut low } else { &mut high }) = new;
                    }
                    Err(e) => break e,
                }
            };
            assert_eq!(refused, RankError::NoRoom);
            assert!(moves >= 500, "{moves} moves");
        }
    }

    #[test]
    fn a_thousand_moves_to_either_end_keep_ranks_short() {
        let (mut low, mut high) = (rank("i"), rank("i"));
        for _ in 0..1_000 {
            let below = Rank::between(None, Some(&low)).unwrap();
            let above = Rank::between(Some(&high), None).unwrap();
            assert!(below < low && above > high);
            (low, high) = (below, above);
        }
        assert!(low.as_str().len() <= 4 && high.as_str().len() <= 4);
        // Where even counting has no block left, it says so.
        let full = rank(&"z".repeat(128));
        assert_eq!(Rank::between(Some(&full), None), Err(RankError::NoRoom));
        let least = rank(&format!("{}1", "0".repeat(127)));
        assert_eq!(Rank::between(None, Some(&least)), Err(RankError::NoRoom));
    }
}
