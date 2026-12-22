# shellllm bash integration (bash >= 4). Install with `shellllm install bash`, or
# add to .bashrc:
#   eval "$(shellllm init bash)"
#
#   Ctrl-G          translate the buffer into a command (empty buffer after a
#                   failure: fix the last command)
#   ?? <request>    same, from the prompt. bash cannot prefill the next prompt:
#                   the answer is printed, and Ctrl-G on the empty prompt inserts
#                   it. Quote requests containing > | ; & ( ) * ' - the shell
#                   parses them.
#   ??              (no args) fix the last failed command
#
# Options:
#   shellllm_key='\eg'       rebind (before loading; `bind` key syntax)
#   shellllm_not_found=1     on "command not found", ask for a fix, print it, and
#                            let Ctrl-G on the empty prompt insert it. Sends the
#                            failed line + context to the model.
# Nothing generated is ever executed: it only goes into the buffer.

if [[ $- == *i* ]] && ((BASH_VERSINFO[0] >= 4)); then

# Suggestion waiting for Ctrl-G: history number on line 1, command after it. A
# file, because the not-found handler runs in a subshell. In a user-owned
# directory, not shared /tmp.
__shellllm_stash=${XDG_STATE_HOME:-$HOME/.local/state}/shellllm/suggestion-bash-$$
command rm -f -- "$__shellllm_stash"

__shellllm_is_ours() { [[ $1 =~ ^[[:space:]]*\?\?([[:space:]]|$) ]]; }

# Sets __shellllm_num and __shellllm_line from the newest history entry.
__shellllm_newest() {
  local entry re=$'^[ ]*([0-9]+)[* ] (.*)$'
  entry=$(HISTTIMEFORMAT='' builtin history 1)
  __shellllm_num=0 __shellllm_line=
  [[ $entry =~ $re ]] && __shellllm_num=${BASH_REMATCH[1]} __shellllm_line=${BASH_REMATCH[2]}
}

__shellllm_prompt() {
  local st=$?
  local __shellllm_num __shellllm_line made
  __shellllm_newest
  if [[ -z ${__shellllm_seen-} ]]; then
    # First prompt: history holds the previous session, nothing ran here yet.
    __shellllm_seen=$__shellllm_num
    return $st
  fi
  # A command ran since the suggestion was made: it is stale.
  if [[ -f $__shellllm_stash ]]; then
    read -r made <"$__shellllm_stash"
    [[ $made == "$__shellllm_num" ]] || command rm -f -- "$__shellllm_stash"
  fi
  # `??` itself must not become "the last command" that fix mode repairs.
  if ! __shellllm_is_ours "$__shellllm_line"; then
    __shellllm_status=$st
    __shellllm_last_cmd=$__shellllm_line
  fi
  return $st
}

# First in PROMPT_COMMAND, so $? is still the user's command's.
if [[ "${PROMPT_COMMAND[*]-}" != *__shellllm_prompt* ]]; then
  if [[ $(declare -p PROMPT_COMMAND 2>/dev/null) == "declare -a"* ]]; then
    PROMPT_COMMAND=(__shellllm_prompt "${PROMPT_COMMAND[@]}")
  else
    PROMPT_COMMAND="__shellllm_prompt${PROMPT_COMMAND:+$'\n'$PROMPT_COMMAND}"
  fi
fi

# Last 10 history entries, NUL separated, newest first.
__shellllm_history() {
  local line i re=$'^[ ]*[0-9]+[* ] (.*)$'
  local -a items=()
  while IFS= read -r line; do
    if [[ $line =~ $re ]]; then
      items+=("${BASH_REMATCH[1]}")
    elif ((${#items[@]})); then
      items[${#items[@]} - 1]+=$'\n'$line # multi-line entry
    fi
  done < <(HISTTIMEFORMAT='' builtin history 10)
  for ((i = ${#items[@]} - 1; i >= 0; i--)); do
    printf '%s\0' "${items[i]}"
  done
}

# $1 exit code, $2 last command, rest: request words (none = fix mode).
__shellllm_ask() {
  local code=$1 last=$2
  shift 2
  __shellllm_history |
    command shellllm ask --shell bash --shell-version "$BASH_VERSION" --cwd "$PWD" \
      --exit-code "$code" --last-cmd "$last" --session "bash:$$" --history-stdin -- "$@"
}

# Keep a suggestion for Ctrl-G and tell the user about it.
__shellllm_offer() {
  local __shellllm_num __shellllm_line
  __shellllm_newest
  command mkdir -p -m 700 -- "${__shellllm_stash%/*}" || return
  printf '%s\n%s\n' "$__shellllm_num" "$1" >|"$__shellllm_stash" || return
  printf 'shellllm: %s   (Ctrl-G on an empty prompt to insert)\n' "$1" >&2
}

__shellllm_widget() {
  local code=${__shellllm_status:-0} out
  if [[ -z ${READLINE_LINE//[[:space:]]/} ]]; then
    # A suggestion from `??` or the not-found handler is ready: no request.
    if [[ -s $__shellllm_stash ]]; then
      READLINE_LINE=$(command tail -n +2 -- "$__shellllm_stash")
      READLINE_POINT=${#READLINE_LINE}
      command rm -f -- "$__shellllm_stash"
      return
    fi
    # Empty buffer: "fix the last command" if it failed (US4), else nothing to do.
    ((code)) || return 0
  fi
  # On failure the client's message goes to stderr; readline redraws below it.
  out=$(__shellllm_ask "$code" "${__shellllm_last_cmd-}" "$READLINE_LINE") || return 0
  [[ -n $out ]] || return 0
  READLINE_LINE=$out
  READLINE_POINT=${#READLINE_LINE}
}

__shellllm_qq() {
  local code=${__shellllm_status:-0} out
  if (($# == 0 && code == 0)); then
    echo "usage: ?? <what you want to do>   (no args: fix the last failed command)" >&2
    return 2
  fi
  out=$(__shellllm_ask "$code" "${__shellllm_last_cmd-}" "$@") || return 1
  [[ -n $out ]] || return 1
  __shellllm_offer "$out"
}
# An alias: a function named `??` would be subject to filename expansion.
alias '??'=__shellllm_qq

# Keep any existing not-found handler, then optionally suggest.
if declare -F command_not_found_handle >/dev/null &&
  ! declare -F __shellllm_orig_cnf >/dev/null &&
  [[ $(declare -f command_not_found_handle) != *__shellllm* ]]; then
  # `declare -f` prints "name () " then the body: keep the body, rename.
  eval "__shellllm_orig_cnf () $(declare -f command_not_found_handle | command tail -n +2)"
fi
command_not_found_handle() {
  local st=127
  if declare -F __shellllm_orig_cnf >/dev/null; then
    __shellllm_orig_cnf "$@"
    st=$?
  else
    printf 'bash: %s: command not found\n' "$1" >&2
  fi
  [[ ${shellllm_not_found:-0} != 0 ]] || return $st
  local __shellllm_num __shellllm_line out
  __shellllm_newest
  __shellllm_is_ours "$__shellllm_line" && return $st
  out=$(__shellllm_ask 127 "${__shellllm_line:-$*}") || return $st
  [[ -n $out ]] || return $st
  __shellllm_offer "$out"
  return $st
}

for __shellllm_map in emacs-standard vi-insert vi-command; do
  bind -m "$__shellllm_map" -x "\"${shellllm_key:-\\C-g}\": __shellllm_widget"
done
unset __shellllm_map

fi
