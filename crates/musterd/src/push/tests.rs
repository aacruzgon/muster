//! The push adapters against a local HTTP stub: each format's exact body, headers and
//! signature; overflow and Unicode; the filters and quiet hours at their boundaries (DST and
//! the health exception included); timeouts, certificate validation and redirects; parallel
//! sends to one Slack name; and a provider's 429, which pauses the name, with one redacted
//! log and one `paused` outcome per skipped batch. And the `rex` adapter, with a stand-in
//! `rex-agent`.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use jiff::{SignedDuration, Timestamp};
use muster_core::{
    AgentId, HealthChange, HealthLevel, NewNotice, Notice, NoticeKind, NoticeNumber, PushTarget,
    WebhookName,
};
use tokio::net::TcpListener;

use super::*;
use crate::config::Config;
use crate::metrics::Counter;

// ---- The stub -----------------------------------------------------------------------

/// One request the stub received.
#[derive(Debug, Clone)]
struct Got {
    path: String,
    headers: HeaderMap,
    body: Bytes,
}

/// How the stub answers.
#[derive(Debug, Clone)]
struct Answer {
    status: StatusCode,
    headers: Vec<(&'static str, String)>,
    body: String,
    delay: Duration,
    /// How many requests must be waiting for their answers before any of them gets one.
    together: Option<Arc<tokio::sync::Barrier>>,
}

impl Answer {
    fn ok() -> Self {
        Self {
            status: StatusCode::OK,
            headers: Vec::new(),
            body: String::new(),
            delay: Duration::ZERO,
            together: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Stub {
    got: Arc<Mutex<Vec<Got>>>,
    answer: Arc<Mutex<Option<Answer>>>,
}

impl Stub {
    fn got(&self) -> Vec<Got> {
        self.got
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn answer(&self, answer: Answer) {
        *self.answer.lock().unwrap_or_else(PoisonError::into_inner) = Some(answer);
    }
}

async fn record(
    State(stub): State<Stub>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    stub.got
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(Got {
            path: uri.path().to_owned(),
            headers,
            body,
        });
    let answer = stub
        .answer
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .unwrap_or_else(Answer::ok);
    tokio::time::sleep(answer.delay).await;
    if let Some(together) = answer.together {
        together.wait().await;
    }
    let mut response = (answer.status, answer.body).into_response();
    for (name, value) in answer.headers {
        response.headers_mut().insert(name, value.parse().unwrap());
    }
    response
}

/// A stub on loopback; its address.
async fn stub() -> (Stub, String) {
    let stub = Stub::default();
    let app = Router::new()
        .route("/{*path}", post(record))
        .with_state(stub.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (stub, format!("http://{addr}"))
}

// ---- Fixtures -----------------------------------------------------------------------

const BASE: &str = r#"
bind = "100.64.0.1:7070"
allowed_peers = ["host-b"]
machine_tokens = "/tmp/machine-tokens.toml"
database_url = "ws://127.0.0.1:8000"
database_user = "musterd"
"#;

fn webhooks(tables: &str) -> BTreeMap<WebhookName, crate::config::WebhookConfig> {
    let text = format!("{BASE}\n{tables}");
    Config::parse(&text, std::path::Path::new("musterd.toml"), None)
        .unwrap()
        .push
        .webhook
}

/// A timeout for a push that is answered, however loaded the machine.
const PATIENCE: Duration = Duration::from_secs(60);

/// Waits until `done`, and returns whether it came within [`PATIENCE`].
async fn comes(mut done: impl FnMut() -> bool) -> bool {
    let started = std::time::Instant::now();
    while !done() {
        if started.elapsed() >= PATIENCE {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    true
}

fn pusher(tables: &str, timeout: Duration) -> Pusher {
    Pusher::new(webhooks(tables), "rex-agent".into(), timeout).unwrap()
}

fn agent(s: &str) -> AgentId {
    s.parse().unwrap()
}

fn name(s: &str) -> WebhookName {
    s.parse().unwrap()
}

fn t(s: &str) -> Timestamp {
    s.parse().unwrap()
}

fn noon() -> Timestamp {
    t("2026-12-10T17:00:00Z")
}

fn notice(n: u64, kind: NoticeKind, task: &str, source: &str, at: Timestamp) -> Notice {
    NewNotice {
        agent: agent("mac:w-build-3"),
        kind,
        task: Some(task.parse().unwrap()),
        event: None,
        source: source.into(),
        created_at: at,
        detail: None,
        health: None,
    }
    .numbered(NoticeNumber::new(n))
}

/// An event about a task, as a notice's source.
fn event(verb: EventVerb, after: Option<serde_json::Value>) -> HistoryEntry {
    HistoryEntry {
        id: muster_core::EventId::new("ev").unwrap(),
        task: None,
        actor: muster_core::Actor::Agent(agent("mac:orch")),
        verb,
        before: None,
        after,
        at: noon(),
    }
}

fn health(n: u64, level: HealthLevel, detail: &str, at: Timestamp) -> Notice {
    NewNotice {
        agent: agent("mac:op"),
        kind: NoticeKind::Health,
        task: None,
        event: None,
        source: "notifier_lag@t".into(),
        created_at: at,
        detail: None,
        health: Some(HealthChange {
            check: "notifier_lag".into(),
            level,
            was: HealthLevel::Ok,
            detail: detail.into(),
        }),
    }
    .numbered(NoticeNumber::new(n))
}

fn out(notice: Notice, urgent: bool) -> Outgoing {
    Outgoing { notice, urgent }
}

fn lease(n: u64) -> Outgoing {
    out(
        notice(
            n,
            NoticeKind::LeaseExpiring,
            "uwb-17",
            "2026-12-10T17:04:00Z",
            noon(),
        ),
        true,
    )
}

fn closed(n: u64, task: &str) -> Outgoing {
    out(notice(n, NoticeKind::Closed, task, "ev", noon()), false)
}

fn json(got: &Got) -> serde_json::Value {
    serde_json::from_slice(&got.body).unwrap()
}

fn header<'a>(got: &'a Got, name: &str) -> Option<&'a str> {
    got.headers.get(name).map(|v| v.to_str().unwrap())
}

async fn push_one(p: &Pusher, metrics: &Metrics, hook: &str, items: &[Outgoing]) -> Outcome {
    let target = PushTarget::Webhook(name(hook));
    p.push(
        metrics,
        &agent("mac:w-build-3"),
        &target,
        items,
        noon(),
        Attempt::First,
    )
    .await
}

// ---- Formats ------------------------------------------------------------------------

/// The `muster` format: the batch as `GET /v1/inbox` shows it, in batch order, signed in
/// `Muster-Signature` over the exact body.
#[tokio::test]
async fn the_muster_format_posts_the_signed_batch() {
    let (stub, url) = stub().await;
    let p = pusher(
        &format!("[push.webhook.recv]\nurl = \"{url}/hook\"\nsecret = \"s3cret\""),
        PUSH_TIMEOUT,
    );
    let metrics = Metrics::new();
    let items = [closed(7, "uwb-3"), lease(9)];
    assert_eq!(push_one(&p, &metrics, "recv", &items).await, Outcome::Ok);
    let got = stub.got();
    let [got] = got.as_slice() else {
        panic!("{got:?}")
    };
    assert_eq!(got.path, "/hook");
    assert_eq!(header(got, "content-type"), Some("application/json"));
    let expected = serde_json::json!({
        "agent": "mac:w-build-3",
        "notices": [
            {"agent": "mac:w-build-3", "number": 7, "kind": "closed", "task": "uwb-3",
             "created_at": "2026-12-10T17:00:00Z", "summary": "uwb-3: closed"},
            {"agent": "mac:w-build-3", "number": 9, "kind": "lease_expiring", "task": "uwb-17",
             "created_at": "2026-12-10T17:00:00Z", "summary": "uwb-17: the lease ends in 4m"},
        ]
    });
    assert_eq!(json(got), expected);
    assert_eq!(
        header(got, "muster-signature"),
        Some(sign("s3cret", &got.body).as_str())
    );
    assert_eq!(metrics.count(Counter::Push("webhook:recv", "ok")), 1);
}

/// RFC 4231's HMAC-SHA256 test case 2, as `Muster-Signature` writes it.
#[test]
fn the_signature_is_hmac_sha256_in_lowercase_hex() {
    assert_eq!(
        sign("Jefe", b"what do ya want for nothing?"),
        "sha256=5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
}

/// Slack: `text` with `mrkdwn` off, `&`, `<` and `>` escaped, urgent notices first.
#[tokio::test]
async fn slack_gets_escaped_text_urgent_first() {
    let (stub, url) = stub().await;
    let p = pusher(
        &format!("[push.webhook.team]\nformat = \"slack\"\nurl = \"{url}/slack\""),
        PUSH_TIMEOUT,
    );
    let mut note = notice(5, NoticeKind::Closed, "uwb-3", "ev", noon());
    note.kind = NoticeKind::NoteAdded;
    let items = [out(note, false), lease(9), closed(2, "uwb-1")];
    assert_eq!(
        push_one(&p, &Metrics::new(), "team", &items).await,
        Outcome::Ok
    );
    let got = &stub.got()[0];
    assert_eq!(header(got, "content-type"), Some("application/json"));
    assert_eq!(
        json(got),
        serde_json::json!({
            "text": "[muster #9] lease_expiring uwb-17: the lease ends in 4m\n\
                     [muster #2] closed uwb-1: closed\n\
                     [muster #5] note_added uwb-3: another agent added a note",
            "mrkdwn": false,
        })
    );
    // Escaping counts toward the text: a summary with <@U123> & co.
    let items = [out(
        health(3, HealthLevel::Warn, "<@U123> & <!channel>", noon()),
        false,
    )];
    let text = render(Provider::Slack, &items.iter().collect::<Vec<_>>());
    assert_eq!(
        text,
        "[muster #3] health notifier_lag: warn (was ok): &lt;@U123&gt; &amp; &lt;!channel&gt;"
    );
}

/// Discord: `content`, mentions off.
#[tokio::test]
async fn discord_gets_content_with_mentions_off() {
    let (stub, url) = stub().await;
    let p = pusher(
        &format!("[push.webhook.dc]\nformat = \"discord\"\nurl = \"{url}/dc?wait=true\""),
        PUSH_TIMEOUT,
    );
    assert_eq!(
        push_one(&p, &Metrics::new(), "dc", &[closed(4, "uwb-2")]).await,
        Outcome::Ok
    );
    assert_eq!(
        json(&stub.got()[0]),
        serde_json::json!({
            "content": "[muster #4] closed uwb-2: closed",
            "allowed_mentions": {"parse": []},
        })
    );
}

/// ntfy: plain text, its title, priority and tags by urgency, and the configured click.
#[tokio::test]
async fn ntfy_gets_plain_text_and_headers() {
    let (stub, url) = stub().await;
    let p = pusher(
        &format!(
            "[push.webhook.phone]\nformat = \"ntfy\"\nurl = \"{url}/topic\"\n\
             click = \"https://tasks.example.net/inbox\""
        ),
        PUSH_TIMEOUT,
    );
    let metrics = Metrics::new();
    assert_eq!(
        push_one(&p, &metrics, "phone", &[closed(4, "uwb-2")]).await,
        Outcome::Ok
    );
    assert_eq!(
        push_one(&p, &metrics, "phone", &[closed(5, "uwb-2"), lease(6)]).await,
        Outcome::Ok
    );
    let got = stub.got();
    assert_eq!(
        header(&got[0], "content-type"),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(header(&got[0], "title"), Some("Muster notices"));
    assert_eq!(header(&got[0], "priority"), Some("3"));
    assert_eq!(header(&got[0], "tags"), Some("muster"));
    assert_eq!(
        header(&got[0], "click"),
        Some("https://tasks.example.net/inbox")
    );
    assert_eq!(&got[0].body[..], b"[muster #4] closed uwb-2: closed");
    assert_eq!(header(&got[1], "priority"), Some("4"));
    assert_eq!(header(&got[1], "tags"), Some("muster,warning"));
    assert_eq!(
        &got[1].body[..],
        "[muster #6] lease_expiring uwb-17: the lease ends in 4m\n[muster #5] closed uwb-2: closed"
            .as_bytes()
    );
}

// ---- Overflow and Unicode -----------------------------------------------------------

/// Ten lines at most, and `and N more` for the rest.
#[test]
fn a_long_batch_shows_ten_lines_and_how_many_more() {
    let items: Vec<Outgoing> = (1..=12).map(|n| closed(n, "uwb-1")).collect();
    let refs: Vec<&Outgoing> = items.iter().collect();
    let text = render(Provider::Discord, &refs);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 11);
    assert_eq!(lines[0], "[muster #1] closed uwb-1: closed");
    assert_eq!(lines[9], "[muster #10] closed uwb-1: closed");
    assert_eq!(lines[10], "and 2 more");
}

/// Whole lines that fit the cap with their footer; if none does, the first one's summary is
/// cut at a character boundary and ends with `…`. Each provider counts its own unit.
#[test]
fn text_is_cut_to_each_providers_cap_in_its_own_unit() {
    let long = |n: u64, c: &str| {
        out(
            health(n, HealthLevel::Warn, &c.repeat(1_500), noon()),
            false,
        )
    };
    // Discord counts UTF-16 units: an emoji is two.
    let items = [long(1, "😀"), long(2, "a")];
    let refs: Vec<&Outgoing> = items.iter().collect();
    let text = render(Provider::Discord, &refs);
    assert!(text.encode_utf16().count() <= 2_000, "{}", text.len());
    assert!(text.starts_with("[muster #1] health notifier_lag: warn (was ok): 😀"));
    assert!(text.ends_with("…\nand 1 more"), "{text}");
    // A lone surrogate never appears: the cut is at a character.
    assert!(text.chars().all(|c| c != char::REPLACEMENT_CHARACTER));
    // ntfy counts bytes; Slack characters, after escaping.
    let items = [long(1, "é")];
    let refs: Vec<&Outgoing> = items.iter().collect();
    assert!(render(Provider::Ntfy, &refs).len() <= 4_096);
    let items = [long(1, "&&")];
    let refs: Vec<&Outgoing> = items.iter().collect();
    let slack = render(Provider::Slack, &refs);
    assert!(slack.chars().count() <= 4_000);
    assert!(slack.ends_with("&amp;…"), "{}", &slack[slack.len() - 20..]);
    // Two lines that fit stay whole; a third that doesn't is counted in the footer.
    let items = [
        closed(1, "uwb-1"),
        closed(2, "uwb-1"),
        out(
            health(3, HealthLevel::Warn, &"x".repeat(2_500), noon()),
            false,
        ),
    ];
    let refs: Vec<&Outgoing> = items.iter().collect();
    let text = render(Provider::Discord, &refs);
    assert_eq!(
        text,
        "[muster #1] closed uwb-1: closed\n[muster #2] closed uwb-1: closed\nand 1 more"
    );
}

/// Whitespace runs become one space and other control characters go.
#[test]
fn summaries_lose_newlines_and_control_characters() {
    let n = health(1, HealthLevel::Warn, "two\nlines\t and\u{7}bell  ", noon());
    assert_eq!(
        rex_line(&n),
        "[muster #1] health notifier_lag: warn (was ok): two lines andbell"
    );
}

// ---- Filters and quiet hours --------------------------------------------------------

fn hook(extra: &str) -> crate::config::WebhookConfig {
    webhooks(&format!(
        "[push.webhook.h]\nformat = \"ntfy\"\nurl = \"https://ntfy.example.net/t\"\n{extra}"
    ))
    .remove(&name("h"))
    .unwrap()
}

#[test]
fn kinds_and_urgency_filter_one_notice_at_a_time() {
    let only_health = hook("kinds = [\"health\"]");
    let none = hook("kinds = []");
    let urgent_only = hook("min_urgency = \"urgent\"");
    let fail = out(health(1, HealthLevel::Fail, "down", noon()), true);
    let warn = out(health(2, HealthLevel::Warn, "slow", noon()), false);
    assert!(eligible(&only_health, &fail, noon()));
    assert!(!eligible(&only_health, &closed(3, "uwb-1"), noon()));
    assert!(!eligible(&none, &fail, noon()));
    assert!(eligible(&urgent_only, &fail, noon()));
    assert!(!eligible(&urgent_only, &warn, noon()));
    assert!(eligible(&urgent_only, &lease(4), noon()));
    // Urgency: health into fail, blocked on a person, lease_expiring.
    let blocked = notice(5, NoticeKind::Blocked, "uwb-1", "ev", noon());
    let on = |on: &str| {
        let after = serde_json::json!({"blocked": {"reason": "r", "on": on}});
        event(EventVerb::Blocked, Some(after))
    };
    assert!(urgent(&blocked, Some(&on("person"))));
    assert!(!urgent(&blocked, Some(&on("external"))));
    assert!(!urgent(&blocked, None));
    assert!(urgent(&fail.notice, None));
    assert!(!urgent(&warn.notice, None));
}

/// A decision and a breach's `step` are urgent, and a run's other notices aren't. Quiet hours
/// hold the urgent ones too by default: `quiet_allow_health_fail` alone passes neither.
#[test]
fn a_decision_and_a_breach_are_urgent_and_wait_out_quiet_hours() {
    let of = |kind| notice(1, kind, "uwb-1", "ev", noon());
    let breach = event(EventVerb::StepBreached, None);
    let step = of(NoticeKind::Step);
    assert!(urgent(&step, Some(&breach)));
    for verb in EventVerb::ALL {
        let source = event(verb, None);
        let is_a_breach = verb == EventVerb::StepBreached;
        assert_eq!(urgent(&step, Some(&source)), is_a_breach, "{verb:?}");
        assert!(urgent(&of(NoticeKind::Decision), Some(&source)));
        assert!(!urgent(&of(NoticeKind::Answered), Some(&source)));
        assert!(!urgent(&of(NoticeKind::SentBack), Some(&source)));
    }
    assert!(!urgent(&step, None));
    let quiet = hook(
        "min_urgency = \"urgent\"\nquiet = \"16:00-18:00\"\nquiet_timezone = \"UTC\"\n\
         quiet_allow_health_fail = true",
    );
    let after = noon() + SignedDuration::from_hours(2);
    for kind in [NoticeKind::Decision, NoticeKind::Step] {
        let item = |at| out(notice(1, kind, "uwb-1", "ev", at), true);
        assert!(eligible(&quiet, &item(after), after), "{kind}");
        assert!(!eligible(&quiet, &item(noon()), noon()), "{kind}");
        assert!(!eligible(&quiet, &item(noon()), after), "{kind}");
    }
}

/// `23:00-08:00` in Toronto: 23:00 is quiet, 08:00 isn't; both the notice's creation and
/// the dispatch are judged.
#[test]
fn quiet_hours_start_inclusive_and_end_exclusive_at_creation_and_dispatch() {
    let quiet = hook("quiet = \"23:00-08:00\"\nquiet_timezone = \"America/Toronto\"");
    // December: Toronto is UTC-5.
    let at = |local: &str| t(&format!("2026-12-10T{local}-05:00"));
    let item =
        |created: Timestamp| out(notice(1, NoticeKind::Closed, "uwb-1", "ev", created), false);
    assert!(eligible(&quiet, &item(at("22:59:59")), at("22:59:59")));
    assert!(!eligible(&quiet, &item(at("23:00:00")), at("23:00:00")));
    assert!(!eligible(&quiet, &item(at("07:59:59")), at("07:59:59")));
    assert!(eligible(&quiet, &item(at("08:00:00")), at("08:00:00")));
    // Created in quiet hours, dispatched after: still held.
    assert!(!eligible(&quiet, &item(at("07:59:00")), at("08:00:30")));
    // Created before, dispatched in quiet hours: held.
    assert!(!eligible(&quiet, &item(at("22:59:59")), at("23:00:01")));
}

/// Daylight saving: on 2026-11-01 Toronto's 01:00-02:00 happens twice, and on 2026-03-08
/// 02:00-03:00 never does. A window `01:30-02:30` holds both 01:45s of November, and in
/// March only what the wall clock shows.
#[test]
fn quiet_hours_follow_the_wall_clock_across_daylight_saving() {
    let quiet = hook("quiet = \"01:30-02:30\"\nquiet_timezone = \"America/Toronto\"");
    let item = |at: Timestamp| out(notice(1, NoticeKind::Closed, "uwb-1", "ev", at), false);
    let held = |at: &str| !eligible(&quiet, &item(t(at)), t(at));
    // Both 01:45s of the fall-back night: EDT (UTC-4) and EST (UTC-5).
    assert!(held("2026-11-01T05:45:00Z"));
    assert!(held("2026-11-01T06:45:00Z"));
    // 01:29 EST is before the window.
    assert!(!held("2026-11-01T06:29:00Z"));
    // Spring forward: 07:00Z is 03:00 EDT, after the window; 06:45Z is 01:45 EST, in it.
    assert!(held("2026-03-08T06:45:00Z"));
    assert!(!held("2026-03-08T07:00:00Z"));
}

/// The health exception lets `health` entering `fail` through quiet hours, if it passes the
/// other filters, and nothing else.
#[test]
fn the_health_exception_passes_only_health_entering_fail() {
    let allow =
        hook("quiet = \"00:00-23:59\"\nquiet_timezone = \"UTC\"\nquiet_allow_health_fail = true");
    let deny = hook("quiet = \"00:00-23:59\"\nquiet_timezone = \"UTC\"");
    let fail = out(health(1, HealthLevel::Fail, "down", noon()), true);
    let warn = out(health(2, HealthLevel::Warn, "slow", noon()), false);
    assert!(eligible(&allow, &fail, noon()));
    assert!(!eligible(&allow, &warn, noon()));
    assert!(!eligible(&allow, &lease(3), noon()));
    assert!(!eligible(&deny, &fail, noon()));
    let filtered = hook(
        "kinds = [\"closed\"]\nquiet = \"00:00-23:59\"\nquiet_timezone = \"UTC\"\n\
         quiet_allow_health_fail = true",
    );
    assert!(!eligible(&filtered, &fail, noon()));
}

/// The decision exception lets `decision` through quiet hours (at creation or dispatch), if
/// it passes the other filters, and nothing else.
#[test]
fn the_decision_exception_passes_only_decisions() {
    let allow =
        hook("quiet = \"16:00-18:00\"\nquiet_timezone = \"UTC\"\nquiet_allow_decision = true");
    let deny = hook("quiet = \"16:00-18:00\"\nquiet_timezone = \"UTC\"");
    let deny_explicit =
        hook("quiet = \"16:00-18:00\"\nquiet_timezone = \"UTC\"\nquiet_allow_decision = false");
    let both = hook(
        "quiet = \"16:00-18:00\"\nquiet_timezone = \"UTC\"\n\
         quiet_allow_health_fail = true\nquiet_allow_decision = true",
    );
    let before = noon() - SignedDuration::from_hours(2);
    let after = noon() + SignedDuration::from_hours(2);
    let decision = |at| out(notice(1, NoticeKind::Decision, "uwb-1", "ev", at), true);
    let fail = out(health(2, HealthLevel::Fail, "down", noon()), true);
    let step_breach = out(notice(3, NoticeKind::Step, "uwb-1", "ev", noon()), true);
    let answered = out(
        notice(4, NoticeKind::Answered, "uwb-1", "ev", noon()),
        false,
    );
    // Passes during quiet hours whether created in quiet hours, dispatched in them, or both.
    assert!(eligible(&allow, &decision(noon()), noon()));
    assert!(eligible(&allow, &decision(noon()), after));
    assert!(eligible(&allow, &decision(before), noon()));
    // Does not pass other kinds (even urgent ones like health fail, step breach, lease_expiring).
    assert!(!eligible(&allow, &fail, noon()));
    assert!(!eligible(&allow, &step_breach, noon()));
    assert!(!eligible(&allow, &lease(5), noon()));
    assert!(!eligible(&allow, &answered, noon()));
    // Default (omitted) and explicit false both hold decisions in quiet hours.
    assert!(eligible(&deny, &decision(before), before));
    assert!(!eligible(&deny, &decision(noon()), noon()));
    assert!(!eligible(&deny, &decision(noon()), after));
    assert!(!eligible(&deny, &decision(before), noon()));
    assert!(!eligible(&deny_explicit, &decision(noon()), noon()));
    // Both exceptions together pass health fail and decision, and nothing else.
    assert!(eligible(&both, &decision(noon()), noon()));
    assert!(eligible(&both, &fail, noon()));
    assert!(!eligible(&both, &step_breach, noon()));
    assert!(!eligible(&both, &lease(5), noon()));
    // Other filters (`kinds`, `min_urgency`) still apply before the quiet-hours exception.
    let filtered = hook(
        "kinds = [\"health\"]\nquiet = \"16:00-18:00\"\nquiet_timezone = \"UTC\"\n\
         quiet_allow_decision = true",
    );
    assert!(!eligible(&filtered, &decision(noon()), noon()));
    let urgent_only = hook(
        "min_urgency = \"urgent\"\nquiet = \"16:00-18:00\"\nquiet_timezone = \"UTC\"\n\
         quiet_allow_decision = true",
    );
    assert!(eligible(&urgent_only, &decision(noon()), noon()));
    let not_urgent = out(
        notice(6, NoticeKind::Decision, "uwb-1", "ev", noon()),
        false,
    );
    assert!(!eligible(&urgent_only, &not_urgent, noon()));
}

/// A webhook batch pushed during quiet hours drops decisions by default and sends only the
/// decision when `quiet_allow_decision = true`.
#[tokio::test]
async fn a_decision_is_pushed_during_quiet_hours_when_allowed() {
    let (stub, url) = stub().await;
    let decision = out(notice(1, NoticeKind::Decision, "uwb-1", "ev", noon()), true);
    let step_breach = out(notice(2, NoticeKind::Step, "uwb-1", "ev", noon()), true);
    let batch = [decision, step_breach];

    let blocked = pusher(
        &format!(
            "[push.webhook.h]\nformat = \"ntfy\"\nurl = \"{url}/blocked\"\n\
             quiet = \"16:00-18:00\"\nquiet_timezone = \"UTC\""
        ),
        PATIENCE,
    );
    let metrics = Metrics::new();
    assert_eq!(
        push_one(&blocked, &metrics, "h", &batch).await,
        Outcome::Filtered
    );
    assert!(stub.got().is_empty(), "expected nothing during quiet hours");

    let allowed = pusher(
        &format!(
            "[push.webhook.h]\nformat = \"ntfy\"\nurl = \"{url}/allowed\"\n\
             quiet = \"16:00-18:00\"\nquiet_timezone = \"UTC\"\nquiet_allow_decision = true"
        ),
        PATIENCE,
    );
    assert_eq!(push_one(&allowed, &metrics, "h", &batch).await, Outcome::Ok);
    let got = stub.got();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].path, "/allowed");
    let body = std::str::from_utf8(&got[0].body).unwrap();
    assert!(body.contains("decision"), "{body}");
    assert!(!body.contains("step"), "{body}");
}

/// A batch the filters empty makes no request and counts nothing.
#[tokio::test]
async fn a_fully_filtered_batch_makes_no_request() {
    let (stub, url) = stub().await;
    let p = pusher(
        &format!("[push.webhook.h]\nformat = \"slack\"\nurl = \"{url}/x\"\nkinds = []"),
        PUSH_TIMEOUT,
    );
    let metrics = Metrics::new();
    assert_eq!(
        push_one(&p, &metrics, "h", &[lease(1)]).await,
        Outcome::Filtered
    );
    assert!(stub.got().is_empty(), "expected nothing");
    for result in ["ok", "failed", "timeout", "paused"] {
        assert_eq!(metrics.count(Counter::Push("webhook:h", result)), 0);
    }
}

// ---- Transport ----------------------------------------------------------------------

#[tokio::test]
async fn a_slow_webhook_times_out_and_a_refusal_fails() {
    let (stub, url) = stub().await;
    let table = format!("[push.webhook.h]\nurl = \"{url}/x\"\nsecret = \"k\"");
    let metrics = Metrics::new();
    stub.answer(Answer {
        delay: Duration::from_secs(600),
        ..Answer::ok()
    });
    let hasty = pusher(&table, Duration::from_millis(200));
    assert_eq!(
        push_one(&hasty, &metrics, "h", &[lease(1)]).await,
        Outcome::Timeout
    );
    // With time to spare for the answers that do come.
    let p = pusher(&table, PATIENCE);
    stub.answer(Answer {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        ..Answer::ok()
    });
    assert_eq!(
        push_one(&p, &metrics, "h", &[lease(2)]).await,
        Outcome::Failed
    );
    assert_eq!(metrics.count(Counter::Push("webhook:h", "timeout")), 1);
    assert_eq!(metrics.count(Counter::Push("webhook:h", "failed")), 1);
    // A name the config doesn't define fails.
    assert_eq!(
        push_one(&p, &metrics, "gone", &[lease(3)]).await,
        Outcome::Failed
    );
}

/// A 3xx is a failed push: the redirect is never followed.
#[tokio::test]
async fn a_redirect_is_not_followed() {
    let (stub, url) = stub().await;
    let p = pusher(
        &format!("[push.webhook.h]\nformat = \"discord\"\nurl = \"{url}/first\""),
        PUSH_TIMEOUT,
    );
    stub.answer(Answer {
        status: StatusCode::TEMPORARY_REDIRECT,
        headers: vec![("location", format!("{url}/second"))],
        ..Answer::ok()
    });
    assert_eq!(
        push_one(&p, &Metrics::new(), "h", &[lease(1)]).await,
        Outcome::Failed
    );
    let paths: Vec<String> = stub.got().into_iter().map(|g| g.path).collect();
    assert_eq!(paths, ["/first"]);
}

/// An HTTPS destination whose certificate the platform's store doesn't vouch for is refused:
/// a self-signed certificate on loopback.
#[tokio::test]
async fn an_untrusted_certificate_fails_the_push() {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};

    let cert = CertificateDer::from_pem_slice(include_bytes!("self-signed-cert.pem")).unwrap();
    let key = PrivateKeyDer::from_pem_slice(include_bytes!("self-signed-key.pem")).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handshakes = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&handshakes);
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let result = acceptor.accept(tcp).await.map(|_| ());
            seen.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(result.is_ok());
        }
    });
    let p = pusher(
        &format!("[push.webhook.h]\nformat = \"slack\"\nurl = \"https://{addr}/x\""),
        PUSH_TIMEOUT,
    );
    assert_eq!(
        push_one(&p, &Metrics::new(), "h", &[lease(1)]).await,
        Outcome::Failed
    );
    // The client reached the server and refused its certificate: the server's side of the
    // handshake ends just after the client gives up.
    comes(|| {
        !handshakes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    })
    .await;
    let handshakes = handshakes.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(!handshakes.is_empty(), "expected nothing");
    assert!(handshakes.iter().all(|ok| !ok));
}

/// Recipients that share a Slack webhook send their batches separately, at once.
#[tokio::test]
async fn recipients_sharing_a_slack_name_send_in_parallel() {
    let (stub, url) = stub().await;
    // None is answered until all three have come: one sent after another would time out.
    stub.answer(Answer {
        together: Some(Arc::new(tokio::sync::Barrier::new(3))),
        ..Answer::ok()
    });
    let p = Arc::new(pusher(
        &format!("[push.webhook.team]\nformat = \"slack\"\nurl = \"{url}/s\""),
        PATIENCE,
    ));
    let metrics = Arc::new(Metrics::new());
    let mut pushes = tokio::task::JoinSet::new();
    for who in ["mac:a", "mac:b", "mac:c"] {
        let (p, metrics) = (Arc::clone(&p), Arc::clone(&metrics));
        pushes.spawn(async move {
            let target = PushTarget::Webhook(name("team"));
            p.push(
                &metrics,
                &agent(who),
                &target,
                &[lease(1)],
                noon(),
                Attempt::First,
            )
            .await
        });
    }
    while let Some(outcome) = pushes.join_next().await {
        assert_eq!(outcome.unwrap(), Outcome::Ok);
    }
    assert_eq!(stub.got().len(), 3);
    assert_eq!(metrics.count(Counter::Push("webhook:team", "ok")), 3);
}

// ---- 429 ----------------------------------------------------------------------------

/// A log that a test reads back.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(PoisonError::into_inner)).into_owned()
    }
}

/// A Slack 429 fails its push and pauses the name for `Retry-After`; each batch skipped
/// meanwhile is one `paused` outcome and one log line naming the target and the pause, never
/// the URL or the provider's answer; once the pause ends, pushes go again.
#[tokio::test]
async fn a_providers_429_pauses_its_name_and_each_skipped_batch_is_counted_once() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let (stub, url) = stub().await;
    let secret_url = format!("{url}/services/T000/B000/SECRETTOKEN");
    let p = pusher(
        &format!(
            "[push.webhook.team]\nformat = \"slack\"\nurl = \"{secret_url}\"\n\
             [push.webhook.other]\nformat = \"slack\"\nurl = \"{url}/other\""
        ),
        PUSH_TIMEOUT,
    );
    let metrics = Metrics::new();
    stub.answer(Answer {
        status: StatusCode::TOO_MANY_REQUESTS,
        headers: vec![("retry-after", "1".to_owned())],
        body: "rate_limited SECRETTOKEN".into(),
        ..Answer::ok()
    });
    assert_eq!(
        push_one(&p, &metrics, "team", &[lease(1)]).await,
        Outcome::Failed
    );
    stub.answer(Answer::ok());
    assert_eq!(
        push_one(&p, &metrics, "team", &[lease(2)]).await,
        Outcome::Paused
    );
    assert_eq!(
        push_one(&p, &metrics, "team", &[lease(3)]).await,
        Outcome::Paused
    );
    // Another name isn't paused.
    assert_eq!(
        push_one(&p, &metrics, "other", &[lease(4)]).await,
        Outcome::Ok
    );
    assert_eq!(stub.got().len(), 2, "no request while paused");
    assert_eq!(metrics.count(Counter::Push("webhook:team", "failed")), 1);
    assert_eq!(metrics.count(Counter::Push("webhook:team", "paused")), 2);
    let text = log.text();
    let paused_lines = text.lines().filter(|l| l.contains("paused after")).count();
    assert_eq!(paused_lines, 2, "{text}");
    assert!(text.contains("webhook:team"), "{text}");
    assert!(!text.contains("SECRETTOKEN"), "{text}");
    assert!(!text.contains("127.0.0.1"), "{text}");
    // After the pause, it sends again.
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert_eq!(
        push_one(&p, &metrics, "team", &[lease(5)]).await,
        Outcome::Ok
    );
}

/// A `muster` webhook's 429 is a failure like any other, and pauses nothing.
#[tokio::test]
async fn a_muster_webhooks_429_pauses_nothing() {
    let (stub, url) = stub().await;
    let p = pusher(
        &format!("[push.webhook.h]\nurl = \"{url}/x\"\nsecret = \"k\""),
        PUSH_TIMEOUT,
    );
    let metrics = Metrics::new();
    stub.answer(Answer {
        status: StatusCode::TOO_MANY_REQUESTS,
        headers: vec![("retry-after", "60".to_owned())],
        ..Answer::ok()
    });
    assert_eq!(
        push_one(&p, &metrics, "h", &[lease(1)]).await,
        Outcome::Failed
    );
    stub.answer(Answer::ok());
    assert_eq!(push_one(&p, &metrics, "h", &[lease(2)]).await, Outcome::Ok);
}

#[test]
fn the_pause_is_the_longer_valid_delay_or_a_minute() {
    assert_eq!(retry_delay(Some("30"), None), Duration::from_secs(30));
    assert_eq!(
        retry_delay(Some("2"), Some(br#"{"retry_after": 3.5}"#)),
        Duration::from_millis(3_500)
    );
    assert_eq!(
        retry_delay(Some("9"), Some(br#"{"retry_after": 0.25}"#)),
        Duration::from_secs(9)
    );
    assert_eq!(retry_delay(Some("soon"), None), DEFAULT_PAUSE);
    assert_eq!(retry_delay(Some("-1"), Some(b"not json")), DEFAULT_PAUSE);
    assert_eq!(retry_delay(None, None), DEFAULT_PAUSE);
    // Concurrent 429s extend the pause to the latest deadline, never shorten it.
    let pauses = Pauses::default();
    let now = Instant::now();
    pauses.pause(&name("x"), now + Duration::from_secs(10));
    pauses.pause(&name("x"), now + Duration::from_secs(5));
    assert!(pauses.paused(&name("x"), now + Duration::from_secs(9)));
    assert!(!pauses.paused(&name("x"), now + Duration::from_secs(10)));
}

// ---- rex ----------------------------------------------------------------------------

/// `rex-agent tell <the agent itself> "<one line per notice>"`, numbered first.
#[tokio::test]
async fn rex_tells_the_agent_itself_one_line_per_notice() {
    let dir = tempfile::tempdir().unwrap();
    let args = dir.path().join("args");
    let program = dir.path().join("rex-agent");
    muster_testkit::script::write_executable(
        &program,
        &format!(
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n--\\n' \"$a\"; done > '{}'\n",
            args.display()
        ),
    );
    let p = Pusher::new(BTreeMap::new(), program.into_os_string(), PUSH_TIMEOUT).unwrap();
    let metrics = Metrics::new();
    let items = [lease(1843), closed(1844, "uwb-3")];
    let outcome = p
        .push(
            &metrics,
            &agent("mac:w-build-3"),
            &PushTarget::Rex,
            &items,
            noon(),
            Attempt::First,
        )
        .await;
    assert_eq!(outcome, Outcome::Ok);
    assert_eq!(
        std::fs::read_to_string(&args).unwrap(),
        "tell\n--\nmac:w-build-3\n--\n\
         [muster #1843] uwb-17: the lease ends in 4m\n[muster #1844] uwb-3: closed\n--\n"
    );
    assert_eq!(metrics.count(Counter::Push("rex", "ok")), 1);
    // A rex-agent that fails, or isn't there, is a failed push.
    let failing = dir.path().join("failing");
    muster_testkit::script::write_executable(&failing, "#!/bin/sh\nexit 3\n");
    let p = Pusher::new(BTreeMap::new(), failing.into_os_string(), PUSH_TIMEOUT).unwrap();
    assert_eq!(
        p.push(
            &metrics,
            &agent("mac:x"),
            &PushTarget::Rex,
            &items,
            noon(),
            Attempt::First
        )
        .await,
        Outcome::Failed
    );
    let p = Pusher::new(
        BTreeMap::new(),
        dir.path().join("nope").into_os_string(),
        PUSH_TIMEOUT,
    )
    .unwrap();
    assert_eq!(
        p.push(
            &metrics,
            &agent("mac:x"),
            &PushTarget::Rex,
            &items,
            noon(),
            Attempt::First
        )
        .await,
        Outcome::Failed
    );
    assert_eq!(metrics.count(Counter::Push("rex", "failed")), 2);
    let _ = std::io::stdout().flush();
}

/// A `rex-agent` that never answers is a timed-out push within the push's timeout, and is
/// killed.
#[tokio::test]
async fn a_hanging_rex_agent_times_out() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("rex-agent");
    let pid = dir.path().join("pid");
    muster_testkit::script::write_executable(
        &program,
        &format!("#!/bin/sh\necho $$ > '{}'\nexec sleep 600\n", pid.display()),
    );
    let metrics = Metrics::new();
    // A loaded machine may take longer than the first timeout to start the script, which is
    // then killed before it has said its pid: it gets longer, until it has.
    let mut said = String::new();
    let mut pushes = 0;
    for timeout in [300, 3_000, 30_000].map(Duration::from_millis) {
        let program = program.clone().into_os_string();
        let p = Pusher::new(BTreeMap::new(), program, timeout).unwrap();
        let outcome = p
            .push(
                &metrics,
                &agent("mac:w1"),
                &PushTarget::Rex,
                &[lease(1843)],
                noon(),
                Attempt::First,
            )
            .await;
        assert_eq!(outcome, Outcome::Timeout);
        pushes += 1;
        assert_eq!(metrics.count(Counter::Push("rex", "timeout")), pushes);
        said = std::fs::read_to_string(&pid).unwrap_or_default();
        if said.ends_with('\n') {
            break;
        }
    }
    assert!(said.ends_with('\n'), "rex-agent never started");
    // The child was killed with the push: signal 0 finds no such process.
    let gone = comes(|| {
        !std::process::Command::new("kill")
            .args(["-0", said.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    });
    assert!(gone.await, "the hanging rex-agent was killed");
}

/// A `rex-agent` stand-in in `dir` that runs `body`.
fn stand_in(dir: &std::path::Path, file: &str, body: &str) -> Pusher {
    let program = dir.join(file);
    muster_testkit::script::write_executable(&program, &format!("#!/bin/sh\n{body}\n"));
    Pusher::new(BTreeMap::new(), program.into_os_string(), PUSH_TIMEOUT).unwrap()
}

#[tokio::test]
async fn rex_failures_follow_the_machine_across_recipients() {
    let dir = tempfile::tempdir().unwrap();
    let failed = stand_in(
        dir.path(),
        "failed",
        "echo warning >&2\necho refused >&2\nexit 1",
    );
    let ok = stand_in(dir.path(), "ok", "exit 0");
    let metrics = Metrics::new();
    let items = [lease(1843)];
    for who in ["mac:w1", "mac:w2", "debian:w1"] {
        assert_eq!(
            failed
                .push(
                    &metrics,
                    &agent(who),
                    &PushTarget::Rex,
                    &items,
                    noon(),
                    Attempt::First
                )
                .await,
            Outcome::Failed
        );
    }
    let streaks = || {
        metrics
            .rex()
            .active(std::time::Instant::now())
            .map(|(m, s)| (m.to_string(), s.attempts, s.reason.clone()))
            .collect::<Vec<_>>()
    };
    let pc = ("debian".to_owned(), 1, "refused".to_owned());
    assert_eq!(
        streaks(),
        [pc.clone(), ("mac".to_owned(), 2, "refused".to_owned())]
    );
    assert_eq!(
        ok.push(
            &metrics,
            &agent("mac:w3"),
            &PushTarget::Rex,
            &items,
            noon(),
            Attempt::First
        )
        .await,
        Outcome::Ok
    );
    assert_eq!(streaks(), [pc]);
}

/// A retry that fails again (#314) adds nothing to its machine's run of failures, which the
/// batch's first failure already counted, so a sleeping Mac's retries at 1 and 15 minutes
/// don't bridge the hour between its sparse pushes; a retry that goes ends the run.
#[tokio::test]
async fn a_repeat_that_fails_is_not_counted_again_and_one_that_goes_clears() {
    async fn push(p: &Pusher, metrics: &Metrics, attempt: Attempt) -> Outcome {
        let items = [lease(1843)];
        p.push(
            metrics,
            &agent("mac:w1"),
            &PushTarget::Rex,
            &items,
            noon(),
            attempt,
        )
        .await
    }
    let dir = tempfile::tempdir().unwrap();
    let failed = stand_in(dir.path(), "failed", "echo asleep >&2\nexit 1");
    let ok = stand_in(dir.path(), "ok", "exit 0");
    let metrics = Metrics::new();
    let attempts = || {
        metrics
            .rex()
            .active(std::time::Instant::now())
            .map(|(m, s)| (m.to_string(), s.attempts))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        push(&failed, &metrics, Attempt::First).await,
        Outcome::Failed
    );
    for _ in 0..3 {
        assert_eq!(
            push(&failed, &metrics, Attempt::Repeat).await,
            Outcome::Failed
        );
    }
    assert_eq!(attempts(), [("mac".to_owned(), 1)]);
    assert_eq!(metrics.count(Counter::Push("rex", "failed")), 4);
    assert_eq!(
        push(&failed, &metrics, Attempt::First).await,
        Outcome::Failed
    );
    assert_eq!(attempts(), [("mac".to_owned(), 2)]);
    assert_eq!(push(&ok, &metrics, Attempt::Repeat).await, Outcome::Ok);
    assert_eq!(attempts(), []);
}

/// A failed `rex` push says why: the last line `rex-agent` wrote to standard error, made one
/// line and cut short; how it exited when it wrote nothing; that it couldn't run (#354, where
/// SSH's refusal was nowhere in the log).
#[tokio::test]
async fn a_failed_rex_push_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let items = [lease(1843)];
    let ssh = stand_in(
        dir.path(),
        "ssh",
        "echo 'Warning: first' >&2\n\
         printf 'rex-agent: can\\047t reach w1 on mac: Bad owner or permissions on \
         /etc/ssh/ssh_config.d/20-systemd-ssh-proxy.conf\\n\\n  \\n' >&2\nexit 1",
    );
    assert_eq!(
        ssh.rex(&agent("mac:w1"), &items).await,
        (
            Outcome::Failed,
            Some(
                "rex-agent: can't reach w1 on mac: Bad owner or permissions on \
                 /etc/ssh/ssh_config.d/20-systemd-ssh-proxy.conf"
                    .to_owned()
            )
        )
    );
    let silent = stand_in(dir.path(), "silent", "exit 3");
    assert_eq!(
        silent.rex(&agent("mac:w1"), &items).await,
        (
            Outcome::Failed,
            Some("rex-agent exited with exit status: 3".to_owned())
        )
    );
    let long = stand_in(
        dir.path(),
        "long",
        "head -c 9000 /dev/zero | tr '\\0' x >&2\nexit 1",
    );
    let (outcome, reason) = long.rex(&agent("mac:w1"), &items).await;
    assert_eq!(outcome, Outcome::Failed);
    let reason = reason.unwrap();
    assert_eq!(reason.chars().count(), REASON_MOST);
    assert!(reason.ends_with("x…"), "{reason}");
    let missing = Pusher::new(
        BTreeMap::new(),
        dir.path().join("nope").into_os_string(),
        PUSH_TIMEOUT,
    )
    .unwrap();
    let (outcome, reason) = missing.rex(&agent("mac:w1"), &items).await;
    assert_eq!(outcome, Outcome::Failed);
    assert!(
        reason.unwrap().starts_with("can't run rex-agent: "),
        "names the spawn's error"
    );
}

/// Standard error that something `rex-agent` started keeps open holds back neither a push
/// that worked nor, past [`STDERR_GRACE`], one that failed, which takes what was read by
/// then, including what was written after the exit within the grace; and a `rex-agent` that writes more than a pipe holds before it exits isn't held up.
#[tokio::test]
async fn rex_agents_standard_error_holds_no_push_up() {
    let dir = tempfile::tempdir().unwrap();
    let items = [lease(1843)];
    // The pipe stays open until this file is gone, so a wait for its end never ends.
    let open = dir.path().join("open");
    std::fs::write(&open, "").unwrap();
    let hold = format!("while [ -e '{}' ]; do sleep 0.2; done &", open.display());
    // A grace as long as this is never waited out: the push that worked doesn't take it.
    let long = PATIENCE * 10;
    let mut ok = stand_in(dir.path(), "ok", &format!("{hold}\nexit 0"));
    ok.stderr_grace = long;
    let worked = tokio::time::timeout(PATIENCE, ok.rex(&agent("mac:w1"), &items)).await;
    assert_eq!(
        worked.expect("a push that worked waits for nothing"),
        (Outcome::Ok, None)
    );
    let mut failed = stand_in(
        dir.path(),
        "failed",
        &format!("echo 'gone away' >&2\n{hold}\nexit 1"),
    );
    assert_eq!(failed.stderr_grace, STDERR_GRACE);
    failed.stderr_grace = Duration::from_secs(3);
    let ended = tokio::time::timeout(PATIENCE, failed.rex(&agent("mac:w1"), &items)).await;
    // What was read by the end of the grace is the reason.
    assert_eq!(
        ended.expect("a failed push waits no longer than the grace"),
        (Outcome::Failed, Some("gone away".to_owned()))
    );
    std::fs::remove_file(&open).unwrap();
    // What is written just after the exit, within the grace, is read.
    let mut late = stand_in(
        dir.path(),
        "late",
        "(sleep 0.3; echo 'said late' >&2) &\nexit 1",
    );
    late.stderr_grace = long;
    assert_eq!(
        late.rex(&agent("mac:w1"), &items).await,
        (Outcome::Failed, Some("said late".to_owned()))
    );
    let mut loud = stand_in(
        dir.path(),
        "loud",
        "head -c 200000 /dev/zero | tr '\\0' y >&2\necho >&2\necho 'the end' >&2\nexit 2",
    );
    loud.stderr_grace = long;
    assert_eq!(
        loud.rex(&agent("mac:w1"), &items).await,
        (Outcome::Failed, Some("the end".to_owned()))
    );
}

/// The last line with text, cleaned; the exit when there is none.
#[test]
fn rex_failure_takes_the_last_line_with_text() {
    use std::os::unix::process::ExitStatusExt as _;
    let status = std::process::ExitStatus::from_raw(1 << 8);
    assert_eq!(
        rex_failure(status, b"one\ntwo\tthree\x07 \n \n"),
        "two three"
    );
    assert_eq!(
        rex_failure(status, b""),
        "rex-agent exited with exit status: 1"
    );
    assert_eq!(
        rex_failure(status, b"\xff\xfe bad\n"),
        "\u{fffd}\u{fffd} bad"
    );
}
