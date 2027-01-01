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

/// The longest the view goes without a frame, whatever the pane has said since: a terminal
/// whose replies keep arriving and keep naming another cell than the newest question (a row
/// below it, on a narrow pane) holds frames back no longer.
const MOST_SILENCE: Duration = Duration::from_secs(6);

/// The most frames that wait for the pane to parse them, however many inputs come: a pane
/// that takes 300 ms over each is then under a second behind.
pub(crate) const MOST_UNPARSED: usize = 3;

/// How many cells the frames take turns to leave the cursor at, where the pane has them: a
/// row's worth of columns first, then the rows below.
const CELLS: u16 = 32;

/// How many replies in a row, naming no cell that was asked about nor one that could have
/// been, it takes to know the terminal doesn't name them right: it then takes each for the
/// answer to the oldest question outstanding. Fewer are a modified F3, which reads the same.
const NOT_NAMED: usize = 4;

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
    /// The cells that can be given out: the first and last row, the last column.
    area: Option<(u16, u16, u16)>,
    /// How many replies in a row named a cell that couldn't have been asked about.
    unnamed: usize,
    /// A reply has named a cell that was asked about: the terminal does name them, and a
    /// reply that doesn't is a key's (a held Shift+F3), never an answer.
    names: bool,
}

impl Pace {
    /// The cell the next frame leaves the cursor at, on a pane of `cols` by `rows`: across
    /// the columns, and where they don't make [`CELLS`], down the rows. Never on the first
    /// row where there is another: a reply from there reads as F3 with a modifier.
    pub(crate) fn cell(&mut self, cols: u16, rows: u16) -> Cell {
        let across = cols.clamp(1, CELLS);
        let (first, down) = if rows < 2 {
            (1, 1)
        } else {
            (2, (rows - 1).min(CELLS.div_ceil(across)))
        };
        self.cells = (self.cells + 1) % (across * down);
        self.area = Some((first, first + down - 1, across));
        (first + self.cells / across, self.cells % across + 1)
    }

    /// Whether `cell` is one that no question leaves the cursor at.
    fn foreign(&self, (row, col): Cell) -> bool {
        self.area
            .is_none_or(|(first, last, cols)| !(first..=last).contains(&row) || col > cols)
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
        self.unparsed.retain(|sent| !sent.frame);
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
        let at = match self.unparsed.iter().position(|sent| sent.cell == cell) {
            Some(at) => {
                self.unnamed = 0;
                self.names = true;
                at
            }
            // A reply to a question long answered, or sent again, names a cell that was
            // asked about: it says nothing. One that couldn't have been is a terminal's
            // habit when it does it every time and has never got one right, and then it
            // answers in turn.
            None if !self.names && self.foreign(cell) && !self.unparsed.is_empty() => {
                self.unnamed += 1;
                if self.unnamed < NOT_NAMED {
                    return;
                }
                // The ones heard so far were answers too, to as many questions.
                let answered = if self.unnamed == NOT_NAMED {
                    NOT_NAMED
                } else {
                    1
                };
                answered.min(self.unparsed.len()) - 1
            }
            // A cell that was asked about, answered late or twice: the terminal names them.
            // Held keys that were read as replies may have taken the questions first, so
            // the real replies come to nothing: they say it all the same.
            None => {
                self.names |= !self.foreign(cell);
                return;
            }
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

    /// When the last frame not known parsed was sent.
    #[cfg(test)]
    pub(crate) fn last_sent(&self) -> Option<Instant> {
        let last = self.unparsed.iter().rfind(|sent| sent.frame);
        last.map(|sent| sent.at)
    }

    /// As if what is unparsed was sent this moment, and no time passes until it is parsed: a
    /// test of what waits for the pane's reply then waits for that alone.
    #[cfg(test)]
    pub(crate) fn hold(&mut self) {
        let never = Instant::now() + Duration::from_secs(3_600);
        for sent in &mut self.unparsed {
            sent.at = never;
        }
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
        let silence = MOST_SILENCE.saturating_sub(now.saturating_duration_since(last.at));
        wait.saturating_sub(now.saturating_duration_since(since))
            .min(silence)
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
        minute_on(each, loses, (200, 50), |cell| cell)
    }

    /// [`minute`] on a pane of `size` cells, whose terminal reports the cursor at the cell
    /// `report` makes of the one it was sent to.
    fn minute_on(
        each: Duration,
        loses: usize,
        (cols, rows): (u16, u16),
        report: fn(Cell) -> Cell,
    ) -> (u128, usize, Duration) {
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
                    pace.parsed(report(cell), now);
                }
                done = now + queue.front().map_or(ms(0), |next| next.1);
            }
            let costs = if pace.left(true, now).is_zero() {
                let cell = pace.cell(cols, rows);
                pace.sent(cell, now);
                longest = longest.max(now.duration_since(last));
                (frames, last) = (frames + 1, now);
                (cell, each)
            } else if pace.ask_again_in(now) == Some(ms(0)) {
                let cell = pace.cell(cols, rows);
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
        // The run's last stretch counts too: a pane that stopped getting frames.
        longest = longest.max((t + ms(60_000)).duration_since(last));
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

    /// A pane too narrow to take turns across 32 columns takes them over its rows too, so
    /// that a reply to an old frame is never taken for the newest one: 12 to 14 columns, at
    /// a frame a second and a half, went over the cap with only the columns.
    #[test]
    fn a_narrow_slow_pane_is_held_to_the_cap_too() {
        for size in [(12, 24), (13, 24), (14, 30), (4, 24), (16, 24)] {
            for each in [ms(1300), ms(1500), ms(1900)] {
                let (_, most, _) = minute_on(each, 0, size, |cell| cell);
                assert!(most <= MOST_UNPARSED, "{size:?}, {each:?}: {most} behind");
            }
        }
    }

    /// A terminal that always reports another cell than the one it was asked about still
    /// parses in turn: it is told from one that says nothing by its replies, which come at
    /// once, and doesn't go at the pace of one that is silent.
    #[test]
    fn a_terminal_that_names_the_wrong_cell_is_not_one_that_says_nothing() {
        for each in [ms(5), ms(150), ms(300)] {
            let (frames, most, _) = minute_on(each, 0, (200, 50), |_| (1, 1));
            let could = 60_000 / each.as_millis();
            assert!(most <= MOST_UNPARSED, "{each:?}: {most} behind");
            assert!(frames * 100 >= could * 60, "{each:?}: {frames} of {could}");
        }
        // The strays of a pane that does name its cells go unheeded: three modified F3
        // keys are not three replies. A fourth in a row is a terminal's habit, and it
        // answers the four questions asked so far, and the next one, one in turn.
        let mut pace = Pace::default();
        let t = Instant::now();
        for _ in 0..6 {
            send(&mut pace, t);
        }
        for stray in [(1, 2), (1, 3), (1, 4)] {
            pace.parsed(stray, t);
        }
        assert_eq!(pace.behind(), 6);
        pace.parsed((1, 5), t);
        assert_eq!(pace.behind(), 2);
        pace.parsed((1, 6), t);
        assert_eq!(pace.behind(), 1);
    }

    /// `cells` as the pane's replies, at `t`.
    fn reply(pace: &mut Pace, cells: &[Cell], t: Instant) {
        for cell in cells {
            pace.parsed(*cell, t);
        }
    }

    /// What counts as a terminal's habit, and what doesn't: on a pane of 200 by 50 the cells
    /// are in row 2, columns 1 to 32.
    #[test]
    fn only_replies_that_no_question_could_have_left_are_a_terminals_habit() {
        let t = Instant::now();
        let behind = |sent: usize, replies: &[Cell]| {
            let mut pace = Pace::default();
            for _ in 0..sent {
                send(&mut pace, t);
            }
            reply(&mut pace, replies, t);
            pace.behind()
        };
        // Four in a row, off the row, past the last column or past the last row.
        for off in [(1, 5), (3, 5), (2, 33), (50, 200)] {
            assert_eq!(behind(6, &[off; 4]), 2, "{off:?}");
            assert_eq!(behind(6, &[off; 3]), 6, "{off:?}");
        }
        // Cells that were asked about, late or twice over, say nothing, in any number.
        assert_eq!(behind(6, &[(2, 32); 12]), 6);
        // Nothing outstanding: nothing to answer, and no panic.
        assert_eq!(behind(0, &[(1, 1); 9]), 0);
        // A match in between starts the count again, and ends the habit for good: a pane
        // that names its cells never has its strays taken for answers.
        let mut pace = Pace::default();
        let cells: Vec<Cell> = (0..8).map(|_| send(&mut pace, t)).collect();
        reply(&mut pace, &[(1, 2); 3], t);
        pace.parsed(cells[0], t);
        assert_eq!(pace.behind(), 7);
        reply(&mut pace, &[(1, 2); 3], t);
        assert_eq!(pace.behind(), 7, "three and three are not four in a row");
        reply(&mut pace, &[(1, 2); 20], t);
        assert_eq!(
            pace.behind(),
            7,
            "a pane that names its cells has none taken"
        );
    }

    /// A held Shift+F3 reads as replies naming cells in the first row: on a slow pane that
    /// names its cells they must not release frames.
    #[test]
    fn a_held_shift_f3_doesnt_let_a_slow_pane_fall_behind() {
        let t = Instant::now();
        let mut pace = Pace::default();
        let first = send(&mut pace, t);
        pace.parsed(first, t + ms(10));
        for _ in 0..3 {
            send(&mut pace, t + ms(20));
        }
        assert_eq!(pace.behind(), 3);
        for n in 0..200 {
            pace.parsed((1, 2), t + ms(30 + n));
        }
        assert_eq!(pace.behind(), 3);
    }

    /// A terminal that names the cell below the one it was asked about keeps a narrow pane
    /// from a frame for no more than six seconds, whatever [`MOST_SILENCE`] is: late replies, each naming a cell that a
    /// later question left the cursor at, kept restarting the wait for the pane's word.
    #[test]
    fn a_terminal_naming_the_row_below_doesnt_hold_frames_back_for_long() {
        for size in [(12, 24), (4, 24), (200, 50)] {
            for each in [ms(5), ms(300), ms(1000)] {
                let (_, _, longest) = minute_on(each, 0, size, |(row, col)| (row + 1, col));
                assert!(
                    longest <= Duration::from_secs(6),
                    "{size:?}, {each:?}: {longest:?}"
                );
            }
        }
    }

    /// Shift+F3 held before the pane's first matched reply takes the questions first: the real
    /// replies then match nothing, and say that the terminal names its cells all the same.
    #[test]
    fn a_shift_f3_held_from_the_start_doesnt_let_a_slow_pane_fall_behind() {
        let t = Instant::now();
        let mut pace = Pace::default();
        let cells: Vec<Cell> = (0..6).map(|_| send(&mut pace, t)).collect();
        reply(&mut pace, &[(1, 2); 4], t);
        assert_eq!(pace.behind(), 2, "the habit is taken for one's own");
        // The real replies, to questions that were taken for answered.
        reply(&mut pace, &cells[..2], t);
        reply(&mut pace, &[(1, 2); 50], t);
        assert_eq!(pace.behind(), 2, "and no more is released");
    }

    /// The wait to ask again is [`ACK_WAIT`] at most, however often it has been asked.
    #[test]
    fn asking_again_waits_two_seconds_at_most() {
        let mut pace = Pace::default();
        let t = Instant::now();
        send(&mut pace, t);
        for _ in 0..12 {
            let cell = pace.cell(200, 50);
            pace.sent_again(cell, t);
        }
        assert_eq!(pace.ask_again_in(t), Some(ACK_WAIT));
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
                assert!(
                    pace.behind() <= usize::from(CELLS).min(usize::from(cols) * usize::from(rows))
                );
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
