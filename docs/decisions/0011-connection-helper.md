# 0011. A helper process keeps the CLI's connection open

- **Status:** accepted
- **Date:** 2026-12-26

## Context

Each `muster` command is a process of its own, which opens a connection to `musterd`, uses it and closes it. Opening one costs a round trip before the request is sent. At home that is a few milliseconds of a command's 30 to 50 ([Gate 1](../spikes/gate-1-latency.md)). Away from home, over Tailscale, it is 80 to 150 ms, and a lost first packet costs a second. An agent's launcher makes about 20 such calls for a short task.

## Decision

Decided by the user on 2026-12-09 and 2026-12-26 ([#110](https://github.com/aacruzgon/muster/issues/110)).

1. **One helper per user and machine,** `muster helper`: a background process that keeps connections to `musterd` and makes requests over them for the user's `muster` commands. It isn't part of `rex-agent`, since not everyone uses Rex.
2. **Commands use it by themselves** for ordinary requests to a server on another machine, and the first starts it. `helper = "off"` in `config.toml` or `MUSTER_HELPER=off` turns it off.
3. **Three things stay direct:** requests to a server on the same machine, which save nothing; waits (`inbox --wait`), imports and exports, which would hold a place for long; and commands given a claim token over a descriptor, whose point is that no other process of the user's sees the token.
4. **`rex-agent` keeps calling the CLI,** and so uses the helper like anyone else. It has no client or socket of its own.
5. **The CLI stays in charge.** It makes the request's bytes, headers and idempotency key, and decides on retries, deadlines and exit codes. The helper makes one attempt, once, and says when it starts to write it. So whether a lost answer may have been applied is known exactly as it is without the helper.
6. **The helper can only save time.** Whatever is wrong with it before it writes a request, the command makes that request over its own connection, within the same deadline.

How it works is in [CLI and API](../cli-and-api.md#the-connection-helper), its protocol in [Versioning](../versioning.md#the-helpers-protocol), and what protects it in [Security](../security.md#the-helpers-socket).

Where the user left a detail open, these were chosen:

- **A command that starts the helper doesn't wait for it.** It makes its own request directly, so the first command after a pause is no faster, and hardly slower.
- **The helper forwards only to the server `config.toml` names, under `/v1`.** Otherwise any process that could open its socket could reach any host through it, a sandboxed one included.
- **An old helper ends when its program is replaced,** at the next command after a deploy. Its use alone would otherwise keep it running the old program for as long as a worker renews its lease.
- **A helper that can't connect ends too.** One started inside a sandbox without a network would otherwise stay in every other command's way.
- **`helper = "always"`** also uses it for a server on this machine reached over TCP. It is there for the tests and for measuring.

## Consequences

- One more process per user, idle most of the time, and a private protocol between two versions of the same binary.
- **On loopback it saves nothing,** as expected. Measured on the Mac on 2026-12-26, against a scratch `musterd` 0.2.0 and an in-memory SurrealDB with 20 tasks, 500 calls of each in shuffled order: `show` took 11.43 ms directly and 11.45 ms through a warm helper at the median (p95 12.77 and 12.66), and `ready` 11.64 and 11.68 ms (p95 12.77 and 12.95). Call by call, the median saving was 0.07 ms for `show` and 0.03 ms for `ready`, which is within the noise. The command that starts a helper took 11.43 ms, against 11.53 ms for a direct one beside it (60 of each), and the helper listened 13.1 ms after that command was launched. So the helper costs nothing where it can't help, and what it saves is the link's round trip.
- **The times and limits are provisional:** how long the helper and its connections stay, the keep-alive probes, and the counts. They are constants in one place, `crates/muster/src/helper.rs`, to be settled by measuring on Wi-Fi, over Tailscale and on a slow link, which is still to be done.
- **A kept connection can die silently,** when a network drops it or the server's host loses power. Probes find that while it is idle, within about 45 seconds. A command that comes sooner waits its whole 2.5-second attempt, then retries over its own connection within the 5-second deadline. If the server is gone too, it ends after those 5 seconds, not N7's 3: a request that was written may have arrived. The user accepted this on 2026-12-26, and [N7](../requirements.md#non-functional) names it as its one exception. Keeping the 3 seconds would have left a healthy server on a slow link about 0.2 seconds to be connected to again, or needed a second connection on every slow answer.

## Alternatives

- **`rex-agent` holds the connection** and serves it to its workers: no gain for anyone outside Rex, and the CLI's speed would depend on `rex-agent` running.
- **HTTP/2:** each command would still need a connection, or this helper.
- **TCP Fast Open:** it needs a system setting on the PC, and how it does from macOS through Tailscale is unknown.
