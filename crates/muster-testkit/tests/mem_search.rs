//! `MemStore::search` against its rule, over random tasks and queries with a fixed seed:
//! a hit has every query word somewhere in its title, body or notes, and a task that has
//! every word somewhere is a hit (docs/data-model.md#search).

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::num::NonZeroU32;

use jiff::Timestamp;
use muster_core::{NoteKind, Priority, ProjectKey, SearchField, SearchText, TaskKind, Title};
use muster_store::{NewNote, NewTask, RequestHash, Store, StoredResponse, WriteContext, Written};
use muster_testkit::mem::{MemClock, MemStore};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;

/// Words that no stemming or splitting touches, and filler that is never a query word.
const VOCAB: [&str; 6] = ["relay", "outage", "queue", "disk", "alpha", "restart"];
const FILLER: [&str; 3] = ["after", "the", "and"];

fn pj() -> ProjectKey {
    "pj".parse().unwrap()
}

fn rsp<T: Debug>(t: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "text/plain".into(),
        body: format!("{t:?}").into_bytes(),
    }
}

/// A field's text: a bit set over [`VOCAB`] (bit i = word i), each word after a filler.
fn text_of(bits: u8) -> String {
    VOCAB
        .iter()
        .enumerate()
        .filter(|(i, _)| bits >> i & 1 == 1)
        .map(|(i, w)| format!("{} {w}", FILLER[i % FILLER.len()]))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A random task: the words in its title (never empty text, so it has a filler), its
/// body, and up to three notes, each a set of [`VOCAB`] words.
#[derive(Debug, Clone)]
struct Doc {
    title: u8,
    body: u8,
    notes: Vec<u8>,
}

impl Doc {
    fn words(&self) -> BTreeSet<usize> {
        let mut all = BTreeSet::new();
        for bits in [self.title, self.body].iter().chain(&self.notes) {
            all.extend((0..VOCAB.len()).filter(|i| bits >> i & 1 == 1));
        }
        all
    }
}

fn doc() -> impl Strategy<Value = Doc> {
    (0..64_u8, 0..64_u8, prop::collection::vec(0..64_u8, 0..4))
        .prop_map(|(title, body, notes)| Doc { title, body, notes })
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(0x6d75_7374_6572_6b34),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// A hit has every query word somewhere, in the fields it reports; a task that has
    /// every word somewhere is a hit; and each hit is one task, once.
    #[test]
    fn a_hit_has_every_word_somewhere_and_every_such_task_is_a_hit(
        docs in prop::collection::vec(doc(), 1..12),
        query in prop::collection::vec(0..VOCAB.len(), 1..4),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let (hits, ids) = rt.block_on(async {
            let clock = MemClock::new("2026-11-24T00:00:00Z".parse::<Timestamp>().unwrap());
            let store = MemStore::with_seed(clock, 7);
            let mut n = 0_u32;
            let mut ctx = || {
                n += 1;
                let mut hash = [0_u8; 32];
                hash[..4].copy_from_slice(&n.to_be_bytes());
                WriteContext {
                    agent: "mac:a".parse().unwrap(),
                    idempotency: format!("k-{n}").parse().unwrap(),
                    request_hash: RequestHash(hash),
                    now: "2026-11-24T00:00:00Z".parse().unwrap(),
                }
            };
            let _ = store
                .create_project(&ctx(), pj(), "Project".parse().unwrap(), &rsp)
                .await
                .unwrap();
            let mut ids = Vec::new();
            for d in &docs {
                let task = NewTask {
                    project: pj(),
                    title: Title::new(format!("zzz {}", text_of(d.title))).unwrap(),
                    body: text_of(d.body),
                    kind: TaskKind::Task,
                    priority: Priority::DEFAULT,
                    labels: BTreeSet::new(),
                    acceptance: Vec::new(),
                    files: Vec::new(),
                    blocks: Vec::new(),
                    parent: None,
                };
                let Written::Fresh(t) = store.create_task(&ctx(), task, &rsp).await.unwrap() else {
                    panic!("replayed");
                };
                for bits in &d.notes {
                    let note = NewNote { kind: NoteKind::Finding, body: format!("zzz {}", text_of(*bits)) };
                    let _ = store.add_note(&ctx(), &t.id, note.kind, note.body, None, &rsp).await.unwrap();
                }
                ids.push(t.id);
            }
            let words: Vec<&str> = query.iter().map(|i| VOCAB[*i]).collect();
            let text = SearchText::new(words.join(" ")).unwrap();
            let limit = NonZeroU32::new(1000).unwrap();
            (store.search(None, &text, limit).await.unwrap(), ids)
        });
        let wanted: BTreeSet<usize> = query.iter().copied().collect();
        // Every task that has every word somewhere is a hit, and no other is.
        let expected: Vec<_> = docs
            .iter()
            .zip(&ids)
            .filter(|(d, _)| wanted.is_subset(&d.words()))
            .map(|(_, id)| id.clone())
            .collect();
        let mut got: Vec<_> = hits.iter().map(|h| h.task.clone()).collect();
        let once: BTreeSet<_> = got.iter().cloned().collect();
        prop_assert_eq!(once.len(), got.len(), "one hit per task");
        got.sort();
        prop_assert_eq!(&got, &expected);
        // A hit says where it matched, never nowhere, and each field it names has one
        // of the words.
        for h in &hits {
            let d = &docs[ids.iter().position(|i| *i == h.task).unwrap()];
            prop_assert!(!h.matched.is_empty());
            let has = |bits: &[u8]| bits.iter().any(|b| wanted.iter().any(|w| b >> w & 1 == 1));
            prop_assert_eq!(h.matched.contains(&SearchField::Title), has(&[d.title]));
            prop_assert_eq!(h.matched.contains(&SearchField::Body), has(&[d.body]));
            prop_assert_eq!(h.matched.contains(&SearchField::Notes), has(&d.notes));
        }
    }
}
