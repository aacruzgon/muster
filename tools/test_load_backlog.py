"""Tests of tools/load-backlog. Run: python3 -I -B -m unittest discover -s tools -p 'test_*.py' -v"""

from __future__ import annotations

import importlib.machinery
import importlib.util
import json
import os
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))


def load_module():
    path = os.path.join(HERE, "load-backlog")
    loader = importlib.machinery.SourceFileLoader("load_backlog", path)
    spec = importlib.util.spec_from_loader("load_backlog", loader)
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


m = load_module()


class FakeMuster:
    """The `muster` commands the loader runs, over a server in memory."""

    def __init__(self):
        self.projects: list[str] = []
        self.tasks: list[dict] = []
        self.links: list[tuple[str, str, str]] = []
        self.writes = 0

    def __call__(self, args: list[str], stdin: str) -> str:
        args = [a for a in args if a != "--json"]
        if args[:2] == ["project", "list"]:
            return json.dumps({"projects": [{"key": k} for k in self.projects]})
        if args[:2] == ["project", "add"]:
            self.writes += 1
            self.projects.append(args[2])
            return ""
        if args[0] == "show":
            return json.dumps({"links": [{"from": a, "kind": k, "to": b} for a, k, b in self.links if args[1] in (a, b)]})
        if args[0] == "link":
            self.writes += 1
            edge = (args[1], args[2], args[3])
            if edge in self.links:
                raise m.LoadError("the edge exists already")  # as the server refuses it
            if edge[1] == "parent_of" and any(k == "parent_of" and b == edge[2] for _, k, b in self.links):
                raise m.LoadError("task already has a parent")
            self.links.append(edge)
            return ""
        assert args[0] == "--project", args
        if args[2] == "list":
            return json.dumps({"tasks": self.tasks})
        assert args[2] == "create", args
        self.writes += 1
        flags, title = args[3 : args.index("--")], args[-1]
        task = {
            "id": f"{args[1]}-{len(self.tasks) + 1}",
            "title": title,
            "body": stdin,
            "labels": [f.removeprefix("--label=") for f in flags if f.startswith("--label=")],
            "flags": flags,
        }
        self.tasks.append(task)
        return json.dumps(task)


def task(n, origin, **extra):
    return {"record": "task", "id": f"muster-{n}", "title": f"task {n}", "body": f"body {n}", "kind": "task", "priority": 2,
            "labels": [origin, "x"], "acceptance": [], "files": [], **extra}


def link(a, kind, b):
    return {"record": "link", "from": f"muster-{a}", "kind": kind, "to": f"muster-{b}"}


def jsonl(*items):
    return "".join(json.dumps(x) + "\n" for x in items)


PROJECT = {"record": "project", "key": "muster", "name": "Muster"}
TASKS = [task(8, "gh:8", files=["a.rs"]), task(1000, "roadmap:phase-3", kind="epic"), task(1004, "roadmap:R1", priority=1)]
LINKS = [link(1000, "parent_of", 8), link(1000, "parent_of", 1004), link(1004, "relates_to", 8)]
FILE = jsonl(PROJECT, *TASKS, *LINKS)


def run(server, text=FILE, dry_run=False):
    return m.load(text, "muster", "Muster", server, dry_run, lambda _: None)


class Load(unittest.TestCase):
    def test_an_empty_server_gets_everything_with_its_own_ids(self):
        s = FakeMuster()
        self.assertEqual(run(s), {"tasks": 3, "tasks_there": 0, "links": 3, "links_there": 0})
        self.assertEqual(s.projects, ["muster"])
        self.assertEqual([t["id"] for t in s.tasks], ["muster-1", "muster-2", "muster-3"])
        self.assertEqual(s.tasks[0]["body"], "body 8")
        self.assertTrue({"--kind=task", "--priority=2", "--file=a.rs", "--body=-"} <= set(s.tasks[0]["flags"]))
        self.assertEqual(
            s.links,
            [("muster-2", "parent_of", "muster-1"), ("muster-2", "parent_of", "muster-3"), ("muster-3", "relates_to", "muster-1")],
        )

    def test_a_second_run_writes_nothing(self):
        s = FakeMuster()
        run(s)
        writes = s.writes
        self.assertEqual(run(s), {"tasks": 0, "tasks_there": 3, "links": 0, "links_there": 3})
        self.assertEqual(s.writes, writes)

    def test_only_what_is_new_is_made_and_linked(self):
        s = FakeMuster()
        run(s)
        bigger = jsonl(PROJECT, *TASKS, task(20, "gh:20"), *LINKS, link(1000, "parent_of", 20))
        self.assertEqual(run(s, bigger), {"tasks": 1, "tasks_there": 3, "links": 1, "links_there": 3})
        self.assertEqual(s.links[-1], ("muster-2", "parent_of", "muster-4"))

    def test_a_run_that_stopped_before_the_links_finishes_them(self):
        s = FakeMuster()
        run(s, jsonl(PROJECT, *TASKS, LINKS[0]))
        self.assertEqual(run(s), {"tasks": 0, "tasks_there": 3, "links": 2, "links_there": 1})
        self.assertEqual(len(s.links), 3)

    def test_relates_to_counts_either_way_round(self):
        s = FakeMuster()
        run(s)
        flipped = jsonl(PROJECT, *TASKS, link(8, "relates_to", 1004))
        self.assertEqual(run(s, flipped)["links_there"], 1)

    def test_a_task_moved_to_another_parent_keeps_its_own_and_the_rest_loads(self):
        s = FakeMuster()
        run(s)
        epic = task(1001, "roadmap:phase-4", kind="epic")
        moved = jsonl(PROJECT, *TASKS, epic, link(1001, "parent_of", 8), *LINKS[1:], link(1001, "relates_to", 8))
        for dry_run in (True, False, False):
            said: list[str] = []
            m.load(moved, "muster", "Muster", s, dry_run, said.append)
            self.assertEqual(len([x for x in said if x.startswith("left muster-1 under muster-2")]), 1, said)
        self.assertIn(("muster-2", "parent_of", "muster-1"), s.links)
        self.assertIn(("muster-4", "relates_to", "muster-1"), s.links)
        self.assertEqual(len(s.links), 4)

    def test_a_dry_run_writes_nothing(self):
        s = FakeMuster()
        self.assertEqual(run(s, dry_run=True), {"tasks": 3, "tasks_there": 0, "links": 3, "links_there": 0})
        self.assertEqual(s.writes, 0)

    def test_a_file_missing_a_linked_task_is_refused_before_any_write(self):
        s = FakeMuster()
        with self.assertRaises(m.LoadError):
            run(s, jsonl(task(20, "gh:20"), link(1000, "parent_of", 20)))
        self.assertEqual(s.writes, 0)

    def test_a_task_with_no_origin_or_a_shared_one_is_refused(self):
        for bad in (jsonl(task(1, "y")), jsonl(task(1, "gh:1"), task(2, "gh:1"))):
            s = FakeMuster()
            with self.assertRaises(m.LoadError):
                run(s, bad)
            self.assertEqual(s.writes, 0)

    def test_two_server_tasks_of_one_origin_are_refused(self):
        s = FakeMuster()
        run(s)
        s.tasks.append({"id": "muster-9", "labels": ["gh:8"]})
        with self.assertRaises(m.LoadError):
            run(s)


class Generated(unittest.TestCase):
    def test_what_backlog_to_muster_writes_loads(self):
        path = os.path.join(HERE, "backlog-to-muster")
        loader = importlib.machinery.SourceFileLoader("backlog_to_muster", path)
        b = importlib.util.module_from_spec(importlib.util.spec_from_loader("backlog_to_muster", loader))
        loader.exec_module(b)
        with open(os.path.join(HERE, "..", "docs", "roadmap.md"), encoding="utf-8") as f:
            road = b.parse_roadmap(f.read())
        issues = [{"number": 8, "title": "R2: x", "body": "", "labels": ["phase: 3"]}]
        lines = b.build(issues, road, {}, set(), "2026-12-10T00:00:00Z")
        s = FakeMuster()
        counts = run(s, "".join(b.dumps(x) + "\n" for x in lines))
        self.assertEqual(counts["tasks"], sum(x["record"] == "task" for x in lines))
        self.assertEqual(run(s, "".join(b.dumps(x) + "\n" for x in lines))["tasks"], 0)


if __name__ == "__main__":
    unittest.main()
