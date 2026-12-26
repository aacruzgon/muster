# Claude Code's folder trust prompt, as `rex capture --trim` shows it

Fixtures for `tools/test_rex_agent_trust.py` (#229). The `2.1.346-*` screens were captured on
2026-12-11 from Claude Code 2.1.346 in an 80-column Rex pane, each in a brand-new git worktree
that Claude Code had never trusted (no answer was given: Up, then Esc, then the tab closed):

| File | What |
| --- | --- |
| `2.1.346-no-selected.txt` | As it first appears: "No, exit" first and selected, a repository section, "enter to confirm" in lower case |
| `2.1.346-yes-selected.txt` | The same after one Down |
| `2.1.346-no-repository.txt` | A folder in no git repository (captured by the audit of #232): no repository section, "Yes, I trust this folder" |
| `2.1.346-add-dir.txt` | The `--add-dir` prompt for a worker's share folder outside its worktree (captured by the live test of #232 with the generic defaults; home folder renamed): "Yes, add it", no "enter to confirm" line but "To add it, press ↓ to Yes, then Enter (your text is kept) · esc to exit" |
| `2.1.346-wrapped.txt` | Long paths: the dialog drops its blank lines, both paths wrap at the pane's width, the repository path behind a `│` gutter |

The `2.1.358-*` screens were captured the same way on 2026-12-26, after `fanout`'s first live test
found its workers waiting at a prompt rex-agent didn't recognise (home folder renamed):

| File | What |
| --- | --- |
| `2.1.358-repository.txt` | A new worktree: "Trust this repository?", the repository's path, then "Opened from" and the worktree's |
| `2.1.358-yes-selected.txt` | The same after one Down |
| `2.1.358-wrapped.txt` | Long paths: both wrap, behind a `│` gutter |
| `2.1.358-folder.txt` | A folder in no repository: "Trust this folder?" and one path. A repository's own top folder gets the same |
| `2.1.358-add-dir.txt` | The `--add-dir` prompt: "No, start without it", "Yes, add it" |

The `old-*` screens are reconstructions of the wording before 2.1.346, from what rex-agent's
parser and its skill expected ("Accessing workspace:" or "Adding a new directory:", a path,
"Yes, ..." and "No, exit", "Enter to confirm"); no capture of them was kept.
