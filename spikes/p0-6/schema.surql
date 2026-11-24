-- P0.6 spike: the schema sketch from docs/data-model.md, loaded into SurrealDB 4.0.1.
-- spikes/p0-6/as-written.surql is the sketch verbatim. Loaded once, it has no errors. A second run
-- fails on every DEFINE, the event table refuses every field it is given, and note, relates_to and
-- duplicates are created schemaless. Each change below is marked "P0.6 F<n>"; docs/spikes/p0-6.md has
-- the error text.
--   F1  every DEFINE is IF NOT EXISTS, so a second run is a no-op (versioning.md: "safe to run twice").
--   F2  event gets the fields its prose names. before and after are FLEXIBLE: a plain object in a
--       SCHEMAFULL table refuses every key inside it.
--   F3  note is SCHEMAFULL, with the fields its prose names (task, kind, body), and is declared before
--       its index, which would otherwise create it schemaless. OVERWRITE, not IF NOT EXISTS: IF NOT
--       EXISTS leaves an existing schemaless table as it is, so a database that ran the sketch keeps it.
--   F4  relates_to and duplicates are declared like blocks ("follow the blocks pattern"), with OVERWRITE
--       for the same reason as F3.
-- Not in the sketch, so not added here: project, agent, subscription, request, counter, schema_migration.

-- P0.6 F1 (namespace and database)
DEFINE NAMESPACE IF NOT EXISTS muster; USE NS muster; DEFINE DATABASE IF NOT EXISTS main; USE DB main;

-- P0.6 F1 (task)
DEFINE TABLE IF NOT EXISTS task SCHEMAFULL CHANGEFEED 30d;
DEFINE FIELD IF NOT EXISTS project     ON task TYPE record<project>;
DEFINE FIELD IF NOT EXISTS title       ON task TYPE string ASSERT string::len($value) >= 1 AND string::len($value) <= 200;
DEFINE FIELD IF NOT EXISTS body        ON task TYPE string DEFAULT '';
DEFINE FIELD IF NOT EXISTS kind        ON task TYPE 'task' | 'bug' | 'epic' | 'chore' | 'question' DEFAULT 'task';
DEFINE FIELD IF NOT EXISTS priority    ON task TYPE u8 ASSERT $value <= 4 DEFAULT 2;
DEFINE FIELD IF NOT EXISTS status      ON task TYPE 'open' | 'in_progress' | 'blocked' | 'closed' DEFAULT 'open';
DEFINE FIELD IF NOT EXISTS labels      ON task TYPE set<string> DEFAULT [];
DEFINE FIELD IF NOT EXISTS acceptance  ON task TYPE array<string> DEFAULT [];
DEFINE FIELD IF NOT EXISTS files       ON task TYPE array<string> DEFAULT [];
DEFINE FIELD IF NOT EXISTS claim       ON task TYPE option<object>;  -- the live claim
DEFINE FIELD IF NOT EXISTS claim.agent       ON task TYPE string;   -- 'mac:w-build-3'
DEFINE FIELD IF NOT EXISTS claim.token       ON task TYPE string ASSERT string::len($value) = 64;
DEFINE FIELD IF NOT EXISTS claim.epoch       ON task TYPE u32;
DEFINE FIELD IF NOT EXISTS claim.claimed_at  ON task TYPE datetime;
DEFINE FIELD IF NOT EXISTS claim.lease_until ON task TYPE datetime;
DEFINE FIELD IF NOT EXISTS last_claim  ON task TYPE option<object>;  -- the claim before, kept when it ends
DEFINE FIELD IF NOT EXISTS last_claim.agent  ON task TYPE string;
DEFINE FIELD IF NOT EXISTS last_claim.token  ON task TYPE string ASSERT string::len($value) = 64;
DEFINE FIELD IF NOT EXISTS last_claim.epoch  ON task TYPE u32;
DEFINE FIELD IF NOT EXISTS last_claim.ended  ON task TYPE 'expired' | 'released';
DEFINE FIELD IF NOT EXISTS claim_epoch ON task TYPE u32 DEFAULT 0;   -- incremented by every claim
DEFINE FIELD IF NOT EXISTS blocked     ON task TYPE option<object>;
DEFINE FIELD IF NOT EXISTS blocked.reason    ON task TYPE string;
DEFINE FIELD IF NOT EXISTS blocked.on        ON task TYPE 'person' | 'task' | 'external';
DEFINE FIELD IF NOT EXISTS blocked.since     ON task TYPE datetime;
DEFINE FIELD IF NOT EXISTS defer_until ON task TYPE option<datetime>;
DEFINE FIELD IF NOT EXISTS outcome     ON task TYPE option<'done' | 'wontfix' | 'duplicate' | 'superseded'>;
DEFINE FIELD IF NOT EXISTS report      ON task TYPE option<string>;
DEFINE FIELD IF NOT EXISTS rev         ON task TYPE u32 DEFAULT 1;    -- bumped by every write
DEFINE FIELD IF NOT EXISTS created_at  ON task TYPE datetime VALUE time::now() READONLY;
DEFINE FIELD IF NOT EXISTS updated_at  ON task TYPE datetime VALUE time::now();
DEFINE INDEX IF NOT EXISTS task_status ON task FIELDS project, status, priority;

-- P0.6 F1 and F4 (edges)
DEFINE TABLE IF NOT EXISTS blocks TYPE RELATION FROM task TO task ENFORCED SCHEMAFULL;
DEFINE INDEX IF NOT EXISTS blocks_pair ON blocks FIELDS in, out UNIQUE;
DEFINE TABLE IF NOT EXISTS parent_of TYPE RELATION FROM task TO task ENFORCED SCHEMAFULL;
DEFINE INDEX IF NOT EXISTS parent_pair ON parent_of FIELDS in, out UNIQUE;
DEFINE INDEX IF NOT EXISTS one_parent  ON parent_of FIELDS out UNIQUE;   -- at most one parent per task
-- relates_to and duplicates follow the blocks pattern
-- P0.6 F4: the sketch never declared them, so RELATE created them schemaless
DEFINE TABLE OVERWRITE relates_to TYPE RELATION FROM task TO task ENFORCED SCHEMAFULL;
DEFINE INDEX IF NOT EXISTS relates_to_pair ON relates_to FIELDS in, out UNIQUE;
DEFINE TABLE OVERWRITE duplicates TYPE RELATION FROM task TO task ENFORCED SCHEMAFULL;
DEFINE INDEX IF NOT EXISTS duplicates_pair ON duplicates FIELDS in, out UNIQUE;

-- P0.6 F1 and F2 (event: the fields are the ones data-model.md names; the sketch gave none, so every write was refused)
DEFINE TABLE IF NOT EXISTS event SCHEMAFULL CHANGEFEED 30d;  -- the notifier tails task and event changes
DEFINE FIELD IF NOT EXISTS actor   ON event TYPE string;      -- 'mac:alancruz-ad'
DEFINE FIELD IF NOT EXISTS machine ON event TYPE string;
DEFINE FIELD IF NOT EXISTS verb    ON event TYPE string;      -- the verb list is not in the prose
DEFINE FIELD IF NOT EXISTS before  ON event TYPE option<object> FLEXIBLE;   -- a task snapshot; never a claim token
DEFINE FIELD IF NOT EXISTS after   ON event TYPE option<object> FLEXIBLE;

-- P0.6 F1 and F3 (note: the sketch's index below created this table schemaless)
DEFINE TABLE OVERWRITE note SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS task ON note TYPE record<task>;
DEFINE FIELD IF NOT EXISTS kind ON note TYPE 'progress' | 'finding' | 'question' | 'report';
DEFINE FIELD IF NOT EXISTS body ON note TYPE string;         -- read by note_text

-- P0.6 F1 (analyzer and full-text indexes)
DEFINE ANALYZER IF NOT EXISTS words TOKENIZERS blank, class FILTERS lowercase, snowball(english);
-- A FULLTEXT index takes exactly one field, so title and body get one each, and
-- search asks both: WHERE title @1@ $q OR body @2@ $q.
DEFINE INDEX IF NOT EXISTS task_title ON task FIELDS title FULLTEXT ANALYZER words BM25;
DEFINE INDEX IF NOT EXISTS task_body  ON task FIELDS body  FULLTEXT ANALYZER words BM25;
DEFINE INDEX IF NOT EXISTS note_text  ON note FIELDS body  FULLTEXT ANALYZER words BM25;
