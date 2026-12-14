#![doc = include_str!("../README.md")]

mod analyzer;
mod collect;
mod index;
mod text;

pub use analyzer::{MAX_TERM_BYTES, query_words, search_words, terms};
pub use index::{
    BUILD_HEAP, BuildReason, Builder, FORMAT, IndexError, IndexHit, Opened, SearchIndex,
    WRITER_HEAP,
};
pub use text::{NOTES_BYTES, TaskText};

#[cfg(test)]
mod tests;
