#!/usr/bin/env python3
"""S7's summaries, from the runner's raw files.

Latency: for each corpus, approach and pass, the p50, p95 and max of the client's time (and the
server's p50 and p95), per scope, per scope and word count, per scope and frequency, and per
cell. Quality: each approach's top 20 against today's exact top 20 (approach `0`), per query:
overlap@20, whether the lists are identical, Kendall's tau-b over the tasks both hold, and
rank-biased overlap (RBO, extrapolated, p = 0.9).

Usage: summarize.py CORPUS [RESULTS] [HITS]
Writes RESULTS/CORPUS-latency.csv and RESULTS/CORPUS-quality.csv, and prints Markdown tables.
"""

import csv
import glob
import json
import math
import os
import sys
from collections import defaultdict


def pct(xs, p):
    if not xs:
        return float("nan")
    xs = sorted(xs)
    k = (len(xs) - 1) * p
    lo, hi = math.floor(k), math.ceil(k)
    return xs[lo] + (xs[hi] - xs[lo]) * (k - lo)


def latency(corpus, results):
    rows = []
    for path in sorted(glob.glob(os.path.join(results, "raw", f"{corpus}-*.csv"))):
        name = os.path.basename(path)[len(corpus) + 1 : -4]
        approach, _, pass_ = name.rpartition("-")
        groups = defaultdict(lambda: ([], []))
        io = defaultdict(list)
        fallbacks = defaultdict(int)
        with open(path) as f:
            for r in csv.DictReader(f):
                c, s = float(r["client_ms"]), float(r["server_ms"])
                for key in [
                    (r["scope"], "all", "all"),
                    (r["scope"], r["words"], "all"),
                    (r["scope"], "all", r["freq"]),
                    (r["scope"], r["words"], r["freq"]),
                ]:
                    groups[key][0].append(c)
                    groups[key][1].append(s)
                    if r.get("io_some_avg10"):
                        io[key].append(float(r["io_some_avg10"]))
                    fallbacks[key] += int(r["fallback"])
        for (scope, words, freq), (c, s) in sorted(groups.items()):
            rows.append(
                {
                    "approach": approach,
                    "pass": pass_,
                    "scope": scope,
                    "words": words,
                    "freq": freq,
                    "n": len(c),
                    "p50_ms": round(pct(c, 0.5), 2),
                    "p95_ms": round(pct(c, 0.95), 2),
                    "max_ms": round(max(c), 2),
                    "server_p50_ms": round(pct(s, 0.5), 2),
                    "server_p95_ms": round(pct(s, 0.95), 2),
                    "over_2s": sum(1 for x in c if x > 2000),
                    "fallbacks": fallbacks[(scope, words, freq)],
                    # The disk contention the runs saw (retime passes record it per run).
                    "io_some_mean": round(sum(io[(scope, words, freq)]) / len(io[(scope, words, freq)]), 1)
                    if io[(scope, words, freq)] else "",
                }
            )
    return rows


def kendall_tau_b(a, b):
    common = [x for x in a if x in b]
    if len(common) < 2:
        return None
    ra = {x: i for i, x in enumerate(a)}
    rb = {x: i for i, x in enumerate(b)}
    conc = disc = 0
    for i in range(len(common)):
        for j in range(i + 1, len(common)):
            x, y = common[i], common[j]
            s = (ra[x] - ra[y]) * (rb[x] - rb[y])
            if s > 0:
                conc += 1
            elif s < 0:
                disc += 1
    n = conc + disc
    return (conc - disc) / n if n else None


def rbo_ext(a, b, p=0.9):
    """Webber, Moffat and Zobel's extrapolated rank-biased overlap at depth k."""
    k = max(len(a), len(b))
    if k == 0:
        return 1.0
    total = 0.0
    for d in range(1, k + 1):
        total += len(set(a[:d]) & set(b[:d])) / d * p ** d
    return (1 - p) / p * total + len(set(a) & set(b)) / k * p ** k


def load_hits(path):
    out = {}
    with open(path) as f:
        for line in f:
            try:
                r = json.loads(line)
            except json.JSONDecodeError:
                continue  # a pass still being written
            out[(r["qid"], r["scope"])] = [tuple(h[:2]) for h in r["hits"]]
    return out


def quality(corpus, results, hits_dir):
    files = {}
    for path in glob.glob(os.path.join(hits_dir, f"{corpus}-*.jsonl")):
        name = os.path.basename(path)[len(corpus) + 1 : -6]
        approach, _, pass_ = name.rpartition("-")
        # The pass with the most answers (a cold and a warm pass give the same ones).
        lines = sum(1 for _ in open(path))
        if approach not in files or lines > files[approach][1]:
            files[approach] = (path, lines)
    files = {a: p for a, (p, _) in files.items()}
    ref = os.environ.get("S7_REF", "0")
    if ref not in files:
        return [], []
    queries = {q["id"]: q for q in json.load(open(os.path.join(results, f"{corpus}-queries.json")))}
    exact = load_hits(files[ref])
    rows = []
    per_query = []
    for approach, path in sorted(files.items()):
        got = load_hits(path)
        groups = defaultdict(list)
        for key, want in exact.items():
            if key not in got:
                continue
            g = got[key]
            q = queries[key[0]]
            if not want:
                ov = 1.0 if not g else 0.0
            else:
                ov = len(set(g) & set(want)) / len(want)
            tau = kendall_tau_b(g, want)
            rbo = rbo_ext(g, want)
            same = g == want
            per_query.append(
                {"approach": approach, "qid": key[0], "scope": key[1], "words": q["words"],
                 "freq": q["freq"], "overlap20": round(ov, 4), "identical": int(same),
                 "tau": "" if tau is None else round(tau, 4), "rbo": round(rbo, 4)}
            )
            for gk in [(key[1], "all", "all"), (key[1], str(q["words"]), "all"),
                       (key[1], "all", q["freq"])]:
                groups[gk].append((ov, same, tau, rbo))
        for (scope, words, freq), xs in sorted(groups.items()):
            taus = [t for _, _, t, _ in xs if t is not None]
            rows.append(
                {"approach": approach, "scope": scope, "words": words, "freq": freq, "n": len(xs),
                 "overlap20_mean": round(sum(o for o, _, _, _ in xs) / len(xs), 4),
                 "overlap20_min": round(min(o for o, _, _, _ in xs), 4),
                 "identical_share": round(sum(1 for _, s, _, _ in xs if s) / len(xs), 4),
                 "tau_mean": round(sum(taus) / len(taus), 4) if taus else "",
                 "rbo_mean": round(sum(r for _, _, _, r in xs) / len(xs), 4)}
            )
    return rows, per_query


def write(path, rows):
    if not rows:
        return
    with open(path, "w", newline="") as f:
        w = csv.DictWriter(f, fieldnames=list(rows[0].keys()))
        w.writeheader()
        w.writerows(rows)


def main():
    corpus = sys.argv[1]
    here = os.path.dirname(os.path.abspath(__file__))
    results = sys.argv[2] if len(sys.argv) > 2 else os.path.join(here, "results")
    hits_dir = sys.argv[3] if len(sys.argv) > 3 else os.path.expanduser("~/muster-scratch/s7/hits")
    lat = latency(corpus, results)
    write(os.path.join(results, f"{corpus}-latency.csv"), lat)
    q, per_query = quality(corpus, results, hits_dir)
    write(os.path.join(results, f"{corpus}-quality.csv"), q)
    write(os.path.join(results, f"{corpus}-quality-per-query.csv"), per_query)
    print(f"## {corpus}: latency (client ms), all queries per scope\n")
    print("| approach | pass | scope | n | p50 | p95 | max | server p50 | server p95 | > 2 s |")
    print("|---|---|---|---:|---:|---:|---:|---:|---:|---:|")
    for r in lat:
        if r["words"] == "all" and r["freq"] == "all":
            print(f"| {r['approach']} | {r['pass']} | {r['scope']} | {r['n']} | {r['p50_ms']} | "
                  f"{r['p95_ms']} | {r['max_ms']} | {r['server_p50_ms']} | {r['server_p95_ms']} | {r['over_2s']} |")
    print(f"\n## {corpus}: agreement with today's exact top 20\n")
    print("| approach | scope | n | overlap@20 | min | identical | tau-b | RBO |")
    print("|---|---|---:|---:|---:|---:|---:|---:|")
    for r in q:
        if r["words"] == "all" and r["freq"] == "all":
            print(f"| {r['approach']} | {r['scope']} | {r['n']} | {r['overlap20_mean']} | "
                  f"{r['overlap20_min']} | {r['identical_share']} | {r['tau_mean']} | {r['rbo_mean']} |")


if __name__ == "__main__":
    main()
