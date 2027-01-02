"""Temporary, with scratch-ui.yml: each planted mistake, and the tests that notice it."""
import re
import subprocess

UI = "crates/muster-ui/src/"
MUTANTS = [
    ("1: an epic is said to be in itself", "screens/roadmap.rs", "if *id == top {", "if *id == top && self.expand {"),
    ("1: every row is said to be the epic", "screens/roadmap.rs", "if *id == top {", "if *id == top || !self.expand {"),
    ("1: a cut day is taken for a whole one", "screens/roadmap.rs", "if then.view.truncated {", "if then.view.truncated && self.expand {"),
    ("1: every day is taken for a cut one", "screens/roadmap.rs", "if then.view.truncated {", "if !self.expand {"),
    ("2: the words have all the room", "screens/roadmap/side.rs", "right.saturating_sub(at + 1), words", "w.saturating_sub(at), words"),
    ("2: no space after the words", "screens/roadmap/side.rs", "right.saturating_sub(at + 1), words", "right.saturating_sub(at), words"),
    ("2: what is on you isn't counted", "screens/roadmap/side.rs", ".put(at, right.saturating_sub(at + 1), words", ".put(at, w.saturating_sub(cells(&end) + at + 1), words"),
    ("3: one that failed stays first", "roadmaps.rs", "why.is_some_and(|why| why != NOT_REACHED)", "why.is_some_and(|why| why.is_empty())"),
    ("3: one not reached counts as failed", "roadmaps.rs", "why.is_some_and(|why| why != NOT_REACHED)", "why.is_some()"),
    ("3: no turns", "roadmaps.rs", "tried: kept.map(|kept| kept.tried),", "tried: kept.map(|kept| kept.tried).filter(|_| want.is_past()),"),
    ("3: the summaries come first", "roadmaps.rs", "is_summary: !failed && want.asked == Asked::Summary,", "is_summary: want.asked != Asked::Summary,"),
    ("3: a failed summary waits for failed whole plans", "roadmaps.rs", "is_summary: !failed && want.asked == Asked::Summary,", "is_summary: want.asked == Asked::Summary,"),
    ("3: a day takes the present plan's turn", "roadmaps.rs", "let list = if want.is_past() { &out.past } else { &out.plans };", "let list = &out.plans;"),
]
TESTS = "test(roadmap) | binary(roadmap) | test(every_view_is_a_click) | test(an_idle_minute)"
missed = 0
for name, path, old, new in MUTANTS:
    with open(UI + path) as f:
        text = f.read()
    if text.count(old) != 1:
        print(f"== {name}: NOT APPLIED ({text.count(old)} places)", flush=True)
        missed += 1
        continue
    with open(UI + path, "w") as f:
        f.write(text.replace(old, new))
    run = subprocess.run(
        ["cargo", "nextest", "run", "--all-features", "--locked", "-p", "muster-ui", "--lib",
         "--test", "roadmap", "--test", "screens", "--no-fail-fast", "-E", TESTS],
        capture_output=True, text=True)
    with open(UI + path, "w") as f:
        f.write(text)
    out = run.stdout + run.stderr
    failed = sorted(set(re.findall(r"FAIL \[.*?\] +(?:\(.*?\) )?(\S+ \S+)", out)))
    if "error[" in out or "could not compile" in out:
        verdict = "DOESN'T BUILD " + "; ".join(re.findall(r"error.*", out)[:3])
        missed += 1
    elif failed:
        verdict = "noticed by " + ", ".join(failed)
    else:
        verdict = "MISSED"
        missed += 1
    print(f"== {name}: {verdict}", flush=True)
raise SystemExit(min(missed, 1))
