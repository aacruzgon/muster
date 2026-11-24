#!/usr/bin/env python3
"""Run SurrealQL files against a scratch SurrealDB over HTTP, one statement result per line.

usage: run-sql.py FILE [--max N]

- FILE is split into requests at each line that is exactly "-- ==". Each request is sent
  separately (a session per request, as with separate CLI runs), so a file can show what
  happens across requests, such as a migration in one request and an index in a later one.
- Each request prints one line per statement: OK or ERR, the statement (comments removed),
  and the result (truncated to --max characters, default 220).
- A line "-- pause: N" makes the request wait N seconds before it is sent.
- An INFO FOR DB result prints only its tables. A line "-- show: name1,name2" inside a request
  makes an INFO FOR TABLE result print only the migrations, the indexes and those field
  definitions, not the whole table.
- Connection: SPIKE_PORT (default 18006), SPIKE_PASS (default root-P0.6), user root, 127.0.0.1.

Standard library only. Exit status 0 unless the server cannot be reached.
"""
import base64
import json
import os
import re
import sys
import time
import urllib.error
import urllib.request


def split_statements(text):
    """Drop -- comments, then split on ';' outside quotes and outside (), [] and {} blocks."""
    body = "\n".join(re.sub(r"--.*$", "", line) for line in text.splitlines())
    out, buf, quote, depth = [], "", None, 0
    for ch in body:
        if quote:
            buf += ch
            if ch == quote:
                quote = None
        elif ch in "'\"":
            quote = ch
            buf += ch
        elif ch in "([{":
            depth += 1
            buf += ch
        elif ch in ")]}":
            depth -= 1
            buf += ch
        elif ch == ";" and depth == 0:
            if buf.strip():
                out.append(buf.strip())
            buf = ""
        else:
            buf += ch
    if buf.strip():
        out.append(buf.strip())
    return out


def post(port, password, sql):
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/sql",
        data=sql.encode("utf-8"),
        method="POST",
        headers={
            "Accept": "application/json",
            "Content-Type": "text/plain",
            "Authorization": "Basic " + base64.b64encode(f"root:{password}".encode()).decode(),
        },
    )
    try:
        with urllib.request.urlopen(req) as resp:
            return json.loads(resp.read().decode())
    except urllib.error.HTTPError as err:
        # A parse error refuses the whole request; the body says where.
        return {"whole_request_error": err.read().decode()[:400]}


def show_info(result, names):
    if not isinstance(result, dict) or "fields" not in result:
        return json.dumps(result)[:220]
    picked = {
        "migrations": result.get("migrations"),
        "indexes": sorted(result.get("indexes", {}).keys()),
    }
    for name in names:
        picked[f"field {name}"] = result["fields"].get(name)
    return json.dumps(picked, ensure_ascii=False)


def run_request(port, password, chunk, width, number):
    shows = []
    pause = 0.0
    for line in chunk.splitlines():
        m = re.match(r"--\s*show:\s*(.+)$", line.strip())
        if m:
            shows = [s.strip() for s in m.group(1).split(",") if s.strip()]
        m = re.match(r"--\s*pause:\s*([0-9.]+)\s*$", line.strip())
        if m:
            pause = float(m.group(1))
    if pause:
        time.sleep(pause)
    first = next((l.strip()[2:].strip() for l in chunk.splitlines() if l.strip().startswith("--")), "")
    stmts = split_statements(chunk)
    print(f"\n## request {number}: {first}")
    res = post(port, password, chunk)
    if "whole_request_error" in res:
        print(f"HTTP error for the whole request: {res['whole_request_error']}")
        return
    if len(res) != len(stmts):
        print(f"(note: {len(stmts)} statements parsed, {len(res)} results)")
    for i, item in enumerate(res):
        text = " ".join(stmts[i].split()) if i < len(stmts) else "?"
        text = text[:width] + ("…" if len(text) > width else "")
        if item.get("status") == "OK":
            result = item.get("result")
            if text.startswith("INFO FOR TABLE") and shows:
                out = show_info(result, shows)
            elif text.startswith("INFO FOR DB") and isinstance(result, dict):
                out = json.dumps({"tables": result.get("tables")}, ensure_ascii=False)
            else:
                out = json.dumps(result, ensure_ascii=False)
            out = out[:width] + ("…" if len(out) > width else "")
            print(f"[{i:02d}] OK  {text}\n        => {out}")
        else:
            print(f"[{i:02d}] ERR {text}\n        !! {item.get('result')}")


def main(argv):
    if not argv or argv[0] in ("-h", "--help"):
        print(__doc__)
        return 0
    width = 220
    rest = list(argv)
    if "--max" in rest:
        at = rest.index("--max")
        width = int(rest[at + 1])
        del rest[at:at + 2]
    if len(rest) != 1:
        print(__doc__)
        return 2
    path = rest[0]
    port = int(os.environ.get("SPIKE_PORT", "18006"))
    password = os.environ.get("SPIKE_PASS", "root-P0.6")
    with open(path, encoding="utf-8") as fh:
        text = fh.read()
    chunks, current = [], []
    for line in text.splitlines():
        if line.strip() == "-- ==":
            chunks.append("\n".join(current))
            current = []
        else:
            current.append(line)
    chunks.append("\n".join(current))
    chunks = [c for c in chunks if c.strip()]
    print(f"# {os.path.basename(path)}: {len(chunks)} request(s)")
    try:
        for number, chunk in enumerate(chunks, 1):
            run_request(port, password, chunk, width, number)
    except (urllib.error.URLError, ConnectionError) as err:
        print(f"cannot reach the scratch server on 127.0.0.1:{port}: {err}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
