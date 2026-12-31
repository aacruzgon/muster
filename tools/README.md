# Tools

Scripts for the repository's own use. Python 3, standard library only, run as `python3 -I`; their tests run in CI's `scripts` job on Linux and its `tools` job on macOS ([CI](../docs/development/pull-requests.md#ci)).

## `backlog-to-muster`

Writes Muster's own backlog as one JSONL file for `muster import`: the open GitHub issues and the roadmap's rows from Phase 3 on that aren't done, as tasks in the project `muster`. It started Muster's use on itself, while GitHub issues were still the source of truth ([roadmap](../docs/roadmap.md#phase-3-rex-agent-integration), R1), so a file is a snapshot, not a sync. Muster's tasks now live in Muster only, with no issue ([AGENTS.md](../AGENTS.md#always)). [`load-backlog`](#load-backlog) puts the file on a server.

```sh
python3 -I tools/backlog-to-muster -o backlog.jsonl            # asks `gh` for the open issues
python3 -I tools/backlog-to-muster --issues issues.json ...    # or reads `gh issue list --json number,title,body,labels,createdAt`
```

### What it writes

The file is Muster's export format, one `ExportLine` per line ([CLI and API](../docs/cli-and-api.md#the-http-api)), which `muster import` reads: a `project` line, then `task` lines, then `link` lines, sorted, with sorted keys and no spaces.

| Source | Becomes |
| --- | --- |
| An open issue | `muster-<N>` for issue N, so `muster-134` is `gh#134`. The body starts with `gh#N <url>` and a line saying GitHub is the source of truth, then the issue's body. Labels come across with the space after the colon dropped (`phase: 3` is `phase:3`), plus `source:github` and `gh:N` |
| A roadmap row of Phase 3 or later, not done | `muster-<number from the registry>`, titled `R1: ...`. The body is the row's text, with its lane, role, depends-on and owns, and a link to the row; `files` are the paths its Owns cell names; labels `source:roadmap`, `phase:N`, `roadmap:R1`, `lane:L` (`contract` for a K row) and `role:R` |
| Phase 4 | Its roadmap has no table, only a sentence that names five tasks (`import`, `graph`, `rex-agent fanout`, the picker's task title, the full-scale load test). Each is a row `P4-import`, `P4-graph`, `P4-fanout`, `P4-picker` and `P4-load`, whose body is that paragraph. The tool fails if the sentence stops naming one. Phase 4's open items (the Jira and Linear ideas, the UI) aren't tasks yet and aren't written |
| Phase 3 and Phase 4 | An epic each, `muster-1000` and `muster-1001`, labelled `roadmap:phase-N`, the `parent_of` parent of that phase's rows and of its issues (issues labelled `phase: 3` or `phase: 4`). Epics are never ready; close them by hand |

Priorities run from 0 (urgent) to 4:

- An issue is 2, or its finding's: `finding: must-fix` 0, `should-fix` 1, `note` 3. A title saying "not scheduled" is 4.
- A contract row (K) is 1, since contracts merge first; other Phase 3 rows 2; Phase 4's 3.
- `decision` stays a label, and an issue with a `decision` label and no `type:` label is a `question`. The kind of the others comes from `type:`: `fix` is `bug`, `refactor`, `ci` and `chore` are `chore`, the rest `task`.

Edges:

- `blocks` from the depends-on column: `K11` in R4's cell is `K11 blocks R4`. A `Gate N` is never an edge: one that has passed (the roadmap says so under "Gate N's status") is satisfied, one that hasn't stays in the body. A row of an earlier phase, or one named by `--done`, is satisfied too. Anything else the column names is an error, so nothing is dropped unseen.
- Issues the rows name: a `decision` issue `blocks` the row that names it (the row waits for the user's answer); any other issue is `relates_to`, as is an issue whose title starts with a row's id (`R2: ...`, #8).
- `blocks` and `parent_of` are checked for cycles, and for one parent per task, before anything is written.

### Numbers, and running it twice

Each task has a stable external id, the label that says where it came from: `gh:N` for issue N, `roadmap:R4` for a row, `roadmap:phase-3` for an epic. Its id in the file is stable too:

- Issues keep their GitHub number. An issue numbered 1000 or more is refused.
- Epics and rows, which GitHub has no number for, take numbers from 1000 up from the registry, [`backlog-to-muster.ids.json`](backlog-to-muster.ids.json), which maps `row:R4` or `epic:phase-3` to its number. A key it doesn't know gets the next free number, and the tool writes it to the registry; a number is never reused, so commit the registry when it changes. `--check` fails instead of writing (to be sure of what you commit).
- The project's `next_number` is one past the highest, so a task made later with `muster create` won't collide once `import` keeps the file's ids.

The output has no clock in it: a row's `created_at` is `--stamp` (default `2026-12-10T00:00:00Z`) and an issue's is GitHub's `createdAt`. Two runs on one backlog write the same bytes, and `diff old.jsonl new.jsonl` shows what moved.

`--since OLD.jsonl` writes only the lines `OLD.jsonl` doesn't have, to read what a new run adds. On stderr it names the tasks whose title, body, kind, priority, labels or files changed (change them on the server with `muster edit`) and the tasks no longer in the backlog, such as an issue closed since (close them with `muster close`). `load-backlog` wants the whole file, not this output: its links name tasks that are only there.

### Options

| Option | Does |
| --- | --- |
| `--issues FILE` | Read the issues from `gh issue list --json number,title,body,labels,createdAt` output (`-` is stdin) instead of calling `gh` |
| `--roadmap FILE` | The roadmap to read; `docs/roadmap.md` of this repository by default |
| `--ids FILE`, `--check` | The registry, and refusing to add to it |
| `--done R1,K11` | Rows already done, left out (the roadmap's tables carry no status), and satisfied for their dependants |
| `--stamp T` | `created_at` of the rows, epics and project |
| `--no-project` | Leave out the `project` line |
| `--since OLD.jsonl` | Write only what `OLD.jsonl` lacks |
| `-o FILE` | The output; standard output by default |

## `load-backlog`

`muster import` only creates new projects. `load-backlog` adds this one file to a project that may already be there, with `muster project add`, `muster create` and `muster link`, against the server the CLI's `config.toml` names ([Configuration](../docs/operations.md#configuration)). From the repository's checkout:

```sh
python3 -I tools/backlog-to-muster -o backlog.jsonl
python3 -I tools/load-backlog backlog.jsonl --dry-run   # reads the server, writes nothing
python3 -I tools/load-backlog backlog.jsonl
muster project map muster                               # once: this repository is the project `muster`
muster ready
```

- **The server numbers the tasks,** so its ids aren't the file's: GitHub issue 8 may become `muster-1`. Find a task by its label, `muster list --label gh:8`.
- **Running it again creates nothing twice.** A task whose `gh:` or `roadmap:` label is already in the project is skipped, closed ones included, and so is an edge its task already has. A run that stopped part way is finished by running it again. Don't run two at once.
- **It never updates or removes.** A task that is there keeps its text, labels and priority, even if the issue or the row has changed, and stays open when its issue has been closed. An edge the roadmap dropped stays, and a task whose issue moved to another phase stays under the epic it has; the loader says so and loads the rest.
- `created_at` is the time of the load; the format's own times are kept only by `import`.
- `--muster PATH` (or `MUSTER_BIN`) names the CLI.

## `merge-pr`

The orchestrator's merge of a task that follows [the `pr` procedure](../docs/procedures.md#the-pr-lifecycle), once [the merge rule](../docs/development/pull-requests.md#the-merge-rule) holds. From the repository's checkout:

```sh
tools/merge-pr muster-9 --dry-run      # asks the gate and GitHub, merges nothing
tools/merge-pr muster-9                # --agent NAME where MUSTER_AGENT isn't set
tools/merge-pr muster-9 --also-closes muster-12,muster-15 --dry-run
```

It asks `muster procedure gate muster-9 merge` and stops if the answer is no. Then it merges the pull request the run records with `gh pr merge N --merge --match-head-commit HEAD`, so GitHub refuses a head other than the audited one, and records the merge with `muster step pass`. Recording the merge ends the run and closes the task. A run started under an earlier version of `pr` has one more step, `issue`: once GitHub says that its issue is closed, the script records that too. It closes no issue: if the merge left the issue open, close it and run the script again. Run it again too if it stopped anywhere after the merge: it only does what is left, and says so when nothing is. A task with no run is refused, and is merged with `gh pr merge` as before. It refuses a worker (`MUSTER_LAUNCHER`, `REX_AGENT_RUN` or `MUSTER_TASK` is set) before it merges, whatever kind of agent it is; `musterd`'s gate refuses an author of the change, by its machine and name; and `rex-agent`'s guard hook refuses the command, as it does `gh pr merge`.

**`--also-closes ID`** (repeated, or a comma list) names other tasks whose work the same pull request finished ([Duplicate tasks](../docs/duplicate-tasks.md#closing-other-tasks-at-the-merge)). A task that is a duplicate of another isn't one: close it as `duplicate`. Before anything is merged, the script reads each named task, and a missing task, `TASK` itself, an epic or an empty item in the list (an unset shell variable, say) stops it (an epic is closed by hand, since that passes a phase's gate). `--dry-run` prints what would happen to each. Once `TASK`'s run is done, and not before, each named task is linked `ID relates_to TASK` unless the two are linked already, and closed with `muster close ID --force --outcome done`, the report "Finished by PR #N, merged as SHA, for TASK":

| The named task | What happens |
| --- | --- |
| Open or blocked, held by nobody | Closed |
| Held by a worker | Closed: the worker gets `taken_back`, and the script prints who held it |
| Has a live run | The run is detached first, with the report as its reason, and its audit task is voided as in any detach. The script prints the run's pull request, which stays open on GitHub |
| Serves a live run, such as another task's audit | Closed. The run still waits at its step, so the script prints it with `muster step retry`, also on a later run that finds the task closed. If that run's task is named too, this one is closed first, and needs no retry unless the other's run can't be detached |
| In another project | Closed the same way |
| Already closed | Left as it is, and the script says so |

Naming a task is the decision to close it, so the script doesn't ask again; the task's events record the forced close. A link, a detach or a close that fails doesn't stop the other tasks: the script names what is left and exits 1, and the same command run again does only that, also once `TASK`'s run is done.

## `rex-agent`

Runs Claude Code, Codex and agy workers in Rex tabs and starts them on Muster tasks (`spawn --task`). Unlike the scripts above, it is for every user of Muster with Rex, not only this repository: [`rex-agent/`](rex-agent/README.md) holds the launcher, its module, its skill, its settings and an installer. [`rex-agent/compat/`](rex-agent/compat/README.md) checks a Rex build against what it relies on, before Rex is upgraded; [`test_rex_compat.py`](test_rex_compat.py) covers what of that needs no Rex.

## Tests

`python3 -I -B -m unittest discover -s tools -p 'test_*.py' -v`.
