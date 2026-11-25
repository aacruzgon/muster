#!/usr/bin/env python3
"""Each pass's disk contention: the mean and max of /proc/pressure/io's `some avg10` that
sample_rss.sh recorded while the pass ran (from run.log's start lines and `done in` times).
Passes above 20 % are flagged: their latencies are provisional.

Usage: pass_io.py CORPUS   (reads $S7_DATA/run.log and rss-CORPUS.txt; writes
results/CORPUS-pass-io.csv)
"""
import csv, os, re, sys
from datetime import datetime

corpus = sys.argv[1]
data = os.environ.get("S7_DATA", os.path.expanduser("~/muster-scratch/s7"))
here = os.path.dirname(os.path.abspath(__file__))
samples = []
for line in open(os.path.join(data, f"rss-{corpus}.txt")):
    f = line.split()
    if len(f) >= 6:
        samples.append((int(f[0]), float(f[5])))
starts = {}
rows = []
for line in open(os.path.join(data, "run.log")):
    m = re.match(r"(\S+) (?:bench|retime) " + corpus + r" (\S+) (\S+)", line)
    if m:
        starts[(m.group(2), m.group(3))] = datetime.fromisoformat(m.group(1)).timestamp()
        continue
    m = re.match(corpus + r"-(\S+)-(\S+): done in ([0-9.]+)s", line)
    if m and (m.group(1), m.group(2)) in starts:
        t0 = starts[(m.group(1), m.group(2))]
        t1 = t0 + float(m.group(3))
        xs = [io for t, io in samples if t0 <= t <= t1]
        if xs:
            mean = sum(xs) / len(xs)
            rows.append({"approach": m.group(1), "pass": m.group(2), "minutes": round(float(m.group(3)) / 60, 1),
                         "io_some_mean": round(mean, 1), "io_some_max": round(max(xs), 1),
                         "provisional": int(mean > 20)})
with open(os.path.join(here, "results", f"{corpus}-pass-io.csv"), "w", newline="") as f:
    w = csv.DictWriter(f, fieldnames=["approach", "pass", "minutes", "io_some_mean", "io_some_max", "provisional"])
    w.writeheader()
    w.writerows(rows)
print("| approach | pass | minutes | I/O stall mean % | max % | provisional |")
print("|---|---|---:|---:|---:|---|")
for r in rows:
    print(f"| {r['approach']} | {r['pass']} | {r['minutes']} | {r['io_some_mean']} | {r['io_some_max']} | {'yes' if r['provisional'] else ''} |")
