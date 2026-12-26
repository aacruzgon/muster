//! `muster-ui needs-you`: what waits on you, as Program Status (OSC 7501) for the terminal it
//! runs in, one record per thing and one for them all (GitHub #1001, docs/ui/README.md, "The
//! status pane").
//!
//! It is left running in a pane. Every poll reads the tasks and the doctor's checks, and
//! [`NeedsYou`] works out which records to report or clear: `blocked` with `question` for a task
//! that waits on a person, `error` for a check that fails or a `musterd` that doesn't answer. A
//! record is sent when it is new or says something else, never again as a heartbeat, and is
//! cleared by itself once its reason is gone. The program's own record, the one with no id, sums
//! them up: Rex notifies for that one alone. The terminal makes of them what it does: Rex for
//! Mac, tab indicators, notifications, a Dock badge and sounds. The pane also gets a line per
//! change, which is all that a terminal without the protocol shows.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{IsTerminal as _, Stdout, Write};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use muster::client::Client;
use muster_api::{CheckLevel, CheckResult, DoctorReport, Growing, TaskView};
use muster_core::{BlockedOn, DecisionAddressee, NoticeDetail};
use signal_hook::consts::{SIGCONT, SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use crate::model::stale_after;
use crate::snapshot::every_task;
use crate::words::counted;

/// The most things reported at once: with the record that sums them up, the 64 records that every
/// terminal with the protocol keeps. Past its own limit a terminal drops the record updated
/// longest ago, which nobody would see go.
pub const MOST: usize = 63;

/// Every record in the terminal, by the id that a clear of them all names: none.
const ALL: &str = "";

/// The most bytes of a title, decoded; a terminal drops the whole report past it.
const TITLE_BYTES: usize = 192;

/// The most characters in a segment of a record's id.
const SEGMENT: usize = 32;

/// How long a signal waits for the records to be cleared, in a pane that takes no more output.
const LEAVE_WITHIN: Duration = Duration::from_secs(1);

/// How long after a resume the records are told again, so that a burst of them is one poll.
const SETTLE: Duration = Duration::from_millis(100);

/// Why a record needs you.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// It waits on your answer or your act: `blocked`, `question`.
    Waits,
    /// It failed: `error`.
    Failed,
}

/// One thing that needs you, as the terminal is told of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// Its id in the terminal, such as `muster/task/mus-74`: the same for as long as it stands.
    /// Empty for the program's own record.
    pub id: String,
    /// Why it needs you.
    pub why: Why,
    /// What it is about, on one line.
    pub title: String,
    /// The few words that open the message in the report, such as `mus-74`.
    pub subject: String,
    /// What is asked or what failed, on one line.
    pub msg: String,
}

impl Record {
    fn new(id: &str, why: Why, title: &str, subject: &str, msg: &str) -> Self {
        // One line with no control characters, which would make a terminal refuse the report,
        // and short enough for its message; and no marks or overrides of direction, which could
        // show the line in another order, since agents write it. Hebrew and Arabic letters have
        // a direction of their own and stay.
        let line = |text: &str| {
            let turns = |c| {
                matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}')
                    || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            };
            NoticeDetail::new(&text.replace(turns, ""))
                .as_str()
                .to_owned()
        };
        Self {
            id: format!("muster/{id}"),
            why,
            title: clipped(line(title), TITLE_BYTES),
            subject: line(subject),
            msg: line(msg),
        }
    }

    /// The program's own record, for everything in `things`: the one thing in its own words, or
    /// how many there are and which.
    fn overall(things: &[Self], count: usize) -> Option<Self> {
        let first = things.first()?;
        let why = if things.iter().any(|r| r.why == Why::Failed) {
            Why::Failed
        } else {
            Why::Waits
        };
        let sum = if count == 1 {
            first.clone()
        } else {
            let which: Vec<&str> = things.iter().map(|r| r.subject.as_str()).collect();
            let head = format!("{count} need you");
            Self::new("", why, &head, &head, &which.join(", "))
        };
        Some(Self {
            id: String::new(),
            why,
            ..sum
        })
    }

    /// The report that sets this record, whole: a report replaces everything its record held.
    ///
    /// The message says what it is about too: Rex for Mac shows one record's message on the
    /// tab, and not its title.
    pub fn report(&self) -> String {
        let state = match self.why {
            Why::Waits => "blocked:kind=question",
            Why::Failed => "error",
        };
        format!(
            "\x1b]7501;app=muster:{}state={state}:title={}:msg={}\x1b\\",
            id_key(&self.id),
            B64.encode(&self.title),
            B64.encode(format!("{}: {}", self.subject, self.msg))
        )
    }
}

/// `id` as a report names it: the program's own record by no id at all.
fn id_key(id: &str) -> String {
    if id.is_empty() {
        String::new()
    } else {
        format!("id={id}:")
    }
}

/// The report that clears record `id` and all beneath it, or with no id every record.
fn clear(id: &str) -> String {
    format!("\x1b]7501;app=muster:{}state=clear\x1b\\", id_key(id))
}

/// The report that nothing is asked for the moment. Rex notifies when the program's own record
/// changes its state, not its words, so this comes before the news of one more thing.
const IDLE: &str = "\x1b]7501;app=muster:state=idle\x1b\\";

/// `text` in at most `most` bytes, `…` where it was cut.
fn clipped(mut text: String, most: usize) -> String {
    const CUT: char = '…';
    if text.len() > most {
        let mut end = most.saturating_sub(CUT.len_utf8());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push(CUT);
    }
    text
}

/// What to tell the terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The record is new, or says something else.
    Report(Record),
    /// The record is over.
    Clear(Record),
    /// The program's own record says something else, or is over with the last thing.
    Overall {
        /// What it says now.
        record: Option<Record>,
        /// Whether something new needs you, or asks something else: worth a notification.
        news: bool,
    },
}

/// The tasks that wait on a person, the longest waiting first: one record each, however many
/// questions it has open.
fn waiting(tasks: &[TaskView]) -> Vec<Record> {
    let mut found: Vec<(Timestamp, Record)> = tasks
        .iter()
        .filter_map(|t| {
            let blocked = t.blocked.as_ref().filter(|b| b.on == BlockedOn::Person);
            let open = || {
                t.decisions
                    .iter()
                    .filter(|d| d.answer.is_none() && d.to == DecisionAddressee::Person)
            };
            let since = open().map(|d| d.at).chain(blocked.map(|b| b.since)).min()?;
            // A question has the words to answer; a block on the same task is most often the
            // worker that waits for that answer.
            let msg = match (open().next(), open().count()) {
                (Some(first), 1) => first.question.clone(),
                (Some(first), n) => format!("({n} questions) {}", first.question),
                (None, _) => blocked?.reason.clone(),
            };
            let id = format!("task/{}", t.id);
            let subject = t.id.to_string();
            let title = format!("{subject} {}", t.title.as_str());
            Some((since, Record::new(&id, Why::Waits, &title, &subject, &msg)))
        })
        .collect();
    found.sort_by(|(a, x), (b, y)| a.cmp(b).then_with(|| x.id.cmp(&y.id)));
    found.into_iter().map(|(_, record)| record).collect()
}

/// What `tasks` ask of a person, by task and question or block, and whether it is what the task's
/// record says: a block isn't while a question is open.
fn asks(tasks: &[TaskView]) -> BTreeMap<(String, String), bool> {
    let mut asks = BTreeMap::new();
    for t in tasks {
        let mut open = false;
        for d in &t.decisions {
            if d.answer.is_none() && d.to == DecisionAddressee::Person {
                open = true;
                asks.insert((t.id.to_string(), format!("question {}", d.n)), true);
            }
        }
        if let Some(b) = t.blocked.as_ref().filter(|b| b.on == BlockedOn::Person) {
            let block = format!("block {} {}", b.since, b.reason);
            asks.insert((t.id.to_string(), block), !open);
        }
    }
    asks
}

/// A check's name as a segment of an id. Every check this build knows keeps its own.
fn segment(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '_' | '.' | '+' | '-' => c,
            _ => '-',
        })
        .take(SEGMENT)
        .collect()
}

/// One check, as the last reads found it.
#[derive(Debug, Default)]
struct Check {
    /// Whether each of the last three reads found it failed, the newest last.
    reads: [bool; 3],
    /// Its record while it is told as failed, in the words it failed with: many a detail has an
    /// age in it, which would make each read a new report.
    told: Option<Record>,
}

impl Check {
    /// Records a read, by the health timer's rule (docs/operations.md, "The health timer"):
    /// failed once two of the last three reads say so, over once two in a row don't.
    fn read(&mut self, name: &str, failed: Option<&str>) {
        let [_, older, previous] = self.reads;
        self.reads = [older, previous, failed.is_some()];
        match (&self.told, failed) {
            (None, Some(detail)) if older || previous => {
                let title = format!("Muster check failed: {name}");
                let id = format!("health/{name}");
                let subject = format!("{name} failed");
                self.told = Some(Record::new(&id, Why::Failed, &title, &subject, detail));
            }
            (Some(_), None) if !previous => self.told = None,
            _ => {}
        }
    }
}

/// What needs you, and what the terminal has been told of it.
#[derive(Debug)]
pub struct NeedsYou {
    /// The tasks that wait on you, as last read.
    tasks: Vec<Record>,
    /// What they ask, as last read ([`asks`]).
    asked: BTreeMap<(String, String), bool>,
    /// Every check seen, by its name as an id has it: two that an id can't tell apart are one.
    checks: BTreeMap<String, Check>,
    /// When every read last succeeded, or when this began.
    answered: Instant,
    /// How long without an answer before that needs you too.
    patience: Duration,
    /// The record of a server that doesn't answer, while it doesn't.
    silent: Option<Record>,
    /// The records the terminal holds, by id.
    told: BTreeMap<String, Record>,
    /// The program's own record, as the terminal holds it.
    overall: Option<Record>,
}

impl NeedsYou {
    /// Nothing told yet, as of `now`; a server silent for `patience` needs you.
    pub fn new(now: Instant, patience: Duration) -> Self {
        Self {
            tasks: Vec::new(),
            asked: BTreeMap::new(),
            checks: BTreeMap::new(),
            answered: now,
            patience,
            silent: None,
            told: BTreeMap::new(),
            overall: None,
        }
    }

    /// How many things the terminal has a record of.
    pub fn told(&self) -> usize {
        self.told.len()
    }

    /// Forgets what the terminal was told, so that the next read tells it all again.
    pub fn forget(&mut self) {
        self.told.clear();
        self.overall = None;
    }

    /// Takes one poll's answers, or why there was none, and says what to tell the terminal, the
    /// records to clear first. What couldn't be read stays as it was last read: a server that is
    /// away has answered nobody's question.
    pub fn read(
        &mut self,
        tasks: Result<Vec<TaskView>, String>,
        doctor: Result<DoctorReport, String>,
        now: Instant,
    ) -> Vec<Change> {
        let failure = tasks.as_ref().err().or(doctor.as_ref().err()).cloned();
        let mut news = false;
        if let Ok(tasks) = tasks {
            self.tasks = waiting(&tasks);
            let asked = asks(&tasks);
            // Not by the records: answering one question changes a task's, and past the limit a
            // new task has none.
            news = asked
                .iter()
                .any(|(ask, said)| *said && !self.asked.contains_key(ask));
            self.asked = asked;
        }
        if let Ok(doctor) = doctor {
            self.read_checks(&doctor.checks);
        }
        match failure {
            None => {
                self.answered = now;
                self.silent = None;
            }
            Some(why) => {
                let silence = now.saturating_duration_since(self.answered);
                if self.silent.is_none() && silence > self.patience {
                    let title = "Muster doesn't answer";
                    self.silent = Some(Record::new("server", Why::Failed, title, title, &why));
                }
            }
        }
        self.changes(news)
    }

    fn read_checks(&mut self, results: &[CheckResult]) {
        let mut failed: BTreeMap<String, &str> = BTreeMap::new();
        for result in results.iter().filter(|r| r.level == CheckLevel::Fail) {
            let name = match &result.check {
                Growing::Known(check) => check.to_string(),
                Growing::Unknown(name) => name.clone(),
            };
            failed.insert(segment(&name), &result.detail);
        }
        for name in failed.keys() {
            self.checks.entry(name.clone()).or_default();
        }
        // One the server no longer runs hasn't failed, or its record would never go.
        for (name, check) in &mut self.checks {
            check.read(name, failed.get(name).copied());
        }
    }

    /// The records wanted now, failures first: at most [`MOST`], the last of them counting the
    /// tasks that have none of their own. And how many things need you in all.
    fn wanted(&self) -> (Vec<Record>, usize) {
        let mut wanted: Vec<Record> = self
            .silent
            .iter()
            .chain(self.checks.values().filter_map(|c| c.told.as_ref()))
            .chain(&self.tasks)
            .cloned()
            .collect();
        let count = wanted.len();
        if count > MOST {
            let more = wanted.split_off(MOST - 1).len();
            let title = format!("{more} more need you");
            // No screen of the UI has the open decisions yet (GitHub #547).
            let msg = "muster list --json has every task's block and decisions";
            wanted.push(Record::new("more", Why::Waits, &title, &title, msg));
        }
        (wanted, count)
    }

    /// `news` is whether a task asks something new; a new failure is news too.
    fn changes(&mut self, mut news: bool) -> Vec<Change> {
        let (wanted, count) = self.wanted();
        let overall = Record::overall(&wanted, count);
        let ids: BTreeSet<&str> = wanted.iter().map(|r| r.id.as_str()).collect();
        let over = self.told.extract_if(.., |id, _| !ids.contains(id.as_str()));
        let mut changes: Vec<Change> = over.map(|(_, record)| Change::Clear(record)).collect();
        for record in wanted {
            let told = self.told.get(&record.id);
            if told != Some(&record) {
                news |= told.is_none() && record.why == Why::Failed;
                self.told.insert(record.id.clone(), record.clone());
                changes.push(Change::Report(record));
            }
        }
        // Last, so that clearing it, and all with it, never takes a record just reported.
        if news || self.overall != overall {
            self.overall.clone_from(&overall);
            changes.push(Change::Overall {
                record: overall,
                news,
            });
        }
        changes
    }
}

/// Where the reports and the lines go.
#[derive(Debug)]
struct Pane<W> {
    out: W,
    /// Whether it is a terminal: a file or a pipe gets the lines alone.
    terminal: bool,
    tz: TimeZone,
}

impl<W: Write> Pane<W> {
    /// Clears every record in this terminal, one a killed run left behind included.
    fn clear_all(&mut self) -> std::io::Result<()> {
        if self.terminal {
            self.out.write_all(clear(ALL).as_bytes())?;
        }
        self.out.flush()
    }

    /// Tells the terminal of `changes`, with a line for each.
    fn tell(&mut self, changes: &[Change], now: Timestamp) -> std::io::Result<()> {
        for change in changes {
            let (report, line) = match change {
                Change::Report(r) => {
                    // A failure's title says that it is one.
                    let head = match r.why {
                        Why::Waits => "needs you: ",
                        Why::Failed => "",
                    };
                    (r.report(), Some(format!("{head}{} | {}", r.title, r.msg)))
                }
                Change::Clear(r) => (clear(&r.id), Some(format!("over: {}", r.title))),
                // Its things have had their lines.
                Change::Overall { record, news } => {
                    let idle = if *news { IDLE } else { "" };
                    let report = record.as_ref().map_or_else(|| clear(ALL), Record::report);
                    (format!("{idle}{report}"), None)
                }
            };
            if self.terminal {
                self.out.write_all(report.as_bytes())?;
            }
            if let Some(line) = line {
                self.line(now, &line)?;
            }
        }
        self.out.flush()
    }

    fn line(&mut self, now: Timestamp, line: &str) -> std::io::Result<()> {
        let at = now.to_zoned_datetime(self.tz.clone()).strftime("%H:%M");
        writeln!(self.out, "{at} {line}")
    }
}

fn held<T>(pane: &Mutex<T>) -> MutexGuard<'_, T> {
    pane.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Clears the records when a signal ends the program, then ends it as the signal would: a
/// terminal drops a `blocked` record with its program, but keeps an `error`. Says when the
/// program goes on after it was suspended (Ctrl-Z, `fg`).
fn hear_signals(pane: &Arc<Mutex<Pane<Stdout>>>) -> std::io::Result<mpsc::Receiver<()>> {
    fn end(signal: i32) -> ! {
        let _ = signal_hook::low_level::emulate_default_handler(signal);
        signal_hook::low_level::exit(1)
    }
    let mut signals = Signals::new([SIGCONT, SIGHUP, SIGINT, SIGTERM])?;
    let pane = Arc::clone(pane);
    let (goes_on, resumes) = mpsc::channel();
    thread::spawn(move || {
        let ending = signals.forever().find(|signal| {
            if *signal == SIGCONT {
                let _ = goes_on.send(());
            }
            *signal != SIGCONT
        });
        let Some(signal) = ending else {
            return;
        };
        thread::spawn(move || {
            thread::sleep(LEAVE_WITHIN);
            end(signal);
        });
        // Held to the end, so that no report comes after this.
        let mut pane = held(&pane);
        let _ = pane.clear_all();
        end(signal);
    });
    Ok(resumes)
}

/// Polls `client` every `every` and tells this terminal what needs you, until a signal ends it.
///
/// # Errors
/// When the pane can't be written to, or the signals can't be heard.
pub fn run(client: &Client, every: Duration) -> anyhow::Result<()> {
    let out = std::io::stdout();
    let pane = Arc::new(Mutex::new(Pane {
        terminal: out.is_terminal(),
        out,
        tz: TimeZone::system(),
    }));
    let resumes = hear_signals(&pane).context("listening for signals")?;
    held(&pane).clear_all().context("writing to the pane")?;
    let patience = stale_after(SignedDuration::try_from(every).unwrap_or(SignedDuration::MAX));
    let patience = Duration::try_from(patience).unwrap_or(Duration::MAX);
    let mut needs_you = NeedsYou::new(Instant::now(), patience);
    // Whether the last line says that nothing needs you.
    let mut calm = false;
    // Whether to tell it all again.
    let mut again = false;
    loop {
        let tasks = every_task(client).map_err(|e| e.to_string());
        let doctor = client.read("/doctor", &[]).map_err(|e| e.to_string());
        let answered = tasks.is_ok() && doctor.is_ok();
        if again {
            // The shell's prompt dropped the `blocked` records of a suspended program.
            needs_you.forget();
        }
        let changes = needs_you.read(tasks, doctor, Instant::now());
        let now = Timestamp::now();
        {
            let mut pane = held(&pane);
            if again {
                pane.clear_all().context("writing to the pane")?;
            }
            pane.tell(&changes, now).context("writing to the pane")?;
            // Said only on an answer: silence isn't calm.
            let none = needs_you.told() == 0;
            if none && answered && !calm {
                let line = format!("nothing needs you; asking every {}", seconds(every));
                pane.line(now, &line).context("writing to the pane")?;
            }
            calm = none && (calm || answered);
        }
        again = match resumes.recv_timeout(every) {
            Ok(()) => {
                thread::sleep(SETTLE);
                while resumes.try_recv().is_ok() {}
                true
            }
            Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => bail!("the signals are no longer heard"),
        };
    }
}

/// `every` in words, such as `30 seconds`.
fn seconds(every: Duration) -> String {
    counted(
        usize::try_from(every.as_secs()).unwrap_or(usize::MAX),
        "second",
    )
}

#[cfg(test)]
mod tests;
