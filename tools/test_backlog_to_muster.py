"""Tests of tools/backlog-to-muster. Run: python3 -I -B -m unittest discover -s tools -p 'test_*.py' -v"""

from __future__ import annotations

import contextlib
import importlib.machinery
import importlib.util
import io
import json
import os
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
ROADMAP = os.path.join(HERE, "..", "docs", "roadmap.md")


def load():
    path = os.path.join(HERE, "backlog-to-muster")
    loader = importlib.machinery.SourceFileLoader("backlog_to_muster", path)
    spec = importlib.util.spec_from_loader("backlog_to_muster", loader)
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


b = load()

SNIPPET = """\
## Gate A: the docs are audited

| Id | Scope | Checks |
| --- | --- | --- |
| A1 | Every doc | Consistency |

## Phase 2: leases

| Id | Lane | Task | Depends on | Owns | Role |
| --- | --- | --- | --- | --- | --- |
| O1 | ops | Units | Gate 1 | `deploy/x` | build |

**Gate 2's status: passed on 2026-12-10.**

## Phase 3: rex-agent integration

Phase three, in one paragraph. See [Notices](notices.md#kinds).

| Id | Task | Depends on | Owns | Role |
| --- | --- | --- | --- | --- |
| K1 | The contract, issue #7 | Gate 2 | `crates/a/{x,y}.rs` | deep |
| R1 | Spawn it. More text | K1, O1 | `rex-agent` | build |
| R2 | Renew it | R1, `K9` | `rex-agent` | build |
| R3 | Later | R2, Gate 3 | | quick |

## Phase 4: scale

Independent tasks: `import`, `graph`, `rex-agent fanout`, the Rex agent picker's task title, and the load test at full scale, which measures.

Open items, for this phase.

## Roles
"""

ISSUES = [
    {"number": 7, "title": "Pick a thing", "body": "Why.", "labels": [{"name": "decision"}, {"name": "phase: 3"}], "createdAt": "2026-12-01T00:00:00Z"},
    {"number": 9, "title": "R2: renew badly", "body": "", "labels": ["type: fix", "finding: should-fix", "phase: 3"]},
    {"number": 12, "title": "Someday (not scheduled)", "body": "x", "labels": ["type: refactor"]},
]


def make(done=(), issues=ISSUES, text=SNIPPET, registry=None):
    road = b.parse_roadmap(text)
    reg = {} if registry is None else registry
    return b.build(issues, road, reg, set(done), "2026-12-10T00:00:00Z"), reg


def by_id(lines):
    return {x["id"]: x for x in lines if x["record"] == "task"}


def edges(lines):
    return {(x["from"], x["kind"], x["to"]) for x in lines if x["record"] == "link"}


class Roadmap(unittest.TestCase):
    def test_reads_rows_from_phase_three_on_and_the_earlier_ids(self):
        road = b.parse_roadmap(SNIPPET)
        self.assertEqual([r["id"] for r in road["rows"]], ["K1", "R1", "R2", "R3"] + [f"P4-{x}" for x in ("import", "graph", "fanout", "picker", "load")])
        self.assertEqual(road["earlier"], {"A1", "O1"})
        self.assertEqual(road["gates_passed"], 2)
        self.assertEqual({r["id"]: r["lane"] for r in road["rows"]}["K1"], "contract")

    def test_phase_four_must_still_be_named(self):
        with self.assertRaises(b.BacklogError):
            b.parse_roadmap(SNIPPET.replace("the load test at full scale", "something"))

    def test_the_real_roadmap_parses(self):
        with open(ROADMAP, encoding="utf-8") as f:
            road = b.parse_roadmap(f.read())
        ids = {r["id"] for r in road["rows"]}
        self.assertTrue({"K11", "K15", "R1", "R2", "R3", "R4", "R5", "O3", "K12", "K13", "D6", "D7", "C4"} <= ids)
        self.assertGreaterEqual(road["gates_passed"], 2)
        self.assertIn("X1", road["earlier"])
        self.assertTrue(all(r["text"] for r in road["rows"]))


class Build(unittest.TestCase):
    def test_ids_are_the_issue_numbers_and_rows_come_from_the_registry(self):
        lines, reg = make()
        tasks = by_id(lines)
        self.assertTrue({"muster-7", "muster-9", "muster-12"} <= set(tasks))
        self.assertEqual(reg["epic:phase-3"], 1000)
        self.assertEqual(tasks["muster-1000"]["kind"], "epic")
        self.assertEqual(tasks[f"muster-{reg['row:R1']}"]["title"].split(":")[0], "R1")
        self.assertEqual(lines[0]["record"], "project")
        self.assertEqual(lines[0]["next_number"], max(reg.values()) + 1)

    def test_issue_fields(self):
        t = by_id(make()[0])
        self.assertIn("gh#7 https://github.com/aacruzgon/muster/issues/7", t["muster-7"]["body"])
        self.assertTrue(t["muster-7"]["body"].endswith("Why.\n"))
        self.assertEqual(t["muster-7"]["kind"], "question")
        self.assertEqual(t["muster-7"]["created_at"], "2026-12-01T00:00:00Z")
        self.assertIn("decision", t["muster-7"]["labels"])
        self.assertIn("phase:3", t["muster-7"]["labels"])
        self.assertIn("gh:7", t["muster-7"]["labels"])
        self.assertEqual((t["muster-9"]["priority"], t["muster-9"]["kind"]), (1, "bug"))
        self.assertEqual((t["muster-12"]["priority"], t["muster-12"]["kind"]), (4, "chore"))
        self.assertEqual(t["muster-12"]["created_at"], "2026-12-10T00:00:00Z")

    def test_dependencies_and_gates(self):
        lines, reg = make()
        n = {k.split(":")[1]: f"muster-{v}" for k, v in reg.items() if k.startswith("row:")}
        e = edges(lines)
        self.assertIn((n["K1"], "blocks", n["R1"]), e)
        self.assertIn((n["R1"], "blocks", n["R2"]), e)
        self.assertIn((n["R2"], "blocks", n["R3"]), e)
        # O1 is an earlier row, Gate 2 has passed, `K9` is a code span: no edges for them
        self.assertEqual(len([x for x in e if x[1] == "blocks" and x[2] == n["R1"]]), 1)
        self.assertEqual([x for x in e if x[1] == "blocks" and x[2] == n["K1"]], [("muster-7", "blocks", n["K1"])])  # only the decision issue

    def test_an_unknown_row_is_an_error_and_a_future_gate_is_no_edge(self):
        lines, reg = make()
        n3 = f"muster-{reg['row:R3']}"
        self.assertEqual({x for x in edges(lines) if x[2] == n3 and x[1] == "blocks"}, {(f"muster-{reg['row:R2']}", "blocks", n3)})
        self.assertIn("Gate 3", by_id(lines)[n3]["body"])
        with self.assertRaises(b.BacklogError):
            make(text=SNIPPET.replace("K1, O1", "K1, Q77"))

    def test_done_rows_are_left_out_and_satisfy_their_dependants(self):
        lines, reg = make(done={"K1"})
        tasks = by_id(lines)
        self.assertNotIn("row:K1", reg)
        self.assertEqual([t for t in tasks.values() if t["title"].startswith("K1:")], [])
        self.assertEqual([x for x in edges(lines) if x[1] == "blocks" and x[2] == f"muster-{reg['row:R1']}"], [])

    def test_epics_parent_their_rows_and_issues(self):
        lines, reg = make()
        e = edges(lines)
        self.assertIn(("muster-1000", "parent_of", f"muster-{reg['row:R2']}"), e)
        self.assertIn(("muster-1000", "parent_of", "muster-7"), e)
        self.assertIn((f"muster-{reg['epic:phase-4']}", "parent_of", f"muster-{reg['row:P4-graph']}"), e)
        self.assertNotIn(("muster-1000", "parent_of", "muster-12"), e)

    def test_issues_a_row_names(self):
        lines, reg = make()
        e = edges(lines)
        # K1 names issue #7, a decision: it blocks the row
        self.assertIn(("muster-7", "blocks", f"muster-{reg['row:K1']}"), e)
        # #9's title starts with R2: related, not blocking
        self.assertIn((f"muster-{reg['row:R2']}", "relates_to", "muster-9"), e)

    def test_rows_text_links_and_files(self):
        lines, reg = make()
        k1 = by_id(lines)[f"muster-{reg['row:K1']}"]
        self.assertEqual(k1["files"], ["crates/a/x.rs", "crates/a/y.rs"])
        self.assertIn("contract", k1["labels"])
        self.assertNotIn("lane:contract", k1["labels"])
        self.assertEqual(k1["priority"], 1)
        epic = by_id(lines)["muster-1000"]
        self.assertIn("(https://github.com/aacruzgon/muster/blob/main/docs/notices.md#kinds)", epic["body"])

    def test_title_is_clipped(self):
        lines, _ = make(issues=[{"number": 1, "title": "word " * 80, "body": "", "labels": []}])
        t = by_id(lines)["muster-1"]["title"]
        self.assertLessEqual(len(t), 200)
        self.assertTrue(t.endswith("…"))

    def test_an_issue_number_in_the_rows_range_is_refused(self):
        with self.assertRaises(b.BacklogError):
            make(issues=[{"number": 1000, "title": "x", "body": "", "labels": []}])

    def test_same_input_same_bytes(self):
        a, _ = make()
        c, _ = make()
        self.assertEqual("".join(map(b.dumps, a)), "".join(map(b.dumps, c)))

    def test_lines_have_the_export_shape(self):
        lines, _ = make()
        task = {"acceptance", "body", "claim_epoch", "created_at", "files", "id", "kind", "labels", "priority",
                "record", "rev", "schema", "status", "title", "updated_at"}
        for x in lines:
            if x["record"] == "task":
                self.assertEqual(set(x), task)
                self.assertEqual((x["schema"], x["status"], x["rev"], x["claim_epoch"]), ("muster.task/1", "open", 1, 0))
                self.assertTrue(0 <= x["priority"] <= 4)
            elif x["record"] == "link":
                self.assertEqual(set(x), {"from", "kind", "record", "to"})
                self.assertIn(x["kind"], {"blocks", "parent_of", "relates_to"})
            else:
                self.assertEqual(set(x), {"created_at", "key", "name", "next_number", "record", "repos"})

    def test_cycles_and_second_parents_are_refused(self):
        with self.assertRaises(b.BacklogError):
            b.check_acyclic({(1, "blocks", 2), (2, "blocks", 3), (3, "blocks", 1)})
        with self.assertRaises(b.BacklogError):
            b.check_acyclic({(1, "parent_of", 3), (2, "parent_of", 3)})
        b.check_acyclic({(1, "blocks", 2), (1, "relates_to", 2), (2, "relates_to", 1)})


class Registry(unittest.TestCase):
    def test_numbers_are_kept_and_never_reused(self):
        reg = {"row:R1": 1004}
        self.assertEqual(b.allocate(reg, "row:R1"), 1004)
        self.assertEqual(b.allocate(reg, "row:R2"), 1005)
        del reg["row:R2"]
        self.assertEqual(b.allocate(reg, "row:R3"), 1005)  # the file, not memory, holds history

    def test_a_row_added_later_gets_the_next_number(self):
        first, reg = make()
        later_text = SNIPPET.replace("| R3 | Later", "| R3a | New | R1 | | build |\n| R3 | Later")
        second, reg2 = make(text=later_text, registry=dict(reg))
        for k, v in reg.items():
            self.assertEqual(reg2[k], v)
        self.assertEqual(reg2["row:R3a"], max(reg.values()) + 1)
        self.assertEqual(by_id(first)[f"muster-{reg['row:R3']}"]["title"], by_id(second)[f"muster-{reg['row:R3']}"]["title"])

    def test_a_bad_registry_is_refused(self):
        with tempfile.TemporaryDirectory() as d:
            p = os.path.join(d, "ids.json")
            for bad in ('{"a": 5}', '{"a": 1000, "b": 1000}', "[]"):
                with open(p, "w") as f:
                    f.write(bad)
                with self.assertRaises(b.BacklogError):
                    b.load_registry(p)
            self.assertEqual(b.load_registry(os.path.join(d, "none.json")), {})


class Since(unittest.TestCase):
    def test_second_run_writes_only_what_is_new(self):
        old, reg = make()
        new_issues = ISSUES + [{"number": 20, "title": "New", "body": "", "labels": ["phase: 3"]}]
        new, _ = make(issues=new_issues, registry=dict(reg))
        fresh, changed, gone = b.compare(old, new)
        self.assertEqual({x["id"] for x in fresh if x["record"] == "task"}, {"muster-20"})
        self.assertEqual(edges(fresh), {("muster-1000", "parent_of", "muster-20")})
        self.assertEqual((changed, gone), ([], []))
        same, _ = make(registry=dict(reg))
        self.assertEqual(b.compare(old, same), ([], [], []))

    def test_changed_and_gone(self):
        old, reg = make()
        edited = [dict(ISSUES[0], title="Pick another thing"), ISSUES[1]]
        new, _ = make(issues=edited, registry=dict(reg))
        fresh, changed, gone = b.compare(old, new)
        self.assertEqual((fresh, changed, gone), ([], ["muster-7"], ["muster-12"]))


class Cli(unittest.TestCase):
    def run_main(self, *args):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = b.main(list(args))
        return code, out.getvalue(), err.getvalue()

    def test_end_to_end_twice_and_since(self):
        with tempfile.TemporaryDirectory() as d:
            road, issues, ids = (os.path.join(d, n) for n in ("roadmap.md", "issues.json", "ids.json"))
            with open(road, "w") as f:
                f.write(SNIPPET)
            with open(issues, "w") as f:
                json.dump(ISSUES, f)
            one, two = os.path.join(d, "one.jsonl"), os.path.join(d, "two.jsonl")
            base = ["--roadmap", road, "--issues", issues, "--ids", ids]
            self.assertEqual(self.run_main(*base, "--check", "-o", one)[0], 1)  # the registry is empty
            self.assertFalse(os.path.exists(one))
            self.assertEqual(self.run_main(*base, "-o", one)[0], 0)
            self.assertEqual(self.run_main(*base, "--check", "-o", two)[0], 0)
            with open(one) as a, open(two) as c:
                self.assertEqual(a.read(), c.read())
            code, out, err = self.run_main(*base, "--since", one)
            self.assertEqual((code, out), (0, ""))
            self.assertIn("0 new tasks, 0 new links", err)
            code, out, err = self.run_main(*base, "--done", "R3", "--since", one)
            self.assertIn("no longer open", err)
            self.assertEqual(self.run_main(*base, "--done", "NOPE")[0], 1)

    def test_no_project(self):
        with tempfile.TemporaryDirectory() as d:
            road, issues, ids = (os.path.join(d, n) for n in ("roadmap.md", "issues.json", "ids.json"))
            with open(road, "w") as f:
                f.write(SNIPPET)
            with open(issues, "w") as f:
                json.dump(ISSUES, f)
            code, out, _ = self.run_main("--roadmap", road, "--issues", issues, "--ids", ids, "--no-project")
            self.assertEqual(code, 0)
            self.assertNotIn('"record":"project"', out)


if __name__ == "__main__":
    unittest.main()
