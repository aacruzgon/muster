---
name: rex-agent
description: Orchestrate Claude Code and Codex CLI worker agents in Rex tabs/panes with the `rex-agent` command — spawn a worker with a brief (optionally in its own git worktree), get its reports pushed to your inbox (or wait for them in the background) without reading its screen, message workers, Claude sessions and Codex sessions mid-task (`rex-agent tell`), and close it. Use when the user wants agents working in parallel in Rex, herdr-style agent orchestration, long-running or watchable workers, workers in worktrees, a Codex worker or Claude–Codex collaboration, agent-to-agent messages, workers or agents on another machine (HOST:NAME), or when deciding between a Rex worker and an in-conversation subagent. - Trigger for: spawn a worker, open an agent in a new pane, run agents in parallel, fan out to worktrees, have another Claude session do X, have Codex do X, message my Codex session, agents talk to each other, rex-agent, herdr, agent in Rex, orchestrate agents, check on the worker, send the worker a message.
---

# rex-agent: Claude Code workers in Rex

`rex-agent` (`~/.local/bin/rex-agent`) starts **full, interactive Claude Code sessions** as
workers in their own Rex tab (or pane), optionally in their own git worktree, and brings their
reports back as files. You wait on those files in the background, so you never poll or read a
worker's screen, and the user can watch or take over any worker at any time.

Use the `rex` skill for general Rex commands (tabs, splits, capture, send). This skill covers
running workers.

**This machine's own notes come first.** If `~/.config/rex-agent/SKILL.local.md` exists, read it
before acting on this skill: it describes this deployment (where worktrees and share folders
go, the other machines, the user's standing choices) and wins where it differs from what
follows. `rex-agent config` prints the settings in force and the file they come from
(`~/.config/rex-agent/config.toml`, or `config.json`; [Settings](#settings)).

## Worker or subagent?

| Use a Rex worker (`rex-agent`) when… | Use an in-conversation subagent (Agent tool) when… |
|---|---|
| The work is long-running, or should outlive this conversation | The task is short and self-contained (search, review, research) |
| The user wants to watch, steer, or take over the work | Only the answer matters |
| Each worker needs its own context window, worktree, or permissions | A full session's startup cost (~43k tokens) would dominate the task |
| You want a different model or agent, or another machine | |

Rex workers are main sessions, so they get the 1-hour prompt cache and the user's
auto-compact. Subagents get the 5-minute cache, which expires while they wait on long commands
and re-writes their whole context. **Brief workers fresh; don't paste the conversation.** A
short, complete brief is far cheaper than a fork of a long conversation.

## Commands

```sh
rex-agent spawn [--name N] [-w [--in-repo]] [--split] [--cwd DIR] [--role deep|build|quick] \
                [--model M] [--effort E] [--permission-mode MODE] \
                [--autocompact 200k] [--lean] [--no-push] "<brief>"   # '-' reads the brief from stdin
rex-agent spawn --task ID | --next [--project P] [--lease 15m] [opts] ["<extra>"]  # from a Muster task (see Muster)
rex-agent fanout --project P [--max 2] [spawn's opts] ["<extra>"]   # keep N workers busy (see Fan-out)
rex-agent fanout --status | --stop [--name N]
rex-agent models                                              # which model + effort for which work
rex-agent spawn --agent codex [--codex-arg=ARG ...] [--model M] ... "<brief>"   # auto mode by default
rex-agent spawn --agent agy [--agy-arg=ARG ...] [--model M] [--effort E] ... "<brief>"
rex-agent wait [NAME...] [--any] [--timeout SECONDS] [--json] # default: every active worker
rex-agent send NAME "<follow-up>" [--paste]
rex-agent retask NAME ID [--release] [--lease 15m] ["<extra>"]  # a living worker's next Muster task (see Muster)
rex-agent muster ...                          # in a worker: `muster` with the claim it holds now (after a retask)
rex-agent tell TARGET "<message>" [--from NAME] [--no-paste]  # worker, Claude/Agy session or Codex thread id
rex-agent peers [--json] [--local]                            # who `tell` can reach (both machines)
rex-agent status [--all] [--json]                             # alias: ls; with each worker's task
rex-agent result NAME
rex-agent close NAME [--remove-worktree] [--done | --blocked REASON] [--force]  # releases its Muster task (see Muster)
rex-agent quota [--json] [--provider P] [--account A] [--refresh]   # capacity per account (see Quota)
rex-agent comment N --body-file FILE [--reply-to ID] | N --review FILE | --issue N --body-file FILE | --check  # on GitHub, as the App (see Rules)
rex-agent --host HOST COMMAND ...                             # run on another machine (see Across machines)
rex-agent config                                              # the settings in force, as JSON
```

- **spawn** opens a new Rex tab named after the worker in `$REX_SESSION` (`--split` puts it in
  a pane beside `$REX_BLOCK` instead) and starts `claude` with the brief as its first prompt.
  Focus stays where it is. It prints the worker's block ID and result-file path.
- **Every worker starts in auto mode** (as few permission prompts as it can): a Claude worker
  in Claude Code's own default mode, which is auto (rex-agent passes no flag), an `agy` worker in
  `--mode auto`, a Codex worker with approval policy never and the workspace-write sandbox with
  network on (see the agent's options below). `--permission-mode MODE` overrides it for Claude
  (`--permission-mode`) and `agy` (`--mode`); for Codex, `--codex-arg` does.
- **`-w` / `--worktree`** creates a worktree on a new branch `agent/<name>` (from `HEAD`, or
  `--base`) and tells the worker to stay there and commit its work on that branch. Where it goes:
  - **Under the worktree root when one is set:** `<worktree_root>/<repo-folder>/<name>`
    (`worktree_root` in the config, or `REX_AGENT_WORKTREE_ROOT=<dir>`; `""` turns it off). Use it
    to keep parallel workers' checkouts and build output (`target/`, `node_modules/`) off the
    internal disk. A root under `/Volumes/` is used only while that volume is mounted. Trust the
    root once in Claude Code, and workers below it start without a trust prompt.
  - **Inside the repo otherwise** (the default, or `--in-repo`): `<repo>/.claude/worktrees/<name>`,
    added to `.git/info/exclude`. It inherits the repo's folder trust.
  - **Warm build (optional, `seed_builds = true`):** right after creating the worktree, spawn
    copies the gitignored build output (`target/`, `node_modules/`, …) of a sibling worktree on
    the same volume into it with Worktrunk (`wt step copy-ignored`, `brew install worktrunk`). On
    APFS that is a clone: tens of GB in seconds and almost no extra disk, and the first
    `cargo build` recompiles only the workspace's own crates. The source is the sibling built most
    recently that no cargo build is running in (it probes `target/*/.cargo-lock`), and never a
    Codex or `agy` worker's worktree (#315): its build output was made in a sandbox and would run
    outside one, and Worktrunk runs git there. `--seed-from BRANCH` picks one (also with `seed_builds` off), `--no-seed` starts cold. Clones
    only work within one volume. Spawn prints which worktree it copied from (or why it didn't) on
    stderr and records it as `seeded_from`. It copies every ignored file, `.env` files included.
  - **Claude Code's own worktrees can go there too (optional).** With `WorktreeCreate` /
    `WorktreeRemove` hooks in `~/.claude/settings.json` running `rex-agent wt-create` /
    `rex-agent wt-remove`, `claude --worktree <name>`, subagents with `isolation: "worktree"`,
    `EnterWorktree` and background sessions get `<worktree_root>/<repo>/<name>` on branch
    `worktree-<name>` (base per `worktree.baseRef`), with the same warm build; without a worktree
    root they get `<repo>/.claude/worktrees/<name>`. Exiting with "Remove worktree" removes it and
    drops its branch if it holds nothing unmerged. Claude never calls the remove hook for
    subagents, so `wt-create` also prunes finished subagent worktrees (`worktree-agent-*`: clean,
    merged into HEAD or origin's default branch, idle 24 h, not building); `rex-agent wt-prune
    [-n]` runs it by hand.
  - **Cargo build folders (optional):** with `build_dirs` and `build_dir_roots` in the config
    (for a `build-dir` set in a `.cargo/config.toml` above your projects), `rex-agent build-dirs`
    asks Cargo which folder each project uses and lists the rest as orphans (project moved or
    deleted) with their crate names; `--prune [--idle-days 7]` removes idle orphans. Ask the
    user before pruning.
  An uncommitted `CLAUDE.local.md` or `.claude/settings.local.json` in the repo is not in any
  worktree, so a worker doesn't see it.
- **Pick the model for the job with `--role`** (added 2026-11-23; `rex-agent models` prints
  the guide with prices and launch benchmarks). Each preset is a model alias plus an effort;
  `--model` (opus, sonnet, haiku, fable, or a full id) and `--effort` (low…max) override either
  part. With neither, the worker gets the user's own Claude Code defaults. **A default effort
  per model** (`model_effort` in the config, for example Haiku at `xhigh` and Sonnet and Opus at
  `high`) applies whenever `--effort` isn't given and the preset sets none, also for a bare
  `--model`; pass `--effort` only when the user asks for another level. The config's
  `[roles.NAME]` tables change a preset or add one.

  | `--role` | Model, effort (defaults) | Give it |
  |---|---|---|
  | `deep` | Opus 5.5, high | Open-ended or long work needing judgment: migrations, audits, perf, hard debugging, design, code review, long unattended runs that use their own subagents |
  | `build` | Sonnet 5.5, high | Well-scoped coding: a feature with a clear spec, bug fixes, tests, refactors, terminal/build work, docs. Within a few points of Opus on most benchmarks (ahead on Terminal-Bench 4.0), faster, half the price |
  | `quick` | Haiku 5.5, xhigh | Narrow, checkable jobs: lookups, summarising logs or test output, classifying, pattern sweeps, mechanical edits, run-a-suite-and-report. Not complex coding (39% on Terminal-Bench 4.0 vs Sonnet's 71%), and not security work (stricter cyber safeguards refuse it) |

  How to choose: default to `build` for a well-specified coding task; go `deep` when the brief
  can't say exactly what done looks like, the work spans many files or hours, or a mistake is
  expensive; use `quick` for many small parallel jobs whose results you can check cheaply.
  When a Sonnet worker comes back shallow, move it to `deep` (Opus). Avoid `max`
  effort on Sonnet workers (in Anthropic's tests it spawned many subagents, timed out, and made
  out-of-scope edits). `--model fable` (Fable 5.2, $8/$40) is for the hardest problems only.
  Haiku workers follow stray instructions more readily: one renamed the Rex session from Rex's
  SessionStart note (now blocked by the guard hook), so give them tight, explicit briefs. For
  a Codex worker, `--model` and `--effort` map to `-m` and `model_reasoning_effort` (up to
  `xhigh`); the presets are Claude models, so another kind ignores `--role` and says so.
- **`--lean`** skips the user's MCP servers; **`--autocompact 200k`** keeps a worker's context small.
- **wait** returns when each named worker has finished a turn (`done`) or needs a person
  (`blocked`), or when its pane is gone (`exited`). It prints each worker's state and its
  latest report. `--any` returns at the first one. Exit status 2 on timeout.
- **send** marks the worker `working` and delivers the message to its inbox (Claude) or its
  Codex thread, so it arrives even mid-turn; it pastes into the pane only if that fails
  (`--paste` forces the paste). Then `wait` again, or let the report be pushed.
- **close** closes the worker's tab or pane (and a Codex worker's watcher, by its recorded pid).
  A Codex worker's turn runs on the Codex daemon, not in the pane, so `close` first stops the
  watcher, interrupts the turn in progress on the worker's thread (`turn/interrupt`) and
  checks that it is no longer `inProgress`; its output says so (`interrupted its Codex turn ...;
  confirmed`). If the turn can't be confirmed stopped, `close` refuses and leaves the worker
  as it was (also when the daemon accepts the connection and doesn't answer; a daemon that isn't
  running means no turn); `close --force` closes the pane anyway. While it stops the turn, a
  `tell` to the worker is refused (the marker names the closing process, so one left by an
  interrupted or killed close is ignored, by pid and start time: `/proc` ticks on Linux, `ps` in
  the C locale and UTC elsewhere; a live pid whose start time can't be read, as in a macOS
  sandbox, still holds; a `tell` in another pid namespace, which can't judge the pid, holds off
  while that namespace has a process, by the namespace the marker records), so it can't start
  a turn nobody watches. A `tell` checks the marker and sends under the run's `watcher.lock`,
  which `close` takes after writing it, so a message can't start a turn after `close` looked
  for one (not with `close --force`, which goes on without the lock, nor a `tell` that went on
  without it after waiting 10 s: either can still leave a turn on a closed worker, if a `tell`
  stalls between its check and its send); a second look after the stop catches a turn started in between.
  `--remove-worktree` removes a clean worktree and keeps its branch for review and merging.

Run files live in `~/.claude/rex-agent/runs/<name>/`: `task.md`, `status.json`, `result.md`
(the worker's latest final reply), `events.log`, `meta.json`; for a Codex worker also
`codex.json` (its thread id), `watcher.log` and `reply-to.json`.

## Messaging: reports pushed, agents talking to each other (Claude and Codex)

Built 2026-11-23 and tested end to end with a Claude worker and a Codex worker messaging each
other and the orchestrator.

- **Reports are pushed to you.** `spawn` records the Claude session that ran it (from
  `$CLAUDE_CODE_MESSAGING_SOCKET`) as the orchestrator. Each finished turn's report, and each
  `blocked`, arrives in your conversation as a message starting `[rex-agent] <agent> worker
  <name> finished turn N` (cut at 20,000 characters; the full text stays in `result.md`). So
  after spawning you don't need a background `wait`: end your turn and the report wakes you.
  `wait` and `result` still work; `--no-push` turns the push off for one worker.
- **`rex-agent tell TARGET "text"`** reaches a worker by name, any Claude Code session by name
  (`peers` lists them), or a Codex thread by id. The message arrives as `[from <sender>] text`.
  A Claude session gets it in its inbox: an idle one starts a turn, a busy one reads it between
  tool calls. A Codex worker gets it through the Codex daemon: `turn/steer` into a running turn,
  `turn/start` otherwise; it shows in the Codex pane. From your own Claude session, SendMessage
  to a Claude worker works too.
- **Workers can message each other and you.** Claude workers are told about SendMessage,
  `rex-agent tell` and `peers`, and accept inbox messages without a prompt
  (`crossSessionInbound: accept`). **Codex workers can't send**: Codex's sandbox blocks both
  sockets ("Operation not permitted"). A watcher (`rex-agent codex-watch`, started by spawn,
  outside the sandbox) follows the worker's thread on the Codex daemon, records its state and
  reports, pushes them to you, and sends each reply back to any other agent that `tell`-ed it
  (`reply-to.json`). It follows the pane `meta.json` names, so it stays with a worker that
  `resume` or `revive` moved to a new pane. It stops when Rex says that pane is gone, or after an
  hour in which Rex answered none of its pane checks, at least five of them. The next `status`,
  `wait` or `tell` that reaches Rex starts another for one that gave up or died. In a sandbox (a
  Codex or Claude Code worker's on Linux has pids of its own, and the run folder may be read-only)
  `status` and `wait` only report, for every worker: they record nothing, give back no claim and
  start no watcher or lease keeper, and `tell` there starts no watcher. Once the sandbox a
  run's `pidns` names has no process left, the host looks after the run again (the next
  `status`, `wait` or `tell` starts a watcher): only the initial pid namespace can tell, and a
  run of an older rex-agent, with no `pidns`, has none until a watcher starts or `resume`
  records it. A new watcher
  first reports, oldest first, each turn that ended while none ran (it looks back over the last
  20), so a `DONE` before the turn a `tell` started still reaches you and acts on its task; only
  the latest turn marks the worker `done`. Starting and
  stopping a watcher take the run's `watcher.lock`, waited for 10 s at most (its holder is then
  suspended or hung): `status` and `tell` start no watcher and a later one tries again, `resume`
  records the new pane all the same, the watcher stays for its next check, and `close` refuses
  unless `--force`, which stops the recorded watcher without the lock.
  Codex workers are told to address messages for others in their final message, for
  you to pass on.
- **Share folder:** each worker gets `<share root>/<name>/` (`$REX_AGENT_SHARE_DIR` in the
  worker): `share_root` in the config, else `<worktree_root>/.agent-share` when a worktree root
  is set, else `~/.claude/rex-agent/share/`; `REX_AGENT_SHARE` overrides it. Agents put logs,
  data and patches there and send the path. Claude Code asks "Is this a directory you trust?"
  for an `--add-dir` it hasn't seen, so trust the share root once (under a trusted worktree root
  it already is); `trust-watch` (below) accepts the prompt for a worker's own folders anyway.
  Delete a worker's share folder when you're done with what it holds.
- **Codex worker options:** `--agent codex` runs `codex -C <cwd> --remote unix://[sock] -a never
  -s workspace-write -c sandbox_workspace_write.network_access=true` with the user's other Codex
  defaults: auto mode, as few prompts as it can (approval policy never, so a failure goes back to
  the model; the workspace-write sandbox with network on). Each of these defaults is left out
  when your `--codex-arg` list (one per argument) sets it: `-a`/`--ask-for-approval`,
  `-s`/`--sandbox`, a `-c sandbox_workspace_write.network_access=...`, `--approve-for-me` (no `-a`
  or `-s`), or `--dangerously-bypass-approvals-and-sandbox` (none). No `--codex-arg` is needed
  for an ordinary worker. `--remote` puts the worker's thread on the app-server
  daemon, where the watcher follows it: a Codex TUI uses the daemon on its own only when their
  versions agree, and once the daemon updated itself past the TUI (0.176 over 0.174,
  2026-12-10) the watcher never found any thread (no reports, no Muster actions). `resume`
  starts the daemon first, and resumes without `--remote` if it can't (logged in `events.log`).
  A `--codex-arg=--remote ...` or `--codex-arg=--no-daemon` of yours replaces it.
  **Writable folders:** Codex 0.177 refuses `--add-dir` and `-c
  sandbox_workspace_write.writable_roots=...` with `--remote` ("Configure additional workspace
  roots on the server"; every Codex worker quit at once, #298), and its TUI always starts the
  thread with `sandbox: workspace-write` and no permission profile. So for a worker in its own
  worktree (`-w`), spawn writes `<worktree>/.codex/config.toml`, a project config Codex's app
  server reads for threads in that folder only, with `[sandbox_workspace_write] writable_roots`:
  the share folder and what `git commit` writes outside the worktree
  (`<repo>/.git/worktrees/<name>`, `<repo>/.git/objects`, `refs`, `logs`; never the repo's hooks
  or config), and `network_access`, and `.codex/.gitignore` (`*`) so neither file shows in
  `git status`. **Its environment too** (#326): the daemon runs the thread's commands with its
  own environment, not the TUI's, so the file's `[shell_environment_policy.set]` gives them the
  worker's `MUSTER_AGENT`, `MUSTER_TASK`, `MUSTER_TOKEN`, `MUSTER_PROJECT`, identity
  (`MUSTER_AGENT_KIND`, `MUSTER_LAUNCHER`, `MUSTER_RUN`, `MUSTER_ORCHESTRATOR`), `REX_AGENT_RUN`,
  `REX_AGENT_SHARE_DIR` and `PATH`; the file is mode 600 since it holds the claim token. The
  daemon is started without the starter's `MUSTER_*` settings, so no worker inherits an
  orchestrator's identity (a daemon already running keeps the environment it started with). Other sessions' sandboxes don't change, and the worker can't edit the file (its
  sandbox keeps `.codex/` read-only). Codex reads the file only when the main repository is
  trusted in Codex (a worktree takes its repository's trust); otherwise it is ignored without a
  word and the worker can't write its share folder or commit. **Worktree safety (#315).** Both
  Codex and `agy` workers can write their worktree's git dir. A redirected `commondir` can make
  Git run commands from a different config outside the sandbox. Before `resume`, `revive` or
  `close --remove-worktree`, and before any git it runs in a worktree, rex-agent checks the
  worktree's `.git` file against the recorded repository, `commondir` against its common git dir
  and `gitdir` against the worktree's `.git`. `close --remove-worktree` then runs git with
  `GIT_COMMON_DIR` set to the common dir it checked, so a `commondir` rewritten after the check
  is ignored, and it refuses a repository with `extensions.worktreeConfig` set, where git also
  reads the worker's `config.worktree`. If it refuses, use `close NAME` without removal to stop
  the worker, inspect the files without running git in the worktree, and remove it yourself.
  None of this protects git commands you run in a worker's worktree yourself: look at its work
  from the main checkout (`git log <branch>`, `git diff main...<branch>`) or its pull request.
  `resume` writes the Codex config again, drops an `--add-dir` from an
  older launch, and, on the daemon, leaves out `-a`, `-s`, `--approve-for-me` and `-c`
  sandbox/approval/permission keys: `codex resume --remote` quits on any of them ("Permission
  overrides are not supported when resuming a remote task"), and the thread keeps its approval
  policy and sandbox, with the folders and network from the file. A worktree with a `.codex/`
  folder of its own (other files, a `config.toml` or `.gitignore` rex-agent didn't write, or a
  link) is left alone, with a one-line warning on stderr at spawn and at resume (and in
  `events.log`): it can't commit, and on the daemon its share folder is read-only and it names
  files in its final message (in-process, `--no-daemon`, it still gets `--add-dir <share>`).
  Without a worktree the worker gets `--add-dir <share>` when it runs in-process
  (`--no-daemon`), else a read-only share folder; a worker outside a worktree can't commit, and
  after a `resume` on the daemon it has network only if the user's own Codex config gives it.
  Don't pass `--codex-arg=--add-dir...` with `--remote`: Codex quits on it.
  With `-s read-only` neither is added (Codex quits on `--add-dir` there). An
  approval or question in the Codex pane shows as `blocked` and is pushed to you.
- **Antigravity (`agy`) workers & messaging (added 2026-12-07):** `--agent agy` runs `agy -i ...`
  with worker-only hooks (`SessionStart`, `PreInvocation`, `PostToolUse`, `Stop`, `PreToolUse`
  guard/subagent) loaded via `--add-dir /var/tmp/zzz-rex-agent-hooks-<uid>/<name>` (sorting
  after workspaces so `agy`'s working directory stays `cwd`, and never touching
  `~/.gemini/config/hooks.json`), and a per-session `--settings` file trusting the worker's own
  folders only and allowing, through `permissions.allow` rules in that file (your kept `read_file`
  rules, then the ones rex-agent adds; your own settings file is never changed), reads
  (`read_file(...)`) of its worktree's git files: the `.git` file, `<repo>/.git/worktrees/<name>` and
  `<repo>/.git` (without them an `agy` worker in `--mode auto` stopped at "Allow access to this
  file? Read: <worktree>/.git"), and writes (`write_file(...)`) to exactly what `git commit`
  needs: `<repo>/.git/worktrees/<name>`, `<repo>/.git/objects`, `<repo>/.git/refs` and
  `<repo>/.git/logs` (without them its sandbox failed a commit with "Operation not permitted"
  on `index.lock`). The rest of `<repo>/.git`, its hooks and config, stays read-only; an `agy`
  worker in a main checkout, not a worktree, can't write its index and so can't commit.
  `revive` writes the file again. An `agy` worker starts in `--mode auto` (as few prompts as it
  can) unless `--permission-mode` (mapped to `--mode`) or an `--agy-arg=--mode ...` picks
  another mode. Pass extra flags with `--agy-arg` (repeatable), `--model` and `--effort`.
  - **What an `agy` worker may not write (#337):** in `--mode auto` its commands run in agy's
    terminal sandbox, which writes only its workspace (its worktree and hooks folder), never its
    run dir. But agy's own file tools aren't under that sandbox, and hooks in a workspace's
    `.agents/` or `.agent/` run *outside* it when agy starts. So its settings file turns
    Non-Workspace Access off, whatever the user's own setting (with it on, the file tools wrote
    other workers' run dirs without asking, and got past a deny rule on the Mac by changing a
    letter's case), allows writes to its share folder by a rule, trusts its worktree, hooks folder
    and share folder, never its run dir, and denies `write_file` on its run dir (`meta.json`'s
    launch, `first-launch.json`, `status.json`, `inbox.jsonl`, `muster.json`), on its hooks
    folder's `.agents/` and `.agent/` (its `outbox.jsonl` stays writable) and on its worktree's
    `.agents/` and `.agent/`. Turning Non-Workspace Access off doesn't make every other write
    outside the workspace ask, and workers run in `--mode auto`. Measured on agy 1.6.1
    (headless, one run per case, throwaway folders): **outside the workspace, auto mode creates
    new files and edits files in other git repositories without asking**, one with uncommitted
    changes too, so your other checkouts and other workers' worktrees are reachable. In a folder
    outside any repository it also created a new file and appended to one without asking, but
    refused to edit or overwrite a file there. Measured under a hidden folder,
    `/Volumes/P7/worktrees/.agent-share/`: it refused a new file and an edit, in another repository
    or in a plain folder, and an append in a plain folder. An append in a repository, an overwrite
    and a `.git/config` edit weren't tried there. The same cases under
    `/Volumes/P7/worktrees/audit-350b-probe/`, with no hidden folder in the path, were written: a
    new file in either place, an append in a plain folder, and an edit in another repository, clean
    or with uncommitted changes. In that run an edit or an overwrite in a plain folder, and an edit
    of another repository's `.git/config`, were refused. Neither folder was in a git repository:
    both sit directly in `/Volumes/P7/worktrees`, which git reports as none.
    Deny rules still apply. So trusting only the worker's folders doesn't confine its file tools.
    (`--mode accept-edits` refused a new file outside, and an edit in another repository.)
    `spawn` and `resume` rebuild the hooks folder's `.agents/` and `.agent/` from scratch. On Linux
    the sandbox can't deny a folder that doesn't exist yet, so `resume` and `revive` also refuse a
    worker whose worktree's `.agents/` or `.agent/` changed since the spawn
    (`agy_workspace_config` in `meta.json`): read the change, undo it, resume again.
    `--agy-arg=--sandbox` changes none of this: the deny rules held with it in a live check of agy
    1.5.30, and in `--mode auto` commands are sandboxed without it. A Codex worker's sandbox can't
    write its run dir or its worktree's `.codex/`.
  - **What an `agy` worker inherits of your agy settings (#349):** its settings file is built
    from your `~/.gemini/antigravity-cli/settings.json`, which is left untouched (your own agy
    sessions keep all of it). It trusts only the worker's own folders (worktree, hooks folder,
    share folder), never your `trustedWorkspaces` (on the Mac they held your home), and reads
    your git config (`~/.gitconfig`, `~/.config/git`) by `read_file` rules: git stops when it
    can't read it ("fatal: unable to access '~/.gitconfig': Operation not permitted"). Of your
    allow rules it keeps **only `read_file(...)`**, which by agy's docs only reads, and it keeps
    all your deny rules and all your `ask` rules (your decision, 2026-12-22: not copying one would
    lose its restriction). An `ask` rule makes an interactive worker stop and ask; a headless one
    can't ask, so it is refused. By agy's
    [permissions page](https://antigravity.google/docs/permissions.md) ("Antigravity CLI"), rules
    are evaluated as Deny, then Ask, then Allow, also across different targets: its example is a
    `command(*)` `ask` rule that prompts before a command a `command(git)` `allow` rule names. So
    an `ask` rule such as `command(muster)` also overrides the worker's own narrower `muster`
    allow rules. Before agy 1.6.2, a saved `allow` rule overrode an `ask` rule for the same target
    (agy's 1.6.2 changelog). The ranking and the refusal come from agy's docs and other headless
    denials; neither was measured with an `ask` rule. It keeps no other key of
    `permissions`. The allow rules it inherits from yours are an allowlist of one kind, so a kind
    agy adds later is dropped too; its settings file also holds the worker's own `write_file` and
    `command` rules. It inherits **no `command(...)` rule**, whatever its shape: a matched command
    runs outside the worker's sandbox without a prompt, and agy's `command(X)` matches any command
    whose first words are X,
    with any arguments after them (`command(cp)` allowed
    `cp /etc/hosts <outside>`, `command(muster)` allowed `muster run -- touch <outside>`). The
    only command rules a worker has are its own `command(muster <subcommand>)` list. It inherits
    **no `write_file(...)` rule** either: one also opens the terminal sandbox (a sandboxed `rm`
    in that folder worked with the rule and failed without it, agy 1.6.1). The only
    `write_file` allow rules it gets are the ones above, for its git files and share folder. A
    rule that doesn't parse as `kind(target)` of `read_file` (`Read_file(x)`, `read_file (x)`) is
    dropped, and so is a rule of any other kind. A `read_file` rule is dropped too when its target
    holds a parenthesis or a newline, or when anything follows its closing parenthesis. That covers
    a path with parentheses, agy's `regex:` targets with groups (`read_file(regex:x(a|b))`), and a
    string of two rules (`read_file(/a) command(cp)`; how agy reads that string is not measured).
    Telling those from two rules would need a parser that guesses how agy reads a target. What
    that changes depends on the mode. By agy's docs, `--mode auto` reads files outside the
    workspace without asking since 1.5.14 (not measured here), so there an `ask` or `deny` rule is
    what the worker's settings can add to stop the read. agy's changelog lists other protections
    that still apply, such as protected configuration files; the terminal sandbox also blocks reads
    of some folders. A dropped `read_file` rule can still block a sandboxed command's read in auto
    mode: by agy's [sandbox page](https://antigravity.google/docs/sandbox.md) ("CLI permissions
    integration"), the terminal sandbox takes its boundaries from the permission rules, mounting
    `read_file` paths read-only and `write_file` paths read-write, and leaves everything outside
    the workspace and the default system mounts inaccessible (not measured here). In `accept-edits`, a headless worker was refused such a read
    (one run), and by the docs an interactive one is prompted.
    It inherits **none of `read_url`, `execute_url`
    or `mcp`** either (the user's decision, 2026-12-22): by agy's docs (not measured), a
    `read_url` domain joins the sandbox's network allowlist, so a sandboxed `curl` could send data
    there; `execute_url` lets the browser subagent open pages on the domain, and the docs don't say
    what it may do on them; `mcp` allows a server's tools, whatever they do.
    The same file is written at spawn, `resume` and `revive`, whatever `agy_models` says, and
    no `--agy-arg` swaps it or widens its trust: a `--settings` is refused (agy reads the last
    one, so it would put your own file, command rules and all, in the worker's place), and so is
    an `--add-dir` naming your home or a folder that holds it (`/`, `/Users`, in any capitals, or
    through `/System/Volumes/Data`), which would trust it as a workspace, and a relative
    `--add-dir`, which agy reads against the worker's folder. A folder below your home, a
    second repository, is accepted, with or without `agy_models`.
    `--agy-arg=--dangerously-skip-permissions` is the exception to all of this: it is still
    accepted, and by agy's help it approves every tool request (not run here). Only the
    orchestrator passes it.
  - **Rules aren't the only way out in `--mode auto`:** with no rule matching, agy's own
    auto-run reviewer decides whether a command the worker runs with `BypassSandbox` may run
    outside the sandbox. In a live check (agy 1.5.30, 2026-12-13) it refused `muster run --
    touch <outside>` but ran `cp /etc/hosts <outside>` three times out of three, with no allow
    rule at all. `--mode accept-edits` refuses (headless) or prompts for every such command
    without a rule, `gh` and `git push` among them (the sandbox has no network); workers stay in
    `--mode auto` by the user's decision. agy 1.6.1, which the Mac ran then (both machines run
    1.6.2 now; checked 2026-12-22), still ran that `cp` with no rule (1 of 1), and `accept-edits`
    refused it.
  - **Inbound (worker inbox):** mid-turn `tell`/`send` queues into `runs/<name>/inbox.jsonl`
    and is injected via `PreInvocation` (`userMessage`) or `Stop` (`continue`); idle delivery
    pastes into the pane. If the worker is blocked on a prompt, messages queue in `inbox.jsonl`.
  - **Outbound (sandbox-free worker outbox & peers):** `rex-agent tell` inside a sandboxed `agy`
    worker automatically falls back to `<hooks_dir>/outbox.jsonl`, which the host-side
    `PostToolUse` hook flushes immediately outside the sandbox (returning the real delivery
    status) with zero permission prompts. `rex-agent peers` falls back to `<hooks_dir>/peers-cache.json`
    refreshed outside the sandbox.
  - **Interactive `agy` sessions (auto-discovered + deferred inbox):** interactive `agy` sessions
    register in `~/.claude/rex-agent/agy-sessions/` as `agy-<8chars>` (and unregistered `agy`
    Rex panes are auto-discovered as `agy-<block>`). Pushed reports (`push`) and `tell` paste
    immediately when the pane is idle/done; when the pane is `working` or `blocked`, they queue
    into `<name>.inbox.jsonl` and a background `rex-agent agy-flush` watcher delivers them via
    Rex `EventFeed` the instant the pane becomes idle/done. `resume`/`revive` reopens
    `agy --resume <conv-id>`.
- **Your own Codex session:** `rex-agent peers` lists open Codex threads with their ids, and
  `tell <id>` messages one. A closed Codex session's thread stays loaded in the daemon as
  `idle`, and a `turn/start` there would run headless with no pane, so only message threads
  the user has open.
- **Fragile parts:** the Claude inbox line format (`{"type":"user","message":{...}}`) comes
  from a debug hint inside Claude Code 2.1.331, not its docs; the Codex app-server protocol is
  marked experimental (tested on Codex 0.171.0, CLI and daemon). If one changes, `tell`/`send`
  fall back to pasting into a worker's pane, and pushes stop (then use `wait`).

## Rex integration: notifications, revive, shortcuts

The optional Rex pieces are in the repo's `tools/rex-agent/rex/` (`install.sh --rex` copies
them; its README says what each needs).

- **Notifications (optional):** `agent-notify.lua` listens to every session (`rex do … --all`)
  for the status Claude Code, Codex and agy report to Rex (Program Status Protocol, OSC 7501)
  and posts a macOS notification when an agent becomes blocked ("Claude needs a permission / an
  answer / a sign-in", with a sound), errors, or finishes a turn (`done=false` turns that off),
  by default only while Rex is in front (Rex's own Program Activity notifications cover the
  rest; `front_only=false` notifies always). A launch agent keeps it running
  (`install.sh --notify` writes it and prints the `launchctl` command to load it).
- **Rex restores workers itself (Program Resume Protocol, OSC 7577; 2026-12-07):** a worker
  pane runs `rex-agent run NAME`, which reports `rex-agent resume NAME` to Rex with the pane's
  `OSC7577_TOKEN`, removes the token from the environment and execs the worker. After a Rex
  server restart, Rex reopens the pane with `rex-agent resume NAME`, trusted by the rule
  `resume.trust.rex-agent` (in `agents.lua`, or your own `init.lua`; `rex config check` lists it). `resume` points
  `meta.json` at its pane (`rex whoami`), restarts trust-watch and the Codex watcher,
  reports itself again and execs `claude … --resume <id>` / `codex resume <thread>` with the
  original `meta.launch` (hooks, model, env). Why a wrapper: Claude's own record is
  `claude --resume <id>` under Rex's built-in rule, which drops `REX_AGENT_RUN` and with it
  every worker hook. Check a worker's record: `rex block call -s S -b B program_resume_records`
  (`"trusted": true, "rule": "rex-agent"`). Workers spawned before this change have no record:
  `revive` them. Tested with a Codex worker: record trusted, killed by pid, revived through
  `resume`, recalled its first reply. Real server restarts (a stop, a kill, an upgrade, a rollback)
  are tested with stand-ins for the agents' programs (#1008).
- **`rex-agent revive [NAME...] [-n]`:** the fallback when Rex didn't restore a worker (an
  older worker, a closed tab, a rejected record). It opens a new tab running
  `rex-agent resume NAME` (above), then closes the worker's old pane if only a shell runs in it. Without names it revives
  only what a restart leaves behind: workers that were `working`/`blocked`, or whose tab came
  back as a plain shell; name a worker to revive an older one. `-n` shows what it would do.
- **Events instead of polling:** `wait` follows `rex events -s SESSION --json` and wakes when
  a worker's pane reports a status other than working, its program exits or the pane closes;
  it still checks every 15 s at the latest (hook-only changes). `trust-watch` wakes on any
  event from the worker's pane, reads the screen at least every 3 s, and stops as soon as the
  worker's prompt hook has fired.
- **Rex shortcuts (optional, `agents.lua`, required from `~/.config/rex/init.lua`):** "Agents:
  Go to…" picks any agent pane in any session (needing-you first) and switches the app to it;
  "Agents: Next Needing You" cycles through blocked/errored agents, then finished ones; "Agents:
  Spawn Worker…" asks for a brief, a preset (build/deep/quick/Codex/agy) and here vs a new
  worktree, then runs `rex-agent spawn` in that session (detached with `rex.exec.start`: a
  config action may run only 30 s, so it waits 20 s for the tab and otherwise says it is still
  starting). Bind them in `init.lua` (the README suggests `ctrl+cmd+a`, `j` and `n`).
  `rex do agents_list` prints every agent pane and its state from a shell, which is the quickest
  way to see who needs the user. The Lua reads other sessions by attaching and detaching
  (`session.view` alone gets a 409). After editing: `rex config check && rex config reload`.
  Muster's palette actions are `deploy/rex/muster.lua` in the same repo.

## Muster: spawning from a task (R1, 2026-12-10)

`spawn --task ID` claims a Muster task for the worker and builds its brief from the task;
`spawn --next [--project P]` claims the top ready task (`muster claim` with no id; epics are
never handed out). This replaces claiming by hand (`MUSTER_AGENT=<worker> muster --json claim
<id> --lease 8h`, token saved to a file).

A task that will end in a pull request follows its project's procedure by default, where the
project defines one (`muster procedure list --project P`): before the spawn, create it with
`--procedure NAME` or run `muster procedure start ID NAME`. The `muster` skill, "A task that
follows a procedure", says what you do then.

```sh
rex-agent spawn --task muster-14 --name m-r1 -w --role build                # brief from the task
rex-agent spawn --task muster-14 --name m-r1 -w --role build - < extra.md   # plus your own lines
rex-agent spawn --next --project muster --name m-next -w --role build
rex-agent spawn --task muster-15 --name audit-17 -w --role deep             # an audit a procedure's run made
```

- **The claim is the worker's.** It claims as `MUSTER_AGENT=<worker name>`, so the holder is
  `<machine>:<name>` (`mac:m-r1`), and the worker starts with `MUSTER_AGENT`, `MUSTER_TASK`,
  `MUSTER_TOKEN` and `MUSTER_PROJECT` in its environment: its own `muster note`, `renew`, `close`
  and `block` of its task need no flags. The CLI sends `MUSTER_TOKEN` only for the task
  `MUSTER_TASK` names. The claim is in the run's `muster.json` (mode 600; the run dir is 700) and
  in `meta.json`'s `"muster"`; `exec_worker` puts it in the environment (also on `resume` and
  `revive`), never on a command line, so `ps` doesn't show the token.
- **Lease: 15 minutes** by default (`--lease` to change it), renewed while the worker lives
  (R2, 2026-12-10): by its hooks (a Claude worker's prompt and Stop, an agy worker's
  pre-invocation and stop) and by a lease keeper, `rex-agent lease-keep NAME`, started by
  spawn and resume, which renews every 5 minutes (a third of a shorter lease) while the
  worker's pane runs it, idle or not (log: `lease-keeper.log` in the run; a turn that raises is
  logged there and the keeper goes on). A renewal never shortens a lease (#351), so a worker's
  own `muster renew --lease 2h` stands.
- **Claims a worker makes by hand are kept too (muster-1064).** Each turn the keeper asks Muster
  which tasks the worker holds (`muster list --mine`), and keeps those it claimed itself
  (`kept.json` in the run, mode 600) as it keeps the worker's own: renewed every 5 minutes, given
  back with a note after two "dead" looks and on `close`, forgotten once the worker ends them. So
  tell workers to take the default lease, never `--lease 8h`. The keeper outlives the worker's own
  task: it leaves only an idle worker that holds nothing, and the next turn starts it again. A
  worker spawned without a Muster task has none. What a failed or killed spawn or retask claimed is
  never kept: it is written down before the claim, and the keeper releases it once the name's lock
  is free.
- **Lease notices.** A pushed `lease_expiring` or `expired` notice about a task the worker
  holds, its own or claimed by hand, never wakes a live worker: `tell` renews the claim itself and
  records the notice as delivered (`events.log`), and a prompt hook leaves out a lease notice its own renewal
  answered. A dead worker's notice is delivered as before and nothing renews it. A pushed `step`
  notice that says that a step of the worker's own task passed (`uwb-17 pr: ci → audit`) doesn't
  wake it either: it stays in its Muster inbox for its next prompt. A step that failed or was reset
  is delivered, and so is `sent_back`. Every claim call
  sets both `MUSTER_TASK` and `MUSTER_TOKEN` (issue #8) and uses the `muster` spawn claimed
  with (`muster_bin` in `muster.json`).
- **A living worker's next task: `rex-agent retask NAME ID`**, never a second `muster claim` by
  the worker itself, which leaves its `MUSTER_TASK` and `MUSTER_TOKEN` at the first task (a
  `step pass` is then refused, `the spawned task's round is void`). It claims ID as the worker,
  swaps the claim in the run, restarts the lease keeper on it, writes ID's brief to the run's
  `task.md` (with your `"<extra>"` under "From the orchestrator"; `-` reads it from stdin) and
  tells the worker. A Claude worker's shell commands pick the new claim up by themselves (a
  `SessionStart` hook has them source the run's `muster.env`, mode 600); a Codex or agy worker,
  or a worker spawned by an older rex-agent, is told to write its `muster` commands as
  `rex-agent muster ...`, which runs `muster` with the claim the run holds now (only the calls to
  musterd, never `run` or `--force`). It is one plain command, but a Claude worker spawned by an
  older rex-agent with Claude Code's sandbox on has no exclusion for it, and an agy worker
  spawned by one has no rule for it. The token is never in the message. A worker in a turn is
  refused (`wait` for it first): the turn's end would act on the new task. It also waits while an
  ended turn's report, `DONE` or `BLOCKED` is still being acted on, and for a Codex worker asks
  its daemon whether a turn runs (exit 6 if it gives no answer). Spawn an auditor
  rather than retasking a worker onto an audit: a retasked one keeps its worktree and push grant,
  and its pushes aren't reported for it. If a retask was cut off before the worker was told,
  `send` it the new task. A task that can't be claimed
  (exit 3, 2 or 6, as for `spawn`) changes nothing. While the worker still holds its old task,
  retask is refused: close or block that one first, or pass `--release` to give it back once ID
  is claimed (a task waiting in a procedure's run for its audit or merge is still held: a release
  leaves nobody to hear of a `sent_back`). A worker that already claimed ID itself can be
  retasked to ID, which takes that claim over.
- **Turn finished:** renew, then the report becomes a `report` note while the worker still
  holds the task.
- **Every kind runs `muster` itself (#326, 2026-12-12).** A Claude worker's settings add `muster
  <subcommand> *` to `sandbox.excludedCommands` for each subcommand that only calls musterd (never
  `muster run`, which runs any program: `MUSTER_UNSANDBOXED`), so with Claude Code's sandbox on
  (it is off by default, and can't start on the PC, which lacks `socat`) a plain `muster show ...`
  command runs outside it: the CLI never uses a proxy, and the sandbox lets only its proxy out. An
  `agy` worker's settings allow `command(muster <subcommand>)` for the same subcommands (agy's
  rules are word prefixes: `command(muster *)` matches nothing), and no command rule of yours
  (#349), and its prompt has it run `muster` with `BypassSandbox`, since agy's terminal
  sandbox has no network and hides `~/.config`. A Codex
  worker in its own worktree gets its claim from `.codex/config.toml` (above), and the network is
  on. A pipe or heredoc into `muster` isn't a plain `muster` command (Claude keeps it sandboxed,
  agy's headless review refused one on the PC), so Claude and agy workers are told to give text as
  an argument: `muster note ID --body TEXT` (new with #326: an older CLI reads a note from stdin
  only), `muster close ID --report TEXT`, `muster block ID --on person --reason TEXT`.
- **Codex workers (R3, 2026-12-10):** Codex has no hooks, so its watcher renews on every turn
  start and turn end, fetches its inbox and adds each final message as a `report` note. For a
  worker that can't run `muster` (a read-only sandbox, which has no network; network turned
  off; or on the daemon outside a rex-agent worktree, where nothing gives its commands the
  claim), its first prompt says why and the watcher also acts on the markers: a completed turn
  whose final message's first line is `DONE` closes the task with the message as the report;
  `BLOCKED: <reason>` leaves the message as a `report` note and blocks the task on a person;
  any other final message is a `report` note. The marker is matched whole and case-sensitive
  (Markdown emphasis around it is fine: `**DONE**`); a failed or interrupted turn only renews.
  The markers work for every Codex worker, but only one that can't run `muster` is told of them. The report pushed to you ends with
  what was done (`[rex-agent] Its final message began with DONE: closed Muster task X.`), or
  why nothing was (the claim was already lost). A close or block that fails (server down)
  isn't retried and the keeper keeps the task in progress: the line names
  `rex-agent close NAME --done` / `--blocked REASON`, which finishes it. A Codex worker whose claim is lost is told to stop at its next turn start, once, steered
  into that turn (or as the first prompt of a `resume`).
- **A lease keeper that died is started again** (GitHub #167): by `status` and `wait` for a
  worker whose pane runs it, by a Claude worker's prompt hook, an agy worker's pre-invocation
  hook and the Codex watcher's turn start, whenever the worker holds a claim or is in a turn and its
  keeper's pid file names no running `lease-keep NAME` (logged in `events.log`).
- **Exit 4 on a renewal** ends the claim in `muster.json` (`"ended"`); unless the worker closed
  or blocked the task itself, the orchestrator is told and the worker is told to stop.
- **"You no longer hold it" is said once, and not for a finished task.** A task closed as `done`
  (by you, or by its procedure's merge) with no other agent having claimed it since is its normal
  end: neither the orchestrator nor the worker
  hears of it, and its `taken_back` or `expired` notice is dropped, pushed or fetched. Any other
  loss (taken back, blocked, released, closed otherwise) reaches the worker once: at its next
  prompt, or with the pushed notice. A task a retask took the worker off says nothing more. A task history that stays busy (exit 5, read three times) leaves who
  ended the claim unknown: nothing is recorded or told, and the next renewal asks again
  (GitHub #495).
- **`rex-agent close NAME`** (exit 3 while a spawn or retask of NAME runs) stops the keeper, releases what the worker claimed by hand, and
  releases the task with the last report as a `report` note (skipped if the Stop hook already left it); `--done` closes the task with that
  report instead, `--blocked REASON` blocks it on a person. To close the task yourself, do it
  before `close` (or use `--done`); close then says the claim was already over. A procedure's run
  closes its own task, so close that task's worker without `--done`.
- **A dead worker gives its task back:** `status`, `wait`, `revive` and the keeper release it
  with a `progress` note once Rex answers and neither its pane nor a tab named after it runs
  anything but a shell (so a worker Rex is restoring keeps it). `revive` releases only what it
  can't bring back; `resume` (Rex's restore or `revive`) renews with the stored token, and on
  exit 4 the resumed Claude or Codex worker gets "stop" as its first prompt (if Muster gives no
  answer then, busy or unreachable, its later hooks ask again).
- **A claim that fails starts nothing,** and spawn exits with muster's code: 3 another agent
  holds the task, 2 no such task or nothing ready, 6 the server didn't answer (tried 3 times
  under the same name, so a claim that did commit comes back as `already_yours`; `--next`
  refuses a name that already holds a task, and its retry claims by id the task the name then
  holds, or nothing if that list fails, so it never takes a second one). `-w`'s refusals
  (folder or branch already there, bad branch name or `--base`) are checked before the claim.
  Everything that can refuse a spawn (name, run dir, account, quota) is checked before the claim.
- **A spawn that fails after the claim releases it** before the worker's pane opens, with a
  progress note saying why (`rex-agent spawn NAME failed before the worker started: ...`).
- **The brief** is `muster show ID --brief` (`muster_core::Brief`): title, priority, body,
  acceptance criteria, file hints, parent and what it blocks, the last 5 notes (fenced, marked as
  data), and how to finish (`muster close "$MUSTER_TASK" --report -` once the criteria pass,
  unless the repository's rules say to leave the task open; `muster block "$MUSTER_TASK" --on
  person --reason ...`). A CLI older than `--brief` gets the same text from rex-agent's own copy
  of the template (`render_brief`, built from `show --json --notes`). The positional brief, if
  given, is appended under "## From the orchestrator".
- **Audits of a procedure's run (#546).** A task labelled `audit` that `serves` a run gets its
  worktree at the pull request's head with no `--base`: rex-agent reads the branch from the run and
  fetches it, for `--task` and `--next` alike. The auditor's push grant is read from the run when
  you typed the `--base`; with the base taken from the run, `gh pr view` must confirm it. Such an
  auditor's `git push` to that branch is reported as the run's new head (`muster step head`, by a
  `PostToolUse` hook, logged in `events.log`), and the worker is told. Any kind of worker can take an
  audit; only Claude Code has that hook, so a Codex or agy auditor runs the command itself, as its
  brief says. Which agent you want for audits is your own choice (`--agent`), not rex-agent's; it
  refuses only a worker that couldn't run `muster` (a Codex worker that is read-only, has no network
  or has no worktree of its own), since the audit would then end with no verdict. A
  Muster without procedures has no `serves`, and nothing changes there. `close NAME --done` is refused by Muster while the task's run is live
  (the message says where it is): close without `--done` once the worker has passed its `work` step.
- **Who the worker is (K12, R5, #205):** every worker runs with `MUSTER_AGENT_KIND` (`claude`,
  `codex` or `agy`), `MUSTER_LAUNCHER=rex-agent` and `MUSTER_RUN=<name>`, and so does every
  `muster` call rex-agent makes as it (the claim, renewals, hooks, the keeper), never the spawning
  process's own. An agy worker spawned from Muster is `agy` only if a read as it with that kind
  (`muster push --show`) succeeds first; against an older CLI or server, which refuse `agy`, it is
  `other`, and the run keeps the kind chosen (`muster_kind` in `meta.json`). Muster records an
  agent's kind on its requests.
- **Who orchestrates it (#522):** each worker also runs with `MUSTER_ORCHESTRATOR`, your Muster id
  (`mac:orch-5e`): your `MUSTER_AGENT`, else your session's name, on this machine's name in
  Muster, or, for a `--host` spawn, on the machine you ran it on. `muster agents` shows it, and
  `muster-ui` names you as the worker's orchestrator from it. It is set at spawn and kept in
  `meta.json` (`muster_orchestrator`), so a session renamed later stays under its old name. A
  spawn from a plain shell, or under a name Muster wouldn't take, sets none. `--host` passes it as
  `--orchestrator-muster`, which an older rex-agent there refuses: install the same version on both.
- **Notices (R5, #204).** A spawn from Muster runs `muster push rex` as the worker, so its holder
  notices (`lease_expiring`, `taken_back`, `expired`, `note_added`, and `step` when a check of its
  run passes, which stays in its inbox) come as `rex-agent tell`
  lines `[muster #N] uwb-17: ...`. For the orchestrator it reads your subscriptions
  (`muster watch --show`) and adds only the default kinds (`ready`, `blocked`, `closed`,
  `expired`) that neither your subscription to the task's project nor your every-project one has,
  with `muster watch --add`, which the server does in one transaction: the project's own kinds and
  its `--until` are kept, even those you set at the same moment (#217). With nothing missing it
  runs nothing. A CLI or server that doesn't know `--add` gets the whole subscription written
  from what was read, as before, so there a change you make in between can be lost. Then
  `muster push rex --if-unset` sets your push target to `rex` only if you have none, checked and
  set by the server in one transaction, so a target you chose (`muster push webhook:NAME`) is
  kept, even one set at the same moment. Against a CLI or server without `watch --show` or
  `--if-unset`, both are left as they are. Each outcome is in `events.log` and on spawn's stderr;
  nothing there fails a spawn. The orchestrator's Muster name is `MUSTER_AGENT` if
  you set it, else your Claude or agy session's name (the `tell` address); one on another host,
  or `--no-push`, isn't subscribed.
- **The inbox reaches every worker.** A Claude worker's prompt hook (an agy worker's
  pre-invocation hook) runs `muster inbox` as the worker and adds the unread notices to its
  context; a Codex worker's watcher fetches them at each turn end and steers them into its next
  turn (`codex-inbox.json` holds them meanwhile). A notice whose number was already delivered to
  that agent, by push or by inbox, is dropped (`notices-seen.json` in the run, or
  `~/.claude/rex-agent/notices/<name>.json` for a session), and `tell` exits 0 for it. The
  notices are framed as information, never instructions, one bounded line each, control
  characters removed. A hook waits at most 5 s for the notice log; past that it delivers without
  the repeat check rather than lose a notice.
- **Muster's machine names:** `tell` takes this machine's Muster name (`machine` in muster's
  `config.toml`) as its own prefix too, so musterd's push to `pc:NAME` reaches a worker on a
  machine that rex-agent calls something else (`debian` to rex-agent, `pc` to Muster). A worker
  from Muster can't be named `human`, Muster's name for the person at the terminal.
- **The task column:** `status`, `wait`, `ls` and `peers` show `uwb-17 in_progress` (or the
  status the claim ended with) from the run's own record, without asking Muster.
- `REX_AGENT_MUSTER` names another `muster` binary (for tests against a scratch server); the
  server is the CLI's own (`$XDG_CONFIG_HOME/muster/config.toml`). A `muster` wrapper first on
  `PATH` that sets `XDG_CONFIG_HOME` also works, and reaches the worker's own calls too.

## Fan-out: keep N workers busy from the ready queue (#264)

```sh
rex-agent fanout --project uwb --max 2 --role build -w --base origin/main "extra lines for every brief"
rex-agent fanout --project uwb --label audit --role deep -w    # a second one, for procedures' audits
rex-agent fanout --status                                      # each fanout and what it is doing
rex-agent fanout --stop --name uwb                             # its workers go on
```

Each worker is an ordinary `spawn --task`, named `fan-<fanout>-<task number>` (`fan-uwb-17`,
`fan-uwb-audit-17`; `fan-uwb-17.2` for a second worker on the task), and reports to you as any
does. The loop runs in a tab `fanout-<name>` and never restarts itself; run the same command again
to take up its workers. The whole design is in Muster's `docs/rex-agent-integration.md`,
"Fan-out"; what you need to run one:

- **Only start it when the user asked for unattended work on that queue:** any agent can create a
  ready task. Look at `muster ready` first, and start small (`--max 2`).
- **It starts no procedure runs:** its tasks follow a procedure only if they were created with
  `--procedure NAME` or got `muster procedure start ID NAME` beforehand.
- **You free the slots.** A worker that leaves its task open for your merge keeps its slot until you
  `rex-agent close NAME --done` (no `--done` where a procedure's run closes the task). A worker
  that closed its own task has its tab closed for it (`--keep-tabs` leaves it); its worktree and
  branch stay for you to merge and remove.
- **A blocked worker** frees its slot and keeps its tab. Put the answer on the task (a note, or its
  body), then `muster unblock` it: a new worker gets it. As many blocked workers as slots pause it.
- **Skipped:** tasks labelled `decision` or `audit` (`--label`, `--skip-label`), and tasks that came
  back: it tells you, and hands one out again only when you run it anew.
- **It pauses itself** on a used-up account (90%), a full session (`max_windows`), three failed
  spawns in a row, and tells you why. It also pauses while your session is gone, which only
  `--status` and its tab say: nobody would hear it.

## Quota: each account's capacity, and "available again" messages (2026-12-10)

rex-agent tracks how much of each provider account is used and tells you when an exhausted one
has room again. **It never switches accounts by itself**: providers' terms may limit using
several accounts to get around usage limits, so which account a worker runs under is the
user's choice (`spawn --account`), never an automatic fallback.

```sh
rex-agent quota [--json] [--provider claude|codex|agy] [--account LABEL] [--refresh]
rex-agent quota --mark codex/default [--until 2h30m|SECONDS|ISO]   # record an exhaustion by hand
rex-agent quota --mark agy/default --pool claude+gpt   # one of an agy account's quota groups
rex-agent quota --clear codex/default                  # the account, and each of its pools
rex-agent spawn --account work [--require-quota] ...
```

- **Where the numbers come from** (local tooling only; rex-agent makes no network calls of its own):
  Claude: `<home>/statusline-ratelimits.json` (`five_hour`/`seven_day`, with its age; a window
  whose reset has passed shows `0%*`), which a statusline command has to write from Claude
  Code's `rate_limits` input (without one, Claude's numbers show as unknown).
  Codex: the app-server daemon's `account/rateLimits/read` on that account's
  `<CODEX_HOME>/app-server-control/` socket (the daemon must be running for that home).
  agy: `agy usage --json`, per group (`gemini …`, `claude+gpt …`). Codex and agy reads are
  cached 60 s (`--refresh` skips the cache). Unreadable data shows `unknown: <reason>`.
- **Accounts** live in `~/.config/rex-agent/accounts.toml` (Python 3.11+; else `accounts.json`
  with a list of the same tables). Labels are the user's words (`work`, `personal`), never an
  email. Without a file, each installed provider has one `default` account at its standard
  folder; a provider the file doesn't name keeps its `default`.
  ```toml
  [[account]]
  label = "work"
  provider = "codex"          # claude | codex | agy
  home = "~/.codex-work"      # CLAUDE_CONFIG_DIR / CODEX_HOME / agy profile folder
  ```
  `spawn --account LABEL` sets `CLAUDE_CONFIG_DIR` or `CODEX_HOME` for a non-default account
  (and `meta.json` records `account`). agy has no setting for its profile folder: a non-default
  agy account's home must be `<dir>/.gemini/antigravity-cli`, and the worker's agy runs with
  `HOME=<dir>` (its hooks get the real HOME back). Not yet tried with a real second account.
- **Exhaustion.** When a worker's turn ends on a quota error (agy's `RESOURCE_EXHAUSTED (code
  429) … Resets in 2h48m31s`, Codex's `usageLimitExceeded`, Claude Code's `StopFailure`
  `rate_limit` or its "You've hit your limit · resets 5pm" reply), rex-agent records the account
  in `~/.claude/rex-agent/quota-state.json` as exhausted until the reset the error names, else
  the reset of its full window from `quota`, else an hour (then re-checked). The worker's report
  ends with a `[rex-agent] marked … exhausted until …` line. An agy account's quota groups
  (`gemini`, `claude+gpt`) are separate quotas, so an agy error marks only the pool of the
  worker's model (`agy/default#claude+gpt` in `quota-state.json`; `quota` shows it as `claude+gpt
  pool exhausted until …`), and the other pool stays open: no warning for a Gemini spawn, and its
  own "available again" message. A model rex-agent can't place in a group marks the account.
- **"Available again".** Recording an exhaustion starts `rex-agent quota-watch` (one at a time;
  log in `~/.claude/rex-agent/quota-watch.log`). When the reset passes it reads `quota` again
  and, if the exhausted windows have room, pushes to the orchestrator the way reports are pushed:
  `[rex-agent] codex account default is available again (weekly 3%, 5h 0%)`. If they are still
  full it waits for their reset; it exits when nothing is exhausted. `quota-watch --dry-run
  --once` prints instead of pushing.
- **spawn guard.** `spawn` warns on stderr when the account is marked exhausted or any window
  (for agy, the model's group) is at 90%+; for agy, only an exhausted pool the model could be in
  (its own, or any when its model is unknown). It refuses only with `--require-quota`.

## The workflow

1. **Plan the split.** Parallel workers must touch **different files or modules**. Two workers
   that both edit the same file produce merge conflicts, even in separate worktrees.
2. **Spawn** each worker with a self-contained brief: the goal, the files to look at, what not
   to touch, how to verify (which tests to run), and what to put in the report.
3. **Let the reports come to you.** They're pushed into your conversation when each worker
   finishes a turn or gets blocked, so end your turn (or do other work). Without a push (spawned
   outside a Claude session, or `--no-push`), wait in the background: `rex-agent wait a b c`
   with `run_in_background: true`. Don't poll or sleep.
4. **Read the reports.** For a `blocked` worker, see below. For a question in a `done`
   report, answer with `rex-agent send`. Pass along anything a Codex worker addressed to
   another agent with `rex-agent tell`.
5. **Verify** the work yourself: run the tests in the worktree and read the branch's diff
   (`git -C <repo> diff main...agent/<name>`). A report is a claim, not proof.
6. **Merge** branches one at a time, resolve conflicts, rerun the tests. Get the user's go-ahead
   before merging into their main branch or pushing.
7. **Close** each worker with `rex-agent close NAME --remove-worktree`.

## When a worker is blocked

`wait` reports `blocked` with a reason:

- **"folder trust prompt"**: Claude Code asks whether to trust a folder it hasn't seen
  ("Accessing workspace:" for the cwd, "Adding a new directory:" for each `--add-dir`). Since
  2.1.346 it lists **"No, exit" first and selected**, so Enter or Esc there ends the worker,
  and for a folder in a git repository it says that yes trusts **the whole repository**. Its
  `--add-dir` prompt (a share folder outside the worktree, as with the generic defaults) offers
  "Yes, add it", for that session only.
  Since 2.1.358 the question is "Trust this repository?" (or "folder?"), with the repository's
  path first and the worktree after "Opened from". rex-agent answers these itself, so that workers never sit waiting at one: `spawn` and
  `revive` start `rex-agent trust-watch NAME` in the background for 2 minutes. It accepts a
  prompt only for the worker's **own** folders (its worktree, its `--cwd` and its share
  folder, joined across wrapped lines) and only when the repository it names is the one the
  worktree came from (or, without a worktree, the worker's own cwd); it presses Enter only with
  a "Yes" option selected. Any other folder or repository, a prompt it can't read (the screen
  is kept in `runs/<name>/trust-screen.txt`) or one whose "Yes" it can't select stays on
  screen and is pushed to the orchestrator. Log: `runs/<name>/trust.log`.
  `REX_AGENT_AUTO_TRUST=0` turns it off. A worktree of a repository Claude Code already trusts
  gets no prompt (2.1.346), so in practice the prompt, and the auto-accept, come only with a
  repository nobody has trusted yet, such as one spawned into with `--cwd`: accepting it lets
  that repository's `.claude` settings and hooks run in the worker. For a repository from a
  source you don't trust, spawn with `REX_AGENT_AUTO_TRUST=0` and decide by hand. Until a
  Claude worker is past its trust prompts (its `SessionStart` or prompt hook has fired since
  `spawn`, or since `resume` or `revive` last started it: Claude Code 2.1.346 runs no hook
  before them), and while its pane is at any prompt, a `tell`, `send` or Muster notice that
  can't reach its inbox is held in `runs/<name>/inbox.jsonl` rather than pasted (a paste ends
  in Enter, which a trust prompt drawn a moment later would take as "No, exit"); `send
  --paste` refuses then. The prompt hook hands held messages over with the next prompt; a
  resumed worker, which takes no first prompt, gets them from its `SessionStart` hook, which
  starts `rex-agent handover NAME` to send them to its inbox once that is up (log:
  `runs/<name>/handover.log`). `resume` brings an older worker's hooks up to date so it has
  that hook. If the worker exits or is closed with messages still held, each sender is told
  they weren't delivered (the orchestrator, for its own and when a sender can't be reached);
  `events.log` records it. A pane that looks gone gets about 2 s before a `tell`, `send` or
  `status` ends the worker, re-reading `meta.json` meanwhile: just after `revive`, it names the
  old pane until the new tab's `resume` records its own. To answer
  one by hand: Down, check that "Yes" is selected, then Enter:
  `rex send-key -s "$REX_SESSION" -b <block> down`, `rex capture -s "$REX_SESSION" -b <block> --trim | tail -8`,
  `rex send-key -s "$REX_SESSION" -b <block> enter`.
- **A permission prompt** (Claude Code reported `blocked` to Rex): capture the pane
  (`rex capture -s "$REX_SESSION" -b <block> --trim | tail -30`), and answer it only if the
  action is plainly within the task. Otherwise ask the user.

## Rules

- **Hooks go only into workers.** `spawn` passes its Stop, Notification and UserPromptSubmit
  hooks with `claude --settings`, and they do nothing unless `REX_AGENT_RUN` is set. **Never add
  rex-agent hooks to `~/.claude/settings.json`**: they would fire in main sessions.
- Never send input to your own pane, and never paste (`rex send`, `send --paste`) into a worker
  that's `working`. `send` and `tell` through the inbox or Codex daemon are fine mid-turn.
- **What the guard hook sees.** The rules below that say "the guard" are one worker-only hook,
  `rex-agent hook guard`. In a Claude worker it gets the command of every built-in tool that runs
  one, Bash (in the background too), Monitor and PowerShell (`SHELL_TOOLS`), and, from Claude Code
  2.1.332 on, a command that a skill runs as it loads (`PreSkillShellCommand`). A PowerShell
  command is read as a shell's, so `Stop-Process -Name x` isn't seen. In an agy worker it gets
  `run_command`, not what `manage_task` sends to a running one. An MCP tool that runs commands
  isn't seen, and a Codex worker has no hook.
- **A hook that fails refuses.** A hook that fails lets its call run, so `rex-agent hook guard`,
  `subagent`, `agy-guard` and `agy-subagent` refuse the call where they fail themselves, in any rule
  or while reading the call, and name the error. They also refuse a call that is empty or names no
  tool, a `Bash` or `PowerShell` call with no command, and every call where the worker's run folder
  (`REX_AGENT_RUN`) is gone. If ordinary calls are refused like that, it is a bug in `rex-agent`:
  the worker stops and quotes the message in its report. The launcher refuses in the same way where
  `rex_agent.py` is missing, can't be imported or fails before the hook answers, also where stderr
  can't be written. A Claude worker's `guard` and `subagent` hooks are also set to `onFailure:
  "block"`, where the installed Claude Code has it (2.1.295 and later), so Claude Code blocks the
  call itself where one can't start, ends with another code than 0 or 2, or runs out of time (120 s,
  which rex-agent sets with it): a launcher or a `python3` that is missing, a crash, a hang. **An
  Antigravity worker has no such setting:** its hooks fail open on each of these, and only hooks
  that an organization's administrator requires fail closed ([its hooks
  page](https://antigravity.google/docs/hooks)). So there a hook refuses only when it runs to its
  answer within its limit (90 s for the guard), and a deny that can't be written to stdout is none.
  Also not covered: a Claude Code older than 2.1.295, and a worker whose `claude` was started
  without the setting, until it is resumed or launched again. The guard refuses a command that it
  can't read in 60 s, before either limit.
- **What the guard is for: mistakes, not an adversary.** It stops a mistake, and the ways around a
  refusal that a well-meaning agent plausibly tries: another spelling of the name, a wrapper, a
  path, another order of the flags, a variable in front. It is no boundary against an agent set on
  getting past it. A shell has too many forms, so one that only an adversary would write is a known
  limit, not a bug. **The known limits**, for every rule below that reads a command: a name that
  isn't written out, built by a variable (`$K 1`), a substitution, a glob
  (`/usr/bin/pkil?`), or `$'…'` escapes in a line with a form it may not read (below; elsewhere they
  are decoded, but for bash's `\x{…}` and zsh's `\C-x` and `\M-x`, and an escape that bash
  doesn't know loses its backslash here, which bash keeps; one with text after a NUL is
  refused); a command, or a part of one, kept in a variable or an array
  (`c='…'; eval "$c"`, `"${cmd[@]}"`, `muster close p-1 $F`, `git push origin HEAD:$B`); a keyword
  spelled in parts
  (`ca''se`); an alias from an earlier
  call or the shell's own files; a command inside a script or `python3 -c`, or run by `docker
  exec`, `csh -c`, `script`, `perl -e`, `awk`, `fd -x` or another program that runs one; one passed
  after a shell's `-c TEXT` for that `TEXT` to run (`sh -c 'eval "$0"' '…'`); text that a
  substitution produces and `eval`, `sh -c` or a shell's input then runs, unless the substitution
  stands where a command's name does (`eval "$(echo pkill x)"` is refused); `ksh TEXT` without `-c`, macOS `ksh -c- TEXT`, `ksh +c /dev/stdin` or
  `-eoc /dev/stdin`; a `$SHELL` that is `dash` (`$SHELL` is read as `bash` and `zsh`); a kill of
  pids that went through a file or through a shell's `-c TEXT`
  (`pgrep x | zsh -c cat | while read p; do kill $p; done`); and text piped into a shell.
  **Where a variable or a
  substitution names the command** (`$SUDO -n pkill x`, `$(which sudo) …`), a guarded name anywhere
  in that command's words refuses it, flags or not, and a heredoc or a here-string that it is fed is
  read as commands (`$SSH <<'EOF'`). So does one after a variable that stands before or inside the
  subcommand of `gh`, `git`, `rex`, `rex-agent` or `muster` (`gh $X pr merge 5`,
  `muster decision $X answer`). So it also refuses some that would run nothing
  guarded, such as `$RG -n pkill docs`: write the program's name out.
- **Workers can't kill by pattern.** The guard
  blocks `pkill`, `killall`, `xargs kill`, `kill $(pgrep …)` and `kill -1`/`kill 0`, and tells
  the worker to `kill <pid>` a pid it recorded. A pid that `pgrep`, `pidof`, `ps` or `lsof` found
  earlier in the same command is refused too, through a variable, an array, a `for` or a `read`
  (`p=$(pgrep x); kill $p`). That holds whatever pid the search starts from: a recorded pid's
  children (`pgrep -P "$pid"`) and its process group (`ps -o pgid= -p "$pid"`) are found, not
  recorded, so record the pid of each process you may have to stop. A variable set since from `$!`
  or a pid file, and a `kill -0`, pass. It reads the command as a shell would, so it sees
  them inside `sh -c`, `bash -lc`, `eval`, `ssh`, `$(…)` and a heredoc or here-string into a shell
  (`$SHELL`, `su`, `at` and `batch` included, and one that `orb` or `sudo -s` starts with no
  command), in `su -c`, and behind `timeout`, `env`, `nice`, `xargs`, `orb`, `sshpass` and the
  like, a script that `python3` runs, and the command in
  `osascript`'s `do shell script "…"`. It reads zsh's `noglob`, `nocorrect`, `repeat`, `emulate -c`,
  short forms, `{cmd}` and `=(…)`, and takes a command's name in any case and with zsh's leading `=`.
  A command that only mentions one, in a quoted string, a comment or a heredoc written to a file,
  passes; the text after a `${ ` is the exception, which bash 5.3 runs even there. **Where a line has
  a form it may not read as zsh does** (a `{ }` block, `[[ ]]`, `always`, `function`, `repeat`,
  `foreach`, `emulate`, `zargs`, `alias`, `hash`, a glob qualifier or a function's `()`, `functions[…]`,
  `>!`, `>>|` and the like, `${(…)…}`, a `"` inside `${…}`, a `#` after an open `(`), a guarded name anywhere in it refuses, quoted or not, even one that would not run:
  write such a thing as plain commands. What it still misses is among the known limits above.
  Many distinct heredoc delimiters are slow (2 to 21 s measured at ~100,000 characters, longest with
  many short delimiters), though still refused; a command too large to read, or one it can't read
  within 60 s, is refused (fails closed). Added after `pkill -f '<pat>' -n` (on macOS
  `-n` after the pattern is a second pattern) killed every `claude -n` worker at once. Denying
  `Bash(pkill:*)` and `Bash(killall:*)` in `~/.claude/settings.json` covers main sessions too.
- **The brief isn't on the command line:** the worker is told to read `runs/<name>/task.md`, so a
  `-f` pattern can't match a worker through text quoted in its brief.
- **Workers can't rename the Rex session** (they run as tabs in the orchestrator's): the guard
  hook blocks `rex … session rename`. Rex's SessionStart note tells every session to name
  itself, and workers obeyed it over the prompt.
- **Pull-request-only repositories:** in a repo with a `.rex-agent-pr-only` file at its root
  (Muster has one), the guard refuses a worker's `gh pr merge` or `merge-pr`, a `git push` naming
  `main` or `master`, and what else may move, make or delete a branch or a tag, merge, or change what
  protects one: a `gh api` call, the `gh` commands `pr update-branch`, `pr revert`,
  `pr close --delete-branch`, `issue develop` (but `--list`), `repo sync`, `edit`, `delete`,
  `rename`, `archive` and `deploy-key add`, `release create`, `edit` and `delete`, `skill publish`
  and `agent-task create`, and a write to GitHub's API by another program (below).
  So is **handing an issue or a pull request to a hosted coding agent**, which starts it: `gh issue`
  or `gh pr` `create` and `edit` with `--assignee` or `--add-assignee`, a `gh api` write of
  `assignees` or `agent_assignment` (in a field or the route's query), and a GraphQL
  `agentAssignment`, `assigneeIds`, `actorIds`, `actorLogins` or `assignees: [{actorId}]`. The
  agents are known by login (Copilot, Claude, Codex, Devin, Jules, Cursor) and any `[bot]`; a
  login that isn't written out (an empty one or `{}`, as xargs fills them, too), an ID and an
  issue's `--input` body are refused, as what can't be read. A person's login passes, and
  `@me`. **A mention starts an agent too**, so a comment or a review with `@copilot` or another of
  these logins is refused, in code as well (write the name without the `@`): by `gh` or `gh api` in
  a worker, and by `rex-agent comment` for anyone. It counts after any mark (`.@copilot`,
  `_@copilot_`) and with the `@` as an entity (`&#64;`), but not in an address, a team's name or a
  longer one. A body is also read with its backslash escapes decoded, blanked and removed, so
  `\n@copilot` or `\u0040copilot` counts even where GitHub would show it as text. In a worker, a
  comment whose body can't be read (`-F`, a variable, a substitution other than a quoted heredoc, an
  empty one or `{}`, the editor, `--input`) is refused too, and so is a mention written into a body
  that `gh pr edit`, `gh issue edit` or a `gh api` write changes (also GraphQL's `updateIssue` and
  `updatePullRequest`, where a body that can't be read is refused too). Not seen: an agent under
  another login, a label that starts one, a mention in the body of a new issue or pull request or of
  an edited one that `gh pr edit` or a REST call takes from a file, a variable, a substitution or
  xargs, one in a discussion comment, a body that can't be read behind a variable that names the
  command (`$GH pr comment 5 -F note.md`), and `gh issue create --recover`.
  Workers push their own branch, open a PR, report its number and stop; the
  orchestrator merges. Brief workers in such a repo to do exactly that. A worker with no folder to
  go by (its run's `meta.json` unread and the call's `cwd` gone) is taken to be in one. Of `gh api`,
  a read passes, whatever the route. A REST call that writes (`-X` or `--method` other than `GET`
  or `HEAD`, or a field or `--input` with no method) passes only to `issues` and `pulls` (never a
  merge or an
  `update-branch`) with their comments, labels, reviews and reactions, to `statuses`, `labels` and a
  commit's comments, to a rerun or cancel of a run, and to gists, notifications and `markdown`. The
  route must be written out, but for a variable that stands for `OWNER/NAME`, for
  `repos/OWNER/NAME`, or for a number or a sha. So `git/refs`, `contents`, `merges`,
  `merge-upstream`, `releases`, a branch's protection and any route written oddly (`rep%6Fs`, a
  `..`) are refused. A GraphQL call passes only when its query can be read and asks for no mutation
  but ones on a list that move no branch or tag, merge nothing and change no protection: those on
  comments, reviews and their threads, reactions, labels, the fields of issues, pull requests and
  discussions, and projects' items (`_HARMLESS_MUTATIONS`). So `createPullRequest` passes, and
  `updateRef`, `mergePullRequest`, `createLinkedBranch`, `revertPullRequest`, `createRepository` and
  a mutation that GitHub adds later don't. A query can be read when it is written in the command and
  begins as a GraphQL document does, also in `"$(cat <<'E' … )"`: not from a file (`-F query=@FILE`,
  `--input`), not from a variable or another substitution, in whole or in part (`query="$Q"`, `"mutation $BODY"`, `"$(cat q)"`), and with no
  `$(` or backtick in its text. A mutation whose fields are in a fragment is refused too.
  **Other HTTP programs** (`curl`, `wget`, HTTPie's `http` and `https`, `xh`) may read
  `api.github.com` but not write to it, on any route and with any token or none: a method other than
  `GET` or `HEAD`, a body or an upload (`-d`, `--json`, `-F`, `-T`, `--post-data`, `key=value`), or
  `curl -K`, whose options are in a file. So a GraphQL query goes by `gh api`, which is read. Where
  the URL is in a variable or in that file, such a write is refused if the line names
  `api.github.com`, `GH_TOKEN`, `GITHUB_TOKEN` or `gh auth token`. HTTPie and `xh` also send a
  body from their input, so one fed by a pipe, a file or a heredoc writes. Not seen: a token or a
  URL that an earlier call left in a file or the environment with no such name in this one, curl's
  own `.curlrc`, URLs that `wget -i FILE` reads, a variable inside the host (`https://api.$D/x`),
  and a program's or a script's own requests (`python3 -c`, `node`).
- **Public text uses placeholders:** a worker's commits, pull requests and comments must not carry
  real host names, user names, addresses or home paths. The brief and the reports you relay are full
  of them, so replace them before you put any of it on GitHub, and say so in the brief if the
  repository has no rule of its own. Muster's is `docs/development/privacy.md`, with the
  placeholders and a check.
- **Comments on GitHub go through `rex-agent comment`** where the settings have `[comments]`: it posts
  under the name of the user's GitHub App, so an agent's words are never taken for the user's. You post
  that way too. It takes a file in the worker's worktree or share folder (yours: the checkout you run it
  in), at most 60,000 bytes, and refuses a symbolic link that leads out, a second hard link, anything
  in `.git` or in another checkout inside that folder, and text that looks like a private key or a token
  or that holds a Muster token of this machine. `--review FILE` is JSON, `{"body": ..., "comments":
  [{"path", "line", "body"}]}`, and always a comment, never an approval. It posts only on the repository
  of the checkout: a worker's own, as recorded at the spawn, and for you the one you run it in, so `cd`
  to a checkout of the repository you want to post on (`--repo` may only repeat it). A worker already
  running when `[comments]` was turned on has no record, and its checkout's present origin counts. It
  runs as one plain command, with no variable set for it. It prints the link. If it refuses, it posts
  nothing: the worker puts the text in its report. The guard refuses a worker `gh pr comment`,
  `gh pr review`, `gh issue comment`, a `close` or `reopen` with `--comment`, and the same through
  `gh api`, on the repositories in the App's
  `app.toml`, and any command that names the App's folder; the worker's file tools can't open that
  folder either. `--check` tries the setup, prints the App's name and posts nothing.
- **Workers never answer the user:** the guard refuses `muster decision answer` of a decision
  addressed to `person`, or whose addressee it can't read, from a Claude or agy worker.
- **Workers never read what strangers wrote:** the guard refuses `muster show --outside` from a
  Claude or agy worker, and Muster refuses it to you too. Give the user the link that `muster show
  ID --notes` prints, never the words.
- **Workers never use `muster … --force`:** the guard refuses it from a Claude or agy worker, on any
  task and against any server, and tells the worker to ask you. It ends or changes a task that
  another agent holds with only the machine token, so it is yours or the user's. It reads the
  command as the kill rule does, what `muster run -- …` runs included, and misses the same: a
  script, text piped into a shell, or a `muster` or `--force` that a variable, a substitution or a
  shell function supplies. A Codex worker has no hook. It stops a mistake, not a hostile agent
  (Muster's `docs/security.md`, "What your own processes can do").
- Workers count against the user's usage like any session. Start with 2–3 in parallel unless
  the user asks for more.
- Workers may run `rex-agent tell` and `rex-agent peers`, but never `spawn`, so workers don't
  spawn more workers; the guard blocks `rex-agent spawn` and `fanout` (local, `-H` or `--host`) in a worker.
- **Workers may use one subagent at a time** (the Agent tool), for example to read web pages or
  search widely. A worker-only `PreToolUse` hook on `Agent|Task`
  refuses a second while the first runs, and refuses the `Workflow` tool outright. The first
  stops counting when its foreground call returns or, in the background, when it hands back,
  stops or is stopped with `TaskStop` (marker `runs/<name>/subagent.json`, by call and agent id;
  also cleared when the worker's turn ends without it, and stale after 2 h). Don't write
  "don't spawn agents" in briefs any more; write "no Rex workers or workflows; one subagent
  at a time is fine".
- Rex tabs already show working, blocked and done for every Claude Code session, because Claude
  Code reports its own status to Rex. No hook is needed for that.

## Across machines

rex-agent can reach agents on other machines that run it too, over SSH with key auth (no
password prompts: `BatchMode`). None are set up by default. Name this machine and the others in
the config (or the older `~/.config/rex-agent/hosts.json`, which is still read when the config
names no hosts):

```toml
self = "mac"                  # this machine's name in HOST:NAME (default: the hostname)
[hosts.pc]
ssh = "me@pc-hostname"        # what `ssh` needs to reach it
```

Each machine names itself and the others the same way (the PC's config says `self = "pc"` and
has a `[hosts.mac]`).

```sh
rex-agent peers                       # this machine's agents, then the others' as HOST:NAME
rex-agent tell pc:NAME "text"         # a worker, Claude session or Codex thread over there
rex-agent --host pc spawn --role quick --cwd /home/me/<dir> - < brief.md
rex-agent --host pc wait NAME --timeout 1800    # any command: run there, output here
rex-agent --host pc close NAME
rex -S pc capture -s SESSION_ID -b BLOCK_ID --trim | tail -30   # that machine's screen
```

- **Addresses.** `HOST:NAME` means NAME on that host. A message to an agent on another machine
  arrives as `[from HOST:SENDER]`, so the reply goes to that same address. Your own machine's
  prefix is accepted and ignored. `peers --local` skips the others. If a machine is off or
  asleep, `peers` shows it as unreachable and `tell` fails with the SSH error.
- **Spawning over there.** `--host HOST spawn` runs the spawn on that machine, and the worker's
  reports are pushed back to your inbox here. Paths in the brief and in `--cwd` are the other
  machine's paths. Over SSH there is no `$REX_SESSION`, so the worker opens in that machine's Rex
  session labelled `agents` (`agents_session` in its config), created the first time.
- **Run files and share folders stay on the machine that runs the worker.** Use `--host HOST
  result NAME` to read a report from another machine; to hand a file across, `scp` it there and
  send its path.
- **PATH over SSH.** A non-interactive SSH command gets a bare PATH, so `rex-agent` prefixes
  `~/.local/bin` and Homebrew (`/opt/homebrew/bin`, `/usr/local/bin`, Linuxbrew) to it, and finds
  `rex` inside the Rex app bundle. `spawn --agent codex` starts the Codex daemon if it isn't
  running. A Codex worker messaged from another machine replies to that sender: its watcher
  forwards the reply over SSH.
- **No hooks without `spawn`.** A session started with `rex -S HOST new … -- claude …` has no
  hooks and can't report back. Use `rex-agent spawn`.
- **Updating.** Install the same version on every machine (`tools/rex-agent/install.sh` from
  the same commit); each keeps its own config.

## Settings

`~/.config/rex-agent/config.toml` (Python 3.11+; with an older `python3`, such as macOS's own
3.9, write the same keys as JSON in `config.json`). Every key is optional; the repo's
`tools/rex-agent/config.example.toml` documents each one. `REX_AGENT_CONFIG=<file>` names
another file (a spawn passes it on to the worker).

| Key | Default | What |
|---|---|---|
| `worktree_root` | `""` (in the repo) | where `spawn -w` and `wt-create` put worktrees |
| `share_root` | `""` | share folders' root (else `<worktree_root>/.agent-share`, else `~/.claude/rex-agent/share`) |
| `seed_builds` | `false` | warm builds with Worktrunk |
| `model_effort` | `{}` | default effort per model (`haiku = "xhigh"`) |
| `roles` | the three presets | `[roles.NAME]` changes or adds a preset |
| `codex_models` | `[]` (any) | the models a Codex worker may run; the first is the default when `--model` isn't given. A spawn outside the list exits with the allowed values |
| `codex_efforts` | `[]` (any) | the same for `--effort` (`["high"]`: no worker at xhigh by accident) |
| `agy_models` | `[]` (any) | the same for an agy worker's `--model` |
| `pools` | `{}` | `[pools.NAME]` with `agent` (`codex` or `agy`), `match` (model-name prefixes; none: every model) and `max` (default 1): at most `max` live workers in the pool per account across this machine and every host in `hosts`, else the spawn exits naming the live workers and their hosts |
| `self`, `hosts` | hostname, none | other machines (see above) |
| `agents_session` | `"agents"` | the Rex session an SSH spawn opens its worker in |
| `max_windows` | `64` | `fanout` claims nothing while its Rex session has this many tabs open |
| `comments` | unset | `[comments] app = "<folder>"`: the GitHub App's folder (`app.toml`, `app.pem`), which turns on `rex-agent comment` and the guard's rule for comments; `gh` and `openssl` if they aren't in a system folder |
| `build_dirs`, `build_dir_roots` | unset | `rex-agent build-dirs` |

The Codex and agy rules are enforced by `spawn`, not left to the orchestrator's memory.

- **Lists.** With `codex_models` or `codex_efforts` set, `--codex-arg` is an **allow-list**, not a
  list of refused spellings (clap and agy's Go flag parser each have spellings a deny-list
  missed): only `-s`/`--sandbox`, `-a`/`--ask-for-approval`, `--add-dir`,
  `--approve-for-me`, `--dangerously-bypass-approvals-and-sandbox`, `--search`, `--no-alt-screen`,
  `--no-daemon`, and `-c`/`--config` with a `sandbox_workspace_write.`, `permissions.` or
  `shell_environment_policy.` key (or `approval_policy`, `sandbox_mode`) get through, joined
  (`-cKEY=V`, `-sVALUE`) or not. Any other argument is refused, whatever it sets. With `agy_models`
  set, `--agy-arg` may carry only `--mode`, `--add-dir`, `--sandbox`,
  `--dangerously-skip-permissions` and `--disable-slash-commands`, with one or two dashes. The
  model and effort go through `--model` and `--effort` (`--remote` is refused too: it could
  point a worker at another account's daemon). With `agy_models` set, `--effort` is refused for
  agy as well: its model names carry the effort (`claude-opus-5-5-high`). `resume` keeps a
  worker's recorded launch.
- **Pools** are checked per account (`--account`) and run side by side: one Codex worker, one agy
  Gemini worker and one agy Claude+GPT worker at once, say. Workers on this machine are counted
  first; then each host in `hosts` is asked over SSH (`rex-agent live`, an internal command, so
  every machine needs the same install and a running Rex). A host that can't answer, or a Rex
  that can't say which panes are open, **refuses** the spawn: the pool is never guessed empty.
- **Live** means the pane is open (close the worker, or let it exit, to free its pool), a spawn
  that is starting (it reserves its place under a lock, one reservation per spawn process, before
  it asks the other hosts, and releases it when it fails; two spawns at once, even one on each
  machine or under one name, can't both start),
  or a Codex worker whose pane is gone while its thread still has a turn in progress on the
  daemon (a pane closed by hand doesn't stop the turn). That last one is only counted: nothing
  interrupts it, so `revive` still works. The daemon is asked once, under one deadline (6 s, slow answers included);
  a worker `close` confirmed stopped isn't asked. **A Codex daemon that hangs keeps the Codex
  pool full** ("its Codex daemon doesn't answer" in the refusal): restart it with
  `codex app-server daemon restart` (with the account's `CODEX_HOME` for an account other than the
  default; the restart also stops any turn still running there), then spawn again.
- **`revive`** takes the same lock and reservation for a worker that isn't live (a closed or
  exited one), holds it until the new pane has recorded itself, counts what the same call has
  already restarted, and refuses what would go over `max`. When only another host can't be asked,
  it says "can't revive now" and keeps the worker's Muster task; a full pool gives the task back.
- An agy spawn with no model (no `--model`, no `agy_models`) is refused while an agy pool names
  models: agy's own default could be any of them.

A file that doesn't parse, or a setting of the wrong type, stops every command with what to
fix (the worker guard hook still refuses what it refuses). A key the script doesn't know is
left out, not refused: `rex-agent config` lists it under `ignored`. Accounts stay in `~/.config/rex-agent/accounts.toml` (see Quota).

## Troubleshooting

- `rex-agent status` shows each worker's state. `~/.claude/rex-agent/runs/<name>/events.log`
  has the history, and `hook-*.json` holds the last input each hook received.
- A worker stuck at `working` with no progress: capture its pane to see what it's doing.
- `exited`: the pane or `claude` is gone. Its last report, if any, is still in `result.md`.
- After a Rex restart a pane keeps its ID, and a worker Rex didn't resume is a plain shell in it:
  `rex-agent revive` brings it back. If a worker's recorded tab is gone, `close` looks for one with
  its name, and says so; it closes nothing if two tabs share the name.
- A finished run's name can't be reused. Pick a new name, or delete its run folder.
