# 0007. No guarantee depends on Rex, Tailscale or one host; the API compresses both ways; `/v1` ships at Gate 3

- **Status:** accepted
- **Date:** 2026-11-26

## Context

Muster was designed for one deployment: Claude Code and Codex agents on the Mac and the Debian PC, the server on the PC, every request checked by Tailscale, and every claim tied to a `rex-agent` worker. ADR 0001 chose the PC as its host, and ADR 0006 already made notices independent of any one terminal or tool. The rest of the design still assumed all three:

- **Without Rex,** nothing renewed a lease or gave a task back when its agent died; the CLI could do it by hand, but no launcher did it for a command in an ordinary terminal. An agent's record named Rex (`rex_agent_run`), and its kind could only be `claude`, `codex` or `human`.
- **Without Tailscale,** nothing could connect: `musterd`'s peer check asks the Tailscale daemon about every request, loopback included, and its bind check takes only Tailscale's range and `127.0.0.1` for tests. With no daemon every request is answered 503 (exit 6); with one, a loopback caller isn't a tailnet node (exit 8).
- **The docs stated the PC** as the product's server, not as this deployment's choice.

Separately, the API sent every body uncompressed, in both directions, and the 4 MiB body cap counted the bytes received.

## Decision

Decided by the user on 2026-11-26. [Muster without Rex](../without-rex.md) is the guide; each part below links its full description.

1. **Rex is first class, but no guarantee depends on Rex, Tailscale or the PC.** Rex keeps the deepest integration: `rex-agent spawn --task` and `--next`, renewal from the workers' hooks, release the moment a worker dies, the Codex watcher, `fanout`, the `status` task column and the `rex` push adapter. Without Rex, Tailscale or the PC you lose convenience, not correctness. Muster's own model (agents, claims, notices, hosts) is described tool- and host-neutrally, and Rex, Tailscale and the PC appear as this deployment's choices and as adapters ([Overview](../overview.md#goals), F18).
2. **The server runs on any Linux or macOS host.** The PC is this deployment's. Per-OS details stay (`IP_FREEBIND` on Linux, the bind retry on macOS, systemd or launchd). Windows is out of scope, as a server and as a client ([Overview](../overview.md#non-goals)).
3. **`muster run`, the terminal-neutral launcher** (F17, [CLI and API](../cli-and-api.md#muster-run)). `muster run --task ID | --next -- COMMAND` claims the task, runs the command with the claim in its environment, renews every third of the lease, and closes, blocks or releases the task when the command exits. Its report comes from the file `MUSTER_REPORT` names, so an interactive command keeps the terminal. If `muster run` itself dies, the lease expires as usual.
4. **Neutral agent names before `/v1`** ([Data model](../data-model.md#the-agents-migration)). An agent records the launcher that started it and its run there (`launcher`, `run`, and the `Muster-Agent-Launcher` header beside `Muster-Agent-Run`), and its kind may be `other`. A named agent that sends no kind is recorded as `other`; only the unnamed agent at a terminal, `<machine>:human`, is `human`.
5. **A pluggable peer check** ([Security](../security.md#peer-check-modes), [Topology](../topology.md#peer-check-modes)). `peer_check` in `musterd.toml` is one of:
   - `tailscale`, the default and this deployment's: today's check, unchanged and as strict;
   - `local`, for one machine: `127.0.0.1`, a Unix socket in a directory of mode 700, or both, with the machine token required on each;
   - `token`, behind the user's own VPN or a TLS reverse proxy: a non-loopback plain-HTTP bind needs `allow_plain_http = true`, and the CLI takes `https://` (rustls).

   No mode binds `0.0.0.0`, each refuses the other modes' keys, and the machine token is required in every mode.
6. **The API compresses both ways, when asked** ([CLI and API](../cli-and-api.md#compression)). Answers over 1 KiB are compressed for a client that asks, with zstd preferred and gzip only for a client that doesn't offer zstd. The claim's answer, which carries the token, and the stream are never compressed. Request bodies may be zstd or gzip, and the CLI sends zstd above 1 KiB. The 4 MiB cap counts decompressed bytes and stops with 413 as soon as it passes; a zstd window over 8 MiB is 413 too. An unknown encoding is 415, after which the CLI retries uncompressed. Phase 4's load test records the database's size on disk, from which storage compression is decided.
7. **`/v1` ships at Gate 3** ([Versioning](../versioning.md#cli-and-server-compatibility)). Until then the contract may still change; from then on, `/v1`'s compatibility rules hold. Gate 3 also requires one real project run on a single machine in `local` mode under `muster run`, with no Rex and no Tailscale, so that the principle is tested ([Roadmap](../roadmap.md#phase-3-rex-agent-integration)).

## Consequences

- Five Phase 3 tasks, beside the `rex-agent` lane: K12 (neutral agent names, and the migration `0003_agents.surql`), K13 (exit 1's `too-large`, 413, and `unsupported-encoding`, 415), D6 (the peer-check modes), D7 (compression) and C4 (`muster run`). K12, K13 and D7 change what `/v1` carries, so they are conditions of Gate 3 ([Roadmap](../roadmap.md#outside-this-setup)).
- Requirements F17 (`muster run`) and F18 (host and peer-check neutrality) ([Requirements](../requirements.md)).
- An agent's kind is a request value, sent in a header and shown in no response, so it isn't one of `/v1`'s growing sets; `other` must exist when `/v1` ships ([Versioning](../versioning.md#cli-and-server-compatibility)).
- Every server answers an encoding it doesn't take with 415, which the CLI's retry relies on: a server built before D7 would parse compressed bytes as JSON and answer 422. Since `/v1` ships at Gate 3, every `/v1` server has D7.
- A body over the cap is answered 413, not 422 as today.
- `local` and `token` modes trust the network less than `tailscale` mode does, so the machine token carries more of the weight: in `token` mode, a leaked token works from anywhere that reaches the address until it is rotated ([Security](../security.md#peer-check-modes), [Risks](../risks.md)). Mutual TLS for `token` mode is an open item.
- This deployment is unchanged: `tailscale` mode, the PC, the Mac and `rex-agent`. Its rex-only unit settings (`acruzgon`, no `PrivateTmp=`, `ReadWritePaths=-%h/.claude/rex-agent`) are labelled as such, so a deployment without the `rex` adapter can tighten them ([Operations](../operations.md#deployment-and-operations)).
- Without Rex, a dead agent's task waits for its lease to expire unless a launcher (`muster run`) watched it, and there is no fan-out and no task column ([Muster without Rex](../without-rex.md#what-is-lost-without-rex)).

## Alternatives considered

- **Keep Rex, Tailscale and the PC as requirements.** That was simplest for this deployment, but it left Muster usable nowhere else, and it hid the fact that nothing in the model needs them. Labelling them as this deployment's costs a few sentences and a peer-check setting.
- **Bare loopback with no token for one machine.** Every local process, of every user, can reach `127.0.0.1`, so the token is what keeps other users out. On the socket the token names the machine, as on every listener.
- **Allow `token` mode on any address without a flag.** A plain-HTTP bind on a network that doesn't encrypt would send every token in the clear. `allow_plain_http = true` makes the operator say that the network does encrypt.
- **Capture `muster run`'s report from the command's stdout.** That means piping the output, which breaks interactive programs. A report file doesn't.
- **gzip only, or compression only one way.** zstd compresses better and faster, gzip stays for clients that offer only gzip, and long request bodies (`import`, reports) gain as much as long answers.
- **Let the CLI detect an older server's 422.** Since `/v1` ships at Gate 3 with D7, no `/v1` server answers compressed bytes with 422, so a 415 is enough.
