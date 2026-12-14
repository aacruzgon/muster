#!/usr/bin/env python3
"""zipf.py OUT: N4's shape (58 projects of 10,000 tasks less the partial ones: 579,875 tasks and
600,507 notes, as n4-text.jsonl) with text drawn from a 50,000-word Zipf vocabulary (s = 1.07),
words named w<rank>, for the tantivy index's size and times on a realistic vocabulary."""
import itertools, json, random, sys
rng = random.Random(196)
V = 50000
w = [1 / (r ** 1.07) for r in range(1, V + 1)]
cum = list(itertools.accumulate(w))
names = [f"w{r}" for r in range(1, V + 1)]
def text(lo, hi):
    return " ".join(rng.choices(names, cum_weights=cum, k=rng.randint(lo, hi)))
src = open(sys.argv[2]) if len(sys.argv) > 2 else None
with open(sys.argv[1], "w") as f, open("n4-text.jsonl") as shape:
    for line in shape:
        r = json.loads(line)
        if "t" in r:
            p, n, t, b = r["t"]
            f.write(json.dumps({"t": [p, n, text(4, 12), text(20, 80)]}) + "\n")
        else:
            p, n, b = r["n"]
            f.write(json.dumps({"n": [p, n, text(10, 40)]}) + "\n")
