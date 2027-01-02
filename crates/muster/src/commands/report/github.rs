//! What the reporter reads of GitHub, through `gh`, and the token it reads it with
//! (docs/ci-events.md, "Reading GitHub" and "Its GitHub token").
//!
//! `gh` is run with fixed arguments, a repository and numbers that were checked, and never
//! through a shell. Its answers are read as data: only the fields below, the texts among them
//! compared and never repeated.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use jiff::Timestamp;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::comments::{
    Account, Hands, Item, Kind, List, Listed, OnCode, Page, Place, Text, Verdict, is_login,
};
use super::judge::{Conclusion, Job, WorkflowRun};
use crate::config::{ConfigError, read_token_file};

/// The host. The event streams are only for this one.
const HOST: &str = "github.com";

/// The longest one call of `gh` may take.
const CALL: Duration = Duration::from_mins(1);

/// How often a running `gh` is looked at.
const LOOK_EVERY: Duration = Duration::from_millis(20);

/// How many items a page of GitHub's has at most.
const PAGE: usize = 100;

/// How many pages of one list are read. GitHub gives no more of a search by commit.
const PAGES: usize = 10;

/// How many pull requests one query asks for.
const PULLS: usize = 50;

/// The same with their comments and reviews. GitHub answers no query for over 500,000 items, and
/// counts a hundred comments on the code for each of a hundred reviews.
const PULLS_WITH_COMMENTS: usize = 10;

/// How long to wait when GitHub says to slow down and not for how long.
const SLOW_DOWN: Duration = Duration::from_mins(1);

/// The most of what `gh` says about a failure that is logged.
const SAID: usize = 200;

/// The kinds of event a stream is for: a check suite completed, the head changed, and the pull
/// request was closed, merged, reopened, or became a draft or ready.
pub(super) const EVENTS: [&str; 3] = [
    "com.github.pull_request.check_suite.status.changed.v1",
    "com.github.pull_request.head.changed.v1",
    "com.github.pull_request.state.changed.v1",
];

/// The same with the comments, which a submitted review is one of.
pub(super) const EVENTS_WITH_REVIEWS: [&str; 4] = [
    EVENTS[0],
    EVENTS[1],
    "com.github.pull_request.review.submitted.v1",
    EVENTS[2],
];

/// A repository on GitHub: `owner/name`, both of the characters GitHub gives one, so it can stand
/// in a path or an address as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    owner: String,
    name: String,
}

/// Text that names no repository on GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("not a repository on GitHub, such as someone/project")]
pub struct NotARepository;

impl core::str::FromStr for Repository {
    type Err = NotARepository;

    fn from_str(text: &str) -> Result<Self, NotARepository> {
        let plain = |part: &str, more: &[char]| {
            (1..=100).contains(&part.len())
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || more.contains(&c))
        };
        let (owner, name) = text.split_once('/').ok_or(NotARepository)?;
        let good = plain(owner, &['-', '_'])
            && !owner.starts_with('-')
            && plain(name, &['-', '_', '.'])
            && !matches!(name, "." | "..");
        good.then(|| Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
        .ok_or(NotARepository)
    }
}

impl core::fmt::Display for Repository {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

impl Repository {
    /// The address that those of its pull requests begin with.
    pub(super) fn pulls(&self) -> String {
        format!("https://{HOST}/{self}/pull")
    }

    /// The address of its pull request `number`, as an event subscription names it.
    fn pull(&self, number: u64) -> String {
        format!("{}/{number}", self.pulls())
    }
}

/// The reporter's GitHub token. `Debug` never prints it.
#[derive(Clone)]
pub(super) struct Token(String);

impl core::fmt::Debug for Token {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Token(..)")
    }
}

/// A token file that belongs to somebody else.
#[derive(Debug, thiserror::Error)]
#[error("the token file {} belongs to another user, who may read or change it", .0.display())]
pub(super) struct NotOurs(PathBuf);

/// Why a token file can't be used.
#[derive(Debug, thiserror::Error)]
pub(super) enum TokenError {
    #[error(transparent)]
    File(#[from] ConfigError),
    #[error(transparent)]
    Owner(#[from] NotOurs),
}

impl Token {
    /// Reads the file, by the rule of the password files (docs/security.md, "Password file
    /// format"): nobody but its owner may use it, and that is this user or root.
    pub(super) fn read(path: &Path) -> Result<Self, TokenError> {
        let (text, owner) = read_token_file(path)?;
        if !may_own(owner, nix::unistd::geteuid().as_raw()) {
            return Err(NotOurs(path.to_owned()).into());
        }
        Ok(Self(text))
    }

    /// The token, for `gh`'s environment and to keep it out of a log.
    pub(super) fn expose(&self) -> &str {
        &self.0
    }
}

/// Whether a token file of the user `owner` may be used by `user`: its own, or root's, and root
/// uses anybody's.
const fn may_own(owner: u32, user: u32) -> bool {
    owner == user || owner == 0 || user == 0
}

/// Whether GitHub says that the pull request can be merged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mergeable {
    Yes,
    Conflicting,
    /// GitHub hasn't worked it out: never taken for a conflict.
    Unknown,
}

impl Mergeable {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Yes => "mergeable",
            Self::Conflicting => "conflicting",
            Self::Unknown => "unknown",
        }
    }
}

/// A pull request, as it is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Pull {
    pub(super) open: bool,
    pub(super) draft: bool,
    /// Whether its head is in another repository.
    pub(super) fork: bool,
    pub(super) mergeable: Mergeable,
    pub(super) branch: String,
    pub(super) head: String,
}

/// Which attempts' jobs to list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Attempts {
    Latest,
    All,
}

/// Why GitHub couldn't be read.
#[derive(Debug, thiserror::Error)]
pub(super) enum GithubError {
    #[error("can't run `{}`", program.display())]
    NoGh {
        program: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("the reporter is stopping")]
    Stopping,
    #[error("`gh` didn't finish within {CALL:?}")]
    TimedOut,
    /// No answer from GitHub: the network, most likely. With what `gh` says of it.
    #[error("no answer from GitHub: {said}")]
    NoAnswer { said: String },
    #[error("GitHub refused the token (401): it has expired, was revoked, or isn't one")]
    TokenRefused,
    #[error("GitHub's rate limit is spent")]
    Limited(Until),
    #[error("GitHub refuses to show {what} (HTTP {status}): does the token have the permission?")]
    Refused { what: &'static str, status: u16 },
    #[error("GitHub failed (HTTP {0})")]
    Failed(u16),
    #[error("GitHub's answer about {what} isn't what it was")]
    Unreadable {
        what: &'static str,
        #[source]
        source: serde_json::Error,
    },
    /// GitHub answered the query with errors and without the pull requests.
    #[error("GitHub answered the query for the pull requests with an error")]
    Query,
    #[error("GitHub lists more {0} than are read, so nothing is judged by them")]
    TooMany(&'static str),
}

/// How long GitHub asks to wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Until {
    After(Duration),
    At(Timestamp),
}

/// What is read of GitHub: `gh` in use, and a world of their own in the tests.
pub(super) trait Forge {
    /// Those of the pull requests that there are.
    fn pulls(&self, numbers: &[u64]) -> Result<BTreeMap<u64, Pull>, GithubError>;
    /// The workflow runs that a pull request started on `head`, all of them.
    fn runs(&self, head: &str) -> Result<Vec<WorkflowRun>, GithubError>;
    /// The jobs of a workflow run.
    fn jobs(&self, run: u64, attempts: Attempts) -> Result<Vec<Job>, GithubError>;
    /// Ends this account's subscription to [`EVENTS`] of the pull request, if there is one.
    fn unsubscribe(&self, pull: u64) -> Result<(), GithubError>;
    /// Those of the pull requests that there are, with their comments and reviews.
    fn talks(&self, numbers: &[u64]) -> Result<BTreeMap<u64, Listed>, GithubError>;
    /// The page of a pull request's list that begins at `at`.
    fn older(&self, pull: u64, list: List, at: &str) -> Result<Page, GithubError>;
    /// A comment or a review with its text and at most `on_code` of its comments on the code;
    /// nothing if it is gone.
    fn text(&self, item: &Item, on_code: usize) -> Result<Option<Text>, GithubError>;
    /// Whether the account may write to the repository.
    fn writes(&self, login: &str) -> Result<bool, GithubError>;
    /// Whether GitHub has no such comment or review any more.
    fn is_gone(&self, pull: u64, place: Place) -> Result<bool, GithubError>;
}

/// `gh`, for one repository.
#[derive(Debug, Clone)]
pub(super) struct Gh {
    program: PathBuf,
    repository: Repository,
    token: Option<Token>,
    /// A private directory without a sign-in, in place of the user's own, with [`Self::token`].
    config: PathBuf,
    /// Set when the reporter ends, so a call ends too.
    stop: Arc<AtomicBool>,
    /// The kinds of event that a stream is for.
    events: &'static [&'static str],
}

/// An answer of GitHub's: its status, the headers that say to wait, and its body.
struct Answer {
    status: u16,
    retry_after: Option<Duration>,
    /// When the limit is renewed, if it is spent.
    spent_until: Option<Timestamp>,
    body: Vec<u8>,
}

impl Gh {
    pub(super) const fn new(
        program: PathBuf,
        repository: Repository,
        token: Option<Token>,
        config: PathBuf,
        stop: Arc<AtomicBool>,
    ) -> Self {
        Self {
            program,
            repository,
            token,
            config,
            stop,
            events: &EVENTS,
        }
    }

    /// Has a submitted review wake the reporter too.
    pub(super) const fn with_reviews(mut self) -> Self {
        self.events = &EVENTS_WITH_REVIEWS;
        self
    }

    pub(super) const fn repository(&self) -> &Repository {
        &self.repository
    }

    /// `gh`, with the token in its environment and nowhere else, and none of the variables that
    /// would send it elsewhere, sign it in otherwise or make it print its requests.
    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        for name in ["GH_HOST", "GH_REPO", "GH_DEBUG", "DEBUG", "GH_FORCE_TTY"] {
            command.env_remove(name);
        }
        command
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .stdin(Stdio::null());
        if let Some(token) = &self.token {
            for name in ["GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN"] {
                command.env_remove(name);
            }
            command
                .env("GH_TOKEN", token.expose())
                .env("GH_CONFIG_DIR", &self.config);
        }
        command
    }

    /// Starts `gh event listen` for the pull request. Both its outputs go into one pipe, whose
    /// other end is returned.
    pub(super) fn listen(&self, pull: u64) -> io::Result<(Child, io::PipeReader)> {
        let (reader, writer) = io::pipe()?;
        let child = self
            .command()
            .args(["event", "listen", "--follow", "--resource"])
            .arg(self.repository.pull(pull))
            .args(["--event", &self.events.join(",")])
            .stdout(writer.try_clone()?)
            .stderr(writer)
            .spawn()?;
        Ok((child, reader))
    }

    /// `gh api --include` with `args`: GitHub's answer, whatever its status.
    fn ask(&self, args: &[&str]) -> Result<Answer, GithubError> {
        let no_gh = |source| GithubError::NoGh {
            program: self.program.clone(),
            source,
        };
        let mut child = self
            .command()
            .args(["api", "--include", "--hostname", HOST])
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(no_gh)?;
        let out = child.stdout.take().map(drain);
        let err = child.stderr.take().map(drain);
        let ended = self.wait(&mut child);
        if ended.is_err() {
            // By its handle, so it is this child and no other.
            let _ = child.kill();
            let _ = child.wait();
        }
        let text = |reader: Option<thread::JoinHandle<Vec<u8>>>| {
            reader.and_then(|r| r.join().ok()).unwrap_or_default()
        };
        ended?;
        let (out, err) = (text(out), text(err));
        parse(&out).ok_or_else(|| GithubError::NoAnswer {
            said: last_line(&err, self.token.as_ref().map(Token::expose)),
        })
    }

    /// Waits for `child`, no longer than [`CALL`] and not once the reporter is stopping.
    fn wait(&self, child: &mut Child) -> Result<(), GithubError> {
        let began = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return Ok(()),
                Ok(None) if self.stop.load(Ordering::Relaxed) => return Err(GithubError::Stopping),
                Ok(None) if began.elapsed() > CALL => return Err(GithubError::TimedOut),
                Ok(None) => thread::sleep(LOOK_EVERY),
                Err(source) => {
                    return Err(GithubError::NoGh {
                        program: self.program.clone(),
                        source,
                    });
                }
            }
        }
    }

    /// The body of the answer that is `what`, or why there is none.
    fn body(&self, what: &'static str, args: &[&str]) -> Result<Vec<u8>, GithubError> {
        body_of(what, self.ask(args)?)
    }

    /// GitHub's answer to a GraphQL query about the repository, with `more` of its variables.
    fn query(
        &self,
        what: &'static str,
        query: &str,
        more: &[&str],
    ) -> Result<Vec<u8>, GithubError> {
        let query = format!("query={query}");
        let owner = format!("owner={}", self.repository.owner);
        let name = format!("name={}", self.repository.name);
        let mut args = vec!["graphql", "-f", &query, "-f", &owner, "-f", &name];
        for variable in more {
            args.extend(["-f", *variable]);
        }
        self.body(what, &args)
    }

    /// Every item of a list, whose pages `list` reads.
    fn pages<P: DeserializeOwned, T>(
        &self,
        what: &'static str,
        path: &str,
        list: impl Fn(P) -> Vec<T>,
    ) -> Result<Vec<T>, GithubError> {
        let mut all = Vec::new();
        for page in 1..=PAGES {
            let path = format!("{path}&per_page={PAGE}&page={page}");
            let items = list(read(what, &self.body(what, &[&path])?)?);
            let full = items.len() >= PAGE;
            all.extend(items);
            if !full {
                return Ok(all);
            }
        }
        Err(GithubError::TooMany(what))
    }
}

const SLOW_DOWN_UNTIL: Until = Until::After(SLOW_DOWN);

impl Forge for Gh {
    fn pulls(&self, numbers: &[u64]) -> Result<BTreeMap<u64, Pull>, GithubError> {
        let mut found = BTreeMap::new();
        // With none, the query still says whether GitHub answers and takes the token.
        let none: &[u64] = &[];
        let chunks: Vec<&[u64]> = if numbers.is_empty() {
            vec![none]
        } else {
            numbers.chunks(PULLS).collect()
        };
        for chunk in chunks {
            let body = self.query("the pull requests", &query(chunk, ""), &[])?;
            found.extend(read_pulls(&body)?);
        }
        Ok(found)
    }

    fn runs(&self, head: &str) -> Result<Vec<WorkflowRun>, GithubError> {
        // Muster takes only a commit's name for a head. Nothing else goes into an address.
        if head.is_empty() || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(Vec::new());
        }
        let path = format!(
            "repos/{}/actions/runs?head_sha={head}&event=pull_request",
            self.repository
        );
        let listed = self.pages("the workflow runs", &path, |page: RunsPage| {
            page.workflow_runs
        })?;
        Ok(listed
            .into_iter()
            .filter(|run| run.head_sha == head && run.event == "pull_request")
            .map(Into::into)
            .collect())
    }

    fn jobs(&self, run: u64, attempts: Attempts) -> Result<Vec<Job>, GithubError> {
        let filter = match attempts {
            Attempts::Latest => "latest",
            Attempts::All => "all",
        };
        let path = format!(
            "repos/{}/actions/runs/{run}/jobs?filter={filter}",
            self.repository
        );
        let listed = self.pages("a workflow run's jobs", &path, |page: JobsPage| page.jobs)?;
        Ok(listed.into_iter().map(Into::into).collect())
    }

    fn unsubscribe(&self, pull: u64) -> Result<(), GithubError> {
        let what = "the event subscriptions";
        let path = format!("event-subscriptions?per_page={PAGE}");
        let page: Subscriptions = read(what, &self.body(what, &[&path])?)?;
        let resource = self.repository.pull(pull);
        for ours in page.subscriptions.iter().filter(|s| s.is(&resource)) {
            let path = format!("event-subscriptions/{}", ours.id);
            self.body(what, &["--method", "DELETE", &path])?;
        }
        Ok(())
    }

    fn talks(&self, numbers: &[u64]) -> Result<BTreeMap<u64, Listed>, GithubError> {
        let lists = format!("{} {}", comments(""), reviews(""));
        let mut found = BTreeMap::new();
        for chunk in numbers.chunks(PULLS_WITH_COMMENTS) {
            let body = self.query(COMMENTS, &query(chunk, &lists), &[])?;
            found.extend(read_talks(&body)?);
        }
        Ok(found)
    }

    fn older(&self, pull: u64, list: List, at: &str) -> Result<Page, GithubError> {
        let of = match list {
            List::Comments => comments(",after:$at"),
            List::Reviews => reviews(",before:$at"),
        };
        let query = format!(
            "query($owner:String!,$name:String!,$at:String!){{repository(owner:$owner,name:$name)\
             {{id p{pull}:pullRequest(number:{pull}){{{of}}}}} {LIMIT}}}"
        );
        read_older(&self.query(COMMENTS, &query, &[&format!("at={at}")])?)
    }

    fn text(&self, item: &Item, on_code: usize) -> Result<Option<Text>, GithubError> {
        let id = format!("id={}", item.node);
        let query = format!("query={}", text_query(on_code));
        let body = self.body(A_COMMENT, &["graphql", "-f", &query, "-f", &id])?;
        read_text(&body, item.place)
    }

    fn writes(&self, login: &str) -> Result<bool, GithubError> {
        // Nothing else goes into an address. GitHub gives no person another login.
        if !is_login(login) {
            return Ok(false);
        }
        let what = "what an account may do";
        let path = format!("repos/{}/collaborators/{login}/permission", self.repository);
        let answer: Permission = read(what, &self.body(what, &[&path])?)?;
        Ok(matches!(
            answer.permission.as_str(),
            "admin" | "write" | "read"
        ))
    }

    fn is_gone(&self, pull: u64, place: Place) -> Result<bool, GithubError> {
        let of = match place {
            Place::Comment(id) => format!("issues/comments/{id}"),
            Place::Review(id) => format!("pulls/{pull}/reviews/{id}"),
        };
        let answer = self.ask(&[&format!("repos/{}/{of}", self.repository)])?;
        if answer.status == 404 {
            return Ok(true);
        }
        body_of(A_COMMENT, answer).map(|_| false)
    }
}

/// The body of an answer that is `what`, or why it isn't that.
fn body_of(what: &'static str, answer: Answer) -> Result<Vec<u8>, GithubError> {
    let limited = answer
        .retry_after
        .map(Until::After)
        .or(answer.spent_until.map(Until::At));
    match (answer.status, limited) {
        (200..=299, _) => Ok(answer.body),
        (401, _) => Err(GithubError::TokenRefused),
        (403 | 429, Some(until)) => Err(GithubError::Limited(until)),
        (429, None) => Err(GithubError::Limited(SLOW_DOWN_UNTIL)),
        (status @ 400..=499, _) => Err(GithubError::Refused { what, status }),
        (status, _) => Err(GithubError::Failed(status)),
    }
}

/// The last line of `output`, short, on one line and without `secret`.
pub(super) fn last_line(output: &[u8], secret: Option<&str>) -> String {
    let text = String::from_utf8_lossy(output);
    let line = text.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("");
    let line = secret.map_or_else(|| line.to_owned(), |s| line.replace(s, "***"));
    line.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(SAID)
        .collect()
}

/// Reads a pipe to its end on a thread of its own, so that neither of two can fill up while the
/// other is read.
fn drain(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut all = Vec::new();
        // What came before an error is still an answer, or part of one, which doesn't parse.
        let _ = pipe.read_to_end(&mut all);
        all
    })
}

/// Parses what `gh api --include` prints: the status line, the headers, an empty line, the body.
/// `None` when it isn't that, as when there was no answer.
fn parse(output: &[u8]) -> Option<Answer> {
    let mut rest = output;
    let mut line = || {
        let end = rest.iter().position(|b| *b == b'\n')?;
        let line = String::from_utf8_lossy(&rest[..end]).trim().to_owned();
        rest = &rest[end + 1..];
        Some(line)
    };
    let first = line()?;
    let status = first
        .strip_prefix("HTTP/")?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()?;
    let mut headers = BTreeMap::new();
    loop {
        let header = line()?;
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let number = |name: &str| headers.get(name).and_then(|v| v.parse::<u32>().ok());
    Some(Answer {
        status,
        retry_after: number("retry-after").map(|s| Duration::from_secs(s.into())),
        spent_until: (number("x-ratelimit-remaining") == Some(0))
            .then(|| number("x-ratelimit-reset"))
            .flatten()
            .and_then(|s| Timestamp::from_second(s.into()).ok()),
        body: rest.to_vec(),
    })
}

fn read<T: DeserializeOwned>(what: &'static str, body: &[u8]) -> Result<T, GithubError> {
    serde_json::from_slice(body).map_err(|source| GithubError::Unreadable { what, source })
}

/// What is read, for an error that names it.
const COMMENTS: &str = "the pull requests' comments";
const A_COMMENT: &str = "a comment";

/// What a query asks of its own cost, to learn when the limit is renewed if that is spent.
const LIMIT: &str = "rateLimit{cost remaining resetAt}";

/// Who wrote a text and who changed it last, and when.
const HANDS: &str = "createdAt lastEditedAt author{__typename login} editor{__typename login}";

/// A page of a pull request's comments, those changed last first. `from` says where it begins.
fn comments(from: &str) -> String {
    format!(
        "comments(first:{PAGE}{from},orderBy:{{field:UPDATED_AT,direction:DESC}})\
         {{pageInfo{{more:hasNextPage at:endCursor}} \
         nodes{{id fullDatabaseId updatedAt isMinimized {HANDS}}}}}"
    )
}

/// A page of its reviews, from the newest back.
fn reviews(from: &str) -> String {
    format!(
        "reviews(last:{PAGE}{from}){{pageInfo{{more:hasPreviousPage at:startCursor}} \
         nodes{{id fullDatabaseId updatedAt isMinimized state submittedAt {HANDS} \
         comments(first:{PAGE}){{totalCount nodes{{fullDatabaseId isMinimized {HANDS}}}}}}}}}"
    )
}

/// One comment or review by its name in GraphQL, `$id`, with its text and the first `on_code` of
/// its comments on the code.
fn text_query(on_code: usize) -> String {
    format!(
        "query($id:ID!){{node(id:$id){{\
         ...on IssueComment{{id fullDatabaseId updatedAt isMinimized body {HANDS}}} \
         ...on PullRequestReview{{id fullDatabaseId updatedAt isMinimized body state submittedAt \
         commit{{oid}} {HANDS} comments(first:{on_code}){{totalCount \
         nodes{{fullDatabaseId isMinimized path line originalLine body {HANDS}}}}}}}}} {LIMIT}}}"
    )
}

/// One query for all of `numbers`, each under a name of its own, and of each `lists` too.
fn query(numbers: &[u64], lists: &str) -> String {
    let mut query =
        "query($owner:String!,$name:String!){repository(owner:$owner,name:$name){id".to_owned();
    for n in numbers {
        // Writing to a `String` can't fail.
        let _ = write!(
            query,
            " p{n}:pullRequest(number:{n}){{number state isDraft isCrossRepository mergeable \
             headRefName headRefOid {lists}}}"
        );
    }
    let _ = write!(query, "}} {LIMIT}}}");
    query
}

#[derive(Deserialize)]
struct Queried {
    #[serde(default)]
    data: Option<QueriedData>,
    #[serde(default)]
    errors: Vec<QueryError>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueriedData {
    #[serde(default)]
    repository: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(default)]
    node: Option<serde_json::Value>,
    #[serde(default)]
    rate_limit: Option<RateLimit>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RateLimit {
    reset_at: Timestamp,
}

#[derive(Deserialize)]
struct QueryError {
    #[serde(default, rename = "type")]
    kind: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullNode {
    number: u64,
    state: String,
    is_draft: bool,
    is_cross_repository: bool,
    mergeable: String,
    head_ref_name: String,
    head_ref_oid: String,
}

impl From<PullNode> for Pull {
    fn from(node: PullNode) -> Self {
        Self {
            open: node.state == "OPEN",
            draft: node.is_draft,
            fork: node.is_cross_repository,
            mergeable: match node.mergeable.as_str() {
                "MERGEABLE" => Mergeable::Yes,
                "CONFLICTING" => Mergeable::Conflicting,
                _ => Mergeable::Unknown,
            },
            branch: node.head_ref_name,
            head: node.head_ref_oid,
        }
    }
}

/// The pull requests in the query's answer. One that GitHub doesn't have is left out.
fn read_pulls(body: &[u8]) -> Result<BTreeMap<u64, Pull>, GithubError> {
    let nodes: Vec<PullNode> = read_nodes("the pull requests", body)?;
    Ok(nodes.into_iter().map(|n| (n.number, n.into())).collect())
}

/// The same, each with its comments and reviews.
fn read_talks(body: &[u8]) -> Result<BTreeMap<u64, Listed>, GithubError> {
    let nodes: Vec<TalkNode> = read_nodes(COMMENTS, body)?;
    let listed = |node: TalkNode| {
        let number = node.pull.number;
        let on = Listed {
            pull: node.pull.into(),
            comments: node.comments.into(),
            reviews: node.reviews.into(),
        };
        (number, on)
    };
    Ok(nodes.into_iter().map(listed).collect())
}

/// The one page in the answer. A pull request that is gone has none.
fn read_older(body: &[u8]) -> Result<Page, GithubError> {
    let nodes: Vec<OlderNode> = read_nodes(COMMENTS, body)?;
    let page = |node: OlderNode| match node {
        OlderNode::Comments { comments } => comments.into(),
        OlderNode::Reviews { reviews } => reviews.into(),
    };
    Ok(nodes.into_iter().next().map(page).unwrap_or_default())
}

/// The comment or review in the answer, if GitHub still has it.
fn read_text(body: &[u8], place: Place) -> Result<Option<Text>, GithubError> {
    let Some(node) = answered(A_COMMENT, body)?.node else {
        return Ok(None);
    };
    let unreadable = |source| GithubError::Unreadable {
        what: A_COMMENT,
        source,
    };
    let text = match place {
        Place::Comment(_) => serde_json::from_value::<CommentNode>(node)
            .map_err(unreadable)?
            .into(),
        Place::Review(_) => serde_json::from_value::<ReviewNode>(node)
            .map_err(unreadable)?
            .into(),
    };
    Ok(Some(text))
}

/// The pull requests in the answer to a query for them, as far as `T` reads them.
fn read_nodes<T: DeserializeOwned>(what: &'static str, body: &[u8]) -> Result<Vec<T>, GithubError> {
    let nodes = answered(what, body)?.repository.ok_or(GithubError::Query)?;
    nodes
        .into_iter()
        .filter(|(name, node)| name != "id" && !node.is_null())
        .map(|(_, node)| serde_json::from_value(node))
        .collect::<Result<_, _>>()
        .map_err(|source| GithubError::Unreadable { what, source })
}

/// What a query's answer holds. That GitHub doesn't have something is no error; any other error in
/// it, and nothing is known.
fn answered(what: &'static str, body: &[u8]) -> Result<QueriedData, GithubError> {
    let answer: Queried = read(what, body)?;
    let is = |e: &QueryError, kind: &str| e.kind.as_deref() == Some(kind);
    if answer.errors.iter().any(|e| is(e, "RATE_LIMITED")) {
        let reset = answer.data.and_then(|d| d.rate_limit).map(|l| l.reset_at);
        return Err(GithubError::Limited(
            reset.map_or(SLOW_DOWN_UNTIL, Until::At),
        ));
    }
    if !answer.errors.iter().all(|e| is(e, "NOT_FOUND")) {
        return Err(GithubError::Query);
    }
    answer.data.ok_or(GithubError::Query)
}

/// A pull request with its lists.
#[derive(Deserialize)]
struct TalkNode {
    #[serde(flatten)]
    pull: PullNode,
    comments: Nodes<CommentNode>,
    reviews: Nodes<ReviewNode>,
}

/// One more page of one of its lists.
#[derive(Deserialize)]
#[serde(untagged)]
enum OlderNode {
    Comments { comments: Nodes<CommentNode> },
    Reviews { reviews: Nodes<ReviewNode> },
}

/// A page of a list. GitHub may leave out an item that it can't show.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Nodes<T> {
    page_info: PageInfo,
    nodes: Vec<Option<T>>,
}

#[derive(Deserialize)]
struct PageInfo {
    more: bool,
    at: Option<String>,
}

impl<T: Into<Text>> From<Nodes<T>> for Page {
    fn from(page: Nodes<T>) -> Self {
        let item = |node: T| node.into().item;
        Self {
            items: page.nodes.into_iter().flatten().map(item).collect(),
            next: page.page_info.at.filter(|_| page.page_info.more),
        }
    }
}

/// A number of GitHub's, which it gives as text where it may be too large for a GraphQL `Int`.
#[derive(Clone, Copy, Deserialize)]
#[serde(try_from = "Number")]
struct Id(u64);

#[derive(Deserialize)]
#[serde(untagged)]
enum Number {
    Text(String),
    Plain(u64),
}

impl TryFrom<Number> for Id {
    type Error = core::num::ParseIntError;

    fn try_from(number: Number) -> Result<Self, Self::Error> {
        match number {
            Number::Text(text) => text.parse().map(Self),
            Number::Plain(number) => Ok(Self(number)),
        }
    }
}

#[derive(Deserialize)]
struct AccountNode {
    #[serde(rename = "__typename")]
    kind: String,
    login: String,
}

impl From<AccountNode> for Account {
    fn from(node: AccountNode) -> Self {
        Self {
            kind: match node.kind.as_str() {
                "User" => Kind::User,
                "Bot" => Kind::Bot,
                _ => Kind::Other,
            },
            login: node.login,
        }
    }
}

/// [`HANDS`].
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HandsNode {
    created_at: Timestamp,
    last_edited_at: Option<Timestamp>,
    author: Option<AccountNode>,
    editor: Option<AccountNode>,
}

impl From<HandsNode> for Hands {
    fn from(node: HandsNode) -> Self {
        Self {
            author: node.author.map(Into::into),
            written: node.created_at,
            edited: node.last_edited_at,
            editor: node.editor.map(Into::into),
        }
    }
}

/// A comment on the conversation. Only the query for one has its text.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommentNode {
    id: String,
    full_database_id: Id,
    updated_at: Timestamp,
    is_minimized: bool,
    #[serde(default)]
    body: String,
    #[serde(flatten)]
    hands: HandsNode,
}

impl From<CommentNode> for Text {
    fn from(node: CommentNode) -> Self {
        Self {
            item: Item {
                place: Place::Comment(node.full_database_id.0),
                node: node.id,
                changed: node.updated_at,
                left_out: node.is_minimized,
                own: node.hands.into(),
                on_code: Vec::new(),
            },
            body: node.body,
            review: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewNode {
    id: String,
    full_database_id: Id,
    updated_at: Timestamp,
    is_minimized: bool,
    state: String,
    /// None while its author still writes it.
    submitted_at: Option<Timestamp>,
    #[serde(default)]
    body: String,
    #[serde(default)]
    commit: Option<CommitNode>,
    comments: OnCodeNodes,
    #[serde(flatten)]
    hands: HandsNode,
}

#[derive(Deserialize)]
struct CommitNode {
    oid: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OnCodeNodes {
    total_count: usize,
    nodes: Vec<Option<OnCodeNode>>,
}

/// A comment on the code. One that was made on a line which has gone since has only the original
/// one.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OnCodeNode {
    full_database_id: Id,
    is_minimized: bool,
    #[serde(default)]
    path: String,
    #[serde(default)]
    line: Option<u64>,
    #[serde(default)]
    original_line: Option<u64>,
    #[serde(default)]
    body: String,
    #[serde(flatten)]
    hands: HandsNode,
}

impl From<ReviewNode> for Text {
    fn from(node: ReviewNode) -> Self {
        let more = node
            .comments
            .total_count
            .saturating_sub(node.comments.nodes.len());
        let mut own = Hands::from(node.hands);
        own.written = node.submitted_at.unwrap_or(own.written);
        let (mut hands, mut on_code) = (Vec::new(), Vec::new());
        let seen = node.comments.nodes.into_iter().flatten();
        for on in seen.filter(|on| !on.is_minimized) {
            hands.push(on.hands.into());
            on_code.push(OnCode {
                id: on.full_database_id.0,
                path: on.path,
                line: on.line.or(on.original_line),
                body: on.body,
            });
        }
        Self {
            item: Item {
                place: Place::Review(node.full_database_id.0),
                node: node.id,
                changed: node.updated_at,
                left_out: node.is_minimized
                    || node.submitted_at.is_none()
                    || node.state == "PENDING",
                own,
                on_code: hands,
            },
            body: node.body,
            review: Some(Verdict {
                state: node.state,
                commit: node.commit.map(|commit| commit.oid),
                on_code,
                more,
            }),
        }
    }
}

#[derive(Deserialize)]
struct Permission {
    permission: String,
}

#[derive(Deserialize)]
pub(super) struct RunsPage {
    pub(super) workflow_runs: Vec<RunItem>,
}

/// A workflow run as GitHub lists it.
#[derive(Deserialize)]
pub(super) struct RunItem {
    id: u64,
    workflow_id: u64,
    event: String,
    head_branch: Option<String>,
    head_sha: String,
    run_attempt: u32,
    status: String,
    conclusion: Option<String>,
    created_at: Timestamp,
    updated_at: Timestamp,
    head_repository: Option<HeadRepository>,
}

#[derive(Deserialize)]
struct HeadRepository {
    full_name: String,
}

/// How something ended: only once GitHub says that it has completed.
fn ended(status: &str, conclusion: Option<&str>) -> Option<Conclusion> {
    conclusion
        .filter(|_| status == "completed")
        .map(Conclusion::read)
}

impl From<RunItem> for WorkflowRun {
    fn from(run: RunItem) -> Self {
        Self {
            id: run.id,
            workflow: run.workflow_id,
            attempt: run.run_attempt,
            conclusion: ended(&run.status, run.conclusion.as_deref()),
            created_at: run.created_at,
            updated_at: run.updated_at,
            repository: run.head_repository.map(|r| r.full_name),
            branch: run.head_branch,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct JobsPage {
    pub(super) jobs: Vec<JobItem>,
}

/// A job as GitHub lists it.
#[derive(Deserialize)]
pub(super) struct JobItem {
    name: String,
    run_attempt: u32,
    status: String,
    conclusion: Option<String>,
}

impl From<JobItem> for Job {
    fn from(job: JobItem) -> Self {
        Self {
            conclusion: ended(&job.status, job.conclusion.as_deref()),
            name: job.name,
            attempt: job.run_attempt,
        }
    }
}

#[derive(Deserialize)]
struct Subscriptions {
    subscriptions: Vec<Subscription>,
}

#[derive(Deserialize)]
struct Subscription {
    id: String,
    resource_url: String,
    event_types: Vec<String>,
}

impl Subscription {
    /// Whether it is the one a stream of [`Gh::listen`] makes for the pull request at
    /// `resource`: that resource and exactly [`EVENTS`], or [`EVENTS_WITH_REVIEWS`], so another
    /// agent's is never ended. Its id goes into an address, so it has to look like one.
    fn is(&self, resource: &str) -> bool {
        let mut types: Vec<&str> = self.event_types.iter().map(String::as_str).collect();
        types.sort_unstable();
        (types == EVENTS || types == EVENTS_WITH_REVIEWS)
            && self.resource_url.eq_ignore_ascii_case(resource)
            && !self.id.is_empty()
            && self
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    }
}

#[cfg(test)]
mod tests;
