"""Temporary, with scratch-ui.yml: each planted mistake, and the tests that notice it."""
import re
import subprocess

UI = "crates/muster-ui/src/"
MUTANTS = [
    ("another project's ready tasks aren't compared", "roadmaps.rs", " && ready == self.ready", ""),
    ("only the project's own ready tasks, by revision", "roadmaps.rs", "let ready = board.ready.iter().filter(|id| has(id));", "let ready = board.ready.iter().filter(|id| has(id) && id.number.get() == 0);"),
    ("any other task's change is ignored", "roadmaps.rs", "self.mark == board.mark", "self.mark == board.mark || KEPT > SETTLED"),
    ("any other task's change reads at once", "roadmaps.rs", "            SETTLED\n        };", "            SignedDuration::ZERO\n        };"),
    ("the mark is the number of tasks", "roadmaps.rs", "tasks.hash(&mut mark);", "tasks.len().hash(&mut mark);"),
    ("what was read by hand still stands", "roadmaps.rs", " && !self.again)", ")"),
    ("by hand, the plans of days stand", "roadmaps.rs", "self.plans.iter_mut().chain(&mut self.past)", "self.plans.iter_mut()"),
    ("a newer ask loses the one by hand", "live/mod.rs", "ask.again || newer.again", "newer.again"),
    ("an older ask hides the one by hand", "live/mod.rs", "ask.again || newer.again", "ask.again"),
    ("r asks as a poll does", "live/mod.rs", "self.ask_for_roadmaps(true);", "self.ask_for_roadmaps(false);"),
    ("the reader forgets what it was asked", "live/mod.rs", ".filter(|_| ask.again)", ".filter(|_| ask.again && ask.wanted.is_empty())"),
    ("a cut day is kept for good", "roadmaps.rs", "age < KEPT || !self", "age >= SignedDuration::ZERO || !self"),
    ("a whole day is read again", "roadmaps.rs", "|v| v.truncated);", "|_| true);"),
    ("the row shown in the past is looked up in the present", "screens/roadmap.rs", "then.or_else(|| tree.epic(id))", "tree.epic(id)"),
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
