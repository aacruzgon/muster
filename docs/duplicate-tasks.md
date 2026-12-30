# Duplicate tasks: a warning at create, and closing what a merge finishes

**Status: designed, not built** (muster-847, asked for by the user on 2026-12-30). As each [slice](#building-it) lands, its rules move into [CLI and API](cli-and-api.md), [Lifecycle](lifecycle.md) and [Tools](../tools/README.md#merge-pr).

Two open tasks, muster-339 and muster-352, were found to be work already done under muster-564 and muster-567. Nothing linked the pairs, so each merge closed one task and left the other open. This design adds:

1. **[A warning at create](#the-warning-at-create)** when the project already has a task with a similar title.
2. **[`muster close ID --duplicate-of OTHER`](#closing-a-duplicate)**, which links and closes in one step.
3. **[`tools/merge-pr TASK --also-closes ID`](#closing-other-tasks-at-the-merge)**, for a pull request that finishes other tasks too.

It needs no migration, no new table and no new exit code, and it refuses nothing that works today.

## The warning at create

**The create always goes through.** When similar tasks exist, the answer names up to three, the most similar first. `muster create` still exits 0 and prints the new task on stdout as today, and this on stderr:

```text
warning: muster-567 looks like muster-352 (open): launchd-run nits from #614 (GitHub #621)
  the same work?  muster close muster-567 --duplicate-of muster-352
  related work?   muster link muster-567 relates_to muster-352
```

To go ahead, do nothing. With `--json`, stderr stays empty and the task on stdout has one more field, left out when there is nothing to name:

```json
"similar": [{"id": "muster-352", "title": "launchd-run nits from #614 (GitHub #621)", "status": "open"}]
```

A closed task also has its `outcome`. **To look first**, `muster search --similar "TITLE"` lists the similar tasks and creates nothing.

### What "similar" means

Two titles are similar when the words they share carry enough of the weight of both. The words are the search index's terms ([the analyzer](search-index.md#the-analyzer)), each counted once and weighted by its rarity (BM25's inverse document frequency, from the index). The score is twice the weight of the shared terms over the weight of both titles' terms, from 0 to 1. A task is similar when:

- the score is **0.40 or more**, with at least two shared terms;
- it is in the **same project**, in **any status**: a closed task is how work already done is found;
- the titles don't cite different numbers: if both have a `#N` and share none, they are about different things ("nits after #863", "nits after #812");
- **neither is an audit**: no label `audit`, and no `serves`. An audit's title repeats the title of the task it audits, and a re-audit's repeats the audit's.

Bodies aren't compared. They are long and quote other tasks, and the titles alone found every known pair.

**Measured** on 2026-12-30 by replaying this project's 847 tasks in the order they were created, with a simplified stemmer:

| Rule | Creates looked at | Warned |
| --- | --- | --- |
| Score alone, tasks with `serves` left out | 827 | 337 |
| And no audits | 364 | 34 |
| **And no different `#N`s** (the rule above) | 364 | **23 (6%)** |

The 23 include all three pairs that were closed as duplicates (0.45, 0.55 and 0.76) and a fourth with almost the same title that nobody had linked (muster-566 and muster-351, 0.96). At 0.45, 9 are left, but the lowest known pair scores 0.448. Most of the others are neighbours, such as two flaky tests under CI load. A duplicate described in other words is missed: this is a hint, not a guarantee.

### How it is computed

- **From the search index.** `muster-search` gains a query over titles that takes tasks with *any* of the words, where a search wants them all, and returns the best 50 by shared weight. In the replay the best match was always in the first 10. The store then reads those tasks' titles, labels, statuses, outcomes and `serves`, not their bodies, and a pure function in `muster-core` applies the rule. The index's format doesn't change.
- **Before the commit, and stored with the answer.** A retry under the same idempotency key gets the first answer byte for byte, `similar` included, and never a warning about the task it created itself. Two creates at the same instant can miss each other, which is accepted.
- **It never fails or holds up a create.** The lookup has 250 ms in all, the wait for the index to take in recent writes included, and it doesn't wait for a search's turn. If the index is building, busy, absent or too slow, the task is created without the field, and a metric counts the skip.
- **Cost.** A six-word search in one project of N4's size takes 1.4 ms ([measured](search-index.md#measured)), and a write just before the create adds about 13 ms for the index to take it in. The slice measures a create at N4 with and without the lookup.
- **Only `POST /v1/tasks` looks.** An import doesn't, nor does a procedure when it spawns a task. A script that creates with `--json`, such as `load-backlog`, sees only the new field.

## Closing a duplicate

`muster close ID --duplicate-of OTHER` adds the edge `ID duplicates OTHER`, unless it is there, and closes `ID` as `duplicate`, in one transaction. Today that takes two commands.

- Who may do it, and `--force`, are as for any close as `duplicate` ([Lifecycle](lifecycle.md)): no claim is needed when nobody holds the task, and a live run ends as abandoned.
- `OTHER` may be open or closed, and in another project. If it is itself closed as a duplicate, the command is refused (exit 1) and names the task it points to, so the edge always leads to the surviving task.
- Any other `--outcome` beside it is refused (exit 1).

A duplicate needn't wait for a merge: close it when you find it.

## Closing other tasks at the merge

`--also-closes` is for a task that **isn't** a duplicate, but whose work the same pull request finished:

```sh
tools/merge-pr muster-9 --also-closes muster-12 --also-closes muster-15
```

It lives in `merge-pr`, not in the merge step's evidence. The orchestrator often learns of the other task only at the merge, evidence would need a new version of every procedure, and each part is already a Muster command.

1. **Before the merge,** it reads every named task. If one doesn't exist, is `TASK` itself or is an epic, it stops and nothing is merged. An epic is closed by hand, since that passes a phase's gate ([Roadmap](living-roadmap.md)). `--dry-run` stops here and prints what would happen to each task.
2. **It merges and records** as today. If the run doesn't end as done, it closes nothing else.
3. **For each named task,** it links `ID relates_to TASK` if nothing links the two, then runs `muster close ID --force --outcome done` with the report "Finished by PR #N, merged as SHA, for TASK". The report names the pull request, and the task's events say who forced the close.

| The other task | What happens |
| --- | --- |
| Open or blocked, held by nobody | Closed |
| Held by a worker | Closed. The worker gets `taken_back`, and exit 4 on its next call. The script prints who held it |
| Has a live run | The run is detached first, with the same text as its reason, since `done` is refused while a run is live. Its open audit task is voided, as in any detach. The script prints the run's pull request, which it leaves open on GitHub |
| In another project | Closed the same way |
| Already closed | Left as it is, and the script says so |

**Partial failure.** GitHub's merge can't be undone, so a close that fails doesn't stop the others. The script names what is left and exits 1. The same command run again does only that, also when `TASK`'s own run is already done, where today it stops at once.

**Who may do it:** the orchestrator. `merge-pr` already refuses a worker, whatever kind it is, and the guard refuses `--force` to Claude and Antigravity workers. The server gets no new rule. Naming a task on the command line is the decision to close it, so the script doesn't ask again: Muster doesn't block a freedom the user gave the orchestrator (the user's principle, on muster-816).

## Contract changes

All are additions to `/v1`, so an older CLI goes on working ([Versioning](versioning.md#cli-and-server-compatibility)). There is no ADR, since no earlier decision changes.

| Operation | Addition |
| --- | --- |
| `createTask` | The answer is a `CreatedTaskView`: `TaskView`'s fields and an optional `similar`, a list of `{id, title, status, outcome}` |
| `searchTasks` | Query parameter `similar`: `q` is a title, and the hits are the tasks similar to it |
| `closeTask` | `CloseBody` takes an optional `duplicate_of`, a task id |

## Building it

Each slice is one pull request with its tests and docs. Slice 4 needs slices 2 and 3; the others are independent.

1. **`merge-pr --also-closes`:** `tools/merge-pr`, `tools/test_merge_pr.py` (each row of the table, a failed close, a second run), the tools README and the orchestrator's part of the `muster` skill.
2. **`close --duplicate-of`** (`contract`): the body's field, the store's transaction, the CLI flag, the goldens and [Lifecycle](lifecycle.md).
3. **Similar tasks in the server** (`contract`): the rule in `muster-core`, with the pairs above as tests; the title query in `muster-search`; the store's read; both routes; the metric; and the measurement at N4. Tests cover a replay's answer, an index that is building, and the 250 ms limit.
4. **Similar tasks in the CLI:** the warning, `search --similar`, the goldens, and a line in the `muster` skill: look before you create, and act on the warning.

## Decisions for the user

| | Question | Recommendation |
| --- | --- | --- |
| 1 | Should a similar title only warn, or refuse the create until a flag is given? | **Warn.** At 6%, mostly neighbours, a refusal would break scripts and stop the orchestrator for nothing. The cost is that a duplicate exists until one command closes it, and `search --similar` is there to look first |
| 2 | Is the rule right: titles only, 0.40, the same project, closed tasks included, audits skipped by label? | **Yes.** It finds every known pair. The threshold is a constant, easy to move after some weeks of use |
| 3 | Should `--also-closes` close as `done`, and leave `duplicate` to `close --duplicate-of`? | **Yes.** The two mean different things, and a duplicate can be closed before any merge |
| 4 | Should `--also-closes` close a task that a worker holds, or that has a live run, without asking again? | **Yes.** The orchestrator named it, `--dry-run` shows it first, and the events record it |
