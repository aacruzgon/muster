"""Temporary, with scratch-ui.yml: each planted mistake, and the tests that notice it."""
import re
import subprocess

UI = "crates/muster-ui/src/"
MUTANTS = [
    ("B: a plan not reached isn't labelled", "roadmaps.rs", "kept.failure.get_or_insert_with(|| NOT_REACHED.to_owned());", "let _ = (&mut kept, NOT_REACHED);"),
    ("B: a plan not reached loses its own reason", "roadmaps.rs", "kept.failure.get_or_insert_with(|| NOT_REACHED.to_owned());", "kept.failure = Some(NOT_REACHED.to_owned());"),
    ("B: a plan not reached loses its turn", "roadmaps.rs", "kept.failure.get_or_insert_with(|| NOT_REACHED.to_owned());", "kept.failure.get_or_insert_with(|| NOT_REACHED.to_owned()); kept.tried = now;"),
    ("B: the list doesn't say from when it is", "screens/roadmap/list.rs", "return (old, Ink::Warn);", "return (old.replace(\"as of\", \"not read\"), Ink::Warn);"),
    ("B: the narrow list says nothing", "screens/roadmap/list.rs", "if let Some(said) = entry.read.and_then(|read| old(m, read)) {", "if let Some(said) = entry.read.and_then(|read| old(m, read)).filter(|_| w > 90) {"),
    ("B: beside another plan it has no mark", "screens/roadmap/side.rs", "entry.read.is_some_and(|read| read.failure.is_some())", "entry.read.is_some_and(|read| read.failure.is_some() && read.at.is_none())"),
    ("C: nothing is said of a row placed since", "screens/roadmap.rs", "then.epic(id).is_none());", "then.epic(id).is_none() && self.expand);"),
    ("C: it is said of every row of a past day", "screens/roadmap.rs", "then.epic(id).is_none());", "then.epic(id).is_none() || !self.expand);"),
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
