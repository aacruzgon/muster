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
        assert!(t.add_older_note(n));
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
    // Format 1, from before the cap on text, holds terms of the whole of each text.
    let index = build(&root, &fixture());
    index.commit_payload("{\"format\":1,\"position\":null}");
    drop(index);
    assert!(matches!(
        SearchIndex::open(&root).unwrap(),
        Opened::Build(BuildReason::Format { found: Some(1) })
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
    while long.add_older_note(&filler) {}
    assert!(long.notes_cut());
    assert!(!long.add_older_note("zebra"));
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

/// The cap on text is each note's, not the notes field's: a word in an older note, far past
/// `INDEXED_CHARS` characters of newer ones, is found.
#[test]
fn an_older_note_past_the_indexed_characters_of_newer_ones_is_found() {
    let dir = tempfile::tempdir().unwrap();
    let mut long = TaskText::new(id("lt01-9"), "t", "b");
    let filler = "filler ".repeat(muster_core::INDEXED_CHARS / 7);
    assert!(long.add_older_note(&filler) && long.add_older_note(&filler));
    assert!(long.add_older_note("zebra"));
    let index = build(dir.path(), &[long]);
    assert_eq!(tasks(&search(&index, None, "zebra")), ["lt01-9"]);
}

// ---------------------------------------------------------------------------------------------
// The audit of #456
// ---------------------------------------------------------------------------------------------

/// The best `k` are the first `k` of every hit, in the store's order, whatever the segments,
/// the deletes and the ties: the collector's per-segment heaps and its pruning threshold keep
/// every document that ties the worst kept. Random corpora of three words over three projects,
/// so most hits tie, written over several commits with replaces and deletes (fixed seed).
#[test]
fn the_best_k_are_the_first_k_of_every_hit_in_any_segments() {
    let mut random = fastrand::Rng::with_seed(0x456);
    let words = ["relay", "outage", "radio"];
    let projects = ["aa", "ab", "b"];
    let sentence = |random: &mut fastrand::Rng, most: usize| {
        (0..random.usize(0..most))
            .map(|_| words[random.usize(..words.len())])
            .collect::<Vec<_>>()
            .join(" ")
    };
    for round in 0..8 {
        let dir = tempfile::tempdir().unwrap();
        let mut texts = Vec::new();
        for _ in 0..random.usize(50..200) {
            let task = format!(
                "{}-{}",
                projects[random.usize(..projects.len())],
                random.u32(1..400)
            );
            let notes = [sentence(&mut random, 3)];
            texts.push(text(
                &task,
                &sentence(&mut random, 3),
                &sentence(&mut random, 4),
                &[notes[0].as_str()],
            ));
        }
        let index = build(dir.path(), &texts[..texts.len() / 2]);
        for chunk in texts[texts.len() / 2..].chunks(7) {
            index.replace(chunk).unwrap();
            if random.bool() {
                index.delete(&chunk[0].task);
            }
            index.commit(None).unwrap();
        }
        for q in ["relay", "relay outage", "radio outage relay", "outage"] {
            let every = search(&index, None, q);
            for pair in every.windows(2) {
                let (a, b) = (&pair[0], &pair[1]);
                assert!(
                    a.score > b.score
                        || (a.score.to_bits() == b.score.to_bits()
                            && (a.task.project.as_str(), a.task.number)
                                < (b.task.project.as_str(), b.task.number)),
                    "round {round}, {q:?}: {a:?} before {b:?}"
                );
            }
            for k in [1, 2, 5, 17, 60] {
                let top = search_n(&index, None, q, k);
                let want = &every[..every.len().min(k as usize)];
                assert_eq!(tasks(&top), tasks(want), "round {round}, {q:?}, k {k}");
            }
            for p in projects {
                let mut want: Vec<_> = every
                    .iter()
                    .filter(|h| h.task.project.as_str() == p)
                    .cloned()
                    .collect();
                want.truncate(5);
                assert_eq!(
                    tasks(&search_n(&index, Some(p), q, 5)),
                    tasks(&want),
                    "round {round}, {q:?}, {p}"
                );
            }
        }
    }
}

/// The environment variable that makes [`crash_child`] run, naming the index's directory.
const CRASH_DIR: &str = "MUSTER_SEARCH_CRASH_DIR";

/// The words of task `n`'s body: its own word and enough common text that a commit and a build
/// take long enough to be killed inside.
fn crash_text(n: u64) -> TaskText {
    let body = format!("w{n} {}", "relay outage radio anchor ".repeat(400));
    TaskText::new(id(&format!("cr-{n}")), format!("task {n}"), body)
}

/// Run by [`a_kill_during_a_build_or_a_commit_never_leaves_the_position_ahead`] in a process of
/// its own, which it kills: tasks `cr-1` to `cr-n` are written in order, each commit recording
/// `n`, and every 25th round builds the whole index again.
#[test]
#[ignore = "a child process of a_kill_during_a_build_or_a_commit_never_leaves_the_position_ahead"]
fn crash_child() {
    let Ok(root) = std::env::var(CRASH_DIR) else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let (mut index, mut n) = match SearchIndex::open(&root).unwrap() {
        Opened::Ready(index) => {
            let n = index.position().map_or(0, |p| p.parse::<u64>().unwrap());
            (*index, n)
        }
        Opened::Build(_) => {
            let b = Builder::start(&root).unwrap();
            (b.finish(Some("0")).unwrap(), 0)
        }
    };
    loop {
        n += 1;
        if n % 25 == 0 {
            drop(index);
            let mut b = Builder::start(&root).unwrap();
            for m in 1..=n {
                b.add(&crash_text(m)).unwrap();
            }
            index = b.finish(Some(&n.to_string())).unwrap();
        } else {
            index.replace([&crash_text(n)]).unwrap();
            index.commit(Some(&n.to_string())).unwrap();
        }
    }
}

/// A process killed at any moment, in a build, its switch or a commit, leaves an index that
/// opens, whose recorded position `n` has every task up to `cr-n` and no other: the position
/// never runs ahead of what is indexed, and a build that stops leaves the old index.
///
/// 24 kills at random moments of a child's first 0.6 s, and then as many more as it takes for
/// the kills to have met builds as well as commits, each child with longer to work than the
/// last: a loaded machine's may not have opened the index in 0.6 s.
#[test]
fn a_kill_during_a_build_or_a_commit_never_leaves_the_position_ahead() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("search");
    let mut random = fastrand::Rng::with_seed(0x4561);
    let mut positions: Vec<u64> = Vec::new();
    // A child's first build is its 25th round.
    let built = |positions: &[u64]| positions.last().is_some_and(|&last| last >= 25);
    let mut longest = 600;
    let mut kills = 0;
    while kills < 24 || (!built(&positions) && longest < 60_000) {
        kills += 1;
        if kills > 24 {
            longest += longest / 4;
        }
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "tests::crash_child",
                "--test-threads=1",
            ])
            .env(CRASH_DIR, &root)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(core::time::Duration::from_millis(random.u64(30..longest)));
        child.kill().unwrap();
        child.wait().unwrap();
        let index = match SearchIndex::open(&root).unwrap() {
            Opened::Ready(index) => index,
            Opened::Build(why) => {
                assert!(positions.is_empty(), "after {positions:?}: {why}");
                continue;
            }
        };
        let n: u64 = index.position().unwrap().parse().unwrap();
        assert_eq!(index.tasks(), n, "position {n}");
        if n > 0 {
            assert_eq!(
                tasks(&search(&index, None, &format!("w{n}"))),
                [format!("cr-{n}")]
            );
            let m = random.u64(1..=n);
            assert_eq!(
                tasks(&search(&index, None, &format!("w{m}"))),
                [format!("cr-{m}")]
            );
        }
        assert_eq!(tasks(&search(&index, None, &format!("w{}", n + 1))), NONE);
        assert!(
            positions.last().is_none_or(|&last| n >= last),
            "{positions:?} then {n}"
        );
        positions.push(n);
    }
    // The kills landed in builds as well as in commits: some position passed a build's round.
    assert!(built(&positions), "after {kills} kills: {positions:?}");
}

/// Until tantivy merges segments, a replaced document still counts in BM25's statistics (the
/// number of documents, how many hold a term, their average length), where SurrealDB's own
/// indexes drop it at once: so writes to one task move the scores of others, a fourth way the
/// scores differ from the store's (docs/search-index.md, "A search"; the audit of #456).
#[test]
fn a_replaced_document_counts_in_the_scores_until_a_merge() {
    let dir = tempfile::tempdir().unwrap();
    let index = build(
        dir.path(),
        &[
            text("lt01-1", "relay", "", &[]),
            text("lt01-2", "relay outage", "", &[]),
            text("lt01-3", "watchdog", "", &[]),
        ],
    );
    let score = |index: &SearchIndex| search(index, None, "relay")[0].score;
    let before = score(&index);
    for _ in 0..3 {
        index
            .replace([&text("lt01-2", "relay outage", "", &[])])
            .unwrap();
        index.commit(None).unwrap();
    }
    assert_eq!(index.tasks(), 3);
    assert_ne!(score(&index).to_bits(), before.to_bits());
}
