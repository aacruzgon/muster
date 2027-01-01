# Personal and setup details

This repository is written to be read by anyone, history included. So **nothing committed or posted to GitHub names a real detail of anyone's setup.** That covers code, comments, docs, tests, fixtures, golden files and images, commit messages, branch names, and the titles, bodies and comments of pull requests and issues. It holds for a quoted log or a command's output too: replace the details before you paste it.

A detail is anything that says who runs Muster, where or on what:

- the live server's address and port;
- a tailnet's addresses (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`) and its name, and a home network's addresses;
- the real names of hosts and machines, and lists of someone's devices;
- names of accounts and users, email addresses, and session names made from them;
- paths under a real home directory;
- the names of other private repositories.

This repository's own `owner/name` on GitHub is public with it and may be written. The files were cleaned of real details in [#1144](https://github.com/aacruzgon/muster/pull/1144). One is left: the labels of this deployment's LaunchAgents, and their plists' file names, hold an account's name, since a rename means reinstalling running jobs. Don't copy it into anything else.

## Placeholders

Use these and no others, so that every example reads alike:

| For | Write |
| --- | --- |
| The server | `musterd.example`, `http://musterd.example:7070`; 7070 is the examples' port, whatever a real server uses |
| A host | `host-a`, `host-b`; where only the kind of machine matters, `mac` and `pc` |
| An address | `192.0.2.10`, or any in `192.0.2.0/24`; `2001:db8::1` for IPv6 |
| An address that code must take for a tailnet's | `100.64.0.1`, or any in `100.64.0.0/24`; `100.127.255.254` for the end of the range; `fd7a:115c:a1e0::1` |
| A host's name in a tailnet | `host-a.tailnet.example`; `host-a.tailnet.ts.net` where code needs the real suffix |
| A home directory | `~/...`; `/Users/me/...` or `/home/me/...` where the path must be absolute |
| A user or an account | `me`, `someone` |
| An agent or a session | `mac:worker`, `host-a:worker`, `mac:orch-5e` |
| An email address | `someone@example.com` |
| Another repository | `someone/project` |

## The check

[`.github/scripts/privacy_check.py`](../../.github/scripts/privacy_check.py) looks for such details in what a change **adds**, so what is already here doesn't fail it. In CI it is a step of the required job `links`, and reads the lines a pull request adds, the paths it creates, the messages of its commits, and its title and body. Run it yourself before you push, and on any text before you post it:

```sh
# what the branch adds
python3 -I -B .github/scripts/privacy_check.py --base origin/main
# a body, a comment, a report
python3 -I -B .github/scripts/privacy_check.py --text body.md
```

`--base` also reads uncommitted changes to tracked files (`git add` a new file first).

It finds tailnet addresses and names, home directories, session names such as `<host>:<user>-5e` and email addresses anywhere, and private network addresses in Markdown and in texts for GitHub. Those two it reads both as written and as shown, so a name is found behind Markdown's backslashes too (`host\_a`). It says where and which kind, never what it matched, because CI's logs are public too: each part of a path that holds a detail is printed as its kind.

**When it finds something**, write a placeholder. If you had already pushed the detail, in a file or in a commit's message, it stays in the branch's history, which a merge keeps, and a message goes on failing the check: say so in your report, so that the orchestrator can decide whether to start again with a new pull request from a clean branch. That keeps it out of `main` only. GitHub still serves a closed pull request's commits (`refs/pull/<n>/head`), and only its support can remove them, so run the check before you push. For a title or a body, edit the text and then push: a push checks the new text, while re-running the job reads the old one again.

### The private list

The script can't contain the names it should find, so it knows only patterns. The names themselves (hosts, accounts, a tailnet's name, other repositories) come from outside the repository, one per line. A `#` at the start of a line or after a space begins a comment. A name counts as a whole word in any case, and is found inside `<name>-5e` or `<name>.local`, but not inside a longer word: list `myhost` and `myhostname` separately. It needs 3 characters or more. There are two places for the list, and the script reads both:

- **`~/.config/muster/privacy-names`**, a file on each machine where agents work, for runs by hand (`PRIVACY_NAMES_FILE` names another).
- **The repository's Actions secret `PRIVACY_NAMES`**, for CI. The owner sets it from the same file:

  ```sh
  gh secret set PRIVACY_NAMES < ~/.config/muster/privacy-names
  ```

It is a secret and not a variable because GitHub masks a secret in logs and never shows it again. GitHub [passes no secret](https://docs.github.com/en/actions/how-tos/write-workflows/choose-what-workflows-do/use-secrets) to a run started from a fork or by Dependabot, and an unset one reads as an empty string. The check then says that it has no private list, and still runs its patterns.

### False positives

First try a placeholder. If the text has to stay, add a line to [`.github/privacy-allow.txt`](../../.github/privacy-allow.txt): the kind, the file, the exact text and the reason, separated by tabs. It allows that text, for that kind, in that file only, and the auditor reads it like any other change. For a message already pushed, the file is `commit <hash>`, with the hash as the check prints it. Reword a pull request's title or body instead. A match on the private list can't be allowed there, since the entry would publish the name: the owner corrects the list.

### What it can't see

- Images and other files git takes for binary, UTF-16 text and `-diff` in `.gitattributes` included. It lists them, so look at each one.
- Branch names, comments and issues, and the title and body of Dependabot's pull requests.
- The name and email address of a commit's author and committer. Git writes them into every commit from the user's own settings, so they are the user's decision and nothing an agent can replace with a placeholder ([#1136](https://github.com/aacruzgon/muster/pull/1136)). For the same reason the check skips a `Signed-off-by:` line that repeats either of them ([Contributing](../../CONTRIBUTING.md#sign-off-every-commit)); it reads anyone else's.
- A detail added in one commit and removed in a later one.
- Public IP addresses, private IPv6 addresses other than a tailnet's (`fd00::/8`, `fe80::/10`), Windows home paths, and percent-encoded text (`mac%3A...`).
- A name that is on no list, such as a new machine's.

These are for the author and [the auditor](audit.md#code-audits) to check.
