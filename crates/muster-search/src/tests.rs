//! The index's behaviour: what a search matches and where, its order, a project, writes,
//! commits, reopening, and builds that replace one generation with the next.

use core::num::NonZeroU32;
use std::collections::BTreeSet;
use std::path::Path;

use SearchField::{Body, Notes, Title};
use muster_core::{ProjectKey, SearchField, SearchText, TaskId};

use crate::{BuildReason, Builder, FORMAT, IndexHit, Opened, SearchIndex, TaskText};

const NONE: [&str; 0] = [];

fn id(s: &str) -> TaskId {
    s.parse().unwrap()
}

fn text(task: &str, title: &str, body: &str, notes: &[&str]) -> TaskText {
    let mut t = TaskText::new(id(task), title, body);
    for n in notes {
        assert!(t.add_note(n));
    }
    t
}

fn build(root: &Path, texts: &[TaskText]) -> SearchIndex {
    let mut b = Builder::start(root).unwrap();
    for t in texts {
        b.add(t).unwrap();
    }
    b.finish(Some("built")).unwrap()
}

fn search(index: &SearchIndex, project: Option<&str>, q: &str) -> Vec<IndexHit> {
    search_n(index, project, q, u32::MAX)
}

fn search_n(index: &SearchIndex, project: Option<&str>, q: &str, n: u32) -> Vec<IndexHit> {
    let project: Option<ProjectKey> = project.map(|p| p.parse().unwrap());
    index
        .search(
            project.as_ref(),
            &SearchText::new(q).unwrap(),
            NonZeroU32::new(n).unwrap(),
        )
        .unwrap()
}

fn tasks(hits: &[IndexHit]) -> Vec<String> {
    hits.iter().map(|h| h.task.to_string()).collect()
}

fn found(hits: &[IndexHit]) -> BTreeSet<(String, Vec<SearchField>)> {
    hits.iter()
        .map(|h| (h.task.to_string(), h.matched.iter().copied().collect()))
        .collect()
}

fn fixture() -> Vec<TaskText> {
    vec![
        text("lt01-1", "Relay restart", "After the outage.", &[]),
        text("lt01-2", "Relay", "nothing else", &["the outage came back"]),
        text("lt01-3", "Watchdog", "relay only", &[]),
        text("lt02-1", "Outage", "", &["relay p0-2 IPv6"]),
        text("lt02-2", "p0", "the -2 in", &["unrelated"]),
        text("lt02-3", "Fails", "The relay fails in the reaper", &[]),
    ]
}

#[test]
fn a_task_is_a_hit_when_every_word_is_somewhere_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let index = build(dir.path(), &fixture());
    assert_eq!(
        found(&search(&index, None, "relay outage")),
        BTreeSet::from([
            ("lt01-1".into(), vec![Title, Body]),
            ("lt01-2".into(), vec![Title, Notes]),
            ("lt02-1".into(), vec![Title, Notes]),
        ])
    );
    // Stopwords and punctuation are dropped; stems match.
    assert_eq!(
        tasks(&search(&index, None, "the relays failed ?!")),
        ["lt02-3"]
    );
    // A word the analyzer splits matches only as a whole in one field: lt02-2 has `p` and `0`
    // in its title and `2` in its body.
    assert_eq!(tasks(&search(&index, None, "p0-2")), ["lt02-1"]);
    assert_eq!(
        found(&search(&index, None, "p0")),
        BTreeSet::from([
            ("lt02-1".into(), vec![Notes]),
            ("lt02-2".into(), vec![Title])
        ])
    );
    assert_eq!(tasks(&search(&index, None, "ipv6")), ["lt02-1"]);
    assert_eq!(tasks(&search(&index, None, "zebra")), NONE);
    assert_eq!(tasks(&search(&index, None, "relay zebra")), NONE);
}

#[test]
fn a_project_limits_the_hits_and_adds_nothing_to_the_score() {
    let dir = tempfile::tempdir().unwrap();
    let index = build(dir.path(), &fixture());
    let all = search(&index, None, "relay");
    let one = search(&index, Some("lt02"), "relay");
    assert_eq!(
        found(&one),
        BTreeSet::from([
            ("lt02-1".into(), vec![Notes]),
            ("lt02-3".into(), vec![Body])
        ])
    );
    for hit in &one {
        let same = all.iter().find(|h| h.task == hit.task).unwrap();
        assert!((same.score - hit.score).abs() < 1e-6, "{hit:?} {same:?}");
    }
    assert_eq!(tasks(&search(&index, Some("zz99"), "relay")), NONE);
}

#[test]
fn hits_rank_by_score_then_by_task_id() {
    let dir = tempfile::tempdir().unwrap();
    // Forty tasks with the same text tie in score; they are written in an order that is not
    // their ids', over several projects, in several builds' segments.
    let mut texts = Vec::new();
    for n in (1..=20).rev() {
        texts.push(text(&format!("zz-{n}"), "relay outage", "", &[]));
        texts.push(text(&format!("aa-{n}"), "relay outage", "", &[]));
    }
    // One with more of the words scores higher.
    texts.push(text(
        "mm-5",
        "relay outage",
        "relay outage relay outage",
        &[],
    ));
    let index = build(dir.path(), &texts);
    let hits = search_n(&index, None, "outage relay", 5);
    assert_eq!(tasks(&hits), ["mm-5", "aa-1", "aa-2", "aa-3", "aa-4"]);
    assert!(hits[0].score > hits[1].score);
    assert!(
        hits.windows(2)
            .skip(1)
            .all(|w| w[0].score.to_bits() == w[1].score.to_bits())
    );
    // The same across segments: a commit per write makes a segment each.
    for n in [7, 3, 30] {
        index
            .replace([&text(&format!("aa-{n}"), "relay outage", "", &[])])
            .unwrap();
        index.commit(None).unwrap();
    }
    assert!(index.segments() > 1);
    assert_eq!(
        tasks(&search_n(&index, None, "relay outage", 4)),
        ["mm-5", "aa-1", "aa-2", "aa-3"]
    );
    let every = search(&index, None, "relay outage");
    assert_eq!(every.len(), 42);
    let mut sorted = tasks(&every[1..]);
    sorted.sort_by_key(|t| id(t));
    assert_eq!(tasks(&every[1..]), sorted);
}

#[test]
fn a_write_is_seen_once_committed_and_replaces_the_task_s_document() {
    let dir = tempfile::tempdir().unwrap();
    let index = build(dir.path(), &fixture());
    index
        .replace([&text("lt01-3", "Watchdog", "relay outage now", &[])])
        .unwrap();
    assert!(!tasks(&search(&index, None, "relay outage")).contains(&"lt01-3".to_owned()));
    index.commit(Some("after")).unwrap();
    assert!(tasks(&search(&index, None, "relay outage")).contains(&"lt01-3".to_owned()));
    assert_eq!(tasks(&search(&index, None, "watchdog")), ["lt01-3"]);
    assert_eq!(index.position().as_deref(), Some("after"));
    // Replaced, not added: one document for the task.
    assert_eq!(index.tasks(), 6);
    // A new task, and a note added to an old one.
    index
        .replace([
            &text("lt03-1", "New", "radio", &[]),
            &text(
                "lt01-1",
                "Relay restart",
                "After the outage.",
                &["radio check"],
            ),
        ])
        .unwrap();
    index.delete(&id("lt02-3"));
    index.commit(None).unwrap();
    assert_eq!(
        found(&search(&index, None, "radio")),
        BTreeSet::from([
            ("lt01-1".into(), vec![Notes]),
            ("lt03-1".into(), vec![Body])
        ])
    );
    assert_eq!(tasks(&search(&index, None, "reaper")), NONE);
    assert_eq!(index.tasks(), 6);
}

#[test]
fn an_index_reopens_with_its_writes_and_position() {
    let dir = tempfile::tempdir().unwrap();
    {
        let index = build(dir.path(), &fixture());
        index.replace([&text("lt09-1", "zebra", "", &[])]).unwrap();
        index.commit(Some("{\"stamp\":42}")).unwrap();
    }
    let Opened::Ready(index) = SearchIndex::open(dir.path()).unwrap() else {
        panic!("not ready");
    };
    assert_eq!(index.position().as_deref(), Some("{\"stamp\":42}"));
    assert_eq!(tasks(&search(&index, None, "zebra")), ["lt09-1"]);
    assert_eq!(index.tasks(), 7);
}

#[test]
fn an_uncommitted_write_is_lost_at_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let index = build(dir.path(), &fixture());
        index.replace([&text("lt09-1", "zebra", "", &[])]).unwrap();
    }
    let Opened::Ready(index) = SearchIndex::open(dir.path()).unwrap() else {
        panic!("not ready");
    };
    assert_eq!(tasks(&search(&index, None, "zebra")), NONE);
    assert_eq!(index.position().as_deref(), Some("built"));
}

#[test]
fn no_index_an_unreadable_one_or_another_format_needs_a_build() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("search");
    assert!(matches!(
        SearchIndex::open(&root).unwrap(),
        Opened::Build(BuildReason::Missing)
    ));
    let index = build(&root, &fixture());
    // Another format: a commit whose payload says so.
    index.commit_payload(&format!("{{\"format\":{},\"position\":null}}", FORMAT + 1));
    drop(index);
    assert_eq!(
        match SearchIndex::open(&root).unwrap() {
            Opened::Build(r) => r,
            Opened::Ready(_) => panic!("ready"),
        },
        BuildReason::Format {
            found: Some(FORMAT + 1)
        }
    );
    // Damaged: the meta file is no JSON.
    let gen_dir = std::fs::read_to_string(root.join("CURRENT")).unwrap();
    std::fs::write(root.join(gen_dir.trim()).join("meta.json"), "not json").unwrap();
    assert!(matches!(
        SearchIndex::open(&root).unwrap(),
        Opened::Build(BuildReason::Unreadable(_))
    ));
    // CURRENT naming nothing.
    std::fs::write(root.join("CURRENT"), "g99\n").unwrap();
    assert!(matches!(
        SearchIndex::open(&root).unwrap(),
        Opened::Build(BuildReason::Missing)
    ));
}

#[test]
fn a_build_replaces_the_current_generation_only_when_it_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let old = build(root, &fixture());
    let old_dir = old.index_dir().unwrap();
    // A build that stops part way leaves the current index as it was.
    {
        let mut b = Builder::start(root).unwrap();
        b.add(&text("lt05-1", "zebra", "", &[])).unwrap();
    }
    assert_eq!(
        std::fs::read_dir(root).unwrap().count(),
        3,
        "CURRENT, g1 and g2"
    );
    drop(old);
    let Opened::Ready(reopened) = SearchIndex::open(root).unwrap() else {
        panic!("not ready");
    };
    assert_eq!(tasks(&search(&reopened, None, "zebra")), NONE);
    drop(reopened);
    // The next build removes what the stopped one left, and replaces the old generation.
    let new = build(root, &[text("lt05-1", "zebra", "", &[])]);
    assert_ne!(new.index_dir().unwrap(), old_dir);
    assert!(!old_dir.exists());
    let left: Vec<_> = std::fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(left.len(), 2, "{left:?}");
    assert_eq!(tasks(&search(&new, None, "zebra")), ["lt05-1"]);
    assert_eq!(tasks(&search(&new, None, "relay")), NONE);
    assert!(new.disk_bytes().unwrap() > 0);
    // A restore removes it all.
    drop(new);
    SearchIndex::remove(root).unwrap();
    assert!(!root.exists());
    SearchIndex::remove(root).unwrap();
}

#[test]
fn a_second_writer_of_the_same_index_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let _index = build(dir.path(), &fixture());
    assert!(SearchIndex::open(dir.path()).is_err());
}

#[test]
fn notes_are_one_field_and_the_cap_bounds_them() {
    let dir = tempfile::tempdir().unwrap();
    let mut long = TaskText::new(id("lt01-9"), "t", "b");
    let filler = "filler ".repeat(crate::NOTES_BYTES / 7);
    assert!(long.add_note(&filler) || long.notes_cut());
    assert!(!long.add_note("zebra"));
    let index = build(
        dir.path(),
        &[long, text("lt01-8", "t", "b", &["relay", "outage"])],
    );
    assert_eq!(tasks(&search(&index, None, "zebra")), NONE);
    assert_eq!(tasks(&search(&index, None, "filler")), ["lt01-9"]);
    // Two words in two notes of one task match, both in notes.
    assert_eq!(
        found(&search(&index, None, "relay outage")),
        BTreeSet::from([("lt01-8".into(), vec![Notes])])
    );
}
