# shellllm zsh integration. Install with `shellllm install zsh`, or add to .zshrc:
#   eval "$(shellllm init zsh)"
#
#   Ctrl-G          translate the buffer into a command (empty buffer after a
#                   failure: fix the last command)
#   ?? <request>    same, from the prompt; the answer lands in the next buffer.
#                   Quote requests containing > | ; & ( ) ' - the shell parses them.
#   ??              (no args) fix the last failed command
#
# Options:
#   shellllm_key='^[g'       rebind (before loading)
#   shellllm_not_found=1     on "command not found", ask for a fix, print it, and
#                            let Ctrl-G on the empty prompt insert it. Sends the
#                            failed line + context to the model.
# Nothing generated is ever executed: it only goes into the buffer.

if [[ -o interactive ]]; then

zmodload zsh/parameter
autoload -Uz add-zsh-hook

# Where the not-found handler leaves its suggestion. A file, because zsh runs
# the handler in a subshell. In a user-owned directory, not shared /tmp.
typeset -g __shellllm_stash="${XDG_STATE_HOME:-$HOME/.local/state}/shellllm/suggestion-zsh-$$"
command rm -f -- $__shellllm_stash

# Every function, and the load-time code below, runs under `emulate -L zsh`:
# user options (ksh_arrays, sh_word_split, warn_create_global, ...) must not
# change how this code runs.

__shellllm_is_ours() { emulate -L zsh; [[ $1 =~ '^[[:space:]]*\?\?([[:space:]]|$)' ]] }

__shellllm_preexec() {
  emulate -L zsh
  typeset -g __shellllm_cur_cmd=$1
  # A new command starts: any not-found suggestion is stale now.
  command rm -f -- $__shellllm_stash
  # `??` itself must not become "the last command" that fix mode repairs.
  __shellllm_is_ours $1 || typeset -g __shellllm_pending=$1
}

__shellllm_precmd() {
  local st=$?
  emulate -L zsh
  (( ${+__shellllm_pending} )) || return 0
  typeset -g __shellllm_status=$st __shellllm_last_cmd=$__shellllm_pending
  unset __shellllm_pending
}

add-zsh-hook preexec __shellllm_preexec
add-zsh-hook precmd __shellllm_precmd

# $1 exit code, $2 last command, rest: request words (none = fix mode).
__shellllm_ask() {
  emulate -L zsh
  local code=$1 last=$2
  shift 2
  # $history lists newest first, which is what --history-stdin wants.
  print -rNC1 -- "${(@)${(@v)history}[1,10]}" |
    SHELLLLM_ALIASES=$(alias) command shellllm ask --shell zsh --shell-version $ZSH_VERSION --cwd $PWD \
      --exit-code $code --last-cmd "$last" --session zsh:$$ --history-stdin -- "$@"
}

__shellllm_widget() {
  emulate -L zsh
  local code=${__shellllm_status:-0} out err errfile
  if [[ -z ${BUFFER//[[:space:]]/} ]]; then
    # A suggestion from the not-found handler is ready: insert, no request.
    if [[ -s $__shellllm_stash ]]; then
      BUFFER=$(<$__shellllm_stash)
      CURSOR=${#BUFFER}
      command rm -f -- $__shellllm_stash
      return
    fi
    # Empty buffer: "fix the last command" if it failed (US4), else nothing to do.
    (( code )) || return 0
  fi
  zle -R "shellllm: ..."
  errfile=$(command mktemp) || return
  out=$(__shellllm_ask $code "${__shellllm_last_cmd-}" "$BUFFER" 2>$errfile)
  local st=$?
  err=$(<$errfile)
  command rm -f -- $errfile
  if (( st == 0 )) && [[ -n $out ]]; then
    BUFFER=$out
    CURSOR=${#BUFFER}
    zle -R -c
  elif (( st != 130 )); then
    zle -M -- "${err:-shellllm: exit $st}"
  fi
}
zle -N __shellllm_widget

__shellllm_qq() {
  emulate -L zsh
  if (( $# == 0 && ${__shellllm_status:-0} == 0 )); then
    print -u2 "usage: ?? <what you want to do>   (no args: fix the last failed command)"
    return 2
  fi
  local out
  out=$(__shellllm_ask ${__shellllm_status:-0} "${__shellllm_last_cmd-}" "$@") || return 1
  [[ -n $out ]] || return 1
  print -rz -- $out
}
# An alias, so that noglob applies and `??` is not taken as a glob pattern.
alias '??'='noglob __shellllm_qq'

# Keep any existing not-found handler, then optionally suggest.
() {
  emulate -L zsh
  if (( ${+functions[command_not_found_handler]} && ! ${+functions[__shellllm_orig_cnf]} )) &&
    [[ $functions[command_not_found_handler] != *__shellllm* ]]; then
    functions[__shellllm_orig_cnf]=$functions[command_not_found_handler]
  fi
}
command_not_found_handler() {
  local st=127
  if (( ${+functions[__shellllm_orig_cnf]} )); then
    __shellllm_orig_cnf "$@"
    st=$?
  else
    print -ru2 -- "zsh: command not found: $1"
  fi
  # Here, not first: the user's own handler keeps their options.
  emulate -L zsh
  [[ ${shellllm_not_found:-0} != 0 ]] || return $st
  local line=${__shellllm_cur_cmd:-"$*"} out
  __shellllm_is_ours $line && return $st
  out=$(__shellllm_ask 127 $line) || return $st
  [[ -n $out ]] || return $st
  command mkdir -p -m 700 -- ${__shellllm_stash:h} && print -r -- $out >| $__shellllm_stash || return $st
  print -ru2 -- "shellllm: $out   (Ctrl-G to insert)"
  return $st
}

() {
  emulate -L zsh
  local map
  for map in emacs viins vicmd; do
    bindkey -M $map "${shellllm_key:-^G}" __shellllm_widget
  done
}

fi
