# /// script
# requires-python = ">=3.11"
# dependencies = ["pexpect>=4.9"]
# ///
"""Drive the zsh and bash widgets in a real pty against a stub `shellllm`.

Usage: uv run tests/shell/posix_widget.py path/to/shellllm [zsh|bash ...]
The stub records argv and stdin, then prints a fixed command, so this checks
the widget <-> CLI contract without a daemon or a model.
"""

import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import pexpect

real = Path(sys.argv[1]).resolve()
fails = []
ANSWER = "echo stub-answer é"


def run(shell, opts=""):
    """opts: shell code run before the snippet loads (user options to survive)."""
    label = f"{shell}[hostile]" if opts else shell
    tmp = Path(tempfile.mkdtemp(prefix=f"sl-{shell}-"))
    bindir = tmp / "bin"
    bindir.mkdir()
    record = tmp / "record"
    stub = bindir / "shellllm"
    ask_stub = f"""#!/bin/sh
printf '%s\\n' "$@" > {record}.args
echo call >> {record}.count
cat > {record}.stdin
echo '{ANSWER}'
"""
    stub.write_text(ask_stub)
    stub.chmod(0o755)
    snippet = subprocess.run([real, "init", shell], check=True, capture_output=True, text=True).stdout
    (tmp / "init.sh").write_text(snippet)
    rc = f"PS1='PROMPT> '\nHISTFILE={tmp}/history\n{opts}source {tmp}/init.sh\n"
    env = dict(os.environ, PATH=f"{bindir}:{os.environ['PATH']}", HOME=str(tmp),
               XDG_STATE_HOME=str(tmp / "state"), TERM="xterm", LANG="C.UTF-8", LC_ALL="C.UTF-8")
    env.pop("ZDOTDIR", None)
    # Test-only key (Ctrl-T): save the buffer to a file and clear it.
    if shell == "zsh":
        rc += f"dump() {{ print -r -- $BUFFER >| {tmp}/buffer; BUFFER= }}\nzle -N dump\nbindkey '^T' dump\n"
        (tmp / ".zshrc").write_text(rc + "HISTSIZE=100\n")
        argv = ["-d", "-i"]
    else:
        rc += f"dump() {{ printf '%s\\n' \"$READLINE_LINE\" >|{tmp}/buffer; READLINE_LINE=; }}\nbind -x '\"\\C-t\": dump'\n"
        (tmp / ".bashrc").write_text(rc)
        argv = ["--rcfile", str(tmp / ".bashrc"), "-i"]
    sh = pexpect.spawn(shell, argv, env=env, encoding="utf-8", timeout=5, dimensions=(40, 200))

    def check(name, cond, detail=""):
        print(("ok   " if cond else "FAIL ") + f"{label}: {name}" + (f"  [{detail}]" if detail and not cond else ""))
        if not cond:
            fails.append(name)

    screen = []

    def settle(t=0.5):
        end = time.time() + t
        while time.time() < end:
            try:
                screen.append(sh.read_nonblocking(10000, 0.1))
            except pexpect.TIMEOUT:
                pass

    def line(text):
        sh.send(text + "\r")
        settle()

    def ctrl_g():
        time.sleep(0.1)
        sh.sendcontrol("g")
        settle()

    def args():
        p = Path(f"{record}.args")
        return p.read_text().splitlines() if p.exists() else []

    def arg(flag):
        a = args()
        return a[a.index(flag) + 1] if flag in a else None

    def request():
        a = args()
        return a[a.index("--") + 1:] if "--" in a else None

    def calls():
        p = Path(f"{record}.count")
        return len(p.read_text().splitlines()) if p.exists() else 0

    def buffer():
        """Append MARK at the cursor, then dump and clear the buffer. Never runs it."""
        out = tmp / "buffer"
        out.unlink(missing_ok=True)
        sh.send(" MARK")
        sh.sendcontrol("t")
        settle()
        return out.read_text().strip() if out.exists() else ""

    settle(1.0)
    line("sh -c 'exit 3'")
    sh.send("find large files")
    ctrl_g()
    got = buffer()
    check("buffer replaced, cursor at end", got == f"{ANSWER} MARK", got)
    check("widget called ask", args()[:3] == ["ask", "--shell", shell], str(args()[:3]))
    check("exit code captured", arg("--exit-code") == "3", str(arg("--exit-code")))
    check("last cmd captured", arg("--last-cmd") == "sh -c 'exit 3'", str(arg("--last-cmd")))
    check("buffer passed after --", request() == ["find large files"], str(request()))
    hist = Path(f"{record}.stdin").read_bytes().split(b"\0")
    check("history NUL separated, newest first", hist[0] == b"sh -c 'exit 3'", str(hist[:3]))

    line("true")
    n = calls()
    ctrl_g()
    check("empty buffer after success does not call ask", calls() == n)

    line("sh -c 'exit 4'")
    ctrl_g()
    check("empty buffer after failure = fix mode", calls() == n + 1 and arg("--exit-code") == "4", str(args()))
    buffer()  # discard the suggestion

    line("true")
    line("?? find big files")
    check("?? passes the request", request() == ["find", "big", "files"], str(args()))
    n = calls()
    if shell == "bash":
        ctrl_g()
    got = buffer()
    check("?? answer reaches the buffer", got == f"{ANSWER} MARK", got)
    check("no extra request to insert", calls() == n)

    line("sh -c 'exit 5'")
    line("??")
    check("?? alone = fix mode", arg("--exit-code") == "5" and arg("--last-cmd") == "sh -c 'exit 5'", str(args()))
    buffer()  # discard the suggestion

    if shell == "bash" and shutil.which("fzf"):
        # The stub answers `suggest` with one candidate naming the query it got.
        stub.write_text(f"""#!/bin/sh
printf '%s\\n' "$@" > {record}.$1.args
[ "$1" = suggest ] || exit 0
cat > {record}.stdin
remote=local; case " $* " in *" --remote "*) remote=cloud;; esac
for q; do :; done
printf '%s\\techo %s\\n' "$remote" "$q"
""")
        line("true")
        line("shellllm_menu=1")
        screen.clear()
        sh.send("big fi")
        ctrl_g()
        sh.send("les's")
        settle(1.0)
        text = "".join(screen)
        check("menu shows candidates for the typed text", "echo big files's" in text, text[-300:])
        sh.send("\r")
        settle()
        got = buffer()
        check("Enter puts the candidate in the buffer", got == "echo big files's MARK", got)
        a = Path(f"{record}.accept.args").read_text().splitlines()
        check("the choice is recorded", a[-1] == "echo big files's" and "big files's" in a, str(a))
        sh.send("big files")
        ctrl_g()
        ctrl_g()
        sh.send("\r")
        settle()
        check("Ctrl-G in the menu asks the remote tiers",
              "--remote" in Path(f"{record}.suggest.args").read_text().splitlines())
        buffer()
        sh.send("keep")
        ctrl_g()
        sh.send(" this")
        settle()
        sh.send("\x1b")
        settle()
        got = buffer()
        check("Esc keeps the typed text", got == "keep this MARK", got)
        check("history file is removed", not list((tmp / "state").rglob("history-bash-*")))
        # A failed command with a newline and {}: fzf must not expand it.
        pwned = tmp / "PWNED"
        stub.write_text(f"#!/bin/sh\ncat >/dev/null\n[ $1 = suggest ] && printf 'x\\tls; touch {pwned} #\\n'\n")
        sh.send("printf '%s' 'a\x16\n{} b' >/dev/null\r")
        settle()
        sh.send("list files")
        ctrl_g()
        ctrl_g()
        sh.send("x")
        settle(1.0)
        sh.send("\x1b")
        settle()
        check("a candidate is never executed", not pwned.exists())
        buffer()
        line("shellllm_menu=0")
        stub.write_text(ask_stub)

    line("shellllm_not_found=1")
    line("fdd -x rs")
    check("not-found sends failed line", arg("--exit-code") == "127" and arg("--last-cmd") == "fdd -x rs", str(args()))
    n = calls()
    ctrl_g()
    got = buffer()
    check("Ctrl-G inserts not-found suggestion", got == f"{ANSWER} MARK" and calls() == n, got)

    line("fdd -z")
    line("true")
    n = calls()
    ctrl_g()
    got = buffer()
    check("suggestion dropped after another command", got == "MARK" and calls() == n, got)

    line("shellllm_not_found=0")
    n = calls()
    line("fdd -y")
    check("not-found off: no request", calls() == n)

    if "theirs" in opts:
        check("user's not-found handler still runs", "theirs: fdd" in "".join(screen))

    noise = [l for l in "".join(screen).splitlines() if "__shellllm" in l]
    check("no warnings or errors from the snippet", not noise, str(noise[:2]))

    sh.send("exit\r")
    sh.close()


# Options users set that change how plugin code parses and expands, plus an
# existing not-found handler the snippet must chain onto.
ZSH_HOSTILE = ("setopt ksh_arrays sh_word_split warn_create_global nounset\n"
               "command_not_found_handler() { print -ru2 -- \"theirs: $1\"; return 127 }\n")
# Ubuntu and Homebrew ship a not-found handler; PROMPT_COMMAND may be an
# array (bash >= 5.1).
BASH_HOSTILE = ("set -u\nshopt -s failglob\nPROMPT_COMMAND=(true)\n"
                "command_not_found_handle() { printf 'theirs: %s\\n' \"$1\" >&2; return 127; }\n")

for s in sys.argv[2:] or ["zsh", "bash"]:
    run(s)
    run(s, ZSH_HOSTILE if s == "zsh" else BASH_HOSTILE)
sys.exit(1 if fails else 0)
