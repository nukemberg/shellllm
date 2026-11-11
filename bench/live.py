# /// script
# requires-python = ">=3.11"
# ///
"""Live latency benchmark through the real daemon (SPEC §7).

Usage: uv run bench/live.py path/to/shellllm [rounds]
Isolated socket/state/log; uses your normal credentials and config.
Prints per-request tier/latency/tokens and p50/p95 of end-to-end wall time.
"""

import json
import os
import statistics
import subprocess
import sys
import tempfile
import time

exe = sys.argv[1]
rounds = int(sys.argv[2]) if len(sys.argv) > 2 else 1
tmp = tempfile.mkdtemp(prefix="sl-bench-", dir="/tmp")
env = dict(os.environ, SHELLLLM_SOCKET=f"{tmp}/sock", XDG_STATE_HOME=f"{tmp}/state", XDG_DATA_HOME=f"{tmp}/data")

REQUESTS = [
    ("fish", "find files larger than 100MB modified this week"),
    ("fish", "count lines of rust code excluding target"),
    ("fish", "show the 5 largest directories here"),
    ("fish", "kill whatever is listening on port 8080"),
    ("fish", "convert all png in this folder to jpg"),
    ("fish", "show git commits from last week by author"),
    ("fish", "extract the name field from every object in data.json"),
    ("nu", "list files bigger than 1mb sorted by size"),
    ("nu", "show the 10 most recently modified files"),
    ("nu", "sum the sizes of all rust files"),
    ("nu", "read package.json and show its dependencies"),
    ("nu", "find processes using more than 1GB of memory"),
]


def ask(shell, text):
    t0 = time.perf_counter()
    p = subprocess.run([exe, "ask", "--shell", shell, "--json", "--", text], env=env, capture_output=True, text=True)
    wall = (time.perf_counter() - t0) * 1000
    try:
        r = json.loads(p.stdout)
    except json.JSONDecodeError:
        r = {"error": p.stderr.strip()}
    return wall, r


# Warm-up: spawns the daemon, opens TLS, fetches credentials.
wall, r = ask("fish", "list files")
print(f"cold first request: {wall:.0f} ms  ({r.get('error') or r.get('command')})\n")

walls = {"fish": [], "nu": []}
model_ms = []
order_w = []
esc = 0
for _ in range(rounds):
    for shell, text in REQUESTS:
        wall, r = ask(shell, text)
        a = r.get("attempts", [])
        tiers = "+".join(str(x["tier"]) for x in a)
        cached = sum(x.get("tokens_cached", 0) for x in a)
        tin = sum(x.get("tokens_in", 0) for x in a)
        if len(a) > 1:
            esc += 1
        if r.get("tier") == 0 and len(a) == 1:
            walls[shell].append(wall)
            model_ms.append(a[0]["ms"])
            order_w.append(wall)
        status = r.get("command") or f"<{r.get('error')}>"
        tags = f" [{','.join(r['tags'])}]" if r.get("tags") else ""
        print(f"{shell:4} t{tiers:3} {wall:6.0f}ms in={tin:4} cached={cached:4}  {text}\n{'':10}=> {status}{tags}")
        reasons = [x.get("reason") for x in a if x.get("reason")]
        if reasons:
            print(f"{'':10}   rejected: {' | '.join(reasons)}")


def pct(xs, p):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, round((len(xs) - 1) * p))] if xs else 0


allw = walls["fish"] + walls["nu"]
print(f"\ntier-0 answers: {len(allw)}, escalated: {esc}")
if model_ms:
    over = [w - m for w, m in zip(order_w, model_ms)]
    print(f"in-daemon attempt (model+validation) p50 {pct(model_ms, .5):.0f} ms; client+context overhead p50 {pct(over, .5):.0f} ms")
for k, xs in [("fish", walls["fish"]), ("nu", walls["nu"]), ("all", allw)]:
    if xs:
        print(f"{k:4} p50 {pct(xs, .5):5.0f} ms  p95 {pct(xs, .95):5.0f} ms  mean {statistics.mean(xs):5.0f} ms")
subprocess.run(["pkill", "-f", f"{exe} daemon"], env=env)
