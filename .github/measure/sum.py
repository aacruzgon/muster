import collections, re, sys
rows, total = collections.OrderedDict(), 0
for line in open(sys.argv[1], errors="replace"):
    if "TIMED attempt" in line:
        print("attempt"); continue
    m = re.search(r"TIMED (\w+) (\d+) (\d+)", line)
    if m: rows.setdefault(m[1], []).append(int(m[3]))
for kind, ms in rows.items():
    tenth = max(1, len(ms) // 10)
    print(kind, len(ms), "statements,", sum(ms), "ms; mean by tenth:", [sum(ms[i:i+tenth]) // len(ms[i:i+tenth]) for i in range(0, len(ms), tenth)])
