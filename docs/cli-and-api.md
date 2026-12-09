# CLI and API

The CLI (`muster`) is a thin client of one versioned HTTP API (`/v1`) served by `musterd`. Agents, `rex-agent` and scripts all use the CLI. Nothing but `musterd` talks to SurrealDB (administration included: it is `musterd admin`), so a SurrealDB upgrade never changes what clients see.

## Commands

| Command | Does | Writes |
| --- | --- | --- |
| `muster ready [--label L] [--limit 20]` | Ready tasks, by priority then age; never epics | no |
| `muster show ID [--events] [--notes]` | One task with its links, claim, notes and history | no |
| `muster list [--status S] [--mine] [--label L]` | Filtered task list; statuses `open`, `in_progress`, `blocked`, `closed` | no |
| `muster search TEXT [--limit 20]` | Full-text search over titles, bodies and notes, one line per task, best first ([below](#search)); empty or blank `TEXT` is bad input (exit 1) | no |
| `muster graph ID [--depth 3]` | What blocks the task and what it blocks, as a tree | no |
| `muster create TITLE [--body -] [--kind K] [-p N] [--label L] [--acceptance A] [--file F] [--blocks ID] [--parent ID]` | New task; `-` reads the body from stdin | yes |
| `muster edit ID [--title T] [--body -] [-p N] [--label +L/-L] [--force]` | Change fields; refused while another agent holds the claim (exit 3), unless `--force`. With no field to change it is bad input (exit 1) and nothing is sent | yes |
| `muster link A blocks\|parent_of\|relates_to\|duplicates B` / `unlink` (same arguments) | Add or remove an edge; refused if it would make a cycle or join a task to itself. `unlink` keeps the `duplicates` edge of a task closed as `duplicate` (exit 1): it names the task the duplicate points to ([Lifecycle](lifecycle.md)) | yes |
| `muster claim [ID] [--lease 15m]` | Claim the task, or the top ready task when no id is given; prints the claim token, the only command that does: with `--json`, the claim's answer as the API gives it (`ClaimResponse`, the token in `token` as 64 lowercase hexadecimal digits), which is what `rex-agent` reads; otherwise `claimed ID until T (epoch N)`, then `token: <hex>` on a line of its own | yes |
| `muster renew ID [--token T] [--lease 15m]` | Extend the lease, or revive an expired claim | yes |
| `muster run --task ID \| --next [--lease 15m] [--close-on-success] [--block-on CODE] -- COMMAND [ARG...]` | Claim the task, or the top ready task, run `COMMAND` with the claim, renew the lease while it runs, and close, block or release the task when it exits: the terminal-neutral `rex-agent spawn --task` ([below](#muster-run)) | yes |
| `muster release ID [--token T] [--note - [--note-kind K]]` | Give the task back to ready, with a note if given: `progress` unless `--note-kind` says `finding`, `question` or `report` (`rex-agent close` leaves the worker's last report as a `report`); `--note-kind` needs `--note` | yes |
| `muster close ID [--token T \| --force] [--outcome done] [--report -]` | Close with an outcome and the report; `--force` closes with any outcome, `done` included, whether another agent holds the task or nobody does | yes |
| `muster block ID [--token T \| --force] --on person\|task\|external --reason TEXT` | Set blocked; a claim on the task ends; `--force` blocks a task another agent holds | yes |
| `muster unblock ID` | Back to open | yes |
| `muster reopen ID --why TEXT` | Reopen a closed task; the reason is kept as a note | yes |
| `muster defer ID --until DATE` / `--clear` | Hide an open task from ready until a date, or clear that; `DATE` is [read as below](#dates) | yes |
| `muster note ID [--kind progress\|finding\|question\|report]` | Attach a note, read from stdin | yes |
| `muster watch [--notice K] [--until DATE]` / `--off` | Subscribe the calling agent to the project's notices (`ready`, `blocked`, `closed`, `expired`, `claimed`, `health`; all but `claimed` and `health` by default), or remove that subscription. The project is found as for `ready`: with none given and no repo mapped, the subscription is for every project. `muster watch --notice health` hears the server's health checks change level, whatever the subscription's project, since health isn't a project's ([Notices](notices.md#health-notices)). Holder notices need no subscription ([Notices](notices.md#who-is-told)); `DATE` is [read as for `defer`](#dates) | yes |
| `muster inbox [--wait DURATION] [--peek]` | The calling agent's unread notices, oldest first, at most 100, then the read position advanced through the last one shown; `--peek` leaves it. `--wait` waits up to `DURATION` (at most `60s`; more is exit 1) for the first notice when there is none. The CLI's 3-second deadline still bounds connecting and retrying, so an unreachable server is exit 6 within 3 seconds, as N7 requires; a request the server has taken is given the wait plus 3 seconds to answer. An empty inbox is exit 0 ([Notices](notices.md#fetching)) | advances the read position, unless `--peek` |
| `muster push rex\|webhook:NAME` / `--off` | Set the calling agent's push target, or clear it so notices only wait in the inbox. `NAME` must be a webhook `musterd.toml` defines, or it is bad input (exit 1) ([Notices](notices.md#push-adapters)) | yes |
| `muster project add KEY --name N` / `list` / `map KEY [--path]` | Manage projects, and map the current repo by its `origin` remote, or by its path on this machine | yes |
| `muster import FILE.jsonl [--from muster\|beads]` / `export` | JSONL in and out | import only |
| `muster status` / `doctor` | Server reachability, versions, lease and backup health. `doctor` also reports hourly p95 and p99 latency for `ready`, `show`, `claim` and `close`, alongside checks for the notifier, inboxes, the reaper, the store's deadline and memory. [Operations](operations.md#health-and-observability) | no |
| `muster schema NAME` | The JSON Schema of a command's `--json` output, a document of its own with every `$ref` inside it ([below](#json-schemas)); an unknown `NAME` is bad input (exit 1) and lists the names | no |

Every command takes the global flags `--json`, `--project P` and `--agent NAME`.

- **The project** comes from `--project`, then the current repo's mapping, then `MUSTER_PROJECT`, in that order. A command that needs a project and finds none fails; it never guesses. `ready`, `list`, `search` and `claim` with no id don't need one: when no project is given and no repo is mapped, they span every project, and `claim` with no id takes the top ready task of any project. (`rex-agent` always passes `--project`, so a worker's claim stays in its project.)
- **The repo mapping** names the project of the current repository: by its `origin` remote (as `git remote get-url origin` gives it, `url.<base>.insteadOf` rewrites applied), then by its path on this machine. Two spellings of a remote are one repository when they differ only in the transport, the user, the port, a trailing `/` or `.git`, or case. **The host always ignores case. The path ignores it only on `github.com`, `gitlab.com`, `codeberg.org` and `bitbucket.org`**: `git@GitHub.com:Org/Repo.git` and `https://github.com/org/repo` match, but on `git.example.com`, a server that may be case-sensitive, `Org/Repo` and `org/repo` are two repositories and only the host's case is ignored. An **ssh host alias** (`git@github-work:org/repo`, where `~/.ssh/config` says which host `github-work` is) is a name only that machine knows, so it matches nothing; map such a repository by its path instead, `muster project map KEY --path`. A path is compared as it is, case included.
- **Which remotes are accepted.** A remote is parsed once, by `muster_core::RepoRemote`, and text that isn't a remote URL is refused, so two bad strings can't compare equal and collide. The accepted forms are the ones `git remote get-url origin` prints and the canonical form itself: a URL (`https://github.com/org/repo.git`, `ssh://git@host:2222/org/repo`, any scheme, if the URL has a host), scp-style `git@github.com:org/repo.git`, and `host/org/repo`. The host is a name or an address of ASCII letters, digits, `-` and `_` in non-empty dot-separated labels; a user, a password and a port are dropped; the path is what follows once its leading and trailing `/` and a trailing `.git` are taken off, in any order, so `https://host/org/repo/.git` is `host/org/repo`. Refused, with exit 1 and nothing sent: text that is empty, holds a space, a control character or a backslash, has no host (`/srv/git/repo`, `file:///repo`, `https://[::1]/x`, `ssh://host:org/repo`) or has no path (`https://github.com`). `muster project map KEY` with such an `origin` exits 1, naming it, and the API refuses a `repo` with such a `url` the same way (422, exit 1); map the checkout by its path instead, `--path`.
- **A remote maps to one project**, and so does a path on one machine. `muster project map KEY` for a remote that another project already maps, in any spelling that matches by the rule above, is refused with exit 1 and names the project that holds it (the same exit code as a project that exists); mapping it again to the project that holds it changes nothing. A path is unique per machine and path: the same path on another machine is another path.
- **The agent** is `<machine>:<name>`. The machine comes from `config.toml` ([Operations](operations.md#configuration)); the name from `--agent`, then `MUSTER_AGENT`, which `rex-agent` sets for every worker and `muster run` for the command it runs. With neither, the agent is the human at the terminal: `<machine>:human`. The CLI sends it as `Muster-Agent` with every request ([Security](security.md)).
- **The claim token** comes from `--token`, then `MUSTER_TOKEN`, but `MUSTER_TOKEN` only for the task that `MUSTER_TASK` names. `rex-agent` sets both for a worker spawned from a task: the token is that worker's claim on its own task, so `renew`, `release`, `close` and `block` of any other task, or with `MUSTER_TASK` unset or not a task id, send no token from the environment. A worker that closes another task as a duplicate, or blocks one, then gets that task's own answer (exit 0, or exit 3 while another agent holds it), not "lease lost". An explicit `--token` is sent as given, for any task, and the server judges it as usual: a wrong token is still refused. `renew` and `release` always need a token, so without either they are bad input (exit 1). `close` and `block` need one only while the task is claimed. `--force` works whether or not `MUSTER_TOKEN` is set: under `--force` the environment's token is ignored, even for `MUSTER_TASK`. An explicit `--token` with `--force` is refused (exit 1).

## Dates

`muster defer --until` and `muster watch --until` read the same text, `muster`'s one parser:

- **A date**, `YYYY-MM-DD`, is the start of that day, **midnight UTC**: `musterd`'s own clock, so both machines mean the same instant whatever their time zones. `--until 2027-01-01` is `2027-01-01T00:00:00Z`, which is 16:00 the day before in Los Angeles.
- **A time** is RFC 3339, with `Z` or an offset: `2027-01-01T09:30:00+02:00`. A time with no offset (`2027-01-01T09:30:00`) is refused.
- Anything else is bad input (exit 1), and nothing is sent.

## muster run

`muster run` is a launcher for any command in any terminal, with no Rex: it does for one command what `rex-agent spawn --task` and its hooks do for a worker ([rex-agent integration](rex-agent-integration.md)). It is roadmap task C4 ([Roadmap](roadmap.md#phase-3-rex-agent-integration), [ADR 0007](decisions/0007-muster-outside-this-setup.md)); [Muster without Rex](without-rex.md#muster-run) shows it in use.

```sh
muster run --task uwb-17 --agent build-1 --close-on-success -- claude -p "$(muster show uwb-17)"
muster run --next --project uwb --agent build-2 --block-on 3 -- ./do-the-work.sh
```

- **Its agent is named.** The agent comes from `--agent`, then `MUSTER_AGENT`, as for every command, but `muster run` refuses to fall back to `<machine>:human` (exit 1): the command it runs is an agent of its own, whose lease and notices aren't the person's.
- **It claims first.** `--task ID` claims that task, `--next` the top ready task of the project (`--project`, the repo mapping or `MUSTER_PROJECT`, as for `claim`), with `--lease` (default 15 minutes). If the claim fails, the command never starts, and `muster run` exits with the claim's code: 2 (nothing ready), 3 (held), 6 (unreachable, after the CLI's retries under one idempotency key, so a claim that did commit is returned, not refused).
- **The command gets the claim.** It is started directly, not through a shell, with the terminal, standard input and output as they are, so an interactive program works, and with `MUSTER_AGENT`, `MUSTER_TASK`, `MUSTER_TOKEN` and `MUSTER_PROJECT` set, so its own `muster` calls act as the holder of its task ([Commands](#commands)); `MUSTER_LAUNCHER` is `muster-run`, `MUSTER_RUN` the run's id (16 random lowercase hexadecimal digits), `MUSTER_AGENT_KIND` is passed on from `muster run`'s own environment if set (it can't tell what the command is, so it sets no kind of its own), and `MUSTER_REPORT` the path of a report file in a new directory of mode 700, which the command may write and `muster run` reads when it exits. No brief is built: the command reads its task with `muster show "$MUSTER_TASK"`. Nothing is subscribed and no push target is set; the agent's notices wait in its inbox ([Notices](notices.md)).
- **It renews on a timer,** every third of the lease (5 minutes for 15). A renewal that fails with exit 5 or 6 is tried again at the next turn, and revives the claim if nobody took the task meanwhile ([Concurrency](concurrency.md#leases)). A renewal that gets exit 4 (lease lost) sends the command `SIGTERM`, then `SIGKILL` 10 seconds later if it is still running, records nothing, and exits 4. Any other failure (7, 8, 9) is printed on stderr and tried again at the next turn, like 5 and 6, and the command keeps running: if the claim is lost meanwhile, a later renewal that gets through gets exit 4.
- **When the command exits,** `muster run` records how, with the report file's text if the command wrote one:

  | The command | `muster run` |
  | --- | --- |
  | exits 0, with `--close-on-success` | `close --outcome done`, the report file as the report (or `COMMAND exited 0` if there is none) |
  | exits 0, without it | `release`, with the report file as a `report` note if there is one |
  | exits with `--block-on`'s code (not 0) | `block --on person`, the reason the report file's first line (or `COMMAND exited N`) |
  | exits with any other code, or is killed by a signal | `release`, with a note saying how it ended (`COMMAND exited N`, `COMMAND was killed by signal S`), then the report file's text: a `report` note if there is one, a `progress` note if not |

  Then it removes the report file's directory and exits with the command's own status (128 plus the signal's number for a signal), so a script sees what the command did. If the write that records it fails, it prints the problem on stderr and exits with that code instead: 4 (the task was taken meanwhile), or 6 (unreachable after the CLI's retries; the lease then runs out as usual).
- **Signals.** `SIGTERM` and `SIGHUP` sent to `muster run` are passed to the command, and `muster run` then waits for it and records its exit as above. `SIGINT` and `SIGQUIT` it catches and does nothing with: the command stays in its process group and keeps the terminal, so the terminal's Ctrl-C and Ctrl-\ already reach it, and passing them on would deliver them twice. It catches them rather than setting them to be ignored, since an ignored signal stays ignored across `exec` and the command would inherit it; the command starts with every signal at its default and none blocked.
- **If `muster run` itself dies** (`SIGKILL`, a crash, the machine), nothing is recorded: the lease expires as usual, at most one lease after the last renewal, and the task returns to ready. A command left running keeps its `MUSTER_TOKEN`, so its own `muster` calls work until another agent takes the task, and then get exit 4.
- **Output.** Standard output is the command's: `muster run` writes only to stderr, one line when it has claimed (`muster run: claimed uwb-17 until T (epoch N), run 3f9c…`) and one when it has recorded the exit, and its problems, as JSON with `--json`. It has no `muster schema` entry, since it prints no document.
- **Unix only**, like the rest of Muster ([Overview](overview.md#non-goals)): it relies on Unix signals and process groups.

## Search

`muster search` uses the two `FULLTEXT` indexes on `task` and the one on `note` ([Data model](data-model.md); [spike P0.2](spikes/p0-2.md)):

- **Text needs a word.** The text must hold at least one letter or digit (`muster_core::SearchText`). `muster search ''`, text that is only whitespace, and text that is only punctuation (`muster search '?!'`) exit 1 (bad input) before the server is asked, and the API refuses them the same way. A search with no word to look for would find nothing, which looks like "nothing matches", and one rule for all punctuation is simpler than the analyzer's character classes (it keeps `?!` as a term but drops `—`). Punctuation among real words is not refused: the store drops it, a word of it alone or in a word, so `muster search 'relay ?!'` searches for `relay`, and `muster search 'fail?'` finds "The relay fails".
- **Every word, anywhere in the task.** With several words, a task matches only when every word appears somewhere in it: in its title, its body or one of its notes, in any combination. `muster search relay outage` finds a task titled "Relay restart" whose body says "after the outage", and a task whose title says "relay" and one of whose notes says "outage". Words are split at whitespace, and the order of the words doesn't matter. The store searches each word on its own and intersects the hits ([Data model](data-model.md#search); [review Q4](reviews/surrealdb-docs.md#q4-what-a-multi-word-search-matches)).
- **One hit per task.** A task found through its title, its body, its notes or several is listed once. A task found only through a note is shown as that task, like any other hit, however many of its notes matched; each hit says where its words matched (`matched`: `title`, `body`, `notes`), and the text output marks a notes-only hit `(in a note)`. `muster show ID --notes` then shows the notes.
- **Order.** Hits are ranked by their summed BM25 score, highest first: for each word, the scores of its title, its body and its best-scoring note (`search::score`, `0` for a field the word didn't match), added over the words. Ties go by task id. Ranking by score wasn't tested by P0.2, so S6's tests check it.
- **What matches.** The `words` analyzer lowercases and stems English (`runs` finds "running", `deployment` finds "deploy"), has no stopword list (`the` matches almost everything), and doesn't stem irregular forms (`ran` doesn't find `running`).

## Administration

Administration runs on the PC as `musterd admin`, since `musterd` already links the store. Commands marked "socket" talk to the running `musterd` over `$XDG_RUNTIME_DIR/musterd/admin.sock`; the others connect to SurrealDB directly.

The socket is mode `0600` in a directory mode `0700`. Set `XDG_RUNTIME_DIR` to the same absolute path for the server and commands that use or probe its socket (`migrate`, `expire-all` and `token rotate`). On the Mac, launchd sets no such variable: O1's plist must set it explicitly ([Operations](operations.md#configuration)).

| Command | Does | Connects |
| --- | --- | --- |
| `musterd admin migrate` | Takes an export, then applies the missing schema migrations in order, with `musterd` stopped: it refuses (exit 1, "stop `musterd` first") while `musterd`'s admin socket answers ([Operations](operations.md#install-and-update)) | direct, as `muster_admin` |
| `musterd admin verify --manifest M` | Counts match the manifest; every field has its type and enum value, and every required or defaulted field is set, which an import doesn't check; every edge points at a task; no task is in progress without a claim ([Backup](backup-and-recovery.md#restore)) | direct, as `muster_admin` |
| `musterd admin expire-all [--direct]` | Ends every claim, live leases included, as expired, in one transaction (`muster_core::decide_expire_all`), so a worker still alive revives its claim by renewing ([Concurrency](concurrency.md#leases)) | socket; `--direct` while `musterd` is stopped, as `muster_admin` |
| `musterd admin restore-test FILE --manifest M` | Starts a throwaway in-memory SurrealDB, imports a plaintext export into it with the `surreal import` CLI as its root, and runs `verify`; an import that exits non-zero fails the test ([Backup](backup-and-recovery.md#how-an-export-is-made)) | a throwaway `surreal start memory` |
| `musterd admin define-users` | Defines the namespace and the `STRICT` database if they don't exist, then the `musterd`, `muster_admin` and `muster_backup` users from their password files, each with `DURATION FOR TOKEN 1h, FOR SESSION NONE` written out ([Security](security.md#surrealdb-credentials)): at setup and after every restore | direct, as root |
| `musterd admin token rotate MACHINE` | Issues a new machine token and writes its hash to `~/.local/state/musterd/machine-tokens.toml` (the unit's state directory; `~/.config/muster` is read-only to `musterd`); the old one stops working at once | socket |

At setup and after every restore, run `sudo musterd --config /home/acruzgon/.config/muster/musterd.toml admin define-users`. It needs sudo to read root's mode `0600` `/etc/muster/root.pass`. The explicit config path keeps sudo's root home from selecting `/root/.config/muster/musterd.toml`, and locates the three database users' password files beside the intended config. `define-users` defines the database user named `musterd`; keep `database_user = "musterd"` when using it.

`define-users` and `verify` sign in through SurrealDB's loopback HTTP `/signin` and send queries to `/sql` directly from `musterd`, outside `muster-store`'s WebSocket path. `restore-test` uses these same HTTP endpoints on its throwaway server after the CLI import.

The manifest for `verify` and `restore-test` is a JSON object, for example `{"schema_version": 1, "tasks": 42, "events": 120}`. These three keys are required; counts are non-negative integers, and other keys are ignored. Checks belong to the binary's schema version. An older manifest is **not verified**: both commands print "not verified: skipped older schema …; this binary checks schema …" and return exit 7 before contacting SurrealDB or starting a throwaway server. A drill treats that outcome as a skip, not a failure or a passed verification. A newer manifest is refused with exit 1. The weekly Mac drill belongs to B2; these commands provide its skip outcome.

Before writing a pre-migration export, `migrate` keeps only the newest two existing regular `pre-migrate-*.surql` files in `~/.local/share/muster/exports/`, ordered by their UTC timestamp names. After the new export there are three. It leaves all other names, partial exports, directories and symlinks alone. These exports are plaintext, mode `0600`, in a directory created mode `0700`; a pruning failure is reported and stops the migration before any new export or schema change. Unlike hourly backups, these exports are not encrypted ([Backup](backup-and-recovery.md#pre-migration-exports)).

While `musterd` runs, let `token rotate` own the machine-token hash file: it writes from the in-memory hashes, so a rotation overwrites manual edits made since startup. The machine name `musterd` is reserved for server-generated events: rotation, the client config and the token-file parser refuse it. A reserved name makes the entire token file invalid and prevents startup, as other invalid token-file entries do.

Admin commands print text; `token rotate` prints only the new token on stdout. Their exit codes use the CLI's meanings below, with these details:

| Exit | Admin outcome |
| --- | --- |
| 0 | Command completed; verification passed if requested |
| 1 | Bad input or refusal, including a newer-schema manifest, a live or indeterminate socket for a command that requires `musterd` stopped, or a failed prune, export, migration or import |
| 5 | Busy, including a clock behind the change feed; writes are refused until it catches up |
| 6 | `musterd` or SurrealDB unreachable, or SurrealDB sign-in refused |
| 7 | Older-schema manifest: skipped, not verified; the binary has no checks for that schema |
| 9 | Verification found invalid data, a reply couldn't be read, an internal error or an output failure |

Builds and deploys run from the Mac with `cargo xtask deploy` ([Operations](operations.md#install-and-update)).

## Output and exit codes

Every command takes `--json` and prints one JSON document on stdout; errors go to stderr as the API's RFC 9457 problem object, for example `{"type": "https://muster.local/errors/already-claimed", "title": "Already claimed", "status": 409, "code": 3, "task": "uwb-17", "detail": "already claimed by mac:w-build-3"}`. Task documents carry their shape version, `"schema": "muster.task/1"`. The JSON shapes are versioned with the API and covered by golden files, `tests/golden/`: one per command (`claim.json`) and one per documented exit code (`errors/3-claim-held.json`), checked byte for byte with the claim tokens and event ids redacted the same way every time, because agents parse them. Instants are kept: the tests run on a stopped clock, so they are the same on every run.

| Exit | Meaning | Agent should |
| --- | --- | --- |
| 0 | Done | Carry on |
| 1 | Bad input or refused rule (a command line that doesn't parse, a cycle, a bad status, an idempotency key reused for another request, a project key or a repository that is already taken, a body over the size limit, a body in an encoding the server doesn't take) | Fix the command |
| 2 | Not found, including "no ready task" for `claim` with no id | Check the id, or wait |
| 3 | Already claimed by someone else, including an edit, close or block of a task another agent holds | Pick another task |
| 4 | Lease lost: expired and taken, claimed since, released, or ended by `--force` | Stop and report |
| 5 | Busy: a conflict outlasted the retries | Retry after a second |
| 6 | Server unreachable or timed out. When the CLI gives up after its 3-second deadline, the problem's `detail` names one cause: the last failure that wasn't the deadline's own timeout (such as `Connection refused`), or the timeout only if nothing else failed | Report; don't work around it |
| 7 | Version mismatch between CLI and server | Update the CLI |
| 8 | Not authorized: a missing or wrong machine token, a peer the server's peer check refuses (in `tailscale` mode, a node that isn't allowed: [Security](security.md#peer-check-modes)), or an agent whose machine isn't the token's | Report; don't work around it |
| 9 | Internal error: an invariant is broken on the server (it found a record that doesn't add up), or a local I/O failure the CLI can't recover from (reading standard input, writing standard output, finding the working directory). A bug or a broken environment, not the caller's fault; not retryable | Report it; don't change the command |

## The HTTP API

The API is defined by an [OpenAPI 3.2](https://spec.openapis.org/oas/v3.2) document, `openapi.yaml`, generated from the Rust types in `muster-api`. That document is the contract. The CLI, tests and any later client are checked against it, so the server and its clients can't drift apart unnoticed.

- **Code first, committed.** The request and response types in `muster-api` derive their schemas with [utoipa](https://github.com/juhaku/utoipa) 6. utoipa writes OpenAPI 3.1.0 unless told otherwise, so the document is built with `OpenApiVersion::Version32` and targets **3.2.0**. `cargo xtask openapi` writes `openapi.yaml` into the repo (`xtask` depends on utoipa too, with its `yaml` feature, to build the paths around those schemas), and CI fails if the committed file differs from what the code generates, or doesn't start with `openapi: 3.2.0`.
- **"`/v1` only grows", enforced.** CI runs [oasdiff](https://github.com/oasdiff/oasdiff) between `main`'s `openapi.yaml` and the new one until the first release exists, then between the last release's and the new one, and fails on any breaking change under `/v1`: a removed field, a narrowed type, a new required parameter. **The gap:** oasdiff issue #1167 (open at v1.39.0) says it doesn't classify changes inside an `itemSchema`, so a breaking change to a `/v1/stream` item would pass it. Until it is fixed, a snapshot test checks the stream item's schemas byte for byte.
- **Responses are checked too.** The API contract tests ([Testing](testing.md)) validate every response body against its schema in the spec, besides the snapshot tests.
- **Resources.** `muster_api::OPERATIONS` lists every operation with its method, path, `operationId` (named for the CLI command it serves, such as `claimTask`), body and response types: `/ready`, `/tasks`, `/tasks/{id}` (show, `PATCH` edit), `/tasks/{id}/graph`, `/tasks/{id}/links` (and `DELETE /tasks/{id}/links/{kind}/{to}`), `/tasks/{id}/claim`, `/claims` (the top ready task), `/tasks/{id}/renew`, `/release`, `/close`, `/block`, `/unblock`, `/reopen`, `/defer`, `/notes`, `/search`, `/events`, `/stream`, `/projects`, `/projects/{key}/repos`, `/subscriptions` (`POST` the caller's subscription, `DELETE` it, with `project` in the query), `/inbox` (`GET`, with `after` and `wait`), `/inbox/read` (`POST`, the advance, its own operation), `/push` (`POST` sets the caller's push target, `DELETE` clears it), `/import`, `/export`, `/status` and `/doctor`. `openapi.yaml` is the complete reference.
- **Doctor output.** `GET /v1/doctor` returns a `DoctorReport`. Each of the six latency and lag checks has one `level` and one `detail`. The detail covers both commands for a read or write check. It gives the check's own percentile and the sample count when there are enough samples, or the count and a "too few" message below the minimum. With no samples in the hour, all six checks return `ok` with the applicable "too few" message and a count of `(0)` for every command and the notifier. The displayed figures are interpolated within their buckets and can sit above the true server-side percentile. The counts give exact warning and failure decisions at the bucket edges. [Operations](operations.md#latency-and-lag-check-details)

  These six entries show the `checks` array's latency and lag results for an example hour.

  ```json
  [
    {"check": "read_latency", "level": "ok", "detail": "ready p95 24 ms (1520 requests); show: too few requests to judge p95 (37)"},
    {"check": "read_latency_p99", "level": "ok", "detail": "ready p99 42 ms (1520 requests); show: too few requests to judge p99 (37)"},
    {"check": "write_latency", "level": "ok", "detail": "claim p95 74 ms (240 requests); close: too few requests to judge p95 (0)"},
    {"check": "write_latency_p99", "level": "warn", "detail": "claim p99 215 ms (240 requests); close: too few requests to judge p99 (0)"},
    {"check": "notifier_lag", "level": "ok", "detail": "p95 12 s (120 notices)"},
    {"check": "notifier_lag_p99", "level": "warn", "detail": "p99 72 s (120 notices)"}
  ]
  ```
- **No claim token in task responses.** Tasks are sent as `TaskView`, which shows a claim's agent, epoch and lease end but never its token. Only the answer to a claim carries a token, to the claimer.
- **Errors** follow [RFC 9457](https://www.rfc-editor.org/rfc/rfc9457) problem details (`application/problem+json`): `type`, `title`, `status` and `detail`, plus `code` (the CLI's exit code, 1 to 9) and `task`. Each exit code has one problem type and HTTP status (`muster_api::Problem`), except exit 1, which besides `bad-input` (422) has `too-large` (413) and `unsupported-encoding` (415) for a body refused before it is parsed ([below](#compression)); exit 9 is `internal`, 500. Today's `Problem` has only `bad-input` for exit 1; the other two are K13's ([Roadmap](roadmap.md#phase-3-rex-agent-integration)). The CLI prints the same object on stderr with `--json`. Busy answers carry `Retry-After: 1`.
- **Request bodies are capped at 4 MiB** (`MAX_BODY` in D2's routes; Phase 4's `import` will need a cap of its own), counted after decompression ([below](#compression)). A larger body is refused with 413 (`too-large`, exit 1) before it is parsed; today's code refuses it as `bad-input`, 422, until K13 and D7. A brief, a report or a note is kilobytes, so 4 MiB leaves room for quoted logs. The schema bounds only `title`, and one write can carry its body about three times to SurrealDB (the task, the event's `after` and the stored response), about 12 MiB, well under the Rust SDK's 64 MiB per WebSocket message and the server's 128 MiB ([review N21](reviews/surrealdb-docs.md#notes)).
- **Writes** take an `Idempotency-Key` header, following the IETF draft (-09), which makes its value a Structured Field String, so it is quoted: `Idempotency-Key: "6f1c…"`. It is the idempotency key of [Concurrency](concurrency.md#retries-and-timeouts): a repeat by the same agent with the same request gets the first response back unchanged; the same key with a different request is refused with 422 (exit 1).
- **Request headers.** `Muster-Agent` names the agent (`mac:w-build-3`), and its machine must be the token's. `Muster-Agent-Kind` (`claude`, `codex`, `human`, `other`), `Muster-Agent-Model`, `Muster-Agent-Launcher` (what started the agent: `rex-agent`, `muster-run`, or another launcher's name) and `Muster-Agent-Run` (the launcher's id for the run) describe it; `Muster-CLI-Version` gives the CLI's version. The CLI sends the kind, the launcher and the run from `MUSTER_AGENT_KIND`, `MUSTER_LAUNCHER` and `MUSTER_RUN`, which a launcher sets for the agent it starts (`rex-agent spawn` sets all three; `muster run` sets the launcher and the run, and passes on a kind set in its own environment), and sends `human` as the kind for `<machine>:human`. An agent that sends no kind is recorded as `human` if its name is `human`, and as `other` otherwise. Today's code has no `other`, no `Muster-Agent-Launcher` and none of those variables, and records an agent that sends no kind as `human`: K12 brings them ([Data model](data-model.md#the-agents-migration)).
- **Auth** is a bearer security scheme (the machine token), declared once in the spec and required on every operation, and on `/metrics`; only the health checks are open.
- **`GET /v1/stream`** is a server-sent event stream of task changes. OpenAPI 3.2 can describe each event's schema (`itemSchema` under `text/event-stream`), which 3.1 couldn't. Each item's SSE `id` is its event id. It carries task changes only, never notices, which are read from `/inbox` ([Notices](notices.md#fetching)).
- **The inbox and push.** `GET /v1/inbox` (`listInbox`) answers an `InboxPage`: the caller's notices after `after` (default: its read position), at most 100, oldest first, each a `NoticeView` (recipient, number, kind, task (none for `health`), event if any, time, a one-line summary, and for `health` a `HealthView`: the check, its level, the level it left and the detail), the read position and whether more remain. `wait` (humantime, at most `60s`) holds the request until a notice arrives or the wait runs out. `POST /v1/inbox/read` (`markInboxRead`) takes `MarkReadBody`, the number to advance through, and answers `InboxPosition`. `POST /v1/push` (`setPush`) takes `PushBody` and answers `PushView`; `DELETE /v1/push` (`clearPush`) answers 204. The default `muster` webhook's `NoticeBatch` appears under `webhooks` in the OpenAPI document as `noticesPushed`. Slack, Discord and ntfy receive their provider payloads. [Webhook formats](notices.md#webhook-formats).
- **Health and metrics** are outside `/v1` and outside the contract: `GET /healthz`, `GET /readyz`, and `GET /metrics` for Prometheus ([Operations](operations.md)).
- **Versions.** The API version, the schema version and the oldest CLI version the server supports come back on every response (`Muster-API-Version`, `Muster-Schema-Version`, `Muster-Min-CLI-Version`). The CLI refuses a server with a newer major API version, or one that no longer supports it (exit 7), and an answer without `Muster-API-Version` or `Muster-Min-CLI-Version`, which `musterd` sends on every response, problems and refusals included, so the check never passes for want of a header.
- **Compression,** both ways, only when asked ([below](#compression)).
- **The CLI's `--json` output reuses the spec's schemas.** `muster schema <name>` prints the JSON Schema of any output, so an agent or script can validate what it parses ([below](#json-schemas)).

## Compression

The API compresses in both directions, and only when the other side asks: a client that sends no `Accept-Encoding` and no `Content-Encoding` sends and gets the same bytes as without it, so compression changes nothing in `/v1` for it ([Versioning](versioning.md#cli-and-server-compatibility)). It is roadmap task D7, with K13's two problem types ([Roadmap](roadmap.md#phase-3-rex-agent-integration), [ADR 0007](decisions/0007-muster-outside-this-setup.md)); today's server and CLI compress nothing.

- **Responses.** `musterd` compresses a response whose body is over 1 KiB (1,024 bytes) when the request's `Accept-Encoding` offers `zstd` or `gzip`. It prefers zstd: whenever zstd is offered (with a q-value above 0), it uses zstd; it uses gzip only for a client that offers gzip and not zstd (curl, scripts, generated clients). A compressed answer carries `Content-Encoding` and `Vary: Accept-Encoding`. Two kinds of answer are never compressed, whatever their size or the request asks: **the claim's answer** (`claimTask` and `claimNext`, their idempotent replays included), which carries the claim token, so that no compressed length ever depends on a token; and **`GET /v1/stream`**, whose events must leave as they happen, not when a compressor's buffer fills.
- **Request bodies.** `musterd` accepts `Content-Encoding: zstd` and `gzip`, and `identity`, which is the same as none. Any other encoding, or more than one coding in the header, is refused with 415 (`unsupported-encoding`, exit 1) before the body is read; the 415 carries `Accept-Encoding: zstd, gzip`, the codings it does take ([RFC 7694](https://www.rfc-editor.org/rfc/rfc7694)). A body is decompressed only as its handler reads it, after the peer check and the machine token have passed, so a caller that isn't authorized costs no decompression.
- **The body limit is on the decompressed size.** The 4 MiB cap counts the bytes decompression produces, not the bytes received. `musterd` decompresses as it reads and stops with 413 (`too-large`, exit 1) as soon as the output passes the cap, so a body of a few kilobytes that would expand to gigabytes (a decompression bomb) costs at most the cap in memory and time. A zstd frame that declares a window over 8 MiB is refused with 413 too, before the window is allocated: the cap is 4 MiB, so no honest body needs more ([Security](security.md#who-can-reach-what)).
- **The `muster` CLI** sends and asks for zstd only. It sends `Accept-Encoding: zstd` on every request, and compresses a request body over 1 KiB with zstd (`import`'s lines, a long `--body`, a report or a note), sending `Content-Encoding: zstd`. If the server answers 415, the CLI sends the same request once more uncompressed, under the same idempotency key, and sends the rest of that command's requests uncompressed: an older server, or one built without zstd, still takes it.
- **The webhook adapter's `muster` format** sends `NoticeBatch` uncompressed so the receiver can verify the signature over the exact bytes. [Webhook formats](notices.md#webhook-formats).

## JSON schemas

`muster schema NAME` prints one JSON document on stdout, whether or not `--json` is given: a JSON Schema (2020-12; OpenAPI 3.1's and 3.2's schema objects are that dialect) made of a `$ref` to the output's schema and `components.schemas`, which holds that schema and every one it reaches, so each `$ref` resolves inside the document. The schemas are `muster-api`'s own, the ones `openapi.yaml` is generated from. `NAME` is the command, or `task` for a task as every command that prints one gives it, or `problem` for what goes to stderr with `--json`:

| Name | Schema | | Name | Schema |
| --- | --- | --- | --- | --- |
| `ready`, `list` | `TaskList` | | `claim` | `ClaimResponse` |
| `search` | `SearchResults` | | `renew` | `RenewResponse` |
| `show` | `TaskDetail` | | `note` | `NoteView` |
| `graph` | `Graph` | | `watch` | `SubscriptionView` |
| `create`, `edit`, `release`, `close`, `block`, `unblock`, `reopen`, `defer`, `task` | `TaskView` | | `project-add`, `project-map` | `ProjectView` |
| `link`, `unlink` | `LinkView` | | `project-list` | `ProjectList` |
| `status` | `ServerStatus` | | `doctor` | `DoctorReport` |
| `import` | `ImportReport` | | `export` | `ExportLine` |
| `inbox` | `InboxPage` | | `push` | `PushView` |
| `problem` | `Problem` | | | |

`unlink` is named although the API answers it with 204 and no body: the CLI prints the link it removed, a `LinkView`. `push --off` prints the cleared target as a `PushView` with no `target`. A test checks every golden against its schema.
