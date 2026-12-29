# Contributing

**Issues are welcome.** Report a bug, ask a question or suggest a change by [opening an issue](https://github.com/aacruzgon/muster/issues/new/choose). [Reporting a bug](docs/known-limits.md#reporting-a-bug) says what a bug report needs. Never paste a secret, such as a token or a password. Issues are for reports and suggestions: the project's own tasks live in Muster, not in issues, so its pull requests name a task and no issue.

**Report a security problem privately,** never in an issue or a pull request: the [security policy](SECURITY.md) says how.

**Code is welcome too.** For anything large, please open an issue first, so that we agree on the change before you spend time on it. Then:

1. [Sign every commit](#sign-every-commit).
2. [Sign off every commit](#sign-off-every-commit), with `git commit -s`.
3. [Keep real names and addresses out](docs/development/privacy.md#placeholders): in code, docs, commit messages, issues and pull requests, write the placeholders instead of your own hosts, addresses, users and home paths. Your name and email address as a commit's author, and in its sign-off, are fine.
4. Open a pull request against `main`. The [house style](docs/development/rust-style.md) says how the code and the commit messages should look. The labels, the audit and the Muster task in the template are the maintainer's to fill in.

**CI starts when the maintainer approves it.** This repository's Actions setting "Require approval for all external contributors" holds the checks on a pull request from outside the project until the maintainer has looked at the change. Nothing is wrong if they say they are waiting for approval.

## Sign every commit

Sign with an SSH, GPG or S/MIME key that is registered to your GitHub account, so that GitHub shows each commit as **Verified**. GitHub explains [how to set it up](https://docs.github.com/en/authentication/managing-commit-signature-verification). With an SSH key:

```sh
git config gpg.format ssh
git config user.signingkey ~/.ssh/id_ed25519.pub
git config commit.gpgsign true
```

Then add the same public key to your account as a **signing key**: an authentication key alone isn't enough.

## Sign off every commit

A sign-off is a line at the end of the commit message, which `git commit -s` writes for you:

```text
Signed-off-by: Your Name <someone@example.com>
```

It certifies the [Developer Certificate of Origin](https://developercertificate.org/), a short text worth reading once. In brief: you wrote the change or otherwise have the right to submit it under this project's licence, and you understand that the contribution and your sign-off are public and kept for good. The name and email address must be those of the commit's author; your GitHub `noreply` address is fine. To carry someone else's commit, keep them as its author, keep their sign-off and add your own below it. A commit made on github.com must be by whoever opened the pull request, since GitHub signs it with its own key and not with its author's.

**If an AI assistant wrote some of it**, you still sign it off yourself, after reading it: you are the one who answers for it. An agent must never add a `Signed-off-by:` line, since only a person can certify the DCO. This is [the Linux kernel's rule](https://docs.kernel.org/process/coding-assistants.html) too.

CI checks both rules on every commit of a pull request, merge commits included. In the pull requests they open themselves, the repository owner (whose agents commit as the owner) and Dependabot need a signature but no sign-off.

The commands below compare your branch with this repository, as the remote `upstream`. In a clone of your fork, `origin` is the fork, so add it once:

```sh
git remote add upstream https://github.com/aacruzgon/muster.git
```

To check your branch before you push:

```sh
git fetch upstream
python3 -I -B .github/scripts/signoff_check.py --base upstream/main
```

To sign and sign off the commits a branch already has, and then update your pull request:

```sh
git fetch upstream
git rebase --signoff -S upstream/main
git push --force-with-lease
```

That is also the way to catch up with `main`. GitHub's "Update branch" button makes a merge commit without a sign-off, so the check fails whoever presses it, the maintainer included. In the same way, a suggestion that the maintainer applies to your pull request fails the check: make the suggested change yourself, in a commit you sign off.

## Licence

Muster is under the [Apache License 2.0](LICENSE) ([what that means](README.md#licence)). Your contribution comes in under the same licence, as its section 5 says, and you keep your copyright. There is no other agreement to sign.
