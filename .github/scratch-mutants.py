"""Temporary, with scratch-ui.yml: each planted mistake, and the tests that notice it."""
import re
import subprocess

UI = "crates/muster-ui/src/"
MUTANTS = [
    ("another project's plan never grows old", "roadmaps.rs", "now.duration_since(at) < KEPT && ", ""),
    ("a changed task doesn't ask again", "roadmaps.rs", " && revs(&self.project, self.view.as_ref(), tasks) == self.revs", ""),
    ("a failed read drops the plan before it", "roadmaps.rs", "..kept.unwrap_or_else(empty)", "..{ let _ = kept; empty() }"),
    ("the plan on screen is read last", "roadmaps.rs", "out.sort_by_key(|w| w.asked == Asked::Summary);", "out.sort_by_key(|w| w.asked != Asked::Summary);"),
    ("changes from before the project are asked for", "roadmaps.rs", "from.max(project.created_at)", "from.min(project.created_at)"),
    ("a run's audit isn't under its task's epic", "roadmaps.rs", "add(&serves.task, &task.id);", "let _ = serves;"),
    ("a cut plan isn't said on the plan", "screens/roadmap.rs", "is_some_and(|v| v.truncated)", "is_some_and(|v| v.truncated && v.gates > 99)"),
    ("a cut plan isn't said in the list", "screens/roadmap/list.rs", "    if view.truncated {", "    if view.truncated && view.gates > 99 {"),
    ("the brackets step past now", "screens/roadmap.rs", "if next > today {", "if next > now {"),
    ("no reach", "screens/roadmap.rs", "now.duration_since(next) > REACH", "now.duration_since(next) > REACH * 9"),
    ("bands by number", "frontier.rs", "let place = place.unwrap_or(usize::MAX);", "let _ = place; let place = usize::MAX;"),
    ("the focus is of the whole graph", "frontier.rs", "scope.as_ref().is_none_or(|scope| scope.contains(id))", "scope.as_ref().is_none_or(|scope| scope.contains(id) || !scope.is_empty())"),
    ("the board isn't narrowed", "screens/steps.rs", "if let Some(top) = focus {", "if let Some(top) = focus.filter(|t| t.project.as_str().is_empty()) {"),
    ("the standing phases are folded", "screens/roadmap/plan.rs", " || state_of(phase) == Some(PhaseState::Standing);", ";"),
    ("escape from the graph goes to the whole graph", "live/mod.rs", "        if std::mem::take(&mut self.graph.from_plan) {\n            self.graph.options.focus = None;", "        if std::mem::take(&mut self.graph.from_plan) {"),
    ("a past day keeps showing the changes", "screens/roadmap.rs", "if self.at.is_some() && self.alone == Alone::Changed {", "if self.at.is_none() && self.alone == Alone::Changed {"),
    ("a key row drops keys before its gaps", "screens/mod.rs", "if bare <= room && bare.saturating_add(gaps) > room {", "if bare <= room && bare.saturating_add(gaps) > room && room == 0 {"),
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
