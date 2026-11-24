# Data model

Six main tables, three support tables and four edge types, all `SCHEMAFULL` in one namespace (`muster`) and one database (`main`). The claim is a field on the task record, not a separate table: two agents racing for one task then race to write the same record, and SurrealDB lets only one of those commits through ([Concurrency](concurrency.md)).

| Table | Kind | Holds | Record id |
| --- | --- | --- | --- |
| `project` | normal | Name, task-id prefix, the repos that map to it, the next task number | `project:uwb` |
| `task` | normal | Everything in F2, plus status, claim, last claim, claim epoch, deferral, outcome, report, revision | `task:['uwb', 17]`, shown as `uwb-17` |
| `agent` | normal | Machine, name, kind (claude, codex, human), model, `rex-agent` run, last seen | `agent:['mac', 'w-build-3']` |
| `note` | normal | A progress update, finding, question or report on one task | random id |
| `event` | normal, append-only | One row per change: actor, machine, verb, before and after | random id; commit order comes from the change feed |
| `blocks` | edge, task → task | "in" must close before "out" is ready | random id, unique pair |
| `parent_of` | edge, task → task | Epic to subtask; a task has at most one parent | random id, unique pair |
| `relates_to` | edge, task → task | Informational link | random id, unique pair |
| `duplicates` | edge, task → task | "in" duplicates "out"; closing one as duplicate points here | random id, unique pair |

A sixth main table, `subscription`, records who is told about which changes: an address such as `mac:alancruz-ad`, a project, the verbs it wants, and an expiry ([rex-agent integration](rex-agent-integration.md)). Three support tables hold no task data:

- `request`: idempotency records, kept 24 hours ([Concurrency](concurrency.md));
- `counter`: the global link counter and the per-project in-progress counters;
- `schema_migration`: the migrations applied, with their times.

A task's record id is the array `[project, number]`. A project's tasks are then one contiguous key range, which makes `ready` for one project a range scan. Numbers come from `project.next_seq`, incremented in the same transaction that creates the task. Ids stay short and readable (`uwb-17`), which matters because agents quote them in messages and commits. Beads needs hash ids only because it merges copies; with one database there is nothing to merge.

**Schema sketch.** The real file is `schema/muster.surql`. Exact 4.0 syntax is checked in Phase 0 ([Roadmap](roadmap.md)).

```sql
DEFINE NAMESPACE muster; USE NS muster; DEFINE DATABASE main; USE DB main;

DEFINE TABLE task SCHEMAFULL CHANGEFEED 30d;
DEFINE FIELD project     ON task TYPE record<project>;
DEFINE FIELD title       ON task TYPE string ASSERT string::len($value) BETWEEN 1 AND 200;
DEFINE FIELD body        ON task TYPE string DEFAULT '';
DEFINE FIELD kind        ON task TYPE 'task' | 'bug' | 'epic' | 'chore' | 'question' DEFAULT 'task';
DEFINE FIELD priority    ON task TYPE u8 ASSERT $value <= 4 DEFAULT 2;
DEFINE FIELD status      ON task TYPE 'open' | 'in_progress' | 'blocked' | 'closed' DEFAULT 'open';
DEFINE FIELD labels      ON task TYPE set<string> DEFAULT [];
DEFINE FIELD acceptance  ON task TYPE array<string> DEFAULT [];
DEFINE FIELD files       ON task TYPE array<string> DEFAULT [];
DEFINE FIELD claim       ON task TYPE option<object>;  -- { agent, token, epoch, claimed_at, lease_until }
DEFINE FIELD last_claim  ON task TYPE option<object>;  -- { agent, token, epoch }, kept after expiry or release
DEFINE FIELD claim_epoch ON task TYPE u32 DEFAULT 0;   -- incremented by every claim
DEFINE FIELD blocked     ON task TYPE option<object>;  -- { reason, on: 'person' | 'task' | 'external', since }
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
DEFINE INDEX task_text ON task FIELDS title, body FULLTEXT ANALYZER words BM25;
DEFINE INDEX note_text ON note FIELDS body FULLTEXT ANALYZER words BM25;
```

**Rules the schema can't express**, which the server (`musterd`) enforces in the same transaction as the write:

- No cycles in `blocks` or `parent_of`. Before relating `a->b`, check that `b` doesn't already reach `a`; the global link counter makes concurrent link changes run one at a time ([Concurrency](concurrency.md)).
- Status and claim move together: `in_progress` has a claim, every other status has none, and every claim increments `claim_epoch`.
- A blocker counts as cleared only when its status is `closed`, whatever the outcome. A blocker closed as `wontfix` or `superseded` unblocks its dependants too; whoever closes it must re-link or block a dependant that can't go ahead without it.
- Agents are created on their first request, as `[machine, name]` with the kind and model the request names. `last_seen` is updated at most once a minute. An agent with no request for 30 days is marked retired, and its row stays so the history still resolves.
- Events are written only, never updated. Events older than 365 days are moved to a dated, encrypted archive export and deleted by a monthly job ([Backup](backup-and-recovery.md)); nothing else deletes them. Renewals don't write events: they would be most of the table and say nothing a claim and its expiry don't.
- Event order is commit order, taken from SurrealDB's change feed (`CHANGEFEED 30d` on `task` and `event`), not from event ids, which don't follow commit order.

## In the code

The Rust types are declared in `crates/muster-core`: `Task`, `Claim`, `LastClaim`, `Blocked`, `Status`, `Outcome`, `TaskKind`, `Priority`, `Link`, `LinkKind`, `Agent`, `Note`, `Event`, `Project`, `Subscription`, and the identifiers (`TaskId`, `ProjectKey`, `AgentId`, `ClaimToken`, `ClaimEpoch`). `Task::check_invariants` checks the rules above that involve one record.
