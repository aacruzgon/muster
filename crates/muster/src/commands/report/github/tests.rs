//! Reading what `gh` prints. What it is run with is in the contract tests, against a stand-in.

use super::*;
use crate::commands::report::tests::fixture;

#[test]
fn a_repository_is_an_owner_and_a_name_and_nothing_that_leaves_a_path() {
    let good: Repository = "someone/my.project_2".parse().unwrap();
    assert_eq!(good.to_string(), "someone/my.project_2");
    assert_eq!(
        good.pull(17),
        "https://github.com/someone/my.project_2/pull/17"
    );
    for bad in [
        "", "someone", "/x", "x/", "a/b/c", "a/..", "a/.", "a b/c", "a/b?c", "-a/b", "a/b#c",
        "é/b", "a/%2e",
    ] {
        assert!(bad.parse::<Repository>().is_err(), "{bad:?}");
    }
}

#[test]
fn an_answer_is_a_status_its_headers_and_a_body() {
    let printed = b"HTTP/2.0 403 Forbidden\nRetry-After: 60\r\nX-Ratelimit-Remaining: 0\r\n\
                    X-Ratelimit-Reset: 1798605227\r\n\r\n{\"a\":\n\n1}";
    let answer = parse(printed).unwrap();
    assert_eq!(answer.status, 403);
    assert_eq!(answer.retry_after, Some(Duration::from_mins(1)));
    assert_eq!(
        answer.spent_until,
        Some(Timestamp::from_second(1_798_605_227).unwrap())
    );
    assert_eq!(answer.body, b"{\"a\":\n\n1}");
    // With some of the limit left, its renewal is nothing to wait for.
    let printed = b"HTTP/2.0 200 OK\nX-Ratelimit-Remaining: 7\r\nX-Ratelimit-Reset: 9\r\n\r\n";
    assert_eq!(parse(printed).unwrap().spent_until, None);
    for none in [&b""[..], b"error connecting\n", b"HTTP/2.0 200 OK\n"] {
        assert!(parse(none).is_none());
    }
}

/// GitHub answers 403 both for a limit and for a missing permission: only the headers tell.
#[test]
fn a_limit_is_told_from_a_refusal_by_its_headers() {
    let answer = |status, retry_after, spent_until| {
        let answer = Answer {
            status,
            retry_after,
            spent_until,
            body: Vec::new(),
        };
        body_of("the thing", answer)
    };
    let wait = Some(Duration::from_secs(7));
    let renewed = Timestamp::from_second(1_798_605_227).unwrap();
    for status in [403, 429] {
        let e = answer(status, wait, None).unwrap_err();
        assert!(
            matches!(e, GithubError::Limited(Until::After(w)) if Some(w) == wait),
            "{status}: {e:?}"
        );
        let e = answer(status, None, Some(renewed)).unwrap_err();
        assert!(
            matches!(e, GithubError::Limited(Until::At(at)) if at == renewed),
            "{status}: {e:?}"
        );
    }
    let e = answer(403, None, None).unwrap_err();
    assert!(
        matches!(e, GithubError::Refused { status: 403, .. }),
        "{e:?}"
    );
    let e = answer(429, None, None).unwrap_err();
    assert!(
        matches!(e, GithubError::Limited(Until::After(SLOW_DOWN))),
        "{e:?}"
    );
    // The last request that the limit allowed is answered as any other.
    assert!(answer(200, None, Some(renewed)).is_ok());
}

#[test]
fn a_token_file_is_its_users_or_roots() {
    assert!(may_own(501, 501));
    assert!(may_own(0, 501));
    assert!(may_own(501, 0));
    assert!(!may_own(502, 501));
}

#[test]
fn the_recorded_pull_requests_are_read() {
    let pulls = read_pulls(fixture("pulls.json").as_bytes()).unwrap();
    assert_eq!(pulls.len(), 2);
    let open = &pulls[&1177];
    assert!(open.open && !open.draft && !open.fork, "{open:?}");
    assert_eq!(open.mergeable, Mergeable::Unknown);
    assert_eq!(open.head, "b1af6d5c6186c30382d2bd3f445ec58eb183f7bc");
    assert!(!pulls[&1176].open);
}

/// GitHub answers for the others when one doesn't exist, and nothing is known after any other
/// error, even beside data.
#[test]
fn a_missing_pull_request_is_left_out_and_another_error_fails_the_read() {
    let missing = r#"{"data":{"repository":{"id":"R","p9":null}},"errors":[{"type":"NOT_FOUND"}]}"#;
    assert_eq!(read_pulls(missing.as_bytes()).unwrap(), BTreeMap::new());
    let broken = r#"{"data":{"repository":{"id":"R"}},"errors":[{"message":"something"}]}"#;
    let e = read_pulls(broken.as_bytes()).unwrap_err();
    assert!(matches!(e, GithubError::Query), "{e:?}");
    let spent = r#"{"data":{"repository":null,"rateLimit":{"resetAt":"2026-12-30T00:21:37Z"}},
                    "errors":[{"type":"RATE_LIMITED"}]}"#;
    let e = read_pulls(spent.as_bytes()).unwrap_err();
    let at = "2026-12-30T00:21:37Z".parse().unwrap();
    assert!(
        matches!(e, GithubError::Limited(Until::At(got)) if got == at),
        "{e:?}"
    );
    let gone = r#"{"data":{"repository":null}}"#;
    assert!(read_pulls(gone.as_bytes()).is_err());
}

#[test]
fn a_run_or_a_job_has_a_conclusion_only_once_it_has_completed() {
    assert_eq!(ended("queued", None), None);
    assert_eq!(ended("in_progress", Some("failure")), None);
    assert_eq!(
        ended("completed", Some("failure")),
        Some(Conclusion::Failure)
    );
    assert_eq!(
        ended("completed", Some("a new one")),
        Some(Conclusion::Other)
    );
    assert_eq!(ended("completed", None), None);
}

#[test]
fn only_the_reporters_own_subscription_is_its_own() {
    let resource = "https://github.com/someone/project/pull/17";
    let subscription = |id: &str, resource: &str, types: &[&str]| Subscription {
        id: id.to_owned(),
        resource_url: resource.to_owned(),
        event_types: types.iter().map(|t| (*t).to_owned()).collect(),
    };
    let mut reversed = EVENTS;
    reversed.reverse();
    assert!(subscription("sub_1", resource, &reversed).is(resource));
    // Another agent's, for a kind of its own.
    assert!(!subscription("sub_1", resource, &EVENTS[..1]).is(resource));
    // With the comments on, and by a reporter that had them off.
    assert!(subscription("sub_1", resource, &EVENTS_WITH_REVIEWS).is(resource));
    let other = "https://github.com/someone/project/pull/170";
    assert!(!subscription("sub_1", other, &EVENTS).is(resource));
    assert!(!subscription("../user", resource, &EVENTS).is(resource));
}

#[test]
fn what_gh_says_is_one_short_line_without_the_token() {
    let said = b"first\nbad token s3cret\x1b[31m here\n\n";
    assert_eq!(last_line(said, Some("s3cret")), "bad token ***[31m here");
    assert_eq!(last_line(&[b'x'; 900], None).len(), SAID);
    assert_eq!(last_line(b"", None), "");
}

// ---- comments ----------------------------------------------------------------------------------

/// Each query's braces match, and it asks only for what is read.
#[test]
fn the_queries_are_whole() {
    let lists = format!("{} {}", comments(""), reviews(""));
    for query in [query(&[1, 2], ""), query(&[1, 2], &lists), text_query(10)] {
        let (_, body) = query.split_once('{').unwrap();
        let mut depth = 1_i32;
        for (at, c) in body.char_indices() {
            depth += match c {
                '{' => 1,
                '}' => -1,
                _ => 0,
            };
            assert_eq!(depth == 0, at + 1 == body.len(), "{query}");
        }
    }
    // The regular read asks for nobody's words: anybody may write a hundred long comments.
    assert!(!lists.contains("body"), "{lists}");
}

/// A pull request's comments and reviews as GitHub gives them, by hand.
#[test]
fn comments_and_reviews_are_read_with_who_wrote_and_who_changed_them() {
    let answer = fixture("handmade-comments.json");
    let all = read_talks(answer.as_bytes()).unwrap();
    let on = &all[&17];
    assert!(on.pull.open);
    let [edited, hidden] = &on.comments.items[..] else {
        panic!("{on:?}");
    };
    assert_eq!(edited.place, Place::Comment(5_000_000_001));
    assert_eq!(edited.at(), "2026-12-29T22:10:00Z".parse().unwrap());
    let login = |account: &Option<Account>| {
        let account = account.as_ref().unwrap();
        (account.kind, account.login.clone())
    };
    assert_eq!(login(&edited.own.author), (Kind::User, "owner".to_owned()));
    assert_eq!(
        login(&edited.own.editor),
        (Kind::Bot, "muster-agent".to_owned())
    );
    assert!(hidden.left_out && hidden.own.author.is_none());
    assert_eq!(on.comments.next.as_deref(), Some("Y3Vyc29y"));
    let [review, unsent] = &on.reviews.items[..] else {
        panic!("{on:?}");
    };
    assert_eq!(review.place, Place::Review(789));
    // The comment on the code was edited after the review was submitted. The hidden one counts
    // for nothing.
    assert_eq!(review.at(), "2026-12-30T08:00:00Z".parse().unwrap());
    assert_eq!(review.on_code.len(), 1);
    assert!(!review.left_out && unsent.left_out);
    assert_eq!(on.reviews.next, None);
}

#[test]
fn a_text_is_read_by_what_it_is_and_one_that_is_gone_is_none() {
    let text = |answer: &str, place| read_text(answer.as_bytes(), place);
    let gone = r#"{"data":{"node":null},"errors":[{"type":"NOT_FOUND"}]}"#;
    assert!(text(gone, Place::Comment(1)).unwrap().is_none());
    let review = fixture("handmade-review.json");
    let review = text(&review, Place::Review(789)).unwrap().unwrap();
    assert_eq!(review.body, "Two things.");
    let verdict = review.review.unwrap();
    assert_eq!(verdict.state, "CHANGES_REQUESTED");
    assert_eq!(verdict.commit, Some("1".repeat(40)));
    // The line has gone since, so the original one is given.
    let on = &verdict.on_code[0];
    assert_eq!(
        (on.id, on.path.as_str(), on.line),
        (790, "src/a.rs", Some(12))
    );
    assert_eq!(verdict.more, 3);
    let e = text(r#"{"data":{"node":{}}}"#, Place::Comment(1)).unwrap_err();
    assert!(matches!(e, GithubError::Unreadable { .. }), "{e:?}");
}
