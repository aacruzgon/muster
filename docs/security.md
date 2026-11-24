# Security

The trust boundary is the machine: a request from the Mac or the PC with that machine's token is trusted, and nothing else is accepted (exit 8). Agent names inside a machine are taken at their word, so the roles in the [lifecycle table](lifecycle.md) (orchestrator, holder, you) are conventions; the server enforces only the machine token, the claim token and `--force`. Claim tokens stop agents from trampling each other by mistake; they aren't meant to stop a hostile agent on a trusted machine.

## Who can reach what

- **The network.** `musterd` listens only on the PC's tailnet address ([Topology](topology.md#addresses-and-ports)). It also asks the local Tailscale daemon who each connecting peer is ([spike P0.8](spikes/p0-8.md)), and accepts only a node whose `Node.ComputedName` is `alans-macbook-pro` or `acruzdebian` **and** whose `Node.User` is the owner's user ID, which the control server sets. The name alone isn't enough: `Node.Name` is empty for a node shared into the tailnet, and then `ComputedName` is the node's self-reported hostname, which it could choose; `Hostinfo.Hostname` is always self-reported. Any other node is refused (exit 8), and so is an address the daemon doesn't know, which it answers with HTTP 404 after about 365 ms: a 404 is a refusal, not a slow daemon (exit 6). A leaked token is then useless from anywhere else.
  - On Linux, `musterd` asks over the LocalAPI socket, `/var/run/tailscale/tailscaled.sock`: `GET /localapi/v0/whois?addr=<peer ip>:<port>` with the header `Host: local-tailscaled.sock` (with `Host: localhost` the daemon answers 403). A known peer's answer takes about 0.5 ms or less, so `musterd` asks on every connection, with no cache. The socket is `srw-rw-rw-`, so any local account can ask WhoIs; the answers hold node names and public keys, which aren't secret. Whether the hardened `musterd` unit reaches the socket is O1's test ([Roadmap](roadmap.md#phase-2-leases-safety-and-backups)): connecting to a socket on a read-only mount normally works, but nothing has run it under the unit yet.
  - The node's `StableID` could be pinned as well; whether it survives a rename or a re-registration is untested, so it isn't relied on.
- **Machine tokens.** Each machine has a 256-bit token in `~/.config/muster/token` (mode 600; the CLI refuses to run if others can read it), sent as `Authorization: Bearer`. The server stores only their SHA-256 hashes, in `~/.local/state/musterd/machine-tokens.toml` on the PC (mode 600), not in the database. The file is one `[machines]` table with a key per machine, whose value is the SHA-256 of that machine's token, as the CLI sends it, in 64 lowercase hexadecimal digits: `mac = "9f86d0…0a08"`. Unknown keys are refused, and a file with no machines lets nothing in. The file is in `musterd`'s state directory (`StateDirectory=musterd`) and not in `~/.config/muster/`, because the hardened unit leaves `~/.config` read-only and a rotation writes a new file and renames it over the old one ([Operations](operations.md#services-on-the-pc)). `musterd admin token rotate mac` issues a new token over the admin socket; `musterd` swaps the hash in memory and in the file, so the old token stops working at once.
- **Agent identity.** Every request names its agent in the `Muster-Agent` header, such as `mac:w-build-3`, and the machine part must match the token's machine. The CLI takes the machine from `config.toml` and the name from `--agent`, then `MUSTER_AGENT`, which `rex-agent` sets for every worker; with neither, the agent is `<machine>:human`. A claim is therefore always made on the machine where the worker runs: `rex-agent --host debian spawn --task` runs the claim on Debian, as it already runs the spawn there. Events record both, so the history says which machine did what, even if an agent misnamed itself.
- **Claim tokens.** A claim's token goes only to its claimer, in the answer to the claim; tasks are shown without it ([CLI and API](cli-and-api.md#the-http-api)). `rex-agent` passes it to the worker as `MUSTER_TOKEN`, beside `MUSTER_TASK`, and the CLI sends `MUSTER_TOKEN` only for the task `MUSTER_TASK` names, so a worker's token never travels with a request about another task ([CLI and API](cli-and-api.md#commands)). An explicit `--token` is sent as given; the server checks every token against the task's claim and refuses a wrong one.

## SurrealDB credentials

- The root user is used at setup, to create the namespace, the database and three database-level users, and after every restore, to define the users again (`musterd admin define-users`):
  - `musterd` (editor), the server's own user;
  - `muster_admin` (owner, for migrations, `verify` and `expire-all --direct`), whose password is in `~/.config/muster/admin.pass` on the PC (mode 600), so `musterd admin migrate` runs without sudo;
  - `muster_backup` (viewer, for `surreal export`, which needs only the viewer role), whose password is in `~/.config/muster/backup.pass` on the PC (mode 600).

  The root password lives in `/etc/muster/root.pass` (mode 600, owned by root) and is needed only for setup and restores. A viewer's export writes each user with a redacted password hash, so a restored database has no usable users until `define-users` runs ([Backup](backup-and-recovery.md#restore)).
- `musterd` connects as a database-level user with the editor role on `muster/main`, defined with `DEFINE USER musterd ON DATABASE ... ROLES EDITOR`. It can't touch other namespaces or define users.
- The `musterd` password reaches the service through systemd's `LoadCredential=`, never through an environment variable or the command line. Its source file is `~/.config/muster/musterd.pass` (mode 600). [Spike P0.7](spikes/p0-7.md) ran it in a user unit on Debian 13:
  - the service reads its copy in `$CREDENTIALS_DIRECTORY`, mode **`0400`**, on the user's own tmpfs (`/run/user/<uid>`, mode `0700`), and the secret is in neither the environment nor `/proc/<pid>/environ`;
  - the copy is made **at start**, so changing the password means restarting `musterd`;
  - a missing or unreadable source file stops the start before `musterd` runs, with `status=243/CREDENTIALS`, and under `Restart=always` the unit retries every 2 seconds, with no start limit, until the file is back. The only trace is the journal, so `muster doctor` looks for it and names the file ([Operations](operations.md#health-and-observability)).
- A database user's token lasts 1 hour by default: `DEFINE USER musterd ON DATABASE ... ROLES EDITOR` reads back as `DURATION FOR TOKEN 1h, FOR SESSION NONE` (P0.5). `muster-store` opens a new connection before the token expires ([Concurrency](concurrency.md#how-muster-store-talks-to-surrealdb)).
- SurrealDB listens only on `127.0.0.1`, so its credentials are never sent over the network.
- SurrealDB runs with its capabilities narrowed:
  - no network functions and no scripting (`--deny-net`, `--deny-scripting`);
  - arbitrary queries refused to guest and record users only (`--deny-arbitrary-query guest,record`). Without a value, that flag would also refuse `musterd`, which connects as a system user;
  - no extensions defined.

  The flags were checked against the 4.0.1 source.

## Data

- Task bodies, notes and reports are agent-written text and may quote code, paths and logs. The brief template tells agents never to put secrets in a task. `muster doctor` scans new text for token-shaped strings, such as `ghp_`, `sk-` and private-key headers, and warns.
- Exports are encrypted with [age](https://github.com/FiloSottile/age) before they leave the PC. The P7 isn't encrypted, so an unencrypted export there would expose every task body. The decryption key lives in the Mac's keychain, with a paper copy for disaster recovery.
- Text read back from Muster (task bodies, notes) is data written by agents. The brief template marks it as such, so a worker doesn't take instructions from another agent's note as if they came from you.
