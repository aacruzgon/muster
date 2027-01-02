# 0013. The roadmap is the project's epic tree, in an order Muster keeps

- **Status:** accepted on 2026-12-30. Its contract is built, and the store and the server read and change a roadmap, and `muster roadmap` shows and changes one, and shows it as it was on a date, and the UI's Roadmap tab draws it; picking work by it and its notices aren't built yet ([Building it](../living-roadmap.md#building-it)). The user took all nine of the design's recommendations that day ([Decisions taken](../living-roadmap.md#decisions-taken)), and this record follows them
- **Date:** 2026-12-30

## Context

Muster orders work between tasks (`blocks`) and inside a task ([procedures](0010-procedures.md)), but it has no plan: nothing says where the project is, what comes next or where a task fits. For this project that is written in [a document](../roadmap.md), and part of it was copied into Muster as two epics. The copy went stale. Of the 182 tasks created since 2026-12-15, audits aside, none is under an epic, and of the 36 still open, 5 are ([the figures](../living-roadmap.md#why-the-plan-went-stale)).

The user asked on 2026-12-30 for a roadmap that is a first-class part of Muster, that people and agents can read, and that follows by itself when nodes are added, split, merged, reordered, dropped or moved.

## Decision

[The living roadmap](../living-roadmap.md) is the full design. In short, the roadmap is data, the epics and tasks a project already has, and the UI's Roadmap tab and `muster roadmap` are views that draw it:

1. **A project names one epic as its roadmap's root** (`project.roadmap`). The epics under it are its phases, and everything below is the plan. There are no roadmap, phase or milestone records.
2. **Order is a rank on the task** (`task.rank`), among its siblings. A plan nobody has ordered reads as `ready` does.
3. **A phase's gate is its acceptance criteria,** and closing the phase as `done` passes it. Starting a roadmap gives each open phase without criteria one, that every task under it is closed. An open phase with none is a standing one, such as Upkeep. A gate is advisory: work ahead of it is shown, not refused.
4. **One operation is made for changing the plan,** with a reason, all or nothing, with a dry run: `place` moves a task, and `replace` splits or merges tasks and carries their `blocks` links over. Each change is an event (`placed`) and one opt-in notice (`plan`). `create --parent`, `link` and `unlink` move a task as they do today, and write the same event.
5. **Phases, progress, what is next and drift are computed at each read,** never stored. Drift names work outside the plan, epics that are done but open, and nodes that don't move.
6. **Agents read the same plan:** `muster roadmap`, a task's place in `muster show` and in the worker's brief, and `--by roadmap` for `ready`, `claim` and `spawn --next`. The default order doesn't change.
7. **The orchestrator changes the plan inside a phase.** It moves work between phases only when no gate's promise changes. A change to a phase or a gate is first a [decision](../procedures.md#decisions) for the user.
8. **Muster is the source,** and the live part of `docs/roadmap.md` is generated from it.
9. **The plan as it was on a date** is rebuilt from each task's own events. It doesn't need `GET /v1/events`, which isn't built and becomes a slice of its own.
10. **Each project has its own roadmap,** or none. With several projects, the views start with a line for each, which names the orchestrator that answers for it ([Every project's roadmap](../living-roadmap.md#every-projects-roadmap)).

## Consequences

- The work and the plan are the same records, so finishing a task moves the plan. Only placing new work is left to do, and work nobody placed is counted in every view.
- The contract grows by two operations and a few optional fields, and there is one migration that rewrites no row ([Contract and schema](../living-roadmap.md#contract-and-schema)).
- This project's phase epics, `muster-10` and `muster-11`, become phases under a new root, with the tasks they have.
- An epic gains a second use. An epic under the root is a phase; one elsewhere is what it was. Epics are still never ready and are still closed by hand.
- `blocks` can't be used for a preference any more than today: it holds work. Order now has its own place.
- The orchestrator has one more duty, to place each task when it creates it. The skills say so.
- The labels `epic`, `phase:N`, `roadmap:<row>` and `source:roadmap` become history, and the two tools that loaded the document into Muster go.
- `docs/roadmap.md` keeps Phases 0 to 3 as the record, and its links. Its Phase 4 becomes a generated block, which is as old as the date it gives.
- The dated view goes back 365 days, as far as events do, and an imported project has no history from before its import.
- Placing this project's open tasks changes the live server, so it waits for slices 1 to 5 and for the user's approval of the dry run.
- The Roadmap tab is the UI's second, after the overview, by the user's decision of the same day. Graph, Agents, Inbox, Health and Debrief move up one key each, and no address changes ([The tab keys move](../living-roadmap.md#the-tab-keys-move)).

## Alternatives considered

- **New tables: roadmap, milestone and node, with links to tasks.** A node could then exist before any task does, and one task could be in two plans. But each node would repeat a title, a state and a parent that the task has, and every close, split and move would have to change both. That is the copy that failed, moved into the database. It would also need its own events, notices, export lines, guards and permissions.
- **The document as the source, imported by a tool.** People edit a file easily, and git keeps its history. But agents change tasks all day and a file changes by an audited pull request, so the import has to guess which side is right. This project had such a tool, and it could only ever add.
- **No change to the schema: epics, labels and a convention.** `phase:4` and `order:3` labels need nothing built. But nothing checks a label, a reorder rewrites many tasks, and a move is an unlink and a link, between which the task is nowhere.
- **Order from `blocks` links alone.** Muster has them, and the graph draws them. But `blocks` stops work, so a preference would hold up what could run beside it, and most siblings have no link at all.
- **The order as a list on the parent.** One record says it all. But every reorder writes the whole list into an event, and the list can disagree with the children.
- **A plan with dates, or a timeline.** GitHub's, GitLab's and Jira's roadmaps are placed by date. Muster records no estimates, and agents' work is measured in hours, so the dates would be made up and would go stale first.
- **A plan in a sandbox, saved when ready,** as Jira's plans are. It is a second version of the truth until somebody saves it. A dry run shows the same thing and leaves nothing behind.
- **Gates that `musterd` enforces across a phase.** Readiness would depend on every ancestor, and passing a gate would write every task behind it to keep claims safe. The project's own Phase 4 began before Gate 3 passed, on the user's decision. A `blocks` link from an epic holds the few tasks that must wait.
- **The roadmap as a procedure.** A procedure is a fixed graph that a run can't change while it is under way. A plan is what changes.
- **A stored focus, set by the orchestrator.** It would be one more thing to keep up to date. Where the workers' claims are shows the focus, and the order declares it.
