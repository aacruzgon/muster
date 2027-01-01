# rex-agent

`rex-agent` runs Claude Code, Codex and Antigravity (`agy`) workers in [Rex](https://www.superlogical.com/rex) tabs, collects their reports, passes messages between agents, and starts workers on Muster tasks (`spawn --task`) and moves a living one to its next task (`retask NAME ID`; [rex-agent integration](../../docs/rex-agent-integration.md#moving-a-worker-to-another-task)). It is a thin Python 3 launcher ([`rex-agent`](rex-agent)) and its module ([`rex_agent.py`](rex_agent.py)), with no dependencies beyond the standard library, so Python starts from cached bytecode rather than parsing the script on every call. [`SKILL.md`](SKILL.md) teaches an agent to use it; `rex-agent --help` and `rex-agent models` describe the commands.

| File | What |
| --- | --- |
| [`rex-agent`](rex-agent) | The launcher (`~/.local/bin/rex-agent`); imports `rex_agent.py` so Python loads cached bytecode |
| [`rex_agent.py`](rex_agent.py) | The implementation (`~/.local/lib/rex-agent/rex_agent.py`) |
| [`SKILL.md`](SKILL.md) | The Claude Code skill (`~/.claude/skills/rex-agent/SKILL.md`) |
| [`config.example.toml`](config.example.toml) | Every setting, with its default |
| [`install.sh`](install.sh) | Installs the launcher, the module (with pre-compiled bytecode) and the skill, and optionally the Rex pieces |
| [`rex/agents.lua`](rex/agents.lua) | Optional: agent shortcuts for Rex's palette, and the rule that lets Rex restore workers |
| [`rex/agent-notify.lua`](rex/agent-notify.lua), [`rex/rex-agent-notify.plist.in`](rex/rex-agent-notify.plist.in) | Optional, macOS: a notification when an agent needs you, kept running by a launch agent |

Muster's own palette actions are [`deploy/rex/muster.lua`](../../deploy/rex/README.md).

## Install

It needs Rex, `python3` 3.9 or later, `git`, and the agents you use (`claude`; `codex` and `agy` for those workers). From a checkout of this repository:

```sh
tools/rex-agent/install.sh            # ~/.local/bin/rex-agent, ~/.local/lib/rex-agent/rex_agent.py and ~/.claude/skills/rex-agent/SKILL.md
tools/rex-agent/install.sh --rex      # also agents.lua, agent-notify.lua and muster.lua in ~/.config/rex/
tools/rex-agent/install.sh --notify   # macOS: also the launch agent for agent-notify.lua
tools/rex-agent/install.sh --dry-run  # say what it would do
```

It copies, keeping a file it replaces as `<file>.bak-<date>`, pre-compiles hash-checked bytecode for `rex_agent.py` and removes stale `.pyc` files so `rex-agent` starts from cached bytecode even when its cache folder is read-only (as inside `musterd.service`, `ProtectHome=read-only`), and falls back to source if the cache isn't writable or present; `--link` symlinks to the checkout instead. Run it again after pulling to update. `~/.local/bin` must be on `PATH`. To install on several machines, run it on each from the same commit; each keeps its own settings.

Rex for Mac runs config actions with a bare `PATH`, so `agents.lua` and `muster.lua` name `~/.local/bin/rex-agent` and `~/.local/bin/muster` by absolute path; change `agents.rex_agent`, `agents.rex_agent_home` or `agents.muster` after the `require` if they live elsewhere. With that `PATH`, `python3` may be macOS's own 3.9, which can't read TOML: if you use `agents.lua`, write your settings as `config.json` (below), which every Python reads.

## Settings

`rex-agent` works without any: worktrees go inside the repo (`<repo>/.claude/worktrees/<name>`), share folders under `~/.claude/rex-agent/share`, there are no other machines, the `deep`, `build` and `quick` presets apply, and a worker without `--effort` or a preset runs at Claude Code's default effort.

To change them, write `~/.config/rex-agent/config.toml` from [`config.example.toml`](config.example.toml). TOML needs Python 3.11 or later (`tomllib`). macOS's own `/usr/bin/python3` is 3.9: either put a newer `python3` (Homebrew's) first on `PATH`, or write the same keys as JSON in `~/.config/rex-agent/config.json`:

```json
{"worktree_root": "/Volumes/Work/worktrees", "model_effort": {"haiku": "xhigh", "sonnet": "high"}}
```

`rex-agent config` prints the settings in force, the file they came from, and any key in it that this version doesn't know (`ignored`: a typo there is not an error, so check it after editing). `REX_AGENT_CONFIG=<file>` names another file, for one command or a test; a worker spawned with it set reads the same file. A file that doesn't parse, or a setting of the wrong type, stops every command with what to fix, apart from the worker guard hook, which keeps refusing what it refuses.

| Setting | Default | What |
| --- | --- | --- |
| `worktree_root` | `""`: in the repo | Where `spawn --worktree` puts worktrees, as `<root>/<repo folder>/<name>`. A root under `/Volumes/` is used only while that volume is mounted. `REX_AGENT_WORKTREE_ROOT` overrides it |
| `share_root` | `""` | Share folders' root: else `<worktree_root>/.agent-share` when that is set, else `~/.claude/rex-agent/share`. `REX_AGENT_SHARE` overrides it |
| `seed_builds` | `false` | Copy a sibling worktree's build output into a new one with Worktrunk (`wt step copy-ignored`; `brew install worktrunk`). It copies every ignored file, `.env` files included |
| `model_effort` | `{}` | Effort when `--effort` isn't given and the preset has none, by part of the model's name |
| `roles` | the three presets | `[roles.NAME]` changes a preset's `model`, `effort` or `use`, or adds one |
| `codex_models`, `codex_efforts`, `agy_models` | `[]` (any) | The models and efforts a Codex worker may run, and the models an agy worker may run; the first of each is the default. A spawn outside a list is refused |
| `pools` | `{}` | `[pools.NAME]` (`agent`, `match`, `max`): at most `max` live workers per pool and account, across every host. Pools run side by side |
| `self`, `hosts` | the hostname, none | This machine's name and the others', reached over SSH with key auth, for `HOST:NAME` addresses and `--host`. Without `hosts`, `~/.config/rex-agent/hosts.json` is read if present |
| `agents_session` | `"agents"` | The Rex session a spawn over SSH opens its worker in |
| `max_windows` | `64` | `fanout` claims nothing while its Rex session has this many tabs open: Rex's own `--max-windows` |
| `comments` | unset | `[comments] app`: the folder of the GitHub App that agents post through, which turns on `rex-agent comment` and the guard's rule that goes with it ([setup](../../docs/operations.md#how-agents-post-on-github)). `gh` and `openssl` name those programs if they aren't in a system folder |
| `build_dirs`, `build_dir_roots` | unset | `rex-agent build-dirs`: a Cargo `build-dir` folder and the folders whose projects use it |

Provider accounts stay in `~/.config/rex-agent/accounts.toml` (`rex-agent quota`; Quota in [SKILL.md](SKILL.md)).

### Local notes for agents

The skill is generic. Notes about one deployment (where its drives are, its machines, the user's standing choices) go in `~/.config/rex-agent/SKILL.local.md`: the skill tells an agent to read that file first when it exists, and to follow it where the two differ. `install.sh` never writes it.

## The Rex pieces

After `install.sh --rex`, back up `~/.config/rex/init.lua`. If your `init.lua` already defines `agents_list`, `agents_go`, `agents_next` or `agents_spawn` inline (along with their local helpers and `rex.set("resume.trust.rex-agent", ...)`), remove those inline definitions first—keeping any `require("muster")` and key bindings—and require `agents` instead:

```lua
local muster = require("muster")   -- only if you use Muster: deploy/rex/README.md
local agents = require("agents")
rex.bind("ctrl+cmd+a", "agents_go")     -- Agents: Go to…
rex.bind("ctrl+cmd+j", "agents_next")   -- Agents: Next Needing You
rex.bind("ctrl+cmd+n", "agents_spawn")  -- Agents: Spawn Worker…
```

Check the config before reloading:

```sh
rex config check
```

Confirm that `rex config check` prints `rex-agent (agents.lua:...)` under `resume rules` and **no** `warning ...: action "agents_..." is already defined at ...agents.lua:..., so this definition replaces it` lines (Rex exits 0 on duplicate-action warnings, so a leftover inline definition would silently shadow `agents.lua`). Once the check is clean, reload and verify:

```sh
rex config reload
rex do agents_list                     # every agent pane and its state
```

`agents.lua` also sets `resume.trust.rex-agent`, which lets Rex reopen each worker with `rex-agent resume NAME` after a server restart. Without it, `rex-agent revive` brings workers back by hand. Each worker spawned with `rex-agent spawn --task` shows its Muster task id and title in **Agents: Go to…** (`subtitle` and `detail`) and in `rex do agents_list`, read from its run folder under `~/.claude/rex-agent/runs/` without calling `muster`, falling back to one batched `muster --json list` call only when the run folder lacks a local title, and failing soft if Muster is absent or unreachable.

**Debian's agents.** **Agents: Go to…** and `agents_list` also show the agents on Debian's Rex server, after the Mac's and in the same order, as `Debian › <session> › <tab>` (type `debian` to filter to them; rows and the note use the name in `agents.debian` when you change it). Picking one focuses its pane on Debian and switches the app there. It takes one `rex -S debian do` for the panes (at most 5 s), one `rex-agent --host debian status --json --no-check` for each worker's task id (at most 4 s; Debian's run folders are on Debian) and the same `muster list` call for the titles, so a title shows only while its task is in progress or blocked. `--no-check` makes that call only read the run folders: it waits on no pane and does none of `status`'s housekeeping (a dead worker's task is still given back by its lease keeper), so Debian needs a `rex-agent` from the same commit, or the rows show no task ids (the Rex server's log says why). A Debian that is off or slow leaves the Mac's agents and one row saying why. It needs a host labelled `debian` in Rex's saved hosts and in `rex-agent`'s settings; name another with `agents.debian` after the `require`, or set it to `nil` to leave the other machine out. It runs the `rex` CLI of Rex for Mac's bundled server (`agents.rex`). `agents_next` and `agents_spawn` are unchanged.

For notifications, `install.sh --notify` writes `~/Library/LaunchAgents/local.rex-agent-notify.plist` and prints the `launchctl bootstrap` command that starts it; the log is `~/Library/Logs/rex-agent-notify.log`. It notifies only while Rex is in front by default, since Rex's own Program Activity notifications cover the rest.

## Tests

[`../test_rex_agent_config.py`](../test_rex_agent_config.py) covers the settings, [`../test_rex_agent_bytecode.py`](../test_rex_agent_bytecode.py) the launcher, pre-compiled bytecode, stale-cache replacement and read-only cache folders, [`../test_rex_agent_trust.py`](../test_rex_agent_trust.py) Claude Code's folder trust prompt (`trust-watch`; messages held while a worker sits at a prompt or comes back from `resume`, and the senders told of those it never took; an `agy` worker's git read rules) against the screens in [`tests/trust-screens`](tests/trust-screens/README.md), [`../test_rex_agent_worktree_prompt.py`](../test_rex_agent_worktree_prompt.py) what a worker's first prompt says about pushing, [`../test_rex_agent_procedures.py`](../test_rex_agent_procedures.py) the audits of a procedure's run (where they start, their push grant, the report of a push, and the refused answers), [`../test_rex_agent_orchestrator.py`](../test_rex_agent_orchestrator.py) how a worker says which agent orchestrates it, [`../test_rex_agent_retask.py`](../test_rex_agent_retask.py) `retask` and when a worker hears that it no longer holds a task, [`../test_rex_agent_fanout.py`](../test_rex_agent_fanout.py) `fanout` with a fake `spawn` (which task it hands out, when a slot is free, what pauses it, stopping and running it again; [`tests/live-fanout.sh`](tests/live-fanout.sh) runs it for real on a scratch server), [`../test_rex_agent_comment.py`](../test_rex_agent_comment.py) `rex-agent comment` with a local stand-in for GitHub, a stand-in `gh` and a key made for the test (what it posts, the tokens it asks for and revokes, which files and texts it refuses) and the guard's rule for comments, and [`../test_rex_agent_picker.py`](../test_rex_agent_picker.py) `rex/agents.lua`'s Muster task titles against fixture run folders, and Debian's agents (reachable, unreachable and slow) against fixture `rex` and `rex-agent` calls (under Lua 5.1, or Rex's own embedded Lua 5.1 via `rex config check` in CI). A test must sit in `tools/` itself: discovery doesn't go into `rex-agent/`, which isn't a package. They run in CI's `check` job with the other tools' tests:

```sh
python3 -I -B -m unittest discover -s tools -p 'test_rex_agent*.py' -v
```

The rest of the script is tested against a scratch Muster server by the suites the R1 to R5 and K53 work left; they need Rex and a scratch `musterd`, so they don't run in CI.
