#!/usr/bin/env python3
"""S7's hand judgments on the realistic corpus.

    judge.py pool     writes $S7_DATA/judge-pool.json: for each of the 30 hand queries, the
                      union of every judged approach's top 10, one entry per distinct title
                      (a sampled issue appears in several projects with the same title and
                      the same relevance), shuffled, with no approach named, so the judge is
                      blind to which approach found what.
    judge.py score    reads results/real-judgments.json (the judge's grades, by query and
                      candidate key) and writes results/real-precision.csv: precision@10 per
                      approach and query, and the mean.

The rubric is in docs/spikes/s7-search.md ("Quality") and in the pool file's header.
"""

import csv
import hashlib
import json
import os
import random
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
DATA = os.environ.get("S7_DATA", os.path.expanduser("~/muster-scratch/s7"))
APPROACHES = ["0", "A75", "A30", "At2", "B75-200"]
RUBRIC = (
    "Grade each candidate task for the query, as a person who typed the query into an issue "
    "tracker's search: 2 = about the query's topic (the task is what they were looking for, or "
    "squarely on the subject the words name together); 1 = related (the subject comes up in a "
    "real way, but the task is about something else); 0 = not relevant (the words occur, but "
    "the task has nothing to do with the query's subject). Judge from the title, the body and "
    "the notes shown. Grade every candidate; don't guess which system found it."
)


def corpus_index(p, n):
    return int(p[1:]) * 10000 + n - 1


def load_docs(keys):
    want = sorted(set(corpus_index(p, n) for p, n in keys))
    docs = {}
    with open(os.path.join(DATA, "real.jsonl")) as f:
        wi = 0
        for i, line in enumerate(f):
            if wi < len(want) and i == want[wi]:
                docs[i] = json.loads(line)
                wi += 1
            if wi >= len(want):
                break
    return docs


def hits(approach):
    out = {}
    with open(os.path.join(DATA, "hits", f"realhand-{approach}-warm.jsonl")) as f:
        for line in f:
            r = json.loads(line)
            out[r["qid"]] = [tuple(h[:2]) for h in r["hits"]][:10]
    return out


def key_of(doc):
    return hashlib.sha1(doc["title"].encode()).hexdigest()[:12]


def pool():
    queries = json.load(open(os.path.join(HERE, "results", "real-hand-queries.json")))
    per = {a: hits(a) for a in APPROACHES}
    keys = {k for a in per.values() for v in a.values() for k in v}
    docs = load_docs(keys)
    rng = random.Random(0x57_0040)
    out = {"rubric": RUBRIC, "queries": []}
    for q in queries:
        seen = {}
        for a in APPROACHES:
            for p, n in per[a].get(q["id"], []):
                d = docs[corpus_index(p, n)]
                k = key_of(d)
                if k not in seen:
                    seen[k] = {
                        "key": k,
                        "title": d["title"],
                        "body": d["body"][:700],
                        "notes": [x[:250] for x in d["notes"][:3]],
                    }
        cands = list(seen.values())
        rng.shuffle(cands)
        out["queries"].append({"id": q["id"], "query": q["text"], "candidates": cands})
    path = os.path.join(DATA, "judge-pool.json")
    json.dump(out, open(path, "w"), indent=1)
    n = sum(len(q["candidates"]) for q in out["queries"])
    print(f"{n} candidates over {len(queries)} queries in {path}")


def score():
    queries = json.load(open(os.path.join(HERE, "results", "real-hand-queries.json")))
    grades = json.load(open(os.path.join(HERE, "results", "real-judgments.json")))
    per = {a: hits(a) for a in APPROACHES}
    keys = {k for a in per.values() for v in a.values() for k in v}
    docs = load_docs(keys)
    rows = []
    for a in APPROACHES:
        for q in queries:
            got = per[a].get(q["id"], [])
            g = [grades[str(q["id"])][key_of(docs[corpus_index(p, n)])] for p, n in got]
            rows.append({
                "approach": a, "qid": q["id"], "query": q["text"], "returned": len(g),
                "p10_relevant": sum(1 for x in g if x >= 1) / 10,
                "p10_on_topic": sum(1 for x in g if x >= 2) / 10,
            })
    with open(os.path.join(HERE, "results", "real-precision.csv"), "w", newline="") as f:
        w = csv.DictWriter(f, fieldnames=list(rows[0].keys()))
        w.writeheader()
        w.writerows(rows)
    print("| approach | P@10 (grade >= 1) | P@10 (grade 2) |")
    print("|---|---:|---:|")
    for a in APPROACHES:
        rs = [r for r in rows if r["approach"] == a]
        print(f"| {a} | {sum(r['p10_relevant'] for r in rs) / len(rs):.3f} | "
              f"{sum(r['p10_on_topic'] for r in rs) / len(rs):.3f} |")


if __name__ == "__main__":
    {"pool": pool, "score": score}[sys.argv[1]]()
