# Data model

Six main tables, three support tables and four edge types, all `SCHEMAFULL` in one namespace (`muster`) and one database (`main`). The claim is a field on the task record, not a separate table: two agents racing for one task then race to write the same record, and SurrealDB lets only one of those commits through ([Concurrency](concurrency.md)).

| Table | Kind | Holds | Record id |
| --- | --- | --- | --- |
| `project` | normal | Name, key (which is also the task-id prefix), the repos that map to it (by `origin` remote, or by path on one machine), the next task number | `project:uwb` |
| `task` | normal | Everything in F2, plus status, claim, last claim (and how it ended), claim epoch, deferral, outcome, report, revision | `task:['uwb', 17]`, shown as `uwb-17` |
| `agent` | normal | Machine, name, kind (claude, codex, human), model, `rex-agent` run, last seen | `agent:['mac', 'w-build-3']` |
| `note` | normal | A progress update, finding, question or report on one task (`--kind progress\|finding\|question\|report`) | random id |
| `event` | normal, append-only | One row per change: actor, machine, verb, before and after (never a claim token) | random id, which notices carry; commit order comes from the change feed |
| `blocks` | edge, task → task | "in" must close before "out" is ready | random id, unique pair |
| `parent_of` | edge, task → task | Epic to subtask; a task has at most one parent | random id, unique pair |
| `relates_to` | edge, task → task | Informational link | random id, unique pair |
| `duplicates` | edge, task → task | "in" duplicates "out"; closing one as duplicate points here | random id, unique pair |

The edge tables are named for the link kinds, and the CLI and API spell the kinds the same way: `blocks`, `parent_of`, `relates_to`, `duplicates`.

A sixth main table, `subscription`, records who is told about which changes: an address such as `mac:alancruz-ad`, a project, the notices it wants (`ready`, `blocked`, `closed`, `expired`), and an expiry ([rex-agent integration](rex-agent-integration.md)). Three support tables hold no task data:

- `request`: idempotency records, one per agent and key (`request:[agent, key]`), holding a hash of the request's method, path, agent and body and the response first sent (status, content type, body), kept 24 hours ([Concurrency](concurrency.md));
- `counter`: the global link counter, `counter:graph`;
- `schema_migration`: the migrations applied, with their times.

Machine tokens aren't in the database: their hashes are in a file beside `musterd`'s configuration ([Security](security.md)).

A task's record id is the array `[project, number]`. A project's tasks are then one contiguous key range, which makes `ready` for one project a range scan. Numbers come from `project.next_number`, incremented in the same transaction that creates the task. Ids stay short and readable (`uwb-17`), which matters because agents quote them in messages and commits. Beads needs hash ids only because it merges copies; with one database there is nothing to merge.

**Schema sketch.** The real file is `schema/migrations/0001_init.surql` ([Versioning](versioning.md)). Each statement below was checked against SurrealDB 4.0.1's parser and language tests at Gate A; Phase 0 spike P0.6 loads the whole file into a running 4.0.1 ([Roadmap](roadmap.md)). A `SCHEMAFULL` table refuses keys that aren't declared, inside objects too, so every object field has typed sub-fields.

```sql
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
```

**Rules the schema can't express**, which the server (`musterd`) enforces in the same transaction as the write:

- No cycles in `blocks` or `parent_of`, and no edge from a task to itself. Before relating `a->b`, check that `b` doesn't already reach `a`; the global link counter makes concurrent link changes run one at a time ([Concurrency](concurrency.md)). `create --blocks` and `--parent`, and `import`, add their edges under the same rules.
- Status and claim move together: `in_progress` has a claim, every other status has none, and every claim increments `claim_epoch`. In Rust the status and its data are one type (`TaskState`), so a task that breaks this can't be built.
- Whenever a claim ends, it moves to `last_claim` with how it ended: `expired` when the reaper ends it or a claim takes it over, `released` when its holder releases, closes or blocks the task, or `--force` ends it. A block or close of a task nobody holds, or the holder's release of a claim the reaper already ended, marks an expired `last_claim` as `released`, so the reaped holder's token is dead from then on. A revive empties `last_claim`, since that record is the live claim again. Only an expired claim can be revived ([Concurrency](concurrency.md#leases)). The core decides `last_claim` for every transition: `decide_claim`, `decide_renewal`, `decide_expiry` (the reaper) and `decide_holder_action` return the new value with their decision, and the store writes it as given, holding no rule of its own. A lease extended leaves it as it is.
- Epics are never ready: `ready` and a claim with no id skip kind `epic`, and epics are closed by hand ([Lifecycle](lifecycle.md)).
- A blocker counts as cleared only when its status is `closed`, whatever the outcome. A blocker closed as `wontfix` or `superseded` unblocks its dependants too; whoever closes it must re-link or block a dependant that can't go ahead without it.
- Agents are created on their first request, as `[machine, name]` with the kind and model the request names. `last_seen` is updated at most once a minute. An agent with no request for 30 days is marked retired, and its row stays so the history still resolves.
- Events are written only, never updated. Events older than 365 days are moved to a dated, encrypted archive export and deleted by a monthly job ([Backup](backup-and-recovery.md)); nothing else deletes them. Renewals that extend a live lease don't write events: they would be most of the table and say nothing a claim and its expiry don't. A renewal that revives an expired claim writes a `revived` event, since the status changes. `before` and `after` never carry a claim token.
- Event order is commit order, taken from SurrealDB's change feed (`CHANGEFEED 30d` on `task` and `event`), not from event ids, which don't follow commit order.

## In the code

The Rust types are declared in `crates/muster-core`: `Task` (built with `Task::new` from `TaskParts`), `TaskState`, `Claim`, `LastClaim`, `ClaimEnd`, `Blocked`, `Closure`, `Status`, `Outcome`, `TaskKind`, `Priority`, `Link`, `LinkKind`, `Agent`, `Note`, `NoteKind`, `HistoryEntry`, `Project`, `RepoMatch`, `Subscription`, `NoticeKind`, and the identifiers (`TaskId`, `ProjectKey`, `AgentId`, `ClaimToken`, `ClaimEpoch`, `EventId`). `Task::new` checks the epoch rules; the stored JSON is the flat record above, checked on the way in. The API's token-free view of a task is `TaskView` in `crates/muster-api`.
