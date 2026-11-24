-- P0.6: the schema sketch from docs/data-model.md ("Schema sketch"), verbatim, at commit 520666d.
-- run.sh loads it first to reproduce the errors in docs/spikes/p0-6.md. Do not edit: the fixes are in schema.surql.

DEFINE NAMESPACE muster; USE NS muster; DEFINE DATABASE main; USE DB main;

DEFINE TABLE task SCHEMAFULL CHANGEFEED 30d;
DEFINE FIELD project     ON task TYPE record<project>;
DEFINE FIELD title       ON task TYPE string ASSERT string::len($value) >= 1 AND string::len($value) <= 200;
DEFINE FIELD body        ON task TYPE string DEFAULT '';
DEFINE FIELD kind        ON task TYPE 'task' | 'bug' | 'epic' | 'chore' | 'question' DEFAULT 'task';
DEFINE FIELD priority    ON task TYPE u8 ASSERT $value <= 4 DEFAULT 2;
DEFINE FIELD status      ON task TYPE 'open' | 'in_progress' | 'blocked' | 'closed' DEFAULT 'open';
DEFINE FIELD labels      ON task TYPE set<string> DEFAULT [];
DEFINE FIELD acceptance  ON task TYPE array<string> DEFAULT [];
DEFINE FIELD files       ON task TYPE array<string> DEFAULT [];
DEFINE FIELD claim       ON task TYPE option<object>;  -- the live claim
DEFINE FIELD claim.agent       ON task TYPE string;   -- 'mac:w-build-3'
DEFINE FIELD claim.token       ON task TYPE string ASSERT string::len($value) = 64;
DEFINE FIELD claim.epoch       ON task TYPE u32;
DEFINE FIELD claim.claimed_at  ON task TYPE datetime;
DEFINE FIELD claim.lease_until ON task TYPE datetime;
DEFINE FIELD last_claim  ON task TYPE option<object>;  -- the claim before, kept when it ends
DEFINE FIELD last_claim.agent  ON task TYPE string;
DEFINE FIELD last_claim.token  ON task TYPE string ASSERT string::len($value) = 64;
DEFINE FIELD last_claim.epoch  ON task TYPE u32;
DEFINE FIELD last_claim.ended  ON task TYPE 'expired' | 'released';
DEFINE FIELD claim_epoch ON task TYPE u32 DEFAULT 0;   -- incremented by every claim
DEFINE FIELD blocked     ON task TYPE option<object>;
DEFINE FIELD blocked.reason    ON task TYPE string;
DEFINE FIELD blocked.on        ON task TYPE 'person' | 'task' | 'external';
DEFINE FIELD blocked.since     ON task TYPE datetime;
DEFINE FIELD defer_until ON task TYPE option<datetime>;
DEFINE FIELD outcome     ON task TYPE option<'done' | 'wontfix' | 'duplicate' | 'superseded'>;
DEFINE FIELD report      ON task TYPE option<string>;
DEFINE FIELD rev         ON task TYPE u32 DEFAULT 1;    -- bumped by every write
DEFINE FIELD created_at  ON task TYPE datetime VALUE time::now() READONLY;
DEFINE FIELD updated_at  ON task TYPE datetime VALUE time::now();
DEFINE INDEX task_status ON task FIELDS project, status, priority;

DEFINE TABLE blocks TYPE RELATION FROM task TO task ENFORCED SCHEMAFULL;
DEFINE INDEX blocks_pair ON blocks FIELDS in, out UNIQUE;
DEFINE TABLE parent_of TYPE RELATION FROM task TO task ENFORCED SCHEMAFULL;
DEFINE INDEX parent_pair ON parent_of FIELDS in, out UNIQUE;
DEFINE INDEX one_parent  ON parent_of FIELDS out UNIQUE;   -- at most one parent per task
-- relates_to and duplicates follow the blocks pattern

DEFINE TABLE event SCHEMAFULL CHANGEFEED 30d;  -- the notifier tails task and event changes

DEFINE ANALYZER words TOKENIZERS blank, class FILTERS lowercase, snowball(english);
-- A FULLTEXT index takes exactly one field, so title and body get one each, and
-- search asks both: WHERE title @1@ $q OR body @2@ $q.
DEFINE INDEX task_title ON task FIELDS title FULLTEXT ANALYZER words BM25;
DEFINE INDEX task_body  ON task FIELDS body  FULLTEXT ANALYZER words BM25;
DEFINE INDEX note_text  ON note FIELDS body  FULLTEXT ANALYZER words BM25;
