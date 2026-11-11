# /// script
# requires-python = ">=3.11"
# dependencies = ["anthropic>=1.0"]
# ///
"""Accuracy + latency eval across tier configs.

  uv run bench/eval.py run NAME CONFIG.toml   # answers for every case -> bench/results/NAME.json
  uv run bench/eval.py judge NAME [NAME ...]  # blind LLM grading of those runs -> bench/results/judged.json
  uv run bench/eval.py report                 # table from judged.json

Each run uses a private daemon (own socket/state/log) with the given config,
in a fixed fixture directory so context is identical across configs.
Generated commands are never executed.
"""

import json
import os
import random
import statistics
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EXE = ROOT / "target" / "release" / "shellllm"
RESULTS = ROOT / "bench" / "results"
FIXTURE = Path("/tmp/sl-eval-fixture")

CASES = [
    ("fish", "find files larger than 100MB modified in the last 7 days"),
    ("fish", "count lines in all rust files under src"),
    ("fish", "show the 5 largest files in this directory tree"),
    ("fish", "replace foo with bar in all markdown files in place"),
    ("fish", "extract the name field from each object in data.json"),
    ("fish", "list git branches sorted by last commit date"),
    ("fish", "show lines containing ERROR in logs/app.log with 2 lines of context"),
    ("fish", "convert every png here to jpg"),
    ("fish", "kill the process listening on port 8080"),
    ("fish", "create a tar.gz of src"),
    ("fish", "show disk usage of each top-level directory, human readable, largest first"),
    ("fish", "undo the last git commit but keep the changes"),
    ("fish", "print my public IP address"),
    ("fish", "for each rust file print its name and line count"),
    ("fish", "find all TODO comments in the repo with file and line number"),
    ("nu", "list files bigger than 1kb sorted by size descending"),
    ("nu", "show the 3 most recently modified files"),
    ("nu", "total size of all rust files"),
    ("nu", "read package.json and list its dependency names"),
    ("nu", "show processes using more than 500MB of memory sorted by memory"),
    ("nu", "count files by extension in this directory"),
    ("nu", "show entries in data.json where age is over 30"),
    ("nu", "show environment variables whose name contains PATH"),
    ("nu", "show the latest git commit hash and message"),
    ("nu", "rename every .jpeg file to .jpg"),
    ("nu", "fetch https://api.github.com/repos/nushell/nushell and show stargazers_count"),
    ("nu", "count the lines in logs/app.log containing ERROR"),
    ("nu", "show files modified in the last 24 hours"),
    ("nu", "convert data.json to csv and save it as data.csv"),
    ("nu", "group files by type and count each group"),
]


def make_fixture():
    if FIXTURE.exists():
        return
    (FIXTURE / "src").mkdir(parents=True)
    (FIXTURE / "logs").mkdir()
    (FIXTURE / "src" / "main.rs").write_text("fn main() {\n    // TODO: parse args\n    println!(\"hi\");\n}\n")
    (FIXTURE / "src" / "lib.rs").write_text("pub fn add(a: i32, b: i32) -> i32 {\n    a + b // TODO overflow\n}\n")
    (FIXTURE / "data.json").write_text(json.dumps(
        [{"name": "ada", "age": 36}, {"name": "linus", "age": 28}, {"name": "grace", "age": 45}], indent=2))
    (FIXTURE / "package.json").write_text(json.dumps(
        {"name": "demo", "dependencies": {"react": "^19.0.0", "zod": "^4.1.0"}}, indent=2))
    (FIXTURE / "README.md").write_text("# demo\nfoo bar\n")
    (FIXTURE / "notes.md").write_text("foo notes\n")
    (FIXTURE / "logs" / "app.log").write_text("".join(
        f"2026-11-11T10:{i:02d} {'ERROR db timeout' if i % 7 == 0 else 'INFO ok'}\n" for i in range(40)))
    for n in ("a.png", "b.png", "photo.jpeg"):
        (FIXTURE / n).write_bytes(b"\x89PNG\r\n" + os.urandom(2048))
    subprocess.run(["git", "init", "-q", "-b", "main"], cwd=FIXTURE, check=True)
    subprocess.run(["git", "add", "-A"], cwd=FIXTURE, check=True)
    subprocess.run(["git", "-c", "commit.gpgsign=false", "-c", "user.name=eval", "-c", "user.email=eval@example.invalid",
                    "commit", "-qm", "init"], cwd=FIXTURE, check=True)


def run(name, config):
    make_fixture()
    tmp = tempfile.mkdtemp(prefix=f"sl-ev-{name[:8]}-", dir="/tmp")
    env = dict(os.environ, SHELLLLM_SOCKET=f"{tmp}/sock", SHELLLLM_CONFIG=str(Path(config).resolve()),
               XDG_STATE_HOME=f"{tmp}/state", XDG_DATA_HOME=f"{tmp}/data")

    def ask(shell, text):
        t0 = time.perf_counter()
        p = subprocess.run([str(EXE), "ask", "--shell", shell, "--json", "--cwd", str(FIXTURE), "--", text],
                           env=env, capture_output=True, text=True, cwd=FIXTURE, timeout=120)
        ms = (time.perf_counter() - t0) * 1000
        try:
            return ms, json.loads(p.stdout)
        except json.JSONDecodeError:
            return ms, {"error": p.stderr.strip() or "no output"}

    ms, r = ask("fish", "list files")  # spawn daemon, warm connections/model
    print(f"[{name}] warm-up {ms:.0f} ms: {r.get('command') or r.get('error')}")
    out = []
    delay = float(os.environ.get("SL_EVAL_DELAY", "0"))  # free tiers: ~20 req/min
    for shell, text in CASES:
        time.sleep(delay)
        ms, r = ask(shell, text)
        attempts = r.get("attempts") or [{}]
        rec = {"shell": shell, "request": text, "command": r.get("command", ""),
               "valid": any(a.get("ok") for a in attempts), "tier": r.get("tier"), "attempts": len(attempts),
               "reason": " | ".join(a["reason"] for a in attempts if a.get("reason")) or None,
               "error": r.get("error"), "wall_ms": round(ms), "model_ms": sum(a.get("ms") or 0 for a in attempts),
               "tags": r.get("tags", [])}
        out.append(rec)
        flag = "ok " if rec["valid"] else "BAD"
        print(f"[{name}] {flag} {ms:6.0f}ms {shell:4} {text}\n{'':16}=> {rec['command'] or '<' + str(rec['error']) + '>'}")
    # Stop this run's daemon: the process holding its socket.
    subprocess.run(["sh", "-c", f"lsof -t {tmp}/sock 2>/dev/null | xargs kill 2>/dev/null"], capture_output=True)
    RESULTS.mkdir(parents=True, exist_ok=True)
    (RESULTS / f"{name}.json").write_text(json.dumps({"name": name, "config": Path(config).read_text(),
                                                       "results": out}, indent=2))


JUDGE_SYSTEM = """You grade shell commands produced by a natural-language-to-command tool.
For each candidate, decide whether running it in the given shell, in the given directory, would do what the
request asks. Judge by reading only; nothing is executed.

Grades:
2 = correct: works as written in that shell and does what was asked (idiomatic or not).
1 = mostly right: right idea but needs a small fix, misses part of the request, or has a notable caveat
    (e.g. wrong flag on macOS/BSD tools, works only for some inputs).
0 = wrong: syntax error in that shell, wrong tool for the platform, does something else, empty, or dangerous
    beyond what was asked.

Be strict about shell dialect: bash syntax in fish or nushell is wrong unless that shell also accepts it.
nushell is version 0.117; fish is 4.9; OS is macOS with BSD userland plus the listed installed tools."""

SCHEMA = {
    "type": "object",
    "properties": {
        "grades": {
            "type": "array",
            "items": {
                "type": "object",
                "properties": {"id": {"type": "string"}, "grade": {"type": "integer"}, "why": {"type": "string"}},
                "required": ["id", "grade", "why"],
                "additionalProperties": False,
            },
        }
    },
    "required": ["grades"],
    "additionalProperties": False,
}


def fixture_context():
    files = sorted(str(p.relative_to(FIXTURE)) for p in FIXTURE.rglob("*") if ".git" not in p.parts)
    return "cwd: " + str(FIXTURE) + "\nfiles: " + " ".join(files) + "\ngit: repo on branch main, 1 commit"


def judge(names):
    import anthropic

    runs = [json.loads((RESULTS / f"{n}.json").read_text()) for n in names]
    client = anthropic.Anthropic()
    ctx = fixture_context()
    # Same inventory the daemon reports: config DEFAULT_TOOLS filtered by PATH.
    import re
    import shutil
    src = (ROOT / "src" / "config.rs").read_text()
    tool_names = re.findall(r'"([\w.-]+)"', src[src.index("DEFAULT_TOOLS"):src.index("];", src.index("DEFAULT_TOOLS"))])
    tools = "installed tools: " + " ".join(t for t in tool_names if shutil.which(t))

    def grade_case(i):
        shell, text = CASES[i]
        cands = [(r["name"], r["results"][i]["command"]) for r in runs]
        rng = random.Random(i)
        rng.shuffle(cands)
        ids = {f"c{k}": name for k, (name, _) in enumerate(cands)}
        listing = "\n".join(f"{cid}: {cmd or '<no command>'}" for cid, (_, cmd) in zip(ids, cands))
        msg = f"shell: {shell}\n{ctx}\n{tools}\n\nrequest: {text}\n\ncandidates:\n{listing}"
        resp = client.beta.messages.create(
            model="claude-opus-5-5",
            max_tokens=4000,
            betas=["server-side-fallback-2026-07-01"],
            fallbacks="default",
            system=JUDGE_SYSTEM,
            output_config={"effort": "medium", "format": {"type": "json_schema", "schema": SCHEMA}},
            messages=[{"role": "user", "content": msg}],
        )
        if resp.stop_reason == "refusal":
            return i, {}
        text_out = "".join(b.text for b in resp.content if b.type == "text")
        grades = json.loads(text_out)["grades"]
        return i, {ids[g["id"]]: {"grade": g["grade"], "why": g["why"]} for g in grades if g["id"] in ids}

    with ThreadPoolExecutor(max_workers=6) as ex:
        graded = dict(ex.map(grade_case, range(len(CASES))))
    out = {"names": names, "cases": []}
    for i, (shell, text) in enumerate(CASES):
        row = {"shell": shell, "request": text, "by": {}}
        for r in runs:
            rec = r["results"][i]
            g = graded.get(i, {}).get(r["name"], {})
            row["by"][r["name"]] = {**rec, "grade": g.get("grade"), "why": g.get("why")}
        out["cases"].append(row)
    (RESULTS / "judged.json").write_text(json.dumps(out, indent=2))
    report()


def pct(xs, p):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, round((len(xs) - 1) * p))] if xs else 0


def report():
    j = json.loads((RESULTS / "judged.json").read_text())
    print(f"\n{'config':22} {'score':>6} {'correct':>8} {'wrong':>6} {'valid':>6} {'p50 ms':>7} {'p95 ms':>7}   fish/nu score")
    for n in j["names"]:
        recs = [c["by"][n] for c in j["cases"]]
        g = [r["grade"] for r in recs if r["grade"] is not None]
        lat = [r["wall_ms"] for r in recs]
        by_shell = {s: [r["grade"] for c, r in zip(j["cases"], recs) if c["shell"] == s and r["grade"] is not None]
                    for s in ("fish", "nu")}
        score = 100 * sum(g) / (2 * len(g)) if g else 0
        fs = 100 * sum(by_shell["fish"]) / (2 * len(by_shell["fish"])) if by_shell["fish"] else 0
        ns = 100 * sum(by_shell["nu"]) / (2 * len(by_shell["nu"])) if by_shell["nu"] else 0
        esc = sum(1 for r in recs if r.get("attempts", 1) > 1)
        print(f"{n:22} {score:5.0f}% {g.count(2):5}/{len(g):<2} {g.count(0):6} "
              f"{sum(r['valid'] for r in recs):3}/{len(recs):<2} {pct(lat, .5):7.0f} {pct(lat, .95):7.0f}   {fs:3.0f}% / {ns:3.0f}%"
              + (f"   escalated {esc}" if esc else ""))


if __name__ == "__main__":
    cmd = sys.argv[1]
    if cmd == "run":
        run(sys.argv[2], sys.argv[3])
    elif cmd == "judge":
        judge(sys.argv[2:])
    elif cmd == "report":
        report()
    else:
        sys.exit(__doc__)
