# muster-search

Muster's full-text search index: one [tantivy](https://github.com/quickwit-oss/tantivy) document per task, its title, its body and its notes, read by the `words` analyzer as SurrealDB reads them (stopwords, letters split from digits, lowercase, English stems), of a body and of each note their first 65,536 characters. `musterd` keeps it current and answers `muster search` from it. A task is a hit when every word of the search is somewhere in it, and hits are ranked by their summed BM25 scores, then by task id. See `docs/search-index.md` in the repository.

```rust
use core::num::NonZeroU32;
use muster_core::{SearchField, SearchText};
use muster_search::{Builder, SearchIndex, TaskText};

let dir = tempfile::tempdir().unwrap();
let mut build = Builder::start(dir.path()).unwrap();
let mut text = TaskText::new("uwb-17".parse().unwrap(), "Relay restart", "After the outage.");
text.add_older_note("The relay came back.");
build.add(&text).unwrap();
let index: SearchIndex = build.finish(None).unwrap();

let text = SearchText::new("relay outage").unwrap();
let hits = index.search(None, &text, NonZeroU32::new(20).unwrap()).unwrap();
assert_eq!(hits[0].task.to_string(), "uwb-17");
assert!(hits[0].matched.contains(&SearchField::Notes));
```
