//! The top hits by score, then by task id, as the store ranks them: a tantivy collector.
//!
//! tantivy's own `TopDocs` breaks a tie in score by the order of the documents in the index,
//! which follows the writes. Muster breaks it by task id (project key, then number), and a
//! search of common words ties often: in N4's seed text all of `relay outage`'s 11,598 hits
//! score the same. So each segment keeps its best `limit` by score and then by the project's
//! ordinal in the segment's dictionary of project keys, which sorts as the keys do, and the
//! number; the segments' best are then sorted by score, key and number together.

use core::cmp::Ordering;
use std::collections::BinaryHeap;

use tantivy::collector::{Collector, SegmentCollector};
use tantivy::columnar::{Column, StrColumn};
use tantivy::query::Weight;
use tantivy::{DocAddress, DocId, Score, SegmentOrdinal, SegmentReader, TantivyError};

/// The field names the collector reads: each task's project key and number, as fast fields.
pub(crate) const PROJECT: &str = "project";
/// See [`PROJECT`].
pub(crate) const NUMBER: &str = "number";

/// One hit of the collector: its score, task and place in the index.
#[derive(Debug, Clone)]
pub(crate) struct RankedDoc {
    pub(crate) score: Score,
    pub(crate) project: String,
    pub(crate) number: u64,
    pub(crate) doc: DocAddress,
}

impl RankedDoc {
    /// The store's order: the higher score first, then the lower task id.
    fn rank(&self, other: &Self) -> Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.project.cmp(&other.project))
            .then(self.number.cmp(&other.number))
    }
}

/// The best `limit` documents, by score and then by task id.
#[derive(Debug)]
pub(crate) struct Ranked {
    pub(crate) limit: usize,
}

/// One kept document of a segment, the project as its ordinal there. Ordered so that the
/// greatest is the worst kept, which a max-heap holds at its top.
#[derive(Debug, Clone, Copy)]
struct Kept {
    score: Score,
    project: u64,
    number: u64,
    doc: DocId,
}

impl Kept {
    fn worse(&self, other: &Self) -> Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then(self.project.cmp(&other.project))
            .then(self.number.cmp(&other.number))
    }
}

impl PartialEq for Kept {
    fn eq(&self, other: &Self) -> bool {
        self.worse(other).is_eq()
    }
}

impl Eq for Kept {}

impl PartialOrd for Kept {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Kept {
    fn cmp(&self, other: &Self) -> Ordering {
        self.worse(other)
    }
}

/// [`Ranked`] for one segment.
pub(crate) struct SegmentRanked {
    limit: usize,
    segment: SegmentOrdinal,
    keys: StrColumn,
    projects: Column<u64>,
    numbers: Column<u64>,
    heap: BinaryHeap<Kept>,
    /// The first document missing a key or number, which only a bug writes.
    missing: Option<DocId>,
}

impl core::fmt::Debug for SegmentRanked {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SegmentRanked")
            .field("limit", &self.limit)
            .field("segment", &self.segment)
            .field("kept", &self.heap.len())
            .finish_non_exhaustive()
    }
}

impl SegmentRanked {
    /// Below this score a document can't be kept: `None` while there is room. A document
    /// that ties the worst kept may still be kept, by its id, so the threshold is just under it.
    fn threshold(&self) -> Score {
        if self.heap.len() < self.limit {
            return Score::MIN;
        }
        self.heap
            .peek()
            .map_or(Score::MIN, |worst| worst.score.next_down())
    }
}

impl SegmentCollector for SegmentRanked {
    type Fruit = Result<Vec<RankedDoc>, DocId>;

    fn collect(&mut self, doc: DocId, score: Score) {
        let (Some(project), Some(number)) = (self.projects.first(doc), self.numbers.first(doc))
        else {
            self.missing.get_or_insert(doc);
            return;
        };
        let kept = Kept {
            score,
            project,
            number,
            doc,
        };
        if self.heap.len() < self.limit {
            self.heap.push(kept);
        } else if self.heap.peek().is_some_and(|worst| kept < *worst) {
            self.heap.pop();
            self.heap.push(kept);
        }
    }

    fn harvest(self) -> Self::Fruit {
        if let Some(doc) = self.missing {
            return Err(doc);
        }
        let mut out = Vec::with_capacity(self.heap.len());
        for kept in self.heap {
            let mut project = String::new();
            match self.keys.ord_to_str(kept.project, &mut project) {
                Ok(true) => {}
                Ok(false) | Err(_) => return Err(kept.doc),
            }
            out.push(RankedDoc {
                score: kept.score,
                project,
                number: kept.number,
                doc: DocAddress::new(self.segment, kept.doc),
            });
        }
        Ok(out)
    }
}

impl Collector for Ranked {
    type Fruit = Vec<RankedDoc>;
    type Child = SegmentRanked;

    fn for_segment(
        &self,
        segment: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<SegmentRanked> {
        let fast = reader.fast_fields();
        let keys = fast.str(PROJECT)?.ok_or_else(|| {
            TantivyError::SchemaError(format!("no fast field `{PROJECT}` in the index"))
        })?;
        Ok(SegmentRanked {
            limit: self.limit,
            segment,
            projects: keys.ords().clone(),
            keys,
            numbers: fast.u64(NUMBER)?,
            heap: BinaryHeap::with_capacity(self.limit.min(1024) + 1),
            missing: None,
        })
    }

    fn requires_scoring(&self) -> bool {
        true
    }

    fn merge_fruits(
        &self,
        segments: Vec<Result<Vec<RankedDoc>, DocId>>,
    ) -> tantivy::Result<Vec<RankedDoc>> {
        let mut all = Vec::new();
        for segment in segments {
            all.extend(segment.map_err(|doc| {
                TantivyError::InternalError(format!(
                    "document {doc} of the search index has no task key or number"
                ))
            })?);
        }
        all.sort_by(RankedDoc::rank);
        all.truncate(self.limit);
        Ok(all)
    }

    fn collect_segment(
        &self,
        weight: &dyn Weight,
        segment: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<<SegmentRanked as SegmentCollector>::Fruit> {
        let mut child = self.for_segment(segment, reader)?;
        if let Some(alive) = reader.alive_bitset() {
            weight.for_each(reader, &mut |doc, score| {
                if alive.is_alive(doc) {
                    child.collect(doc, score);
                }
            })?;
        } else {
            // Only a document scoring over the threshold is handed over, which lets tantivy
            // skip blocks that can't reach it.
            weight.for_each_pruning(Score::MIN, reader, &mut |doc, score| {
                child.collect(doc, score);
                child.threshold()
            })?;
        }
        Ok(child.harvest())
    }
}
