-- migrations: named ALTER FIELD ... MIGRATE EXISTING ROWS, run in the scratch database migr, which
-- starts from schema.surql. Each "-- ==" line starts a new request. The errors are the point.
-- seed
USE NS muster; USE DB migr;
CREATE task:['uwb', 1] SET project = project:uwb, title = 'a', priority = 0, rev = 1;
CREATE task:['uwb', 2] SET project = project:uwb, title = 'b', priority = 1, rev = 2;
CREATE task:['uwb', 3] SET project = project:uwb, title = 'c', priority = 2, rev = 3;
CREATE task:['uwb', 4] SET project = project:uwb, title = 'd', priority = 3, rev = 4;
CREATE task:['uwb', 5] SET project = project:uwb, title = 'e', priority = 4, rev = 5;
UPDATE task:['uwb', 1] SET report = '  shipped  ';
UPDATE task:['uwb', 2] SET report = 'plain';
-- ==
-- A1: report is option<string>; string::trim can fail on NONE, so FALLBACK is required
-- show: report
USE NS muster; USE DB migr;
ALTER FIELD report ON task TYPE option<string> MIGRATE EXISTING ROWS AS report_trim USING string::trim($value);
INFO FOR TABLE task;
-- ==
-- A1 with FALLBACK NONE
-- show: report
USE NS muster; USE DB migr;
ALTER FIELD report ON task TYPE option<string> MIGRATE EXISTING ROWS AS report_trim USING string::trim($value) FALLBACK NONE;
SELECT id, report FROM task WHERE report != NONE ORDER BY id;
INFO FOR TABLE task;
-- ==
-- A1, three seconds later: has the background work finished?
-- pause: 3
-- show: report
USE NS muster; USE DB migr;
INFO FOR TABLE task;
-- ==
-- A2: the same name and transform, run again. Task 3 is written with spaces first: a run that
-- did anything would trim it.
-- show: report
USE NS muster; USE DB migr;
UPDATE task:['uwb', 3] SET report = '  written after the migration  ';
ALTER FIELD report ON task TYPE option<string> MIGRATE EXISTING ROWS AS report_trim USING string::trim($value) FALLBACK NONE;
SELECT id, report FROM task WHERE report != NONE ORDER BY id;
-- ==
-- A3: the same name with a different transform
USE NS muster; USE DB migr;
ALTER FIELD report ON task TYPE option<string> MIGRATE EXISTING ROWS AS report_trim USING string::uppercase($value) FALLBACK NONE;
-- ==
-- C1: a required field added to a table that has rows (compatibility level 4)
USE NS muster; USE DB migr;
DEFINE FIELD owner ON task TYPE string;
-- ==
-- C2: the same field as option<string>
USE NS muster; USE DB migr;
DEFINE FIELD owner ON task TYPE option<string>;
-- ==
-- B1: priority is read by the index task_status and by its own ASSERT ($value <= 4)
-- show: priority
USE NS muster; USE DB migr;
ALTER FIELD priority ON task TYPE int MIGRATE EXISTING ROWS AS priority_int USING $value;
-- ==
-- B1a: the ASSERT restated with the new TYPE; the index task_status still reads priority
-- show: priority
USE NS muster; USE DB migr;
ALTER FIELD priority ON task TYPE int ASSERT $value <= 4 MIGRATE EXISTING ROWS AS priority_int USING $value;
-- ==
-- B2 step 1 (documented): remove the index, in its own request
USE NS muster; USE DB migr;
REMOVE INDEX task_status ON task;
-- ==
-- B2 step 2, refused: the migration and the index define in one transaction
USE NS muster; USE DB migr;
BEGIN;
ALTER FIELD priority ON task TYPE int ASSERT $value <= 4 MIGRATE EXISTING ROWS AS priority_int_txn USING $value FALLBACK 2;
DEFINE INDEX task_status ON task FIELDS project, status, priority;
COMMIT;
-- ==
-- B3 step 2 without FALLBACK: refused, although the transform is $value
USE NS muster; USE DB migr;
ALTER FIELD priority ON task TYPE int ASSERT $value <= 4 MIGRATE EXISTING ROWS AS priority_int USING $value;
-- ==
-- B3 step 2 (documented): migrate, with the index removed
-- show: priority
USE NS muster; USE DB migr;
ALTER FIELD priority ON task TYPE int ASSERT $value <= 4 MIGRATE EXISTING ROWS AS priority_int USING $value FALLBACK 2;
SELECT id, priority FROM task ORDER BY id;
INFO FOR TABLE task;
-- ==
-- B3 step 3 (documented), in a later request: define the index again
USE NS muster; USE DB migr;
DEFINE INDEX task_status ON task FIELDS project, status, priority;
EXPLAIN SELECT id FROM task WHERE project = project:uwb AND status = 'open' ORDER BY priority;
-- ==
-- B4: the index defined again, then the applied migration run again with the same name
-- show: priority
USE NS muster; USE DB migr;
ALTER FIELD priority ON task TYPE int ASSERT $value <= 4 MIGRATE EXISTING ROWS AS priority_int USING $value FALLBACK 2;
-- ==
-- B5: the whole remove, migrate, define sequence run a second time, with the same name
-- show: priority
USE NS muster; USE DB migr;
REMOVE INDEX task_status ON task;
ALTER FIELD priority ON task TYPE int ASSERT $value <= 4 MIGRATE EXISTING ROWS AS priority_int USING $value FALLBACK 2;
-- ==
-- B5 step 3
USE NS muster; USE DB migr;
DEFINE INDEX task_status ON task FIELDS project, status, priority;
-- ==
-- bulk seed: 20,000 rows with padded text
USE NS muster; USE DB migr;
DEFINE TABLE bulk SCHEMAFULL;
DEFINE FIELD note ON bulk TYPE option<string>;
FOR $i IN 0..20000 { CREATE bulk SET note = '  x  '; };
-- ==
-- bulk: the migration, then the rows checked in the next request
-- show: note
USE NS muster; USE DB migr;
ALTER FIELD note ON bulk TYPE option<string> MIGRATE EXISTING ROWS AS note_trim USING string::trim($value) FALLBACK NONE;
-- ==
-- bulk: the state straight after the migration returned
-- show: note
USE NS muster; USE DB migr;
SELECT count() AS untrimmed FROM bulk WHERE note = '  x  ' GROUP ALL;
INFO FOR TABLE bulk;
-- ==
-- bulk: the same state, two seconds later
-- pause: 2
-- show: note
USE NS muster; USE DB migr;
SELECT count() AS untrimmed FROM bulk WHERE note = '  x  ' GROUP ALL;
INFO FOR TABLE bulk;
-- ==
-- bulk: the same state, ten seconds later
-- pause: 10
-- show: note
USE NS muster; USE DB migr;
SELECT count() AS untrimmed FROM bulk WHERE note = '  x  ' GROUP ALL;
SELECT count() AS trimmed FROM bulk WHERE note = 'x' GROUP ALL;
INFO FOR TABLE bulk;
-- ==
-- D: a full-text index whose analyzer does not exist: the index is committed, and the statement is an error
USE NS muster; USE DB migr;
DEFINE INDEX bulk_note_text ON bulk FIELDS note FULLTEXT ANALYZER nowhere BM25;
-- ==
-- D, next request: the index exists now, and the message says to look at it rather than run it again
USE NS muster; USE DB migr;
DEFINE INDEX bulk_note_text ON bulk FIELDS note FULLTEXT ANALYZER nowhere BM25;
INFO FOR INDEX bulk_note_text ON bulk;
-- ==
-- D2: the same on an empty table: the outcome differs from a table with rows, so check it
USE NS muster; USE DB migr;
DEFINE TABLE empty_t SCHEMAFULL;
DEFINE FIELD body ON empty_t TYPE string;
DEFINE INDEX empty_t_text ON empty_t FIELDS body FULLTEXT ANALYZER nowhere BM25;
-- ==
-- D2, next request
USE NS muster; USE DB migr;
INFO FOR INDEX empty_t_text ON empty_t;
