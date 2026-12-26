# Procedures

**Status: accepted and built** ([ADR 0010](decisions/0010-procedures.md), accepted on 2026-12-12). All seven steps of [Building it](#building-it) are built: the types, rules, API and schema, then the store's transactions and the routes, the notices, the commands, the backups, this deployment's own procedure, and the UI. The user answered the design's questions on 2026-12-12, and this document follows those answers ([Decisions taken](#decisions-taken)). Where this document and the rest of the docs disagree, the rest describe Muster as it is.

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
| `decision` | an answer to every decision raised on the task, each from its addressee | passes on its own when none is open | `decisions` |
| `record` | evidence that something outside happened | whoever the step's `by` names | `merge`, `issue` |

A run ends when it passes its last step. `musterd` then closes the task as `done` in the same transaction, with the report of the `work` step's last pass (the run's `report`, [below](#the-run)).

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
by = "not_author"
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
breach = true                     # an out-of-order merge is recorded as a breach, not refused
next = "issue"

[[step]]
name = "issue"
kind = "record"
by = "not_author"
evidence = { issue_closed = "int" }
```

- **The vocabulary is fixed.** `exclude` is a set of names that grows: `authors` is the one there is, a definition that names another is refused, and a client shows one it doesn't know by its name ([Versioning](versioning.md#cli-and-server-compatibility)). There are five step kinds and five values of `by`: `holder`, `anyone`, `not_author`, `task_holder` and `person`. A `work` step is always `holder` and a `task` step `task_holder`. A `decision` step has no `by`: it passes on its own once no decision on the task is open, and each decision is answered by its addressee ([Decisions](#decisions)). Evidence fields have four types: `int`, `sha` (40 or 64 lowercase hex digits), `text` (at most 200 characters, no control characters) and `task` (a task id). Templates may use `{field}` for evidence already recorded, plus `{title}` and `{id}`. A `record` step may declare `breach = true`, and no other kind may ([External checks](#external-checks)). There are no expressions: a gate is a kind, a `by`, the fields it needs and that one flag. Like AIP, this makes every gate readable at a glance, and testable as a pure rule.
- **Checked when defined, refused with exit 1:** step names unique; every `next` and `on_fail` names a step; every step reachable from the first; the run can always end, since `next` never loops back and only `on_fail` and `on_new_head` move backwards; at most 16 steps; at most 32 evidence fields in each step and in `[start]`, each named as steps are (1 to 64 letters, digits, `_` or `-`); `head` names a `sha` field of some step; a template uses only fields that a step before it records; the body file is read by the CLI and sent inline, at most 64 KiB. A definition stores the body text, not its path, so a run never depends on the repository's current file.
- **A step without `next` is the last.** Passing it ends the run.
- **Immutable and versioned.** `musterd` writes a version as a new record, `CREATE procedure:['muster', 'pr', 3]`, and the schema refuses an update or a delete of it, as it does for events ([Data model](data-model.md#database-guards)). A run pins its version. A changed definition reaches new runs only, so it can't weaken a run that is already under way.

## The run

The task's `procedure` field holds:

| Field | Holds |
| --- | --- |
| `name`, `version` | the definition it follows |
| `step`, `since` | the current step, and when the run entered it (`musterd`'s clock) |
| `round`, `rounds` | how many times the run has entered its current step (`audit` round 2 is a re-audit), and each step it has entered |
| `head`, `heads` | the current head, and every head the run has seen (at most 64), so a late report of an old one is known as stale |
| `start` | the evidence the run started with |
| `evidence` | the latest accepted evidence of each step, with who reported it and when: `{step: {fields, by, at, round}}` |
| `report` | the report of the `work` step's last pass, which the run's end closes the task with |
| `authors` | every agent that held the run's `work` step, and every agent that reported a new head while holding the run's claim or a spawned task's |
| `awaits` | the task a `task` step created, while the run is at that step |
| `breaches` | how many breaches the run has recorded ([External checks](#external-checks)) |
| `ended` | set when the run ends or is detached, with how it ended |

The record is bounded: at most 16 steps of evidence and the start's, each of at most 32 declared fields, and a step's also with the definition's `head` field when it doesn't declare that one; a report as large as a close's; and at most 64 authors and 64 heads. A field takes at most 870 bytes as JSON (a name of 64, 200 characters of 4 bytes, and 6 of punctuation), so the declared fields are at most 17 × 32 × 870 bytes, about 473 KB, and a run without its report stays under 500 KB ([its commit](concurrency.md#how-muster-store-talks-to-surrealdb) stays under the reply limit too). A 65th head is refused (exit 1, "the run has seen 64 heads"): detach the run and start a new one. Earlier rounds' evidence and reports live only in the task's events, which keep every report. Decisions aren't part of the run: they belong to the task, so any task can have them ([Decisions](#decisions)).

**Starting a run:** `muster create ... --procedure pr --evidence issue=303`, or `muster procedure start ID pr --evidence issue=303` for a task that has none. The run starts at the first step. A task follows at most one live run at a time. A run can't start on a closed task or an epic. A task whose run ended or was detached, and which was reopened, may start a new run, which replaces the old one in the `procedure` field; the old one stays in the task's events. No project has a default procedure: a task follows one only when its creator or `procedure start` names it.

## Gates

`muster_core::decide_step` holds every rule, as `decide_claim` does for claims. Given the task, its run, the definition and the request, it returns the new run, the events to write, and, when a `task` step is entered, the task to create. The store writes the result as given and holds no rule of its own. A gate that doesn't hold changes nothing and answers exit 1 with a reason, except for a stale claim token, which is exit 4, as it is everywhere.

| Request | Accepted when | Effect |
| --- | --- | --- |
| `step pass ID STEP --evidence ...` | the run is at `STEP`; the caller is the one the step's `by` names; every field the step needs is present and of its type; for a `work` step, a report (`--report -`) | the evidence, and a `work` step's report, are recorded; the run moves to `next`, or ends |
| `step fail ID STEP --reason TEXT` | as for a pass, but no evidence is needed | the run moves to `on_fail`, whose round goes up; a step with no `on_fail` can't fail |
| `step head ID --head SHA` | `SHA` is a head the run hasn't seen, and the run has seen fewer than 64; by anyone. The run's current head again is a repeat ([below](#what-step-2-settled)) | `SHA` becomes the run's head; if the run is past `on_new_head`, it goes back there and every pass from that step on is void; the reporter joins `authors` if it sent the run's claim token or a spawned task's |
| a `work` step's pass naming an unseen head | as for any pass | as `step head`, then the pass |
| any other pass or fail naming a head that isn't the run's current one | — | refused as stale (exit 1): report the new head first. `step head` with a head the run has seen before is refused too, unless `--force` (a branch reset to an earlier commit) |

- **A `task` step's verdict** is a pass or a failure of that step, sent with the claim token of the task the step created, by an agent not in `authors`. The verdict doesn't close the spawned task. Its holder closes it as usual. If the spawned task closes *without* a verdict (released and closed `wontfix`, say), the run stays at the step, and the orchestrator recreates it with `step retry ID STEP`, which starts a new round.
- **A `task` step's exclusion.** With `exclude = "authors"`, `musterd` refuses a claim of the spawned task by any agent in the run's `authors` (exit 1, "an author can't audit its own work"). This is a rule of `decide_claim`, so `ready` still lists the task: who may take it depends on who is asking. **`claim` with no id skips an excluded candidate**, as it skips one lost to a race: it judges each candidate in `ready`'s order with the claimer's name and claims the first it may take, so `rex-agent spawn --next` never stops at an audit its worker may not take. Today it moves past races only ([`muster-store/src/claim.rs`](../crates/muster-store/src/claim.rs)); a candidate refused by the exclusion is passed over in the same loop, and the claim answers 2 only when no candidate is left.
- **Forced passes.** `--force` passes a `work` step without the claim token, for example when a worker opened its pull request and then died. Whoever forces it gives the evidence and the report. It never passes a `task`, `decision` or `record` step. The event names who forced it, as every `--force` event does. This is how a dead worker's task is recovered, now that `close --force --outcome done` is refused while a run is live ([below](#ending-closing-and-detaching)).
- **Retries.** `step retry ID STEP` re-enters the run's current step as a new round. For a `task` step, that means a new task, `(round N)` in its title, whose `serves` names the same run with the higher round. The orchestrator uses it when an auditor's task was lost.
- **A spawned task outlives its round only as a record.** A spawned task is **void** once the run it serves has left its step, moved to another round, ended or been detached, whether its own verdict moved the run or something else did. A void task is never ready, so no auditor is started on a superseded head. In the transaction that voids it (a reset, a retry, a detach, a breach or an abandoning close), `musterd` closes it as `superseded` if nobody holds it. If an agent holds it, its verdict is refused as stale, its holder is sent `sent_back` naming the void round, and the holder closes it as `superseded`, or the orchestrator does with `--force`. Its report, if it wrote one, still belongs to the head it audited. Re-entering the step creates the next round's task. `reopen` of a void spawned task is refused (exit 1, "its round is void"), since nothing would claim or close it again. A new round has its own task, from entering the step again or from `step retry`.
- **A void task is never left `open` or `blocked` without a holder.** Whatever would end its claim and leave it `open` or `blocked` (a release, the reaper, `expire-all`, a block) closes it as `superseded` instead, in the same transaction. So an auditor that dies, before or after its verdict, leaves no open task behind, and one that was only asleep finds its claim gone (exit 4). A holder or an orchestrator that closes it first chooses the outcome, `done` for an audit that gave its verdict.
- **A step and an expired claim.** A `work` step's pass or failure with the claim token, or a `task` step's verdict with the spawned task's, revives an expired claim, as `close` does ([Concurrency](concurrency.md)): it is accepted if nobody took the claimed task since, and answers exit 4 if someone did. So an auditor's late verdict counts unless another agent took the audit task, or its round is void.

### What step 2 settled

The design left these open, or two of its rules met. Each is the reading that lets the least through:

- **The current head reported again** changes nothing and is no error, as any repeated report. It counts only if it names an author nobody had named: an auditor pushed, somebody else reported the head first, and the auditor then reports it with its token. It joins `authors`. If it has passed a gate for that head meanwhile, that pass was an author's, so the run goes back as for a new head.
- **A void round's token still names an author.** `musterd` ends that claim itself, so its holder may report the head it pushed after its task was closed under it. While a round is live, a stale token is exit 4, as everywhere.
- **A void round is only a step's the run is at.** A `task` step's verdict when the run is elsewhere is refused as the wrong step (`the run is at ci, not audit`), a voided audit's included, unless the caller is refused first (an author's pass, `--force`) or repeats the accepted verdict. `the spawned task's round is void` is the answer when the run is at the step and the token is an earlier round's.
- **`reportStep`'s `{step}` isn't read for a new head,** which isn't about a step: its reporter can't know where the run is by then. Every other outcome names the current step.
- **A report takes only what it records.** A `report` with anything but a `work` step's pass, a `reason` with anything but a failure, and a field the step doesn't declare are refused (exit 1), so nobody takes them for kept. A failure may name the fields of a pass, and only its head is used.
- **A repeat of the run's last report** answers 0 though the run has ended, and needs only the token that gave it, since the run's end released that claim.
- **A second, different report of a passed `breach` step,** for the head that was merged, is refused (`the run is at issue, not merge`), and the accepted evidence stays. One of another head is a breach.
- **Decisions:** the 8 KiB holds for a question with its options, and again for its answer. A question takes at most 10 options, none of them empty: without that an option would cost nothing, and a request could make a task's decisions as large as its size allows, which every write of the run writes again. With 20 held, a new one takes the place of the oldest answered one, which stays in the events; 20 open ones refuse it. A number is never used twice. A run with several `decision` steps takes questions until it has passed the last. A task with no live run, a closed one included, takes them at any time.
- **A spawned task** takes the priority of the task it serves, and a title past 200 characters is cut, its `(round N)` kept.
- **A claim that a report revives** gets the server's default lease.
- **The report's note.** The run's end keeps its report as a `report` note too, as any close does, by whoever passed the `work` step.

### Heads and authors

The head is what a run's checks are about, such as the commit at a pull request's tip. Each step that records a head records it as evidence, and a new head voids every gate that saw the old one: `on_new_head` names the earliest step that has to see the new head. In the PR procedure that is `ci`, so a push, a merge of `main` into the branch or an auditor's fix voids `ci` and `audit` together. This is today's rule that any later push needs a re-audit ([Pull requests](development/pull-requests.md#the-audit-status)), now kept by `musterd`.

`authors` exists so the run can tell who wrote a head. It gains the holder of every `work` step, and whoever reports a new head with the run's claim token or a spawned task's. An auditor that pushes a fix reports its head (`step head`, with its audit claim token), becomes an author, and so can't audit that head: the round it opens needs a fresh auditor. That is the convention the audits kept by hand on 2026-12-11 and 12, now a gate.

Muster can't see git. A push its author doesn't report is learned when someone else reports the new head, usually the orchestrator or a CI reporter, with no claim token, so the head's author is unknown and nobody joins `authors`. The gates still reset, so an unreported push skips no check. What Muster can't catch is an author that pushes, says nothing and then audits the next round. The audit procedure still has the auditor's report list its pushes. A head nobody reports at all is caught at the end: a merged head that isn't the audited head is a breach.

### Decisions

A decision is a question raised on a task, with an **addressee**: who must answer it. It is one mechanism for every task, with or without a run, and it is what the roadmap's `muster ask` and `muster answer` become ([Roadmap](roadmap.md#phase-4-scale-and-convenience)). A decision lives on its task, in the task's `decisions` field, not in a run.

- **Raising** is `muster decision raise ID --question - [--to ADDRESSEE] [--option TEXT]...`, by any agent. The addressee is `person` (the default: the user, by the [`person` rule](#security)) or an agent's name, such as the orchestrator's. On a task with a live run, raising is refused once the run has passed its `decision` step (exit 1): a question that late is raised as a new task instead. A task holds at most 20 decisions, of at most 8 KiB each, a question with at most 10 non-empty options; earlier ones stay in its events. The question and the options are agent-written text, shown as data wherever they are shown ([Security](security.md#data)).
- **Answering** is `muster decision answer ID N --answer -`, by the addressee: a person for `person`, or the named agent (or a person, who may answer any decision). The asker is sent an `answered` notice with the answer, through its inbox ([below](#events-and-notices)). An open decision doesn't change the task's status or readiness. A worker that can't go on without the answer blocks its task, as today (`block --on person`).
- **The `decision` step passes on its own** when the run enters it with no decision open on the task, and when the last open one is answered. A run with none goes straight through. `--send-back` answers a decision and fails the `decision` step in one transaction, which sends the run back to `on_fail`: this is how "change X before this merges" is said. The step fails even when that answers the last open decision, and any other stays open. `--send-back` is accepted only while the run is at a `decision` step that has an `on_fail`. Anywhere else, a task with no live run included, it is refused (exit 1, such as "the run is at `ci`, not `decisions`") and the answer isn't recorded either. To ask for a change while the run is earlier, leave the decision open: the run waits at `decisions` for it, and is sent back from there.
- **Who is waited on.** A task with an open decision waits on its addressee, which tells "waits on the human" from "waits on the orchestrator" for every task, the question left open by [the UI design](ui/DESIGN.md#8-what-the-api-would-need), item 7. A run at its `decision` step with a decision open to `person` is what the UI shows as **on you** ([below](#the-ui)).

### Ending, closing and detaching

- **The end closes the task.** Passing the last step closes the task as `done` in the same transaction, with the run's `report`, from the `work` step's last pass. The actor is whoever passed the step. If an agent still holds the claim, the claim ends as released and the holder is sent `taken_back`, as for any close another agent makes.
- **`close --outcome done` is refused while a run is live**, with `--force` too (exit 1, "the run is at `audit`"). Closing as `wontfix`, `duplicate` or `superseded` is allowed, and it ends the run as `abandoned`. Today's close gates are informal, and this makes them formal: a task that follows a procedure is done only when its procedure says so. There are two ways around it. A dead worker's task is moved on with `step pass ID build --force` ([Gates](#gates)), and the run then closes the task at its end. Or the run is detached, and a plain close follows. [Lifecycle](lifecycle.md) describes this recovery.
- **`muster procedure detach ID --reason TEXT`** ends the run as `detached`, by anyone, and leaves the task as it is, so a plain close can follow. It is an event and a `step` notice, so going around a procedure is never silent.
- **Orphans.** A detach, a breach or an abandoning close voids the task the run `awaits`: `musterd` closes it as `superseded` in the same transaction if nobody holds it, and otherwise sends its holder `sent_back`, as for a [voided round](#gates).

## External checks

CI, the audit's commit status, merges and issues live on GitHub, and **`musterd` never talks to GitHub**, as the roadmap's close-gates item decided ([Roadmap](roadmap.md#phase-4-scale-and-convenience)). A gate learns an outside fact from a client that reports it as evidence:

- **Who reports.** Anyone the step's `by` allows: the orchestrator, after reading `gh pr checks`; a worker, for its own `work` step; or a script that loops over open runs, reads GitHub and reports. A reporter is a client like any other. The first slice ships no GitHub reporter in the CLI: reporting stays with the orchestrator and scripts. `muster report github` is built only if such scripts multiply ([Decisions taken](#decisions-taken), 4).
- **What is checked.** The fields' presence and shape, and that the reported head is the run's current one. Muster checks the evidence's form, not its truth. Every report records its reporter and machine, so a false report is attributable. The UI marks each fact by source, as [wireframe 05](ui/DESIGN.md#05-task-detail-what-backs-this-close) asks: *enforced* (a gate `musterd` decided) or *reported by* an agent.
- **Breaches, only where a step declares them.** Some reports describe a fact that has already happened and broke the order: a `merge` recorded while the run is still at `decisions`, or a merged head that isn't the run's head. Refusing that report would leave Muster without the record, so a `record` step that declares `breach = true` takes it anyway: it is the one exception to "the run is at `STEP`" and to "the current head". It records the evidence, ends the run as `breached`, writes a `step_breached` event and sends an urgent `step` notice. The task is not closed. Once a person has looked, the orchestrator closes it with `--force`: an ended run is no longer live, so `done` is allowed again. In the PR procedure only `merge` declares it, since a merge can't be undone and its record matters most.
- **Every other out-of-order report is refused** (exit 1, "the run is at `decisions`, not `issue`"): a `check` step's, and a `record` step's without `breach = true`. In the PR procedure that is `issue`: GitHub closes the issue when the pull request merges, and a person may close it early, so a reporter can see it closed before the run reaches `issue`. Refusing costs nothing, because the fact stays true: the reporter reports it again once the merge is recorded and the run is at `issue`, and the reporter that loops over open runs does so on its next pass.
- **May this merge?** `muster procedure gate ID merge` exits 0 when the run is at `merge` with every earlier gate passed for the current head and the step's `by` rule lets the caller report it, so an author of the change is told no. It exits 1 with the reason otherwise, and writes nothing. It asks for no claim token: a step that takes one still refuses a report without it. The orchestrator's merge script asks it before `gh pr merge`, so the question has one answer, kept by `musterd`. GitHub's ruleset and the `audit` commit status stay, as GitHub's own side of the gate. The two are compared at the `merge` step through the head.

## Readiness

A task with a live run is **ready only while its run is at a `work` step** (and everything else in [Lifecycle](lifecycle.md) holds). A task whose run waits on CI, an audit, a decision or a merge isn't handed to another worker, by `ready`, by `claim` with no id or by `rex-agent spawn --next`. `muster_core::assess` gains the rule. The UI shows such a task as *waiting* on its step. A spawned task is ready only while it isn't [void](#gates): while the run it serves is at its step, in its round, and live.

A run that goes back to its `work` step (a CI failure, an audit's must-fix, a `--send-back`) makes the task ready again if nobody holds it, and subscribers get the usual `ready` notice. If its holder still holds it, the holder gets `sent_back` ([below](#events-and-notices)). Either way the fix starts with no message from the orchestrator. A worker that ends its turn to wait on CI then costs nothing: the run waits, and the worker hears if it has to come back.

## Concurrency

Every gate is one short transaction that writes the task record, so the rules of [Concurrency](concurrency.md) carry over: retries under the one policy, an idempotency key on every write, and reads in `READ ONLY` transactions. The new rules are written so that the transactions that could break them write the same record:

| Rule | Risk under snapshot isolation | How it's made safe |
| --- | --- | --- |
| A step passes once, for the current head | two reports, a pass and a new head, or a pass and a detach, commit at once | all of them write the task; one conflicts, and its retry sees the new step or head and is refused as stale |
| A step change and a claim | a claim reads "ready" while a pass moves the run off its `work` step | both write the task |
| A spawned task's verdict and its own close or reopen | the verdict reads the spawned task's claim while another agent closes or reopens it | the verdict, the close and the reopen of a task that `serves` a run all write both records: the spawned task, and the task it serves. Only the reopen needs the second: a verdict and a close share the spawned task itself, so the served task's bump on a close, and on a run's own end, is a safety margin that no test needs |
| An author can't claim the audit | `step head` adds an author while that author claims the spawned task: the claim writes the spawned task, the head report the served one | a claim of a task that `serves` a run also bumps the served task's `rev`, as a link bumps both ends, so the two conflict |
| Entering a `task` step creates one task | a retry, or two passes racing, would create two | the create runs in the transaction that moves the run, which writes the task; the loser's retry finds the run past the step |
| A void spawned task is never claimed or reopened | a reset, retry, detach or abandoning close voids the spawned task while an auditor claims it, or while another agent reopens it | the voiding transaction writes the served task, and the spawned one if it isn't closed (it closes it, or sends its holder `sent_back`), and the claim and the reopen write both records, as in the rows above; one conflicts, and its retry sees the task closed or void |
| A void spawned task isn't left unheld | a release or the reaper reads the run still at its step while another transaction moves it | the voiding transaction writes the spawned task, as in the row above, and so do the release and the expiry; one conflicts, and its retry sees the task void and closes it |
| A decision step passes only with none open | a decision is raised while the last open one is answered and the step passes | raising and answering write the task; the raise's retry sees the run past its `decision` step and is refused |
| A step under a claim token and that claim's expiry | the reaper expires the claim while its holder passes or fails the step | both write the claimed task (a verdict, the spawned one and the one it serves); the step's retry revives the claim if nobody took it, or answers exit 4 |
| A definition's next version | two defines of one name | each `CREATE`s `[project, name, version + 1]`; `CREATE` refuses an existing id, so one retries and takes the next number |
| A run pins one version | a start reads version 3 while a define writes 4 | harmless: version 3 is immutable, and the run keeps it |

Each row is raced through the store ([`procedure_races.rs`](../crates/muster-store/tests/procedure_races.rs)): both writes are held inside their transactions until both have read, decided and written, 25 times in CI. One always conflicts, in either order, and the rule holds. The store's two writes also run one after the other, in both orders, and the rule holds. Beside each race is a control, the same two writes by hand without the record they share: both commit, and the rule is broken, 25 of 25 times in each. A control checks what the store checks where a write by hand can, so each also runs one after the other in both orders; what it shows depends on whether the rule holds then:

- **Seven keep the rule in both orders**, so only the race breaks it: two passes of a step, a pass and a new head, a pass and a detach, a reopen and a detach, a question and the last answer, two defines, and a claim and a forced pass. Each hand-written write reads what the other writes and writes only records the other doesn't. The reopen's race fails without the reopen's bump of the served task. The other six have no bump to take out: both writes are of the run's own task or, for two defines, of the same new `procedure` record. For those six the control is the evidence that the race could see a skew.
- **Six keep it in one order**, because a hand-written side leaves out a write the rule needs. A release, the reaper's expiry and `expire-all` beside a detach, and a verdict beside its claim's expiry, can end with the audit open and unheld. A verdict beside a close can end with the verdict not counted in the closed audit's revision. An author's claim beside the head report that names it can end with an author holding the audit. With the void round's bump of a held task ([`void_rounds`](../crates/muster-store/src/run.rs)) out of the store, the first four races let both writes commit at once. The verdict and the close then still conflict on the served task, and only the revision check fails; with the close's bump out as well, both commit. With the claim's bump of the served task out, the author's claim and the head report both commit.
- **One keeps it in neither order:** a claim beside a void round. Its hand-written claim has no check that finds the round void, and the detach by hand doesn't close the audit, so the control shows only that two writes sharing nothing both commit. The store's two share the audit, which the detach closes while nobody holds it, and the served task, which the claim bumps; both commit at once only with both of those writes out. Without the void round's bump of a held task they still conflict, and only the revision check fails.

Taking out the served task's bump on a close, on a run's own end, or both, fails no race: it is a safety margin, which the rule would need only if a close and a verdict stopped sharing the spawned task. Every statement above about a bump is from a run of that mutant against the 15 tests (`expire-all`'s with the expiry, which shares its test and fails first, skipped).

Creating a spawned task writes its project's record for its number, as every create does ([Data model](data-model.md)), so it contends with creates in the project. It adds no edge: `serves` is a field, not a link. A report repeated with its idempotency key gets the first answer back. A report repeated with a new key, for the same step, head and fields as the evidence already recorded, writes nothing and answers 0, so a reporter that loops over open runs is safe to rerun.

## Events and notices

Every accepted change to a run is an event on its task, in the task's `task_rev` order, with the run's changed fields in `before` and `after`, and its `step`, `round` and `ended` in `after` whether they changed or not. The event `verb` set grows ([Versioning](versioning.md#cli-and-server-compatibility)) with `procedure_started`, `step_reported` (evidence accepted, no move), `step_passed`, `step_failed`, `step_reset` (a new head, or a retry), `step_breached`, `procedure_detached` and `procedure_ended`, and, for decisions on any task, `decision_raised` and `decision_answered`. A refused report writes nothing, as any refused write does. Entering a `task` step also writes the spawned task's `created` event, closing a void spawned task writes its `closed` event, and the end writes the task's `closed` event beside the last `step_passed`. An abandoning close writes `procedure_ended` beside its `closed` event. So `procedure_ended` means an abandoned run only, whatever its name suggests: a run's normal end is its last `step_passed` with the task's `closed` event, and a detach is `procedure_detached`.

Four notice kinds join the set ([Notices](notices.md#notice-kinds)), each sent from those events by the notifier's usual path:

| Kind | To | Sent when |
| --- | --- | --- |
| `step` | subscribers that name it | A run passed, failed, reset, breached, was detached or ended. One line, such as `muster-118 pr: ci → audit (head 3f2a1c9)` |
| `decision` | the addressee, if it is an agent; for `person`, subscribers that name it | A decision was raised. For `person`, also when a run reaches its `decision` step with one open |
| `answered` | the asker | Its decision was answered, with the answer: the notice [Notices](notices.md#notice-kinds) reserved for `muster ask` |
| `sent_back` | the holder | The run went back to the holder's `work` step, or voided the spawned task it holds, with the reason |

`step`, and `decision` for `person`, are opt-in, as `claimed` and `health` are, because a busy project makes many. The orchestrator subscribes to `step`, and the person to `decision`, usually as `mac:human` with a webhook to a phone. `answered`, `sent_back` and a `decision` to a named agent follow their recipient, as the holder-only kinds do, and can't be subscribed to. For [webhook urgency](notices.md#webhook-filters-and-quiet-hours), `decision` and a breach's `step` are `urgent`, and the rest are `normal`. A spawned audit task is created ready, so the existing `ready` notice already tells the orchestrator to start an auditor. `ready` has one more trigger for this: a run that comes to a `work` step, sent back or on its way, makes its task ready if nobody holds it ([Readiness](#readiness)).

### What step 3 settled

The design left these open. The user decided on `ready` and on quiet hours on 2026-12-23, after the audit of PR #798, and kept the rest as built:

- **What the lines say is stored with the notice,** in a `detail` field of at most 200 characters (migration `0015`): the event itself holds only what changed, so an inbox that read it back would have to read the task's history for each line.
- **An auditor whose own verdict ends its audit's round isn't sent `sent_back`,** whether it passed or failed the step, though it still holds the audit. Only what somebody else did to the round is: a new head, a retry, a breach, a detach, an abandoning close. A new head the auditor reported itself counts among them, since the round it opens needs a fresh auditor.
- **`ready` is sent whenever a run comes to a `work` step from a step of another kind,** and nobody holds the task: sent back, or passed on to a later `work` step. A detach and a breach can leave a task ready too, and send only their `step`: a person should look first. Its holder isn't told of a later `work` step.
- **A `decision` obeys quiet hours,** though it is urgent: one raised in them is never pushed, and waits in the inbox. A webhook setting that lets decisions through is a task of its own.
- **A retry of a `work` step** sends its holder `sent_back`, since its round starts again. With no holder the task was ready already, so nothing says `ready` again.
- **A run sent back through a `decision` step** sends `sent_back` or `ready` when it is at a `work` step again: in the same commit if the `decision` step passes on its own, and otherwise with the answer that lets it on. The reason is the one it was sent back for.
- **For `person`, a run that reaches its `decision` step** makes one notice, which names every open decision by its number.
- **Nobody is left out for its own act:** an agent that answers its own question is sent `answered`.

## Security

The server enforces the claim token, `--force` and the machine token, and takes agent names within a machine at their word ([Security](security.md)). Procedures change none of that. The `by` rules guard against mistakes, as claim tokens do, not against a hostile agent on a trusted machine:

| `by` | How `musterd` decides | What stops a mistake |
| --- | --- | --- |
| `holder` | the task's claim token | as for `close` |
| `task_holder` | the spawned task's claim token, from an agent not in `authors` | the auditor needs the audit's token; an author can't claim the audit |
| `not_author` | the caller isn't in `authors` | a worker can't report its own merge |
| `anyone` | any agent | nothing; the reporter is recorded |
| `person` | the agent's name is `human`, and the request names no launcher (`Muster-Agent-Launcher` absent) | a worker under `rex-agent` or `muster run` sends its launcher, so it is refused; the CLI also refuses `decision answer` of a decision to `person` while `MUSTER_TASK` or `MUSTER_TOKEN` is set. An orchestrator must run under its own name (`MUSTER_AGENT`), not as `<machine>:human` |

- **"Only a person passes a user decision"** holds against every launched agent that is honest about its launcher. It does not hold against an agent that names itself `human` and sends no launcher: in Muster's model today, a person is an agent called `human`. The user decided on 2026-12-12 that this is enough, as a guard against mistakes, **provided orchestrator sessions set `MUSTER_AGENT`**. An orchestrator isn't launched by `rex-agent` or `muster run`, so it sends no launcher, and without `MUSTER_AGENT` the CLI names it `<machine>:human` ([`crates/muster/src/config.rs`](../crates/muster/src/config.rs)): it would pass as the user. The orchestrator's part of the [`muster` skill](../.claude/skills/muster/SKILL.md#the-orchestrators-loop) says to set it, to the name `rex-agent` already subscribes it under ([rex-agent integration](rex-agent-integration.md#notifications)), and how in a Claude Code session.
- **A decision to a named agent** is answered by that agent or by a person. Its addressee is the asker's choice, so it guards against nothing more than a mistake, as `not_author` does. [Draft ADR 0009](https://github.com/aacruzgon/muster/issues/162), people and roles for a shared Muster, would derive the person from a per-person token. `person` would then mean that person. It would be a boundary only where agents can't read that token, which on one user account they can. Until then, the `rex-agent` guard hook also refuses `muster decision answer` of a decision to `person` from Claude and Antigravity workers. That is a belt, not the gate, since no gate may depend on Rex ([ADR 0007](decisions/0007-muster-outside-this-setup.md)).
- **A worker can't approve its own audit**, for three reasons: the verdict needs the audit task's claim token, an author can't claim the audit task, and an author's verdict is refused even with a token.
- **Definitions** are shared configuration. Today any machine may define one, as any machine may create a project. With ADR 0009 it would be a project owner's act. Definitions are immutable, and a run pins its version, so nobody can weaken a gate under a live run. Going around a run is `detach`, which leaves an event and a notice.
- **Text is data.** Questions, options, answers, reasons, `text` evidence and the spawned task's body are agent-written text. Briefs fence them as they fence a task's own text, and the run's evidence is never a source of instructions ([Security](security.md#data)). The `exclude` and `by` rules come only from the definition, never from evidence.
- **No new reach.** `musterd` calls nothing new: no GitHub, no scripts, no models. Notices travel through the existing adapters.

## Contract and schema

All of it is additive to `/v1` ([Versioning](versioning.md#cli-and-server-compatibility)), which shipped when Gate 3 passed, once the export asks for its new lines ([below](#export)). Procedures ship as one contract change.

**API.** New operations:

| Operation | Request |
| --- | --- |
| `defineProcedure`, `listProcedures`, `getProcedure` | `POST /v1/projects/{key}/procedures`, `GET` the same, `GET /v1/projects/{key}/procedures/{name}[?version=N]` |
| `startProcedure`, `detachProcedure` | `POST /v1/tasks/{id}/procedure`, `POST /v1/tasks/{id}/procedure/detach` |
| `reportStep` | `POST /v1/tasks/{id}/procedure/steps/{step}`: `{"outcome": "pass" \| "fail" \| "head" \| "retry", "evidence": {...}, "report": ..., "reason": ...}` (`report` for a `work` step's pass), with the claim token where the step needs one |
| `checkGate` | `GET /v1/tasks/{id}/procedure/gate/{step}`: whether the caller could pass it now, and why not |
| `raiseDecision`, `answerDecision` | `POST /v1/tasks/{id}/decisions`, `POST /v1/tasks/{id}/decisions/{n}`: on any task, with or without a run |
| `listRuns` | `GET /v1/runs?project=&procedure=&step=`: live runs, with each task's step, round and `since`, for the board |
| `exportTasks` (today's) | gains two optional query parameters: `GET /v1/export?procedures=true`, which adds the `procedure` lines ([below](#export)), and `?project=P`, which exports one project ([Export, import and restore](#export-import-and-restore)) |
| `importTasks` (today's) | the same request. Its answer, `ImportReport`, gains `procedures`, how many definitions it created, and `skipped_links`, the links it left out ([Export, import and restore](#export-import-and-restore)) |

`TaskView` gains an optional `procedure` (`RunView`) and `decisions`, and `muster show` prints them. `muster schema` gains `procedure` and `run`. These sets grow from their first release: the step kinds, the `by` values, the evidence types, how a run ended, and a report's outcome. They join the growing sets in Versioning, beside the event verbs and notice kinds they add to. No exit code and no problem type is new. A refused gate is exit 1, `bad-input`, with the reason in `detail`.

**CLI.** `muster procedure define FILE | list [--runs] [--step S] | show NAME | start ID NAME | detach ID --reason | gate ID STEP`; `muster step pass|fail ID STEP [--evidence k=v]... [--report -] [--reason -] [--force]`, `muster step head ID --head SHA`, `muster step retry ID STEP`; `muster decision raise ID --question - [--to ADDRESSEE] [--option T]...`, `muster decision answer ID N --answer - [--send-back]`; and `muster create --procedure NAME --evidence k=v`.

**Schema.** The schema changes go in one migration under [Versioning's rules](versioning.md#schema-migrations). Use the next free migration number (`0011` or later at the time of writing).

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
DEFINE INDEX IF NOT EXISTS task_run ON task FIELDS project, procedure.name, procedure.step;
-- 0013: the tasks a run spawned, whatever their round
DEFINE INDEX IF NOT EXISTS task_serves ON task FIELDS serves.task;

-- task: its decisions, with or without a run (muster_core::Decision)
DEFINE FIELD IF NOT EXISTS decisions ON task TYPE option<array<{
  n: int, question: string, options: array<string>, to: string, by: string, at: datetime,
  answer: option<string>, answered_by: option<string>, answered_at: option<datetime>
}>> ASSERT $value = NONE OR array::len($value) <= 20;
```

- `decisions` caps its length with an `ASSERT`, not with a bounded array type: on 4.0.1, `array<T, N>` takes exactly `N` elements, not at most `N`, so `array<{...}, 20>` refuses every task with other than 20 decisions, and `array<object, 20>` too. Checked on 4.0.1 with rows, in the PR #307 re-audit: the field as written is accepted on `task`; 0, 1, 2 and 20 decisions are taken and 21 refused; a decision with its `answer` keys absent is taken, and one with a missing, extra or mistyped key, or `answer: NULL`, refused; answering in place (`decisions[0].answer = ...`) and appending (`decisions += {...}`) work, and a key added in place is refused. An export with definitions, a run, `serves` and decisions imports into an empty database with exit 0, and the `procedure` guard holds on the imported records.

- The migration also redefines the event table's `append_only` guard, so that the archive keeps each task's newest procedure event and newest decision event ([Export, import and restore](#export-import-and-restore)). The contract task checks it on 4.0.1 with rows.
- `procedure`, `serves` and `decisions` are optional fields on a table with rows, so they need no `MIGRATE EXISTING ROWS`. `serves` is one literal object type, not an `option<object>` with a `DEFINE FIELD` for each sub-field as `claim` has: 4.0.1 refuses a required sub-field (`serves.task ON task TYPE record<task>`) on a `SCHEMAFULL` table with rows at compatibility level 4 ("add MIGRATE EXISTING ROWS"). The literal type takes a whole `{task, step, round}` or `NONE`, and refuses a missing, extra or mistyped key.
- The event `verb`, the notice `kind` and a subscription's `notices` widen with an `ALTER FIELD ... TYPE`, which, like [the agy kind](data-model.md#the-agy-kind), needs no named migration. Checked on 4.0.1 with rows, in the PR #307 audit: each `ALTER` is accepted, its verification finishes at once (`verb` and `kind` are listed in `guaranteed`), and the new values are written. The notice `kind`'s `UNIQUE` index `notice_once` doesn't stop a widening `ALTER`, and stays `ready`; a narrowing one is refused, as expected.
- A run's evidence has keys that vary by definition, so `procedure` is `FLEXIBLE`, as `event.before` is. `muster-core`'s `Run` decodes it, and a row that doesn't decode is `StoreError::Unavailable` (exit 6), as for any task record ([Data model](data-model.md)). Checked on 4.0.1 with rows, in the PR #307 audit: nested keys of any depth are kept, a value that isn't an object is refused, and `procedure` and `serves` are listed in `guaranteed` at once.
- `task_run` builds on a table with rows to `ready`, and 4.0.1's planner uses it (`IndexScan`) for a prefix by project, procedure name and step, and by project and procedure name; an update of `procedure.step` moves the task's entry, and a `NONE` run leaves no match. The contract task repeats the check at N4's scale, as the task status index was checked ([Data model](data-model.md#the-task-status-index)).
- The `procedure` table's guard refuses an `UPDATE` and a `DELETE` on 4.0.1, and a second `CREATE` of an existing version is refused ("already exists").

### Export

A `procedure` line in `GET /v1/export` is a new value of `ExportLine`'s `record` tag, and `record` isn't one of Versioning's growing sets: `muster-api` pins it as closed (`closed_response_enums_are_pinned_and_growing_sets_match_versioning`), and every CLI since Gate 3 decodes each line as `ExportLine` before it prints any (`interpret_ndjson`), so an older `muster export` would exit 9 on the first `procedure` line and print nothing. Scripts that read the export with the published schema would break the same way. The user decided on 2026-12-13 that the new lines are **opt-in**:

- **`GET /v1/export` sends `procedure` lines only when asked**, with `?procedures=true`. A new optional query parameter is additive. Without it, the export is today's four record types, and its task lines carry `procedure`, `serves` and `decisions`, which an older CLI passes on unchanged as unknown fields.
- **The new CLI always asks.** Query parameters are closed ([CLI and API](cli-and-api.md#the-http-api)), so a server built before procedures refuses the parameter with `bad-input` (422). Such a server may hold definitions and runs all the same: definitions, runs and decisions were built before their export. So the CLI doesn't write a file that silently lacks them: it says so on stderr, writes nothing and exits 1. With `--allow-missing-procedures` it sends the same request once more without the parameter, writes the export and exits 0, with a warning on stderr. The user decided this on 2026-12-24, after the PR #898 audit; until then the CLI asked again by itself and said nothing. It knows the refusal by its status, 422, and its problem type, `bad-input`, never by the `detail` text, which isn't part of the contract. A server that knows the parameter never refuses `procedures=true`, so the flag does nothing there. Deploying the server before the CLI, as `cargo xtask deploy` does, avoids the refusal ([Operations](operations.md#install-and-update)). The second request drops only `procedures`, never `project`: without it the export would be of the whole database.
- **An older CLI's export lacks the definitions,** as one taken with `--allow-missing-procedures` may. Its file still imports into a database that holds them. Into one that doesn't, the all-or-nothing import refuses it, naming the first task line whose definition is missing, and writes nothing ([Export, import and restore](#export-import-and-restore)).
- **`record` becomes a growing set from the same release.** A CLI from then on passes a `record` it doesn't know through `muster export` unchanged, and `muster import` refuses it, since a request takes only values the server knows. The next record type then needs no parameter. The contract task adds "an export line's `record`" to Versioning's list of growing sets and, in the same commit, moves the `ExportLine` `record` values from the closed list in `crates/muster-api/src/tests.rs` to `growing_places`, since that test reads the list.

A higher `Muster-Min-CLI-Version`, which would make every command of an older CLI exit 7 and help no script, and a `/v2` export were rejected.

## Export, import and restore

Runs, decisions and definitions are data like any other, so every copy of the database carries them ([Backup and recovery](backup-and-recovery.md)).

- **The hourly export** is `surreal export` of the whole database, so it carries the `procedure` table and the task fields with no change. The `procedure` table's guard refuses an `UPDATE` and a `DELETE`, not a `CREATE`, so an import into an empty database writes its records. The contract task checks that `restore-test` imports a database with definitions and runs, since an import that trips a guard exits non-zero and fails the test.
- **`muster export` and `import`** (F13, [CLI and API](cli-and-api.md#commands)) write and read each definition as its own JSONL line, `{"record": "procedure", ...}`, before the tasks (sent only when the export asks for them: [Export](#export)), and each task line carries its `procedure`, `serves` and `decisions` as stored. Every version of every definition is a line, the ones no run follows included. A [Beads file or a Markdown plan](cli-and-api.md#importing-from-beads-or-a-plan) has none of these. An import of a Muster export:
  - **takes its projects from the file.** The CLI ignores the current repository's mapping and `MUSTER_PROJECT`. It refuses an explicit `--project P` before contacting the server (exit 1, empty stdout), since it cannot narrow the import to one project.
  - **creates projects only.** If any project key in the file already exists or occurs twice, the entire file is refused with exit 1, naming the project and the line. This includes projects without tasks. A repository mapping already taken by another project also refuses the file.
  - **is all or nothing, in one transaction.** One store call reads what its checks need and writes every line in the same transaction. Checking every line first isn't enough on its own: a write can still fail after the checks, on a definition of the same version or a task id created meanwhile (`CREATE` refuses an existing id), a guard, the call's deadline or a crash. In one transaction, any such failure rolls the whole import back, and a conflict's retry checks again against what committed. One refused line refuses the whole file (exit 1, naming the line). So a refused import writes nothing, and a failed one writes all of the file or none of it.
  - **reports that the import may have committed on an exit 6 once a request may have gone out, and on an exit 5, 7, 8 or 9 that follows an attempt of the same command that was cut off** (a `musterd` stop, for one: the restarted server refuses writes as busy until its clock guard has read the change feed once, and the command's retry meets that answer). If the server had already sent the commit when a deadline passed, it may still land, and a refusal of the retry says nothing of the attempt before it. After an exit 5 with no such attempt the command imported nothing, and the message says so: sending the file again is safe. It can't speak for an earlier command, so if one may have committed, check first. An exit 6 where nothing was ever sent (no connection was made the whole time: refused, a name that doesn't resolve, no route, a failed TLS handshake, a socket the user may not open, or no connection in time) is the plain "no answer" one, with no such warning. It also says the import may have committed, whatever the exit code, on a 5xx answer other than `musterd`'s own problem document (a reverse proxy's 502 or 504 when `musterd` stops or stalls, for one) and after an answer its HTTP library refuses to read. An exit 7 or 9 on a success answer (a newer API version, a server that no longer supports this CLI, a report the CLI can't read) says the import committed: don't send the file again. If that answer lacks the version headers every `musterd` response has, or they can't be read, the message says only that the import may have committed. Where it says the import may have committed or imported nothing, the message names the file's first task id. Run `muster show` on that id. The import writes everything in one transaction, so a new task with that id and the file's title means the whole import landed. If the task already existed, it gives no evidence about the attempt. If the file has projects and no tasks, the message names the first project. Run `muster project list` and look for a new project with that key. A project that already existed would have caused the whole import to be refused. If the task or project is absent, retrying is safe even if the first commit is still on its way, because only one attempt can create those records.
  - **can lose to other writes.** A long import commits after the short writes made while it ran, and it conflicts with any of them that wrote what it writes: the records of its projects, the tasks of other projects that it links to (below) and, when it leaves a link out, `counter:graph`, which only such imports write. It also conflicts with a write to any task that a crossing link's cycle check reached ([Write skew](concurrency.md#write-skew-and-how-each-rule-avoids-it)). So its commit conflicts with concurrent creates in its projects, and with any write to those other tasks, renewals included. Each retry runs the whole import again inside the same deadline, and an import that never gets through answers busy (exit 5) or times out (exit 6). Import while those projects are quiet, and those tasks too.
  - **takes up to 10,000 tasks, 16 MiB and 60,000 history entries per file** (one for each task and note, one more for a task's run and one for its decisions, two for each link), 500,000 entries in its lists and objects, 100,000 of them on one line, and 1,000 projects, and a definition of up to 4 MiB, as much as `define` takes (its line may be 4 KiB longer, for the fields and defaults the export adds, so whatever `define` took can be imported back): room for one project's 10,000 tasks at N4's scale ([Requirements](requirements.md)) and 50,000 more entries of notes and links, with a store deadline of 60 seconds. The 4 MiB body cap ([CLI and API](cli-and-api.md#the-http-api)) and the 2-second deadline ([Concurrency](concurrency.md#retries-and-timeouts)) of other calls are sized for short ones. **The CLI waits that long for an import:** its attempt is longer than the store's deadline, and the request's deadline grows with it, so it doesn't give up on an import that is still running, as the 2.5 and 5 seconds of other requests would. The audit of this design measured one such transaction on 2026-12-13, with the real schema and indexes under the deployment's `MemoryMax=1152M`: 10,000 tasks took 7 seconds and about 600 MiB, and 30,000 took 22 seconds and reached the limit. The importer was measured on the Mac, in a test build against a scratch SurrealDB 4.0.1 with the migrated schema: 10,000 tasks, 29,000 notes and 10,400 links (11,273,308 bytes before compression) took 0.7 seconds to decode and 8.4 seconds to commit. Links between two of the file's tasks have their rules checked before the write and go in by pages: added one at a time, as `link` does, those 10,400 outlasted the 30 seconds then allowed. Until #497 the cap was 30,000, because both background readers held the whole import: the 2026-12-14 re-audit measured 961 to 1,404 MiB including swap at 59,800 entries and 553 MiB after restart at 30,000 ([re-audit of #471](https://github.com/aacruzgon/muster/pull/471#issuecomment-7709316588)). Both now follow a [compact background feed](data-model.md#the-background-change-feed): one project marker replaces an import's quiet history, and the search keeper builds its index again for it through bounded text pages. Old imports are compacted by the offline migration too. Measured on the PC on 2026-12-19 ([#570](https://github.com/aacruzgon/muster/pull/570)), with scratch units under the deployment's `MemoryMax=368M` for `musterd`, 1536M for SurrealDB and `MALLOC_ARENA_MAX=2`, a dev build without debug info: a 16 MiB file of 10,000 tasks and 50,000 notes committed in 19 seconds, `musterd`'s cgroup peaked at 56 MiB and 33 MiB after a restart, with no swap, SurrealDB's at 948 MiB, and idle `musterd` used about 1% of a core. The same build reading the import's history, as before, reached the 368M limit, swapped up to 480 MiB, used 82 to 90% of a core idle and left search answering 503, before and after a restart. Imported history remains available to explicit history and stream readers. A file over the cap is refused, not split, since a split import couldn't be rolled back. So a `muster export` of a whole database at N4's scale is refused by import: a whole database is restored from the database backups ([Restore](backup-and-recovery.md#restore)). Its projects can still be moved one file each, with `muster export --project` (below). A project that has grown past the cap has no export that can be imported: its file isn't split either, and it comes back only with the whole database, from the database backups.
  - **checks references against the whole file and the database,** not only the lines already read: a spawned task's `serves` and its run's `awaits` point at each other, so no line order puts both targets first. A task is refused when its run's definition, its `serves` target or its run's `awaits` target is in neither, or when the `awaits` target doesn't serve that run. A definition line whose project, name and version the database already holds is skipped if the definition is the same, and refused if it differs, since a version is never changed. So is one that repeats an earlier line. A definition of a project that isn't in the file is refused unless the database holds the same one, since an import creates projects only.
  - **takes only what the rules could have written.** `musterd` never writes a definition, a run or decisions that break its own rules, so a line that does is damaged or made by hand, and refuses the file: a definition `define` would refuse, one with a field this server doesn't know included, since that may be a gate it can't enforce; a run with a step, a round or evidence its definition doesn't have, or past the limits of [the run](#the-run); a live run at a `task` step that awaits no task, which would wait for good; a live run on a closed task; and decisions past the limits of [Decisions](#decisions), out of order or answered in part. What it can't check is that the gates were passed in order: only the task's events say that, and an export carries none.
  - **leaves out a link to a task it hasn't got, if that task's project isn't in the file.** A link with an end in neither the file nor the database refuses the file when the file carries that end's project, like any other broken reference. A link with neither end in the file's projects refuses the file too: no export holds one, and import only creates. When the file doesn't carry the missing end's project, the link crosses projects and comes from a per-project export (below): import leaves it out, writes everything else, and names it in `ImportReport`'s `skipped_links`. The other project's file holds the same link, so its import adds it, and the files can be imported in either order. Until both are in, a task whose only blocker is in the other project reads as ready, so import every file before agents start work.
    - **The second import writes to the first project's task too.** It adds the link as any new link to an existing task is added: both ends' `rev` goes up, and each gets a `linked` event, marked `imported`.
    - **A link written by an earlier line is skipped, not refused:** the same kind from the same task to the same task. It isn't named in `skipped_links`. (The database can't hold it already, since one of its ends is a task the import creates.) The other link rules hold as for `muster link`: if the database changed between the two imports so that a link would now give a task a second parent or close a cycle, the file is refused.
    - **A `duplicates` link can cross.** A task closed as `duplicate` whose original is in another project is imported closed, as the file has it, and when the original isn't in the database yet, it has no `duplicates` edge until that project's file is imported, or for good if it never is. That is the one exception to a duplicate always pointing at the surviving task ([Lifecycle](lifecycle.md)).
  - **takes no claim across.** An export shows a claim without its token, and the schema requires one, so import writes neither `claim` nor `last_claim` on any task. A task exported as `in_progress` is imported `open`, as if its holder had released it ([Lifecycle](lifecycle.md)): its status event records `open`, and it keeps its `claim_epoch`, so the next claim's epoch is higher than the old one, while the old holder's token gets "lease lost" (exit 4). A [void](#gates) spawned task that is `in_progress` in the file is closed as `superseded` instead, as a release closes it, so none is left unheld. If it follows a run of its own, that is abandoned, and the task that run awaits is void too and closed with it. An export holds no void task that is `open` or `blocked`, and one in a file is closed the same way. Refusing `in_progress` tasks would refuse every export taken while anyone works.
  - **writes the events `verify` reads.** An export carries no events, so beside the status event that every imported task needs ([Backup and recovery](backup-and-recovery.md#what-catches-a-torn-export)), import writes a `procedure_started` for each task with a run, whatever state the run is in, with its `step`, `round` and `ended` in `after`, and a `decision_raised` for each task with decisions, with each one's number and whether it is answered. Without them, `verify` would fail on every export after an import.
  - **sends no notices at all.** Import marks every event it writes, the status events included, with `"imported": true` in its `after`, and the notifier sends nothing for a marked event: no `ready` and no holder's notice, and no `step` or `decision`, a `decision` to `person` for a run at its `decision` step included. The events of a Beads file's or a Markdown plan's import are marked the same way. `imported` is reserved as a key of `after`: no task field may ever be called that, the contract task documents it in the event's schema, and no client can set it, since request bodies are closed and the server builds `after`. `muster events` and `/v1/stream` show marked events, so their readers can skip them too. `verify` reads the keys it checks and ignores the marker. The actor stays the importing agent, so the history says who imported; a new `SystemActor` would lose that. Only the import is quiet: what happens to an imported task later, such as a deferral ending, notifies as usual, and `muster ready` lists the tasks that arrived ready.
- **`muster export --project P`** (`GET /v1/export?project=P`) writes one project, from one snapshot as the whole export is: its `project` line, its definitions (with `procedures=true`), its tasks, their notes, and every link with an end among its tasks, a link to another project's task included. A definition, a run and a spawned task each belong to one project, so links are all that crosses. An unknown project is refused, as for `ready`. The CLI sends the parameter only for the `--project` flag itself, never for the repository's mapping or `MUSTER_PROJECT` ([CLI and API](cli-and-api.md#commands)), so a plain `muster export`, the daily JSONL copy included, is still the whole database. A server built before the parameter refuses it, and the CLI reports the refusal rather than export everything. A CLI built before it can't send it: one that accepts `--project` on `export` and ignores it writes the whole database and exits 0, and import would take that file as it is if it's under the cap. So the CLIs between the two refuse the flag ([#396](https://github.com/aacruzgon/muster/issues/396)).
- **`verify`** gains four checks, beside its checks of `rev`, `status` and `claim_epoch` ([What catches a torn export](backup-and-recovery.md#what-catches-a-torn-export)): every run names a definition that exists; every `serves` points at a task, every `awaits` at a task that `serves` its run, and a live run at a `task` step has one; a run's `step`, `round` and `ended` are what the task's newest procedure event records, as a task's status is what its newest status event records; and the `decisions` are what its newest decision event records. An ended run's definition has to exist too, since none is ever deleted. Since the contract, `verify` also checks that each run reads as one and that a live run's definition has its step: `ready` and a claim only log a run that fails this, and pass over its task. And it checks that every definition reads as one, keeps the rules of `define` and is the one its record is named for, whether a run follows it or not. The manifest needs no new count: `verify` checks `schema_version`, `tasks` and `events`, and ignores other keys. So a definition that no run follows can go missing unseen by `verify`; `surreal import` exits non-zero if it can't create one, which fails the restore test.
- **The archive keeps the two events those checks read.** The procedure events are `procedure_started`, `step_reported`, `step_passed`, `step_failed`, `step_reset`, `step_breached`, `procedure_detached` and `procedure_ended`. Every change to a run's `step`, `round` or `ended` writes one, and each records all three in `after`, changed or not, as a status event records the status. The decision events are `decision_raised` and `decision_answered`, and each records in `after` the number of every decision the task then holds and whether it is answered. The [monthly archive](backup-and-recovery.md#event-retention) keeps each task's newest event of each of these two sets, however old, beside its newest event and its newest status event: the `append_only` guard refuses their delete, and the store's selection and delete leave them out. Otherwise a run or a decision left alone for 365 days would fail `verify`.
- **After a restore,** the runs are as old as the export, while GitHub has moved on: a check may have passed, an audit finished, a pull request merged. `musterd admin expire-all` ends the claims as it does today, closing a [void](#gates) spawned task, and touches no run. Then, before any reporter runs again, the decisions are made good (the first point below) and the orchestrator compares each live run (`muster procedure list --runs`, from `listRuns`) with GitHub, oldest step first:
  - **decisions raised or answered since the export are lost,** a `--send-back` with them, and Muster can't replay them. The orchestrator tells the user and the agents the export's time. Whoever raised one since raises it again, and each open one (`muster list --json` shows every task's) is answered again by its addressee, from whatever survived outside Muster, such as the asker's session or a pull request comment. The orchestrator doesn't answer a `person` decision from such a copy. This comes first, because a run that passes its `decision` step without a lost question takes no new one. There are two exceptions:
    - a lost `--send-back` on a run the export holds before `decisions` can't be given there ([Decisions](#decisions)), so its decision is left unanswered. The run stops at `decisions` for it, and the send-back is given then, or a plain answer if the head by then has the change;
    - a run the export holds past `decisions` takes no question. One raised since followed one of two things, which is brought back first, and then the question is raised again. Either a new head: report it first (the next point), which sends the run back before `decisions`. Or the run's end, detach, breach or abandoning close since the export, after which the task had no live run and took the question: the restore made that run live again, past `decisions`, and the points below end it again, after which the task takes the question;
  - a run whose outside facts only moved forward in order is caught up by **reporting them again**, in order: the head, the CI result, then the merge and the issue. Each is accepted, because the run is at that step by then. An audit verdict can't be replayed, because the audit task's claim token didn't survive. The audit task is ready again, as its claim expired, and its auditor, or a new one, gives the verdict again;
  - a run that was detached, or whose task was closed as `wontfix`, `duplicate` or `superseded`, since the export is detached or closed again the same way, with the reason naming the restored export. Muster lost the record, so the agent that did it, or the orchestrator, from the `step` notice it was pushed then, says so;
  - a run whose pull request merged while the run sat before `merge` would breach on the merge report. Since the gates passed before the restore and only their record was lost, the orchestrator **detaches** it instead, with the reason naming the restored export, and closes the task with `--force`.

  The restore runbook has this as [a step](runbook.md#catch-the-procedures-up). Nothing in it needs GitHub inside `musterd`.

## The UI

- **Task detail** ([wireframe 05](ui/DESIGN.md#05-task-detail-what-backs-this-close)): the evidence ladder is the run. There is one rung per step, each marked *enforced* or *reported by* its reporter, with its head. Earlier rounds are folded, and breaches are drawn in the fail colour. The ladder's "audited head is the merged head" check becomes the `merge` gate, so the UI shows `musterd`'s verdict instead of computing its own.
- **Graph** ([wireframe 04](ui/DESIGN.md#04-dependency-graph-the-frontier)): each node with a run shows its step and round as a badge (`audit 2`). A node at a `decision` step is drawn as *on you* (the indigo diamond), and its leverage counts as the human's. A spawned task is drawn beside the task it serves, joined by a `serves` mark that is distinct from a `blocks` edge. A **by-step** mode lays the project's live runs out in one column per step of a procedure, from `listRuns`. That mode answers "where does each piece of work stand?"
- **Overview**: the needs-you queue gains every open decision addressed to `person`, first those that hold a run at its `decision` step. The orchestrator's band gains those addressed to it. The horizon gains the runs that have sat at one step past a tolerance.

### What step 7 settled

The design left these open. Each is the simplest choice that meets it, and the [UI's README](ui/README.md#procedures) says how each looks:

- **One item for each task** in the needs-you queue, however many questions it has, as the status pane has one record for it (the user's decision, 2026-12-25, GitHub #1001).
- **The tolerance is 4 hours,** as long as a holder may wait after its report. A run whose holder is on its work, a task not begun and a run that waits on the user aren't in the horizon.
- **What is *enforced*:** a `task` step's verdict and a `decision` step's pass, which `musterd` checks itself. The evidence of a `work`, `check` or `record` step is *reported by* its agent, since Muster checks its form and not its truth.
- **The by-step mode takes the runs from the tasks,** which the UI reads whole on every poll and which hold what `listRuns` gives, instead of asking for them again.
- **A task whose run waits at a gate is on the graph's frontier,** since it is work in hand that `ready` doesn't list.

## The PR lifecycle

The [definition above](#definitions) is the first procedure, kept in this repository as [`procedures/pr.toml`](../procedures/pr.toml) with the audit's body as [`procedures/pr-audit.md`](../procedures/pr-audit.md) (the checklist in [Audit tasks](development/audit.md#audit-tasks)). It is defined from the repository's root with `muster procedure define procedures/pr.toml --project muster`, again after each change to either file. A run, with the agent that does each part:

1. **Start.** The orchestrator creates the task with `--procedure pr --evidence issue=<n>`, so no task in the project lacks its issue link.
2. **`build`.** A worker claims the task (`rex-agent spawn --task`, or `muster run`), pushes, opens the draft pull request, and passes the step with `--evidence pr=<n> head=<sha> branch=<b>` and its report. The worker may then stop. It needn't wait on CI. If it died after opening the pull request, the orchestrator passes the step with `--force`, the evidence and a report.
3. **`ci`.** The orchestrator, or a script, passes or fails the step for the run's head. The step is `not_author`, so the worker can't report its own CI pass. A failure sends the run back to `build`. The holder, if it is still there, gets `sent_back`. If not, the task is ready again.
4. **`audit`.** Entering the step creates `Audit PR #<n>: <title>`, labelled `audit`, which `serves` the run and is ready, so the orchestrator gets `ready` and spawns an auditor as today. Before it spawns, the orchestrator opens the audit task's GitHub issue and links the two both ways, as the [tracking rule](../.claude/skills/muster/SKILL.md#tracking-rule) requires: Muster doesn't call GitHub, so whoever spawns the audit makes its issue. An author's claim of it is refused. The auditor reports any fix it pushes with `step head`, which sends the run back to `ci`, voids its own task and opens a fresh round for another auditor. It gives its verdict with `step pass` or `step fail` and its audit token, and it sets the GitHub `audit` status on the same head as today.
5. **`decisions`.** Author and auditor raise what the user must decide, addressed to `person`, while the run is earlier on. The run waits here until each one is answered. With none, it passes straight through.
6. **`merge`.** The orchestrator's merge script, [`tools/merge-pr`](../tools/README.md#merge-pr), asks `muster procedure gate ID merge`, merges, and records `--evidence merge=<sha> head=<sha>`. A merge recorded out of order, or of another head, is a breach.
7. **`issue`.** The orchestrator closes the issue (or finds the pull request closed it) and records `issue_closed=<n>`, which `tools/merge-pr` does right after the merge when the issue is closed. Reported before the merge is recorded, it is refused, and reported again after. The run ends, and `musterd` closes the task as `done` with the worker's report. Closing the spawned audit task, and its issue, stays the orchestrator's, after the auditor's verdict. If the auditor's claim ends first, `musterd` closes the task as `superseded` ([Gates](#gates)), and the issue is still the orchestrator's to close.

### What step 6 settled

The design left these open. Each is the simplest choice that meets it:

- **An auditor that leaves a finding to the author and also pushed a fix** fails the step first and reports its head after. Its round is void by then, and a void round's token still names an author. The other order voids the round before the failure, which is then refused.
- **An auditor that pushed sets no `audit` success on GitHub** where a run follows the pull request: it gives no verdict in Muster either, and the two must agree. The next round's auditor sets it.
- **A task with no run keeps the routine it had:** the number noted on the task, the audit task made by hand, `gh pr merge` by the merge rule. So nothing changes for tasks already under way, or against a server without procedures.
- **`muster watch --notice` takes `step` and `decision`,** which step 4 had left out, so the orchestrator can subscribe to the runs it moves on.
- **The merge script records the closed issue too** (the user's decision, 2026-12-25), once GitHub says that the pull request is merged and the issue closed. It closes no issue itself: one the merge left open is the orchestrator's to close, and the script, run again, records it.
- **The gate answers its caller.** `checkGate` applies the step's `by` rule to the agent that asks, as a report does, so an author that asks whether it may merge is told no before it merges, and not when the merge is recorded. `tools/merge-pr` also refuses any launched worker itself, since not every kind of worker has a guard hook.
- **No role is tied to a model or a vendor** (the user's decision, 2026-12-25): any agent that isn't an author may audit, whatever program or model it runs. A preference is an orchestrator's own setup.

**The five slips of 2026-12-11 and 12, against this design:**

| Slip | With procedures |
| --- | --- |
| agy workers ended their turns to wait on CI | Waiting is the run's job. The worker passes `build` and may stop. A CI failure tells it (`sent_back`), or makes the task ready again |
| issues left open after a merge, and issues with no link to a task | `issue` is a step, so the run, and the task, can't end until it is recorded. The start requires the issue's number. A spawned audit task's issue is still made by hand, by whoever spawns the auditor, and a task created without `--procedure` has no gate |
| the orchestrator stopped checking `rex-agent quota` | Not Muster's: a Muster gate may not depend on Rex. It belongs to `rex-agent spawn`, which could refuse when the quota is low |
| a worker asked by message to push a branch its prompt didn't allow | Still `rex-agent`'s grant. A run records each pull request's branch, so `rex-agent` reads an auditor's grant from the run instead of `gh pr view`, with the same checks ([AGENTS.md](../AGENTS.md#auditors)) |
| a reviewer wrote a must-fix change and needed a fresh review | Enforced when the reviewer reports its head: its fix makes it an author, its head opens a new round, and an author can't claim or pass that round. An unreported push still voids the gates, but its author stays unknown ([Heads and authors](#heads-and-authors)) |

## Without Rex

Nothing here needs Rex, `rex-agent` or Tailscale. Every gate is a CLI or API request ([Muster without Rex](without-rex.md)).

- **`muster run`** passes the task's `work` step where it would otherwise close the task. With `--close-on-success`, exit 0 of a task with a run at a `work` step doesn't close the task: it becomes `step pass`, with the report file as the step's report and evidence read from `MUSTER_EVIDENCE`, a file of `k=v` lines. The run closes the task at its end. Missing evidence is refused, and the task is released with a note saying why ([CLI and API](cli-and-api.md#muster-run)).
- **What `rex-agent` adds**, as convenience only: `spawn --next` takes a run's ready audit and starts its worktree at the pull request's head; its hooks report an auditor's push as `step head` and refuse `decision answer` of a decision to `person` from workers; and the push grant is read from the run ([rex-agent integration](rex-agent-integration.md#audits-of-a-procedures-run)).

## Building it

As Phase 4 tasks, in this order:

1. **Contract** (`contract`, built): `muster-core`'s `ProcedureDef`, `Run`, `Decision`, the step kinds and `decide_step` with its tests (a fixed-seed property test: no sequence of requests ends a run without every gate's evidence for the final head, and no author's verdict is ever accepted); `assess`'s readiness rules, for runs and for void spawned tasks; `decide_claim`'s exclusion; a release and an expiry closing a void spawned task; the `Store` methods; the `muster-api` operations and views; `openapi.yaml`; and the migration, checked on 4.0.1 with rows, `decisions` first, with the `append_only` guard's two new sets of verbs; and `record` made a growing set, with the export's `procedures` and `project` parameters and `ImportReport`'s `skipped_links` ([Export](#export), [Export, import and restore](#export-import-and-restore)). The docs that state today's rules change with it: [Lifecycle](lifecycle.md) and [Concurrency](concurrency.md#leases) say that a void spawned task's ended claim can't be revived, and Lifecycle that it can't be reopened; [Backup and recovery](backup-and-recovery.md#event-retention) and [Data model](data-model.md#database-guards) name the procedures migration that redefines the `append_only` guard.
2. **Store and server** (built): the SurrealDB store's transactions with the write-skew rows above, each raced as P0.5 raced the bumps, beside a control without the bump; the no-id claim skipping excluded candidates; the routes; the end's close; voiding spawned tasks; and the archive's selection and delete keeping the newest procedure and decision events.
3. **Notices** (built): `step`, `decision`, `answered` and `sent_back` in the notifier, with webhook urgency, and no notice of any kind for an event marked `imported`, which [Notices](notices.md) then says.
4. **CLI** (built): the commands, `muster run`'s `work` step, and `muster schema`.
5. **Backups** (built): `muster export` and `import` of definitions, runs and decisions, with `?procedures=true` and `--allow-missing-procedures`, `muster export --project`, import's one transaction, its cap, its deadline and the CLI's matching wait, its timeout message, the links it leaves out or finds already there, its claimless tasks, the `imported` mark on every event it writes, `verify`'s four checks, a `restore-test` of a database with runs, and the restore runbook's catch-up step.
6. **This deployment** (built): `procedures/pr.toml` and its audit body; AGENTS.md, the `muster` and `muster-dev` skills and the audit procedure rewritten to report evidence; `rex-agent`'s conveniences; and the orchestrator's merge script asking `gate`.
7. **UI** (built): the ladder from the run, the graph's badges and by-step mode, and the needs-you queue.

## Decisions taken

The user answered the design's seven questions, and three more the PR #307 audit raised, on 2026-12-12. The design above follows them:

1. **The model.** A run is a field on the task, and only agent work (build, audit) becomes a task; steps aren't subtasks ([The model](#the-model)).
2. **No `done` but by the run.** `close --outcome done` is refused while a run is live, even with `--force`. The ways around it are `step pass ... --force` on the `work` step, or `detach` ([Ending, closing and detaching](#ending-closing-and-detaching)). [Lifecycle](lifecycle.md) describes the new dead-worker recovery.
3. **Breaches.** Out-of-order reports are taken and flagged only on steps that declare `breach = true` (in the PR procedure, `merge`). Every other out-of-order report is refused, such as `issue` reported closed before the merge ([External checks](#external-checks)).
4. **A CI reporter.** Not in the first slice: reporting stays with the orchestrator and scripts. `muster report github` ships only if scripts multiply.
5. **Decisions and `muster ask`.** One mechanism: decisions with an addressee, usable on any task, not only on a run ([Decisions](#decisions)).
6. **Scope of definitions.** Definitions belong to a project. No project has a default procedure for now.
7. **`person` before ADR 0009.** "Named `human` and sent by no launcher" is enough, as a guard against mistakes, provided orchestrator sessions set `MUSTER_AGENT`, so they aren't taken for the user ([Security](#security)). The orchestrator's part of the `muster` skill says so.
8. **Spawned audit tasks get GitHub issues**, as the tracking rule requires, made by the orchestrator or script that spawns them. Muster doesn't call GitHub.
9. **The `ci` step is `not_author`**, like the audit step.
10. **`muster run --close-on-success` on a task with a run** reports its `work` step passed instead of closing the task. The run closes the task at its end ([Without Rex](#without-rex)).

The user accepted the design on 2026-12-12, and [ADR 0010](decisions/0010-procedures.md) with it, along with seven smaller choices the author made to close gaps:

1. A person may answer any decision, even one addressed to an agent ([Decisions](#decisions)).
2. Raising a decision is refused once the run is past its `decision` step ([Decisions](#decisions)).
3. A task holds at most 20 decisions, of at most 8 KiB each ([Decisions](#decisions)).
4. A 65th head is refused: detach the run and start a new one ([The run](#the-run)).
5. A reopened task may start a new run ([The run](#the-run)).
6. `muster run` reads its evidence from a `MUSTER_EVIDENCE` file ([Without Rex](#without-rex)).
7. After a restore, a run whose pull request merged meanwhile is detached rather than breached ([Export, import and restore](#export-import-and-restore)).

On 2026-12-13, after the PR #370 audit, the user decided that `GET /v1/export` sends `procedure` lines only when asked, and that `record` grows from that release ([Export](#export)). The author settled the audit's other gaps, and the user confirmed those choices the same day after the PR #377 audit, with its refinements: the parameter is `procedures=true`; an import is one transaction that takes about 10,000 tasks with a deadline of about 30 seconds (60 seconds since the user's decision of 2026-12-19, #619), which the CLI waits out; every event it writes is marked, so it sends no notices; and a whole database is restored from the database backups ([Export, import and restore](#export-import-and-restore)).

After the PR #390 audit, also on 2026-12-13, the user confirmed the author's five choices for import and per-project export, with its refinements: a link to another project's task is left out and added by that project's import, a `duplicates` link included, and a link already there is skipped; `--project` narrows an export only as a flag, and until per-project export is built `muster export` is to refuse it; an `in_progress` task is imported `open`; a project past the cap isn't split; and the timeout message names the file's first task id, or its first project when it has no tasks ([Export, import and restore](#export-import-and-restore)).
