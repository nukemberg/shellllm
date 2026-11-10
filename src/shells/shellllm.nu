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
