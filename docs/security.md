# Security

The trust boundary is the machine: a request from the Mac or the PC with that machine's token is trusted, and nothing else is accepted. Agent names inside a machine are taken at their word. Claim tokens stop agents from trampling each other by mistake; they aren't meant to stop a hostile agent on a trusted machine.

## Who can reach what

- **The network.** `musterd` listens only on the PC's tailnet address. It also asks the local Tailscale daemon who each connecting peer is, and refuses any node other than `alans-macbook-pro` and `acruzdebian`. A leaked token is then useless from anywhere else.
- **Machine tokens.** Each machine has a 256-bit token in `~/.config/muster/token` (mode 600), sent as `Authorization: Bearer`. The server stores only their hashes. `muster admin token rotate mac` issues a new one; the old token stops working at once.
- **Agent identity.** Every request names its agent, such as `mac:w-build-3`, and the machine part must match the token's machine. A claim is therefore always made on the machine where the worker runs: `rex-agent --host debian spawn --task` runs the claim on Debian, as it already runs the spawn there. Events record both, so the history says which machine did what, even if an agent misnamed itself.

## SurrealDB credentials

- The root user is used once, at setup, to create the namespace, the database and two database-level users: `musterd` (editor) and `muster_admin` (owner, for migrations and deploys). Its password lives in `/etc/muster/root.pass` (mode 600, owned by root) and is needed only for that first setup and for disaster recovery. `muster_admin`'s password is in `~/.config/muster/admin.pass` on the PC (mode 600), so `muster admin migrate` and `deploy` run without sudo.
- `musterd` connects as a database-level user with the editor role on `muster/main`, defined with `DEFINE USER musterd ON DATABASE ... ROLES EDITOR`. It can't touch other namespaces or define users.
- The `musterd` password reaches the service through systemd's `LoadCredential=`, never through an environment variable or the command line.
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
