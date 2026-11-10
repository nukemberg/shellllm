# shellllm — natural language to shell command, fast

Status: initial spec, v0. Written before any code. Open questions are listed at the end and should be settled early.

## 1. Problem

Typing a shell command from memory is slow when the command is rare (`find` predicates, `jq`, `awk`, `ffmpeg`, `git` plumbing). Existing tools fall short for this user:

- Hosted-only tools (Atuin AI, Warp) cannot choose the model.
- Multi-provider CLIs (`aichat`, `shell-gpt`, `llm cmd`, `shell-ai`) have no automatic small-model-then-large-model escalation.
- Most start a fresh process per request (Python startup, TLS handshake, big system prompt), which feels slow.
- Few of them give the model real shell context (cwd, recent history, last exit code, installed tools).
- `claude -p` works but loads the full Claude Code harness on each call: seconds of startup, tool definitions, a risk of tool use instead of a plain command.

Target shells: **fish** and **nushell** first. zsh and bash are later and cheap to add.

## 2. Goals

1. Press a key, type a description, get an editable command in the prompt buffer in well under a second (see section 7).
2. Cheap model first, stronger model only when needed, escalation automatic.
3. Model sees useful context: cwd, recent history, last exit code and stderr (when available), git state, OS and shell, installed-tool inventory.
4. Never executes anything. The result goes into the buffer for the user to review and run.
5. Single static Rust binary, no runtime dependencies, one config file.
6. Measurable: log what was suggested and what the user did with it, so tiers can be tuned with real data.

## 3. Non-goals (v0)

- Agentic multi-step execution. This is not a coding agent.
- Chat, explanation mode, or multi-turn conversation. (Explain mode may come later.)
- Ghost-text as-you-type suggestions. Only press-a-key-to-translate.
- Windows support.
- Training or fine-tuning models.

## 4. User stories

- **US1** As a fish user, I type `find large files modified this week`, press `Ctrl+G`, and my buffer becomes a correct `fd`/`find` command that I can edit and run.
- **US2** As a nushell user, I get the same, producing nushell-idiomatic output (not bash) when my shell is `nu`.
- **US3** As a user, if the cheap model's answer fails validation (syntax error, unknown binary), I get the stronger model's answer without doing anything, and I can see which tier answered.
- **US4** As a user, I can press a key on an empty or partially typed buffer after a failed command and get a fixed command that accounts for the previous command and its error output.
- **US5** As a user, the model knows my tool preferences (e.g. `fd` over `find`, `rg` over `grep`) from a configurable hint list and from what is actually installed.
- **US6** As a privacy-conscious user, I can see exactly what context is sent, secrets are redacted before leaving the machine, and I can run a fully local backend.
- **US7** As the tool owner, I can review a log of suggestions, which tier answered, latency, and whether the command was accepted as-is, edited, or discarded.
- **US8** As a user, the first keypress after login is as fast as later ones (daemon keeps connections warm), and if the daemon is not running it is started transparently.

## 5. Architecture

One binary, `shellllm`, with subcommands:

```
shellllm daemon              run the daemon (foreground; launchd/systemd unit optional)
shellllm ask [--shell S]     thin client: read request from args/stdin, print command on stdout
shellllm init fish|nu|zsh|bash   print the shell integration snippet
shellllm log [--since ..]    show/summarize the suggestion log
shellllm doctor              check config, API key, socket, installed tools
```

```
 shell widget (fish / nu / ...)
        │  JSON {buffer, cwd, shell, exit_code, last_cmd, history[], ...}
        ▼
 shellllm ask   ──unix socket──►  shellllm daemon
 (tiny, ms startup)                  ├─ context builder + redactor
                                     ├─ tier router
                                     │    tier 1: cheap model   ─┐
                                     │    validator ◄────────────┤ fail/low confidence
                                     │    tier 2: strong model  ◄┘
                                     ├─ warm HTTP client pool (HTTP/2, keep-alive)
                                     ├─ prompt-cache-friendly prompt assembly
                                     └─ suggestion log (SQLite)
```

Why a daemon: keeps TLS/HTTP2 connections warm, holds a local model in memory if one is configured, caches the tool inventory, owns the log. Why also a client binary: shells cannot speak unix sockets natively, and a Rust client starts in milliseconds. If the daemon is down, `ask` may start it, or fall back to in-process mode (slower, same logic) — see open questions.

### 5.1 Backends

A `Backend` trait: `complete(request) -> Completion { text, usage, latency }`.

- `anthropic`: Messages API. Default tier 1 `claude-haiku-5-5`, tier 2 `claude-sonnet-5-5`. Use prompt caching on the static prefix.
- `openai-compat`: any OpenAI-compatible endpoint (Ollama, llama.cpp server, vLLM, LM Studio). Covers local models without embedding anything in v0.
- `embedded` (later): llama.cpp bindings or `mlx`, weights held resident in the daemon. Not v0.

Tiers are an ordered list in config, so a local tier can be prepended later (`local → haiku → sonnet`) without code changes.

### 5.2 Prompting

- Static system prompt (cacheable): role, output contract (exactly one command, no prose, no code fences), shell-specific rules, tool-preference hints, safety rules.
- Variable user part: context block + the user's request.
- Output contract: structured JSON preferred, e.g. `{"command": "...", "confidence": 0-1, "needs_escalation": bool, "note": "..."}`. Use the API's structured output / tool-use mechanism rather than parsing free text. Strip fences defensively anyway.
- Shell dialect is explicit per request. Nushell gets nushell syntax (pipelines of tables, `ls | where size > 1mb`), not bash.

### 5.3 Context

Collected by the shell integration (cheap, in-shell) and by the daemon (cached):

| Item | Source |
|---|---|
| buffer text (the request) | widget |
| cwd, shell + version, OS | widget / daemon |
| last N history entries (default 10) | widget |
| last command + exit code | widget |
| last command stderr | optional; only where the shell makes it available, otherwise off |
| git branch / dirty flag | daemon, run in cwd |
| `ls` of cwd (capped) | daemon |
| installed tool inventory (`fd`, `rg`, `jq`, `bat`, ...) | daemon, cached, from config list + `$PATH` scan |
| user hint list ("prefer fd over find") | config |

Every item has a size cap and can be toggled in config. A **redactor** runs before anything leaves the machine: env-var-looking secrets, `Authorization:` headers, AWS/GitHub/Anthropic token patterns, `--password=`, high-entropy strings in history. `shellllm ask --dry-run` prints the exact payload.

### 5.4 Validation and escalation

After tier N answers, validate before showing:

1. **Syntax**: `bash -n` / `fish -n` / `nu-check` style parse of the command, or an embedded parser. Never executes the command.
2. **Binary exists**: first token of each pipeline stage resolves via `$PATH`, a builtin, an alias, or a function. Needs the shell's own alias/function names (passed by the widget or cached).
3. **Self-reported**: model returned `needs_escalation` or confidence below a threshold.
4. **Destructive pattern check** (`rm -rf`, `dd`, `mkfs`, `> /dev/sd*`, `chmod -R`, `curl | sh`): does not trigger escalation, but tags the result so the widget can warn.

If 1–3 fail, escalate to the next tier, optionally with the failure reason appended. If all tiers fail, return the best attempt plus an error note. Keep the escalation budget bounded (max tiers, max total latency).

### 5.5 Shell integration

Each integration is a short snippet emitted by `shellllm init <shell>`. They only gather context, call `shellllm ask`, and write the result to the buffer.

- **fish**: `bind` a key to a function that calls `shellllm ask`, then `commandline -r -- $out`. Context via `$status`, `history`, `$PWD`.
- **nushell**: keybinding in `$env.config.keybindings` with `event: { send: executehostcommand, cmd: ... }` that runs `commandline edit --replace (shellllm ask ...)`. Context via `$env.LAST_EXIT_CODE`, `history`, `pwd`. This blocks the prompt while waiting and the exact `commandline` flags vary by nu version — verify against the installed version first, it is the riskiest integration.
- **zsh/bash** (later): ZLE widget / `bind -x`.

If the buffer is empty and the last command failed, treat the keypress as "fix the last command" (US4).

### 5.6 Logging and feedback

SQLite at `~/.local/share/shellllm/log.db`. One row per request: timestamp, shell, tier used, tiers attempted, latency per tier, tokens in/out/cached, validation result, request text, suggested command, and outcome (`accepted` / `edited` / `discarded` / `unknown`).

Outcome detection: the widget cannot see what the user does after insert, but the next history entry can be matched against the suggestion (exact = accepted, similar = edited). Best effort in v0.

Request text and commands are stored locally only. Provide `shellllm log --purge`.

### 5.7 Config

`~/.config/shellllm/config.toml`, sketched:

```toml
[[tier]]
backend = "anthropic"
model   = "claude-haiku-5-5"

[[tier]]
backend = "anthropic"
model   = "claude-sonnet-5-5"

[context]
history_lines = 10
include_ls = true
include_git = true
tools = ["fd", "rg", "jq", "bat", "ast-grep"]
hints = ["prefer fd over find", "prefer rg over grep"]

[privacy]
redact = true
```

API key from `ANTHROPIC_API_KEY` or the macOS keychain / file with 0600 perms. Never in the config file.

## 6. Safety

- Never executes generated commands. Output goes to the buffer only.
- Destructive-pattern tagging (see 5.4); the widget shows a marker, not a block.
- Redaction before network egress, with a dry-run view of the payload.
- The model's text is untrusted: strip control characters and escape sequences before writing to the terminal buffer; reject multi-line output containing newlines unless the shell widget supports it safely.
- Daemon socket is `0600` in `$XDG_RUNTIME_DIR` (or a per-user dir), no TCP listener.

## 7. Performance targets

Targets to validate, not measured yet:

| Path | Target |
|---|---|
| `shellllm ask` client startup + socket round trip, excluding the model | < 15 ms |
| Warm tier-1 answer (Haiku) end to end | p50 < 1.0 s |
| Escalated answer | p50 < 3 s |
| Daemon idle memory (no embedded model) | < 30 MB |
| Cold daemon start on first keypress | < 300 ms before request is sent |

Keep these as automated benchmarks once the first version works.

## 8. Milestones

1. **M0 skeleton**: Cargo workspace, `ask` + `daemon` over unix socket, one hardcoded Anthropic call, fish widget. Proves the loop and the latency numbers.
2. **M1 tiers and validation**: config file, tier router, syntax and binary-exists validation, escalation, structured output, prompt caching.
3. **M2 context**: history, git, ls, tool inventory, hints, redactor, `--dry-run`.
4. **M3 nushell**: integration, dialect-specific prompting and validation. Settle the `executehostcommand` approach.
5. **M4 logging and feedback**: SQLite log, outcome matching, `shellllm log` summary (tier hit rates, latency, accept rate).
6. **M5 local tier**: `openai-compat` backend pointed at Ollama or llama.cpp server; compare accept rate and latency against the log. Embedded backend only if this proves worthwhile.
7. **M6 zsh/bash, polish**: `doctor`, launchd/systemd units, docs, release builds.

## 9. Acceptance criteria for v0 (M0–M4)

- On fish and nushell, a keypress turns a natural-language description into a runnable, syntactically valid command for the shell in use.
- A deliberately bad tier-1 answer (forced in a test) triggers escalation, and the log shows both tiers.
- `shellllm ask --dry-run` shows the full payload, and a planted fake secret in history does not appear in it.
- Latency targets in section 7 are met on the author's machine, or the gap is documented.
- No code path executes the generated command.

## 10. Open questions

1. **Daemon vs in-process fallback**: should `ask` auto-spawn the daemon, require a service unit, or run in-process if the socket is missing? Auto-spawn is friendliest; a service unit is more predictable.
2. **Nushell widget mechanics**: does `executehostcommand` + `commandline edit --replace` work reliably on the installed nu version, and what is the user-visible behavior while waiting?
3. **Command output as structured JSON vs plain text**: structured output improves reliability and gives confidence/escalation flags, but check added latency vs plain text with Haiku.
4. **Aliases and functions**: how to learn the shell's aliases/functions cheaply for the binary-exists check (widget passes a list, or daemon queries the shell once at startup)?
5. **stderr capture**: no portable way to capture the last command's stderr in fish or nu without wrapping commands. Skip in v0, or provide an opt-in wrapper?
6. **Confidence signal**: self-reported confidence from small models is poorly calibrated. Prefer objective validators; decide whether to use the confidence field at all.
7. **Rust crates**: HTTP client (`reqwest` vs `hyper` direct), shell syntax checking (shell out to `bash -n`/`fish -n`, or `tree-sitter` grammars; nushell parser via `nu-parser` is heavy), SQLite (`rusqlite`).
8. **Keychain vs env var** for the API key on macOS.
9. **Name**: `shellllm` is the working repo name. Binary name may want to be shorter for typing.
