# /// script
# requires-python = ">=3.11"
# dependencies = ["pexpect>=4.9", "pyte>=0.8"]
# ///
"""Live candidates under ble.sh, in a real pty against a stub `shellllm`.

Usage: uv run tests/shell/ble_live.py path/to/shellllm [path/to/ble.sh]
Skipped when ble.sh is not installed.
"""

import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import pexpect
import pyte

real = Path(sys.argv[1]).resolve()
ble = Path(sys.argv[2] if len(sys.argv) > 2 else "~/.local/share/blesh/ble.sh").expanduser()
if not ble.exists():
    sys.exit(print("skip: no ble.sh") or 0)

tmp = Path(tempfile.mkdtemp(prefix="sl-ble-"))
(tmp / "bin").mkdir()
(tmp / "cache").mkdir()
stub = tmp / "bin" / "shellllm"
stub.write_text(f"""#!/bin/sh
echo "$@" >> {tmp}/calls
[ "$1" = suggest ] || exit 0
for q; do :; done
cat >/dev/null
case "$*" in *--explain*"bash upgrade") printf 'problem\\tnot like this\\ntry\\techo better\\n'; exit;; *--explain*) printf 'ok\\ttool: does %s\\nnote\\tmore words\\n' "$q"; exit;; esac
case "$q" in *slow*) sleep 3;; *drip*) for i in 1 2 3 4 5; do printf 'local\\techo old%s\\n' $i; sleep 0.4; done; echo end >> {tmp}/finished; exit;; esac
printf 'local\\techo one %s\\n' "$q"; sleep 0.2; printf '! local\\trm two\\n'
""")
stub.chmod(0o755)
snippet = subprocess.run([real, "init", "bash"], check=True, capture_output=True, text=True).stdout
(tmp / "init.sh").write_text(snippet)
# Makes ble.sh show the rest of these lines as grey text after the cursor.
(tmp / "history").write_text("grey words here and more\nfaded words here and more\n")
(tmp / ".bashrc").write_text(
    f"source {ble} --attach=none\nPS1='PROMPT> '\nHISTFILE={tmp}/history\nshellllm_live=1\n"
    f"source {tmp}/init.sh\nble-attach\n")
env = dict(os.environ, PATH=f"{tmp}/bin:{os.environ['PATH']}", HOME=str(tmp), TERM="xterm-256color",
           XDG_STATE_HOME=str(tmp / "state"), XDG_CACHE_HOME=str(tmp / "cache"), LANG="C.UTF-8", LC_ALL="C.UTF-8")
sh = pexpect.spawn("bash", ["--rcfile", str(tmp / ".bashrc"), "-i"], env=env, encoding="utf-8", dimensions=(30, 110))
screen = pyte.Screen(110, 30)
stream = pyte.Stream(screen)
fails = []


def settle(t):
    end = time.time() + t
    while time.time() < end:
        try:
            data = sh.read_nonblocking(65536, 0.05)
            # Answer the terminal queries ble.sh waits for.
            if "\x1b[6n" in data:
                sh.send(f"\x1b[{screen.cursor.y + 1};{screen.cursor.x + 1}R")
            stream.feed(data)
        except pexpect.TIMEOUT:
            pass
        except pexpect.EOF:
            return


def text():
    return "\n".join(line.rstrip() for line in screen.display).strip()


def calls():
    p = tmp / "calls"
    return p.read_text().splitlines() if p.exists() else []


def check(name, cond):
    print(("ok   " if cond else "FAIL ") + name)
    if not cond:
        fails.append(name)
        print("-----\n" + text() + "\n-----", *calls()[-3:], sep="\n")


def clear():
    sh.sendcontrol("u")
    settle(0.6)


settle(6)
sh.send("echo hi there")
settle(1.2)
check("a command that exists is explained", "PROMPT> echo hi there\n✓ tool: does echo hi there\n  more words" in text() and "Alt-" not in text())
clear()
sh.send("biggest files here")
settle(1.6)
check("candidates appear below the line", "PROMPT> biggest files here\nAlt-1  echo one biggest files here\nAlt-2  rm two" in text())
check("destructive ones are marked", "rm two  (careful)" in text())
sh.send("x")
settle(1.6)
check("they follow the text", "echo one biggest files herex" in text() and text().count("Alt-1") == 1)
sh.send("\x1b1")
settle(0.8)
check("Alt-1 inserts, runs nothing", "PROMPT> echo one biggest files herex" in text() and "Alt-1" not in text())
check("the choice is recorded", any(c.startswith("accept") for c in calls()))
clear()
sh.send("very slow request")
settle(1.0)
sh.send(" b")
settle(0.1)
clear()
settle(3.5)
check("an abandoned request shows nothing", "Alt-" not in text())
sh.send("drip feed please")
settle(1.0)
clear()
sh.send("biggest files now")
settle(3.0)
check("a stopped client is really stopped", not (tmp / "finished").exists())
check("and leaves nothing in the new list", "old" not in text() and "echo one biggest files now" in text())
clear()
sh.send("""say 'a' "$(touch PWNED)" `touch PWNED` שלום""")
settle(1.6)
sh.send("\x1b1")
settle(0.8)
check("quoting survives, nothing runs", """echo one say 'a' "$(touch PWNED)" `touch PWNED`""" in text() and not Path("PWNED").exists())
clear()
sh.send("apt install curl")
settle(1.6)
check("tools from other systems count", "echo one apt install curl" in text())
sh.send("\r")
settle(1.0)
check("the list goes away on Enter", "Alt-" not in text())
n = len(calls())
sh.send("find files bigger than 1gb")
settle(1.4)
check("words after a known command count", len(calls()) > n)
clear()
n = len(calls())
sh.send("find . -name x -type f")
settle(1.2)
check("real arguments are explained", len(calls()) == n + 1 and "--explain" in calls()[-1])
clear()
sh.send("bash upgrade")
settle(1.6)
check("a problem comes with a better command", "✗ not like this\nAlt-1  echo better" in text())
sh.send("\x1b1")
settle(0.8)
check("which Alt-1 inserts", "PROMPT> echo better" in text())
clear()
sh.send("grey words here")
settle(1.8)
check("ble.sh suggests the rest of the line", "PROMPT> grey words here and more" in text())
check("its grey text is not part of the request", calls()[-1].endswith("-- grey words here"))
sh.send("\x1b1")
settle(0.8)
check("Alt-1 inserts over grey text", "PROMPT> echo one grey words here" in text())
clear()
sh.send("faded words here")
settle(1.8)
sh.sendcontrol("g")
settle(0.8)
check("Ctrl-G asks despite grey text", calls()[-1].startswith("ask") and calls()[-1].endswith("-- faded words here"))
clear()
sh.send("biggest files last")
settle(0.5)
clear()
sh.sendcontrol("d")
settle(1.5)
check("no files left behind", not list((tmp / "state").rglob("live-bash-*")))
sh.close(force=True)
sys.exit(1 if fails else 0)
