-- 0001_init: every table, field, index, event and analyzer of docs/data-model.md's schema
-- sketch, its two guards included (## Database guards there).
--
-- Every DEFINE is IF NOT EXISTS, so the file runs twice cleanly (docs/versioning.md). The
-- namespace and database are not named here: the connection that applies the file has already
-- selected them (`muster`/`main`), and root creates them at setup, the database STRICT
-- (docs/security.md), since `muster_admin` is a database-level user that can't.
-- A `-- muster: next request` line, which this file doesn't need, would end one request and
-- start another (schema/README.md).

-- project:uwb
DEFINE TABLE IF NOT EXISTS project SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS name        ON project TYPE string ASSERT string::len($value) >= 1 AND string::len($value) <= 100;
DEFINE FIELD IF NOT EXISTS repos       ON project TYPE array<object> DEFAULT [];
DEFINE FIELD IF NOT EXISTS repos.*.by      ON project TYPE 'remote' | 'path';
DEFINE FIELD IF NOT EXISTS repos.*.url     ON project TYPE option<string>;  -- by remote
DEFINE FIELD IF NOT EXISTS repos.*.machine ON project TYPE option<string>;  -- by path
DEFINE FIELD IF NOT EXISTS repos.*.path    ON project TYPE option<string>;
DEFINE FIELD IF NOT EXISTS next_number ON project TYPE int ASSERT $value >= 1 AND $value <= 4294967295 DEFAULT 1;  -- the next number to issue; int, not u32
DEFINE FIELD IF NOT EXISTS created_at  ON project TYPE datetime VALUE time::now() READONLY;

-- task:['uwb', 17], shown as uwb-17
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
DEFINE FIELD IF NOT EXISTS rev         ON task TYPE u32 DEFAULT 1;    -- bumped by every write, a note's included
DEFINE FIELD IF NOT EXISTS created_at  ON task TYPE datetime VALUE time::now() READONLY;
DEFINE FIELD IF NOT EXISTS updated_at  ON task TYPE datetime VALUE time::now();
DEFINE INDEX IF NOT EXISTS task_status ON task FIELDS project, status, priority;
DEFINE EVENT IF NOT EXISTS no_task_delete ON task WHEN $event = 'DELETE' THEN { THROW 'tasks are never deleted' };

-- Edges, task to task, each pair at most once
DEFINE TABLE IF NOT EXISTS blocks TYPE RELATION FROM task TO task ENFORCED SCHEMAFULL;
DEFINE INDEX IF NOT EXISTS blocks_pair ON blocks FIELDS in, out UNIQUE;
DEFINE TABLE IF NOT EXISTS parent_of TYPE RELATION FROM task TO task ENFORCED SCHEMAFULL;
DEFINE INDEX IF NOT EXISTS parent_pair ON parent_of FIELDS in, out UNIQUE;
DEFINE INDEX IF NOT EXISTS one_parent  ON parent_of FIELDS out UNIQUE;   -- at most one parent per task
DEFINE TABLE IF NOT EXISTS relates_to TYPE RELATION FROM task TO task ENFORCED SCHEMAFULL;
DEFINE INDEX IF NOT EXISTS relates_to_pair ON relates_to FIELDS in, out UNIQUE;
DEFINE TABLE IF NOT EXISTS duplicates TYPE RELATION FROM task TO task ENFORCED SCHEMAFULL;
DEFINE INDEX IF NOT EXISTS duplicates_pair ON duplicates FIELDS in, out UNIQUE;

-- agent:['mac', 'w-build-3']
DEFINE TABLE IF NOT EXISTS agent SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS kind          ON agent TYPE 'claude' | 'codex' | 'human';
DEFINE FIELD IF NOT EXISTS model         ON agent TYPE option<string>;
DEFINE FIELD IF NOT EXISTS rex_agent_run ON agent TYPE option<string>;
DEFINE FIELD IF NOT EXISTS first_seen    ON agent TYPE datetime;
DEFINE FIELD IF NOT EXISTS last_seen     ON agent TYPE datetime;
DEFINE FIELD IF NOT EXISTS retired_at    ON agent TYPE option<datetime>;

-- note: random id; declared before note_text, which would otherwise create it schemaless
DEFINE TABLE IF NOT EXISTS note SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS task       ON note TYPE record<task>;
DEFINE FIELD IF NOT EXISTS author     ON note TYPE string;   -- 'mac:w-build-3'
DEFINE FIELD IF NOT EXISTS kind       ON note TYPE 'progress' | 'finding' | 'question' | 'report';
DEFINE FIELD IF NOT EXISTS body       ON note TYPE string;
DEFINE FIELD IF NOT EXISTS created_at ON note TYPE datetime;
DEFINE FIELD IF NOT EXISTS task_rev   ON note TYPE u32;   -- its note_added event's place: the task's rev after this commit
DEFINE FIELD IF NOT EXISTS task_seq   ON note TYPE u16;   -- and that event's place among the commit's events about the task
DEFINE INDEX IF NOT EXISTS note_task  ON note FIELDS task, task_rev, task_seq UNIQUE;  -- a task's notes, in commit order

-- event: random id, append-only; the notifier tails task and event changes
DEFINE TABLE IF NOT EXISTS event SCHEMAFULL CHANGEFEED 30d;
DEFINE FIELD IF NOT EXISTS task     ON event TYPE option<record<task>>;  -- the task it concerns
DEFINE FIELD IF NOT EXISTS task_rev ON event TYPE option<u32>;  -- the task's rev after this commit; set exactly when task is
DEFINE FIELD IF NOT EXISTS task_seq ON event TYPE option<u16>;  -- the event's place among this commit's events about the task, from 0
DEFINE FIELD IF NOT EXISTS actor   ON event TYPE string;   -- 'mac:w-build-3', or musterd itself: 'reaper', 'admin'
DEFINE FIELD IF NOT EXISTS machine ON event TYPE string;   -- the machine whose token made the request; 'musterd', reserved, for events musterd makes itself (actor 'reaper' or 'admin')
DEFINE FIELD IF NOT EXISTS verb    ON event TYPE 'created' | 'edited' | 'claimed' | 'revived' | 'released' | 'expired' | 'closed' | 'blocked' | 'unblocked' | 'reopened' | 'deferred' | 'linked' | 'unlinked' | 'note_added';
DEFINE FIELD IF NOT EXISTS before  ON event TYPE option<object> FLEXIBLE;  -- the changed fields; never a claim token
DEFINE FIELD IF NOT EXISTS after   ON event TYPE option<object> FLEXIBLE;
DEFINE FIELD IF NOT EXISTS at      ON event TYPE datetime;  -- musterd's clock
DEFINE INDEX IF NOT EXISTS event_task ON event FIELDS task, task_rev, task_seq UNIQUE;  -- a task's history, in order
-- never updated; deleted only past the 365-day retention, by the archive job (docs/backup-and-recovery.md)
DEFINE EVENT IF NOT EXISTS append_only ON event
  WHEN $event = 'UPDATE' OR ($event = 'DELETE' AND $before.at > time::now() - 365d)
  THEN { THROW 'events are append-only' };

-- subscription:['mac:alancruz-ad', project:uwb], or [address, NONE] for every project
DEFINE TABLE IF NOT EXISTS subscription SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS address    ON subscription TYPE string;   -- 'mac:alancruz-ad'
DEFINE FIELD IF NOT EXISTS project    ON subscription TYPE option<record<project>>;  -- none: every project
DEFINE FIELD IF NOT EXISTS notices    ON subscription TYPE set<'ready' | 'blocked' | 'closed' | 'expired'>;
DEFINE FIELD IF NOT EXISTS expires_at ON subscription TYPE option<datetime>;

-- request:['mac:w-build-3', key]: idempotency records, kept 24 hours
DEFINE TABLE IF NOT EXISTS request SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS hash       ON request TYPE string ASSERT string::len($value) = 64;  -- SHA-256, hex
DEFINE FIELD IF NOT EXISTS response   ON request TYPE object;  -- as first sent
DEFINE FIELD IF NOT EXISTS response.status       ON request TYPE int ASSERT $value >= 100 AND $value <= 599;
DEFINE FIELD IF NOT EXISTS response.content_type ON request TYPE string;
DEFINE FIELD IF NOT EXISTS response.body         ON request TYPE bytes;
DEFINE FIELD IF NOT EXISTS created_at ON request TYPE datetime;
DEFINE INDEX IF NOT EXISTS request_age ON request FIELDS created_at;

-- counter:graph, bumped by every link change
DEFINE TABLE IF NOT EXISTS counter SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS n ON counter TYPE int DEFAULT 0;

-- schema_migration:1, one per migration applied, written by musterd admin migrate
DEFINE TABLE IF NOT EXISTS schema_migration SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS name       ON schema_migration TYPE string;   -- '0001_init'
DEFINE FIELD IF NOT EXISTS applied_at ON schema_migration TYPE datetime;

-- Full-text search: a FULLTEXT index takes exactly one field, so title and body get one
-- each, and search asks both: WHERE title @1@ $q OR body @2@ $q.
DEFINE ANALYZER IF NOT EXISTS words TOKENIZERS blank, class FILTERS lowercase, snowball(english);
DEFINE INDEX IF NOT EXISTS task_title ON task FIELDS title FULLTEXT ANALYZER words BM25;
DEFINE INDEX IF NOT EXISTS task_body  ON task FIELDS body  FULLTEXT ANALYZER words BM25;
DEFINE INDEX IF NOT EXISTS note_text  ON note FIELDS body  FULLTEXT ANALYZER words BM25;
