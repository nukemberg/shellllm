# shellllm fish integration. Install with `shellllm install fish`, or load with:
#   shellllm init fish | source
#
#   Ctrl-G          translate the buffer into a command (empty buffer after a
#                   failure: fix the last command)
#   ?? <request>    same, from the prompt; the answer lands in the next buffer.
#                   Quote requests containing > | ; & ( ) - the shell parses them.
#   ??              (no args) fix the last failed command
#
# Options (set before or after sourcing; read at use time):
#   set -g shellllm_key alt-g      rebind (before sourcing)
#   set -U shellllm_not_found 1    on "Unknown command", ask for a fix, print it,
#                                  and let Ctrl-G on the empty prompt insert it.
#                                  Sends the failed line + context to the model.
# Nothing generated is ever executed: it only goes into the buffer.

function __shellllm_is_ours --argument-names line
    string match -qr '^\s*\?\?(\s|$)' -- $line
end

function __shellllm_preexec --on-event fish_preexec
    set -g __shellllm_cur_cmd $argv[1]
    # A new command starts: any not-found suggestion is stale now.
    set -e __shellllm_suggestion
end

function __shellllm_postexec --on-event fish_postexec
    # $status here is the exit status of the command the user just ran;
    # inside a key binding it is not reliable, so capture it now.
    set -l st $status
    # `??` itself must not become "the last command" that fix mode repairs.
    __shellllm_is_ours $argv[1]; and return
    set -g __shellllm_status $st
    set -g __shellllm_last_cmd $argv[1]
end

# Ask the daemon. $argv: request words (empty = fix mode). Prints the command.
function __shellllm_ask
    set -l code 0
    set -q __shellllm_status; and set code $__shellllm_status
    set -l last ""
    set -q __shellllm_last_cmd; and set last $__shellllm_last_cmd
    __shellllm_ask_with $code "$last" $argv
end

function __shellllm_ask_with --argument-names code last
    history --null --max 10 | command shellllm ask --shell fish \
        --shell-version $FISH_VERSION --cwd $PWD --exit-code $code \
        --last-cmd "$last" --session fish:$fish_pid --history-stdin -- $argv[3..]
end

function __shellllm_widget
    set -l buf (commandline)
    set -l code 0
    set -q __shellllm_status; and set code $__shellllm_status
    if test -z (string trim -- "$buf")
        # A suggestion from the not-found handler is ready: insert, no request.
        if set -q __shellllm_suggestion
            commandline -r -- $__shellllm_suggestion
            set -e __shellllm_suggestion
            commandline -f end-of-line repaint
            return
        end
        # Empty buffer: "fix the last command" if it failed (US4), else nothing to do.
        test $code -eq 0; and return
    end
    set -l out (__shellllm_ask $buf)
    if test $status -eq 0; and test -n "$out"
        commandline -r -- $out
        commandline -f end-of-line
    end
    commandline -f repaint
end

function '??' --description 'shellllm: describe a command; the answer lands in the next prompt'
    if test (count $argv) -eq 0
        if not set -q __shellllm_status; or test $__shellllm_status -eq 0
            echo "usage: ?? <what you want to do>   (no args: fix the last failed command)" >&2
            return 2
        end
    end
    set -l out (__shellllm_ask $argv)
    or return 1
    test -n "$out"; or return 1
    commandline -r -- $out
end

# Wrap fish's handler so its usual message stays, then optionally suggest.
if not functions -q __shellllm_orig_cnf; and functions -q fish_command_not_found
    functions -c fish_command_not_found __shellllm_orig_cnf
end
function fish_command_not_found
    functions -q __shellllm_orig_cnf; and __shellllm_orig_cnf $argv
    set -q shellllm_not_found; and test "$shellllm_not_found" != 0; or return
    set -l line $argv
    set -q __shellllm_cur_cmd; and set line $__shellllm_cur_cmd
    __shellllm_is_ours "$line"; and return
    set -l out (__shellllm_ask_with 127 "$line")
    or return
    test -n "$out"; or return
    set -g __shellllm_suggestion $out
    printf '%sshellllm: %s%s   %s(Ctrl-G to insert)%s\n' (set_color cyan) $out (set_color normal) \
        (set_color brblack) (set_color normal) >&2
end

set -q shellllm_key; or set -g shellllm_key ctrl-g
bind $shellllm_key __shellllm_widget
bind -M insert $shellllm_key __shellllm_widget 2>/dev/null
