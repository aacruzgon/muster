# Procedures

**Status: proposed** ([ADR 0010](decisions/0010-procedures.md)). Nothing here is built before Gate 3 passes and the user accepts the ADR. Where this document and the rest of the docs disagree, the rest describe Muster as it is.

A **procedure** is a small, declared graph of steps that one task follows, such as a code task's life from claim to merge. `musterd` enforces each step's gate in the task's own transaction, and every step lands in the event log. Muster's links already order work *between* tasks; a procedure orders the work *inside* one. The first procedure is the PR lifecycle ([below](#the-pr-lifecycle)): build, CI green, audit task, user decisions, merge, then the task and its issue closed.

The idea comes from [AIP](https://github.com/zach-blumenfeld/aip): a runtime walks a compiled graph, enforces the control flow, pauses only where a step needs an agent, and records every run. Muster takes the idea and none of the format, and runs no scripts or models ([ADR 0010](decisions/0010-procedures.md#alternatives-considered) says why).

## The model

- **A definition** is a project's procedure, by name and version: its steps, what each step needs, who may pass it, and where the run goes after a pass or a failure. Definitions are data, checked when they are defined, and never changed after that. Defining the name again makes the next version.
- **A run** is one task following one definition. It is a field of the task record, `procedure`, so every gate writes the same record as the task's claim, close, block and edit. The run's history is in the task's events.
- **A step** is one node of the graph. It has one of five kinds, and its gate decides when the run may leave it:

| Kind | What it waits for | Passed by | Example |
| --- | --- | --- | --- |
| `work` | the task's own work, under its claim | the holder, with its claim token; or `--force` | `build` |
| `check` | an outside fact about the run's current head, reported as evidence | whoever the step's `by` names | `ci` |
| `task` | a task the step creates when the run enters it, and its holder's verdict | the holder of that task, with its claim token | `audit` |
| `decision` | an answer from a person to every decision raised on the run | a person | `decisions` |
| `record` | evidence that something outside happened | whoever the step's `by` names | `merge`, `issue` |

A run ends when it passes its last step. `musterd` then closes the task as `done` in the same transaction, with the report the `work` step recorded.

**Agent work becomes a task. A fact does not.** An audit needs a claim, a lease, a brief and a launcher, so a `task` step creates a real task. It is created in the same transaction that enters the step. Its `serves` field (`{task, step, round}`) points back to the run, and the run's `awaits` field points to it. A CI result is a fact that someone reports. No agent claims it, so it isn't a task. Steps aren't subtasks joined by `blocks` edges, for the reasons in [ADR 0010](decisions/0010-procedures.md#alternatives-considered).

## Definitions

A definition is written as a TOML file. The CLI parses the file into the API's JSON body, `ProcedureBody`, and sends it: `muster procedure define FILE [--project P]`. It belongs to one project, `procedure:[project, name, version]`, and only that project's tasks follow it. Two projects can then use the same name differently: Muster's own `pr` closes a mirroring GitHub issue, and another project's `pr` may not.

```toml
name = "pr"
description = "A code task from claim to merge"
head = "head"                     # the evidence field that names the run's current head
on_new_head = "ci"                # a new head sends the run back here (if it is past it)

[start]
evidence = { issue = "int" }      # required when the run starts

[[step]]
name = "build"
kind = "work"
evidence = { pr = "int", head = "sha", branch = "text" }
next = "ci"

[[step]]
name = "ci"
kind = "check"
by = "anyone"
evidence = { head = "sha" }
next = "audit"
on_fail = "build"

[[step]]
name = "audit"
kind = "task"
task = { title = "Audit PR #{pr}: {title}", labels = ["audit"], body = "procedures/pr-audit.md", exclude = "authors" }
evidence = { head = "sha" }
next = "decisions"
on_fail = "build"

[[step]]
name = "decisions"
kind = "decision"
next = "merge"
on_fail = "build"

[[step]]
name = "merge"
kind = "record"
by = "not_author"
evidence = { merge = "sha", head = "sha" }
next = "issue"

[[step]]
name = "issue"
kind = "record"
by = "not_author"
evidence = { issue_closed = "int" }
```

- **The vocabulary is fixed.** There are five step kinds and five values of `by`: `holder`, `anyone`, `not_author`, `task_holder` and `person`. A `work` step is always `holder`, a `task` step `task_holder` and a `decision` step `person`. Evidence fields have four types: `int`, `sha` (40 or 64 lowercase hex digits), `text` (at most 200 characters, no control characters) and `task` (a task id). Templates may use `{field}` for evidence already recorded, plus `{title}` and `{id}`. There are no expressions: a gate is a kind, a `by` and the fields it needs. Like AIP, this makes every gate readable at a glance, and testable as a pure rule.
- **Checked when defined, refused with exit 1:** step names unique; every `next` and `on_fail` names a step; every step reachable from the first; the run can always end, since `next` never loops back and only `on_fail` and `on_new_head` move backwards; at most 16 steps; `head` names a `sha` field of some step; a template uses only fields that a step before it records; the body file is read by the CLI and sent inline, at most 64 KiB. A definition stores the body text, not its path, so a run never depends on the repository's current file.
- **A step without `next` is the last.** Passing it ends the run.
- **Immutable and versioned.** `musterd` writes a version as a new record, `CREATE procedure:['muster', 'pr', 3]`, and the schema refuses an update or a delete of it, as it does for events ([Data model](data-model.md#database-guards)). A run pins its version. A changed definition reaches new runs only, so it can't weaken a run that is already under way.

## The run

The task's `procedure` field holds:

| Field | Holds |
| --- | --- |
| `name`, `version` | the definition it follows |
| `step`, `since` | the current step, and when the run entered it (`musterd`'s clock) |
| `round` | how many times the run has entered its current step (`audit` round 2 is a re-audit) |
| `head`, `heads` | the current head, and every head the run has seen (at most 64), so a late report of an old one is known as stale |
| `evidence` | the latest accepted evidence of each step, with who reported it and when: `{step: {fields, by, at, round}}` |
| `authors` | every agent that held the run's `work` step, and every agent that reported a new head while holding the run's claim or a spawned task's |
| `awaits` | the task a `task` step created, while the run is at that step |
| `decisions` | the decisions raised on the run: number, question, who raised it, the answer, who answered and when |
| `breaches` | how many breaches the run has recorded ([External checks](#external-checks)) |
| `ended` | set when the run ends or is detached, with how it ended |

The record is bounded: at most 16 steps of evidence, 20 decisions of at most 8 KiB each, and at most 64 authors. Earlier rounds' evidence lives only in the task's events, which keep every report.

**Starting a run:** `muster create ... --procedure pr --evidence issue=303`, or `muster procedure start ID pr --evidence issue=303` for a task that has none. The run starts at the first step. A task follows at most one run at a time. A run can't start on a closed task or an epic.

## Gates

`muster_core::decide_step` holds every rule, as `decide_claim` does for claims. Given the task, its run, the definition and the request, it returns the new run, the events to write, and, when a `task` step is entered, the task to create. The store writes the result as given and holds no rule of its own. A gate that doesn't hold changes nothing and answers exit 1 with a reason, except for a stale claim token, which is exit 4, as it is everywhere.

| Request | Accepted when | Effect |
| --- | --- | --- |
| `step pass ID STEP --evidence ...` | the run is at `STEP`; the caller is the one the step's `by` names; every field the step needs is present and of its type | the evidence is recorded; the run moves to `next`, or ends |
| `step fail ID STEP --reason TEXT` | as for a pass, but no evidence is needed | the run moves to `on_fail`, whose round goes up; a step with no `on_fail` can't fail |
| `step head ID --head SHA` | `SHA` is a head the run hasn't seen; by anyone | `SHA` becomes the run's head; if the run is past `on_new_head`, it goes back there and every pass from that step on is void; the reporter joins `authors` if it sent the run's claim token or a spawned task's |
| a `work` step's pass naming an unseen head | as for any pass | as `step head`, then the pass |
| any other pass or fail naming a head that isn't the run's current one | — | refused as stale (exit 1): report the new head first. `step head` with a head the run has seen before is refused too, unless `--force` (a branch reset to an earlier commit) |

- **A `task` step's verdict** is a pass or a failure of that step, sent with the claim token of the task the step created, by an agent not in `authors`. The verdict doesn't close the spawned task. Its holder closes it as usual. If the spawned task closes *without* a verdict (released and closed `wontfix`, say), the run stays at the step, and the orchestrator recreates it with `step retry ID STEP`, which starts a new round.
- **A `task` step's exclusion.** With `exclude = "authors"`, `musterd` refuses a claim of the spawned task by any agent in the run's `authors` (exit 1, "an author can't audit its own work"). This is a rule of `decide_claim`, so `ready` still lists the task: who may take it depends on who is asking.
- **Forced passes.** `--force` passes a `work` step without the claim token, for example when a worker opened its pull request and then died. It never passes a `task`, `decision` or `record` step. The event names who forced it, as every `--force` event does.
- **Retries.** `step retry ID STEP` re-enters the run's current step as a new round. For a `task` step, that means a new task, `(round N)` in its title, whose `serves` names the same run with the higher round. The orchestrator uses it when an auditor's task was lost.
- **A voided round's task stays as it is.** When a reset leaves a spawned task behind (an audit of a head that is no longer current), `musterd` doesn't close it: its verdict is refused as stale, its report still belongs to the head it audited, and the orchestrator closes it as `superseded`. The `step` notice of the reset names it. Re-entering the step creates the next round's task.

### Heads and authors

The head is what a run's checks are about, such as the commit at a pull request's tip. Each step that records a head records it as evidence, and a new head voids every gate that saw the old one: `on_new_head` names the earliest step that has to see the new head. In the PR procedure that is `ci`, so a push, a merge of `main` into the branch or an auditor's fix voids `ci` and `audit` together. This is today's rule that any later push needs a re-audit ([Pull requests](development/pull-requests.md#the-audit-status)), now kept by `musterd`.

`authors` exists so the run can tell who wrote a head. It gains the holder of every `work` step, and whoever reports a new head with the run's claim token or a spawned task's. An auditor that pushes a fix reports its head (`step head`, with its audit claim token), becomes an author, and so can't audit that head: the round it opens needs a fresh auditor. That is the convention the audits kept by hand on 2026-12-11 and 12, now a gate.

Muster can't see git. A push its author doesn't report is learned when someone else reports the new head, usually the orchestrator or a CI reporter, with no claim token, so the head's author is unknown and nobody joins `authors`. The gates still reset, so an unreported push skips no check. What Muster can't catch is an author that pushes, says nothing and then audits the next round. The audit procedure still has the auditor's report list its pushes. A head nobody reports at all is caught at the end: a merged head that isn't the audited head is a breach.

### Decisions

A decision is a question for a person, raised on the run: `muster decision raise ID --question - [--option TEXT]...`, by any agent, until the run passes its `decision` step. Raised later, it is refused; raise it as a new task instead. The question and the options are agent-written text, shown as data wherever they are shown ([Security](security.md#data)).

- **The `decision` step passes on its own** when the run enters it with every decision answered, and when the last open decision is answered. A run with none goes straight through.
- **Answering** is `muster decision answer ID N --answer -`, by a person ([below](#security)). `--send-back` answers and fails the step, which sends the run back to `on_fail`: this is how "change X before this merges" is said.
- A run waiting at a `decision` step is what the UI shows as **on you** ([below](#the-ui)). It tells "waits on the human" from "waits on the orchestrator" for tasks that follow a procedure, the question left open by [the UI design](ui/DESIGN.md#8-what-the-api-would-need), item 7.

### Ending, closing and detaching

- **The end closes the task.** Passing the last step closes the task as `done` in the same transaction, with the `work` step's report. The actor is whoever passed the step. If an agent still holds the claim, the claim ends as released and the holder is sent `taken_back`, as for any close another agent makes.
- **`close --outcome done` is refused while a run is live**, with `--force` too (exit 1, "the run is at `audit`"). Closing as `wontfix`, `duplicate` or `superseded` is allowed, and it ends the run as `abandoned`. Today's close gates are informal, and this makes them formal: a task that follows a procedure is done only when its procedure says so.
- **`muster procedure detach ID --reason TEXT`** ends the run as `detached`, by anyone, and leaves the task as it is, so a plain close can follow. It is an event and a `step` notice, so going around a procedure is never silent.

## External checks

CI, the audit's commit status, merges and issues live on GitHub, and **`musterd` never talks to GitHub**, as the roadmap's close-gates item decided ([Roadmap](roadmap.md#phase-4-scale-and-convenience)). A gate learns an outside fact from a client that reports it as evidence:

- **Who reports.** Anyone the step's `by` allows: the orchestrator, after reading `gh pr checks`; a worker, for its own `work` step; or a reporter that loops over open runs, reads GitHub and reports. A reporter is a client like any other. Whether the CLI should ship one (`muster report github`, calling `gh`) or leave it to scripts and `rex-agent` is [a question for the user](#questions-for-the-user).
- **What is checked.** The fields' presence and shape, and that the reported head is the run's current one. Muster checks the evidence's form, not its truth. Every report records its reporter and machine, so a false report is attributable. The UI marks each fact by source, as [wireframe 05](ui/DESIGN.md#05-task-detail-what-backs-this-close) asks: *enforced* (a gate `musterd` decided) or *reported by* an agent.
- **Breaches.** Some reports describe a fact that has already happened and broke the order: a `merge` recorded while the run is still at `decisions`, or a merged head that isn't the run's head. Refusing that report would leave Muster without the record, so a `record` step takes it anyway: it is the one exception to "the run is at `STEP`" and to "the current head". It records the evidence, ends the run as `breached`, writes a `step_breached` event and sends an urgent `step` notice. The task is not closed. The orchestrator then closes it with `--force` once a person has looked. A `check` step never takes a stale or out-of-order report. Those are refused.
- **May this merge?** `muster procedure gate ID merge` exits 0 when the run is at `merge` with every earlier gate passed for the current head, and exits 1 with the reason otherwise. It writes nothing. The orchestrator's merge script asks it before `gh pr merge`, so the question has one answer, kept by `musterd`. GitHub's ruleset and the `audit` commit status stay, as GitHub's own side of the gate. The two are compared at the `merge` step through the head.

## Readiness

A task with a live run is **ready only while its run is at a `work` step** (and everything else in [Lifecycle](lifecycle.md) holds). A task whose run waits on CI, an audit, a decision or a merge isn't handed to another worker, by `ready`, by `claim` with no id or by `rex-agent spawn --next`. `muster_core::assess` gains the rule. The UI shows such a task as *waiting* on its step.

A run that goes back to its `work` step (a CI failure, an audit's must-fix, a `--send-back`) makes the task ready again if nobody holds it, and subscribers get the usual `ready` notice. If its holder still holds it, the holder gets `sent_back` ([below](#events-and-notices)). Either way the fix starts with no message from the orchestrator. A worker that ends its turn to wait on CI then costs nothing: the run waits, and the worker hears if it has to come back.

## Concurrency

Every gate is one short transaction that writes the task record, so the rules of [Concurrency](concurrency.md) carry over: retries under the one policy, an idempotency key on every write, and reads in `READ ONLY` transactions. The new rules are written so that the transactions that could break them write the same record:

| Rule | Risk under snapshot isolation | How it's made safe |
| --- | --- | --- |
| A step passes once, for the current head | two reports, a pass and a new head, or a pass and a detach, commit at once | all of them write the task; one conflicts, and its retry sees the new step or head and is refused as stale |
| A step change and a claim | a claim reads "ready" while a pass moves the run off its `work` step | both write the task |
| A spawned task's verdict and its own close or reopen | the verdict reads the spawned task's claim while another agent closes or reopens it | the verdict, the close and the reopen of a task that `serves` a run all write both records: the spawned task, and the task it serves |
| An author can't claim the audit | `step head` adds an author while that author claims the spawned task: the claim writes the spawned task, the head report the served one | a claim of a task that `serves` a run also bumps the served task's `rev`, as a link bumps both ends, so the two conflict |
| Entering a `task` step creates one task | a retry, or two passes racing, would create two | the create runs in the transaction that moves the run, which writes the task; the loser's retry finds the run past the step |
| A definition's next version | two defines of one name | each `CREATE`s `[project, name, version + 1]`; `CREATE` refuses an existing id, so one retries and takes the next number |
| A run pins one version | a start reads version 3 while a define writes 4 | harmless: version 3 is immutable, and the run keeps it |

Creating a spawned task writes its project's record for its number, as every create does ([Data model](data-model.md)), so it contends with creates in the project. It adds no edge, so it never touches `counter:graph`: `serves` is a field, not a link. A report repeated with its idempotency key gets the first answer back. A report repeated with a new key, for the same step, head and fields as the evidence already recorded, writes nothing and answers 0, so a reporter that loops over open runs is safe to rerun.

## Events and notices

Every accepted change to a run is an event on its task, in the task's `task_rev` order, with the run's changed fields in `before` and `after`. The event `verb` set grows ([Versioning](versioning.md#cli-and-server-compatibility)) with `procedure_started`, `step_reported` (evidence accepted, no move), `step_passed`, `step_failed`, `step_reset` (a new head), `step_breached`, `decision_raised`, `decision_answered`, `procedure_detached` and `procedure_ended`. A refused report writes nothing, as any refused write does. Entering a `task` step also writes the spawned task's `created` event, and the end writes the task's `closed` event.

Three notice kinds join the set ([Notices](notices.md#notice-kinds)), each sent from those events by the notifier's usual path:

| Kind | To | Sent when |
| --- | --- | --- |
| `step` | subscribers that name it | A run passed, failed, reset, breached, was detached or ended. One line, such as `muster-118 pr: ci → audit (head 3f2a1c9)` |
| `decision` | subscribers that name it | A run reached its `decision` step with a question open, or a question was raised while the run was there |
| `sent_back` | the holder | The run went back to the holder's `work` step, with the reason |

`step` and `decision` are opt-in, as `claimed` and `health` are, because a busy project makes many. The orchestrator subscribes to `step`, and the person to `decision`, usually as `mac:human` with a webhook to a phone. For [webhook urgency](notices.md#webhook-filters-and-quiet-hours), `decision` and a breach's `step` are `urgent`, and the rest are `normal`. A spawned audit task is created ready, so the existing `ready` notice already tells the orchestrator to start an auditor.

## Security

The server enforces the claim token, `--force` and the machine token, and takes agent names within a machine at their word ([Security](security.md)). Procedures change none of that. The `by` rules guard against mistakes, as claim tokens do, not against a hostile agent on a trusted machine:

| `by` | How `musterd` decides | What stops a mistake |
| --- | --- | --- |
| `holder` | the task's claim token | as for `close` |
| `task_holder` | the spawned task's claim token, from an agent not in `authors` | the auditor needs the audit's token; an author can't claim the audit |
| `not_author` | the caller isn't in `authors` | a worker can't report its own merge |
| `anyone` | any agent | nothing; the reporter is recorded |
| `person` | the agent's name is `human`, and the request names no launcher (`Muster-Agent-Launcher` absent) | a worker under `rex-agent` or `muster run` sends its launcher, so it is refused; the CLI also refuses `decision answer` while `MUSTER_TASK` or `MUSTER_TOKEN` is set. An orchestrator must run under its own name (`MUSTER_AGENT`), not as `<machine>:human` |

- **"Only a person passes a user decision"** holds against every launched agent that is honest about its launcher. It does not hold against an agent that names itself `human` and sends no launcher: in Muster's model today, a person is an agent called `human`. [Draft ADR 0009](https://github.com/aacruzgon/muster/issues/162), people and roles for a shared Muster, would derive the person from a per-person token. `person` would then mean that person. It would be a boundary only where agents can't read that token, which on one user account they can. Until then, the `rex-agent` guard hook may also refuse `muster decision answer` from Claude workers. That is a belt, not the gate, since no gate may depend on Rex ([ADR 0007](decisions/0007-muster-outside-this-setup.md)).
- **A worker can't approve its own audit**, for three reasons: the verdict needs the audit task's claim token, an author can't claim the audit task, and an author's verdict is refused even with a token.
- **Definitions** are shared configuration. Today any machine may define one, as any machine may create a project. With ADR 0009 it would be a project owner's act. Definitions are immutable, and a run pins its version, so nobody can weaken a gate under a live run. Going around a run is `detach`, which leaves an event and a notice.
- **Text is data.** Questions, options, answers, reasons, `text` evidence and the spawned task's body are agent-written text. Briefs fence them as they fence a task's own text, and the run's evidence is never a source of instructions ([Security](security.md#data)). The `exclude` and `by` rules come only from the definition, never from evidence.
- **No new reach.** `musterd` calls nothing new: no GitHub, no scripts, no models. Notices travel through the existing adapters.

## Contract and schema

All of it is additive to `/v1` ([Versioning](versioning.md#cli-and-server-compatibility)), and it ships after Gate 3 as one contract change.

**API.** New operations:

| Operation | Request |
| --- | --- |
| `defineProcedure`, `listProcedures`, `getProcedure` | `POST /v1/projects/{key}/procedures`, `GET` the same, `GET /v1/projects/{key}/procedures/{name}[?version=N]` |
| `startProcedure`, `detachProcedure` | `POST /v1/tasks/{id}/procedure`, `POST /v1/tasks/{id}/procedure/detach` |
| `reportStep` | `POST /v1/tasks/{id}/procedure/steps/{step}`: `{"outcome": "pass" \| "fail" \| "head" \| "retry", "evidence": {...}, "reason": ...}`, with the claim token where the step needs one |
| `checkGate` | `GET /v1/tasks/{id}/procedure/gate/{step}`: whether the run could pass it now, and why not |
| `raiseDecision`, `answerDecision` | `POST /v1/tasks/{id}/procedure/decisions`, `POST /v1/tasks/{id}/procedure/decisions/{n}` |
| `listRuns` | `GET /v1/runs?project=&procedure=&step=`: live runs, with each task's step, round and `since`, for the board |

`TaskView` gains an optional `procedure` (`RunView`), and `muster show` prints it. `muster schema` gains `procedure` and `run`. These sets grow from their first release: the step kinds, the `by` values, the evidence types, how a run ended, and a report's outcome. They join the growing sets in Versioning, beside the event verbs and notice kinds they add to. No exit code and no problem type is new. A refused gate is exit 1, `bad-input`, with the reason in `detail`.

**CLI.** `muster procedure define FILE | list | show NAME | start ID NAME | detach ID --reason | gate ID STEP`; `muster step pass|fail ID STEP [--evidence k=v]... [--reason -] [--force]`, `muster step head ID --head SHA`, `muster step retry ID STEP`; `muster decision raise ID --question - [--option T]...`, `muster decision answer ID N --answer - [--send-back]`; and `muster create --procedure NAME --evidence k=v`.

**Schema.** One migration, `0008_procedures.surql`, by [Versioning's rules](versioning.md#schema-migrations):

```sql
-- procedure:['muster', 'pr', 3]: a project's definition, one record per version, never changed
DEFINE TABLE IF NOT EXISTS procedure SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS project    ON procedure TYPE record<project>;
DEFINE FIELD IF NOT EXISTS name       ON procedure TYPE string;
DEFINE FIELD IF NOT EXISTS version    ON procedure TYPE int ASSERT $value >= 1;
DEFINE FIELD IF NOT EXISTS definition ON procedure TYPE object FLEXIBLE;  -- checked by muster-core, as event.before is by the store
DEFINE FIELD IF NOT EXISTS defined_by ON procedure TYPE string;
DEFINE FIELD IF NOT EXISTS defined_at ON procedure TYPE datetime;
DEFINE EVENT IF NOT EXISTS procedure_immutable ON procedure
  WHEN $event = 'UPDATE' OR $event = 'DELETE' THEN { THROW 'procedures are never changed' };

-- task: the run it follows, and the run a spawned task serves
DEFINE FIELD IF NOT EXISTS procedure ON task TYPE option<object> FLEXIBLE;  -- muster_core::Run
DEFINE FIELD IF NOT EXISTS serves    ON task TYPE option<{ task: record<task>, step: string, round: int }>;
DEFINE INDEX IF NOT EXISTS task_run ON task FIELDS project, procedure.name, procedure.step;  -- listRuns
```

- `procedure` and `serves` are optional fields on a table with rows, so they need no `MIGRATE EXISTING ROWS`. `serves` is one literal object type, not an `option<object>` with a `DEFINE FIELD` for each sub-field as `claim` has: 4.0.1 refuses a required sub-field (`serves.task ON task TYPE record<task>`) on a `SCHEMAFULL` table with rows at compatibility level 4 ("add MIGRATE EXISTING ROWS"). The literal type takes a whole `{task, step, round}` or `NONE`, and refuses a missing, extra or mistyped key.
- The event `verb`, the notice `kind` and a subscription's `notices` widen with an `ALTER FIELD ... TYPE`, which, like [the agy kind](data-model.md#the-agy-kind), needs no named migration. Checked on 4.0.1 with rows, in the PR #307 audit: each `ALTER` is accepted, its verification finishes at once (`verb` and `kind` are listed in `guaranteed`), and the new values are written. The notice `kind`'s `UNIQUE` index `notice_once` doesn't stop a widening `ALTER`, and stays `ready`; a narrowing one is refused, as expected.
- A run's evidence has keys that vary by definition, so `procedure` is `FLEXIBLE`, as `event.before` is. `muster-core`'s `Run` decodes it, and a row that doesn't decode is an invariant violation (exit 9), as for any task record ([Data model](data-model.md)). Checked on 4.0.1 with rows, in the PR #307 audit: nested keys of any depth are kept, a value that isn't an object is refused, and `procedure` and `serves` are listed in `guaranteed` at once.
- `task_run` builds on a table with rows to `ready`, and 4.0.1's planner uses it (`IndexScan`) for a prefix by project, procedure name and step, and by project and procedure name; an update of `procedure.step` moves the task's entry, and a `NONE` run leaves no match. The contract task repeats the check at N4's scale, as the task status index was checked ([Data model](data-model.md#the-task-status-index)).
- The `procedure` table's guard refuses an `UPDATE` and a `DELETE` on 4.0.1, and a second `CREATE` of an existing version is refused ("already exists").

## The UI

- **Task detail** ([wireframe 05](ui/DESIGN.md#05-task-detail-what-backs-this-close)): the evidence ladder is the run. There is one rung per step, each marked *enforced* or *reported by* its reporter, with its head. Earlier rounds are folded, and breaches are drawn in the fail colour. The ladder's "audited head is the merged head" check becomes the `merge` gate, so the UI shows `musterd`'s verdict instead of computing its own.
- **Graph** ([wireframe 04](ui/DESIGN.md#04-dependency-graph-the-frontier)): each node with a run shows its step and round as a badge (`audit 2`). A node at a `decision` step is drawn as *on you* (the indigo diamond), and its leverage counts as the human's. A spawned task is drawn beside the task it serves, joined by a `serves` mark that is distinct from a `blocks` edge. A **by-step** mode lays the project's live runs out in one column per step of a procedure, from `listRuns`. That mode answers "where does each piece of work stand?"
- **Overview**: the needs-you queue gains the runs waiting at a `decision` step, and the horizon gains the runs that have sat at one step past a tolerance.

## The PR lifecycle

The [definition above](#definitions) is the first procedure, kept in this repository as `procedures/pr.toml` with the audit's body as `procedures/pr-audit.md` (the checklist in [Audit tasks](development/audit.md#audit-tasks)). A run, with the agent that does each part:

1. **Start.** The orchestrator creates the task with `--procedure pr --evidence issue=<n>`, so no task in the project lacks its issue link.
2. **`build`.** A worker claims the task (`rex-agent spawn --task`, or `muster run`), pushes, opens the draft pull request, and passes the step with `--evidence pr=<n> head=<sha> branch=<b>`. The worker may then stop. It needn't wait on CI.
3. **`ci`.** The orchestrator, or a reporter, passes or fails the step for the run's head. A failure sends the run back to `build`. The holder, if it is still there, gets `sent_back`. If not, the task is ready again.
4. **`audit`.** Entering the step creates `Audit PR #<n>: <title>`, labelled `audit`, which `serves` the run and is ready, so the orchestrator gets `ready` and spawns an auditor as today. An author's claim of it is refused. The auditor reports any fix it pushes with `step head`, which sends the run back to `ci` and opens a fresh round for another auditor. It gives its verdict with `step pass` or `step fail` and its audit token, and it sets the GitHub `audit` status on the same head as today.
5. **`decisions`.** Author and auditor raise what the user must decide while the run is earlier on. The run waits here until a person answers each one. With none, it passes straight through.
6. **`merge`.** The orchestrator's merge script asks `muster procedure gate ID merge`, merges, and records `--evidence merge=<sha> head=<sha>`. A merge recorded out of order, or of another head, is a breach.
7. **`issue`.** The orchestrator closes the issue (or finds the pull request closed it) and records `issue_closed=<n>`. The run ends, and `musterd` closes the task as `done` with the worker's report. Closing the spawned audit task stays a normal close by its holder or the orchestrator.

**The five slips of 2026-12-11 and 12, against this design:**

| Slip | With procedures |
| --- | --- |
| agy workers ended their turns to wait on CI | Waiting is the run's job. The worker passes `build` and may stop. A CI failure tells it (`sent_back`), or makes the task ready again |
| issues left open after a merge, and issues with no link to a task | `issue` is a step, so the run, and the task, can't end until it is recorded. The start requires the issue's number |
| the orchestrator stopped checking `rex-agent quota` | Not Muster's: a Muster gate may not depend on Rex. It belongs to `rex-agent spawn`, which could refuse when the quota is low |
| a worker asked by message to push a branch its prompt didn't allow | Still `rex-agent`'s grant. A run records each pull request's branch, so `rex-agent` could read the grant from the run instead of `gh pr view`, with the same four conditions |
| a reviewer wrote a must-fix change and needed a fresh review | Enforced: the reviewer's fix makes it an author, its head opens a new round, and an author can't claim or pass that round |

## Without Rex

Nothing here needs Rex, `rex-agent` or Tailscale. Every gate is a CLI or API request ([Muster without Rex](without-rex.md)).

- **`muster run`** passes the task's `work` step where it would otherwise close the task. With `--close-on-success`, exit 0 of a task with a run at a `work` step becomes `step pass`, with the report file as the step's report and evidence read from `MUSTER_EVIDENCE`, a file of `k=v` lines. Missing evidence is refused, and the task is released with a note saying why ([CLI and API](cli-and-api.md#muster-run)).
- **What `rex-agent` could add**, as convenience only: `spawn --next` taking ready audit tasks; a guard hook that reports an auditor's push as `step head` and refuses `decision answer` from workers; and the push grant read from the run.

## Building it

After Gate 3 and the ADR's acceptance, as Phase 4 tasks, in this order:

1. **Contract** (`contract`): `muster-core`'s `ProcedureDef`, `Run`, the step kinds and `decide_step` with its tests (a fixed-seed property test: no sequence of requests ends a run without every gate's evidence for the final head, and no author's verdict is ever accepted); `assess`'s readiness rule; `decide_claim`'s exclusion; the `Store` methods; the `muster-api` operations and views; `openapi.yaml`; and the migration, checked on 4.0.1 with rows.
2. **Store and server**: the SurrealDB store's transactions with the write-skew rows above, each raced as P0.5 raced the bumps, beside a control without the bump; the routes; and the end's close.
3. **Notices**: `step`, `decision` and `sent_back` in the notifier, with webhook urgency.
4. **CLI**: the commands, `muster run`'s `work` step, and `muster schema`.
5. **This deployment**: `procedures/pr.toml` and its audit body; AGENTS.md, the `muster` and `muster-dev` skills and the audit procedure rewritten to report evidence; `rex-agent`'s conveniences; and the orchestrator's merge script asking `gate`.
6. **UI**: the ladder from the run, the graph's badges and by-step mode, and the needs-you queue.

## Questions for the user

Each has a proposed answer above. These choices change the design if answered otherwise:

1. **The model.** Is the run a field on the task, with only agent work becoming tasks? Or should every step be a subtask?
2. **No `done` but by the run.** Should `close --outcome done` be refused while a run is live, even with `--force`, with `detach` as the way around it?
3. **Breaches.** Should a merge recorded out of order be taken and flagged, as proposed, or refused?
4. **A CI reporter.** Should the CLI ship a GitHub reporter (`muster report github`, calling `gh`, client side), or should reporting stay with the orchestrator and scripts?
5. **Decisions and `muster ask`.** Should the roadmap's `ask` and `answer` become decisions with an addressee, as one mechanism, or stay separate?
6. **Scope of definitions.** Should definitions belong to a project (proposed), or be global with project defaults? Should a project be able to set a default procedure for new tasks of a kind?
7. **`person` before ADR 0009.** Is "named `human` and sent by no launcher" enough for decisions until ADR 0009's people exist?
