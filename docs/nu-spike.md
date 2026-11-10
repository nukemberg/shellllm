# nushell integration spike (sl-05n.10)

Environment: macOS, nu 0.117.0. Interactive nu was driven through a pty (`pexpect`), and the screen was rendered with `pyte` (the harness answers reedline's `ESC[6n` cursor queries). Scratch config, scratch history (`XDG_CONFIG_HOME` pointed at a temp dir), and a stub in place of `shellllm ask`: it logs argv and stdin, sleeps 0.5 s (2 s in "slow" mode), then prints `ls | where size > 1mb`, or exits 1 with an error on stderr. Buffer state was read back with a second `executehostcommand` binding that writes `{buf, cursor, lec}` to a file.

## Results

**1. `commandline edit --replace` inside `executehostcommand`: works.** `find big files` + Ctrl-G gives buffer `ls | where size > 1mb`, cursor 21 = length (end of line) in emacs and vi-insert, even when the cursor was mid-line before the keypress. Pressing Enter then runs the suggestion and it lands in history. *vi_normal quirk:* the cursor ends at `len-1` (normal-mode clamping, even with `commandline set-cursor --end`), and the editor is in insert mode afterwards (the prompt shows the insert indicator, and the next key is inserted before the last character). This is minor and accepted.

**2. `(commandline)` = buffer at keypress time: yes.** The stub's argv got exactly the typed text.

**3. Errors preserve the buffer, but output needs care.**
- Stub exits 1: the buffer is preserved in every variant. With the naive sketch, the stub's stderr goes straight to the terminal, but reedline's redraw (it repaints from the prompt row and clears below) **erases short messages**, so the user sees nothing. `print -e $msg` has the same problem. A message stays visible only with surrounding newlines: `print -e $"\n($msg)\n"`. `commandline set-prompt --right/--indicator` from a host command is discarded at the redraw (not visible).
- Binary not found / not executable: the naive sketch prints a full-page `nu::shell::external_command` miette error, and `complete` does **not** catch spawn failures. A `try { … | complete } catch {…}` is needed.
- Ctrl-C while waiting: SIGINT reaches the child (the tty is out of raw mode during a host command), and the buffer is preserved. The naive sketch dumps a `terminated_by_signal` error. Under `complete`, a child that exits 130 gives `exit_code: 130`, and a child killed by the signal gives `exit_code: -2`. The recommended widget stays silent for both. **`shellllm ask` should handle SIGINT by exiting 130 with no output.**
- The naive sketch also leaves `$env.LAST_EXIT_CODE` at 1 after a failure. The recommended widget leaves it at 0.

**4. `$env.LAST_EXIT_CODE` is correct only on the first press.** After `^sh -c 'exit 3'` the first Ctrl-G sees 3, but every `executehostcommand` resets it (to 0 on success), so a second press sees 0. The user's next `$env.LAST_EXIT_CODE` is clobbered the same way. Setting `$env.LAST_EXIT_CODE = $ec` at the end of the widget does not survive, because the REPL overwrites it. A plain `pre_prompt` capture does not help either, because `pre_prompt` re-runs after every host command. **`pre_execution` also fires for host commands, and `(commandline)` inside it is the host command text.** So the fix is a `pre_execution` hook that flags "this is our widget" (and records the last real command text, giving `--last-cmd` for free), plus a `pre_prompt` hook that captures `LAST_EXIT_CODE` only when the flag is off. Measured: three consecutive presses after `exit 3` all saw 3, and after `ls /nonexistent` the widget saw 1. A pre_prompt hook that runs an external (`^true`, like mise/direnv) did not disturb the capture. Remaining limitation: any *other* host-command keybinding pressed in between resets the capture to its own result (0).

**5. `history | last 10 | get command`: works with both formats.** Multiline entries come back with real `\n` (plaintext stores them as `<\n>` and decodes them). The order is oldest-first, so a `reverse` is needed: `ask --history-stdin` wants newest-first. Latency (`timeit`, median of 5, in an interactive session):

| format | 10k entries | 100k entries |
|---|---|---|
| plaintext | ~4 ms | ~23 ms |
| sqlite | ~0.35 ms | ~0.35 ms |

This is fast enough, with no need for `open … | query db`. (Raw `open --raw | lines | last 10` on plaintext is ~1 ms / ~6 ms, but it doesn't decode `<\n>`.) sqlite also stores `exit_status` per entry, which we don't use since plaintext lacks it.

**6. While waiting, the screen is frozen.** reedline is blocked: the prompt and buffer stay as they were, and nothing repaints. `commandline set-prompt` called from the host command has no visible effect. It does work from a `job spawn` closure while reedline is idle, but `commandline edit` from a job does **not** touch the REPL buffer, so an async variant can't insert the result (tested). The working marker is to print directly before blocking: `print -n -e " …"` shows `P> find big files …`, and reedline's redraw removes it afterwards. The prompt redraws correctly in every case. **Type-ahead gotcha:** keys typed during the wait are echoed by the cooked tty and then fed to reedline after the call, so they get appended to the suggestion (`ls | where size > 1mbab`). Consider having `shellllm ask` `tcflush(/dev/tty, TCIFLUSH)` before returning (not tested).

**7. No history pollution; works in vi mode.** Host commands are not written to history (checked via `history` and `history.txt`, in both plaintext and sqlite). They do appear in `pre_execution` hooks. Emacs, vi_insert and vi_normal all work (see the vi_normal cursor quirk in 1).

**8. NUL delivery: intact.** With 10 entries the stub received 9 NULs and an embedded newline unchanged, in both formats.

**Also:** an external run from a host command *without* piped stdin inherits the terminal and blocks reading it (the stub swallowed keystrokes). Always pipe something in, which `--history-stdin` does.

## Recommended `shellllm init nu`

Verified end to end in the pty harness (success, fix mode with empty buffer, repeated presses, stub failure, missing binary, Ctrl-C with exit 130 and with signal death, vi_normal, plaintext and sqlite).

```nu
# shellllm nushell integration (nu >= 0.117). Install once with:
#   mkdir ($nu.user-autoload-dirs | first)
#   shellllm init nu | save -f ($nu.user-autoload-dirs | first | path join shellllm.nu)
# Autoload runs after config.nu, so hooks appended here survive a config that
# assigns $env.config.hooks wholesale. Change `keycode: char_g` to rebind.

# executehostcommand resets $env.LAST_EXIT_CODE (and re-runs pre_prompt), so a
# second Ctrl-G would see 0. Capture the exit code and text of the last command
# the user actually ran; ignore our own widget invocations.
$env.config.hooks.pre_execution = ($env.config.hooks.pre_execution? | default [] | append {||
  let cmd = (commandline)
  $env.__shellllm_in_widget = ($cmd starts-with "__shellllm_widget")
  if not $env.__shellllm_in_widget { $env.__shellllm_last_cmd = $cmd }
})
$env.config.hooks.pre_prompt = ($env.config.hooks.pre_prompt? | default [] | append {||
  if not ($env.__shellllm_in_widget? | default false) { $env.__shellllm_exit = $env.LAST_EXIT_CODE }
})

def __shellllm_widget [] {
  let buf = (commandline)
  let code = ($env.__shellllm_exit? | default 0)
  # Empty buffer: "fix the last command" if it failed (US4), else nothing to do.
  if ($buf | str trim | is-empty) and $code == 0 { return }
  # Waiting marker. reedline is blocked and cannot repaint; its redraw erases this.
  print -n -e $" (ansi dark_gray)…(ansi reset)"
  let args = [
    --shell nu --shell-version (version | get version) --cwd $env.PWD
    --exit-code $code --last-cmd ($env.__shellllm_last_cmd? | default "")
    --session $"nu:($nu.pid)" --history-stdin
  ]
  let r = try {
    history | last 10 | get command | reverse | str join (char nul)
    | ^shellllm ask ...$args -- $buf
    | complete
  } catch {|e| {exit_code: 127, stdout: "", stderr: $e.msg} }
  let out = ($r.stdout | str trim --right)
  if $r.exit_code == 0 and ($out | is-not-empty) {
    commandline edit --replace $out
    commandline set-cursor --end
  } else if $r.exit_code > 0 and $r.exit_code != 130 {
    # (130 / negative = interrupted by Ctrl-C: stay silent.) The surrounding
    # newlines matter: without them reedline's redraw overwrites the message.
    let msg = ($r.stderr | str trim | default -e $"exit ($r.exit_code)")
    print -e $"\n(ansi red)shellllm: ($msg)(ansi reset)\n"
  }
}

$env.config.keybindings ++= [{
  name: shellllm, modifier: control, keycode: char_g, mode: [emacs vi_insert vi_normal]
  event: { send: executehostcommand, cmd: "__shellllm_widget" }
}]
```

The spike scripts (pty driver, stub, configs) were scratch files and are not committed.
