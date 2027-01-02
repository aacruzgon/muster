# Answers of GitHub's

What `muster report github` is tested on ([CI results as events](../../../../docs/ci-events.md#testing)). No test asks GitHub.

- **Recorded** from this repository's own pull requests on 2026-12-29, read-only, with `gh` 2.107.0: `green`, `failed`, `cancelled-beside-a-drafts-skipped`, `macos-queued`, `rerun` (a re-run of the failed jobs: queued, under way, and cancelled; `0-before` is put together from the recorded first attempt), `pulls.json` and the `listen` and `event` files. They are cut to the fields that the reporter reads, and the repository's name is replaced by [a placeholder](../../../../docs/development/privacy.md#placeholders).
- **Made by hand** from `rerun/3-completed`: every folder that starts with `handmade-`. Each file says so in its `_handmade` field. So do `handmade-comments.json` and `handmade-review.json`, which have the fields that the queries for people's comments ask for.

In `rerun` and the `handmade-` folders, `jobs-latest.json` and `jobs-all.json` are the macOS run's, with `filter=latest` and `filter=all`. The CI run beside it passed, and the tests take its jobs from `green`.
