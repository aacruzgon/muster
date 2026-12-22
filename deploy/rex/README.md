# Muster in Rex's command palette

[`muster.lua`](muster.lua) adds Muster's actions to Rex's command palette (the UI item of the [roadmap's Phase 4](../../docs/roadmap.md#phase-4-scale-and-convenience)). It needs `muster` and `rex-agent` in `~/.local/bin`, and a `muster` set up on the machine ([CLI and API](../../docs/cli-and-api.md)).

| Palette action | Name | What it does |
| --- | --- | --- |
| Muster: Ready tasks… | `muster_ready` | Lists the ready tasks of the focused pane's project, with **All projects…** at the end; outside a mapped repository it lists every project's. Choosing a task asks for a preset (build, deep or quick) and for a new git worktree or the checkout itself, then runs `rex-agent spawn --task` in the current session |
| Muster: Health | `muster_health` | Shows the `muster doctor` checks that aren't ok, failures first |
| Muster: Inbox | `muster_inbox` | Says that it needs the notifier (roadmap R4). `muster inbox` isn't built yet |

The module also gives `add_task_titles`, which puts each worker's Muster task on its row of an agent picker.

## Load it

Rex reads `~/.config/rex/init.lua`, and `require` finds files beside it. From a checkout of this repository:

```sh
cp -p ~/.config/rex/init.lua ~/.config/rex/init.lua.bak-"$(date +%Y%m%d-%H%M)"
cp deploy/rex/muster.lua ~/.config/rex/muster.lua
```

Add this line to `init.lua`, above any action that uses it:

```lua
local muster = require("muster")
```

[`tools/rex-agent/rex/agents.lua`](../../tools/rex-agent/README.md#the-rex-pieces) now reads each worker's run folder directly (with no dependency on `muster.lua`). For task titles in your own agent picker, call `add_task_titles` once the picker's items are built, where `items[i]` is the row for the pane `panes[i]`, a table with `block_id`:

```lua
    muster.add_task_titles(items, panes)
    local pick = rex.ui.pick{ title = "Go to agent", items = items }
```

Check the file before loading it, and put the backup back if the check fails:

```sh
rex config check && rex config reload
```

To update it later, copy `muster.lua` again and reload. A symlink to a checkout works too, but then `init.lua` fails to load whenever that checkout is on a commit without the file.

The paths it uses are fields of the module, so `init.lua` can change them after the `require`:

| Field | Default |
| --- | --- |
| `muster.muster` | `~/.local/bin/muster` |
| `muster.rex_agent` | `~/.local/bin/rex-agent` |
| `muster.rex_agent_home` | `~/.claude/rex-agent` |
| `muster.repo_dirs` | `{ "~/Github" }`: where a project's checkout is looked for, as `<dir>/<project key>`, when the focused pane isn't in it. If none matches, the action asks for the folder |

## Try it without starting a worker

`rex do` can run each action from a terminal. `text=true` returns the list instead of opening a picker, and `dry_run=true` returns the command that would start the worker, without running it or claiming the task:

```sh
rex do muster_ready text=true project=all
rex do muster_ready dry_run=true id=muster-3 preset=build worktree=true
rex do muster_health text=true
```

To try a changed file before installing it, pass its path: `rex do deploy/rex/muster.lua --action muster_health text=true`.

Without `dry_run=true`, `muster_ready` claims the task and starts a real worker.

## What Rex allows

- Rex for Mac runs every action on the Mac, from its bundled server's `init.lua`, even for a session on another host ([Lua API](https://www.superlogical.com/rex/docs/reference/lua)). So the commands are named by absolute path, and **Muster: Ready tasks…** refuses to start a worker from a session on another host: use `rex-agent --host HOST spawn --task ID` there.
- An action has 30 seconds, not counting the time you take at a prompt. The spawn runs detached; the action waits 12 seconds for it and then leaves it running. Its output is in `~/.claude/rex-agent/palette-<worker>.log`.
- A picker holds at most 2,000 items. The list asks for 500 ready tasks.

The worker is named after its task (`muster-3`, then `muster-3-2` for a second one), so its worktree's branch is `agent/muster-3`.
