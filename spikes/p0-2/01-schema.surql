-- The search part of docs/data-model.md's schema sketch, verbatim where it applies,
-- plus a minimal note table (the sketch defines note_text on note but no note table).
DEFINE NAMESPACE muster; USE NS muster; DEFINE DATABASE main; USE DB main;
DEFINE ANALYZER words TOKENIZERS blank, class FILTERS lowercase, snowball(english);
DEFINE TABLE task SCHEMAFULL CHANGEFEED 30d;
DEFINE FIELD title ON task TYPE string ASSERT string::len($value) >= 1 AND string::len($value) <= 200;
DEFINE FIELD body  ON task TYPE string DEFAULT '';
DEFINE INDEX task_title ON task FIELDS title FULLTEXT ANALYZER words BM25;
DEFINE INDEX task_body  ON task FIELDS body  FULLTEXT ANALYZER words BM25;
DEFINE TABLE note SCHEMAFULL CHANGEFEED 30d;
DEFINE FIELD task ON note TYPE record<task>;
DEFINE FIELD body ON note TYPE string;
DEFINE INDEX note_text ON note FIELDS body FULLTEXT ANALYZER words BM25;
