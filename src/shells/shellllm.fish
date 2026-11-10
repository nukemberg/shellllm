# shellllm fish integration. Load with:
#   shellllm init fish | source
# Bind a different key with: set -g shellllm_key alt-g (before sourcing)

function __shellllm_postexec --on-event fish_postexec
    # $status here is the exit status of the command the user just ran;
    # inside a key binding it is not reliable, so capture it now.
    set -g __shellllm_status $status
    set -g __shellllm_last_cmd $argv[1]
end

function __shellllm_widget
    set -l buf (commandline)
    set -l code 0
    set -q __shellllm_status; and set code $__shellllm_status
    # Empty buffer: "fix the last command" if it failed (US4), else nothing to do.
    if test -z (string trim -- "$buf"); and test $code -eq 0
        return
    end
    set -l last ""
    set -q __shellllm_last_cmd; and set last $__shellllm_last_cmd
    set -l out (history --null --max 10 | command shellllm ask --shell fish \
        --shell-version $FISH_VERSION --cwd $PWD --exit-code $code \
        --last-cmd "$last" --session fish:$fish_pid --history-stdin -- $buf)
    set -l rc $status
    if test $rc -eq 0; and test -n "$out"
        commandline -r -- $out
        commandline -f end-of-line
    end
    commandline -f repaint
end

set -q shellllm_key; or set -g shellllm_key ctrl-g
bind $shellllm_key __shellllm_widget
bind -M insert $shellllm_key __shellllm_widget 2>/dev/null
