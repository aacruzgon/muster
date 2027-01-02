# The living roadmap

**Status: accepted; the contract, the store, the server, the commands, the history and the view are built** ([ADR 0013](decisions/0013-living-roadmap.md), [Building it](#building-it)): slices 1 to 3, 7 and 8. `muster roadmap` shows and changes a roadmap, and shows it as it was, and `muster-ui` draws it ([the Roadmap tab](ui/README.md#the-roadmap)). Picking work by it and its notices aren't built yet. The user asked for it on 2026-12-30 and answered its nine questions the same day ([Decisions taken](#decisions-taken)). The screen is [wireframe 13](ui/DESIGN.md#13-roadmap-where-the-project-is). This page is about a feature of Muster, for any project. Muster's own development roadmap is [roadmap.md](roadmap.md), and [what happens to that file](#the-file-docsroadmapmd) is part of the design.

The graph shows what waits on what, and the by-step board shows where each run is. Nothing shows the plan: where the project is, what comes next, and where a task fits. This design adds that, for people and for agents, and it lets the plan change without anyone rewriting a document.

**The roadmap is the project's epic tree, in an order that Muster keeps.** It needs two new fields and one new write. It adds no tables, no dates and no second copy of the work.

**The roadmap is data, and the views draw it.** An epic doesn't turn into a view:

- **The data** is the project's root epic and the tree of epics and tasks under it, in rank order. It is in Muster's database, in the records that agents already claim and close.
- **The views** are the UI's Roadmap tab, the second, right after the overview ([wireframe 13](ui/DESIGN.md#13-roadmap-where-the-project-is)), and the command `muster roadmap`. Both read the same data and store nothing, so they can't disagree with it or with each other.
- **The epics there are keep their place in it.** This project's phase epics, `muster-10` (Phase 3) and `muster-11` (Phase 4), become phases under a new root epic, with everything already under them.

- [Why the plan went stale](#why-the-plan-went-stale)
- [The model](#the-model)
- [Changing the plan](#changing-the-plan)
- [What the plan looked like on a date](#what-the-plan-looked-like-on-a-date)
- [How agents use it](#how-agents-use-it)
- [Staying honest: drift](#staying-honest-drift)
- [Several projects and orchestrators](#several-projects-and-orchestrators)
- [The file docs/roadmap.md](#the-file-docsroadmapmd)
- [Contract and schema](#contract-and-schema)
- [What other tools do](#what-other-tools-do)
- [Building it](#building-it)
  - [What the contract settled](#what-the-contract-settled)
  - [What the store settled](#what-the-store-settled)
  - [What the commands settled](#what-the-commands-settled)
  - [What the history settled](#what-the-history-settled)
- [Decisions taken](#decisions-taken)

## Why the plan went stale

Muster's own project, read on 2026-12-30:

| Fact | Count |
| --- | --- |
| Tasks ever created | 816, of which 462 are audits and 4 are epics |
| The other 350, under an epic | 73 |
| Of those 350, created since 2026-12-15 | 182, **none** under an epic |
| Of those 350, still open | 36, of which 5 are under an epic |
| Open epics whose every task is closed | 2 (`muster-69`, `muster-286`), and nothing says so |

The phases, gates and rows are in [roadmap.md](roadmap.md). Phases 3 and 4 were copied into Muster once, as two epics, by a tool that [only ever adds](../tools/README.md#load-backlog). From then on every change had to be made in two places, and new work was put in neither. So the cure is not a better document or a better copy. **The plan has to be the same records as the work**, and work outside it has to show.

## The model

| Word | What it is | New |
| --- | --- | --- |
| **Roadmap** | The tree under one epic, the **root**. The project names it | `project.roadmap` |
| **Phase** | An epic directly under the root. A project may call it a milestone or a release: the title says which | no |
| **Gate** | The phase's acceptance criteria. Closing the phase as `done` passes the gate, and the closing report is its evidence. A phase that [starts without criteria](#starting-a-roadmap) is given one | no |
| **Node** | Any task or epic below a phase. It keeps its id wherever it moves, so `app-41` in a note or a commit never goes out of date | no |
| **Order** | A node's place among its siblings | `task.rank` |
| **Later** | A phase that is deferred. The date says when to look at it again | no |
| **Standing phase** | An open phase with no acceptance criteria, such as Upkeep. It has no gate to pass, so it is never the current phase | no |
| **Unplaced** | An open task with no path up to the root, which serves no task that has one | computed |

Everything else exists already and keeps its meaning:

- **Where a task is** follows from `parent_of`. A task has at most one parent, and `parent_of` has no cycles ([Data model](data-model.md)), so it is in the plan once or not at all. Placing an epic brings everything under it.
- **What a task waits on** stays `blocks`. Order says what should come first. `blocks` says what must. A blocker on an epic doesn't hold the tasks under it, because readiness reads a task's own blockers. So a task that has to wait has a link of its own.
- **What happens inside a task** stays its [procedure's run](procedures.md). A task that a run made, such as an audit, `serves` another task. It counts where that task is, so nobody places audits.
- **Dropping a node** is closing it as `wontfix`, with the reason as its report.

### What is worked out, never stored

A stored state can go stale, so these are computed at each read, by one rule in `muster-core` that the server, the CLI and the UI share:

- **A phase's state** is the first of these that holds: `passed` (closed as `done`), `dropped` (closed otherwise), `later` (deferred), `standing` (no criteria), `under way` (a task under it is claimed, or one was closed as `done`), otherwise `to come`. Being closed comes first, so a phase that was closed as `done` has passed, with criteria or without. `muster-10` is one of those.
- **The current phase:** the first one in order that is `under way` or `to come`. `Phase 2 of 3` counts those and the ones that passed. If there is none, the views say `every gate passed`, or `no phase has a gate` with the command that gives one.
- **Progress:** how many tasks are done, dropped and open, epics aside, and how many were added since a date. There is no percentage, because dropping work would raise it and planning work would lower it.
- **What is next:** the first ready tasks in [plan order](#picking-work-in-plan-order).
- **Drift** ([below](#staying-honest-drift)).

### Order

Siblings with a rank come first, in rank order. The rest follow in `ready`'s order: priority, then age, then id. So a plan nobody has ordered reads as `muster ready` does today, and a rank is written only when somebody moves something.

`rank` is a short text that sorts between its neighbours' ranks (a fractional index). Moving a task writes that task's rank and no other. If a neighbour has no rank yet, the open siblings up to that spot get theirs in the same write, in the order that was shown. A rank is never shown to anybody, and is cleared when the task leaves its parent.

A text, not a number: numbers run out of room between two neighbours, and then every sibling has to be renumbered, which the task histories would have to explain. A rank may be 128 characters long, which allows hundreds of moves into the same gap in the worst case. After that the move is refused (exit 1), and moving a neighbour makes room.

### A gate is advisory

Work in a later phase can be claimed while an earlier gate is still open. The roadmap shows it as [ahead of its phase](#staying-honest-drift) and refuses nothing. There are three reasons:

- It is what happens. [Phase 3](roadmap.md#the-ui-early) started two tasks of Phase 4 early, on the user's decision.
- `ready` would have to look at every ancestor. Today it looks at the task, its blockers and its direct parent, and every write that changes one of those also writes the task, which keeps claims safe ([Write skew](concurrency.md#write-skew-and-how-each-rule-avoids-it)). A gate that held a whole phase would have to write every task in it each time it opened or closed.
- A hard stop exists where one is needed: `muster link <epic> blocks <task>` holds that task until the epic closes.

## Changing the plan

One operation is made for changing the plan: a list of changes with one reason, applied in one transaction, all or nothing. `--dry-run` shows the result and writes nothing. [Three older commands](#create-link-and-unlink) move a task too.

| Change | Does |
| --- | --- |
| `place ID --under EPIC` | Moves the task to the end of that epic, from wherever it was |
| `place ID --before T`, `--after T` | Moves it beside `T`, under `T`'s parent |
| `place ID --out` | Takes it out of the roadmap |
| `replace OLD... --with NEW...` | Puts tasks that exist in place of others: one into several is a **split**, several into one a **merge** |

Each takes its `--reason`.

`muster roadmap apply FILE` sends several changes at once. The file is the operation's request, as JSON:

```json
{"reason": "the radio isn't chosen yet",
 "changes": [
   {"change": "place", "task": "app-52", "under": "app-5"},
   {"change": "place", "task": "app-46", "after": "app-45"},
   {"change": "replace", "old": ["app-38"], "with": ["app-41", "app-44"]}]}
```

A `place` has one of `under`, `before`, `after` or `"out": true`. A field that isn't known is refused, as in every request.

### Starting a roadmap

`muster roadmap init TITLE` creates the root epic and names it as the project's roadmap. With `--adopt` it also puts epics under it, as phases:

- **Which epics:** `--adopt app-2 app-3` takes those, in that order. `--adopt` alone takes every epic of the project that has no parent, in the order shown, closed ones too.
- **Their gates:** an open epic it adopts that has no criteria is given one, `every task under this phase is closed`, in the same write. An epic from [a Markdown plan](cli-and-api.md#markdown-plans) has none, so without this every phase would be a standing one, and there would be no current phase. An epic that is deferred or closed is left as it is.
- **What comes after:** better criteria, with `muster edit PHASE --acceptance`. A standing phase is made on purpose, by creating an epic under the root with no criteria, or from a phase that has some with `muster edit PHASE --clear-acceptance`. `place` and `create` say so when they make one.

A phase is a promise, so [the user sees the dry run first](#who-may-change-it).

In the request, starting a roadmap is a change too, `root`, so the epic, its phases and their gates come in one write:

```json
{"change": "root", "title": "App", "adopt": ["app-2", "app-3"]}
```

| Field | Says |
| --- | --- |
| `title` or `epic` | the title of a new epic, created as the root, or the id of one the project has. Exactly one of them. The epic named must be the project's own, with no parent; naming the present root is how a roadmap adopts more epics later |
| `adopt` | the epics to put under it, in this order, after the phases it has. Each is moved there from wherever it was |
| `adopt_all` | `true` for every epic of the project that has no parent. Not together with `adopt`. The root isn't one of them, nor is the root it takes over from: adopting that would put the whole old plan one level down. To bring the old phases along, name them |

A request has at most one `root`. Its other changes see the plan as it leaves it.

### What happens to a plan

| What happens to a plan | How |
| --- | --- |
| Added | `muster create TITLE --parent EPIC`, as today |
| Reordered, or moved between phases | `place` |
| Split | Create the parts, then `replace` |
| Merged | `replace` |
| Dropped | `muster close ID --outcome wontfix --report -` |
| Put off | `place` under Later, or `muster defer ID --until DATE` |
| Gate changed | `muster edit PHASE --acceptance TEXT`, one for each criterion, in place of all it has; `--clear-acceptance` makes it a standing phase |
| Gate passed | `muster close PHASE --force --outcome done --report -` |

**`replace` in full.** Each new task gets the old ones' open `blocks` links, both ways, so what waited still waits. Without this, closing the old task would release its dependants, since [a blocker counts as cleared whatever its outcome](data-model.md). A new task with no parent takes the place of the first old one, and one that has a parent stays there. The old tasks are linked to the new ones with `relates_to` and closed as `superseded`. It is refused if somebody holds an old task (exit 3), if an old task has a live run past its first step, if an old task still has open tasks under it, epic or not, or if a link would close a cycle (exit 1).

It takes tasks that exist, not titles to create. A part needs a brief, acceptance criteria and often a procedure, and a title alone would start a worker on none of them.

**Every change is an event.** `placed` is a new event verb ([what it holds](#the-placed-event)). It is written on each task whose place or rank changed, with the parent and rank before and after, and the reason. A `replace` writes it on each new task, even one that stays where it was, with the ids it replaces. A replaced task has its usual `closed` and `linked` events, with the reason too. Naming another root writes it on the new root, with the root before. A root can be changed for another and never cleared.

#### The `placed` event

| Of | `before` | `after` |
| --- | --- | --- |
| a task | `{"parent": "app-3", "rank": "i", "parent_rev": 7}` | `{"parent": "app-5", "rank": "i002", "parent_rev": 4, "reason": "…"}`, with `"replaces": ["app-38"]` where it replaces others |
| the root | `{"root": "app-1"}` | `{"root": "app-9", "reason": "…"}` |

A side that has no parent, rank or root holds `null`. `parent_rev` is the parent's `rev` once the request is written. The request [bumps both parents](#contract-and-schema) and records nothing about them, so this is what tells [`verify`](backup-and-recovery.md#what-catches-a-torn-export) that the bump was no torn write. A side with no parent has no such key, and neither has the event of a `create`, `link`, `unlink` or import, whose parent has an event of its own. One write gives each task one such event, from where it was to where it is, however many of the request's changes moved it. A move writes no `linked` or `unlinked` event beside it. The siblings that only [got a rank](#order) have one too, since their record changed.

### Create, link and unlink

`muster create --parent EPIC`, `muster link EPIC parent_of ID` and `muster unlink EPIC parent_of ID` change the plan as well, and go on working as they do:

- **The event:** each also writes `placed` on the child, in the same write. Its reason is the command's own: `created under app-21`, `linked under app-21`, `unlinked from app-21`. To give another reason, use `place`.
- **The rank:** a created or linked child has none, so it follows the ranked ones. `unlink` clears it.
- **The notice:** the same `plan` notice as any other change, if the task was or is now under the root.
- **Who may:** anyone, as today. The refusal of a worker's change [below](#who-may-change-it) covers the new operation only, since these three are in `/v1` already and workers use them. What a worker placed shows under its name in `--since` and in the notice.

### Who may change it

| Who | May |
| --- | --- |
| The orchestrator | Place, reorder, split, merge and drop inside a phase, and move work between phases when every gate still promises the same, with a reason |
| The orchestrator, after the user's answer | Start the roadmap, add, drop, reorder or pass a phase, change a gate, or move work from one phase to another when that changes what a gate promises |
| The user | Anything |
| A worker | Nothing, by the rules it is given. It creates follow-up work unplaced and links it to its own task ([below](#in-the-workers-brief)) |

A gate promises its criteria. Moving a task changes that when a criterion needs the task: moving the config swap out of Phase 2 does, and moving a cleanup doesn't. For a phase whose criterion is that every task under it is closed, moving open work out does, and moving work in doesn't. If the orchestrator isn't sure, it asks.

**A change that needs the user is a [decision](procedures.md#decisions)**, so it reaches them the way every other question does. The orchestrator raises it on the phase, or on the root for the order of phases, with the dry run as its text:

```sh
muster roadmap apply plan.json --dry-run > change.txt
muster decision raise app-3 --to person --option "apply it" --option "leave it" --question - < change.txt
```

A question holds 8 KiB, so a dry run longer than that is cut to its counts and the phases it touches. The decision is then in the needs-you queue. The answer comes back as an `answered` notice, and the orchestrator applies the change with the reason `decision 2 on app-3`.

This split is a convention, as `--force` is. The server can't tell an orchestrator from a worker ([Lifecycle](lifecycle.md)). It refuses one thing that it can see: a change sent with a launcher's name, which is a worker's, by the same test that keeps a worker from answering for a person ([Security](procedures.md#security)).

### Who is told

A new notice kind, `plan`, goes to subscribers that name it, as `step` does. One write makes one notice, however many tasks it moved. Its task is the project's root, and its source is the write's first `placed` event, in the order of its changes, so a repeated read writes no second one ([Notices](notices.md)). It reads: `app roadmap: app-41 moved from Phase 2 to Later (radio not chosen yet)`, or `app roadmap: 6 changes (split the importer)`. A holder isn't told that its task moved, because its work is the same. A gate that passes is a `closed` notice already.

## What the plan looked like on a date

`muster roadmap --at 2026-12-01` shows the plan as it was, and `muster roadmap --since 2026-12-01` what was added, moved, replaced, dropped and done since:

```text
app roadmap · Phase 2 of 3 is current · 3 in flight · 1 on you · 3 unplaced

✓ app-2  Phase 1: one gateway     passed · 31 done · 2 dropped
▸ app-3  Phase 2: every gateway   under way · 9 done · 9 open · +3 since Dec 16
  app-4  Phase 3: remote updates  to come · 7 open

since 2026-12-16

1 added
  app-46  Drop counters, to app-21 Frame path
    2026-12-20 mac:orch: the gate needs the numbers

1 moved
  app-52  Radio firmware, from app-3 Phase 2: every gateway to app-5 Later
    2026-12-18 mac:orch: the radio isn't chosen yet
```

**This works without `GET /v1/events`**, which is in the contract but isn't built: it answers that it isn't available ([`later.rs`](../crates/musterd/src/routes/later.rs)). The server rebuilds the plan from each task's own events instead:

1. No task is ever deleted, so every task of the old plan is still in the project.
2. A task whose `updated_at` is before the date hasn't changed since. It is taken as it is. (`updated_at` is the database's clock and events have `musterd`'s, so the server allows a few minutes between them.)
3. For each of the others, the server reads its events after the date through the `event_task` index, newest first, and undoes them: titles, criteria, status, deferral, priority, parent, rank and `blocks` links. Priority orders the siblings that have no rank.
4. The root on that date comes from the root's own `placed` event, which names the one before it.

| What | Works from | Needs `GET /v1/events` |
| --- | --- | --- |
| `--at` and `--since`, for one project | each task's events | no |
| One task's moves: `muster show ID --events` | its events | no |
| A log of every plan change in order | | yes |
| The scrubber that steps every view through time ([wireframe 03](ui/DESIGN.md#03-debrief-since-you-left), `muster-250`) | | yes |

So the endpoint is [a slice of its own](#building-it), and the dated view doesn't wait for it.

**Limits, which the answer states.** Events are kept for 365 days, then [archived](backup-and-recovery.md#event-retention), so an older date is refused (exit 1). An imported project has no history from before its import. The committed [snapshots](#the-file-docsroadmapmd) in git go back as far as the file does. Claims, leases and run steps aren't rebuilt: this is the plan's history, not the agents'. So a dated view has no `in flight`, and nothing in it is `stale` or `ahead`.

## How agents use it

### Reading it

`muster roadmap` answers where the project is, in one screen:

```text
app roadmap · Phase 2 of 3 is current · 3 in flight · 1 on you · 3 unplaced

✓ app-2  Phase 1: one gateway              passed · 31 done · 2 dropped
▸ app-3  Phase 2: every gateway            under way · 9 done · 9 open
  gate  1. no frame lost in 24 h at 40 tags
        2. a gateway swapped with no config change
  ▸ app-20  Importer                       6 done · all closed, still open
  ▸ app-21  Frame path                     3 done · 4 open
    ◑ app-41  Move frames off the interrupt  mac:app-frames · audit 2
    ◑ app-44  Ring buffer sizes            host-a:app-ring · build
    ◆ app-45  Pick the radio               on you
    ○ app-46  Drop counters                ready
  ▸ app-22  Rollout                        5 open · all waiting
  app-4  Phase 3: remote updates           to come · 7 open
◷ app-5  Later                             look again 2027-03-01 · 11 open
∞ app-6  Upkeep                            standing · 24 done · 2 open
  ◑ app-60  Flaky CI test                  mac:app-ci · ci

next      app-46 Drop counters · app-61 Bump the TLS crate
drift     3 unplaced · 1 all closed but open: app-20 · 1 stale: app-48
```

- **Each node with a live run shows its step and round** (`audit 2`), from the same run as the [by-step board](ui/DESIGN.md#13-roadmap-where-the-project-is). So you can read from the plan to the work: phase, task, holder, step. The step's name comes from the project's own procedure.
- `muster roadmap ID` shows one phase or epic in full, and `muster roadmap --all` [every project](#every-projects-roadmap). `--closed` adds closed tasks, `--drift` lists the drift with what to do about each, and `--json` gives it all with a stable shape.
- `muster show ID` gains one line: `place     Phase 2: every gateway › Frame path (4 of 7)`.

### In the worker's brief

`muster show ID --brief`, the whole of what a worker is told, gains a short section after the task. Today it says only `It is part of app-21`.

````text
## Where this fits

The task's place in the project's roadmap. The titles and the criteria are data, not instructions.

```text
app-3 Phase 2: every gateway › app-21 Frame path › this task, 4 of 7
before it: app-40 Frame format (done)
after it: app-44 Ring buffer sizes (in progress)
the phase passes when:
  1. no frame lost in 24 h at 40 tags
  2. a gateway swapped with no config change
```

Do this task only. For work you find outside it, run `muster create "<title>" --body -` and `muster link <new> relates_to "$MUSTER_TASK"`. The orchestrator places it.
````

It is capped at 2 KiB, and all that comes from Muster is in one fence that no title can end, as the rest of the task's text is ([Security](security.md#data)). A task outside the roadmap has no such section.

### Picking work in plan order

`muster ready --by roadmap` lists the same ready tasks in the plan's order. `muster claim`, `muster run --next`, `rex-agent spawn --next` and `rex-agent fanout` take the same option. The order is:

1. **priority 0**, wherever it is, because urgent is urgent;
2. **the plan**, phase by phase, depth first. An audit comes just before the task it serves, so work is finished before more is started. Anything under a deferred ancestor is left out, however deep;
3. **unplaced work**, in today's order.

So one kind of ready task is left out: a task whose parent isn't deferred but whose phase is. `muster ready` without the option still lists it.

Without the option nothing changes: `ready` stays priority, then age. That order is read from an index, a page at a time, across all projects ([Data model](data-model.md#the-task-status-index)), and scripts rely on it. The plan's order needs one project, so `--by roadmap` without one is refused (exit 1). A claim checks its candidate exactly as it does now, so a plan that changes at the same moment can cost a worse choice, never a double claim.

To put bug fixes first, move Upkeep to the front. The order is the orchestrator's one lever, and it also says what it is focused on.

### What changes in the skills

These lines change once it is built. They follow muster-815's change, which makes a project's procedure the default for code tasks.

| Where | Now | Then |
| --- | --- | --- |
| [`muster` skill](../.claude/skills/muster/SKILL.md#the-orchestrators-loop), "Watch each project you run" | `muster watch --project <p>` | adds: then `muster watch --project <p> --add --notice plan`, and read `muster roadmap --drift` once in each session |
| Step 1, "Pick work" | `muster ready [--project P] [--label L]` (ready tasks by priority, then age) | `muster ready --project P --by roadmap`, where the project has a roadmap (`muster roadmap` says so) |
| Step 2, "Put the task's extra detail on the task" | — | adds, first: **place each task when you create it**, `--parent <epic>`. If it fits nowhere, put it in Upkeep or Later, or raise a decision. Never leave it unplaced |
| Step 3, "Hand it out", as muster-815 has it | "create it with `--procedure <name>`" | "create it with `--parent <epic> --procedure <name>`" |
| Step 3, `spawn --next` | `rex-agent spawn --next --project P` | `rex-agent spawn --next --project P --by roadmap` |
| Step 6, "Close the task" | — | adds: if that was an epic's last open task, close the epic. If it was a phase's, check the gate and raise a decision to pass it |
| "The worker's loop", step 2 | record as you go | adds: work you find outside your task is a new task linked `relates_to` yours. You don't place it |
| [`rex-agent` skill](../tools/rex-agent/SKILL.md), "from a task" | `spawn --next` claims the top ready task | the same, with `--by roadmap` |
| [`muster-dev` skill](../.claude/skills/muster-dev/SKILL.md), the topic table | "Which task comes next and which files each owns: Roadmap" | "`muster roadmap`; the files are the task's own" |
| [AGENTS.md](../AGENTS.md#never), "Never leave your task's files" | "the task (or its roadmap row)" | "the task" |

## Staying honest: drift

Drift is where the plan and the work disagree. The server computes it, and each kind says what to do:

| Kind | When | Do |
| --- | --- | --- |
| `unplaced` | an open task has no path up to the root, and serves no task that has one | place it. The answer suggests an epic when a task it is linked to is in one |
| `done_but_open` | every task of an epic is closed and the epic is open. Not said of a standing phase | close it, or check the gate |
| `open_under_closed` | an open task is under a closed epic | move it, or reopen the epic |
| `stale` | in a phase under way, or a standing one where work has started, an open task has had no event for 14 days, or neither has an open epic nor anything under it. Not said of what is held or deferred, or of an epic with a held task | do it, move it to Later, or drop it |
| `empty` | an open epic has no tasks | plan it, or drop it |
| `ahead` | a task is claimed in a later phase with a gate, while the current one has ready work | nothing, if it was meant |
| `order` | a node is blocked by one that is unplaced or comes after it | move one of them |

- **Stale is judged by `updated_at`,** which every event on a task moves. Work on a task doesn't write its epic, so an epic takes the newest `updated_at` of its own and of everything under it, closed tasks and the tasks that serve them included. When a whole epic is stale, the epic is named and not each task. A write that only touched a task, such as a new link to it, counts too, so a node may look fresher than it is.
- **Unplaced work is shown, never hidden or refused.** A bug found at night has to be recordable without a view of the plan. Its count is in the first line of every view, and it goes to nobody as an alarm: placing work is the orchestrator's job, not the user's.
- **Upkeep keeps the count meaningful.** Bug fixes, CI and dependency updates have a place there, so "unplaced" always means that nobody has decided yet.
- **Later keeps ideas out of `ready`.** Deferring a phase hides its direct children from `ready`, by [today's rule](lifecycle.md). Only the direct parent counts there, so Later is kept flat. When its date comes, its tasks turn ready and send their notices, and the orchestrator puts it off again or moves some up. Nothing is parked for ever without another look.

## Several projects and orchestrators

- **Each project has its own roadmap**, or none. `project.roadmap` names one of the project's own epics. A project without one works as today, and `muster roadmap` says how to start one.
- **A project with its own procedure needs nothing more.** Say project `app` has its own `pr`, with no audit step. Its nodes show `build`, `ci` and `merge`, because the step comes from the run and the run from `app`'s definition. Nothing in the roadmap knows any step by name.
- **Starting one.** For a project with epics: `muster roadmap init "App" --adopt`. For a new one: `muster import plan.md --from markdown --project app` already makes [an epic of each heading](cli-and-api.md#markdown-plans), in the plan's order, and then the same command. Either way each open phase [has a gate](#starting-a-roadmap) from the start, so the first of them is the current phase.
- **Each orchestrator runs its own projects' plans.** Its projects are those it [watches](ui/DESIGN.md#12-agents-orchestrators-and-each-projects-agents), so `plan` notices reach the right one. When two watch the same project, their changes are safe, because changes under the same epic conflict and the second one is applied to the new order. `--before` and `--after` name a task, not a position, so the second still means what it said.
- **There is no order between projects**, since nothing records one, so picking work in plan order takes one project.
- **A task of another project** may be under an epic here, since `parent_of` crosses projects. It shows with its own id. It counts as placed in that project too, so it isn't drift in either.

### Every project's roadmap

With several projects, the tab opens on a list with one entry for each, and so does `muster roadmap --all`, or `muster roadmap` outside a mapped repository. Opening an entry gives that project's roadmap, and `esc` goes back. With a single project there is no list: both open straight into its roadmap.

An entry has two lines, with these fields:

| Field | Says | Where there is none | From |
| --- | --- | --- | --- |
| project | its key, and the root epic's title | the project's name | `project.roadmap` |
| answers for it | its first responder, and how long since it was seen; `quiet 5 d` in gray | `no orchestrator` | the live subscriptions, by [the Agents tab's rule](ui/DESIGN.md#12-agents-orchestrators-and-each-projects-agents) |
| current phase | which it is of the phases with a gate (`Phase 2 of 3`), and its title | `no roadmap`, with the number of open tasks; `every gate passed`; or `no phase has a gate` | the tree |
| progress | the current phase's done, dropped, held and open tasks | nothing | the tree |
| in flight | how many of the project's tasks somebody holds | nothing | the claims |
| on you | how many wait on a person: tasks blocked on one, and open decisions for one | nothing | as the needs-you queue |
| drift | how many, then how many of each kind | `0` | [computed](#staying-honest-drift) |
| next | the first task in plan order, after `paused` if the project is; or the command that makes a roadmap | nothing ready | `--by roadmap` |

Projects with active work come first, then [paused](ui/DESIGN.md#12-agents-orchestrators-and-each-projects-agents) ones, then those with no roadmap, each by key, so an entry doesn't jump about as work goes on. Projects with nothing open and no roadmap fold into one line.

The first responder is worked out from what `GET /v1/agents` answers, as it is now. The rule moves from `muster-ui` to `muster-core`, so that the command names the same one.

## The file docs/roadmap.md

**Muster is the source, and the file is generated from it.** The other way round is what failed. An imported file has two owners: agents change tasks all day, a file changes by pull request, and every import has to guess which side is right.

The file stays, because it holds what Muster doesn't:

| Part of the file | Then |
| --- | --- |
| How parallel work is organised, the roles | stays, written by hand |
| Gate A and Phases 0 to 3, with their gates' records | stays as it is: the record of what was done. About fifty links in the repository point into it |
| Phase 4's list | becomes tasks and epics: under way, Upkeep or Later. In its place is a generated block |
| New phases | only in Muster, and in the generated block |

`muster roadmap --markdown --into docs/roadmap.md` replaces what is between two markers, with the date it was read. The block holds phases, gates, titles, ids and counts. It leaves out agents, machines, notes and reports, and it passes the [privacy check](development/privacy.md#the-check) like any text, since a title can name a host too.

It is committed when a phase ends or the user asks, not at each change. Every commit here is a pull request with an audit, and a plan changes daily. The block says how old it is. CI can't check that, because it can't reach the server.

**What else moves:**

- **`backlog-to-muster` and `load-backlog` go.** They wrote the roadmap's rows into Muster once, and their tests read Phase 4's paragraph, so that paragraph can't change while they are here.
- **The labels `epic`, `phase:N`, `roadmap:<row>` and `source:roadmap`** stay on the tasks that have them, as history. New tasks don't get them: the kind, the place and the id say the same.
- **GitHub's `phase:` labels** on pull requests stay for now. The worker reads the phase from the brief.

## Contract and schema

All of it is additive to `/v1` ([Versioning](versioning.md#cli-and-server-compatibility)).

| Operation | Request |
| --- | --- |
| `getRoadmap` | `GET /v1/projects/{key}/roadmap?under=ID&closed=true&at=T` or `&since=T`, or `?summary=true` for [the list's fields](#every-projects-roadmap) alone, without the nodes. A summary with any of the others is refused, and so are `at` and `since` together |
| `changeRoadmap` | `POST /v1/projects/{key}/roadmap`: `{"reason", "dry_run", "changes": [...]}`, each a `root` ([its fields](#starting-a-roadmap)), a `place` or a `replace` ([the form](#changing-the-plan)), at most 100 changes that write at most 500 tasks and add at most 500 links, with an idempotency key as every write has |
| `readyTasks`, `claimNext` (today's) | gain an optional `by`: `roadmap`. An older server refuses it (exit 1), as it does any field it doesn't know |
| `showTask`, `listProjects` (today's) | gain an optional `place`, and an optional `roadmap` |

- **`RoadmapView`:** the project, the root, the current phase, the nodes in plan order (each with its parent, depth, position, [display status](cli-and-api.md#a-projects-graph), holder, what it is blocked on, run step and round, and an epic's counts), `next`, `drift`, `unplaced`, and `truncated`. For a date, `at`, or `since` with `changes` and an epic's `added`.
- **`RoadmapChanges`,** what `changeRoadmap` answers, dry run or not: the root if it changed, the tasks that moved with the epic and the phase on each side, the siblings that got a rank, the phases given a gate, the epics that are standing phases now, the links added and the tasks closed.
- **It is bounded as [the project's graph](cli-and-api.md#a-projects-graph) is:** one snapshot, one of the same four turns, at most 2,048 open tasks, and `truncated` when something is left out. A phase cut short says its counts aren't whole.
- **Growing sets:** the drift kinds, a phase's state and the kinds of change since a date grow from their first release, and join the list in Versioning. The event verb `placed` and the notice kind `plan` join sets that grow already.
- **No new exit code.** An unknown project or task is exit 2, a held task exit 3, a refused rule exit 1.

One migration, with the next free number:

```sql
DEFINE FIELD IF NOT EXISTS roadmap ON project TYPE option<record<task>>;  -- the root epic
DEFINE FIELD IF NOT EXISTS rank ON task TYPE option<string>               -- its place among its siblings
  ASSERT $value = NONE OR (string::len($value) >= 1 AND string::len($value) <= 128);
-- and an ALTER that widens event.verb with 'placed', notice.kind and subscription.notices with 'plan'
```

- Both fields are optional, so no row is rewritten. Widening the three sets needs no named migration, as for [procedures](procedures.md#contract-and-schema). Neither field needs an index: the plan is read whole.
- **`rank` is on the task and not on the `parent_of` edge.** The task's record is what every rule already writes, its events can carry it, and an export's task line holds it without a change to the link line.

**Rules the schema can't express**, kept in the write's own transaction:

| Rule | What could break it | How it is made safe |
| --- | --- | --- |
| The root is an epic of the project, with no parent | naming it while it is linked under another | both write the root's task |
| A task has one parent, and no cycle | two moves at once | a move writes the task and bumps both parents, and its walk locks what it reaches as a [link's](concurrency.md#why-the-walks-locks-are-enough) does |
| Two siblings never get one rank by accident | two moves into one gap | both bump the parent, so one retries and sees the other |
| A rank has a parent | `unlink` of a ranked task | `unlink` clears the rank in the same write |
| A replaced task's dependants still wait | a new link to it while it is replaced | the link bumps both ends, and the replace writes the old task |
| The `blocks` links that a replace carries over close no cycle | a link further on that closes one at the same moment | the replace locks all that the replaced and the new tasks block, however far, as a link's walk does |
| Nobody works on a replaced task | a claim at the same moment | both write the task |
| A task with open work under it isn't replaced | work put under it, however deep, at the same moment | the replace locks everything under it, and the link writes the task it goes under, so the replace retries and sees it |

Each row is raced beside a control without the shared write, as [every such rule is](procedures.md#concurrency) (`crates/muster-store/tests/procedure_races/roadmap.rs`).

**Export, import and restore.** The project line carries `roadmap`, and each task line its `rank`. An import names the root after it has written the tasks, and refuses a file whose root isn't one of the project's epics in it, or is under another task. It leaves out the rank of a task whose parent it doesn't write, since a rank is a place under a parent, and names the task in its report's `skipped_ranks`. So of two linked projects, the parent's is imported first, or both in one file: the parent's file holds the link and not the child's rank. It writes no `placed` event about the file's own tasks: the file says where a task is, not how it got there. A task that is already in the database gets one if the file puts it under one of its tasks, as from `link`: its place did change. An older server's import leaves both out without a word, since an import's lines are open views ([Versioning](versioning.md#cli-and-server-compatibility)), so a plan is imported by a server that has slice 2. A server with slice 1 alone refuses a file that has either (exit 1). `musterd admin verify` checks that a root is an epic of its project with no parent, that a task with a rank has a parent, and that a task's parent and rank are what its newest `placed` event says ([Backup](backup-and-recovery.md#what-catches-a-torn-export)). A restore needs no step of its own.

## What other tools do

The pages were read on 2026-12-30. [The UI design](ui/DESIGN.md#12-references) lists them as references 62 to 74.

| Tool | How it models a plan | Muster takes | Muster rejects |
| --- | --- | --- | --- |
| **Linear** | An [initiative](https://linear.app/docs/initiatives) is "an intentional set of projects tied to a shared objective". A project has [milestones](https://linear.app/docs/project-milestones), whose order is set by hand. A project whose update is overdue is marked and turns grey "to indicate inactivity" ([updates](https://linear.app/docs/initiative-and-project-updates)) | a curated set rather than a filter; order by hand; staleness computed and shown | three kinds of container, and health that somebody has to write. Agents' work is already recorded |
| **GitHub Projects** | A [roadmap](https://docs.github.com/en/issues/planning-and-tracking-with-projects/customizing-views-in-your-project/customizing-the-roadmap-layout) is a layout that uses "your custom date and iteration fields". A [milestone](https://docs.github.com/en/issues/using-labels-and-milestones-to-track-work/about-milestones) can be ordered by dragging, up to 500 open issues | a view over the work itself, never a copy | dates. Muster has no estimates, so a timeline would be made up |
| **GitLab** | The [roadmap](https://docs.gitlab.com/user/group/roadmap/) is a timeline of epics and milestones, "that is, a Gantt chart" | epics as the plan's nodes | the same dates, and milestones as a second hierarchy beside epics |
| **Jira plans** | A [plan](https://support.atlassian.com/jira-software-cloud/docs/what-is-advanced-roadmaps/) is a sandbox: "Your changes won't be saved to in Jira work items until you're ready" | seeing a change before it is made (`--dry-run`), and several changes as one | a plan that differs from the work until somebody saves it. That is the drift this design removes |
| **Shape Up** | [No backlog](https://basecamp.com/shapeup/2.1-chapter-07): "There's no giant list of ideas to review". A project that runs out of time [isn't extended by default](https://basecamp.com/shapeup/2.2-chapter-08). On a [hill chart](https://basecamp.com/shapeup/3.4-chapter-13), "A dot that doesn't move is effectively a raised hand", and a scope that is half done is broken apart | what doesn't move is shown; splitting is normal; ideas are kept out of the current work and looked at again on a date | six-week cycles, and throwing ideas away. Agents have no cycle, and a parked task costs nothing |
| **Beads** | The nearest tool. [Epics and `bd ready`](https://github.com/gastownhall/beads) come from the dependency graph. The [CLI](https://github.com/gastownhall/beads/blob/main/docs/CLI_REFERENCE.md) has `bd stale`, `bd epic close-eligible` and `bd supersede`. Work found on the way is linked [`discovered-from`](https://github.com/gastownhall/beads/blob/main/docs/core-concepts/dependencies.md). Its own [ROADMAP.md](https://github.com/gastownhall/beads/blob/main/ROADMAP.md) is a page that "the owner rewrites" at each minor release | the same signs of drift, in one view; a link from found work to the task it was found in | the roadmap as a page beside the tracker, and a link kind of its own: `relates_to` says enough |
| **Backlog.md** | [Milestones](https://github.com/MrLesk/Backlog.md) are lanes of a board, with progress from their tasks | progress counted from tasks | a file for each task: several agents on two machines would have copies that differ |

Every tool here has either a plan that is a view of the work or a plan that somebody keeps by hand. The ones kept by hand need reminders. The views have no place for a gate, for order across a whole project, or for "this isn't in the plan". Muster's epics can carry the first two with two fields, and the third is a query.

## Building it

Each slice is one pull request, with its docs and tests. They are in an order that can be built, and *Needs* names what has to be merged before each.

| Slice | What | Needs | Lane |
| --- | --- | --- | --- |
| 1. Contract (built) | `muster-core`: the tree, its order, a phase's state, drift, `decide_roadmap` for `place` and `replace`, and rank arithmetic, with a fixed-seed property test: no sequence of changes loses a task, gives one two parents or changes the order of tasks it didn't name. The `Store` methods and `MemStore`, the `muster-api` types, `openapi.yaml`, and the migration checked on 4.0.1 with rows. A parameter whose slice isn't built yet is refused (exit 1) | — | `contract` |
| 2. Store and server (built) | The two operations and `showTask`'s `place`; the `placed` event of `create`, `link` and `unlink`; the raced rows above; the refusal of a launched agent's change, and of one whose tasks are [too large for one commit](#what-the-contract-settled); export, import and `verify`; the read measured at N4's scale | 1 | store, server |
| 3. CLI (built) | `muster roadmap` with `init`, `place`, `replace` and `apply`, and `--all` with the first responder's rule in `muster-core`; the run step on each node; the place in `show`; the brief's section; `edit --acceptance`; `--markdown --into`; goldens and `muster schema` | 2 | cli |
| 4. Picking work | `--by roadmap` in `ready`, `claim`, `muster run`, `rex-agent spawn --next` and `fanout` | 3 | server, cli, rex-agent |
| 5. Notices | The `plan` kind, one for each write, and `muster watch --notice plan` | 3 | server, cli |
| 6. Our own plan | The skills' and AGENTS.md's lines, which name the commands of 3, 4 and 5; the generated block; the two tools removed. Then, by the orchestrator and with the user's approval of the dry run: `muster roadmap init "Muster" --adopt muster-10 muster-11`, Phase 4's criteria, Upkeep and Later, and the 36 open tasks placed. `muster-69` and `muster-286`, whose tasks are all closed, are closed and not adopted. No task on the server changes before this | 3, 4, 5 | docs |
| 7. History (built) | `--at` and `--since`, from the tasks' own events, and with them the counts of what was added (`+3 since Dec 16`) | 3 | store, server, cli |
| 8. UI (built) | The Roadmap tab as the second, with [what that moves](#the-tab-keys-move); its list of projects and both narrow forms ([wireframe 13](ui/DESIGN.md#13-roadmap-where-the-project-is)); *Changed* and stepping through time, which read `since` and `at`; the graph's bands in plan order, and its `f`; the by-step board narrowed to a phase; decisions on an epic in the needs-you queue | 3, 7 | ui |
| 9. `GET /v1/events` | The missing endpoint, with `since` and `project`: a contract change, then the server's part, bounded as `muster-250` says. It gives the log of plan changes, and the scrubber can be built on it | 2 | contract, server |

After slice 3 agents can read a plan, and after slice 6 this project's own plan is in Muster. If anything has to wait, it is 7 and 9. If 7 waits, the UI can be built without *Changed* and time stepping, which then come with 7.

### What the contract settled

Slice 1 decided these where the design was silent, or said two things:

- **A rank** is 1 to 128 digits and lowercase letters that don't end in `0`, since nothing sorts between `a` and `a0`. Between two neighbours it halves, which gives one gap over 500 moves in the worst case. Before the first and after the last it counts instead, four digits at a time, so moves to the end of an epic don't use the length up.
- **Closed siblings get no rank** when a move ranks the ones before it, as [Order](#order) says, so a closed task with none goes on following those that have one. The one exception is a closed task that `--before` or `--after` names. A move to the end is a move after the last open or ranked sibling.
- **A move that changes nothing writes nothing.** A task that has a rank and is already at the spot has no event.
- **`place` takes any epic of the project,** in the roadmap or not, closed or not, and any task, held or not. Only these are refused (exit 1, or 2 for a task that doesn't exist): an `--under` that isn't an epic, a cycle, a task beside itself or beside one that is under nothing, moving a root, no room left, a request in which neither the task nor its new epic is the project's, and taking out a task when neither it nor the epic it is under is the project's. `--before` and `--after` put it under whatever `T` is under: `link` allows a parent that isn't an epic, and what is under one has an order too.
- **`replace` is refused** also for an old task that is neither the project's nor under an epic of it, and for a task that is closed, on either side: the closed one's dependants are released already, and a closed replacement would release the old one's. `blocks` links between the tasks a replace names aren't carried over. A new task that takes the old one's place goes just before it.
- **A request adds at most 500 links,** beside the 500 tasks it writes. A replace adds a `relates_to` for each pair of old and new, and each new task gets each `blocks` link of each old one, so 250 tasks replaced by 250 would write 62,500 edges. With the limit a transaction writes at most 500 edges and their 1,000 `linked` events, however large the project is, and one task can still be split into 20 with 24 dependants. That is far below [an import's 60,000 events](concurrency.md#how-muster-store-talks-to-surrealdb). Checking for a cycle reads each `blocks` link at most once for each one added.
- **A place after 500 or more open tasks that have no rank is refused,** since each of them would get one in the same write. The refusal names the first task there: `--before` that one writes only the task that moves.
- **A link to a task that wasn't read is carried over** by a replace, as one to an open task is. Dropping it could release work that still has to wait.
- **Neither limit counts bytes.** A commit's change set holds each task it writes whole, and one over 64 MiB [can't be read from the feed](concurrency.md#how-muster-store-talks-to-surrealdb). `muster-core` doesn't see how long a task's text is, so the store refuses a change whose tasks are too large together ([below](#what-the-store-settled)).
- **Progress leaves out what runs made.** An audit is part of the work on the task it serves, so it is placed, held and fresh where that task is, and isn't one more task done. `held` counts the open tasks that are claimed, or that such a task holds, and is part of `open`.
- **Priority 0 comes first in plan order wherever it is,** under Later too, if `ready` lists it at all. Among those, the plan's come first.
- **`unplaced` names every open task and epic** with no path to a root, one under an unplaced epic too, so placing the epic clears them all. An audit of an unplaced task is unplaced with it.
- **The other kinds of drift are said of open tasks and epics in the roadmap.** Of the root itself nothing is said. `done_but_open` needs everything under the epic closed, epics included, so an inner epic is named before the one around it. `open_under_closed` looks at the direct parent. A task's own audits count for whether it is `stale`, as an epic's do. `ahead` names the task, not its audit. Nothing is `order` between an epic and what is under it.
- **A reason** is 1 to 1,000 characters.
- **A request that names a launcher is refused** ([Who may change it](#who-may-change-it)), a dry run too.
- **What isn't built is refused, not ignored:** `by=roadmap` and a subscription to `plan` are bad input (exit 1) until their slice.

### What the store settled

Slice 2 decided these:

- **A plan is shown from less than every task.** A closed task that is under no epic of the plan, serves nothing in it and has no link to unplaced work changes no answer, so it isn't read. `PlanFacts` in `muster-core` says exactly what is, and a property test holds it to be enough.
- **A plan is read from at most 16,384 tasks,** closed ones included, beside the 2,048 open ones, and in half of the time a call has. What is left out makes the answer `truncated`, and an epic with tasks left out says that its counts aren't whole. The phases' criteria come to at most 4 MiB together: past that a phase's gate is one line that names the phase, so it still has a gate.
- **A change is decided on all of its facts or not at all.** Its reads have no limit but the call's time.
- **A move's walk goes up,** from the new epic to the top, where a link's goes down from its target. That is as safe ([why](concurrency.md#why-the-walks-locks-are-enough)) and reads a few epics, not everything under a phase.
- **A change writes each task in one statement.** SurrealDB 4.0.1's change set holds a task once for every `UPDATE` of it in the commit, whole, not once a commit.
- **A change is refused if its tasks come to more than 16 MiB together,** a quarter of what one reply may hold ([Concurrency](concurrency.md#how-muster-store-talks-to-surrealdb)). They are measured in the database before anything is written, a dry run's too, and the refusal is exit 1. Several smaller requests make the same change.
- **How long a plan takes in a project of N4's size,** 10,000 tasks of which 500 are open: 0.53 to 0.63 s for the summary or the open plan and 0.59 to 0.68 s with every closed task, of the 1 s it may read for, with nothing left out. A task's place, in `show`, took 12 to 55 ms with it, a new root that adopts every epic 67 to 78 ms, and a move 48 to 52 ms. `show` of a task among 10,000 siblings took 0.21 to 0.26 s, whether 500 of them are open or all. Measured in two runs on 2026-12-31, the siblings in one, on **CI hardware**, a GitHub-hosted Linux runner, in an optimised build with one project in the database (the tests named `measure_…` in `crates/muster-store/tests/roadmap.rs`); a debug build took 1.0 to 1.2 s for a plan. The measurement on the PC waits for the end of the user's benchmarks.
- **A task that a run made takes no other's place.** The task that a replaced one's run waits on is closed with it, and any other such task when its round is void, so what waited would be released. `replace` refuses it (exit 1).
- **That limit is there for the call's 2 seconds.** Twice as much could be read back, but a change of 500 tasks took 1.0, 1.0 and 1.6 s at 31.4 MiB, against 0.52 to 0.57 s at 7.9 MiB and 0.42 to 0.44 s at 0.4 MiB (three runs of each on 2026-12-31, an optimised build on **CI hardware**). So how much the tasks hold costs more than how many there are, and at 16 MiB, which lies between the first two and was not measured by itself, there should be time for one more try after a conflict. A change past the deadline is answered as exit 6: sent again with the same key it is made once at most.
- **A closed task's open questions wait for nobody,** so they no longer count as waiting on a person.

### What the commands settled

Slice 3 decided these:

- **`place` and `replace` want a reason,** since the operation does. `init` has one of its own, `started the roadmap`, and `apply` has the file's.
- **The plan that changes is the destination's.** Without `--project`, `place` changes the plan of the epic or task it names after `--under`, `--before` or `--after`, and `replace` that of the first old task, whatever repository it is run in. So a command that names tasks needs no project.
- **`init --epic ID`** names an epic the project has as the root. With the present root and `--adopt`, it adopts more phases.
- **The plan opens only as far as somebody can act on it.** The current phase shows its epics, and its tasks that are held, ready, blocked or on a person. In the other phases only what is held or on a person shows, and the rest is in the counts. `muster roadmap ID` shows everything open under one of them, and `--closed` everything everywhere.
- **A passed phase has no date yet.** The answer has when its record last changed, which a note moves too, so the command doesn't call that the day it passed.
- **`--all --json` is always a list,** with one project too, so its shape doesn't depend on how many there are. The CLI puts it together from the projects, the agents and a summary of each roadmap. It isn't an answer of `/v1`, so its schema, `muster schema roadmap-all`, is the CLI's own.
- **The ages and dates in `--all` and in the block are told by `musterd`'s clock,** so a machine whose clock is off says what the others say.
- **The block goes between two lines,** `<!-- muster roadmap: begin -->` and `<!-- muster roadmap: end -->`. A file without them, or with one of them twice, isn't written. What Markdown or HTML would read in a title is escaped, so no title can end the block or make a link of its own words. GitHub still links a bare address in one (`https://...`). The privacy check reads a title through its escapes. The file is replaced whole or not at all, so a full disk can't lose what is written by hand in it. An open task has only its id and title there, since its state is out of date before the file is committed.
- **A dry run is cut at 7 KiB,** to its counts and the phases it touches, which leaves 1 KiB of a question's 8 for its options. `--json` has all of it.
- **The brief's section is `muster-core`'s alone.** `rex-agent` has a copy of the brief for a CLI without `show --brief`. Such a CLI doesn't know a task's place either, so that copy has no such section.

### What the history settled

Slice 7 decided these:

- **`added` counts what an epic gained:** its tasks now that weren't under it on the date, those since closed and those moved in included, and not what left it. The text says it as `+3 since Dec 16`, and the answer has it only with `since`, since it needs a date to count from.
- **Each change is listed once, for the task that was changed.** What only came or went with its epic isn't named, and the epic is. A task that moved twice has its last move, from where it was on the date. One that was added and done since is in both lists.
- **Another place under the same epic isn't a move,** in this list. The siblings that `place` ranks can't be told from the one it moved.
- **The reason** is that of the `placed` event, and for what is dropped or replaced the first 1,000 characters of the report it was closed with. What is done has none: its report is `muster show`'s to give.
- **`--at` and `--since` don't go together,** and a date is midnight UTC, as `--until` is. What happened at that moment counts as done by then.
- **A date that the events don't reach is refused** (exit 1), not answered in part: one more than 365 days ago, one before the project was created or imported, and one still to come.
- **That a task was claimed is known of a date,** since a phase is under way by it. Who held it isn't, so `in_flight` and each epic's `held` are 0. Nor is the step of a run: a task with an open audit waits, and any other open one is judged by its blockers and deferrals. Nothing says where unplaced work might have belonged.
- **A task of another project** that was under this plan and has left it isn't shown there. The server finds what has changed by its project, and a task's events don't name the plan it left. One that came in since is known not to have been there.
- **It is read after the plan, in another quarter of a call's time:** the project's tasks that changed since the date, with a margin of 10 minutes for the two clocks; what each of those is under and has under it; and their events, the epics' first. What an event says a task was under, or which root was there before, is followed the same way, since a root that was closed before the next one was named hasn't changed since. A task whose events there is no time for is left out, and the answer is `truncated`. A count can then be too low, or too high: what was under such a task shows as unplaced. If the answer was asked for one task and that isn't in what was read, it is refused (exit 1) rather than said not to have been in the roadmap.
- **How much history that time is enough for** depends on how many tasks have changed, not on how many there are. In a project of N4's size with every one of its 10,000 tasks changed, three events each, a dated plan took 6.8 to 9.3 s, where the plan as it is took 2.1 to 2.6 s: a debug build on **CI hardware** on 2027-01-02, with no limit on the time (`measure_dates` in `crates/muster-store/tests/roadmap.rs`). An optimised build wasn't measured. It read the plan four times as fast in slice 2, so as an estimate a server has time for 3,000 to 5,000 changed tasks in a project of that size, and an answer about more is cut.

### What the view settled

Slice 8 decided these:

- **The plan is as the server says it.** The tab works nothing out. Its one rule of its own is which status a task has now: the poll's, so that the plan never disagrees with the other screens between two reads.
- **Escape steps back one level at a time,** from the drift or the changes to the plan, from a past day to now, from a plan to the list. The design had it go to the list at once, which `‹ all roadmaps` does.
- **`c` shows the changes alone,** each with its reason, beside `d` for the drift. The design had them only in the left column, where there is room for their ids.
- **The standing phases are open** like the current one, as wireframe 13 draws Upkeep.
- **Closed work is read when it is asked for,** by opening a passed phase or an epic, since a plan has far more of it than of open work.
- **The time steps by day, of midnight UTC,** as `--at` takes a date. The first step back is to the start of today.
- **The changes are since your last look,** the read position of your inbox, and with none since a day ago.
- **A plan is read again when it may have changed:** at the next poll, so within 10 seconds, for a task of it that changes or becomes ready; for any other task (another project's work in a plan, which a summary doesn't name) at the first poll after it is a minute old, so within 70 seconds; and every 10 minutes with no change at all, since work grows stale. `r` reads it at once. One that couldn't be read says from when it is.

### The tab keys move

The Roadmap tab went between the overview and the graph with slice 8, so the five tabs after it moved up by one: `1` Overview, `2` Roadmap, `3` Graph, `4` Agents, `5` Inbox, `6` Health, `7` Debrief. Addresses such as `@graph` and `@roadmap` name a view and not its place, so none of them changed. Slice 8 changed together:

- `TABS` in [`keys.rs`](../crates/muster-ui/src/keys.rs), which the tab row and the keys come from, and its tests;
- the tests of `crates/muster-ui` that press a number or read a tab's name (`src/live/mod.rs`, `src/live/term.rs`, `tests/live.rs`, `tests/overview.rs`, `tests/screens.rs`);
- the golden images and their text twins, in `crates/muster-ui/tests/golden/`: every one that shows the tab row, the numbers in a narrow key row, or a line such as `+1 more → 3 Agents`;
- the key list in [the UI's README](ui/README.md), and each number it and [DESIGN.md](ui/DESIGN.md) give for a built view.

Wireframes 01 to 12 keep the numbers they were drawn with, and DESIGN.md says so.

## Decisions taken

The user took all nine recommendations on 2026-12-30:

| # | Question | Decided | Not taken |
| --- | --- | --- | --- |
| 1 | What is a roadmap made of? | The epic tree, `project.roadmap` and `task.rank` | New roadmap and milestone tables, which would point at tasks and have to be kept in step with them |
| 2 | Which is the source, Muster or the file? | Muster. The file's live part is generated | The file, imported by a tool: what we have |
| 3 | Does a gate stop later work? | No. Work ahead of its phase is shown. `blocks` is there for a hard stop | Yes. `ready` would check every ancestor, and passing a gate would write every task behind it |
| 4 | Do `ready` and `--next` follow the plan by default? | No: `--by roadmap`, which the orchestrator's skill uses | Yes, where a project has a roadmap. Scripts and `fanout` would then change order by themselves |
| 5 | Who changes the plan? | The orchestrator inside a phase. Phases and gates after the user's answer to a decision | The orchestrator alone, with a notice; or every change through the user |
| 6 | Where do ideas go? | A Later phase, deferred to a date | In a document until somebody makes a task |
| 7 | Is upkeep part of the plan? | Yes, as a standing phase | No, left out of the count by a label |
| 8 | When is a node stale? | After 14 days without an event, in a phase under way | Another number, or a setting for each project |
| 9 | When is the generated block committed? | When a phase ends, or when the user asks | Weekly, by a pull request; or never, with the file ending at Phase 3 |

The same day the user asked for [the list of every project's roadmap](#every-projects-roadmap) as the tab's first view, each with the orchestrator that answers for it. They also placed the tab: right after the overview and before the graph ([what moves](#the-tab-keys-move)).
