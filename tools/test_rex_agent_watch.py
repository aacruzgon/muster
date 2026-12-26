"""Tests that a spawn subscribes the orchestrator without undoing a change made to the same
subscription at the same moment (#217): `orchestrator_watch` reads the subscriptions and has the
server add the missing default kinds in one transaction (`muster watch --add`), and writes the
whole subscription from what it read only against a server or CLI that doesn't know `--add`.
`muster` is a stand-in that keeps subscriptions as `musterd` does; nothing else is called."""

import json
import subprocess

import test_rex_agent_codex_launch as launch

DEFAULTS = ["ready", "blocked", "closed", "expired"]
# What `muster --json watch --add` prints on standard error, exit 1, for a server built before the
# request's `add` field, and what a CLI built before the option prints.
OLD_SERVER = ("unknown field `add`, expected one of `project`, `notices`, `expires_at`")
OLD_CLI = "unexpected argument '--add' found"


class Muster:
    """The orchestrator's subscriptions, {project or None: (kinds, until)}, behind `muster`.
    BETWEEN runs once, after the first read: the user's change at the same moment."""

    def __init__(self, subs=None, refuses_add=None, between=None):
        self.subs = {p: (list(kinds), until) for p, (kinds, until) in (subs or {}).items()}
        self.refuses_add, self.between, self.calls = refuses_add, between, []

    def answer(self, args, out=None, code=0, detail=None):
        err = json.dumps({"code": code, "detail": detail}) + "\n" if detail else ""
        return subprocess.CompletedProcess(args, code, json.dumps(out) if out else "", err)

    def view(self, project):
        kinds, until = self.subs[project]
        v = {"agent": "mac:orch", "notices": kinds}
        v.update({"project": project} if project else {})
        v.update({"expires_at": until} if until else {})
        return v

    def __call__(self, args):
        self.calls.append(args)
        words = [a for a in args if a != "--json"]
        if words == ["watch", "--show"]:
            shown = {"subscriptions": [self.view(p) for p in self.subs]}
            if self.between:
                between, self.between = self.between, None
                between(self.subs)
            return self.answer(args, shown)
        project = words[words.index("--project") + 1]
        kinds = [words[i + 1] for i, w in enumerate(words) if w == "--notice"]
        until = words[words.index("--until") + 1] if "--until" in words else None
        if "--add" in words:
            if self.refuses_add:
                code, detail = self.refuses_add
                return self.answer(args, code=code, detail=detail)
            had, until = self.subs.get(project, ([], None))
            kinds = had + [k for k in kinds if k not in had]
        self.subs[project] = (kinds, until)
        return self.answer(args, self.view(project))

    def writes(self):
        return [a for a in self.calls if "--show" not in a]


class WatchTest(launch.Base):
    def watch(self, muster):
        return self.ra.orchestrator_watch(muster, "p")

    def kinds(self, muster, project="p"):
        return sorted(muster.subs[project][0])

    def test_a_change_made_between_the_read_and_the_write_is_kept(self):
        def user(subs):
            subs["p"] = (["ready", "health", "step"], "2027-01-01T00:00:00Z")

        m = Muster({"p": (["ready"], None)}, between=user)
        said = self.watch(m)
        self.assertEqual(self.kinds(m), sorted(DEFAULTS + ["health", "step"]))
        self.assertEqual(m.subs["p"][1], "2027-01-01T00:00:00Z")
        # What it says is what the server answered, the user's kinds with it.
        self.assertIn("health", said)
        self.assertIn("(added blocked, closed, expired)", said)

    def test_a_subscription_removed_in_between_is_made_whole(self):
        # As if the spawn had read after the removal: every default, not only those that were
        # missing before it.
        m = Muster({"p": (["ready"], None)}, between=lambda subs: subs.pop("p"))
        self.watch(m)
        self.assertEqual(self.kinds(m), sorted(DEFAULTS))

    def test_its_own_kinds_and_end_are_kept_and_one_write_is_made(self):
        m = Muster({"p": (["claimed", "ready"], "2027-01-01T00:00:00Z")})
        self.watch(m)
        self.assertEqual(self.kinds(m), sorted(DEFAULTS + ["claimed"]))
        self.assertEqual(m.subs["p"][1], "2027-01-01T00:00:00Z")
        (write,) = m.writes()
        self.assertIn("--add", write)

    def test_with_none_it_makes_one(self):
        m = Muster()
        self.assertEqual(self.watch(m), "watching p for ready, blocked, closed, expired "
                                        "(added ready, blocked, closed, expired)")
        self.assertEqual(m.subs["p"], (DEFAULTS, None))

    def test_kinds_the_every_project_subscription_has_arent_added(self):
        m = Muster({None: (["ready", "closed"], None)})
        self.watch(m)
        self.assertEqual(self.kinds(m), ["blocked", "expired"])
        self.assertEqual(self.kinds(m, None), ["closed", "ready"])

    def test_with_nothing_missing_nothing_is_written(self):
        m = Muster({None: (["ready", "closed"], None), "p": (["blocked", "expired"], None)})
        self.assertIn("already watching p", self.watch(m))
        self.assertEqual(m.writes(), [])

    def test_a_server_or_cli_without_add_gets_the_whole_subscription(self):
        for detail in (OLD_SERVER, OLD_CLI):
            m = Muster({"p": (["claimed", "ready"], "2027-01-01T00:00:00Z")},
                       refuses_add=(1, detail))
            said = self.watch(m)
            self.assertEqual(m.subs["p"], (["claimed", "ready", "blocked", "closed", "expired"],
                                           "2027-01-01T00:00:00Z"), detail)
            self.assertEqual(["--add" in w for w in m.writes()], [True, False], detail)
            self.assertIn("(added blocked, closed, expired)", said)

    def test_any_other_failure_writes_nothing_more(self):
        # A server that can't be reached may have added the kinds, and one that refuses for
        # another reason knows `--add`: a write of what was read could undo a change.
        for code, detail in ((6, "can't reach the server"), (3, "there is no project p"),
                             (1, "p isn't a project key"), (6, OLD_SERVER)):
            m = Muster({"p": (["ready"], None)}, refuses_add=(code, detail))
            said = self.watch(m)
            self.assertEqual(said, "not subscribed (%s, exit %d)" % (detail, code))
            self.assertEqual(len(m.writes()), 1, detail)
            self.assertEqual(m.subs["p"], (["ready"], None), detail)


if __name__ == "__main__":
    import unittest
    unittest.main()
