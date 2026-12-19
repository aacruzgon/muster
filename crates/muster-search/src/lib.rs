#![doc = include_str!("../README.md")]

mod analyzer;
mod collect;
mod directory;
mod index;

pub use analyzer::{MAX_TERM_BYTES, query_words, search_words, terms};
pub use index::{
    BUILD_HEAP, BuildReason, Builder, FORMAT, IndexError, IndexHit, Opened, SearchIndex,
    WRITER_HEAP,
};
/// A task's text as the index holds it, and the cap on its notes: `muster-core`'s, since the
/// store reads it.
pub use muster_core::{NOTES_BYTES, TaskText};

#[cfg(test)]
mod tests;
