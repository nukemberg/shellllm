# /// script
# requires-python = ">=3.11"
# dependencies = ["pexpect>=4.9"]
# ///
"""Drive the nushell widget in a real pty against a stub `shellllm`.

Usage: uv run tests/shell/nu_widget.py path/to/shellllm
Scratch XDG config; the user's nu config and history are never touched.
"""

import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import pexpect

real = Path(sys.argv[1]).resolve()
tmp = Path(tempfile.mkdtemp(prefix="sl-nu-"))
bindir = tmp / "bin"
bindir.mkdir()
rec = tmp / "calls"
rec.mkdir()
mode = tmp / "mode"
mode.write_text("ok")
stub = bindir / "shellllm"
# Each call records argv + stdin; mode file switches ok/fail.
stub.write_text(f"""#!/bin/sh
n=$(ls {rec} | grep -c '\\.args$')
printf '%s\\n' "$@" > {rec}/$n.args
cat > {rec}/$n.stdin
if [ "$(cat {mode})" = fail ]; then echo 'stub failure' >&2; exit 1; fi
echo 'ls | where size > 1mb'
""")
stub.chmod(0o755)

cfg = tmp / "xdg" / "nushell"
cfg.mkdir(parents=True)
(cfg / "init.nu").write_text(subprocess.run([real, "init", "nu"], check=True, capture_output=True, text=True).stdout)
dump = tmp / "buffer"
(cfg / "env.nu").write_text("")
(cfg / "config.nu").write_text(f"""
$env.config.show_banner = false
$env.config.history.file_format = "plaintext"
$env.PROMPT_COMMAND = {{|| "PROMPT" }}
$env.PROMPT_INDICATOR = "> "
$env.PROMPT_COMMAND_RIGHT = ""
source {cfg / "init.nu"}
# ctrl-t: dump the buffer to a file (an unrelated host command, like a user's own binding)
$env.config.keybindings ++= [{{
  name: dump, modifier: control, keycode: char_t, mode: [emacs]
  event: {{ send: executehostcommand, cmd: "commandline | save -f {dump}" }}
}}]
""")

env = dict(os.environ, PATH=f"{bindir}:{os.environ['PATH']}", XDG_CONFIG_HOME=str(tmp / "xdg"),
           XDG_DATA_HOME=str(tmp / "data"), TERM="xterm-256color")
nu = pexpect.spawn("nu", ["--config", str(cfg / "config.nu"), "--env-config", str(cfg / "env.nu")],
                   env=env, timeout=5, dimensions=(30, 120))
fails = []


def check(name, cond, detail=""):
    print(("ok   " if cond else "FAIL ") + name + (f"  [{detail}]" if detail and not cond else ""))
    if not cond:
        fails.append(name)


def pump(secs):
    """Read output for `secs`, answering cursor-position queries."""
    end = time.time() + secs
    while time.time() < end:
        try:
            b = nu.read_nonblocking(65536, timeout=0.05)
            for _ in range(b.count(b"\x1b[6n")):
                nu.send(b"\x1b[1;1R")
        except pexpect.TIMEOUT:
            pass


def typed(s, wait=0.3):
    for ch in s:
        nu.send(ch)
        pump(0.01)
    pump(wait)


def key(k, wait=0.8):
    nu.send(k)
    pump(wait)


def calls():
    out = []
    for i in range(len(list(rec.glob("*.args")))):
        out.append(((rec / f"{i}.args").read_text().splitlines(), (rec / f"{i}.stdin").read_bytes()))
    return out


def arg(args, flag):
    return args[args.index(flag) + 1] if flag in args else None


def buffer():
    dump.unlink(missing_ok=True)
    key("\x14", 0.8)
    return dump.read_text() if dump.exists() else None


pump(2.0)
typed("^sh -c 'exit 3'")
key("\r", 1.0)
typed("find large files")
key("\x07", 1.0)  # ctrl-g

c = calls()
check("widget called ask once", len(c) == 1, str(len(c)))
args, stdin = c[0] if c else ([], b"")
check("shell nu", args[:3] == ["ask", "--shell", "nu"], str(args[:3]))
check("exit code from hook", arg(args, "--exit-code") == "3", str(arg(args, "--exit-code")))
check("last cmd from hook", arg(args, "--last-cmd") == "^sh -c 'exit 3'", str(arg(args, "--last-cmd")))
check("buffer after --", args[args.index("--") + 1:] == ["find large files"] if "--" in args else False, str(args))
check("history NUL-separated on stdin", b"^sh -c 'exit 3'" in stdin, repr(stdin[:80]))
check("buffer replaced", buffer() == "ls | where size > 1mb")

# Fix mode, pressed twice: the second press must still see exit 4.
key("\x15", 0.3)  # ctrl-u: clear
typed("^sh -c 'exit 4'")
key("\r", 1.0)
key("\x07", 1.0)
key("\x15", 0.3)
key("\x07", 1.0)
codes = [arg(a, "--exit-code") for a, _ in calls()[1:]]
check("fix mode, repeated presses keep exit code", codes == ["4", "4"], str(codes))

# Failure: buffer preserved.
key("\x15", 0.3)
mode.write_text("fail")
typed("keep me")
key("\x07", 1.0)
check("failure keeps the buffer", buffer() == "keep me")

mode.write_text("ok")
key("\x15", 0.3)

# `?? request`: answer lands in the next prompt's buffer
n = len(calls())
typed("?? find big files")
key("\r", 1.2)
args = calls()[-1][0] if len(calls()) > n else []
check("?? passes the request", args[args.index("--") + 1:] == ["find big files"] if "--" in args else False, str(args))
check("?? fills the next buffer", buffer() == "ls | where size > 1mb")

# `??` alone after a failure: fix mode for the command before it
key("\x15", 0.3)
typed("^sh -c 'exit 6'")
key("\r", 1.0)
typed("??")
key("\r", 1.2)
args = calls()[-1][0]
check("?? alone = fix mode", arg(args, "--exit-code") == "6" and arg(args, "--last-cmd") == "^sh -c 'exit 6'", str(args))

# unknown command, opt-in
key("\x15", 0.3)
typed("$env.SHELLLLM_NOT_FOUND = true")
key("\r", 0.8)
n = len(calls())
typed("fdd -x rs")
key("\r", 1.5)
args = calls()[-1][0] if len(calls()) > n else []
check("not-found asks with failed line", arg(args, "--exit-code") == "127" and arg(args, "--last-cmd") == "fdd -x rs", str(args))
n = len(calls())
key("\x07", 1.0)
check("Ctrl-G inserts suggestion with no new request", len(calls()) == n, f"{len(calls())} vs {n}")
check("inserted suggestion in buffer", buffer() == "ls | where size > 1mb")

# off: no request
key("\x15", 0.3)
typed("$env.SHELLLLM_NOT_FOUND = false")
key("\r", 0.8)
n = len(calls())
typed("fdd -y")
key("\r", 1.2)
check("not-found off: no request", len(calls()) == n)

nu.sendcontrol("d")
nu.close(force=True)
sys.exit(1 if fails else 0)
