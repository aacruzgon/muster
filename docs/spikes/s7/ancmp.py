#!/usr/bin/env python3
"""ancmp.py PORT: the tantivy prototype's analyzer (s7bench analyze) against SurrealDB's `words`
(search::analyze) on generated text, by kind of text; prints the share that differ and examples."""
import base64, json, random, subprocess, sys, urllib.request
port, pw = sys.argv[1], open("n4/cfg/root.pass").read().strip()
def sql(q):
    r = urllib.request.Request(f"http://127.0.0.1:{port}/sql", data=q.encode("utf-8"), headers={
        "Authorization": "Basic " + base64.b64encode(f"root:{pw}".encode()).decode(),
        "surreal-ns": "muster", "surreal-db": "main", "Accept": "application/json"})
    res = json.load(urllib.request.urlopen(r, timeout=600)); assert res[-1]["status"] == "OK", res
    return res[-1]["result"]
rng = random.Random(448)
STOP = "a an and are as at be but by for if in into is it no not of on or such that the their then there these they this to was will with".split()
WORDS = "relay outage claims claimed leasing Running RUNS parser's notifier watchdogs Configuration".split()
kinds = {
    "seed (lowercase words, spaces)": lambda: " ".join(rng.choice(WORDS[:2] + STOP + ["radio", "anchor", "lease", "claim"]) for _ in range(8)),
    "mixed case + stopwords": lambda: " ".join(rng.choice(WORDS + [s.capitalize() for s in STOP] + STOP) for _ in range(8)),
    "punctuation": lambda: rng.choice([" ", ", ", ". ", "-", "_", "/", "'", ": ", "(", ")", "`", "::"]).join(rng.choice(WORDS + STOP) for _ in range(6)),
    "letters and digits": lambda: " ".join(rng.choice(["p0", "v2", "0010", "IPv6", "x86_64", "sha256", "the1", "it2", "3rd", "u32", "e2e", "#448", "1.5s", "PR448", "a1b2c3", "radio"]) for _ in range(6)),
    "non-ASCII letters": lambda: " ".join(rng.choice(["Café", "naïve", "Straße", "ÉCOLE", "İstanbul", "東京", "Ωmega", "résumé", "éclair", "ﬁle", "Ⅻ", "½", "²", "٣", "radio"]) for _ in range(6)),
    "code and paths": lambda: rng.choice(["crates/muster-store/src/lib.rs:1066", "fn search_words($text)", "Store::search", "muster_core::STOPWORDS", "--project lt01", "snake_case_name", "camelCaseName", "HTTP/1.1 503", "x=1&y=2", "it's isn't don't", "e.g. i.e. etc."]),
}
bad_total = 0
for kind, gen in kinds.items():
    texts = list(dict.fromkeys(gen() for _ in range(300)))
    surreal = sql("RETURN [" + ", ".join("search::analyze('words', " + json.dumps(t, ensure_ascii=False) + ")" for t in texts) + "];")
    out = subprocess.run(["bench/target/release/s7bench", "analyze"], input="\n".join(json.dumps(t) for t in texts) + "\n", capture_output=True, text=True, check=True).stdout.splitlines()
    tant = [json.loads(l) for l in out]
    diff = [(t, s, a) for t, s, a in zip(texts, surreal, tant) if s != a]
    bad_total += len(diff)
    print(f"{kind:32} {len(diff):3}/{len(texts)} differ")
    for t, s, a in diff[:3]:
        print(f"    {t!r}\n      surreal {s}\n      tantivy {a}")
print("differ:", bad_total)
