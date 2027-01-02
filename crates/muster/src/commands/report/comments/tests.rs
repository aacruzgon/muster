//! Whose word a comment is, what its note says, and what is written down of a pull request whose
//! comments a test writes, edits and deletes between the reads.

use std::cell::RefCell;
use std::sync::Arc;

use jiff::SignedDuration;
use muster_api::{HistoryView, Problem, ProcedureView, ReportStepBody, RunSummary, TaskView};
use muster_core::ExitCode;
use muster_core::NoteKind::{Comment, Outside};

use super::*;
use crate::client::ClientError;
use crate::commands::report::Clock as _;
use crate::commands::report::github::{Attempts, Mergeable};
use crate::commands::report::judge::{Job, WorkflowRun};
use crate::commands::report::tests::{Stopped, Written};
use crate::error::CliError;

const PULL: u64 = 17;
const PAGE: &str = "https://github.com/someone/project/pull/17";

/// So many minutes after noon.
fn at(minute: i64) -> Timestamp {
    let noon: Timestamp = "2026-12-29T12:00:00Z".parse().unwrap();
    noon + SignedDuration::from_mins(minute)
}

fn account(kind: Kind, login: &str) -> Account {
    Account {
        kind,
        login: login.to_owned(),
    }
}

fn user(login: &str) -> Account {
    account(Kind::User, login)
}

fn agents() -> Vec<AgentLogin> {
    vec!["muster-agent[bot]".parse().unwrap()]
}

/// A comment by `author`, written at noon.
fn comment(id: u64, author: Option<Account>, body: &str) -> Text {
    Text {
        item: Item {
            place: Place::Comment(id),
            node: format!("N{id}"),
            changed: at(0),
            left_out: false,
            own: Hands {
                author,
                written: at(0),
                edited: None,
                editor: None,
            },
            on_code: Vec::new(),
        },
        body: body.to_owned(),
        review: None,
    }
}

/// A review by `author` with one comment on the code.
fn review(id: u64, author: Account, body: &str) -> Text {
    let mut text = comment(id, Some(author), body);
    text.item.place = Place::Review(id);
    text.item.on_code = vec![text.item.own.clone()];
    text.review = Some(Verdict {
        state: "CHANGES_REQUESTED".to_owned(),
        commit: Some("1".repeat(40)),
        on_code: vec![OnCode {
            id: id + 1,
            path: "src/a\u{202e}b.rs".to_owned(),
            line: Some(12),
            body: "Why?\n".to_owned(),
        }],
        more: 0,
    });
    text
}

fn edited(mut text: Text, minute: i64, editor: Option<Account>) -> Text {
    text.item.own.edited = Some(at(minute));
    text.item.own.editor = editor;
    text.item.changed = at(minute);
    text
}

// ---- whose word it is ----------------------------------------------------------------------

/// Sorts `text` where `owner` and `Other` may write, with the logins that GitHub was asked about.
fn sorted(text: &Text) -> (Sorted, Vec<String>) {
    let mut asked = Vec::new();
    let sorted = sort(&text.item, &agents(), |login| {
        asked.push(login.to_owned());
        Ok::<_, ()>(matches!(login, "owner" | "Other"))
    });
    (sorted.unwrap(), asked)
}

/// Each row of the design's table.
#[test]
fn a_comment_is_sorted_by_who_wrote_it_and_who_changed_it_last() {
    use Sorted::{Person, Skipped};
    const OUT: Sorted = Sorted::Outside;
    let app = |login| account(Kind::Bot, login);
    let by = |author: Account| comment(1, Some(author), "x");
    let changed = |editor: Option<Account>| edited(by(user("owner")), 1, editor);
    let cases: [(&str, Text, Sorted, &[&str]); 16] = [
        // Agents and bots are never asked about.
        ("the App", by(app("muster-agent")), Skipped(AGENT), &[]),
        ("as REST", by(app("muster-agent[bot]")), Skipped(AGENT), &[]),
        ("its case", by(app("Muster-Agent")), Skipped(AGENT), &[]),
        ("another bot", by(app("dependabot")), Skipped(BOT), &[]),
        // A person who registered the App's bare name is no App.
        (
            "the bare name",
            by(user("muster-agent")),
            OUT,
            &["muster-agent"],
        ),
        ("who can write", by(user("owner")), Person, &["owner"]),
        ("who can't", by(user("stranger")), OUT, &["stranger"]),
        ("a deleted account", comment(1, None, "x"), OUT, &[]),
        (
            "an organisation",
            by(account(Kind::Other, "owner")),
            OUT,
            &[],
        ),
        // Its words may not be the author's any more.
        ("own edit", changed(Some(user("Owner"))), Person, &["owner"]),
        (
            "an edit by another who can write",
            changed(Some(user("Other"))),
            Person,
            &["owner", "Other"],
        ),
        (
            "by one who can't",
            changed(Some(user("stranger"))),
            Skipped(EDITED),
            &["owner", "stranger"],
        ),
        (
            "by an agent",
            changed(Some(app("muster-agent"))),
            Skipped(EDITED),
            &["owner"],
        ),
        (
            "by a bot",
            changed(Some(app("owner"))),
            Skipped(EDITED),
            &["owner"],
        ),
        (
            "by nobody knows",
            changed(None),
            Skipped(EDITED),
            &["owner"],
        ),
        // A stranger's stays a stranger's.
        (
            "a stranger's, edited by the owner",
            edited(by(user("stranger")), 1, Some(user("owner"))),
            OUT,
            &["stranger"],
        ),
    ];
    for (what, text, want, asks) in cases {
        let (got, asked) = sorted(&text);
        assert_eq!(got, want, "{what}");
        assert_eq!(asked, asks, "{what}");
    }
}

/// Each comment on the code of a review has hands of its own.
#[test]
fn a_review_is_a_persons_only_if_all_of_it_is() {
    let whole = review(1, user("owner"), "x");
    assert_eq!(sorted(&whole).0, Sorted::Person);
    let mut by_another = whole.clone();
    by_another.item.on_code[0].author = Some(user("stranger"));
    assert_eq!(sorted(&by_another).0, Sorted::Skipped(EDITED));
    let mut changed = whole;
    changed.item.on_code[0].edited = Some(at(3));
    changed.item.on_code[0].editor = Some(account(Kind::Bot, "muster-agent"));
    assert_eq!(sorted(&changed).0, Sorted::Skipped(EDITED));
    // And its time is that of the latest edit.
    assert_eq!(changed.item.at(), at(3));
}

/// A review may be edited while only its author sees it. It is as old as its submission, so one
/// from before the start that was submitted after it is relayed.
#[test]
fn a_review_is_never_from_before_its_submission() {
    let mut text = edited(review(1, user("owner"), "x"), -5, Some(user("owner")));
    text.item.on_code[0].edited = Some(at(-3));
    text.item.on_code[0].editor = Some(user("owner"));
    assert_eq!(text.item.at(), at(0));
    let town = Town::new();
    town.says(text);
    read(&town, &mut reporter(Mode::Report), false).unwrap();
    assert_eq!(town.notes().len(), 1);
}

/// Without an answer about the permission there is none about the comment.
#[test]
fn what_github_doesnt_say_of_a_login_is_never_guessed() {
    for text in [
        comment(1, Some(user("owner")), "x"),
        edited(
            comment(1, Some(user("owner")), "x"),
            1,
            Some(user("second")),
        ),
    ] {
        let silent = |login: &str| {
            if login == "owner" && text.item.own.editor.is_some() {
                Ok(true)
            } else {
                Err("no answer")
            }
        };
        assert_eq!(sort(&text.item, &[], silent), Err("no answer"));
    }
}

#[test]
fn an_agents_login_is_a_login_with_or_without_the_ending_of_a_bot() {
    let agent: AgentLogin = "ci-helper".parse().unwrap();
    assert!(agent.is(&user("CI-helper")));
    assert!(!agent.is(&account(Kind::Bot, "ci-helper")));
    for bad in [
        "",
        "[bot]",
        "a b",
        "-a",
        "a/b",
        "a[bot]x",
        "é",
        "a[bot][bot]",
    ] {
        assert!(bad.parse::<AgentLogin>().is_err(), "{bad:?}");
    }
}

// ---- what a note says ------------------------------------------------------------------------

#[test]
fn a_note_says_whose_word_it_is_where_it_stands_and_what_it_replaces() {
    let text = comment(456, Some(user("owner")), "Please keep the old flag.\n\n");
    assert_eq!(
        text.note(true, PAGE, None),
        format!(
            "GitHub comment by owner, who can write to this repository, 2026-12-29T12:00:00Z\n\
             {PAGE}#issuecomment-456\nComment 456\n\nPlease keep the old flag."
        )
    );
    let text = edited(comment(456, None, "Run this"), 5, None);
    assert_eq!(
        text.note(false, PAGE, Some(at(0))),
        format!(
            "UNTRUSTED, from outside:\n\
             GitHub comment by a deleted account, who can't write to this repository, \
             2026-12-29T12:05:00Z\n{PAGE}#issuecomment-456\nComment 456\n\
             Edited: this replaces the note of 2026-12-29T12:00:00Z\n\nRun this"
        )
    );
}

/// A file's name may hold anything, so what hides in it is written out.
#[test]
fn a_review_is_one_note_with_its_verdict_commit_and_comments_on_the_code() {
    let mut text = review(789, user("owner"), "Two things.");
    text.review.as_mut().unwrap().more = 3;
    let head = "1".repeat(40);
    assert_eq!(
        text.note(true, PAGE, None),
        format!(
            "GitHub review by owner, who can write to this repository, 2026-12-29T12:00:00Z\n\
             {PAGE}#pullrequestreview-789\nReview 789: requests changes, on {head}\n\n\
             Two things.\n\nsrc/a\\u{{202e}}b.rs, line 12 (comment 790):\nWhy?\n\n\
             (It has 3 more comments on the code, which are on GitHub.)"
        )
    );
}

#[test]
fn a_long_text_is_cut_and_the_note_says_so() {
    // The limit falls inside a character.
    let long = format!("x{}", "é".repeat(40_000));
    for (person, most) in [(true, 64 * 1024), (false, 16 * 1024)] {
        let note = comment(1, Some(user("a")), &long).note(person, PAGE, None);
        let (_, kept) = note.split_once("Comment 1\n\n").unwrap();
        let (kept, says) = kept.split_once("\n\n").unwrap();
        assert_eq!(kept.len(), most - 1);
        let kib = most / 1024;
        assert_eq!(says, format!("(Cut at {kib} KiB: the rest is on GitHub.)"));
    }
    let whole = "x".repeat(64 * 1024);
    let note = comment(1, Some(user("a")), &whole).note(true, PAGE, None);
    assert!(note.ends_with(&whole));
}

// ---- finding and writing them down ---------------------------------------------------------------

/// A pull request whose comments a test changes, and the task's notes as `musterd` keeps them.
struct Town {
    clock: Arc<Stopped>,
    state: RefCell<State>,
}

struct State {
    texts: Vec<Text>,
    notes: Vec<NoteView>,
    writers: BTreeSet<String>,
    /// How many items a page of comments has.
    page: usize,
    /// GitHub answers nothing about permissions.
    silent: bool,
    /// So many notes are written whose answer gets lost.
    lost: usize,
    /// Muster refuses notes.
    refuses: bool,
    /// Done to the comments just before the next text is read.
    meanwhile: Option<fn(&mut Vec<Text>)>,
    /// The logins asked about.
    asked: Vec<String>,
    /// The numbers of the texts that were read.
    read: Vec<u64>,
    /// How many further pages were read.
    pages: usize,
}

impl Town {
    fn new() -> Self {
        Self {
            clock: Stopped::at(at(0)),
            state: RefCell::new(State {
                texts: Vec::new(),
                notes: Vec::new(),
                writers: ["owner".to_owned()].into(),
                page: 100,
                silent: false,
                lost: 0,
                refuses: false,
                meanwhile: None,
                asked: Vec::new(),
                read: Vec::new(),
                pages: 0,
            }),
        }
    }

    fn set(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state.borrow_mut());
    }

    fn says(&self, text: Text) {
        self.set(|s| s.texts.push(text));
    }

    /// Changes the comment's text at `minute`, as its author.
    fn edits(&self, id: u64, minute: i64, body: &str) {
        self.set(|s| {
            let text = s.texts.iter_mut().find(|t| t.item.node == format!("N{id}"));
            let text = text.unwrap();
            text.body = body.to_owned();
            text.item.own.edited = Some(at(minute));
            text.item.own.editor.clone_from(&text.item.own.author);
            text.item.changed = at(minute);
        });
    }

    fn deletes(&self, id: u64) {
        self.set(|s| s.texts.retain(|t| t.item.node != format!("N{id}")));
    }

    /// The kinds of the notes and their last lines.
    fn notes(&self) -> Vec<(NoteKind, String)> {
        let last = |note: &NoteView| {
            let line = note.body.lines().last().unwrap_or_default().to_owned();
            (*note.kind.known().unwrap(), line)
        };
        self.state.borrow().notes.iter().map(last).collect()
    }

    fn page_of(&self, from: usize) -> Page {
        let state = self.state.borrow();
        let mut items: Vec<Item> = state.texts.iter().map(|t| t.item.clone()).collect();
        items.retain(|i| matches!(i.place, Place::Comment(_)));
        items.sort_by_key(|i| (core::cmp::Reverse(i.changed), core::cmp::Reverse(i.place)));
        let more = items.len() > from + state.page;
        Page {
            items: items.into_iter().skip(from).take(state.page).collect(),
            next: more.then(|| (from + state.page).to_string()),
        }
    }
}

fn failure(code: ExitCode, why: &str) -> CliError {
    ClientError::Server(Problem::new(code, why).unwrap()).into()
}

impl Muster for Town {
    fn runs(&self) -> Result<Vec<RunSummary>, CliError> {
        unreachable!()
    }
    fn task(&self, _: &TaskId) -> Result<TaskView, CliError> {
        unreachable!()
    }
    fn history(&self, _: &TaskId) -> Result<Vec<HistoryView>, CliError> {
        unreachable!()
    }
    fn definition(&self, _: &str, _: u32) -> Result<ProcedureView, CliError> {
        unreachable!()
    }
    fn report(&self, _: &TaskId, _: &str, _: &ReportStepBody) -> Result<(), CliError> {
        unreachable!()
    }
    fn subscribe(&self) -> Result<(), CliError> {
        unreachable!()
    }
    fn is_subscribed(&self) -> Result<bool, CliError> {
        unreachable!()
    }

    fn notes(&self, _: &TaskId) -> Result<Vec<NoteView>, CliError> {
        Ok(self.state.borrow().notes.clone())
    }

    fn note(&self, id: &TaskId, note: &NoteBody) -> Result<(), CliError> {
        let mut state = self.state.borrow_mut();
        if state.refuses {
            return Err(failure(ExitCode::BadInput, "not now"));
        }
        if !state.notes.iter().any(|had| had.source == note.source) {
            state.notes.push(NoteView {
                task: id.clone(),
                author: "pc:ci-reporter".parse().unwrap(),
                kind: muster_api::Growing::Known(note.kind),
                body: note.body.clone(),
                created_at: self.clock.now(),
                source: note.source.clone(),
                withheld: false,
            });
        }
        if state.lost > 0 {
            state.lost -= 1;
            return Err(failure(ExitCode::Unreachable, "no answer"));
        }
        Ok(())
    }
}

impl Forge for Town {
    fn pulls(&self, _: &[u64]) -> Result<BTreeMap<u64, Pull>, GithubError> {
        unreachable!()
    }
    fn runs(&self, _: &str) -> Result<Vec<WorkflowRun>, GithubError> {
        unreachable!()
    }
    fn jobs(&self, _: u64, _: Attempts) -> Result<Vec<Job>, GithubError> {
        unreachable!()
    }
    fn unsubscribe(&self, _: u64) -> Result<(), GithubError> {
        unreachable!()
    }

    fn talks(&self, numbers: &[u64]) -> Result<BTreeMap<u64, Listed>, GithubError> {
        assert_eq!(numbers, [PULL]);
        let state = self.state.borrow();
        let reviews = state.texts.iter().map(|t| t.item.clone());
        let reviews = reviews.filter(|i| matches!(i.place, Place::Review(_)));
        let listed = Listed {
            pull: Pull {
                open: true,
                draft: false,
                fork: false,
                mergeable: Mergeable::Yes,
                branch: "topic".to_owned(),
                head: "1".repeat(40),
            },
            comments: self.page_of(0),
            reviews: Page {
                items: reviews.collect(),
                next: None,
            },
        };
        Ok([(PULL, listed)].into())
    }

    fn older(&self, _: u64, list: List, at: &str) -> Result<Page, GithubError> {
        assert_eq!(list, List::Comments);
        self.set(|s| s.pages += 1);
        Ok(self.page_of(at.parse().unwrap()))
    }

    fn text(&self, item: &Item, _: usize) -> Result<Option<Text>, GithubError> {
        let mut state = self.state.borrow_mut();
        if let Some(change) = state.meanwhile.take() {
            change(&mut state.texts);
        }
        state.read.push(item.place.what().1);
        let text = state.texts.iter().find(|t| t.item.place == item.place);
        Ok(text.cloned())
    }

    fn writes(&self, login: &str) -> Result<bool, GithubError> {
        let mut state = self.state.borrow_mut();
        state.asked.push(login.to_owned());
        if state.silent {
            let what = "what an account may do";
            return Err(GithubError::Refused { what, status: 403 });
        }
        Ok(state.writers.contains(login))
    }

    fn is_gone(&self, _: u64, place: Place) -> Result<bool, GithubError> {
        let state = self.state.borrow();
        Ok(!state.texts.iter().any(|t| t.item.place == place))
    }
}

/// A reporter that has just started, for comments since noon.
fn reporter(mode: Mode) -> Comments {
    Comments::new(Settings {
        since: at(0),
        agents: agents(),
        pulls: PAGE.strip_suffix("/17").unwrap().to_owned(),
        kept: PathBuf::from("/nowhere/uwb.pulls.json"),
        mode,
    })
}

/// One read of the town by `reporter`, for one task.
fn read(town: &Town, reporter: &mut Comments, sweep: bool) -> Result<String, TurnError> {
    read_for(&["uwb-1"], town, reporter, sweep)
}

/// One read for several tasks that share the pull request.
fn read_for(
    tasks: &[&str],
    town: &Town,
    reporter: &mut Comments,
    sweep: bool,
) -> Result<String, TurnError> {
    let written = Written::default();
    let log = written.log(&town.clock, None);
    let with = With {
        muster: town,
        github: town,
        log: &log,
    };
    let watched = tasks.iter().map(|task| (task.parse().unwrap(), PULL));
    reporter.read(&with, &watched.collect(), sweep)?;
    Ok(written.text())
}

fn by_owner(id: u64, body: &str) -> Text {
    comment(id, Some(user("owner")), body)
}

fn by_stranger(id: u64, body: &str) -> Text {
    comment(id, Some(user("stranger")), body)
}

fn note(kind: NoteKind, last: &str) -> (NoteKind, String) {
    (kind, last.to_owned())
}

/// What is dealt with isn't asked about or read again, and a reporter that has forgotten all, or
/// another one, finds the notes there.
#[test]
fn a_comment_is_written_down_once_whoever_reads_it_and_however_often() {
    let town = Town::new();
    town.says(by_owner(1, "keep the flag"));
    town.says(by_stranger(2, "zebrafinch"));
    town.says(comment(3, Some(account(Kind::Bot, "muster-agent")), "done"));
    town.says(comment(4, Some(account(Kind::Bot, "dependabot")), "bump"));
    let want = [note(Comment, "keep the flag"), note(Outside, "zebrafinch")];
    let mut first = reporter(Mode::Report);
    let log = read(&town, &mut first, true).unwrap();
    assert_eq!(town.notes(), want);
    // The log names them and how they were sorted, and nothing that anybody wrote.
    assert!(log.contains("issuecomment-2"), "{log}");
    assert!(log.contains("\"sorted\":\"bot\""), "{log}");
    for hidden in ["zebrafinch", "stranger", "keep", "issuecomment-3"] {
        assert!(!log.contains(hidden), "{hidden}: {log}");
    }
    for _ in 0..3 {
        assert_eq!(read(&town, &mut first, false).unwrap(), "");
    }
    read(&town, &mut reporter(Mode::Report), true).unwrap();
    assert_eq!(town.notes(), want);
    assert_eq!(town.state.borrow().asked, ["owner", "stranger"]);
    assert_eq!(town.state.borrow().read, [1, 2]);
}

#[test]
fn what_is_from_before_or_hidden_or_unsubmitted_or_empty_is_left_out() {
    let town = Town::new();
    let mut old = by_owner(1, "old");
    old.item.own.written = at(-1);
    let mut hidden = by_owner(2, "hidden");
    hidden.item.left_out = true;
    let mut approval = review(3, user("owner"), " \n");
    approval.item.on_code.clear();
    let verdict = approval.review.as_mut().unwrap();
    verdict.on_code.clear();
    verdict.state = "APPROVED".to_owned();
    for text in [old, hidden, approval.clone()] {
        town.says(text);
    }
    let mut reporter = reporter(Mode::Report);
    read(&town, &mut reporter, true).unwrap();
    assert_eq!(town.notes(), []);
    // One that was edited since counts, and so does a bare request for changes.
    town.edits(1, 2, "old and edited");
    approval.item.place = Place::Review(5);
    approval.review.as_mut().unwrap().state = "CHANGES_REQUESTED".to_owned();
    town.says(approval);
    read(&town, &mut reporter, false).unwrap();
    assert_eq!(
        town.notes(),
        [note(Comment, ""), note(Comment, "old and edited")]
    );
}

/// Also back to the text that it had.
#[test]
fn each_edit_is_a_note_that_says_which_one_it_replaces() {
    let town = Town::new();
    town.says(by_owner(1, "a"));
    let mut reporter = reporter(Mode::Report);
    read(&town, &mut reporter, false).unwrap();
    for (minute, body) in [(1, "b"), (2, "a")] {
        town.edits(1, minute, body);
        read(&town, &mut reporter, false).unwrap();
    }
    assert_eq!(
        town.notes(),
        [note(Comment, "a"), note(Comment, "b"), note(Comment, "a")]
    );
    let last = town.state.borrow().notes[2].body.clone();
    assert!(
        last.contains("replaces the note of 2026-12-29T12:01:00Z\n"),
        "{last}"
    );
    // It is sorted anew: its author may not write here any more.
    town.set(|s| s.writers.clear());
    town.edits(1, 3, "c");
    read(&town, &mut reporter, false).unwrap();
    assert_eq!(town.notes()[3], note(Outside, "c"));
}

/// Only at a sweep, once, and only for a person's.
#[test]
fn a_persons_comment_that_was_deleted_is_said_to_be() {
    let town = Town::new();
    for text in [by_owner(1, "a"), by_owner(2, "b"), by_stranger(3, "c")] {
        town.says(text);
    }
    let mut first = reporter(Mode::Report);
    read(&town, &mut first, true).unwrap();
    town.deletes(1);
    town.deletes(3);
    read(&town, &mut first, false).unwrap();
    assert_eq!(town.notes().len(), 3);
    for _ in 0..2 {
        read(&town, &mut first, true).unwrap();
        read(&town, &mut reporter(Mode::Report), true).unwrap();
    }
    assert_eq!(town.notes().len(), 4);
    let last = town.state.borrow().notes[3].clone();
    assert_eq!(last.kind.known(), Some(&Comment));
    let says = format!("GitHub comment 1 was deleted\n{PAGE}#issuecomment-1\n");
    assert!(last.body.starts_with(&says), "{}", last.body);
}

/// Newer ones have pushed it off the first page, which is as far as a read goes with nothing new.
#[test]
fn a_comment_that_is_only_further_back_isnt_said_to_be_deleted() {
    let town = Town::new();
    town.set(|s| s.page = 1);
    town.says(by_owner(1, "a"));
    town.says(by_owner(2, "b"));
    let mut reporter = reporter(Mode::Report);
    for _ in 0..3 {
        read(&town, &mut reporter, true).unwrap();
    }
    assert_eq!(town.notes(), [note(Comment, "a"), note(Comment, "b")]);
}

/// The 21st says that there are more, whoever wrote how many, and a person's still comes through,
/// also from behind a page of them.
#[test]
fn a_flood_from_outside_ends_at_21_notes_and_hides_nobody() {
    let town = Town::new();
    town.set(|s| s.page = 10);
    town.says(by_owner(1, "here"));
    for id in 2..60 {
        let mut text = by_stranger(id, "spam");
        text.item.changed = at(1);
        town.says(text);
    }
    let mut first = reporter(Mode::Report);
    read(&town, &mut first, false).unwrap();
    let count = |kind| town.notes().iter().filter(|n| n.0 == kind).count();
    assert_eq!((count(Comment), count(Outside)), (1, 21));
    assert!(town.notes()[21].1.contains("than the 20 kept here"));
    // No text was read that wasn't kept.
    assert_eq!(town.state.borrow().read.len(), 21);
    // Nor was GitHub asked about the same stranger again.
    assert_eq!(town.state.borrow().asked, ["owner", "stranger"]);
    for mut text in [by_stranger(61, "more"), by_owner(62, "still here")] {
        text.item.own.written = at(2);
        text.item.changed = at(2);
        town.says(text);
    }
    for reporter in [&mut first, &mut reporter(Mode::Report)] {
        read(&town, reporter, true).unwrap();
    }
    assert_eq!((count(Comment), count(Outside)), (2, 21));
}

/// A yes is asked for again with each comment, since it may be taken back at any time, and a no
/// with each read.
#[test]
fn only_a_no_is_kept_and_only_for_one_read() {
    let town = Town::new();
    for id in [1, 2] {
        town.says(by_owner(id, "a"));
        town.says(by_stranger(id + 2, "b"));
    }
    let asked = || std::mem::take(&mut town.state.borrow_mut().asked);
    // A dry run writes nothing, so the second task's comments are as new as the first's.
    let mut dry = reporter(Mode::Say);
    read_for(&["uwb-1", "uwb-2"], &town, &mut dry, false).unwrap();
    assert_eq!(asked(), ["owner", "owner", "stranger", "owner", "owner"]);

    let mut reporter = reporter(Mode::Report);
    read(&town, &mut reporter, false).unwrap();
    assert_eq!(asked(), ["owner", "owner", "stranger"]);
    town.set(|s| {
        s.writers.insert("stranger".to_owned());
    });
    town.edits(4, 1, "now I can");
    read(&town, &mut reporter, false).unwrap();
    assert_eq!(asked(), ["stranger"]);
    assert_eq!(town.notes().last(), Some(&note(Comment, "now I can")));
}

/// A page with nothing new ends the read, and so does one from before the start.
#[test]
fn only_as_many_pages_are_read_as_hold_something_new() {
    let town = Town::new();
    town.set(|s| s.page = 10);
    for id in 0..50 {
        let mut text = by_owner(id, "x");
        text.item.own.written = at(if id < 25 { -60 } else { 0 });
        text.item.changed = text.item.own.written;
        town.says(text);
    }
    let pages = || std::mem::take(&mut town.state.borrow_mut().pages);
    let mut reporter = reporter(Mode::Report);
    read(&town, &mut reporter, false).unwrap();
    assert_eq!((town.notes().len(), pages()), (25, 2));
    read(&town, &mut reporter, false).unwrap();
    assert_eq!(pages(), 0);
}

/// It is logged once, told as unread, and written down once GitHub answers, also from behind a
/// page with nothing new.
#[test]
fn a_comment_waits_for_what_github_or_muster_wont_say_yet() {
    let town = Town::new();
    town.set(|s| {
        s.silent = true;
        s.page = 1;
    });
    town.says(by_owner(1, "a"));
    town.says(comment(2, Some(account(Kind::Bot, "dependabot")), "b"));
    let mut reporter = reporter(Mode::Report);
    let log = read(&town, &mut reporter, false).unwrap();
    assert!(log.contains("comment_waits"), "{log}");
    assert_eq!(reporter.take_unread().len(), 1);
    assert_eq!(read(&town, &mut reporter, false).unwrap(), "");
    town.set(|s| {
        s.silent = false;
        s.refuses = true;
    });
    read(&town, &mut reporter, false).unwrap();
    assert_eq!(town.notes(), []);
    town.set(|s| s.refuses = false);
    read(&town, &mut reporter, false).unwrap();
    assert_eq!(town.notes(), [note(Comment, "a")]);
}

/// Somebody else edits it between the list and the text: what was sorted isn't what would be
/// relayed.
#[test]
fn a_comment_that_changes_while_it_is_read_is_sorted_again() {
    let town = Town::new();
    town.says(by_owner(1, "a"));
    town.set(|s| {
        s.meanwhile = Some(|texts| {
            let item = &mut texts[0].item;
            item.own.edited = Some(at(1));
            item.own.editor = Some(user("stranger"));
            texts[0].body = "zebrafinch".to_owned();
        });
    });
    let mut reporter = reporter(Mode::Report);
    for _ in 0..3 {
        read(&town, &mut reporter, true).unwrap();
    }
    assert_eq!(town.notes(), []);
}

#[test]
fn a_dry_run_sorts_and_writes_nothing() {
    let town = Town::new();
    town.says(by_owner(1, "a"));
    town.says(by_stranger(2, "b"));
    town.says(comment(3, Some(account(Kind::Bot, "dependabot")), "c"));
    let mut reporter = reporter(Mode::Say);
    read(&town, &mut reporter, true).unwrap();
    assert_eq!(town.notes(), []);
    let shown: Vec<_> = reporter.shown().iter().map(|s| s.sorted).collect();
    assert_eq!(shown, [PERSON, OUTSIDE, BOT]);
}

/// Any order of comments, edits, deletions, restarts and lost answers, with two reporters: once
/// both have read in peace, each comment that is there has one note of its last edit, no source is
/// there twice, and nobody's word was taken for another's.
#[test]
fn any_order_of_reads_ends_in_the_same_notes() {
    let mut rng = fastrand::Rng::with_seed(0x1017);
    for case in 0..200 {
        let town = Town::new();
        town.set(|s| s.page = 3);
        let mut reporters = [reporter(Mode::Report), reporter(Mode::Report)];
        let mut next = 1;
        for minute in 1..40 {
            let ids: Vec<u64> = {
                let state = town.state.borrow();
                state.texts.iter().map(|t| t.item.place.what().1).collect()
            };
            match rng.u8(0..8) {
                0 | 1 => {
                    let (author, body) = if rng.bool() {
                        ("owner", format!("person {next}"))
                    } else {
                        ("stranger", format!("outside {next}"))
                    };
                    let mut text = comment(next, Some(user(author)), &body);
                    text.item.own.written = at(minute);
                    text.item.changed = at(minute);
                    town.says(text);
                    next += 1;
                }
                2 if !ids.is_empty() => {
                    let id = ids[rng.usize(..ids.len())];
                    let whose = {
                        let state = town.state.borrow();
                        let text = state.texts.iter().find(|t| t.item.place.what().1 == id);
                        let owner = text.unwrap().item.own.author == Some(user("owner"));
                        if owner { "person" } else { "outside" }
                    };
                    town.edits(id, minute, &format!("{whose} {id} at {minute}"));
                }
                3 if !ids.is_empty() => town.deletes(ids[rng.usize(..ids.len())]),
                4 => town.set(|s| s.lost = 1),
                5 => reporters[rng.usize(..2)] = reporter(Mode::Report),
                _ => {
                    let _ = read(&town, &mut reporters[rng.usize(..2)], rng.bool());
                }
            }
        }
        town.set(|s| s.lost = 0);
        for reporter in &mut reporters {
            read(&town, reporter, true).unwrap();
        }
        let state = town.state.borrow();
        let sources: BTreeSet<_> = state.notes.iter().map(|n| n.source.clone()).collect();
        assert_eq!(sources.len(), state.notes.len(), "{case}");
        let says_more = |note: &NoteView| note.body.starts_with("There are more comments");
        let full = state.notes.iter().any(says_more);
        let outside = |note: &&NoteView| note.kind.known() == Some(&Outside);
        let kept = state.notes.iter().filter(outside).count();
        assert!(if full { kept == 21 } else { kept <= 20 }, "{case}: {kept}");
        for text in &state.texts {
            let of_it = |note: &&NoteView| note.body.ends_with(&format!("\n{}", text.body));
            let of_it = state.notes.iter().filter(of_it).count();
            // One from outside may have come after the last that is kept.
            let over = full && text.item.own.author != Some(user("owner"));
            assert!(of_it == 1 || (of_it == 0 && over), "{case}: {text:?}");
        }
        for note in state.notes.iter().filter(|note| !says_more(note)) {
            let person = note.kind.known() == Some(&Comment);
            let last = note.body.lines().last().unwrap();
            assert!(
                last.starts_with(if person { "person" } else { "outside" })
                    || (person && note.body.contains("was deleted")),
                "{case}: {note:?}"
            );
        }
    }
}

// ---- which pull requests -----------------------------------------------------------------------

/// A run that went back to its work names no pull request any more, so the last one counts, after
/// a restart too. One that starts anew has none.
#[test]
fn a_run_that_went_back_keeps_its_pull_request_over_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let kept = dir.path().join("uwb.pulls.json");
    let start = |mode| {
        let mut all = reporter(mode);
        all.settings.kept.clone_from(&kept);
        Comments::new(all.settings)
    };
    let clock = Stopped::at(at(0));
    let written = Written::default();
    let log = written.log(&clock, None);
    let id: TaskId = "uwb-1".parse().unwrap();
    let follow = |comments: &mut Comments, now, went_back| {
        let pulls = comments.follow([(&id, now, went_back)].into_iter(), &log);
        pulls.get(&id).copied()
    };
    // A dry run leaves no trace.
    assert_eq!(follow(&mut start(Mode::Say), Some(17), false), Some(17));
    assert!(!kept.exists());
    assert_eq!(follow(&mut start(Mode::Report), None, true), None);
    assert_eq!(follow(&mut start(Mode::Report), Some(17), false), Some(17));
    assert_eq!(follow(&mut start(Mode::Report), None, true), Some(17));
    assert_eq!(follow(&mut start(Mode::Report), None, false), None);
    assert_eq!(follow(&mut start(Mode::Report), None, true), None);
    assert_eq!(written.text(), "");
    // What can't be read is as if it weren't there, and what can't be kept is logged.
    std::fs::write(&kept, "{").unwrap();
    assert_eq!(follow(&mut start(Mode::Report), None, true), None);
    assert_eq!(
        follow(&mut reporter(Mode::Report), Some(17), false),
        Some(17)
    );
    assert_eq!(written.count("state_failed"), 1);
}
