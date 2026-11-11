# /// script
# requires-python = ">=3.11"
# dependencies = ["pexpect>=4.9"]
# ///
"""Drive the fish widget in a real pty against a stub `shellllm`.

Usage: uv run tests/shell/fish_widget.py path/to/shellllm
The stub records argv and stdin, then prints a fixed command, so this checks
the widget <-> CLI contract without a daemon or a model.
"""

import os
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import pexpect

real = Path(sys.argv[1]).resolve()
tmp = Path(tempfile.mkdtemp(prefix="sl-fish-"))
bindir = tmp / "bin"
bindir.mkdir()
record = tmp / "record"
stub = bindir / "shellllm"
stub.write_text(f"""#!/bin/sh
printf '%s\\n' "$@" > {record}.args
echo call >> {record}.count
cat > {record}.stdin
echo 'fd -t f -S +100m'
""")
stub.chmod(0o755)
snippet = subprocess.run([real, "init", "fish"], check=True, capture_output=True, text=True).stdout
(tmp / "init.fish").write_text(snippet)

env = dict(os.environ, PATH=f"{bindir}:{os.environ['PATH']}", XDG_DATA_HOME=str(tmp / "data"),
           XDG_CONFIG_HOME=str(tmp / "cfg"), TERM="xterm-256color")
fish = pexpect.spawn("fish", ["--no-config", "-i", "-C", f"source {tmp}/init.fish; function fish_prompt; echo -n 'PROMPT> '; end"],
                     env=env, encoding="utf-8", timeout=5, dimensions=(40, 200))
fails = []

def check(name, cond, detail=""):
    print(("ok   " if cond else "FAIL ") + name + (f"  [{detail}]" if detail and not cond else ""))
    if not cond:
        fails.append(name)

# fish 4 queries the terminal (cursor position "\x1b[6n", DA1 "\x1b[0c") around
# prompts and blocks input until answered, so play terminal while waiting.
QUERIES = {"\x1b[6n": "\x1b[1;1R", "\x1b[0c": "\x1b[?62;22c"}


def wait(pattern):
    pats = [re.escape(q) for q in QUERIES] + [pattern]
    while True:
        i = fish.expect(pats)
        if i < len(QUERIES):
            fish.send(list(QUERIES.values())[i])
        else:
            return fish.match


def settle(t=0.4):
    """Answer queries for t seconds without waiting for anything specific."""
    end = time.time() + t
    while time.time() < end:
        try:
            wait("\x00NEVER")
        except pexpect.TIMEOUT:
            pass


fish.timeout = 0.2
settle(1.5)
fish.timeout = 5
# 1. a failing command to set exit status + history
fish.send("sh -c 'exit 3'\r")
wait("PROMPT> ")
# 2. type a request and press ctrl-g
fish.send("find large files modified this week")
time.sleep(0.2)
fish.sendcontrol("g")
fish.timeout = 0.2
settle(0.6)
fish.timeout = 5
# 3. Echo the buffer instead of running it. Cursor must be at end of line for
# " MARK" to land last. "GOT(echo :)" prints as "GOT:" but echoes differently,
# so the match can only come from the command's output, not the typed line.
fish.send(" MARK")
fish.sendcontrol("a")
fish.send("echo GOT(echo :) ")
fish.send("\r")
got = wait(r"GOT: ([^\x1b\r\n]*)").group(1).strip()
check("buffer replaced, cursor at end", got == "fd -t f -S +100m MARK", got)

args = (Path(f"{record}.args").read_text().splitlines()) if Path(f"{record}.args").exists() else []
check("widget called ask", args[:3] == ["ask", "--shell", "fish"], str(args[:3]))
def arg(flag):
    return args[args.index(flag) + 1] if flag in args else None
check("exit code captured from postexec", arg("--exit-code") == "3", str(arg("--exit-code")))
check("last cmd captured", arg("--last-cmd") == "sh -c 'exit 3'", str(arg("--last-cmd")))
check("buffer passed after --", args[args.index("--") + 1:] == ["find large files modified this week"] if "--" in args else False, str(args))
check("history on stdin, NUL separated", b"sh -c 'exit 3'" in Path(f"{record}.stdin").read_bytes())

# 4. empty buffer is a no-op (no call)
Path(f"{record}.args").unlink()
wait("PROMPT> ")
fish.sendcontrol("g")
time.sleep(0.4)
check("empty buffer after success does not call ask", not Path(f"{record}.args").exists())

# 5. empty buffer after a failure: fix mode
fish.send("sh -c 'exit 4'\r")
wait("PROMPT> ")
fish.sendcontrol("g")
fish.timeout = 0.2
settle(0.6)
fish.timeout = 5
args = Path(f"{record}.args").read_text().splitlines() if Path(f"{record}.args").exists() else []
check("empty buffer after failure calls ask (fix mode)", arg("--exit-code") == "4" if args else False, str(args))

def calls():
    p = Path(f"{record}.count")
    return len(p.read_text().splitlines()) if p.exists() else 0


def echo_buffer():
    """Show the current buffer via echo, never running it."""
    fish.send(" MARK")
    fish.sendcontrol("a")
    fish.send("echo GOT(echo :) ")
    fish.send("\r")
    return wait(r"GOT: ([^\x1b\r\n]*)").group(1).strip()


# 6. `?? request` puts the answer in the next prompt's buffer
fish.sendcontrol("u")  # step 5 left its suggestion in the buffer
settle(0.3)
fish.send("?? find big files\r")
fish.timeout = 0.2
settle(1.0)
fish.timeout = 5
args = Path(f"{record}.args").read_text().splitlines()
check("?? passes the request", args[args.index("--") + 1:] == ["find", "big", "files"], str(args))
check("?? fills the next buffer", echo_buffer() == "fd -t f -S +100m MARK")

# 7. `??` alone after a failure: fix mode for the command before it
wait("PROMPT> ")
fish.send("sh -c 'exit 5'\r")
wait("PROMPT> ")
fish.send("??\r")
fish.timeout = 0.2
settle(1.0)
fish.timeout = 5
args = Path(f"{record}.args").read_text().splitlines()
check("?? alone = fix mode", arg("--exit-code") == "5" and arg("--last-cmd") == "sh -c 'exit 5'", str(args))
fish.sendcontrol("u")

# 8. unknown command, opt-in: suggestion printed, Ctrl-G inserts it without a new request
fish.send("set -g shellllm_not_found 1\r")
wait("PROMPT> ")
fish.send("fdd -x rs\r")
m = wait(r"shellllm: ([^\x1b\r\n]*)\x1b")
check("not-found suggestion printed", m.group(1).strip() == "fd -t f -S +100m", m.group(1))
args = Path(f"{record}.args").read_text().splitlines()
check("not-found sends failed line", arg("--exit-code") == "127" and arg("--last-cmd") == "fdd -x rs", str(args))
n = calls()
wait("PROMPT> ")
fish.sendcontrol("g")
fish.timeout = 0.2
settle(0.6)
fish.timeout = 5
check("Ctrl-G inserts suggestion with no new request", calls() == n, f"{calls()} vs {n}")
check("inserted suggestion in buffer", echo_buffer() == "fd -t f -S +100m MARK")

# 9. opt-out: no request on unknown command
fish.send("set -e shellllm_not_found\r")
wait("PROMPT> ")
n = calls()
fish.send("fdd -y\r")
wait("PROMPT> ")
fish.timeout = 0.2
settle(0.6)
fish.timeout = 5
check("not-found off by default: no request", calls() == n)

fish.send("exit\r")
fish.close()
sys.exit(1 if fails else 0)
