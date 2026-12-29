<!-- Title: "<type>(<scope>): <summary>", house style rule 20. It becomes the commit subject on main. -->

**Task:** <!-- the Muster task id, and the roadmap id if it has one, e.g. muster-12 (S4); else "docs" / "deps". Add "Fixes #N" only for a report from outside -->

## What and why

<!-- The problem, what changed, and the docs or ADRs that specify it. -->

## Checks

- [ ] `cargo fmt` and targeted tests pass (on the Mac, under `mac-cargo-lock`), CI is green, and anything CI can't check was run on the PC's scratch servers at low priority (docs/development/pull-requests.md#what-runs-where)
- [ ] Docs updated where the behaviour they describe changed
- [ ] No personal or setup details in the change, its commits or this text (`privacy_check.py`, docs/development/privacy.md)
- [ ] Every commit is signed, and signed off unless this is the owner's pull request (CONTRIBUTING.md)
- [ ] Touches only this lane's files, or the brief says why not

## Notes for the auditor

<!-- Where to look hardest: races, boundaries, anything you were unsure of. -->
