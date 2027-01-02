//! What people write on the watched pull requests, as notes on their tasks (docs/ci-events.md,
//! "Phase 1b: comments from people").
//!
//! - `sort` says whose word a comment is, as a pure function but for GitHub's answers about a
//!   login's permission.
//! - `Comments` finds what is new, writes it down once, and says when one was deleted.
//!
//! **What was written down is Muster's to know.** A note names its source, the comment's link and
//! the time of its last edit, and a task takes each source once. So nothing here has to survive a
//! restart but the pull requests of runs that went back to work, whose evidence is gone.
//!
//! **A comment's text is read only once it is sorted,** one comment at a time. The regular read
//! asks only who wrote what, and when: anybody may write a hundred long comments, and the
//! reporter's memory is bounded.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use jiff::Timestamp;
use muster_api::{NoteBody, NoteView};
use muster_core::{NoteKind, NoteSource, TaskId, written_out};
use serde::Serialize;
use serde_json::json;

use super::Log;
use super::github::{Forge, GithubError, Pull};
use super::watcher::{Mode, Muster, TurnError, Unread, of_one, refused, said};

/// How often the comments are read.
pub(super) const PACE: Duration = Duration::from_mins(2);

/// The most of a person's comment that a note holds, in bytes.
const MOST: usize = 64 * 1024;

/// The most of one from outside.
const MOST_FROM_OUTSIDE: usize = 16 * 1024;

/// How many notes from outside a task takes. One more says that there are others.
const NOTES_FROM_OUTSIDE: usize = 20;

/// How many pages of a pull request's comments are read, or of its reviews.
const PAGES: usize = 20;

/// How many of a review's comments on the code are read with its text, a person's.
const ON_CODE: usize = 100;

/// The same for a review from outside, whose note is short.
const ON_CODE_FROM_OUTSIDE: usize = 10;

/// In a source in place of a time: the note that there are more from outside than are kept.
const MORE: &str = "more from outside";

/// In a source in place of a time: the note that a comment was deleted.
const DELETED: &str = "deleted";

/// How a comment was sorted, or what became of it, for the log and `--dry-run`.
const PERSON: &str = "comment";
const OUTSIDE: &str = "outside";
const AGENT: &str = "agent";
const BOT: &str = "bot";
const EDITED: &str = "edited by another";
const OVER: &str = "over the limit";
const EMPTY: &str = "without text";
const GONE: &str = "gone";

/// The login of an account that agents post from, such as `muster-agent[bot]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLogin {
    /// Without the ending.
    name: String,
    /// It ends in `[bot]`, so it is an App's and no person's.
    bot: bool,
}

/// Text that is no login of GitHub's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("not a login on GitHub, such as muster-agent[bot]")]
pub struct NotALogin;

impl core::str::FromStr for AgentLogin {
    type Err = NotALogin;

    fn from_str(text: &str) -> Result<Self, NotALogin> {
        let (name, bot) = text
            .strip_suffix("[bot]")
            .map_or((text, false), |name| (name, true));
        is_login(name)
            .then(|| Self {
                name: name.to_owned(),
                bot,
            })
            .ok_or(NotALogin)
    }
}

/// Whether `text` has only the characters of a login, so that it can stand in an address.
pub(super) fn is_login(text: &str) -> bool {
    (1..=100).contains(&text.len())
        && !text.starts_with('-')
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// What kind of account GitHub says that it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    User,
    /// An App or another bot.
    Bot,
    /// An organisation, or the stand-in of an imported account.
    Other,
}

/// An account on GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Account {
    pub(super) kind: Kind,
    /// GraphQL gives a bot's without `[bot]`.
    pub(super) login: String,
}

impl Account {
    fn is(&self, other: &Self) -> bool {
        self.kind == other.kind && self.login.eq_ignore_ascii_case(&other.login)
    }
}

impl AgentLogin {
    /// Whether it names `account`: also by its kind, since a person may register an App's bare
    /// name.
    fn is(&self, account: &Account) -> bool {
        let (kind, login) = if self.bot {
            let bare = account.login.strip_suffix("[bot]");
            (Kind::Bot, bare.unwrap_or(&account.login))
        } else {
            (Kind::User, account.login.as_str())
        };
        account.kind == kind && self.name.eq_ignore_ascii_case(login)
    }
}

/// A comment on the conversation or a review, by its number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Place {
    Comment(u64),
    Review(u64),
}

/// As GitHub's links end.
impl core::fmt::Display for Place {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Comment(id) => write!(f, "issuecomment-{id}"),
            Self::Review(id) => write!(f, "pullrequestreview-{id}"),
        }
    }
}

impl Place {
    /// Reads the end of a link.
    fn read(text: &str) -> Option<Self> {
        if let Some(id) = text.strip_prefix("issuecomment-") {
            return id.parse().ok().map(Self::Comment);
        }
        let id = text.strip_prefix("pullrequestreview-")?;
        id.parse().ok().map(Self::Review)
    }

    /// What it is, and its number.
    const fn what(self) -> (&'static str, u64) {
        match self {
            Self::Comment(id) => ("comment", id),
            Self::Review(id) => ("review", id),
        }
    }
}

/// Who wrote a text and who changed it last, and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Hands {
    /// `None` for an account that is gone.
    pub(super) author: Option<Account>,
    pub(super) written: Timestamp,
    pub(super) edited: Option<Timestamp>,
    pub(super) editor: Option<Account>,
}

/// A comment or a review, without its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Item {
    pub(super) place: Place,
    /// GraphQL's name for it, to ask for its text by.
    pub(super) node: String,
    /// When GitHub last changed anything of it, by which the comments are listed.
    pub(super) changed: Timestamp,
    /// It isn't to be relayed as it is: hidden on GitHub, or a review that isn't submitted.
    pub(super) left_out: bool,
    pub(super) own: Hands,
    /// Those of a review's comments on the code.
    pub(super) on_code: Vec<Hands>,
}

impl Item {
    /// The time of its last edit, or when it was written. A review's is the latest edit among its
    /// text and its comments on the code, or when it was submitted if all of them are from before.
    pub(super) fn at(&self) -> Timestamp {
        let on_code = self.on_code.iter().filter_map(|hands| hands.edited);
        let edits = self.own.edited.into_iter().chain(on_code);
        edits.fold(self.own.written, Ord::max)
    }

    /// Whether nobody has touched it since `other` was read.
    fn is_as(&self, other: &Self) -> bool {
        self.own == other.own && self.on_code == other.on_code && self.left_out == other.left_out
    }
}

/// A comment on the code, in a review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OnCode {
    pub(super) id: u64,
    pub(super) path: String,
    pub(super) line: Option<u64>,
    pub(super) body: String,
}

/// A review's own part of [`Text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Verdict {
    /// `CHANGES_REQUESTED`, for example.
    pub(super) state: String,
    pub(super) commit: Option<String>,
    pub(super) on_code: Vec<OnCode>,
    /// How many comments on the code it has besides.
    pub(super) more: usize,
}

/// A comment or a review with its text, as it is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Text {
    pub(super) item: Item,
    pub(super) body: String,
    pub(super) review: Option<Verdict>,
}

impl Text {
    /// A review that says nothing: a bare approval, for example. One that requests changes does.
    fn is_empty(&self) -> bool {
        self.body.trim().is_empty()
            && self.review.as_ref().is_none_or(|review| {
                review.on_code.is_empty() && review.more == 0 && review.state != "CHANGES_REQUESTED"
            })
    }

    /// The note for it. `page` is the pull request's address, and `replaces` the time of the edit
    /// that the task has a note of already.
    fn note(&self, person: bool, page: &str, replaces: Option<Timestamp>) -> String {
        let (what, id) = self.item.place.what();
        let author = self.item.own.author.as_ref();
        let login = author.map_or("a deleted account", |a| a.login.as_str());
        let can = if person { "can" } else { "can't" };
        let mut note = String::new();
        if !person {
            note.push_str("UNTRUSTED, from outside:\n");
        }
        // Writing to a `String` can't fail.
        let _ = write!(
            note,
            "GitHub {what} by {login}, who {can} write to this repository, {}\n{page}#{}\n",
            self.item.at(),
            self.item.place
        );
        let _ = match &self.review {
            None => writeln!(note, "Comment {id}"),
            Some(review) => {
                let on = review.commit.as_deref().unwrap_or("no commit");
                writeln!(note, "Review {id}: {}, on {on}", review.verdict())
            }
        };
        if let Some(at) = replaces {
            let _ = writeln!(note, "Edited: this replaces the note of {at}");
        }
        note.push('\n');
        let most = if person { MOST } else { MOST_FROM_OUTSIDE };
        let words = self.words();
        let kept = &words[..words.floor_char_boundary(most)];
        note.push_str(kept);
        if kept.len() < words.len() {
            let _ = write!(
                note,
                "\n\n(Cut at {} KiB: the rest is on GitHub.)",
                most / 1024
            );
        }
        if let Some(review) = self.review.as_ref().filter(|r| r.more > 0) {
            let _ = write!(
                note,
                "\n\n(It has {} more comments on the code, which are on GitHub.)",
                review.more
            );
        }
        note
    }

    /// What was written, a review's comments on the code after its text.
    fn words(&self) -> String {
        let mut words = self.body.trim_end().to_owned();
        for on in self.review.iter().flat_map(|review| &review.on_code) {
            if !words.is_empty() {
                words.push_str("\n\n");
            }
            words.push_str(&written_out(&on.path));
            if let Some(line) = on.line {
                let _ = write!(words, ", line {line}");
            }
            let _ = write!(words, " (comment {}):\n{}", on.id, on.body.trim_end());
        }
        words
    }
}

impl Verdict {
    fn verdict(&self) -> &'static str {
        match self.state.as_str() {
            "APPROVED" => "approves",
            "CHANGES_REQUESTED" => "requests changes",
            "COMMENTED" => "comments",
            "DISMISSED" => "dismissed",
            _ => "submitted",
        }
    }
}

/// One page of a list, and where the next begins.
#[derive(Debug, Clone, Default)]
pub(super) struct Page {
    pub(super) items: Vec<Item>,
    pub(super) next: Option<String>,
}

/// Which of a pull request's lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum List {
    /// Its conversation's comments, those changed last first.
    Comments,
    /// Its reviews, the newest first by pages.
    Reviews,
}

/// A pull request as it is now, with the first page of each list.
#[derive(Debug, Clone)]
pub(super) struct Listed {
    pub(super) pull: Pull,
    pub(super) comments: Page,
    pub(super) reviews: Page,
}

/// Whose word a comment is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sorted {
    /// Somebody who can write to the repository.
    Person,
    Outside,
    /// Nobody's that is relayed, and why.
    Skipped(&'static str),
}

/// Sorts a comment by who wrote it and who changed it last (docs/ci-events.md, "Whose comment it
/// is"). `writes` says whether a login may write to the repository, and is asked only about
/// people. What it can't say stays unsaid: the error is the answer.
fn sort<E>(
    item: &Item,
    agents: &[AgentLogin],
    mut writes: impl FnMut(&str) -> Result<bool, E>,
) -> Result<Sorted, E> {
    let agent = |account: &Account| agents.iter().any(|agent| agent.is(account));
    let Some(author) = &item.own.author else {
        return Ok(Sorted::Outside);
    };
    if agent(author) {
        return Ok(Sorted::Skipped(AGENT));
    }
    match author.kind {
        Kind::Bot => return Ok(Sorted::Skipped(BOT)),
        Kind::Other => return Ok(Sorted::Outside),
        Kind::User => {}
    }
    if !writes(&author.login)? {
        return Ok(Sorted::Outside);
    }
    // The words are the author's only if nobody else had a hand in them, or somebody whose own
    // word would count.
    let mut trusted = vec![author];
    for hands in core::iter::once(&item.own).chain(&item.on_code) {
        let was_edited = hands.edited.is_some() || hands.editor.is_some();
        let editor = was_edited.then_some(&hands.editor);
        for by in [Some(&hands.author), editor].into_iter().flatten() {
            let Some(by) = by else {
                return Ok(Sorted::Skipped(EDITED));
            };
            if trusted.iter().any(|known| known.is(by)) {
                continue;
            }
            if by.kind != Kind::User || agent(by) || !writes(&by.login)? {
                return Ok(Sorted::Skipped(EDITED));
            }
            trusted.push(by);
        }
    }
    Ok(Sorted::Person)
}

/// What a task's notes say of the comments on its pull request.
#[derive(Debug, Default)]
struct Recorded {
    /// The edits that have a note, whoever's word they were.
    edits: BTreeMap<Place, BTreeSet<Timestamp>>,
    /// The people's comments on this pull request.
    people: BTreeSet<Place>,
    /// Those of them that a note says were deleted.
    deleted: BTreeSet<Place>,
    /// How many notes from outside there are.
    outside: usize,
    /// Whether one of them says that there are more.
    full: bool,
}

impl Recorded {
    fn of(notes: &[NoteView], pull: u64) -> Self {
        let here = format!("/pull/{pull}");
        let mut all = Self::default();
        for note in notes {
            let kind = note.kind.known();
            let source = note.source.as_ref().map_or("", NoteSource::as_str);
            let (link, mark) = source.split_once(' ').unwrap_or((source, ""));
            if kind == Some(&NoteKind::Outside) {
                all.full |= mark == MORE;
                all.outside += usize::from(mark != MORE);
            }
            // By the end of the link, so that a repository that was renamed isn't told again.
            let Some((page, end)) = link.rsplit_once('#') else {
                continue;
            };
            let Some(place) = Place::read(end) else {
                continue;
            };
            if let Ok(at) = mark.parse::<Timestamp>() {
                all.edits.entry(place).or_default().insert(at);
            }
            if kind == Some(&NoteKind::Comment) && page.ends_with(&here) {
                if mark == DELETED {
                    all.deleted.insert(place);
                } else {
                    all.people.insert(place);
                }
            }
        }
        all
    }

    fn has(&self, item: &Item) -> bool {
        let edits = self.edits.get(&item.place);
        edits.is_some_and(|edits| edits.contains(&item.at()))
    }

    /// The last edit of it that there is a note of.
    fn last(&self, place: Place) -> Option<Timestamp> {
        self.edits.get(&place)?.last().copied()
    }

    fn add(&mut self, item: &Item, person: bool) {
        self.edits.entry(item.place).or_default().insert(item.at());
        if person {
            self.people.insert(item.place);
        } else {
            self.outside += 1;
        }
    }
}

/// What the reporter was told about comments.
#[derive(Debug, Clone)]
pub(super) struct Settings {
    /// One that was neither written nor edited since is never relayed.
    pub(super) since: Timestamp,
    /// Whom agents post as.
    pub(super) agents: Vec<AgentLogin>,
    /// The address of the repository's pull requests: `https://github.com/owner/name/pull`.
    pub(super) pulls: String,
    /// The file that keeps the pull requests of the live runs.
    pub(super) kept: PathBuf,
    pub(super) mode: Mode,
}

/// What a read works with.
pub(super) struct With<'r, M, G> {
    pub(super) muster: &'r M,
    pub(super) github: &'r G,
    pub(super) log: &'r Log,
}

/// A task and its pull request.
#[derive(Clone, Copy)]
struct On<'r> {
    task: &'r TaskId,
    pull: u64,
}

/// What is remembered of a task's comments between two reads. All of it can be lost.
#[derive(Debug, Default)]
struct Talk {
    /// Those that were dealt with, each edit by itself.
    done: BTreeSet<(Place, Timestamp)>,
    /// Those that wait and were logged.
    told: BTreeSet<(Place, Timestamp)>,
    /// Whether one still waits, so that the next read goes on past a page with nothing new.
    waiting: bool,
}

/// What became of one comment.
enum Taken {
    /// It has a note already.
    Known,
    Done(&'static str),
    /// GitHub wouldn't say something of it.
    Waits(GithubError),
    /// Muster wouldn't take it.
    Refused(String),
    /// It was changed while it was read.
    Changed,
}

/// A comment that was new, as `--once` and `--dry-run` print it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct ShownComment {
    pub(super) task: TaskId,
    pub(super) pull_request: u64,
    /// The end of its link.
    pub(super) comment: String,
    /// When it was last edited, or written.
    pub(super) at: Timestamp,
    /// How it was sorted, or `waits`.
    pub(super) sorted: &'static str,
}

/// The comments of the watched pull requests.
#[derive(Debug)]
pub(super) struct Comments {
    settings: Settings,
    /// The pull request of each live run that has named one, by its task.
    pulls: BTreeMap<TaskId, u64>,
    talks: BTreeMap<TaskId, Talk>,
    /// When to read next, by the steady clock.
    pub(super) due: Duration,
    /// How many reads in a row have failed.
    pub(super) failures: usize,
    /// What the last read found.
    shown: Vec<ShownComment>,
    unread: Vec<Unread>,
    /// Who can't write, as GitHub said during this read, so that a flood by one account costs one
    /// question. A yes is never kept.
    strangers: BTreeSet<String>,
}

impl Comments {
    pub(super) fn new(settings: Settings) -> Self {
        // What can't be read is found again once the run has passed its work.
        let pulls = std::fs::read_to_string(&settings.kept)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        Self {
            settings,
            pulls,
            talks: BTreeMap::new(),
            due: Duration::ZERO,
            failures: 0,
            shown: Vec::new(),
            unread: Vec::new(),
            strangers: BTreeSet::new(),
        }
    }

    /// What the last read found that was new.
    pub(super) fn shown(&self) -> &[ShownComment] {
        &self.shown
    }

    /// The pull requests of which the last read couldn't read something.
    pub(super) fn take_unread(&mut self) -> Vec<Unread> {
        std::mem::take(&mut self.unread)
    }

    /// The pull requests to read: of each live run the one that it names now or, if it `went
    /// back`, the one that it named before.
    pub(super) fn follow<'r>(
        &mut self,
        runs: impl Iterator<Item = (&'r TaskId, Option<u64>, bool)>,
        log: &Log,
    ) -> BTreeMap<TaskId, u64> {
        let named = runs.filter_map(|(task, now, went_back)| {
            let before = self.pulls.get(task).copied().filter(|_| went_back);
            Some((task.clone(), now.or(before)?))
        });
        let pulls: BTreeMap<_, _> = named.collect();
        if pulls != self.pulls {
            self.pulls = pulls;
            if self.settings.mode == Mode::Report
                && let Err(e) = self.keep()
            {
                log.say(json!({"event": "state_failed", "error": e.to_string()}));
            }
        }
        self.pulls.clone()
    }

    /// Keeps the pull requests for the next start.
    fn keep(&self) -> io::Result<()> {
        let new = self.settings.kept.with_extension("new");
        std::fs::write(&new, json!(self.pulls).to_string())?;
        std::fs::rename(new, &self.settings.kept)
    }

    /// Reads the comments on the pull requests and writes down what is new. At a `sweep` it also
    /// looks for those that were deleted. Returns the pull requests as they are now.
    ///
    /// # Errors
    /// The first failure that isn't about one pull request or comment: everything is read again
    /// later, and what was written down stays so.
    pub(super) fn read<M: Muster, G: Forge>(
        &mut self,
        with: &With<'_, M, G>,
        watched: &BTreeMap<TaskId, u64>,
        sweep: bool,
    ) -> Result<BTreeMap<u64, Pull>, TurnError> {
        self.shown.clear();
        self.unread.clear();
        self.strangers.clear();
        self.talks.retain(|task, _| watched.contains_key(task));
        let numbers: BTreeSet<u64> = watched.values().copied().collect();
        if numbers.is_empty() {
            return Ok(BTreeMap::new());
        }
        let listed = with.github.talks(&Vec::from_iter(numbers))?;
        for (task, &pull) in watched {
            let ours = |on: &&Listed| on.pull.open && !on.pull.fork;
            let Some(found) = listed.get(&pull).filter(ours) else {
                continue;
            };
            let on = On { task, pull };
            let mut talk = self.talks.remove(task).unwrap_or_default();
            let read = self.relay(with, on, found, sweep, &mut talk);
            self.talks.insert(task.clone(), talk);
            match read {
                Err(TurnError::Github(e)) if of_one(&e) => {
                    with.log.say(json!({
                        "event": "comments_unread", "task": task, "pull_request": pull,
                        "error": said(&e),
                    }));
                    self.unread.push(Unread::new(task, pull, e));
                }
                other => other?,
            }
        }
        Ok(listed.into_iter().map(|(n, on)| (n, on.pull)).collect())
    }

    /// Writes down what is new on one pull request, the oldest first.
    fn relay<M: Muster, G: Forge>(
        &mut self,
        with: &With<'_, M, G>,
        on: On<'_>,
        found: &Listed,
        sweep: bool,
        talk: &mut Talk,
    ) -> Result<(), TurnError> {
        let items = self.items(with.github, on, found, talk)?;
        let mut new: Vec<&Item> = items.iter().filter(|i| self.is_new(i, talk)).collect();
        new.sort_by_key(|item| (item.at(), item.place));
        // Whatever stops this read, the next one goes as far.
        talk.waiting = !new.is_empty();
        if new.is_empty() && !sweep {
            return Ok(());
        }
        let mut recorded = Recorded::of(&with.muster.notes(on.task)?, on.pull);
        let mut waits = false;
        for item in new {
            let taken = self.take(with, on, item, &mut recorded)?;
            waits |= !self.settle(with.log, on, item, taken, talk);
        }
        talk.waiting = waits;
        if sweep && self.settings.mode == Mode::Report {
            self.look_for_deleted(with, on, &items, &recorded)?;
        }
        Ok(())
    }

    /// Whether the comment may be one to relay, as far as the list says.
    fn is_new(&self, item: &Item, talk: &Talk) -> bool {
        !item.left_out
            && item.at() >= self.settings.since
            && !talk.done.contains(&(item.place, item.at()))
    }

    /// The comments and the reviews: of the comments, which come with those changed last first,
    /// as many pages as hold something new, and of the reviews, which can't be sorted so, all.
    fn items<G: Forge>(
        &self,
        github: &G,
        on: On<'_>,
        found: &Listed,
        talk: &Talk,
    ) -> Result<Vec<Item>, GithubError> {
        let any_new = |items: &[Item]| items.iter().any(|item| self.is_new(item, talk));
        let mut items = found.comments.items.clone();
        let mut next = found.comments.next.clone();
        let mut go_on = any_new(&items) || talk.waiting;
        for _ in 1..PAGES {
            let old = |item: &Item| item.changed < self.settings.since;
            let Some(at) = next.filter(|_| go_on && !items.last().is_some_and(old)) else {
                break;
            };
            let page = github.older(on.pull, List::Comments, &at)?;
            go_on = any_new(&page.items) || talk.waiting;
            items.extend(page.items);
            next = page.next;
        }
        items.extend(found.reviews.items.iter().cloned());
        let mut next = found.reviews.next.clone();
        for _ in 1..PAGES {
            let Some(at) = next else {
                break;
            };
            let page = github.older(on.pull, List::Reviews, &at)?;
            items.extend(page.items);
            next = page.next;
        }
        Ok(items)
    }

    /// Sorts one comment that is new, and writes it down if it is to be.
    fn take<M: Muster, G: Forge>(
        &mut self,
        with: &With<'_, M, G>,
        on: On<'_>,
        item: &Item,
        recorded: &mut Recorded,
    ) -> Result<Taken, TurnError> {
        if recorded.has(item) {
            return Ok(Taken::Known);
        }
        let strangers = &mut self.strangers;
        let writes = |login: &str| {
            if strangers.contains(login) {
                return Ok(false);
            }
            let yes = format!("{login} can");
            let can = strangers.contains(&yes) || with.github.writes(login)?;
            if can {
                strangers.insert(yes);
            } else {
                strangers.insert(login.to_owned());
            }
            Ok(can)
        };
        let person = match of_it(sort(item, &self.settings.agents, writes))? {
            Ok(Sorted::Person) => true,
            Ok(Sorted::Outside) => false,
            Ok(Sorted::Skipped(why)) => return Ok(Taken::Done(why)),
            Err(e) => return Ok(Taken::Waits(e)),
        };
        if !person && recorded.outside >= NOTES_FROM_OUTSIDE {
            return self.say_more(with, on, recorded);
        }
        let on_code = if person {
            ON_CODE
        } else {
            ON_CODE_FROM_OUTSIDE
        };
        let text = match of_it(with.github.text(item, on_code))? {
            Ok(Some(text)) => text,
            Ok(None) => return Ok(Taken::Done(GONE)),
            Err(e) => return Ok(Taken::Waits(e)),
        };
        // Who wrote what was sorted has to be who wrote what is relayed.
        if person && !text.item.is_as(item) {
            return Ok(Taken::Changed);
        }
        if text.is_empty() {
            return Ok(Taken::Done(EMPTY));
        }
        let (kind, sorted) = if person {
            (NoteKind::Comment, PERSON)
        } else {
            (NoteKind::Outside, OUTSIDE)
        };
        let page = self.page(on.pull);
        let body = text.note(person, &page, recorded.last(item.place));
        let source = format!("{page}#{} {}", item.place, item.at());
        if let Some(why) = self.write(with.muster, on, kind, body, &source)? {
            return Ok(Taken::Refused(why));
        }
        recorded.add(item, person);
        Ok(Taken::Done(sorted))
    }

    /// The task has as many notes from outside as it takes: says so once, and no more.
    fn say_more<M: Muster, G>(
        &self,
        with: &With<'_, M, G>,
        on: On<'_>,
        recorded: &mut Recorded,
    ) -> Result<Taken, TurnError> {
        if !recorded.full {
            let page = self.page(on.pull);
            let body = format!(
                "There are more comments from outside on {page} than the {NOTES_FROM_OUTSIDE} \
                 kept here. No further one is kept or told."
            );
            let source = format!("{page} {MORE}");
            if let Some(why) = self.write(with.muster, on, NoteKind::Outside, body, &source)? {
                return Ok(Taken::Refused(why));
            }
            recorded.full = true;
        }
        Ok(Taken::Done(OVER))
    }

    /// Logs and shows what became of a comment, and says whether it is dealt with.
    fn settle(
        &mut self,
        log: &Log,
        on: On<'_>,
        item: &Item,
        taken: Taken,
        talk: &mut Talk,
    ) -> bool {
        let edit = (item.place, item.at());
        let line = |event: &str| {
            json!({"event": event, "task": on.task, "pull_request": on.pull,
                   "comment": item.place.to_string(), "edited": item.at()})
        };
        let (sorted, why) = match taken {
            Taken::Known => {
                talk.done.insert(edit);
                return true;
            }
            Taken::Done(sorted) => {
                talk.done.insert(edit);
                // Agents comment all day.
                if sorted != AGENT {
                    let mut line = line("comment");
                    line["sorted"] = json!(sorted);
                    log.say(line);
                }
                (sorted, None)
            }
            Taken::Waits(e) => {
                let why = said(&e);
                self.unread.push(Unread::new(on.task, on.pull, e));
                ("waits", Some(why))
            }
            Taken::Refused(why) => ("waits", Some(format!("Muster refused it: {why}"))),
            Taken::Changed => ("waits", Some("it was changed meanwhile".to_owned())),
        };
        if let Some(why) = &why
            && talk.told.insert(edit)
        {
            let mut line = line("comment_waits");
            line["why"] = json!(why);
            log.say(line);
        }
        self.shown.push(ShownComment {
            task: on.task.clone(),
            pull_request: on.pull,
            comment: item.place.to_string(),
            at: item.at(),
            sorted,
        });
        why.is_none()
    }

    /// Says of each person's comment that has a note and isn't listed any more that it was
    /// deleted, once GitHub says that it doesn't have it.
    fn look_for_deleted<M: Muster, G: Forge>(
        &self,
        with: &With<'_, M, G>,
        on: On<'_>,
        items: &[Item],
        recorded: &Recorded,
    ) -> Result<(), TurnError> {
        let listed: BTreeSet<Place> = items.iter().map(|item| item.place).collect();
        let missing = recorded.people.difference(&recorded.deleted);
        for &place in missing.filter(|place| !listed.contains(place)) {
            if !with.github.is_gone(on.pull, place)? {
                continue;
            }
            let (what, id) = place.what();
            let page = self.page(on.pull);
            let body = format!(
                "GitHub {what} {id} was deleted\n{page}#{place}\n\nIt isn't on GitHub any more, \
                 so don't act on the note of it any more."
            );
            let source = format!("{page}#{place} {DELETED}");
            let refused = self.write(with.muster, on, NoteKind::Comment, body, &source)?;
            with.log.say(json!({
                "event": "comment_deleted", "task": on.task, "pull_request": on.pull,
                "comment": place.to_string(), "refused": refused,
            }));
        }
        Ok(())
    }

    /// Writes a note, but for `--dry-run`. Returns why Muster refused it, if it did.
    fn write<M: Muster>(
        &self,
        muster: &M,
        on: On<'_>,
        kind: NoteKind,
        body: String,
        source: &str,
    ) -> Result<Option<String>, TurnError> {
        if self.settings.mode == Mode::Say {
            return Ok(None);
        }
        let source = match source.parse::<NoteSource>() {
            Ok(source) => Some(source),
            Err(e) => return Ok(Some(format!("its source: {e}"))),
        };
        match muster.note(on.task, &NoteBody { kind, body, source }) {
            Ok(()) => Ok(None),
            Err(e) if refused(&e) => Ok(Some(e.problem().detail().to_owned())),
            Err(e) => Err(e.into()),
        }
    }

    /// The pull request's address.
    fn page(&self, pull: u64) -> String {
        format!("{}/{pull}", self.settings.pulls)
    }
}

/// An error that is about one comment only is that one's, and any other ends the read.
fn of_it<T>(read: Result<T, GithubError>) -> Result<Result<T, GithubError>, GithubError> {
    match read {
        Err(e) if !of_one(&e) => Err(e),
        other => Ok(other),
    }
}

#[cfg(test)]
mod tests;
