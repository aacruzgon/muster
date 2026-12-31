//! The index on disk: its schema, its directory, building it, writing to it and searching it.
//!
//! The index lives in a directory of its own (`musterd`'s `search_index`), which holds one
//! generation of the index at a time, in a subdirectory named by the file `CURRENT`. A build
//! writes a new generation beside the current one and then points `CURRENT` at it, so the
//! index a search reads is always a whole one, and a build that stops part way leaves the old
//! one in place; the next build removes what it left.

use core::num::NonZeroU32;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use muster_core::{ProjectKey, SearchField, SearchText, TaskId, TaskNumber, WeighedTitle};
use serde::{Deserialize, Serialize};
use tantivy::query::{
    Bm25StatisticsProvider as _, BooleanQuery, ConstScoreQuery, EnableScoring, Occur, Query,
    TermQuery,
};
use tantivy::schema::{
    FAST, Field, IndexRecordOption, STRING, Schema, TextFieldIndexing, TextOptions,
};
use tantivy::{
    DocAddress, DocSet as _, Index, IndexReader, IndexWriter, ReloadPolicy, TERMINATED,
    TantivyDocument, Term,
};

use crate::analyzer::{TOKENIZER, Words, query_words, terms};
use crate::collect::{NUMBER, PROJECT, Ranked, RankedDoc};
use crate::directory::IndexDirectory;
use muster_core::TaskText;

/// The version of the index's schema and analyzer. An index of another format is built again:
/// a change to either, such as a new stopword, changes the terms the index must hold.
pub const FORMAT: u32 = 2;

/// The memory tantivy's writer may fill before it writes a segment, in bytes, while
/// `musterd` keeps the index current: tantivy's least, 15 MB, and a little more.
pub const WRITER_HEAP: usize = 20_000_000;

/// The same while the index is built from nothing ([`Builder`]), when fewer, larger segments
/// leave less to merge. At N4 a build with 32 MB peaked at 66 MiB and one with 64 MB at 103 MiB,
/// in the same time and to the same index (docs/search-index.md, "Measured").
pub const BUILD_HEAP: usize = 32_000_000;

/// The file that names the current generation.
const CURRENT: &str = "CURRENT";

/// What the index records with each commit (tantivy's commit payload).
#[derive(Debug, Serialize, Deserialize)]
struct Payload {
    format: u32,
    /// Where in the change feed the index is: the caller's own text, opaque here.
    position: Option<String>,
}

/// Something went wrong reading or writing the index.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum IndexError {
    /// tantivy failed.
    #[error("search index: {0}")]
    Tantivy(#[from] tantivy::TantivyError),
    /// A file of the index couldn't be read or written.
    #[error("search index files: {0}")]
    Io(#[from] std::io::Error),
    /// A document's task key or number isn't a task id: only a bug writes one.
    #[error("search index: a document names no task ({0})")]
    BadDocument(String),
}

/// Why an index has to be built before it can serve a search.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BuildReason {
    /// There is no index.
    Missing,
    /// The index is of another [`FORMAT`].
    Format {
        /// The format it has, if it says.
        found: Option<u32>,
    },
    /// The index can't be read: its files are damaged or not tantivy's.
    Unreadable(String),
}

impl core::fmt::Display for BuildReason {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Missing => f.write_str("there is no search index"),
            Self::Format { found: Some(n) } => {
                write!(f, "the search index has format {n}, not {FORMAT}")
            }
            Self::Format { found: None } => {
                write!(f, "the search index has no format, not {FORMAT}")
            }
            Self::Unreadable(why) => write!(f, "the search index can't be read: {why}"),
        }
    }
}

/// The index, opened, or why it has to be built.
#[derive(Debug)]
pub enum Opened {
    /// The index, ready to search and write.
    Ready(Box<SearchIndex>),
    /// It has to be built first ([`Builder`]).
    Build(BuildReason),
}

/// One hit: a task every word of the search matched, its score and where it matched.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexHit {
    /// The task.
    pub task: TaskId,
    /// Where any of the search's words matched. Never empty.
    pub matched: BTreeSet<SearchField>,
    /// Its score: for each word, the BM25 score of each field it matched in, summed.
    pub score: f32,
}

/// The index's fields.
#[derive(Debug, Clone, Copy)]
struct Fields {
    /// The task's id (`lt01-57`), to replace its document.
    id: Field,
    /// Its project's key, to search one project and to order ties.
    project: Field,
    /// Its number, to order ties.
    number: Field,
    title: Field,
    body: Field,
    notes: Field,
}

impl Fields {
    fn text(self, field: SearchField) -> Field {
        match field {
            SearchField::Title => self.title,
            SearchField::Body => self.body,
            // A new field would need a field in the index first.
            _ => self.notes,
        }
    }
}

/// The three text fields, in the order a hit lists them.
const TEXT_FIELDS: [SearchField; 3] = [SearchField::Title, SearchField::Body, SearchField::Notes];

fn schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    let text = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(TOKENIZER)
            .set_index_option(IndexRecordOption::WithFreqs),
    );
    let fields = Fields {
        id: b.add_text_field("id", STRING),
        project: b.add_text_field(PROJECT, STRING | FAST),
        number: b.add_u64_field(NUMBER, FAST),
        title: b.add_text_field("title", text.clone()),
        body: b.add_text_field("body", text.clone()),
        notes: b.add_text_field("notes", text),
    };
    (b.build(), fields)
}

/// A task's document.
fn document(fields: Fields, text: &TaskText) -> TantivyDocument {
    let mut doc = TantivyDocument::default();
    doc.add_text(fields.id, text.task.to_string());
    doc.add_text(fields.project, text.task.project.as_str());
    doc.add_u64(fields.number, u64::from(text.task.number.get()));
    doc.add_text(fields.title, &text.title);
    doc.add_text(fields.body, &text.body);
    doc.add_text(fields.notes, text.notes());
    doc
}

/// The term that names a task's document.
fn id_term(fields: Fields, task: &TaskId) -> Term {
    Term::from_field_text(fields.id, &task.to_string())
}

/// The task a hit of the collector names.
fn ranked_task(doc: &RankedDoc) -> Result<TaskId, IndexError> {
    let project = ProjectKey::new(doc.project.as_str())
        .map_err(|_| IndexError::BadDocument(doc.project.clone()))?;
    let number = u32::try_from(doc.number)
        .ok()
        .and_then(NonZeroU32::new)
        .ok_or_else(|| IndexError::BadDocument(doc.number.to_string()))?;
    Ok(TaskId {
        project,
        number: TaskNumber::new(number),
    })
}

/// BM25's inverse document frequency of a term `with` of `tasks` documents have, as tantivy
/// weighs it, which keeps its own private.
#[expect(
    clippy::cast_precision_loss,
    reason = "a weight, and an index holds far fewer tasks than f32 counts closely enough"
)]
fn idf(with: u64, tasks: u64) -> f32 {
    let without = tasks.saturating_sub(with);
    (1.0 + (without as f32 + 0.5) / (with as f32 + 0.5)).ln()
}

/// An index of this schema in `dir`, with the analyzer registered.
fn with_tokenizer(index: Index) -> Index {
    index.tokenizers().register(TOKENIZER, Words);
    index
}

/// The current generation's directory, if `CURRENT` names one.
fn current(root: &Path) -> std::io::Result<Option<PathBuf>> {
    match fs::read_to_string(root.join(CURRENT)) {
        Ok(name) => {
            let name = name.trim();
            let valid = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric());
            Ok(valid.then(|| root.join(name)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Writes `CURRENT` to name `generation`, durably: a new file renamed over the old.
fn set_current(root: &Path, generation: &str) -> std::io::Result<()> {
    let tmp = root.join(format!("{CURRENT}.new"));
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(generation.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    fs::rename(&tmp, root.join(CURRENT))?;
    fs::File::open(root)?.sync_all()
}

/// The generations in `root`, by number.
fn generations(root: &Path) -> std::io::Result<BTreeMap<u64, PathBuf>> {
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(n) = name.to_str().and_then(|n| n.strip_prefix('g')) else {
            continue;
        };
        if let Ok(n) = n.parse::<u64>() {
            found.insert(n, entry.path());
        }
    }
    Ok(found)
}

/// The index, open for searching and writing.
///
/// A search reads the index as of the last [`commit`](Self::commit). Its methods block: call
/// them from a thread that may (`tokio::task::spawn_blocking`).
pub struct SearchIndex {
    root: PathBuf,
    reader: IndexReader,
    writer: Mutex<IndexWriter>,
    fields: Fields,
    position: Mutex<Option<String>>,
}

impl core::fmt::Debug for SearchIndex {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SearchIndex")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl SearchIndex {
    /// Opens the index in `root`, or says why it has to be built.
    ///
    /// # Errors
    /// When the directory can't be read, or another process writes the index.
    pub fn open(root: &Path) -> Result<Opened, IndexError> {
        let Some(dir) = current(root)? else {
            return Ok(Opened::Build(BuildReason::Missing));
        };
        if !dir.is_dir() {
            return Ok(Opened::Build(BuildReason::Missing));
        }
        let index = match IndexDirectory::open(&dir).and_then(Index::open) {
            Ok(index) => with_tokenizer(index),
            Err(e) => return Ok(Opened::Build(BuildReason::Unreadable(e.to_string()))),
        };
        let (expected, fields) = schema();
        if index.schema() != expected {
            return Ok(Opened::Build(BuildReason::Format { found: None }));
        }
        let metas = match index.load_metas() {
            Ok(metas) => metas,
            Err(e) => return Ok(Opened::Build(BuildReason::Unreadable(e.to_string()))),
        };
        let payload: Option<Payload> = metas
            .payload
            .as_deref()
            .and_then(|p| serde_json::from_str(p).ok());
        let position = match payload {
            Some(p) if p.format == FORMAT => p.position,
            Some(p) => {
                return Ok(Opened::Build(BuildReason::Format {
                    found: Some(p.format),
                }));
            }
            None => return Ok(Opened::Build(BuildReason::Format { found: None })),
        };
        Ok(Opened::Ready(Box::new(Self::with(
            root.to_owned(),
            &index,
            fields,
            position,
        )?)))
    }

    fn with(
        root: PathBuf,
        index: &Index,
        fields: Fields,
        position: Option<String>,
    ) -> Result<Self, IndexError> {
        let writer = index.writer_with_num_threads(1, WRITER_HEAP)?;
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        Ok(Self {
            root,
            reader,
            writer: Mutex::new(writer),
            fields,
            position: Mutex::new(position),
        })
    }

    /// Removes the index in `root` and everything in it, as a restore must (docs/backup-and-recovery.md, "Restore", step 7):
    /// the next start builds it again. Nothing to remove is no error.
    ///
    /// # Errors
    /// When a file can't be removed.
    pub fn remove(root: &Path) -> std::io::Result<()> {
        match fs::remove_dir_all(root) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }

    /// Where the index is: its root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where in the change feed the last commit put the index, as the caller wrote it.
    pub fn position(&self) -> Option<String> {
        self.position
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// How many tasks the last commit holds.
    pub fn tasks(&self) -> u64 {
        self.reader.searcher().num_docs()
    }

    /// Replaces each task's document with its text, or adds one. Seen by a search once
    /// [`commit`](Self::commit) returns.
    ///
    /// # Errors
    /// When tantivy's writer has failed.
    pub fn replace<'a>(
        &self,
        texts: impl IntoIterator<Item = &'a TaskText>,
    ) -> Result<(), IndexError> {
        let writer = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for text in texts {
            writer.delete_term(id_term(self.fields, &text.task));
            writer.add_document(document(self.fields, text))?;
        }
        Ok(())
    }

    /// Removes a task's document. Seen by a search once [`commit`](Self::commit) returns.
    pub fn delete(&self, task: &TaskId) {
        self.writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .delete_term(id_term(self.fields, task));
    }

    /// Makes every write so far durable and seen by searches, and records `position` with it.
    ///
    /// # Errors
    /// When tantivy fails to commit, or the reader to reload.
    pub fn commit(&self, position: Option<&str>) -> Result<(), IndexError> {
        let payload = serde_json::to_string(&Payload {
            format: FORMAT,
            position: position.map(str::to_owned),
        })
        .map_err(std::io::Error::other)?;
        {
            let mut writer = self
                .writer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut prepared = writer.prepare_commit()?;
            prepared.set_payload(&payload);
            prepared.commit()?;
        }
        self.reader.reload()?;
        *self
            .position
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = position.map(str::to_owned);
        Ok(())
    }

    /// The tasks every word of `text` matches somewhere (title, body or notes), in `project`
    /// or in every project: the best `limit` by score, the highest first, then by task id.
    ///
    /// # Errors
    /// When tantivy fails to read the index, or a hit names no task.
    pub fn search(
        &self,
        project: Option<&ProjectKey>,
        text: &SearchText,
        limit: NonZeroU32,
    ) -> Result<Vec<IndexHit>, IndexError> {
        let words = query_words(text);
        if words.is_empty() {
            return Ok(Vec::new());
        }
        let searcher = self.reader.searcher();
        let query = self.query(project, &words);
        let limit = usize::try_from(limit.get()).unwrap_or(usize::MAX);
        let top = searcher.search(&query, &Ranked { limit })?;
        let matched = self.matched(&searcher, &words, top.iter().map(|d| d.doc))?;
        top.into_iter()
            .map(|doc| {
                Ok(IndexHit {
                    task: ranked_task(&doc)?,
                    matched: matched.get(&doc.doc).cloned().unwrap_or_default(),
                    score: doc.score,
                })
            })
            .collect()
    }

    /// The tasks of `project` whose titles share at least one of `title`'s terms: the best
    /// `limit` by the weight of the terms they share ([`Self::weigh`]), the highest first, then
    /// by task id. Unlike [`Self::search`], it reads titles only and wants any of the words.
    ///
    /// # Errors
    /// When tantivy fails to read the index, or a hit names no task.
    pub fn title_candidates(
        &self,
        project: &ProjectKey,
        title: &SearchText,
        limit: usize,
    ) -> Result<Vec<TaskId>, IndexError> {
        let searcher = self.reader.searcher();
        let mut any: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        for (term, weight) in self.weights(&searcher, title.as_str())? {
            let term = Term::from_field_text(self.fields.title, &term);
            let has = TermQuery::new(term, IndexRecordOption::Basic);
            any.push((
                Occur::Should,
                Box::new(ConstScoreQuery::new(Box::new(has), weight)),
            ));
        }
        if any.is_empty() {
            return Ok(Vec::new());
        }
        let query = BooleanQuery::new(vec![
            (Occur::Must, Box::new(BooleanQuery::new(any))),
            (Occur::Must, self.in_project(project)),
        ]);
        let top = searcher.search(&query, &Ranked { limit })?;
        top.iter().map(ranked_task).collect()
    }

    /// Each of `titles` with its terms' weights, all from one state of the index: a term's
    /// weight is BM25's inverse document frequency among every project's titles, so a term no
    /// title has weighs the most.
    ///
    /// # Errors
    /// When tantivy fails to read the index.
    pub fn weigh(&self, titles: &[&str]) -> Result<Vec<WeighedTitle>, IndexError> {
        let searcher = self.reader.searcher();
        titles
            .iter()
            .map(|title| {
                let weights = self.weights(&searcher, title)?;
                Ok(WeighedTitle::new(
                    title,
                    weights.into_iter().map(|(term, w)| (term, f64::from(w))),
                ))
            })
            .collect()
    }

    /// `title`'s distinct terms, each with its weight in the index `searcher` reads.
    fn weights(
        &self,
        searcher: &tantivy::Searcher,
        title: &str,
    ) -> Result<BTreeMap<String, f32>, IndexError> {
        let tasks = searcher.total_num_docs()?;
        let mut weights = BTreeMap::new();
        for term in terms(title) {
            let with = searcher.doc_freq(&Term::from_field_text(self.fields.title, &term))?;
            weights.insert(term, idf(with, tasks));
        }
        Ok(weights)
    }

    /// The tasks of `project`, which adds nothing to a score.
    fn in_project(&self, project: &ProjectKey) -> Box<dyn Query> {
        let term = Term::from_field_text(self.fields.project, project.as_str());
        let tasks = TermQuery::new(term, IndexRecordOption::Basic);
        Box::new(ConstScoreQuery::new(Box::new(tasks), 0.0))
    }

    /// Every word of `words` in some field, each word's terms all in one field; and in
    /// `project`, which adds nothing to the score.
    fn query(&self, project: Option<&ProjectKey>, words: &[Vec<String>]) -> BooleanQuery {
        let mut must: Vec<(Occur, Box<dyn Query>)> = words
            .iter()
            .map(|terms| {
                let anywhere: Vec<(Occur, Box<dyn Query>)> = TEXT_FIELDS
                    .iter()
                    .map(|&f| (Occur::Should, Self::word_in(self.fields.text(f), terms)))
                    .collect();
                let q: Box<dyn Query> = Box::new(BooleanQuery::new(anywhere));
                (Occur::Must, q)
            })
            .collect();
        if let Some(project) = project {
            must.push((Occur::Must, self.in_project(project)));
        }
        BooleanQuery::new(must)
    }

    /// One word in one field: every one of its terms.
    fn word_in(field: Field, terms: &[String]) -> Box<dyn Query> {
        let mut each: Vec<Box<dyn Query>> = terms
            .iter()
            .map(|t| -> Box<dyn Query> {
                Box::new(TermQuery::new(
                    Term::from_field_text(field, t),
                    IndexRecordOption::WithFreqs,
                ))
            })
            .collect();
        if each.len() == 1 {
            return each.remove(0);
        }
        Box::new(BooleanQuery::new(
            each.into_iter().map(|q| (Occur::Must, q)).collect(),
        ))
    }

    /// For each of `docs`, the fields in which any word matched as a whole.
    fn matched(
        &self,
        searcher: &tantivy::Searcher,
        words: &[Vec<String>],
        docs: impl Iterator<Item = DocAddress>,
    ) -> Result<BTreeMap<DocAddress, BTreeSet<SearchField>>, IndexError> {
        let mut by_segment: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for doc in docs {
            by_segment
                .entry(doc.segment_ord)
                .or_default()
                .push(doc.doc_id);
        }
        let mut out: BTreeMap<DocAddress, BTreeSet<SearchField>> = BTreeMap::new();
        for field in TEXT_FIELDS {
            let any_word = BooleanQuery::new(
                words
                    .iter()
                    .map(|terms| (Occur::Should, Self::word_in(self.fields.text(field), terms)))
                    .collect(),
            );
            let weight = any_word.weight(EnableScoring::disabled_from_searcher(searcher))?;
            for (&segment, docs) in &mut by_segment {
                docs.sort_unstable();
                let mut scorer = weight.scorer(searcher.segment_reader(segment), 1.0)?;
                for &doc in docs.iter() {
                    if scorer.doc() < doc {
                        scorer.seek(doc);
                    }
                    if scorer.doc() == TERMINATED {
                        break;
                    }
                    if scorer.doc() == doc {
                        out.entry(DocAddress::new(segment, doc))
                            .or_default()
                            .insert(field);
                    }
                }
            }
        }
        Ok(out)
    }

    /// The index's own directory for this generation, for tests and measurements.
    pub fn index_dir(&self) -> Option<PathBuf> {
        current(&self.root).ok().flatten()
    }

    /// The bytes the index's files take on disk, this generation's.
    ///
    /// # Errors
    /// When the directory can't be read.
    pub fn disk_bytes(&self) -> std::io::Result<u64> {
        let Some(dir) = self.index_dir() else {
            return Ok(0);
        };
        let mut total = 0;
        for entry in fs::read_dir(dir)? {
            total += entry?.metadata()?.len();
        }
        Ok(total)
    }

    #[cfg(test)]
    pub(crate) fn segments(&self) -> usize {
        self.reader.searcher().segment_readers().len()
    }

    /// Commits with `payload` as it is, as an index of another format would have.
    #[cfg(test)]
    pub(crate) fn commit_payload(&self, payload: &str) {
        let mut writer = self.writer.lock().unwrap();
        let mut prepared = writer.prepare_commit().unwrap();
        prepared.set_payload(payload);
        prepared.commit().unwrap();
    }
}

/// A new index, built from every task's text, beside the current one until it is done.
pub struct Builder {
    root: PathBuf,
    generation: String,
    index: Index,
    writer: IndexWriter,
    fields: Fields,
    added: u64,
}

impl core::fmt::Debug for Builder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Builder")
            .field("root", &self.root)
            .field("generation", &self.generation)
            .field("added", &self.added)
            .finish_non_exhaustive()
    }
}

impl Builder {
    /// Starts a new generation in `root`, made if missing. What an earlier build left that
    /// `CURRENT` doesn't name is removed first.
    ///
    /// # Errors
    /// When the directory can't be written, or tantivy can't make the index.
    pub fn start(root: &Path) -> Result<Self, IndexError> {
        fs::create_dir_all(root)?;
        let keep = current(root)?;
        let found = generations(root)?;
        for dir in found.values() {
            if Some(dir) != keep.as_ref() {
                fs::remove_dir_all(dir)?;
            }
        }
        let next = found.keys().next_back().map_or(1, |n| n + 1);
        let generation = format!("g{next}");
        let dir = root.join(&generation);
        fs::create_dir(&dir)?;
        let (schema, fields) = schema();
        let index = with_tokenizer(Index::create(
            IndexDirectory::open(&dir)?,
            schema,
            tantivy::IndexSettings::default(),
        )?);
        let writer = index.writer_with_num_threads(1, BUILD_HEAP)?;
        Ok(Self {
            root: root.to_owned(),
            generation,
            index,
            writer,
            fields,
            added: 0,
        })
    }

    /// Adds a task. Each task is added once.
    ///
    /// # Errors
    /// When tantivy's writer has failed.
    pub fn add(&mut self, text: &TaskText) -> Result<(), IndexError> {
        self.writer.add_document(document(self.fields, text))?;
        self.added += 1;
        Ok(())
    }

    /// How many tasks were added.
    pub fn added(&self) -> u64 {
        self.added
    }

    /// Commits the new generation with `position`, makes it the current one, removes the old,
    /// and opens it.
    ///
    /// # Errors
    /// When tantivy fails to commit or merge, or the files can't be written or removed.
    pub fn finish(mut self, position: Option<&str>) -> Result<SearchIndex, IndexError> {
        let payload = serde_json::to_string(&Payload {
            format: FORMAT,
            position: position.map(str::to_owned),
        })
        .map_err(std::io::Error::other)?;
        let mut prepared = self.writer.prepare_commit()?;
        prepared.set_payload(&payload);
        prepared.commit()?;
        self.writer.wait_merging_threads()?;
        set_current(&self.root, &self.generation)?;
        for (_, dir) in generations(&self.root)? {
            if dir.file_name().and_then(|n| n.to_str()) != Some(self.generation.as_str()) {
                fs::remove_dir_all(dir)?;
            }
        }
        SearchIndex::with(
            self.root,
            &self.index,
            self.fields,
            position.map(str::to_owned),
        )
    }
}
