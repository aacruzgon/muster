//! When the next frame may go to the pane: at once when the pane has parsed every one
//! before it, and otherwise only so far ahead of it.
//!
//! Each frame ends with `CSI 6n`, which the pane answers once it has parsed the frame. The
//! answer is where the cursor is, so each frame leaves the cursor, which isn't shown, at
//! another cell: the answer then names its frame. A reply that comes late, or never, must
//! not hold up a key (GitHub #824), so a frame that answers one may go ahead of it; but a
//! pane that is slow answers late too, and one that is sent more than it parses falls
//! ever further behind. So no more than [`MOST_UNPARSED`] frames wait for it.
//!
//! A pane that has parsed them all, its replies lost, looks the same. So the cursor is asked
//! for again, without a frame, when a reply is overdue: such a pane answers at once, and a
//! slow one when it gets there.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

/// How long a frame waits for the pane to parse the ones before it: past this without a
/// word from it, their replies are taken for lost, and one more frame goes.
pub(crate) const ACK_WAIT: Duration = Duration::from_secs(2);

/// How long a frame that answers an input waits for the reply to the only one unparsed.
/// With another unparsed it waits twice as long, so frames go at about the pace a slow pane
/// parses them.
const OVERTAKE: Duration = Duration::from_millis(100);

/// The most frames that wait for the pane to parse them, however many inputs come: a pane
/// that takes 300 ms over each is then under a second behind.
pub(crate) const MOST_UNPARSED: usize = 3;

/// How many cells the frames take turns to leave the cursor at.
const CELLS: u16 = 32;

/// A cell as the pane names it: its row and column, 1-based.
pub(crate) type Cell = (u16, u16);

/// A question where the cursor is that the pane hasn't answered.
#[derive(Debug, Clone, Copy)]
struct Sent {
    /// Where the cursor was left.
    cell: Cell,
    at: Instant,
    /// It ended a frame, rather than being asked again on its own.
    frame: bool,
}

/// What the next frame goes by: the ones before it, and the input it answers.
#[derive(Debug, Default)]
pub(crate) struct Pace {
    /// When the first input the next frame answers arrived.
    pub(crate) asked: Option<Instant>,
    /// What was sent and not known parsed, the oldest first.
    unparsed: VecDeque<Sent>,
    /// When the pane last answered.
    heard: Option<Instant>,
    /// How many times the cursor was asked for again since the last frame.
    again: u32,
    /// Since the last frame was sent: how long the pane took to answer the last one it
    /// answered, and how many it has parsed whose own replies never came.
    took: Option<Duration>,
    lost: usize,
    /// The cells given out.
    cells: u16,
}

impl Pace {
    /// The cell the next frame leaves the cursor at, on a pane of `cols` by `rows`. Never on
    /// the first row where there is another: a reply from there reads as F3 with a modifier.
    pub(crate) fn cell(&mut self, cols: u16, rows: u16) -> Cell {
        self.cells = self.cells.wrapping_add(1);
        (rows.clamp(1, 2), self.cells % cols.clamp(1, CELLS) + 1)
    }

    /// Notes that the frame which leaves the cursor at `cell` was sent.
    pub(crate) fn sent(&mut self, cell: Cell, now: Instant) {
        self.push(cell, now, true);
        self.again = 0;
        self.took = None;
        self.lost = 0;
    }

    /// Notes that the cursor, left at `cell`, was asked for again.
    pub(crate) fn sent_again(&mut self, cell: Cell, now: Instant) {
        self.push(cell, now, false);
        self.again += 1;
    }

    fn push(&mut self, cell: Cell, at: Instant, frame: bool) {
        // A cell names the newest left at it: a reply to the one before is long overdue.
        self.unparsed.retain(|sent| sent.cell != cell);
        self.unparsed.push_back(Sent { cell, at, frame });
    }

    /// Takes the pane's reply that the cursor is at `cell`: it has parsed what left it there
    /// and, as it parses in turn, everything before. A cell nothing unparsed left it at says
    /// nothing.
    pub(crate) fn parsed(&mut self, cell: Cell, now: Instant) {
        let Some(at) = self.unparsed.iter().position(|sent| sent.cell == cell) else {
            return;
        };
        self.heard = Some(now);
        let answered = self.unparsed[at];
        self.lost += self.unparsed.drain(..=at).filter(|s| s.frame).count();
        if answered.frame {
            self.lost -= 1;
            self.took = Some(now.saturating_duration_since(answered.at));
        }
    }

    /// How many frames the pane hasn't said it has parsed.
    pub(crate) fn behind(&self) -> usize {
        self.unparsed.iter().filter(|sent| sent.frame).count()
    }

    /// How long until the next frame may go; `answers` says whether it answers an input.
    pub(crate) fn left(&self, answers: bool, now: Instant) -> Duration {
        let Some(last) = self.unparsed.iter().rfind(|sent| sent.frame) else {
            return Duration::ZERO;
        };
        let (since, wait) = if answers && self.behind() < MOST_UNPARSED {
            let doubled = self.behind().saturating_sub(1);
            (last.at, OVERTAKE.saturating_mul(1 << doubled))
        } else {
            (self.heard.map_or(last.at, |at| at.max(last.at)), ACK_WAIT)
        };
        wait.saturating_sub(now.saturating_duration_since(since))
    }

    /// How long until the cursor is to be asked for again, twice as long each time; none
    /// while no reply is owed.
    pub(crate) fn ask_again_in(&self, now: Instant) -> Option<Duration> {
        let last = self.unparsed.back().filter(|_| self.behind() > 0)?;
        let wait = OVERTAKE
            .saturating_mul(1 << self.again.min(8))
            .min(ACK_WAIT);
        Some(wait.saturating_sub(now.saturating_duration_since(last.at)))
    }

    /// What the trace says of the frames before the next.
    pub(crate) fn before(&self) -> String {
        let mut says = match self.behind() {
            0 if self.took.is_none() && self.lost == 0 => "none before it".to_owned(),
            0 => "the last parsed".to_owned(),
            n => format!("{n} not known parsed"),
        };
        if let Some(took) = self.took {
            let before = if self.behind() > 0 {
                ", the one before"
            } else {
                ""
            };
            let _ = write!(says, "{before} in {:.1}", took.as_secs_f64() * 1000.0);
        }
        if self.lost > 0 {
            let _ = write!(says, ", replies lost: {}", self.lost);
        }
        says
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{ACK_WAIT, CELLS, Cell, MOST_UNPARSED, Pace};

    const fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    /// Sends a frame, and returns the cell it names.
    fn send(pace: &mut Pace, now: Instant) -> Cell {
        let cell = pace.cell(200, 50);
        pace.sent(cell, now);
        cell
    }

    #[test]
    fn a_frame_waits_for_the_reply_and_an_inputs_frame_not_for_long() {
        let mut pace = Pace::default();
        let t = Instant::now();
        assert_eq!(pace.left(false, t), ms(0));
        let first = send(&mut pace, t);
        assert_eq!(pace.left(false, t), ACK_WAIT);
        assert_eq!(pace.left(true, t), ms(100));
        assert_eq!(pace.left(true, t + ms(60)), ms(40));
        assert_eq!(pace.left(true, t + ms(100)), ms(0));
        // The second one ahead of a reply waits twice as long, and no third goes.
        send(&mut pace, t + ms(100));
        assert_eq!(pace.left(true, t + ms(100)), ms(200));
        let third = send(&mut pace, t + ms(300));
        assert_eq!(pace.behind(), MOST_UNPARSED);
        assert_eq!(pace.left(true, t + ms(300)), ACK_WAIT);
        // Word of the first makes room for one, though two are still unparsed.
        pace.parsed(first, t + ms(400));
        assert_eq!(pace.behind(), 2);
        assert_eq!(pace.left(true, t + ms(400)), ms(100));
        assert_eq!(pace.left(false, t + ms(400)), ACK_WAIT);
        // Word of the last is word of them all.
        pace.parsed(third, t + ms(500));
        assert_eq!(pace.behind(), 0);
        assert_eq!(pace.left(false, t + ms(500)), ms(0));
    }

    /// Replies that never come hold up a frame for [`ACK_WAIT`], counted from the last word
    /// of the pane, and then one frame, not several.
    #[test]
    fn a_pane_that_says_nothing_gets_a_frame_each_wait() {
        let mut pace = Pace::default();
        let t = Instant::now();
        let first = send(&mut pace, t);
        assert_eq!(pace.left(false, t + ACK_WAIT), ms(0));
        send(&mut pace, t);
        send(&mut pace, t);
        pace.parsed(first, t + ms(1500));
        send(&mut pace, t);
        assert_eq!(pace.left(true, t + ACK_WAIT), ms(1500));
        let next = t + ms(1500) + ACK_WAIT;
        assert_eq!(pace.left(true, next), ms(0));
        send(&mut pace, next);
        assert_eq!(pace.left(true, next), ACK_WAIT);
    }

    /// A minute of a pane that parses a frame in `each`, loses one reply in `loses` (none for
    /// 0), and has an input always waiting: the frames sent, the most it was behind, and the
    /// longest the view went without sending one.
    fn minute(each: Duration, loses: usize) -> (u128, usize, Duration) {
        let mut pace = Pace::default();
        let t = Instant::now();
        // What the pane was sent, and when it is done with the first of it.
        let mut queue: std::collections::VecDeque<(Cell, Duration)> = [].into();
        let mut done = t;
        let (mut frames, mut most, mut replies) = (0, 0, 0_usize);
        let (mut last, mut longest) = (t, ms(0));
        for now in (0..60_000).map(|n| t + ms(n)) {
            while let Some(&(cell, _)) = queue.front().filter(|_| done <= now) {
                queue.pop_front();
                replies += 1;
                // In runs of four, so that every frame unparsed can be one.
                if loses == 0 || replies / 4 % loses != 0 {
                    pace.parsed(cell, now);
                }
                done = now + queue.front().map_or(ms(0), |next| next.1);
            }
            let costs = if pace.left(true, now).is_zero() {
                let cell = send(&mut pace, now);
                longest = longest.max(now.duration_since(last));
                (frames, last) = (frames + 1, now);
                (cell, each)
            } else if pace.ask_again_in(now) == Some(ms(0)) {
                let cell = pace.cell(200, 50);
                pace.sent_again(cell, now);
                (cell, ms(0))
            } else {
                continue;
            };
            if queue.is_empty() {
                done = now + costs.1;
            }
            queue.push_back(costs);
            most = most.max(queue.iter().filter(|(_, cost)| !cost.is_zero()).count());
        }
        (frames, most, longest)
    }

    /// However many inputs come, and whether or not its replies arrive.
    #[test]
    fn a_slow_pane_never_falls_further_behind() {
        for each in [ms(50), ms(150), ms(300), ms(1900)] {
            for loses in [0, 10] {
                let (frames, most, _) = minute(each, loses);
                assert!(most <= MOST_UNPARSED, "{each:?}, {loses}: {most} behind");
                // Nor is it left idle.
                let could = 60_000 / each.as_millis();
                let share = if loses == 0 { 90 } else { 60 };
                assert!(
                    frames * 100 >= could * share,
                    "{each:?}, {loses}: {frames} of {could}"
                );
            }
        }
    }

    /// A pane that has parsed every frame, though the replies to all of them were lost, is
    /// found out long before [`ACK_WAIT`].
    #[test]
    fn replies_lost_in_a_row_dont_hold_up_an_input_for_long() {
        let (_, _, longest) = minute(ms(5), 10);
        assert!(longest >= ms(100), "none was lost");
        assert!(longest <= ms(500), "{longest:?}");
        let mut pace = Pace::default();
        let t = Instant::now();
        assert_eq!(pace.ask_again_in(t), None);
        send(&mut pace, t);
        assert_eq!(pace.ask_again_in(t), Some(ms(100)));
        let cell = pace.cell(200, 50);
        pace.sent_again(cell, t + ms(100));
        assert_eq!(pace.behind(), 1, "no frame went");
        assert_eq!(pace.ask_again_in(t + ms(100)), Some(ms(200)));
        pace.parsed(cell, t + ms(101));
        assert_eq!(pace.behind(), 0);
        assert_eq!(pace.ask_again_in(t + ms(101)), None);
        assert_eq!(pace.before(), "the last parsed, replies lost: 1");
    }

    #[test]
    fn a_reply_names_its_frame_on_any_pane() {
        let t = Instant::now();
        for (cols, rows) in [(1, 1), (2, 1), (4, 2), (40, 1), (80, 24), (600, 300)] {
            let mut pace = Pace::default();
            for _ in 0..200 {
                let cell = pace.cell(cols, rows);
                assert!((1..=rows).contains(&cell.0) && (1..=cols).contains(&cell.1));
                pace.sent(cell, t);
                // No two unparsed frames share a cell, and they don't pile up for ever.
                assert!(pace.behind() <= usize::from(cols.min(CELLS)));
            }
            let last = pace.unparsed.back().expect("sent").cell;
            pace.parsed(last, t);
            assert_eq!(pace.behind(), 0);
        }
        // Any other reply, a modified F3's say, says nothing.
        let mut pace = Pace::default();
        send(&mut pace, t);
        pace.parsed((1, 2), t);
        pace.parsed((12, 40), t);
        assert_eq!(pace.behind(), 1);
    }

    #[test]
    fn the_trace_credits_a_reply_to_its_own_frame() {
        let mut pace = Pace::default();
        let t = Instant::now();
        assert_eq!(pace.before(), "none before it");
        let first = send(&mut pace, t);
        let second = send(&mut pace, t + ms(100));
        assert_eq!(pace.before(), "2 not known parsed");
        pace.parsed(first, t + ms(600));
        assert_eq!(pace.before(), "1 not known parsed, the one before in 600.0");
        pace.parsed(second, t + ms(650));
        assert_eq!(pace.before(), "the last parsed in 550.0");
    }
}
