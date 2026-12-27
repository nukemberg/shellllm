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
#   shellllm_menu=1          Ctrl-G opens a menu under the prompt instead (needs
#                            fzf). It lists candidates from local tiers while you
#                            type. Ctrl-G again asks the remote tiers, Enter takes
#                            a candidate, Esc keeps what you typed.
#   shellllm_live=1          under ble.sh: when you pause while typing something
#                            that is not a command, show candidates from the local
#                            tiers below the line. Alt-1 .. Alt-4 insert one.
#                            For a command that exists: a check mark and what it does.
#   shellllm_explain=0       leave that last part out
# Nothing generated is ever executed: it only goes into the buffer.

if [[ $- == *i* ]] && ((BASH_VERSINFO[0] >= 4)); then

# Suggestion waiting for Ctrl-G: history number on line 1, command after it. A
# file, because the not-found handler runs in a subshell. In a user-owned
# directory, not shared /tmp.
__shellllm_stash=${XDG_STATE_HOME:-$HOME/.local/state}/shellllm/suggestion-bash-$$
command rm -f -- "$__shellllm_stash"
# Files of shells that were closed without cleaning up.
# (`compgen -G`: a bare glob breaks under failglob.)
while IFS= read -r __shellllm_f; do
  __shellllm_pid=${__shellllm_f##*-bash-}
  builtin kill -0 "${__shellllm_pid%%.*}" 2>/dev/null ||
    command rm -f -- "$__shellllm_f"
done < <(compgen -G "${__shellllm_stash%/*}/*-bash-*")
unset __shellllm_f __shellllm_pid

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
    SHELLLLM_ALIASES=$(alias) command shellllm ask --shell bash --shell-version "$BASH_VERSION" --cwd "$PWD" \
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

# The menu: fzf draws it below the current line and reruns `suggest` whenever the
# query changes, killing the previous run.
__shellllm_pick() {
  local out rc query line cmd hist
  local -a lines=()
  command mkdir -p -m 700 -- "${__shellllm_stash%/*}" || return 0
  hist=${__shellllm_stash%/*}/history-bash-$$
  (umask 077 && __shellllm_history >|"$hist") || return 0
  # fzf replaces every {...} in a binding, so nothing but {q}, which it quotes, may
  # come from data: the rest travels in variables. Errors would garble the menu;
  # they are in the daemon log.
  cmd='command shellllm suggest --shell bash --shell-version "$SHELLLLM_VER" --cwd "$PWD"'
  cmd+=' --exit-code "$SHELLLLM_CODE" --last-cmd "$SHELLLLM_LAST" --session "$SHELLLLM_SESSION"'
  cmd+=' --history-stdin'
  local from='<"$SHELLLLM_HIST" 2>/dev/null'
  out=$(SHELLLLM_ALIASES=$(alias) SHELLLLM_VER=$BASH_VERSION SHELLLLM_CODE=$1 SHELLLLM_LAST=${__shellllm_last_cmd-} \
    SHELLLLM_SESSION=bash:$$ SHELLLLM_HIST=$hist \
    FZF_DEFAULT_OPTS='' FZF_DEFAULT_OPTS_FILE='' FZF_DEFAULT_COMMAND=: command fzf \
    --with-shell 'bash -c' --disabled --no-sort --no-multi --height=8 --layout=reverse \
    --info=hidden --prompt='> ' --print-query --query="$READLINE_LINE" \
    --delimiter=$'\t' --with-nth='{2}   [{1}]' \
    --header='Enter: use   Ctrl-G: ask the remote model   Esc: keep the text' \
    --bind=esc:print-query \
    --bind="start:reload:$cmd -- {q} $from" \
    --bind="change:reload:sleep 0.2; $cmd -- {q} $from" \
    --bind="ctrl-g:reload:$cmd --remote -- {q} $from")
  rc=$?
  command rm -f -- "$hist"
  # 0: picked, 1: Enter with no candidate; otherwise cancelled (no output).
  ((rc <= 1)) || return 0
  mapfile -t lines <<<"$out"
  query=${lines[0]-} line=${lines[1]-}
  if [[ $line == *$'\t'* ]]; then
    READLINE_LINE=${line#*$'\t'}
    [[ -z ${query//[[:space:]]/} ]] ||
      command shellllm accept --shell bash --request "$query" -- "$READLINE_LINE" >/dev/null 2>&1
  else
    READLINE_LINE=$query
  fi
  READLINE_POINT=${#READLINE_LINE}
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
  # The menu edits a single line; a multi-line buffer goes the plain way.
  if [[ ${shellllm_menu:-0} != 0 && $READLINE_LINE != *$'\n'* ]] && type -P fzf >/dev/null; then
    __shellllm_pick "$code"
    return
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

# --- live candidates (ble.sh only: plain readline cannot draw below the line) ---

# Asks for an explanation instead? The line starts with a command that exists.
__shellllm_live_known() {
  local -a w
  [[ ${shellllm_explain:-1} != 0 && $1 != *$'\n'* ]] || return 1
  read -ra w <<<"$1"
  ((${#w[@]})) && [[ ${w[0]} != '??' ]] && builtin type -t -- "${w[0]}" >/dev/null
}

# Shell functions among the words of $1: the daemon cannot know them.
__shellllm_live_names() {
  local -a w
  local i
  read -ra w <<<"$1"
  for i in "${w[@]}"; do
    [[ $(builtin type -t -- "$i") != function ]] || printf '%s ' "$i"
  done
}

# Worth asking about? Unknown first word (a sentence, a typo, a tool from another
# system), or a known one followed by plain words ("find files bigger than 1gb").
__shellllm_live_wants() {
  local -a w
  read -ra w <<<"$1"
  ((${#w[@]} >= 2)) || return 1
  [[ ${w[0]} == *[=/\$\(\{]* || ${w[0]} == '??' ]] && return 1
  builtin type -t -- "${w[0]}" >/dev/null || return 0
  ((${#w[@]} >= 4)) && [[ ${w[*]:1} != *[\|\;\<\>\$\*\&/=]* && " ${w[*]:1}" != *' -'* ]]
}

__shellllm_live_clear() {
  [[ ${__shellllm_live_shown-} ]] || return 0
  __shellllm_live_shown= __shellllm_live_cmds=()
  ble/edit/info/immediate-default
}

__shellllm_live_stop() {
  [[ ${__shellllm_live_pid-} ]] || return 0
  builtin kill "$__shellllm_live_pid" 2>/dev/null
  __shellllm_live_pid=
  command rm -f -- "${__shellllm_live_file-}"
}

# Background task: ble.sh runs it when the user stops typing.
__shellllm_live_idle() {
  ble/util/idle.wait-user-input
  [[ ${shellllm_live:-0} != 0 ]] || return 0
  local text=$_ble_edit_str
  # ble.sh keeps its grey suggestion in the buffer, between cursor and mark.
  [[ ${_ble_edit_mark_active-} != auto_complete ]] ||
    text=${text::_ble_edit_ind}${text:_ble_edit_mark}
  if [[ $text == "${__shellllm_live_text-}" ]]; then
    [[ ! ${__shellllm_live_pid-} ]] || __shellllm_live_show
    return 0
  fi
  # The text changed: whatever is shown or running is about the old one.
  local -a flag=()
  if __shellllm_live_wants "$text"; then
    :
  elif __shellllm_live_known "$text"; then
    flag=(--explain)
  else
    __shellllm_live_text=$text
    __shellllm_live_stop
    __shellllm_live_clear
    return 0
  fi
  ble/util/idle.sleep-until "$((_ble_idle_clock_start + 300))" checked && return 0
  __shellllm_live_text=$text
  __shellllm_live_stop
  # A file per request: a client that is being stopped may still write.
  __shellllm_live_file=${__shellllm_stash%/*}/live-bash-$$.$((++__shellllm_live_n))
  local file=$__shellllm_live_file
  (umask 077 && command mkdir -p -m 700 -- "${file%/*}" && : >|"$file") || return 0
  # The pid must be the client's own: killing it cancels the generation.
  __shellllm_live_pid=$(
    (SHELLLLM_ALIASES=$(alias) SHELLLLM_NAMES=$(__shellllm_live_names "$text") \
      exec shellllm suggest "${flag[@]}" --shell bash --shell-version "$BASH_VERSION" --cwd "$PWD" \
      --session "bash:$$" --history-stdin -- "$text" < <(__shellllm_history) >|"$file" 2>/dev/null) &
    echo "$!"
  )
  ble/util/idle.sleep 60
}

# Runs every 60 ms while candidates are coming in.
__shellllm_live_show() {
  local -a lines=()
  builtin kill -0 "$__shellllm_live_pid" 2>/dev/null || __shellllm_live_pid=
  mapfile -t lines <"$__shellllm_live_file"
  [[ $__shellllm_live_pid ]] || command rm -f -- "$__shellllm_live_file"
  if ((${#lines[@]})) && [[ ${lines[*]} != "${__shellllm_live_shown-}" ]]; then
    local text= i cmd esc=$'\e'
    __shellllm_live_cmds=()
    for i in "${!lines[@]}"; do
      cmd=${lines[i]#*$'\t'}
      text+=${text:+$'\n'}
      case ${lines[i]#'! '} in
        ok$'\t'*) text+="$esc[32m✓$esc[m ${cmd::COLUMNS-14}" ;;
        problem$'\t'*) text+="$esc[31m✗$esc[m ${cmd::COLUMNS-4}" ;;
        note$'\t'*) text+="  $esc[2m${cmd::COLUMNS-4}$esc[m" ;;
        *)
          __shellllm_live_cmds+=("$cmd")
          text+="$esc[36mAlt-${#__shellllm_live_cmds[@]}$esc[m  $cmd"
          ;;
      esac
      [[ ${lines[i]} == '! '* ]] && text+="  $esc[31m(careful)$esc[m"
    done
    __shellllm_live_shown=${lines[*]}
    ble/edit/info/immediate-show ansi "$text"
  elif [[ ! $__shellllm_live_pid ]] && ((${#lines[@]} == 0)); then
    __shellllm_live_clear
  fi
  [[ ! $__shellllm_live_pid ]] || ble/util/idle.sleep 60
}

# Alt-N: put candidate N in the buffer.
__shellllm_live_take() {
  local cmd=${__shellllm_live_cmds[$1 - 1]-}
  [[ $cmd && $READLINE_LINE == "$__shellllm_live_text" ]] || return 0
  (command shellllm accept --shell bash --request "$READLINE_LINE" -- "$cmd" >/dev/null 2>&1 &)
  READLINE_LINE=$cmd READLINE_POINT=${#cmd}
  __shellllm_live_text=$cmd
  __shellllm_live_stop
  __shellllm_live_clear
}

if [[ ${BLE_VERSION-} && ${shellllm_live:-0} != 0 ]] && declare -F ble/util/idle.push-background >/dev/null; then
  ble/util/idle.push-background __shellllm_live_idle
  blehook EXIT+=__shellllm_live_stop
  # Through ble-bind, once the keymap exists: its defaults own Alt-digit.
  __shellllm_live_keys() {
    local n
    for n in 1 2 3 4; do
      ble-bind -m "$1" -x "M-$n" "__shellllm_live_take $n"
    done
  }
  blehook keymap_emacs_load+='__shellllm_live_keys emacs'
  blehook keymap_vi_load+='__shellllm_live_keys vi_imap'
fi

# While ble.sh shows a grey suggestion, its own Ctrl-G only hides that: pass the key on.
if [[ ${BLE_VERSION-} && ${shellllm_key:-\\C-g} == '\C-g' ]] && declare -F blehook >/dev/null; then
  __shellllm_ble_key() { ble-bind -m auto_complete -f C-g auto_complete/cancel-default; }
  blehook complete_load+=__shellllm_ble_key
fi

for __shellllm_map in emacs-standard vi-insert vi-command; do
  bind -m "$__shellllm_map" -x "\"${shellllm_key:-\\C-g}\": __shellllm_widget"
done
unset __shellllm_map

fi
