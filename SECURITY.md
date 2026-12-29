# Security policy

## Reporting a vulnerability

**Report a security problem privately, never in a public issue, pull request or discussion.** On this repository's **Security** tab, choose **Report a vulnerability**, or [open the form directly](https://github.com/aacruzgon/muster/security/advisories/new). You need a GitHub account. The report is visible to the maintainer and to you, not to the public.

Please include:

- what an attacker could do, and what access they need first;
- the steps to reproduce it, with the exact commands or requests, or the code at fault;
- the commit you tested (`git rev-parse --short HEAD`), your operating system, and how the server is set up: its `peer_check` mode, and what can reach it;
- a fix or a workaround, if you know one.

Leave out real secrets, such as tokens and passwords, and write [placeholders](docs/development/privacy.md#placeholders) for real hosts, users and addresses.

This is a small project: there is no promised response time and no bounty.

## Supported versions

Only the current `main` is supported, and fixes go there. If you run an older commit, check first whether the problem is still on `main`.

## What Muster protects

[Security](docs/security.md) describes the trust boundary. It is the machine: every process of your user on a machine that has a token is trusted, and can act for any agent there. That is by design, so it isn't a vulnerability by itself. A way past the server's peer check or its machine token is one.
