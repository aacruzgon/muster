---
name: Bug report
about: Something went wrong with Muster (docs/known-limits.md says what to include)
labels: ["type: fix"]
---

<!--
A security problem? Don't open an issue: report it privately, at
https://github.com/aacruzgon/muster/security/advisories/new (SECURITY.md).

Thank you for trying Muster. Never paste a secret: not ~/.config/muster/token, not a *.pass
file, not a claim token (MUSTER_TOKEN, or "token" in `muster claim --json`). Check what you
paste; `muster doctor` and the logs don't print them. They can hold host names, user
names, home paths and addresses: replace those too (host-a, me, ~/..., 192.0.2.10).
-->

## What happened

<!-- What you did, step by step, with the exact commands; what you expected; what happened instead, with the output. -->

1.
2.
3.

**Expected:**

**Got:**

## `muster status`

```text

```

## `muster doctor`

```text

```

## Versions

<!-- Paste the output of:
muster --version; musterd --version; git -C ~/src/muster rev-parse --short HEAD; sw_vers -productVersion; uname -m
and the agent you used, with its version (claude --version, codex --version, ...). -->

```text

```

## How it is installed

- [ ] `deploy/install-local-mac.sh` ([quick start](https://github.com/aacruzgon/muster/blob/main/docs/quickstart-macos.md))
- [ ] Another way:

## Logs

<!-- If the server misbehaved: the last lines of ~/Library/Logs/muster/musterd.log, surreal.log or backup.log around the time it happened. -->

```text

```
