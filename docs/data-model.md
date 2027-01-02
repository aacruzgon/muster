# Data model

The main and support tables and four edge types are all `SCHEMAFULL` in one namespace (`muster`) and one `STRICT` database (`main`). The claim is a field on the task record, not a separate table: two agents racing for one task then race to write the same record, and SurrealDB lets only one of those commits through ([Concurrency](concurrency.md)).

| Table | Kind | Holds | Record id |
| --- | --- | --- | --- |
| `project` | normal | Name, key (which is also the task-id prefix), the repos that map to it (by `origin` remote, or by path on one machine), the next task number, the root epic of its roadmap ([below](#the-roadmap-migration)) | `project:uwb` |
| `task` | normal | Everything in F2, plus status, claim, last claim (and how it ended), claim epoch, deferral, outcome, report, its rank among its siblings ([below](#the-roadmap-migration)), revision | `task:['uwb', 17]`, shown as `uwb-17` |
| `agent` | normal | Machine, name, kind (claude, codex, agy, human, other: [below](#the-agy-kind)), model, the launcher that started it and its run there (`rex-agent` and its run, `muster run` and its own), the agent that orchestrates it ([below](#the-agent-orchestrator-migration)), last seen, its push target and its inbox's read position. The sketch's `rex_agent_run` gives way to `launcher` and `run` in a later migration ([below](#the-agents-migration)) | `agent:['mac', 'w-build-3']` |
| `note` | normal | A progress update, finding, question or report on one task (`--kind progress\|finding\|question\|report`), or what somebody wrote on its pull request (`comment`, `outside`: [below](#the-note-source-migration)): its task, author, kind, body, time and, if it has one, its source | random id |
| `event` | normal, append-only | One row per change: the task it concerns and the event's place in that task's history (`task_rev`, `task_seq`), actor, machine, verb, before and after (never a claim token), and `musterd`'s time | random id, which notices carry; commit order comes from the change feed |
| `background_change` | normal, `CHANGEFEED 30d` | Normal event mirrors, compact task-update progress and one project marker per import; no imported history or whole tasks | an event's mirror is `['event', at, id]`, by the event's time and id, and a task's pointer `['task', id]`; import markers use random ids |
| `background_legacy` | normal, indexed by original stamp | A finite compact copy of the retained event feed at migration 0011; reads enforce its original 30-day retention | original commit stamp |
| `procedure` | normal, never changed | One version of a project's procedure: its definition, who defined it and when ([below](#the-procedures-migration)) | `procedure:['muster', 'pr', 3]` |
| `blocks` | edge, task → task | "in" must close before "out" is ready | random id, unique pair |
| `parent_of` | edge, task → task | Epic to subtask; a task has at most one parent | random id, unique pair |
| `relates_to` | edge, task → task | Informational link | random id, unique pair |
| `duplicates` | edge, task → task | "in" duplicates "out"; closing one as duplicate points here | random id, unique pair |

**A repository maps to one project.** A project's `repos` hold remotes (`by: remote`, with a `url`, which is a `muster_core::RepoRemote`: text that isn't a remote URL, with no host, no path or a space in it, is refused before it is stored, [CLI and API](cli-and-api.md#commands) lists the forms) and paths (`by: path`, with a `machine` and a `path`). A remote is in at most one project, and so is a path on one machine, so a repository has one project and the CLI's lookup has one answer. Two remotes are one when they differ only in the transport, the user, the port, a trailing `/` or `.git`, or case: the host always ignores case, and the path only on `github.com`, `gitlab.com`, `codeberg.org` and `bitbucket.org`, since any other host may be case-sensitive and `Org/Repo` and `org/repo` are two repositories there. A path is compared as it is, on the same machine. `map_repo` refuses a repository another project maps (`StoreError::RepoMapped`, which names that project; exit 1) in the same transaction that would write it, and mapping what the project holds already changes nothing. `repos` is an array of objects, which no unique index covers, so the check is the store's, and each store implements the rule: `MemStore` (T0) and SurrealDB's (S6). Two mappings of one repository to two projects write two different project records, so each `map_repo` that adds a mapping also bumps `counter:repos`, and of two that overlap one conflicts and its retry sees the other's mapping ([Concurrency](concurrency.md#write-skew-and-how-each-rule-avoids-it)).

The edge tables are named for the link kinds, and the CLI and API spell the kinds the same way: `blocks`, `parent_of`, `relates_to`, `duplicates`.

Two more main tables carry notices ([Notices](notices.md)):

- `subscription` records which agent is told about which changes: the agent that made it (the caller of `muster watch`, such as `mac:orch-ad`), a project, the notices it wants (`ready`, `blocked`, `closed`, `expired`, `claimed`, `health`, `step`, `decision`, `comment`, and `plan` once it is built), and an expiry. Its record id is `[agent, project]`, with `NONE` for every project, so an agent has one subscription per project: a `UNIQUE` index over an optional field doesn't stop two rows whose project is `NONE` ([checked on 4.0.1](spikes/gate-0-schema.md)). The holder of a claim needs no subscription: its notices follow the claim.
- `notice` is the inboxes: one row per notice to one agent, holding the recipient, the kind, the task (none for `health`), the event it came from (none for `lease_expiring`, for a `ready` found when a deferral ended or by the scan at a start with no cursor, and for `health`) and when it was created; a `health` notice also holds its check, its level, the level it left and the check's detail, and a `step`, `decision`, `answered` or `sent_back` holds what it says (`detail`). Its record id is `[agent, number]`, so one agent's inbox is one key range, read in number order; the numbers come from `counter:notices`. The notifier's write alone adds rows, the reaper's `lease_expiring` scan and the health timer's notices going through it, and the reaper's cleanup deletes rows older than 30 days (R4 adds that to the cleanup).

The notice kinds are one set, which grows in `/v1` ([Versioning](versioning.md#cli-and-server-compatibility)): to the holder `lease_expiring`, `taken_back`, `expired`, `note_added` and `sent_back`, and `step` for a `check` step that passed; to subscribers `ready`, `blocked`, `closed`, `expired` and `claimed`, and `step`, `decision`, `comment` and `health`, the last with no task, to subscribers that name them; a `decision` to a named agent goes to that agent, and `answered` to the agent that asked ([Notices](notices.md#notice-kinds)). An agent's push target is `rex` or `webhook:<name>`, or none.

Five support tables hold no task data:

- `request`: idempotency records, one per agent and key (`request:[agent, key]`), holding a hash of the request's method, path, query, agent and body and the response first sent (status, content type, body), kept 24 hours ([Concurrency](concurrency.md)). A claim's stored response holds its token, in plaintext, as `task.claim.token` does, so a claimer whose answer was lost asks again with the same key and gets the token back ([Testing](testing.md#the-concurrency-tests-in-detail));
- `counter`: `counter:graph`, which an import that leaves out a crossing link bumps, so that two such imports conflict ([Concurrency](concurrency.md#why-the-walks-locks-are-enough); its comment in the sketch below is migration `0001`'s, from when every link change bumped it), the repository-mapping counter, `counter:repos`, which every `map_repo` that adds a mapping bumps ([Concurrency](concurrency.md#write-skew-and-how-each-rule-avoids-it)), and `counter:notices`, the next notice number, which only the notifier bumps, so it never conflicts;
- `schema_migration`: the migrations applied, with their times;
- `machine_sample`: what each machine reports about its load, kept six hours ([below](#machine-samples));
- `event_archive`: what the `append_only` guard reads of the event archive's delete ([Database guards](#database-guards)): its cut-off, `event_archive:run`, and for each task, `event_archive:[project, number]`, which of its events stay. The archive writes and removes them in the delete's own transaction, so the table is always empty.

Machine tokens aren't in the database: their hashes are in a file in `musterd`'s state directory, `~/.local/state/musterd/machine-tokens.toml` ([Security](security.md#who-can-reach-what)).

A task's record id is the array `[project, number]`. A project's tasks are then one contiguous key range, `task:['uwb', NONE]..=['uwb', ..]`, which makes `ready` for one project a range scan ([spike P0.1](spikes/p0-1.md): exactly uwb's 10,000 of 50,000 tasks, as a `RecordIdScan`; prefixes such as `uw` and `uwb1` stay out). Three rules keep the ids sound:

- **A range scan has no order.** P0.1's plain range returned the right rows in an order that changed between runs, up to 2,220 of 10,000 positions out of place. Every read that needs id order says `ORDER BY id`, which sorts the numbers numerically (9 < 10 < 17 < 100), and the store never relies on the order of a scan that doesn't page. These reads are the exception: a page of `list` in one project reads the project's range from its cursor, `task:['uwb', 100]>..['uwb', ..]`, with a `LIMIT` and no `ORDER BY`, since with `ORDER BY id` SurrealDB 4.0.1 sorts the rest of the project for every page; and a page of the export's tasks reads on from the last task it sent, across projects, `task:['uwb', 100]>..`, the same way ([#392](https://github.com/aacruzgon/muster/issues/392)). 4.0.1 returns a scan in key order when the statement pages, and P0.1's scans didn't page ([Testing](testing.md#the-store-tests-in-detail), "A project's page is read in key order"). A page of `show`'s notes is ordered by the note's place in its task's history, `task_rev, task_seq`, without `id` after it: `note_task` is `UNIQUE` on the task and those two, so `id` never breaks a tie, and with it 4.0.1 sorts every note from the cursor for each page instead of reading the index in order ([#463](https://github.com/aacruzgon/muster/issues/463)). And `musterd admin verify` reads its tasks, runs, definitions and `placed` events as the export reads its tasks, from the last record on with a `LIMIT` and no `ORDER BY` ([Backup](backup-and-recovery.md#what-catches-a-torn-export)). `show` reads a task's edges as a projection of its one row, with no `ORDER BY`, and the store sorts them by kind, `from` and `to`.
- **Ids are never reused or forged.** No task is ever deleted: there is no delete command, `muster-store` has no delete path, and the schema refuses one ([Database guards](#database-guards)), because a `DELETE` frees the id for the next `CREATE`. Tasks are written with `CREATE`, which refuses an existing id, never with `UPSERT`, which overwrites one. The number is always an integer: `['uwb', 17]`, `['uwb', '17']` and `['uwb', 17.0]` are three records, all inside uwb's range. `next_number` is therefore `int`, not `u32`: a `u32` value makes the id `['uwb', 1u32]`, which a later `task:['uwb', 1]` doesn't find ([Gate 0's check of the sketch](spikes/gate-0-schema.md)). `TaskNumber` is a `NonZeroU32` in Rust, so the store can't build a string or a float part, and `import` follows the same rules. A `TYPE` on `id` can't replace this rule: `TYPE [string, int]` refuses a string part but stores `17.0` and `2u32` ([review N7](reviews/surrealdb-docs.md#notes)).
- **The number and the create commit together.** Numbers come from `project.next_number`, the next number to issue: the create reads it, issues that value, increments it and creates the task, all in one query sent as one request (one `BEGIN` … `COMMIT`). Sent statement by statement, P0.1's increment stuck after a failed create; in one query both roll back. Two creates in one project both write the project record, so one conflicts and retries ([Concurrency](concurrency.md)).

Ids stay short and readable (`uwb-17`), which matters because agents quote them in messages and commits. Beads needs hash ids only because it merges copies; with one database there is nothing to merge.

**Schema sketch.** The real file is `schema/migrations/0001_init.surql` ([Versioning](versioning.md)), built from this sketch, which declares the thirteen tables of the first schema; the fourteenth, `event_archive`, comes with B3's `0003_event_archive.surql` ([Database guards](#database-guards)), and the fifteenth, `notice`, with the [notices migration](#the-notices-migration). Its first line is setup's, not the migration's: `musterd admin define-users` runs it as root ([Security](security.md#surrealdb-credentials)), since `muster_admin`, which applies migrations, is a database-level user. The database is **`STRICT`**: a resource that hasn't been defined can't be used, so a misspelled table in a write, a `DEFINE INDEX` or a `RELATE` is refused (`The table 'tsak' does not exist`) instead of silently creating a schemaless table, as P0.2 and P0.6 saw ([review Q2](reviews/surrealdb-docs.md#q2-a-strict-database)). A `STRICT` database is exported with a `DEFINE DATABASE OVERWRITE ... STRICT` line, which a restore imports as root ([Backup](backup-and-recovery.md#restore)). Every `DEFINE` is `IF NOT EXISTS`, so the file can run twice. It was loaded into SurrealDB 4.0.1 at Gate 0, twice, with no error, and every table came out `SCHEMAFULL` ([the check](spikes/gate-0-schema.md)); [spike P0.6](spikes/p0-6.md) had loaded the earlier sketch and found its gaps (no `event` fields, `note`, `relates_to` and `duplicates` created schemaless, six tables undeclared, no second run). A `SCHEMAFULL` table refuses keys that aren't declared, inside objects too, so every object field has typed sub-fields. The exception is `event.before` and `event.after`, task snapshots whose keys vary, which are `FLEXIBLE`.

```sql
DEFINE NAMESPACE IF NOT EXISTS muster; USE NS muster; DEFINE DATABASE IF NOT EXISTS main STRICT; USE DB main;  -- setup's, as root; not in 0001_init.surql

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

-- subscription:['mac:orch-ad', project:uwb], or [address, NONE] for every project
DEFINE TABLE IF NOT EXISTS subscription SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS address    ON subscription TYPE string;   -- 'mac:orch-ad'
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
```

**Rules the schema can't express**, which the server (`musterd`) enforces in the same transaction as the write:

- No cycles in `blocks` or `parent_of`, and no edge from a task to itself. Before relating `a->b`, check that `b` doesn't already reach `a`; the global link counter makes concurrent link changes run one at a time ([Concurrency](concurrency.md)). `create --blocks` and `--parent`, and `import`, add their edges under the same rules.
- Status and claim move together: `in_progress` has a claim, every other status has none, and every claim increments `claim_epoch`. In Rust the status and its data are one type (`TaskState`), so a task that breaks this can't be built.
- Whenever a claim ends, it moves to `last_claim` with how it ended: `expired` when the reaper or `musterd admin expire-all` ends it or a claim takes it over, `released` when its holder releases, closes or blocks the task, or `--force` ends it. A block or close of a task nobody holds, or the holder's release of a claim the reaper already ended, marks an expired `last_claim` as `released`, so the reaped holder's token is dead from then on. A revive empties `last_claim`, since that record is the live claim again. Only an expired claim can be revived ([Concurrency](concurrency.md#leases)). The core decides `last_claim` for every transition: `decide_claim`, `decide_renewal`, `decide_expiry` (the reaper), `decide_expire_all` (`musterd admin expire-all`) and `decide_holder_action` return the new value with their decision, and the store writes it as given, holding no rule of its own. A lease extended leaves it as it is.
- Epics are never ready: `ready` and a claim with no id skip kind `epic`, and epics are closed by hand ([Lifecycle](lifecycle.md)).
- A blocker counts as cleared only when its status is `closed`, whatever the outcome. A blocker closed as `wontfix` or `superseded` unblocks its dependants too; whoever closes it must re-link or block a dependant that can't go ahead without it.
- Agents are created on their first request, as `[machine, name]` with the kind and model the request names. `last_seen` is updated at most once a minute. An agent with no request for 30 days is marked retired, and its row stays so the history still resolves. A passive read (`Muster-Agent-Passive`, a `GET` only) neither creates nor refreshes the record ([CLI and API](cli-and-api.md#the-http-api)). `GET /v1/agents` lists the records, every machine's, those not retired unless asked, with the tasks each holds, which come from the tasks' claims, not from the agent's row; never its push target or read position.
- **Notices are written once, in number order.** The notifier writes a batch's notices in one transaction that takes their numbers from `counter:notices` and bumps it, and writes a notice only if no row has its recipient, kind, task (none for `health`) and source already, which `notice_once` enforces where there is a task, so a change the overlap re-reads, a batch a restart repeats, or a retried `health` write adds nothing. A recipient that is both the holder and a subscriber gets one row. Nothing else writes `notice` but the reaper's cleanup, which deletes rows older than 30 days, as it deletes `request` rows after 24 hours. When the notifier starts with no cursor (the first start, after a restore, or whenever the cursor file is otherwise lost) it raises `counter:notices` to `musterd`'s clock in Unix milliseconds, so a number issued before the loss is never issued again ([Notices](notices.md#delivery-guarantees)); then it writes a `ready` notice for each ready `open` task to its subscribers that name `ready`, with the task's `rev` as the source ([Notices](notices.md#the-ready-scan-at-a-start-with-no-cursor)).
- **The read position only moves forward.** `inbox_read` changes only through the inbox's advance (`POST /v1/inbox/read`), which sets it to the number given if that is higher, and refuses a number no notice has had yet, at or beyond `counter:notices` (exit 1). An agent's push target changes only through `muster push`, as that agent.
- Events are written only, never updated, and the schema refuses an update ([Database guards](#database-guards)). Events older than 365 days are moved to a dated, encrypted archive export and deleted by a monthly job, which keeps each task's newest event, and its newest record of its status, its procedure run, its decisions and its place in the plan, whatever their age ([Backup](backup-and-recovery.md#event-retention)); nothing else deletes them, and the schema refuses any other delete. Renewals that extend a live lease don't write events: they would be most of the table and say nothing a claim and its expiry don't. A renewal that revives an expired claim writes a `revived` event, since the status changes. `before` and `after` never carry a claim token.
- **An empty field in `before` or `after` is `NULL`, never `NONE`.** A changed field that became empty is stored as `NULL`: `NONE` inside an object drops the key, so `{"defer_until": null}` would read back as `{}` (confirmed on 4.0.1, nested objects too). JSON `null` is stored as `NULL`, through the SDK's `SurrealValue` for `serde_json::Value`, so the store builds `before` and `after` as one `serde_json::Value`, serialised from the core types, and binds it whole. An `Option` bound as a field (`{ defer_until: $x }`), or a derived `SurrealValue` struct with `Option` fields, stores `NONE` and drops the key.
- Event order is commit order, taken from SurrealDB's change feed (`CHANGEFEED 30d` on `task` and `event`; the database keeps one feed, and its longest table duration applies to all, so a later table with a longer one would lengthen both: [review N17](reviews/surrealdb-docs.md#notes)), not from event ids, which don't follow commit order. A commit's versionstamp gives its place in that order (P0.4), though a commit can become visible after a later one, which the notifier allows for ([ADR 0004](decisions/0004-notifications-from-the-change-feed.md)). Within one task, events carry their own order, since they have no versionstamp and two events of one commit share `at`: every commit that records an event about a task writes the task and bumps its `rev` (`add_note` included), and each event stores the task's new revision as `task_rev`, with `task_seq` numbering that commit's events about the task from 0 (a reopen and the note its reason becomes are 0 and 1). Two commits that write one task conflict, so revisions never tie, and a task's history is read through the `event_task` index, `ORDER BY task_rev, task_seq` (`muster_core::HistoryPosition`). The index is `UNIQUE`, so two events can't claim one place.
- Notes are in commit order too, by the same place: every note is written with its `note_added` event, and stores that event's `task_rev` and `task_seq`. A task's notes are read through the `note_task` index, `ORDER BY task_rev, task_seq, id`, never by `created_at`, which `musterd`'s clock sets and which ties under a stopped clock, ties for two notes of one commit, and runs backwards when the clock steps back. That index is `UNIQUE` too.
- **A note's `source` is written once on a task.** `add_note` with a source that a note of the task has already writes nothing, no event and no `rev`, and answers with that note. It looks for it in the write's own transaction, and every note writes its task's record, so of two writes of one source at once one conflicts and its retry finds the other's. [`note_source`](#the-note-source-migration) holds the same rule in the database. An import refuses a file with two notes of one source on a task, which no export holds.
- **Whose clock.** Every timestamp that matters is `musterd`'s ([rust-style rule 8](development/rust-style.md#types)), with two exceptions, both the database's (`VALUE time::now()` above): a task's `created_at` and `updated_at`, set by SurrealDB on each write of the record, and a project's `created_at`, set when it is created. A restore keeps them as exported ([Backup](backup-and-recovery.md#restore)). `MemStore`'s clock stands in for SurrealDB's. Both clocks are the one PC's, so they agree.
- **A record that breaks a rule is a bug, reported loudly.** The store decodes a task row into `muster_core::TaskRecord`, the flat record above, and converts it to a `Task`. A row that doesn't decode (a title of only spaces, an agent id that doesn't parse: the schema takes both) is `StoreError::Unavailable`; one that decodes and breaks an invariant (`in_progress` with no claim) is `StoreError::Invariant`, exit 9. Reads and writes answer alike. `ready` alone skips and logs such a record, so one can't hide the rest of the work (the `Store` trait's "Records that break a rule").
- The schema's `ENFORCED` edges refuse an edge to a missing task, but not an edge from a task to itself, and the schema accepts a task whose status and claim disagree (P0.6, and Gate 0's load). Those rules, above, are the core's alone.

## The task status index

Migration `0002_task_status_first.surql` adds `task_status_first`, and `0008_task_status_order.surql` redefines it on `(status, priority, created_at)`, `ready`'s order within a status, with the record id after them as the index's own last key. Without a project filter, `ready` and `claim --next` read a page from a cursor, the priority, `created_at` and id of the last candidate of the page before ([#353](https://github.com/aacruzgon/muster/issues/353)). What follows it in a live status, `open` or `in_progress`, is two ranges of the index: the rest of the cursor's priority (`priority = $after_priority AND created_at >= $after_created_at`, past the cursor's id) and the priorities after it (`priority > $after_priority`). Each of the four is read on its own, `ORDER BY priority, created_at, id LIMIT $page`, and they are merged as the query's `FROM` targets, then the same order and `LIMIT $page` (not with `array::concat`, whose output 4.0.1 refuses past 1 MiB). SurrealDB 4.0.1 then seeks each range, reads it in the index's order and stops after `$page` rows that pass the filter, with no `Sort`, so a page costs the same however far in it is, where one query over `status IN ['open', 'in_progress']` read and sorted every live task of every project: 17 ms against 132 ms for `ready` and 2.6 ms against 116 ms for a claim's page, at N4's scale ([record](spikes/ready-everywhere.md)). No query read the old definition's `project` column. The reaper and `expire-all` read its `in_progress` prefix, with the reaper also filtering by lease expiry. With a project filter, `ready` and `claim --next` use `((project = $project AND status = 'open') OR (project = $project AND status = 'in_progress'))`. The grouped equality pairs give a `UnionIndexScan` on `task_status` at `[project, 'open']` and `[project, 'in_progress']`, so the queries read only the project's live tasks. Using `status IN [...]` or factoring `project = $project` out of the `OR` makes the planner read the project's full history. [Gate 1 latency record](spikes/gate-1-latency.md#where-readys-time-goes-now) `ready` reads a page in two queries in one snapshot: its candidates' ids, by the ranges above or the project's, then by id (`FROM $ids`) what it judges each by. SurrealDB 4.0.1 keeps a compiled statement only if its variables are its source and it has no `ORDER BY`, filter, subquery or `IF` block, so the second query, which is most of the text, is compiled once and the first on every call; the store puts the second's rows in the ids' order. A claim reads one query.

`task_status` on `(project, status, priority)` also scopes `tasks` to one project. A project's full-text hits are scoped by it or by [`task_run`](#the-procedures-migration), as the planner chooses: both start with the project and hold every task, with a run or without. Within a project, `tasks`' optional status predicate is `array::len($statuses) = 0 OR status IN $statuses`, and in 4.0.1 it scans the project's tasks even when a status list is given. Across projects, that `OR` would scan the whole task table ([#237](https://github.com/aacruzgon/muster/issues/237)), so `tasks` with a status list runs one `status = $status` query per status, each seeking `task_status_first`, and merges the rows by id; without one it reads the whole table.

## The background change feed

Migration `0011_background_change` adds `background_change` with `CHANGEFEED 30d`. A schema event mirrors each normal event, including its original id, in the same transaction. The mirror therefore has the original commit's versionstamp and event order. Imported events are omitted; the import transaction instead writes one marker naming its new projects. The notifier advances past the marker without notices. The search keeper builds its index again for a marker stamped after its build began, reading each project's text in bounded pages ([Search index](search-index.md)). The public stream continues to read `task` and `event`, including all imported history.

A task update also writes a small progress record containing its id, revision and lease end, so a lease renewal with no event still advances the cursor and lag accounting. Imported task creations write no such pointers. A mirror is kept 30 days, as long as the change feed holds what it recorded: `musterd`'s hourly cleanup deletes the mirrors of older events (`muster_store::FEED_COPY_RETENTION`, [#620](https://github.com/aacruzgon/muster/issues/620)), up to 500 or 8 MiB of them in a transaction, a larger one alone. It finds them by the time in their ids ([below](#the-mirrors-by-time-migration)) and reads no younger one. SurrealDB reads a mirror whole for its size and age, so the cleanup reads at most 16 in a transaction, and one after large ones. The deletes lose no reader anything, since readers read the change feed and never the mirrors, and leave the events themselves for their 365 days. One still there when its event is archived is removed in that transaction. Each such delete reaches the feed's readers as a commit with no entry. Import markers remain with their projects. Readers keep their own paging and use the same overlap rule as the original feed. A migration marker records the original stamp just past the migrated prefix, independently of the clock at migration: an existing cursor before the new feed reads the migrated prefix, then advances through the migration boundary even on an idle server. Old events are neither re-stamped nor replayed as new commits.

The runner copies retained legacy event commits into `background_legacy`, keeping their original stamps and event ids and replacing old imports with project markers. It reads one old commit at a time in the offline admin process; the server never reads the original legacy import. `INSERT IGNORE` makes a resumed copy idempotent. Prefix reads are paged under the same byte budget and filtered by the database clock to the original 30-day retention. This finite migration snapshot remains on disk after it expires, but is no longer read. A database whose original history was empty needs no prefix read. The saved prefix boundary remains available after change-feed garbage collection.

## The notices migration

The notices of [ADR 0006](decisions/0006-notices-inbox-and-push-adapters.md) come in `0004_notices.surql`, which R4 writes by [Versioning's rules](versioning.md#schema-migrations) ([Roadmap](roadmap.md#phase-3-rex-agent-integration)). Here are the definitions it leaves.

```sql
-- agent: its push target and its inbox's read position
DEFINE FIELD IF NOT EXISTS push       ON agent TYPE option<string>  -- 'rex' or 'webhook:<name>'; none: inbox only
  ASSERT $value = NONE OR $value = 'rex' OR string::starts_with($value, 'webhook:');
DEFINE FIELD IF NOT EXISTS inbox_read ON agent TYPE int DEFAULT 0;  -- the number of the last notice it read; only moves forward

-- subscription:['mac:orch-ad', project:uwb], or [agent, NONE] for every project; address gives way to agent
DEFINE FIELD IF NOT EXISTS agent      ON subscription TYPE string;  -- 'mac:orch-ad', the agent that subscribed
DEFINE FIELD IF NOT EXISTS notices    ON subscription TYPE set<'ready' | 'blocked' | 'closed' | 'expired' | 'claimed' | 'health'>;

-- notice:['mac:w-build-3', 1843]: one agent's inbox is one key range, in number order; kept 30 days
DEFINE TABLE IF NOT EXISTS notice SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS agent      ON notice TYPE string;   -- the recipient, 'mac:w-build-3'
DEFINE FIELD IF NOT EXISTS kind       ON notice TYPE 'lease_expiring' | 'taken_back' | 'expired' | 'note_added' | 'ready' | 'blocked' | 'closed' | 'claimed' | 'health';
DEFINE FIELD IF NOT EXISTS task       ON notice TYPE option<record<task>>;  -- none only for health
DEFINE FIELD IF NOT EXISTS event      ON notice TYPE option<record<event>>;  -- the event it came from; none for lease_expiring, a deferral's or a no-cursor start's ready, and health
DEFINE FIELD IF NOT EXISTS source     ON notice TYPE string;   -- the event's id; for lease_expiring the lease_until it warns of; for a deferral's ready the deferral's end; for a no-cursor start's ready the task's rev; for health the check and the pass's instant
DEFINE FIELD IF NOT EXISTS health        ON notice TYPE option<object>;  -- health only
DEFINE FIELD IF NOT EXISTS health.check  ON notice TYPE string;   -- a DoctorCheck, 'notifier_lag'
DEFINE FIELD IF NOT EXISTS health.level  ON notice TYPE 'ok' | 'warn' | 'fail';
DEFINE FIELD IF NOT EXISTS health.was    ON notice TYPE 'ok' | 'warn' | 'fail';
DEFINE FIELD IF NOT EXISTS health.detail ON notice TYPE string;
DEFINE FIELD IF NOT EXISTS created_at ON notice TYPE datetime; -- musterd's clock
DEFINE FIELD IF NOT EXISTS push_pending ON notice TYPE bool DEFAULT false;  -- owed a push: set when written for an agent with a push target, cleared once pushed or filtered out
DEFINE FIELD IF NOT EXISTS push_tries   ON notice TYPE int DEFAULT 0;       -- pushes of it that failed, timed out or were paused
DEFINE FIELD IF NOT EXISTS push_gave_up ON notice TYPE option<datetime>;    -- when the notifier gave its push up: after 5 tries, or 24 hours after it was made
DEFINE INDEX IF NOT EXISTS notice_once ON notice FIELDS agent, kind, task, source UNIQUE;  -- a repeated read writes no second notice
DEFINE INDEX IF NOT EXISTS notice_age  ON notice FIELDS created_at;
DEFINE INDEX IF NOT EXISTS notice_push ON notice FIELDS push_pending;     -- the pushes a starting notifier retries
DEFINE INDEX IF NOT EXISTS notice_gave_up ON notice FIELDS push_gave_up;  -- muster doctor's pending_pushes

-- counter:notices, the next notice number; bumped only by the notifier
```

- `inbox_read` is a new required field on a table with rows, so the migration says what existing agents hold (0, with `MIGRATE EXISTING ROWS`), as Versioning requires.
- A subscription's `address` is removed and `agent` takes its place, holding the same agent id; `notices` widens to take `claimed`. The record id keeps its shape, `[agent id, project]`, so an existing subscription keeps its id and its `agent` is its old `address`. The migration copies each row's `address` into `agent` and then unsets `address` on every row, not only its definition: whether 4.0.1's `REMOVE FIELD` clears the stored values is unchecked, and a row that still held an undeclared field would make a later export fail to import, which refuses undeclared fields ([Backup](backup-and-recovery.md#restore)). Checked on 4.0.1 with rows in the table (`musterd` has served `subscribe` since D2, so the PC's database may hold some): every subscription keeps its id, its `agent` is its old `address`, and no row holds `address` afterwards (`muster-store`'s `the_notices_migration_keeps_subscriptions_and_agents`).
- **A `health` notice has no task**, so `task` is optional, and `notice_once` doesn't hold for it: a `UNIQUE` index doesn't stop two rows whose field is `NONE` ([checked on 4.0.1](spikes/gate-0-schema.md)). The notifier's write looks for the repeat itself, through the same index, so the health timer's retry of a write that did commit adds nothing ([Notices](notices.md#health-notices)). `health` is set exactly when the kind is `health`, which the notifier's write keeps.
- **A push is owed until it ends** ([Notices](notices.md#push-adapters)): the notifier writes `push_pending` with the notice, in the same transaction, from whether the recipient has a push target then, and settles it after the push. A crash between the write and the push leaves it set, and the next start pushes it again, as the notifier's retry pushes again one that failed while it runs, which is what makes `rex` push at least once ([Delivery guarantees](notices.md#delivery-guarantees)).
- The new kinds are values the growing sets already allow for ([Versioning](versioning.md#cli-and-server-compatibility)); `notice` has no change feed of its own, since the notifier writes it and nothing reads its changes.

## The agents migration

An agent's record names Rex in the sketch: `rex_agent_run`, and a kind that is `claude`, `codex` or `human`. Before `/v1` ships at Gate 3, K12 makes both neutral ([Roadmap](roadmap.md#phase-3-rex-agent-integration), [ADR 0007](decisions/0007-muster-outside-this-setup.md)): an agent records the **launcher** that started it and its **run** there, whichever launcher that is, and its kind may be `other`, for an agent that is none of the three. It comes as the migration after the notices', `0005_agents.surql`, by [Versioning's rules](versioning.md#schema-migrations), since the sketch stays `0001_init.surql`. What it leaves, written as definitions:

```sql
-- agent: what runs behind the id, and what started it
DEFINE FIELD OVERWRITE kind     ON agent TYPE 'claude' | 'codex' | 'human' | 'other';
DEFINE FIELD IF NOT EXISTS launcher ON agent TYPE option<string>;  -- 'rex-agent', 'muster-run', or another launcher's own name
DEFINE FIELD IF NOT EXISTS run      ON agent TYPE option<string>;  -- the launcher's id for the run, such as a rex-agent run's name
```

- The migration sets `launcher = 'rex-agent'` and copies `rex_agent_run` into `run` on each row that has one, then unsets `rex_agent_run` on every row and removes its definition, as the notices migration does for a subscription's `address`, and for the same reason: a row that still held an undeclared field would make a later export fail to import.
- `kind` only widens, so every stored value still fits, and 4.0's compatibility level asks for no named migration: checked on 4.0.1 with rows in the table, the `ALTER` starts a check of the stored kinds, which finishes with no failure and lists `kind` as guaranteed.
- Stored kinds are left as they are. An agent recorded as `human` because it sent no kind, as every named agent was before K12, is recorded as `other`, or as the kind its launcher now sends, at its next request after `last_seen`'s minute.
- An agent's kind is sent in a request header, and `GET /v1/agents` shows it, so it is one of `/v1`'s growing sets in responses; a request still takes only the kinds the server knows ([Versioning](versioning.md#cli-and-server-compatibility)).

## The agy kind

An Antigravity (`agy`) worker was recorded as `other`, since the kinds were `claude`, `codex`, `human` and `other`. `0006_agy.surql` adds `agy` ([GitHub #205](https://github.com/aacruzgon/muster/issues/205)):

```sql
ALTER FIELD kind ON agent TYPE 'claude' | 'codex' | 'agy' | 'human' | 'other';
```

- `kind` only widens, as in the agents migration, so it needs no named migration: checked on 4.0.1 with a row of every kind, each keeps its kind, the `ALTER`'s check passes and lists `kind` as guaranteed, and the file runs twice (`muster-store`'s `the_agy_migration_widens_the_kind_and_keeps_every_row`).
- A worker recorded as `other` stays so until its next request after `last_seen`'s minute that sends `agy`. A server older than this migration refuses `Muster-Agent-Kind: agy` as a malformed header (422, exit 1), and a CLI older than it refuses `MUSTER_AGENT_KIND=agy` before sending, so a launcher sends `agy` only once it has seen both take it ([rex-agent integration](rex-agent-integration.md#notifications)).

## Machine samples

A machine where agents work reports its load once a minute (`muster host report`, [CLI and API](cli-and-api.md#machines); [GitHub #227](https://github.com/aacruzgon/muster/issues/227)), and `0007_machines.surql` adds the table that keeps it: `machine_sample:[machine, at]`, so one machine's samples are one key range in time order, and every machine's read in id order is by machine, then time. `machine` is the caller's token's, and `at` is `musterd`'s clock when the sample arrived; two at the same instant from one machine are one sample, the later write's.

```sql
DEFINE TABLE machine_sample SCHEMAFULL;
DEFINE FIELD machine ON machine_sample TYPE string;
DEFINE FIELD at      ON machine_sample TYPE datetime;
DEFINE FIELD cpus    ON machine_sample TYPE int ASSERT $value >= 1;
DEFINE FIELD load    ON machine_sample TYPE float ASSERT $value >= 0;
DEFINE FIELD cpu_pressure ON machine_sample TYPE option<float>;   -- percent, Linux only
-- memory_total_mib, memory_available_mib, swap_*_mib, disk_*_mib: int, 0 or more;
-- memory_pressure: option<float>; memory_level: option<'normal' | 'warn' | 'critical'>;
-- gpus: array<object> of busy_percent, memory_used_mib, memory_total_mib
DEFINE INDEX machine_sample_age ON machine_sample FIELDS at;
```

- Numbers only: no field holds a process name, a command line or any text but the machine's name and the macOS level.
- Kept six hours (`muster_core::MachineSample::RETENTION`): the cleanup deletes older samples by `machine_sample_age`, beside the `request` rows and notices, and `GET /v1/machines` lists none older. One a minute from each machine is 360 rows a machine, a few hundred kilobytes. `musterd` keeps at most one every 30 seconds per machine (`MachineSample::MIN_GAP`), so a machine that reports in a loop holds at most 840 rows between cleanups.
- A new table only, so it needs no named migration, and the file runs twice cleanly (checked on 4.0.1). An int written to a float field is stored as a float. A figure the machine didn't report is absent, `NONE`; the schema refuses a JSON `null`.
- No change feed: nothing reads its changes.

## The procedures migration

Migration `0012_procedures.surql` adds what [Procedures](procedures.md#contract-and-schema) stores, whose definitions are given there: the `procedure` table, whose guard refuses an update or a delete, and a task's optional `procedure` (its run), `serves` and `decisions`. It widens the event verbs, the notice kinds and a subscription's notices, and extends the [`append_only` guard](#database-guards).

No event on `task` writes another task. On 4.0.1 such an event costs about 2 ms on every write of a task, whether or not its `WHEN` holds: with one, 1,000 creates in one transaction took 3.5 seconds instead of 1.0, and at that rate an import of 10,000 tasks would pass its 30-second deadline. So the transaction that voids a run's round writes the spawned task itself ([Concurrency](concurrency.md#write-skew-and-how-each-rule-avoids-it)).

`task_run` on `(project, procedure.name, procedure.step)` serves the board of live runs. On 4.0.1 with 500,000 tasks in 50 projects (N4), 10,000 of them with a run, it was built in 1.4 seconds, and the planner sought it by project, name and step, by project and name, and by project alone. A read of the live runs of every project has no prefix to seek there and would scan the whole table.

So `GET /v1/runs` doesn't use it. A closed task's run has always ended, so the board reads the tasks that aren't closed, through the two status indexes, and keeps those with a live run. That is bounded by the live tasks, where `task_run` is bounded by every run there ever was. Measured on the PC on 2026-12-22, on a scratch 4.0.1 with 500,000 tasks in 50 projects, 25,000 of them not closed, 5,000 with a live run and 100,000 with one that ended: 4 ms for one project and 125 ms for all, against 204 ms for a scan of the table.

Migration `0013_task_serves.surql` adds `task_serves` on `serves.task`. A run names only the task it awaits, so once a round is void nothing leads to its task but this index: an auditor's late report, which presents that task's claim token, is matched to its task through it (0.7 ms in the same measurement).

Migration `0015_notice_detail.surql` adds a notice's `detail`, an optional string: what a `step`, `decision`, `answered` or `sent_back` says after its task ([Notices](notices.md#notice-kinds)). `musterd` keeps it to one line of 200 characters (`muster_core::NoticeDetail`). A notice written before has none, and reads as its kind alone. The field is new and optional, so no row is rewritten.

## The claim lease migration

Migration `0016_claim_lease.surql` adds `claim.lease`, `option<string>`: how long the lease the claim last got is, in the text `--lease` takes (`15m`). The doctor's [stale claims](operations.md#health-and-observability) are judged by it. Nothing searches by it, so it has no index. A claim, a renewal and a revival write it with the claim's other fields, so a task and its length never disagree ([Concurrency](concurrency.md#leases)). The `claim` object's other fields can't tell it apart: `claim.claimed_at` doesn't move on a renewal, and a renewal never shortens the end, so `lease_until - claimed_at` is neither the length asked for nor the length granted.

The rows the migration meets keep `claim.lease` unset, an `option<>` field needing no `MIGRATE EXISTING ROWS`, and `GET /v1/tasks/{id}` leaves `lease` out of such a claim, until its holder renews. Only live claims carry one (an ended claim moves to `last_claim`, which keeps no length), so such a claim lasts at most as long as its lease ran at the migration, 24 hours at the most, unless its holder renews.

## The task creator migration

Migration `0018_task_created_by.surql` adds `created_by`, `option<string>` and `READONLY`: the agent that created the task ([#745](https://github.com/aacruzgon/muster/issues/745)), the same agent its `created` event names, except for an imported task: that event names the importer, and the import file may name the creator. It is the caller's identity, as a note's `author` is, never a field of the request; for a task a procedure step spawned, it is the agent whose report made the step spawn it. An import keeps the creator its file gives, and leaves it unset when the file gives none.

The rows the migration meets keep `created_by` unset, an `option<>` field needing no `MIGRATE EXISTING ROWS`, and every task view leaves it out of such a task. Muster doesn't fill it in from the task's `created` event: an imported task's names the importer, and an old one may have been archived. Nothing searches by it, so it has no index.

## The agent orchestrator migration

Migration `0019_agent_orchestrator.surql` adds an agent's `orchestrator`, `option<string>`: the id, `machine:name`, of the agent that orchestrates it ([#522](https://github.com/aacruzgon/muster/issues/522)). A worker's launcher reports it (`Muster-Agent-Orchestrator`, [CLI and API](cli-and-api.md#the-http-api)), as it does the worker's launcher and run, and each request that refreshes the agent's record rewrites it with them, so a request that names none clears it. It is a string and not a record link, since it is only what the launcher said: the orchestrator may be on another machine, and may never have made a request. Nothing is granted by it.

The rows the migration meets keep `orchestrator` unset, an `option<>` field needing no `MIGRATE EXISTING ROWS`, and `GET /v1/agents` leaves it out of such an agent. None is guessed for them; `muster-ui` guesses for those on its own screen ([UI](ui/README.md#agent-detail)). Nothing searches by it, so it has no index.

## The roadmap migration

Migration `0020_roadmap.surql` adds the two fields of [the living roadmap](living-roadmap.md) ([ADR 0013](decisions/0013-living-roadmap.md)):

- **`project.roadmap`,** `option<record<task>>`: the project's root epic. The schema can't say that it is one of the project's own epics with no parent, so `musterd` keeps that in the write's transaction ([the rules](living-roadmap.md#contract-and-schema)).
- **`task.rank`,** `option<string>` of 1 to 128 characters: the task's place among those under the same epic ([Order](living-roadmap.md#order)). `muster_core::Rank` allows only digits and lowercase letters, with no `0` at the end, so that ranks sort the same in Rust and in SurrealDB. A task with a rank has a parent.

It also widens three closed sets, as `0012_procedures.surql` did, with no named migration: `event.verb` takes `placed`, and `notice.kind` and `subscription.notices` take `plan`. It left the [`append_only`](#database-guards) guard's lists as they were, so the guard let a task's newest `placed` event go until [`0021_event_archive_later.surql`](#the-archives-later-events-migration).

The rows the migration meets keep both fields unset, `option<>` fields needing no `MIGRATE EXISTING ROWS`: a project from before it has no roadmap, and its tasks read in `ready`'s order. Neither field has an index, since a plan is read whole. `changeRoadmap` writes both, and `unlink` clears the rank of a child it takes from its parent.

## The mirrors by time migration

Migration `0017_background_by_time.surql` puts the event's time in its mirror's id: `background_change:['event', at, id]`, where it was `['event', id]` ([#983](https://github.com/aacruzgon/muster/issues/983)). The hourly cleanup then seeks the mirrors past 30 days as a range of ids. It holds only the range's keys: it reads each mirror's value from disk in turn and lets it go, so a range costs time in proportion to its mirrors' size, and no more memory. Before, the ids said nothing of a mirror's age, so each pass held every mirror whole.

- **Not an index on `entry.at`.** On 4.0.1 an index scan reads whole every record it finds, even for a bare `id`, and before its `LIMIT`: with 16 mirrors of 58 MB, a read of one took SurrealDB to 1.2 GiB. Mirrors have no such bound together, and `muster-surreal` has `MemoryMax=1536M`. The ids of 12 mirrors of 40 MB, read as a range, took it to 365 MiB, most of it the block cache.
- **The pages are small and have their own deadline** ([#987](https://github.com/aacruzgon/muster/issues/987)). On the PC a mirror of 40 MB took 40 to 90 ms to read: a page of 32 ids took 1.7 s, and a page of 100 passed the store's 2 seconds, which failed every pass with nothing deleted. So a page holds 32 ids, a transaction deletes up to 500 mirrors or 8 MiB of them, one if it is larger, and each of the purge's transactions has 8 seconds, as each of the archive's delete has.
- **A read of ages is bounded in bytes** ([#992](https://github.com/aacruzgon/muster/issues/992)). SurrealDB holds each mirror whose age it reads until the transaction ends, and nothing gives a mirror's size before it is read. So the statement reads a page's mirrors one after another and stops after the one that takes them past 8 MiB; the next transaction goes on from there. It holds 8 MiB and one mirror at the most. It read up to 16 at once before: on the PC, 16 of 62 MB after 32 small ones took SurrealDB to 1,440 MiB of its 1536M, and now to 551 MiB. 10,000 small mirrors take about 2 seconds either way.
- **A pass that fails keeps its progress.** It still deletes the old mirrors it had found, so the next pass starts after them. The exception is a full batch whose own delete failed: the next pass finds it again.
- **The range ends a second past the cut-off.** 4.0.1 writes a time in a record's id as text, which sorts by the second but not always within it (`00.5Z` comes before `00Z`). The age each mirror is read for decides what goes, so none goes early.
- **Mirrors made before the migration keep their ids.** Written again under a new id, they would reach the feed's readers as new commits. Their ids sort before every time, so the same range holds them, and each pass reads them for their age as before, until the last one goes 30 days after the migration. Archiving an event deletes its mirror under either id.
- **It builds nothing and rewrites no row:** it defines two schema events again, so it takes no longer on a large database.

## The archive's later events migration

Migration `0021_event_archive_later.surql` changes how the [`append_only` guard](#database-guards) learns that a task has a later event, and makes it keep each task's newest `placed` event too, as the store's archive does ([Backup](backup-and-recovery.md#event-retention)). It adds `event_archive.later` and redefines the guard. It builds no index and rewrites no row.

**Before, the guard read the `event` table for each event deleted.** It asked for a later event with a subquery on the task. SurrealDB 4.0.1 seeks an index only for a value it knows when it plans the statement, or for a join on an index of that one column, so it scanned the table, and an index on `task` alone changed nothing in the guard. The archive's selection, and its check before the delete, asked the same way for each old event. Measured on 2027-01-01 on **CI hardware** (a GitHub-hosted Linux runner with 4 CPUs and nothing else running), on SurrealDB 4.0.1 on `surrealkv:` with the unit's cache sizes, each once:

| 2,000,000 events of 500,000 tasks, nine in ten old enough | Before | After |
| --- | --- | --- |
| A selected batch of 1,000 | stopped at 20 s, unfinished | 0.17 s, 0.24 at the longest of 30 |
| The check before a delete | 1.8 s for one event; 20 events stopped at 20 s, unfinished | part of the delete |
| The guard, for a delete of one event / of three | 1.8 s / 10.0 s | part of the delete |
| A delete of 110 events, as one request of the job holds | not run: each event alone took over 1.8 s | 0.15 s, 0.16 at the longest of 150 |
| A delete of 1,000, as `--direct` does | not run | 1.2 s |
| 30,000 events selected and deleted | not run | 44 s |
| A whole walk of what an archive leaves, 1,100,000 events, that finds nothing | stopped at 20 s, unfinished | 14.9 s, in two calls |

The "before" column is the statements themselves, sent over HTTP (20 events' check to 1,600,000 events, the walk's selection to 1,050,000). The "after" one is the store's calls in an optimised build.

- **Now the archive names the events that stay,** up to five for each task ([Backup](backup-and-recovery.md#event-retention)), in `event_archive:[project, number]`. The guard reads those by their ids, which costs the same however large the table is. **It trusts none of them:** an event counts only if it is there, is about the same task, comes later by `(task_rev, task_seq)` and is of the kind asked for. So a delete that names none, or names wrong ones, is refused, and the guard is as strict as it was.
- **The guard filters that list, `[WHERE ...]`, and never `SELECT`s from it.** With a `SELECT` from a list in a table's event, a large enough transaction on 4.0.1 keeps memory reserved for each of its statements, a create too, until it ends: about 13.6 MiB each, which is the least SurrealDB's source reserves for a query that needs any (4 MiB, and nine spill buffers of 1 MiB and 64 KiB). Why it keeps that until the transaction ends was seen and not explained. Past the memory SurrealDB gives all queries together (2 GiB unless set) each further statement waits a second: on CI an import at its limits, which takes 18 to 26 s, passed 120 s. The test `import_at_its_limits_reads_back_from_the_feed` fails then.
- **The selection walks the events in `event_task`'s order,** where each task's come together, and judges a task once it has read them all. A seek of each old event's task would cost more: one took 0.2 to 0.35 ms, and reading on along the index 15 µs an event. The delete does seek its tasks' events, 32 tasks to a statement: for an `IN` of more values than that, 4.0.1 reads the whole table (`MAX_IN_EXPANSION_SIZE`).
- **A rollback to an older `musterd`** is refused by its schema check, as after any migration, so none runs that doesn't name the events.

## The note source migration

Migration `0022_note_source.surql` prepares for [comments from people](ci-events.md#phase-1b-comments-from-people), which come in as notes:

- **`note.source`,** `option<string>` of 1 to 300 characters: what the note was made from, such as a comment's link and the time of its last edit ([Edits, deletions and repeats](ci-events.md#edits-deletions-and-repeats)). `muster_core::NoteSource` also refuses a control character, so it is one line.
- **`note_source`,** a `UNIQUE` index on `source` and `task`: one note of each source on a task. An index doesn't compare `NONE` ([checked on 4.0.1](spikes/gate-0-schema.md)), so a task has as many notes with no source as before. `source` comes first, so the index can't serve a read of a task's notes, which `note_task` gives in commit order.
- **Three closed sets widen,** as in `0020_roadmap.surql`, with no named migration: `note.kind` takes `comment` and `outside`, and `notice.kind` and `subscription.notices` take `comment`.

The notes the migration meets keep `source` unset, an `option<>` field needing no `MIGRATE EXISTING ROWS`, and none is guessed for them. It rewrites no row, and builds one index over every note. An export carries a note's source and its whole text, an `outside` note's too, and an import writes both back.

**The database holds an `outside` note's text as any other's.** `musterd` withholds it from what it answers ([Security](security.md#what-people-write-on-a-pull-request)), so a build that knows schema 22 but doesn't withhold yet would show it. The only such builds are those of `main` between the migration's pull request (#1251) and the one that withholds, which brings the next migration to keep them out.

## The outside text migration

Migration `0023_outside_withheld.surql` changes nothing in the schema: it holds only comments, so its number is recorded and no request is sent. The `musterd` that brings it is the first to withhold the text of an `outside` note. Once schema 23 is recorded, a `musterd` that knows only schema 22 refuses the database, as after any migration, so nobody can go back to a build that would show the notes stored by then.

**It guards only a database that has it.** A build from between still starts on an older database, or a new one, and would show the `outside` notes that an import brings there. So [never deploy one](operations.md#install-and-update).

## Database guards

Two rules above are also the database's, as synchronous `DEFINE EVENT`s. A synchronous event runs inside the write's transaction, so its `THROW` rolls the whole write back, and it binds `musterd` as it binds anyone ([review Q3](reviews/surrealdb-docs.md#q3-database-level-guards-for-events-and-tasks), the `WHEN` clauses tested as `musterd` on 4.0.1):

```sql
-- on task, beside its other definitions
DEFINE EVENT IF NOT EXISTS no_task_delete ON task WHEN $event = 'DELETE' THEN { THROW 'tasks are never deleted' };

-- on event, as 0021_event_archive_later.surql leaves it: never updated; deleted only by the archive
DEFINE TABLE IF NOT EXISTS event_archive SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS cutoff ON event_archive TYPE datetime;  -- musterd's clock - 365d
DEFINE FIELD IF NOT EXISTS later ON event_archive TYPE option<array<record<event>>>;  -- the events of one task that stay
DEFINE EVENT OVERWRITE append_only ON event
  WHEN $event = 'UPDATE' OR ($event = 'DELETE' AND !(
    $before.at < event_archive:run.cutoff
    AND event_archive:run.cutoff <= time::now() - 365d
    AND event_archive:run.cutoff > time::now() - 365d - 1m
    AND ($before.task = NONE OR (
      (type::record('event_archive', record::id($before.task)).later ?? [])
        [WHERE task = $before.task
        AND (task_rev > $before.task_rev
          OR (task_rev = $before.task_rev AND task_seq > $before.task_seq))] != []
      AND ($before.verb NOT IN ['created', 'claimed', 'revived', 'released', 'expired',
          'closed', 'blocked', 'unblocked', 'reopened']
        OR (type::record('event_archive', record::id($before.task)).later ?? [])
          [WHERE task = $before.task
          AND verb IN ['created', 'claimed', 'revived', 'released', 'expired', 'closed',
            'blocked', 'unblocked', 'reopened']
          AND (task_rev > $before.task_rev
            OR (task_rev = $before.task_rev AND task_seq > $before.task_seq))] != [])
      AND ($before.verb NOT IN ['procedure_started', 'step_reported', 'step_passed',
          'step_failed', 'step_reset', 'step_breached', 'procedure_detached', 'procedure_ended']
        OR (type::record('event_archive', record::id($before.task)).later ?? [])
          [WHERE task = $before.task
          AND verb IN ['procedure_started', 'step_reported', 'step_passed', 'step_failed',
            'step_reset', 'step_breached', 'procedure_detached', 'procedure_ended']
          AND (task_rev > $before.task_rev
            OR (task_rev = $before.task_rev AND task_seq > $before.task_seq))] != [])
      AND ($before.verb NOT IN ['decision_raised', 'decision_answered']
        OR (type::record('event_archive', record::id($before.task)).later ?? [])
          [WHERE task = $before.task
          AND verb IN ['decision_raised', 'decision_answered']
          AND (task_rev > $before.task_rev
            OR (task_rev = $before.task_rev AND task_seq > $before.task_seq))] != [])
      AND ($before.verb NOT IN ['placed']
        OR (type::record('event_archive', record::id($before.task)).later ?? [])
          [WHERE task = $before.task
          AND verb IN ['placed']
          AND (task_rev > $before.task_rev
            OR (task_rev = $before.task_rev AND task_seq > $before.task_seq))] != [])
    ))
  ))
  THEN { THROW 'events are append-only' };
```

Both were in `0001_init.surql` and in the sketch above, added together by S1b ([Roadmap](roadmap.md#phase-1-server-and-cli-core)): S1's test keeps the sketch and the file statement for statement alike, so neither can carry them alone. B3's `0003_event_archive.surql` replaced `append_only`, whose first form refused only the delete of an event younger than 365 days, with the one above, so that the archive's delete is the only one it allows. The procedures migration, `0012_procedures.surql`, extended the guard to protect each task’s newest procedure event and newest decision event independently, in the same revision and sequence order. [`0021_event_archive_later.surql`](#the-archives-later-events-migration) added the newest `placed` event, and has the guard read the later events that the archive names rather than look for them.

- **No task is ever deleted.** `DELETE task:['uwb', 1]` fails with "tasks are never deleted", and inside `BEGIN` the `COMMIT` fails.
- **Events are append-only, apart from the archive.** Every update of an event is refused, by `UPDATE`, `UPSERT`, `MERGE` and `INSERT ... ON DUPLICATE KEY UPDATE` alike, whatever its age. Every delete is refused but the archive's, which writes its cut-off to `event_archive:run`, and each task's events that stay beside it, and removes them in the same transaction ([Backup](backup-and-recovery.md#event-retention)), and even that is allowed only while the cut-off is past 365 days by SurrealDB's clock, by less than a minute, and only for an event older than the cut-off that is neither its task's newest, by `(task_rev, task_seq)`, nor its newest of a verb that records its status, its procedure run, its decisions or its place. A plain `DELETE event:x`, however old the event, is refused. The `365d` is the retention Backup sets, `muster_store::EVENT_RETENTION`: a change to the retention changes both in the same migration. One event the guard refuses refuses the whole delete. `INFO FOR TABLE` reads the duration back as `1y`. The archive's marker is a guard against a wrong query, like the rest: a write that committed `event_archive:run` would let later deletes through, for about a minute at most, so the archive creates the record rather than upserting it, and fails (exit 9) while one is left.

What they cost and what they don't cover:

- Each guard is evaluated on every write to its table, a small cost on each.
- An import runs under `OPTION IMPORT`, which disables events, so a restore isn't slowed or refused by them.
- **They hold against a bug, not against the editor role.** `musterd` can remove an event as easily as it can remove a table ([Security](security.md#surrealdb-credentials)). The guards catch a wrong query; a removed guard is caught by the startup schema check and `muster doctor`, which find the definition missing ([Operations](operations.md#health-and-observability)).
- The database is `STRICT`, which guards the table names in the same way: a write, index or edge on an undefined table is refused.

## Search

`muster search TEXT` matches a task only when **every word of `TEXT` appears somewhere in it**: in its title, its body or one of its notes, in any combination ([CLI and API](cli-and-api.md#search)). A single `@@` can't ask that, since a full-text index covers one field and `@@` with several words needs all of them in that one field: a task with "relay" in its title and "outage" in its body is not a match for `title @1@ 'relay outage' OR body @2@ 'relay outage'` ([review Q4](reviews/surrealdb-docs.md#q4-what-a-multi-word-search-matches)). So the store searches one word at a time, with the sketch's query for each word, and intersects in Rust, one field's hits at a time ([issue #122](https://github.com/aacruzgon/muster/issues/122)):

1. It splits `TEXT` into words at whitespace and drops their punctuation: a repeated word counts once, a word's punctuation goes (`fail?` is the word `fail`, so it finds "The relay fails"), and a word with no letter or digit left (`?!`) is dropped. The store turns each character of a word that is neither a letter nor a digit into a space, as the `words` analyzer's function does to every text it reads since `0009_stopwords` ([Stopwords](#stopwords)), so what the analyzer reads of a word is exactly its terms (a fixed-seed test checks this against `search::analyze`), as `MemStore` does. Before 0009 the analyzer's tokenizers (`blank`, `class`) made a term of each run of ASCII punctuation, which a search would then have had to find in the field too, so the store's rule was its own. Each word goes through the `words` analyzer, so it is lowercased and stemmed, a stopword has no term and is dropped, and a word the analyzer splits further (such as `p0-2`, whose terms are `p`, `0` and `2`) must match as a whole in one field. `TEXT` itself always has a letter or digit and a word that is no stopword (`muster_core::SearchText`), so some word is left.
2. For each word, it asks `task_title`, `task_body` and `note_text` one field per statement and one request each (`title @1@ $word`, `body @1@ $word`, and the notes' `body @1@ $word`), each row compact: the task's project key, its number and the field's `search::score`, with `TIMEOUT` set to the time left before the store call's deadline, so the statements share the call's 2 seconds, since cancelling a transaction that ran out of time doesn't stop a statement SurrealDB is still running. A statement SurrealDB stops there ends the call as the deadline does (`TransactionTimedOut`, 503). For notes it keeps the best-scoring note; a field whose statement didn't return the task adds nothing. Not one `OR` query over the fields: in `title @1@ $word OR body @2@ $word`, 4.0.1 scores the field that didn't match `0` only for a word of one term. For a word the analyzer splits, such as `p0-2`, a body holding only `p` gets a score above zero in a row the title matched, so it would count as matched and add to the rank. Each word's statements have no `LIMIT`, since a limit before the intersection could drop a task that has every word.
3. Each response is folded into a map of the tasks every word so far found, a few dozen bytes a task, before the next is asked for: the first word's tasks enter it, a later word's add to those already in it, and a task a word didn't find leaves it. A task is a hit when every word found it. Its score is the sum, over the words, of each word's title, body and best-note scores (BM25 scores every match above zero), added in that order, and hits are ranked by that sum, highest first, then by task id; only the top `limit` are sorted and named. Each hit says where any of its words matched (`matched`: `title`, `body`, `notes`).

The cost grows with the most common word's hits, so S6's tests measure it, within one project (10,000 tasks) and across all, and Phase 4's load test repeats that at full scale. Before #122 the store read all three fields of a word in one request and decoded every row as a record, so at 100,000 tasks one common word was about 87,000 rows of `musterd`'s memory at once, and 8 such searches together took `musterd` to its whole `MemoryMax=`. #122 tried ranking in SurrealDB instead (one `SELECT ... GROUP BY` over every word's hits, `ORDER BY` and `LIMIT`): `musterd` then held one page, but SurrealDB needed about twice the memory per search and was half again as slow, and under 8 concurrent searches across every project it passed 2.5 GB, so the store pages by field instead. At 100,000 tasks, only 23 of 36 searches across every project for two common words finished within 2 seconds in the measurements below. In [the audit of #407](https://github.com/aacruzgon/muster/pull/407), all 10 such searches timed out under load. At N4's 500,000 tasks, even one common word exceeded the deadline across all projects. [The S7 spike](spikes/s7.md) compared other search methods and proposes a full-text index kept by `musterd` (tantivy), for the user to decide.

[#402](https://github.com/aacruzgon/muster/issues/402) measured lone searches on scratch copies of #122's 100,000 tasks and N4's 500,000, SurrealDB 4.0.1 unslowed, with CI loading the PC (load 13 to 23), each word of the query in about four tasks of five (the load seed's 31-word vocabulary):

| Tasks | Scope | Common words | Time | Outcome |
| --- | --- | --- | --- | --- |
| 100,000 | every project | 1 | 0.7 to 1.5 s | answers |
| 100,000 | every project | 2 | 1.3 to 2.0 s | 23 of 36 answered; `lease claim` and `lease radio` never did |
| 100,000 | every project | 3 or more | 2.0 s | always over |
| 100,000 | one project (10,000) | 1 to 5 | 0.2 to 1.2 s | answers |
| 500,000 | every project | 1 or more | 2.0 s | always over |
| 500,000 | one project (10,000) | 1 / 2 / 3 | 0.4 to 0.9 / 1.0 to 1.6 / 1.8 to 2.0 s | answers, but three words missed once in two |

A word no task holds costs 8 ms alone, but the words are asked in the order of their terms, so after a common one (`radio zebra`) it costs what the common word does. When the search or the reads of its hits exceed the shared deadline, [the CLI](cli-and-api.md#search) reports that the search timed out and exits 6.

## Stopwords

Migration `0009_stopwords.surql` ([issue #415](https://github.com/aacruzgon/muster/issues/415)) gives the `words` analyzer a stopword list. Without one, `the`, `in`, `a` and the like are terms of nearly every title, body and note, and a search reads each word's whole list of hits ([Search](#search)), so a natural phrase such as `fail in the reaper` read about one row per task per field for its stopwords alone and ran out of the 2 seconds at N4.

- **How.** SurrealDB 4.0.1's analyzers have no stopword filter: their filters are `ascii`, `lowercase`, `uppercase`, `snowball`, `ngram`, `edgengram` and `mapper`, and `mapper` reads a file from the server's disk, which a deploy would have to place and SurrealDB to be allowed to read. An analyzer can instead name a `FUNCTION`, which 4.0.1 runs on the text before the tokenizers, at index time and at query time alike, `search::analyze` included. So 0009 defines `fn::search_words`, which makes each run of characters that are neither letters nor digits a space, then a space of each stopword that stands as a whole word, in any case (two `string::replace` with a regex), and redefines `words` as `FUNCTION fn::search_words TOKENIZERS blank, class FILTERS lowercase, snowball(english)`. The punctuation goes first, so a stopword next to `_` or a combining mark goes as the store drops it from a search, and the index holds no punctuation term, which no search asked for.
- **A cap on the text.** Migration `0014_search_index_cap.surql` ([issue #659](https://github.com/aacruzgon/muster/issues/659)) redefines `fn::search_words` to read the first 65,536 characters of a text only (`muster_core::INDEXED_CHARS`), with the same two replaces. Indexing is part of the write, inside a store call's 2 seconds, and replacing a long, dense body passed them ([Search index](search-index.md#the-cap-on-text) has the rule and the measurements). The whole text is stored.
- **Before the cap.** 4.0.1 refuses a `string::replace` whose output is over 1 MiB, so with 0009's function a text over 1 MiB couldn't be written at all ([issue #429](https://github.com/aacruzgon/muster/issues/429)); `0010_search_long_text.surql` cut the replaces into pieces. Text under the cap is at most 256 KiB, far below the limit, so 0014 does without the pieces.
- **The rebuild for 0014.** A row written before 0014 holds terms from all of its text, so the migration removes `task_body` and `note_text` and defines each again, as 0009 did: old and new rows agree. A test writes long text at schema 13, migrates, and finds it by its first 65,536 characters only, after a second run of the file too.
- **The list** is Lucene's English stopword set, 33 words (`muster_core::STOPWORDS`; [CLI and API](cli-and-api.md#search) lists them). A test keeps the migration's regex and the constant equal, `MemStore` drops the same words, and `SearchText` refuses text of stopwords alone (exit 1), since there would be nothing to look for. A stopword among other words is dropped: `restart the relay` searches for `restart` and `relay`.
- **The rebuild.** Redefining an analyzer doesn't rebuild the indexes that use it, so 0009 removes `task_title`, `task_body` and `note_text` and defines each again (`DEFINE INDEX ... CONCURRENTLY`), one request each, so the runner waits for each build before the next and only one runs at a time. `REBUILD INDEX` would build the same, but it is no schema statement, and every request of a migration is one, which `musterd`'s own queries refuse ([Security](security.md#surrealdb-credentials)). A second run of the file builds them again: it changes nothing but takes as long.

[#415](https://github.com/aacruzgon/muster/issues/415) measured it on scratch copies of #402's 100,000 tasks and N4's 579,875, SurrealDB 4.0.1 at `Nice=10`. The load seed's text has no stopwords, so it was first rewritten as natural text: `the`, `in` and `a` between the words of every title, body and note, `relay outage` in the body of 1 task in 50 and `watchdog` in the title of 1 in 200. Each figure is the median of three lone searches, `--limit 20`; "before" is schema 8 and "after" is schema 9:

| Query | 100,000, every project, before / after | 500,000, every project, before / after | 500,000, one project, before / after |
| --- | --- | --- | --- |
| `the` | 2.0 s, 2 of 3 over / refused | 2.0 s, over / refused | 0.35 s / refused |
| `the relay` | 1.55 s / 0.07 s | 2.0 s, over / 0.18 s | 0.32 s / 0.015 s |
| `relay in the outage` | 2.0 s, over / 0.10 s | 2.0 s, over / 0.35 s | 0.70 s / 0.021 s |
| `the watchdog` | 1.79 s, 1 of 3 over / 0.04 s | 2.0 s, over / 0.06 s | 0.36 s / 0.013 s |
| `relay outage` | 0.06 s / 0.09 s | 0.37 s / 0.38 s | 0.021 s / 0.021 s |

The 100,000-task runs had CI loading the PC (load 8 to 14), the 500,000-task ones not (load 1 to 2). A phrase now costs what its content words cost. Words in 10 to 80% of tasks, such as the load seed's own, still cost what [#402's table](#search) shows.

`musterd admin migrate` applies 0009 in 48 s at 100,000 tasks (13 s of it the export the command takes first, 35 s the three builds), and in 220 s at N4's 579,875 tasks and 600,507 notes (71 s and 149 s). SurrealDB's anonymous memory peaked at 508 MiB and 692 MiB. At N4 its cgroup's whole charge, page cache included, reached 8.4 GB. Run again under `muster-surreal`'s `MemoryMax=1536M`, the migration filled the limit with page cache and finished in 261 s (85 s and 176 s), with no process killed and anonymous memory at 694 MiB. [Operations](operations.md#install-and-update) says what that adds to a deploy.

## In the code

The Rust types are declared in `crates/muster-core`: `Task` (built with `Task::new` from `TaskParts`), `TaskState`, `Claim`, `LastClaim`, `ClaimEnd`, `Blocked`, `Closure`, `Status`, `Outcome`, `TaskKind`, `Priority`, `Link`, `LinkKind`, `Agent`, `Note`, `NoteKind`, `HistoryEntry` (with `EventTask` and `HistoryPosition`), `Project`, `RepoMatch`, `Subscription`, `NoticeKind`, `Notice` and `PushTarget` (the last two declared by K11, [Roadmap](roadmap.md#phase-3-rex-agent-integration)), `Rank` and the roadmap's types and rules (`roadmap.rs`, [The living roadmap](living-roadmap.md)), and the identifiers (`TaskId`, `ProjectKey`, `AgentId`, `ClaimToken`, `ClaimEpoch`, `EventId`). `Task::new` checks the epoch rules; the stored JSON is the flat record above (`TaskRecord`), checked on the way in by `Task::try_from`, which fails with `InvariantViolation`. The API's token-free view of a task is `TaskView` in `crates/muster-api`.
