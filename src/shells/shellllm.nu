# shellllm nushell integration (nu >= 0.117). Install with `shellllm install nu`
# (re-run after upgrading), or by hand:
#   mkdir ($nu.user-autoload-dirs | first)
#   shellllm init nu | save -f ($nu.user-autoload-dirs | first | path join shellllm.nu)
# Autoload runs after config.nu, so hooks appended here survive a config that
# assigns $env.config.hooks wholesale. Change `keycode: char_g` to rebind.
#
#   Ctrl-G          translate the buffer into a command (empty buffer after a
#                   failure: fix the last command)
#   ?? <request>    same, from the prompt; the answer lands in the next buffer.
#                   Quote requests with nu syntax in them: ?? "files > 1mb"
#   ??              (no args) fix the last failed command
#
# Option, read at use time:
#   $env.SHELLLLM_NOT_FOUND = true   on an unknown command, ask for a fix and
#                                    show it; Ctrl-G on the empty prompt inserts
#                                    it. Sends the failed line + context to the model.
# Nothing generated is ever executed: it only goes into the buffer.

# executehostcommand resets $env.LAST_EXIT_CODE (and re-runs pre_prompt), so a
# second Ctrl-G would see 0. Capture the exit code and text of the last command
# the user actually ran; ignore our own widget and `??` invocations.
$env.config.hooks.pre_execution = ($env.config.hooks.pre_execution? | default [] | append {||
  let cmd = (commandline)
  $env.__shellllm_in_widget = ($cmd starts-with "__shellllm_widget") or ($cmd | str trim | str starts-with "??")
  if not $env.__shellllm_in_widget {
    $env.__shellllm_last_cmd = $cmd
    # A hook that errors loses all its env changes, so guard the delete.
    let stash = (__shellllm_stash)
    if ($stash | path exists) { rm -f $stash }
  }
})
$env.config.hooks.pre_prompt = ($env.config.hooks.pre_prompt? | default [] | append {||
  if not ($env.__shellllm_in_widget? | default false) { $env.__shellllm_exit = $env.LAST_EXIT_CODE }
})

# Where the not-found hook leaves its suggestion. A file, because env changes
# made inside the command_not_found closure don't survive it.
def __shellllm_stash [] { $nu.temp-dir | path join $"shellllm-suggestion-($nu.pid)" }

# Run `shellllm ask`; returns {exit_code, stdout, stderr}. Empty buf = fix mode.
def __shellllm_request [buf: string, code: int, last: string] {
  let args = [
    --shell nu --shell-version (version | get version) --cwd $env.PWD
    --exit-code $code --last-cmd $last
    --session $"nu:($nu.pid)" --history-stdin
  ]
  try {
    history | last 10 | get command | reverse | str join (char nul)
    | ^shellllm ask ...$args -- $buf
    | complete
  } catch {|e| {exit_code: 127, stdout: "", stderr: $e.msg} }
}

def __shellllm_report [r: record] {
  # 130 / negative = interrupted by Ctrl-C: stay silent. The surrounding
  # newlines matter: without them reedline's redraw overwrites the message.
  if $r.exit_code > 0 and $r.exit_code != 130 {
    let msg = ($r.stderr | str trim | default -e $"exit ($r.exit_code)")
    print -e $"\n(ansi red)shellllm: ($msg)(ansi reset)\n"
  }
}

def __shellllm_widget [] {
  let buf = (commandline)
  let code = ($env.__shellllm_exit? | default 0)
  if ($buf | str trim | is-empty) {
    # A suggestion from the not-found hook is ready: insert, no request.
    let stash = (__shellllm_stash)
    if ($stash | path exists) {
      let s = (open --raw $stash | str trim)
      rm -f $stash
      if ($s | is-not-empty) {
        commandline edit --replace $s
        commandline set-cursor --end
        return
      }
    }
    # Empty buffer: "fix the last command" if it failed (US4), else nothing to do.
    if $code == 0 { return }
  }
  # Waiting marker. reedline is blocked and cannot repaint; its redraw erases this.
  print -n -e $" (ansi dark_gray)…(ansi reset)"
  let r = (__shellllm_request $buf $code ($env.__shellllm_last_cmd? | default ""))
  let out = ($r.stdout | str trim --right)
  if $r.exit_code == 0 and ($out | is-not-empty) {
    commandline edit --replace $out
    commandline set-cursor --end
  } else {
    __shellllm_report $r
  }
}

# `?? find big files` -> the answer is placed in the next prompt's buffer.
def "??" [...words: string] {
  let code = ($env.__shellllm_exit? | default 0)
  if ($words | is-empty) and $code == 0 {
    print -e "usage: ?? <what you want to do>   (no args: fix the last failed command)"
    return
  }
  let r = (__shellllm_request ($words | str join " ") $code ($env.__shellllm_last_cmd? | default ""))
  let out = ($r.stdout | str trim --right)
  if $r.exit_code == 0 and ($out | is-not-empty) {
    commandline edit --replace $out
  } else {
    __shellllm_report $r
  }
}

# Unknown command: optionally ask for a fix. Wraps any existing hook.
let __shellllm_prev_cnf = ($env.config.hooks.command_not_found? | default null)
$env.config.hooks.command_not_found = {|cmd_name|
  let prev = if $__shellllm_prev_cnf != null { do $__shellllm_prev_cnf $cmd_name } else { null }
  if not ($env.SHELLLLM_NOT_FOUND? | default false) { return $prev }
  let line = ($env.__shellllm_last_cmd? | default $cmd_name)
  let r = (__shellllm_request "" 127 $line)
  let out = ($r.stdout | str trim --right)
  if $r.exit_code != 0 or ($out | is-empty) { return $prev }
  $out | save -f (__shellllm_stash)
  $"shellllm: ($out)   (Ctrl-G to insert)"
}

$env.config.keybindings ++= [{
  name: shellllm, modifier: control, keycode: char_g, mode: [emacs vi_insert vi_normal]
  event: { send: executehostcommand, cmd: "__shellllm_widget" }
}]
