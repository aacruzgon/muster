Audit pull request #{pr} (`{branch}`, task `{id}`) at `{head}`, by the audit procedure in `docs/development/audit.md`.

- Head: `git rev-parse HEAD` in your worktree must print `{head}`. If the branch has moved on, stop and say so in your report: the orchestrator reports the new head, which voids this round, and a new audit task follows once CI passes.
- Scope: `gh pr diff {pr}` and `git diff origin/main...HEAD`, in your own worktree, which starts at the pull request's head.
- Specified by: the docs and ADRs the pull request's body names, and the task itself (`muster show {id} --notes`).
- The author's report: the run report in `muster show {id}`.
- Look hardest at: what the pull request's "Notes for the auditor" name, and whatever they leave out.
- Checks: read CI's results for the head (`gh pr checks {pr}`), and run what `docs/development/pull-requests.md` allows on your machine ("What runs where").
- A question only the user can answer: `muster decision raise {id} --question "<text>"`, before your verdict. The run waits for the answer before the merge.
- Report: a comment on the pull request, with the head you audited: `rex-agent comment {pr} --body-file <file>`, the file in your worktree or share folder. If it refuses, put the report in your final message and say so; never post it as the owner.

Then end the round in one of three ways, as "Verdicts" in `docs/development/audit.md` says:

1. **No must-fix finding, and you pushed nothing.** Set the `audit` status to `success` on `{head}`, swap the label for `audit: passed`, and pass the step: `muster step pass {id} audit --evidence head={head}`.
2. **You fixed what you found.** Push the fixes, each with a test that fails first, all at once: `git push origin HEAD:{branch}`. Then report the head you pushed, with your claim: `muster step head {id} --head "$(git rev-parse HEAD)"`. You are now an author of it, so set no `success` and give no verdict: a fresh auditor takes the next round.
3. **A must-fix finding is left for the author.** Set the `audit` status to `failure` on `{head}`, swap the label for `audit: changes`, and fail the step: `muster step fail {id} audit --reason "<the findings, in a line each>"`. If you also fixed something, push it and report its head after this, never before.

Leave this task open and stop: the orchestrator closes it. Never merge.
