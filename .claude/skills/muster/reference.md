# Muster CLI reference

A summary of what an agent uses most, checked against `muster --help` (CLI 0.2.0) and the docs
on 2026-12-14. [CLI and API](https://github.com/aacruzgon/muster/blob/main/docs/cli-and-api.md#commands) is the full reference;
`muster <command> --help` is the installed CLI's own.

## Who you are, which project, which token

Every command takes `--json` and `--agent NAME`. `--project P` is also available; `import`
of a Muster export refuses it, since the file names its projects
([CLI and API](https://github.com/aacruzgon/muster/blob/main/docs/cli-and-api.md#commands)).

- **Agent:** `<machine>:<name>`. The machine comes from `~/.config/muster/config.toml`
  (`$XDG_CONFIG_HOME/muster/config.toml` if that is set); the name from `--agent`, then
  `MUSTER_AGENT`. With neither you are `<machine>:human`: a person at the terminal.
- **Project:** `--project`, then the current repository's mapping (by its `origin` remote, then
  its path), then `MUSTER_PROJECT`. A command that needs a project and finds none fails; it never
  guesses. `ready`, `list`, plain `search` and `claim` with no id span every project when none is found.
- **Claim token:** `--token`, then `MUSTER_TOKEN`, but `MUSTER_TOKEN` only for the task
  `MUSTER_TASK` names. So a worker that closes or blocks *another* task (a duplicate it found)
  gets that task's own answer, not exit 4. `--force` ignores the environment's token, and
  `--force` with `--token` is refused (exit 1).
- **Token on a descriptor:** `renew`, `release`, `close` and `block` also take `--token-fd N`
  (the read end of a pipe the token was written into) or `--token-socket M` (the CLI's end of
  a Unix socket pair: it sends back a socket of its own, and the caller writes the token into
  it only after checking its peer is the child). Either keeps the token out of the command line
  and the environment; each descriptor serves one call. The three token flags exclude each
  other and `--force`, and win over `MUSTER_TOKEN`. A descriptor that isn't open or gives no
  claim token is exit 1, with no fall back. On Linux the CLI makes itself non-dumpable before
  it reads, but a process of the same user that gets in between its `exec` and that call keeps
  what it took. `--token-socket` closes the descriptor-copy path, which `--token-fd` leaves
  open; neither stops a process that opened the CLI's memory or attached to it then (any
  process of the user under `ptrace_scope` 0, only an ancestor under 1)
  ([CLI and API](https://github.com/aacruzgon/muster/blob/main/docs/cli-and-api.md#commands)).
- **A claim's token on a socket:** `muster claim [ID] --token-socket M` keeps a new claim's
  token off standard output, which another process of the user can read through
  `/proc/<pid>/fd/1` when it is a pipe. The CLI hides itself and hands over its socket as above
  before it connects to the server; the caller checks the peer and writes one newline into the
  socket to say it took it; only then is the claim made, and the token is written there, one
  line, never on stdout, which shows `<on socket>` in its place (`--json`: in `token`). A socket
  that can't be used, or no newline within 30 seconds, is exit 1 with nothing claimed. A token
  that can't be delivered once claimed is exit 1, never printed, and a new claim is released.
  The same window is left: a process that opened the CLI's memory or attached to it before it
  hid itself can read the token from memory.

- **The connection:** requests to a server on another machine go through a background
  `muster helper`, which the first command starts and which exits after 10 minutes unused. It
  only saves time: output and exit codes are the same without it, and a command that can't use
  it goes directly. When its connection has died unnoticed and the server is gone too, exit 6
  comes after 5 seconds, not 3. Leave it running. `MUSTER_HELPER=off` turns it off
  ([CLI and API](https://github.com/aacruzgon/muster/blob/main/docs/cli-and-api.md#the-connection-helper)).

## Commands

Reads:

| Command | Does |
| --- | --- |
| `muster ready [--label L] [--limit 20]` | Ready tasks by priority, then age; never epics |
| `muster show ID [--notes] [--events]` | One task, with its links, claim, notes and history |
| `muster show ID --notes --outside` | The text of what people from outside wrote on the pull request: only for the user, in their own shell. Agents get its link and its length, and are refused this |
| `muster show ID --brief` | The Markdown brief a worker is started with (not with `--json`) |
| `muster list [--status S] [--mine] [--label L] [--limit N] [--after ID]` | Tasks by status: `open`, `in_progress`, `blocked`, `closed`, in id order; every page unless `--limit` or `--after` asks for one, which then ends `more: --after ID` (JSON `next`) |
| `muster graph ID [--depth 3]` | What blocks the task and what it blocks, with its parent and children, as a tree. JSON has `truncated: true` if the server omitted edges at its size limit |
| `muster search TEXT [--limit 20]` | Full-text search; every word must appear somewhere in the task or its notes |
| `muster search --similar TITLE [--limit 20]` | Find similar titles, including closed tasks. Needs a project and a search index. Returns at most 50 hits |
| `muster status` / `muster doctor` | Reachability and versions / health checks |
| `muster schema NAME` | The JSON Schema of a command's `--json` output (`muster schema problem` for errors) |
| `muster procedure list [--runs [--step S]]` / `show NAME` | The project's procedures, or its live runs / one procedure's steps and the evidence each needs |
| `muster procedure gate ID STEP` | Exit 0 if you could pass STEP of the task's run now, every earlier step passed for its current head; exit 1 with the reason |

The holder's writes (token from the environment, `--token`, `--token-fd` or `--token-socket`):

| Command | Does |
| --- | --- |
| `muster claim [ID] [--lease 15m] [--token-socket M]` | Claim the task, or the top ready one; prints the token (`--json`: `ClaimResponse`, token in `token`), or with `--token-socket` writes it to a socket and prints `<on socket>` |
| `muster renew ID [--lease 15m]` | Extend the lease (never to before its current end), or revive an expired one if nobody took the task since |
| `muster note ID [--kind progress\|finding\|question\|report]` | Add a note from stdin (anyone may note any task) |
| `muster release ID [--note - [--note-kind K]]` | Give the task back to ready |
| `muster close ID [--outcome done\|wontfix\|duplicate\|superseded] [--report -]` | Close it |
| `muster block ID --on person\|task\|external --reason TEXT` | Block it on something Muster can't see; the claim ends |
| `muster step pass ID STEP [--evidence K=V]... [--report -]` | Pass the step the run is at: a `work` step with your claim, an audit's verdict with the audit task's (sent by itself while `MUSTER_TASK` names that audit) |
| `muster step fail ID STEP --reason TEXT` | Fail it: the run goes back to an earlier step |
| `muster step head ID --head SHA` | Report a new head; sent with a claim, it names you an author of it |

Everyone else's writes:

| Command | Does |
| --- | --- |
| `muster create TITLE [--body -] [--kind K] [-p 0..4] [--label L] [--acceptance A] [--file F] [--blocks ID] [--parent ID]` | A new task (`-p` 0 is urgent, 2 the default). Similar titles are warned about on stderr or included as `similar` in `--json` |
| `muster edit ID [--title T] [--body -] [-p N] [--label +L/-L] [--force]` | Change fields; exit 3 while another agent holds it, unless `--force` |
| `muster link A blocks\|parent_of\|relates_to\|duplicates B` / `unlink` | Add or remove an edge; cycles are refused |
| `muster close ID --force [--outcome O] --report -` | Close a task another agent holds or nobody holds |
| `muster close ID --duplicate-of OTHER [--force]` | Link a task to the one it duplicates and close it as `duplicate`, in one step |
| `muster block ID --force --on person --reason TEXT` | Take a task back from its holder (then `unblock`) |
| `muster unblock ID` / `reopen ID --why TEXT` / `defer ID --until DATE` (`--clear`) | Back to open / reopen a closed task / hide an open task from ready until a date |
| `muster create ... --procedure NAME --evidence K=V` / `muster procedure start ID NAME --evidence K=V` | Create a task that follows a procedure / start a run on one that has none |
| `muster step pass\|fail ID STEP ...` / `step head ID --head SHA` / `step retry ID STEP` | Report an outside fact (CI, a merge) or a push / enter the current step again, as for a lost audit |
| `muster procedure define FILE` / `detach ID --reason TEXT` | Define a procedure's next version / end a run and leave the task as it is |
| `muster decision raise ID --question TEXT [--to MACHINE:NAME] [--option T]` / `answer ID N --answer TEXT [--send-back]` | Ask the user (the default) or an agent, on any task / answer, as the addressee or a person |
| `muster watch [--notice K] [--until DATE \| --add]` / `--off` / `--show` | Subscribe this agent to a project's notices (`ready`, `blocked`, `closed`, `expired`, `claimed`, `health`, `step`, `decision`, `comment`), replacing the subscription there is (with `--add`, adding to it), remove it, or list yours |
| `muster inbox [--wait 30s] [--peek]` | Read your unread notices, oldest first; then they count as read (`--peek` leaves them unread) |
| `muster push rex\|webhook:NAME [--if-unset]` / `--off` / `--show` | Set where your notices are pushed (only if none is set, with `--if-unset`), clear it, or show it |

A task waiting on another task isn't `blocked`: link it (`muster link A blocks B`) and it
simply isn't ready until A closes. `blocked` is for a person, an outside tracker or service
([Lifecycle](https://github.com/aacruzgon/muster/blob/main/docs/lifecycle.md)).

Closing as `wontfix`, `duplicate` or `superseded` needs no claim; closing as `duplicate`
needs `--duplicate-of OTHER`, or a `duplicates` edge that is already there.

## Roles

From the [lifecycle table](https://github.com/aacruzgon/muster/blob/main/docs/lifecycle.md): the **holder** renews, releases, closes
and blocks its own task with its token. An **orchestrator or a person** closes or blocks with
`--force`, unblocks, reopens, closes tasks nobody holds, and closes epics by hand. **Anyone**
creates, notes, links, defers an open task and blocks an open task. These are conventions:
the server checks only the machine token, the claim token and `--force`, which any process of the
user can use ([Security](https://github.com/aacruzgon/muster/blob/main/docs/security.md#what-your-own-processes-can-do)).
`rex-agent` refuses `--force` to its Claude and Antigravity workers.

## Without Rex

Nothing in Muster's guarantees depends on Rex ([Muster without Rex](https://github.com/aacruzgon/muster/blob/main/docs/without-rex.md)).

- **`muster run --task ID|--next -- COMMAND`** does for one command what
  `rex-agent spawn --task` does: claim, run the command with `MUSTER_AGENT`, `MUSTER_TASK`,
  `MUSTER_TOKEN`, `MUSTER_PROJECT` and a `MUSTER_REPORT` file, renew on a timer, and close
  (`--close-on-success`), block (`--block-on CODE`) or release when it exits
  ([CLI and API](https://github.com/aacruzgon/muster/blob/main/docs/cli-and-api.md#muster-run)).
- **By hand:**

  ```sh
  export MUSTER_AGENT=build-1
  muster claim uwb-17 --json                 # the answer's "token"
  export MUSTER_TASK=uwb-17 MUSTER_TOKEN=... # keep it out of logs and command lines
  muster renew uwb-17                        # every third of the lease
  muster close uwb-17 --report - < report.md
  ```

  A Claude Code session holding a task this way can renew from its own hooks:
  [the recipe](https://github.com/aacruzgon/muster/blob/main/docs/without-rex.md#claude-code-hooks).
- **Codex** reaches the server from its workspace-write sandbox only with network on, and on the
  app-server daemon its commands need the `MUSTER_*` variables from the project's
  `.codex/config.toml`; otherwise a wrapper outside it ([Codex without Rex](https://github.com/aacruzgon/muster/blob/main/docs/without-rex.md#codex-without-rex)).
- **Lost without Rex:** a dead worker's task returns only when its lease expires (15 minutes by
  default), no fan-out, no task column in `rex-agent status`; `muster list --status in_progress`
  shows who holds what.
