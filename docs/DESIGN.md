# shellllm — design

Companion to [SPEC.md](../SPEC.md). SPEC says *what*; this says *how*. Decisions marked **(provisional)** are best guesses that need real usage before they are settled — revisit them with data from the log, don't argue them in advance.

## 1. Process model

One binary, two very different runtime profiles:

| Path | Runtime | Constraint |
|---|---|---|
| `shellllm ask` | sync, std only (`std::os::unix::net::UnixStream`) | < 15 ms incl. socket round trip. **No tokio, no TLS, no config parsing beyond socket path.** |
| `shellllm daemon` | tokio multi-thread, reqwest (rustls, HTTP/2) | holds warm connections, config, caches, log |
| `shellllm init/log/doctor` | sync | no latency constraint |

`main` dispatches on subcommand before any heavy initialisation. The tokio runtime is built only inside the `daemon` arm (and the in-process fallback, if we ever add one). Keep a CI check (or a benchmark) on `ask` startup so a stray dependency doesn't regress it.

### 1.1 Daemon lifecycle (provisional: auto-spawn)

`ask` connects to the socket. On `ENOENT` / `ECONNREFUSED`:

1. take an exclusive `flock` on `<runtime_dir>/spawn.lock` (avoid two shells spawning two daemons),
2. re-try connect (someone else may have won),
3. spawn `shellllm daemon --detach` (`setsid`, stdio to the daemon log file),
4. poll connect every 5 ms up to 3 s (a first launch after install/upgrade can take >300 ms while macOS scans the new binary), then send the request.

The daemon removes a stale socket on start, exits on `SIGTERM`/`SIGINT`, ignores `SIGHUP`, and runs in its own process group so ^C or closing the spawning terminal doesn't kill it. If the spawned daemon exits during startup (e.g. no API key) `ask` reports it immediately instead of waiting out the 3 s.

**Measured (M0, release, macOS):** cold auto-spawn + request (dry-run) 23 ms; warm round trip p50 3.5 ms / p95 4.8 ms. First exec of a freshly built binary costs ~280 ms extra once (macOS scans new binaries).

**Live (2026-11-11, Haiku 5.5 tier, `just bench`, 24 requests fish+nu):** end-to-end p50 977 ms / p95 1455 ms, 0–1 escalations per 24. Daemon + client overhead p50 11 ms; the in-daemon attempt (model + validation) p50 960 ms. API floor measured on the same warm connection with a one-word prompt (`just bench-floor`): p50 908 ms. So the SPEC §7 "p50 < 1.0 s" target is met only barely, and the gap is API round trip from this location, not our code — the remaining lever is a local tier (M5). Prompt caching works once the static prompt clears 512 tokens (661–768 cached of ~830 input per request). launchd/systemd units come in M6 for users who prefer them; auto-spawn stays as the fallback.

### 1.2 Paths

| What | Path |
|---|---|
| runtime dir | `$XDG_RUNTIME_DIR/shellllm/` else `$TMPDIR/shellllm-$UID/` (macOS `TMPDIR` is per-user). Dir `0700`, socket `0600`. |
| socket | `<runtime_dir>/sock`, override with `$SHELLLLM_SOCKET`. Must fit `sun_path` (103 bytes on macOS) — checked up front with a readable error. |
| config | `$XDG_CONFIG_HOME/shellllm/config.toml` (default `~/.config/...`, also on macOS) |
| log db | `$XDG_DATA_HOME/shellllm/log.db` (default `~/.local/share/...`) |
| daemon log | `$XDG_STATE_HOME/shellllm/daemon.log` |

Explicit XDG on macOS on purpose, not `~/Library/Application Support`.

## 2. Wire protocol

Newline-delimited JSON over the unix socket, one request → one response per connection (connections are cheap locally; no multiplexing needed).

```jsonc
// request
{
  "v": 1,
  "shell": "fish" | "nu" | "zsh" | "bash",
  "shell_version": "4.9.3",
  "buffer": "find large files modified this week",
  "cwd": "/Users/x/proj",
  "exit_code": 0,
  "last_cmd": "…",            // optional
  "history": ["…", "…"],      // most recent last, already capped by the widget
  "known_names": null,        // aliases+functions, see §6.2; null = use cached
  "session": "fish:12345",    // shell pid, keys per-session caches
  "dry_run": false
}
// response
{
  "v": 1,
  "command": "fd -t f -S +100m --changed-within 1w",
  "tier": 0,                    // index into config tiers
  "attempts": [{ "tier": 0, "ms": 612, "ok": true }],
  "tags": ["destructive"],      // from §6.4, widget may show a marker
  "note": null,                 // human-readable reason on failure/escalation
  "error": null,                // set => command may be best-effort or empty
  "payload": null               // dry_run only: exact provider request bodies
}
```

`ask` builds the request from flags + stdin (so widgets don't have to emit JSON — painful in fish):

```
shellllm ask --shell fish --shell-version V --cwd DIR --exit-code N [--last-cmd C] [--session S]
             [--history-stdin] [--history-max 10] [--dry-run] [--json] [--no-spawn] -- <buffer…>
stdin (only with --history-stdin): history entries, NUL-separated, newest first (fish `history --null` order)
stdout: the command only (exit 0) | nothing (exit 1, message on stderr)
```

History on stdin is opt-in (`--history-stdin`) so `ask` never blocks reading a terminal it wasn't meant to read.

`ask --json` prints the full response for debugging and tests.

## 3. Crate layout

Single package for now, lib + bin; split into a workspace only if compile times or the `ask` dependency footprint demand it.

```
src/
  main.rs            subcommand dispatch (clap, derive)
  client.rs          ask: build request, connect/spawn, print     (std only)
  proto.rs           Request / Response serde types, versioned     (serde only)
  paths.rs           XDG + runtime dir resolution                  (std only)
  daemon/
    mod.rs           tokio listener, per-connection task
    router.rs        tier loop: backend → validate → escalate
    prompt.rs        static system prompt per dialect + user block
    context.rs       daemon-side context (git, ls, tool inventory) with caches
    redact.rs        secret patterns + entropy check
  backend/
    mod.rs           trait Backend
    anthropic.rs
    openai_compat.rs (M5)
  validate/
    mod.rs           Validator pipeline, result type
    syntax.rs        per-dialect parse check
    binaries.rs      first-token-of-each-stage resolution
    danger.rs        destructive pattern tagging
  sanitize.rs        strip control chars / escapes from model text
  log.rs             SQLite (rusqlite, bundled)  (M4)
  shells/
    fish.fish        init snippets, include_str!'d
    nu.nu
```

Dependency budget for `ask`: `clap`, `serde`, `serde_json`. Everything else is daemon-only. If clap's startup cost shows up in the benchmark, hand-parse `ask` args.

## 4. Backends

```rust
#[async_trait] // or native async fn in trait
trait Backend: Send + Sync {
    async fn complete(&self, req: &Prompt) -> Result<Completion>;
}
struct Completion { raw: String, parsed: Option<ModelAnswer>, usage: Usage, latency: Duration }
struct ModelAnswer { command: String, needs_escalation: bool, note: Option<String> }
```

- One `reqwest::Client` per backend instance, built at daemon start, `http2_prior_knowledge` off (ALPN negotiates), `pool_idle_timeout` long, TCP keepalive on. Optionally fire a cheap request at startup to warm TLS (config flag; measure whether it matters).
- **Anthropic**: raw HTTP to the Messages API (there is no official Rust SDK), `anthropic-version: 2026-10-21`. That version rejects `temperature`/`top_p`/`top_k`, so we never send them. System prompt as a content block with `cache_control: ephemeral`; the minimum cacheable prefix on Haiku 5.5 / Sonnet 5.5 is 512 tokens, so our static prompt (+ hints) needs to clear that for caching to do anything — verify with `cache_read_input_tokens` (sl-4wn.7).
- **Thinking per tier** (config `thinking`, `effort`): Haiku 5.5 tier sends `thinking: disabled` + `effort: low` (one-line answers, latency first). Sonnet 5.5 *rejects* `disabled`; leave it adaptive at `effort: low`, or `between_tools` to turn it off. Values are passed through as configured; which a model accepts is the model's business.
- **Refusals**: `stop_reason: refusal` is surfaced as an error (with category) and escalates like any other backend failure.
- **Wrapped pipelines**: Haiku sometimes splits a long nu pipeline over lines. The sanitizer rejoins lines that continue a pipe (`|` at start/end) or end in `\`; any other newline is still rejected as multiple commands.
- **Output format (provisional)**: M0/M1 use plain text + defensive fence stripping. Forced tool use is **not an option**: Sonnet 5.5 (and Opus 5.5) return 400 for `tool_choice` `any`/`tool`. The structured alternative is `output_config.format` (JSON schema). Measure latency/quality vs plain text on the same request set before choosing a default (SPEC open q3, sl-4wn.6).
- API key: `ANTHROPIC_API_KEY`, else file `~/.config/shellllm/anthropic.key` (must be `0600`, refuse otherwise). Keychain later if wanted.

## 5. Prompting

Static part (cacheable, per dialect — one cached prefix per shell):

- role + output contract: exactly one command line, no prose, no fences
- dialect rules (nu: structured pipelines, `ls | where size > 1mb`, no bash-isms like `$(...)`, `&&` → `;` / `and`…; fish: `(cmd)` not `$(cmd)`, `and`/`or`, no heredocs)
- tool preference hints from config
- safety: prefer non-destructive variants, never chain `sudo` unless asked

Variable part: a compact context block (key: value lines, not JSON — fewer tokens) then the request. For US4 (empty buffer + failed last command) the request becomes "fix this command: … (exit N)".

Escalation retries append the previous attempt and the validator's failure reason ("`fdd`: command not found").

## 6. Validation

Pipeline runs after each tier's answer; each validator returns `Pass | Fail(reason) | Tag(tag)`.

### 6.1 Syntax

- fish: `fish --no-config --no-execute -c <cmd>` — ~3 ms.
- nu: command on stdin to `nu --no-config-file --stdin -c '$in | nu-check'`, which prints `true`/`false` — ~7 ms. Cheap enough that no warm nu process or `nu-parser` linking is needed.
- bash/zsh: `bash --norc --noprofile -n -c` (~2 ms) / `zsh -f -n -c`.
- A missing shell or a timeout (2 s) yields `Unknown`, which does not fail the answer. A test plants `touch <marker>` and asserts no shell creates it.

Never run the command. Shelling out to `-n` is safe because it only parses; still pass the command as an argument/stdin, never interpolate it into another shell string.

### 6.2 Binary exists

Split into pipeline stages per dialect (a rough tokenizer is fine for v0 — `|`, `;`, `&&`, `||`, `and`, `or`, subshell parens), take the first word, strip env assignments / `sudo` / `env` / `^` (nu external prefix), resolve against:

1. `$PATH` (daemon caches the directory listing, refresh on miss),
2. shell builtins (static list per dialect, generated once from the shell),
3. aliases/functions — `known_names` from the widget. Widget sends it only when its hash changed (`session` + hash cached in daemon) to keep `ask` cheap. Exact mechanism is provisional (SPEC open q4).

### 6.3 Self-report

`needs_escalation: true` escalates. `confidence` is **not** used for routing in v0 (small models are poorly calibrated, SPEC open q6); if we emit it at all, we log it to see whether it correlates with accept rate.

### 6.4 Destructive patterns

Regex set (`rm -rf`, `dd of=`, `mkfs`, `> /dev/sd*`, `chmod -R`, `chown -R`, `curl|wget … | sh`, `git push --force`, `git reset --hard`, nu `rm -r`…). Produces a `destructive` tag, never escalation or blocking.

### 6.5 Escalation budget

`max_tiers` = config tier count; `max_total_ms` (default 6000), enforced as a timeout on each backend call with the remaining budget. If the budget is exhausted, return the best attempt (first that passed syntax, else the first rejected one) with `error` and `note` set. Auth failures (401/403, missing key) stop escalation — the next tier uses the same key.

## 7. Context & redaction

Widget-side: buffer, cwd, exit code, last cmd, last N history, shell version, session id. Daemon-side (5 s per-cwd cache, 150 ms timeout per probe, collected concurrently): `git symbolic-ref --short HEAD` (works before the first commit; falls back to `rev-parse --short` for detached HEAD) + `git --no-optional-locks status --porcelain` count, `ls` capped at 40 names with dot-entries skipped, tool inventory (config list ∩ the daemon's `$PATH`). A cache miss costs ~40 ms in a small repo, mostly `git status`.

Note: binary resolution and the tool inventory use the **daemon's** `$PATH`, inherited from whichever shell spawned it. Fine for one user with one PATH; revisit if it bites (widget could send `$PATH`).

Redactor runs over the *assembled* user block (single choke point, so nothing bypasses it):

- known token shapes: `sk-ant-…`, `ghp_…`/`github_pat_…`, `AKIA…`, `xox[bp]-…`, JWTs, PEM blocks
- `KEY=value` where KEY matches `(?i)(secret|token|pass|key|auth)`
- `Authorization:` / `Cookie:` headers, `--password[= ]…`, `-p<inline>` for mysql-likes
- high-entropy tokens ≥ 20 chars (Shannon entropy threshold, tune with fixtures)

Replacement: `«redacted:kind»`; for headers, flags and variables the name survives and only the value is replaced (`DB_PASSWORD=«redacted:secret-var»`). Hex strings (SHAs, UUIDs) stay under the entropy threshold, and paths are exempt. The choke point is `Router::outgoing`, used by both real completions and `--dry-run` payloads. Fixture-driven unit tests; acceptance test (`tests/router.rs`) plants secrets in history and last_cmd and checks neither the backend nor the dry-run payload sees them.

## 8. Shell integrations

### 8.1 fish

```fish
function __shellllm_postexec --on-event fish_postexec
    set -g __shellllm_status $status
    set -g __shellllm_last $argv[1]
end

function __shellllm_widget
    set -l buf (commandline)
    set -l out (history --null --max 10 | shellllm ask --shell fish \
        --shell-version $FISH_VERSION --cwd $PWD \
        --exit-code $__shellllm_status --last-cmd "$__shellllm_last" \
        --session fish:$fish_pid -- $buf)
    and commandline -r -- $out
    commandline -f repaint
end

bind ctrl-g __shellllm_widget
```

`$status` inside a bind function does not reliably reflect the last user command, hence the `fish_postexec` capture. Waiting indicator: set a "…" marker in the prompt / `commandline -f repaint` before the call (polish).

### 8.2 nushell (spiked: works)

The integration uses `executehostcommand` + `commandline edit --replace` (nu ≥ 0.117). The binding calls a small widget, `__shellllm_widget`, defined in the `shellllm init nu` output:

```nu
$env.config.keybindings ++= [{
  name: shellllm, modifier: control, keycode: char_g, mode: [emacs vi_insert vi_normal]
  event: { send: executehostcommand, cmd: "__shellllm_widget" }
}]
```

The full snippet, with hooks and widget, is in [nu-spike.md](nu-spike.md#recommended-shellllm-init-nu).

**Spike results** (sl-05n.10, pty-driven, details in [nu-spike.md](nu-spike.md)):
- Buffer replacement works and the cursor ends at end of line.
- `(commandline)` is the buffer at keypress time.
- Host commands are not written to history, and the binding works in emacs and both vi modes.
- `history | last 10` takes about 4 ms (plaintext, 10k entries) or about 0.35 ms (sqlite, even at 100k). It is oldest-first, so the widget reverses it for `--history-stdin`.
- NULs reach stdin intact.

The sketch needed four changes:
- **`$env.LAST_EXIT_CODE` is reset by every host command.** A second press would see 0. The widget therefore takes the exit code (and `--last-cmd`) from `pre_execution`/`pre_prompt` hooks that ignore the widget's own runs.
- **Errors need `try { … | complete }`.** Without it, a missing binary or Ctrl-C dumps a miette error.
- **Messages need surrounding newlines.** reedline's redraw erases a bare `print -e`.
- **`commandline set-prompt` can't show a waiting marker from a blocking host command.** A job can't edit the buffer either, so there is no async variant. The widget prints ` …` before blocking, and the redraw clears it.

Two open items for `ask`: exit 130 silently on SIGINT, and consider flushing tty type-ahead before returning, since keys typed during the wait get appended to the suggestion.

### 8.3 zsh and bash

- zsh: ZLE widget on `^G`; `preexec`/`precmd` hooks capture the last command and status. `??` is a `noglob` alias and fills the next buffer with `print -z`.
- bash (≥ 4): `bind -x` rewriting `READLINE_LINE`. No preexec, so a function prepended to `PROMPT_COMMAND` takes `$?` and the newest history entry. Commands kept out of history (`ignorespace`) leave "last command" pointing at the one before. bash cannot prefill the next prompt, so `??` stashes the answer for Ctrl-G.
- Both run the not-found handler in a subshell: the suggestion is stashed in a file under `$XDG_STATE_HOME/shellllm`.
- `install` appends a two-line loader to the rc file and never rewrites the rest of it.

### 8.4 `??` and unknown commands

- `?? <request>` is a shell function/def (both shells accept the name; fish 4 doesn't glob `?`). It runs the same ask as Ctrl-G and puts the answer into the *next* prompt's buffer (`commandline -r` in fish and `commandline edit --replace` in nu both work from a normal command — verified in a pty). Never executes. `??` alone after a failure = fix mode. `??` lines are excluded from "last command" capture so fix mode repairs the command before them. Arguments are parsed by the shell, so requests containing `> | ; & ( )` need quotes — use Ctrl-G for those.
- Unknown commands (opt-in: fish `set -U shellllm_not_found 1`, nu `$env.SHELLLLM_NOT_FOUND = true`): the shell's not-found hook runs fix mode on the failed line (exit 127), prints `shellllm: <suggestion> (Ctrl-G to insert)` under the normal error, and stashes it; Ctrl-G on the empty prompt inserts the stash without a second request. fish wraps the existing `fish_command_not_found`; nu wraps any existing `hooks.command_not_found` closure. nu discards env changes made inside that closure, so the stash is a per-shell file in `$nu.temp-dir` (cleared when the next command starts). Off by default: it sends every typo to the model.

### 8.5 Common

Empty buffer + non-zero last exit → fix mode (US4). Empty buffer + zero exit → no-op. Output passes `sanitize` (strip C0/C1 controls, ESC sequences; reject embedded newlines in v0).

## 9. Logging (M4)

SQLite, WAL, one writer task in the daemon fed by a channel (never block the response on a log write).

```sql
CREATE TABLE request (
  id INTEGER PRIMARY KEY, ts INTEGER, shell TEXT, session TEXT, cwd TEXT,
  request TEXT, suggestion TEXT, tier INTEGER, attempts_json TEXT,
  total_ms INTEGER, tokens_in INTEGER, tokens_out INTEGER, tokens_cached INTEGER,
  validation_json TEXT, tags TEXT, outcome TEXT DEFAULT 'unknown'
);
```

Outcome matching: each request carries history; the daemon matches the newest history entries against the session's previous unresolved suggestion (exact → `accepted`, normalized edit distance < 0.3 → `edited`, else `discarded`). Best effort; tune threshold with data.

## 10. Testing & benchmarks

- Unit: proto round trips, redactor fixtures, sanitizer, tokenizer/binary resolution, danger regexes.
- Backend trait mocked for router tests: forced bad tier-0 answer → escalation (SPEC §9 acceptance).
- Integration: daemon on a temp socket + mock backend; `ask` end to end.
- Live tests behind `--ignored` / `just test-live` (need API key).
- Benchmarks (`just bench`): `ask` round trip with a mock backend (hyperfine), warm Haiku p50/p95 over a fixed request set.

## 11. Things we deliberately defer until we have usage data

- auto-spawn vs service unit as the default
- structured (tool use) vs plain-text output
- whether `confidence` is worth emitting
- alias/function discovery mechanism
- stderr capture (skip in v0)
- warm-up request at daemon start

## 12. Eval results (2026-11-11)

`bench/eval.py`: 30 requests (15 fish, 15 nu) in a fixed fixture repo, one single-tier daemon per config, nothing executed; answers graded blind by Opus 5.5 (0 wrong / 1 caveat / 2 correct), all configs' answers for a case graded together. Local models via llama.cpp 0.9.0 on an M4 Pro (24 GB), Q8, `temperature 0`.

| config | score | correct | wrong | valid | p50 ms | p95 ms |
|---|---|---|---|---|---|---|
| haiku-5.5 text (default) | 95% | 28/30 | 1 | 30/30 | 985 | 1232 |
| haiku-5.5 json | 98% | 29/30 | 0 | 30/30 | 1225 | 1880 |
| sonnet-5.5 text | 95% | 28/30 | 1 | 29/30 | 1390 | 1960 |
| qwen3-4b-instruct-2507 (local) | 28% | 8/30 | 21 | 21/30 | 457 | 1247 |
| qwen3-8b, no-think (local) | 53% | 14/29 | 12 | 27/30 | 694 | 1459 |
| qwen3-4b → haiku | 58% | 17/30 | 12 | 30/30 | 630 | 1848 |
| qwen3-8b → haiku | 62% | 17/30 | 10 | 30/30 | 698 | 1778 |

Findings:
- **Haiku plain text stays the default.** JSON mode is within noise on accuracy (one case) and costs ~240 ms p50; it stays opt-in. Sonnet is no better on this set and slower; it's the escalation tier, not tier 0.
- **Local Qwen (4B/8B) is fast but not usable yet**, standalone or as tier 0. Their failures are mostly *semantic* — invented flags (`fd -size`, `string replace --in-place`), wrong nu columns (`ps | where memory`), bash `do` in fish — and the validators can only catch syntax and unknown binaries, so most wrong answers pass and never escalate. A local-first cascade saves ~300 ms p50 but drops accuracy from 95% to ~60%.
- What would change that: a stronger local model (e.g. Qwen3-Coder-30B-A3B needs ~19 GB, too tight on 24 GB), or validators that check flags against `--help`/man pages. Neither is worth it now; revisit with usage data from the log.
- zsh/bash (2026-12-23, 16 more cases, `SL_EVAL_SHELLS=zsh,bash`; several have GNU-only answers that are wrong on macOS): haiku-5.5 text **94%** (15/16; one multi-line answer rejected), json **97%** (15/16, one caveat: `fd --exec … {} +`). Every BSD trap was answered for macOS (`date -v-3d`, `stat -f`, `pbcopy`, `lsof -sTCP:LISTEN`), so the one-line zsh/bash prompt is enough for now. The run caught a validator bug: zsh glob qualifiers (`*.jpeg(N)`) read as a subshell running `N`.
- Prompt work moved Haiku's nu score from 80% to 100% (open auto-parses, insert vs update, text output of externals, `uniq --count`). One nu example overlaps an eval case, so part of that gain is taught to the test.
- The 30-case set is small: ±1 case is noise, and the judge itself varies by ~1 case between runs.

### 12.1 Hosted cheap models via OpenRouter (2026-11-11)

Same eval, 13 configs judged together. OpenRouter configs use `provider.sort = "latency"` and `data_collection = "deny"` (only providers that don't retain/train on prompts), reasoning off where the model allows it (low effort for GLM-5.3, MiniMax, gpt-oss, north-mini-code, which can't disable it). Prices are per million input/output tokens.

| config | $ in/out | score | correct | wrong | valid | p50 ms | p95 ms |
|---|---|---|---|---|---|---|---|
| haiku-5.5 (reference) | 0.10/0.50 | 95% | 28 | 1 | 30 | 985 | 1232 |
| sonnet-5.5 (reference) | 2/10 | 95% | 28 | 1 | 29 | 1390 | 1960 |
| **deepseek-v4.1-flash** | 0.05/0.57 | **95%** | 27 | **0** | 30 | **383** | **660** |
| glm-5.3-flash (low reasoning) | 0.04/0.08 | 87% | 24 | 2 | 29 | 1299 | 2437 |
| gpt-oss-120b (low reasoning) | 0.15/0.60 | 83% | 22 | 2 | 29 | 774 | 1144 |
| minimax-m3.1-flash (low reasoning) | 0.07/0.30 | 82% | 23 | 4 | 30 | 936 | 2611 |
| gemini-3.1-flash-lite | 0.25/1.50 | 70% | 19 | 7 | 30 | 630 | 827 |
| qwen3-coder-30b-a3b | 0.15/0.60 | 68% | 18 | 7 | 28 | 1098 | 2151 |
| mistral-small-2603 | 0.15/0.60 | 67% | 17 | 7 | 28 | 556 | 811 |
| qwen3.7-flash | 0.03/0.13 | 43%* | 12 | 16 | 17 | 792 | 1263 |
| north-mini-code (free) | 0 | 47%* | 12 | 14 | 20 | 3017 | 6069 |
| qwen3-8b local (reference) | 0 | 52% | 14 | 13 | 27 | 694 | 1459 |

\* mostly availability, not quality: qwen3.7-flash had 11/30 upstream 429s even with pacing; north-mini-code hit the 6 s budget 7 times. Free Gemma 4 (26B-A4B, 31B) failed 30/30 with 429s (upstream limits and OpenRouter's daily free cap); free Nemotron has no endpoint that doesn't train on prompts. **Free tiers are not usable for an interactive tool.**

**DeepSeek V4.1 Flash matches Haiku's accuracy at ~2.5x lower latency**, confirmed on a second run (p50 544 / p95 859 ms, 30/30 valid, 23/30 answers identical to run 1). A `deepseek → haiku` cascade (`bench/configs/deepseek+haiku.toml`) ran p50 518 / p95 789 ms with zero escalations. Trade-offs vs. Haiku as default: needs an OpenRouter key (Haiku works with `ant` login), and prompts go to a third-party router and whichever non-retaining provider serves DeepSeek.

## 13. Local tier with help (2026-12-27)

Findings in §12 said small models fail on invented flags and that validators would have to know
them. This adds four things, all outside the model:

- **Man-page check** (`validate/flags.rs`): long options (and `find`'s single-dash words) that the
  installed page does not mention are a validation failure. Runs `man`, never the command. No page = pass.
- **Reference examples** (`knowledge.rs`): BM25 over tldr examples whose tools are installed, plus
  similar past requests. Past requests come from what the user ran or picked, and from remote tiers;
  unproven answers from local models are left out.
- **`context = "minimal"`** for remote tiers. An earlier tier's rejected answer is not passed on either:
  it can quote local context.
- **Lists instead of one answer** (`suggest`): up to four candidates, streamed and validated one by one.

Prompts now also name the distribution and system package manager, and fix mode rejects an answer that
repeats the failed command.

Measured on Arch, bash, RTX 5070, llama.cpp (Vulkan). 49 requests, plus 21 written after the
changes were made (5 of them in Hebrew). Graded blind by Opus 5.6 (0/1/2); a list scores as its best entry.

| config | 49 requests | 21 unseen | p50 ms |
|---|---|---|---|
| Gemma 4 E4B QAT Q4, before this change | 64% | - | 195 |
| same, one answer | 66% | 76% | 271 |
| same, list | **86%** | **86%** | 319 to the first |
| Qwen2.5-Coder 7B Q4_K_M, before | 63% | - | 140 |
| same, list | 74% | 79% | 189 |
| Ornith 1.0 9B Q4_K_M, before | 51% | - | 257 |
| Haiku 5.5, full context | 89% | - | 956 |
| Haiku 5.5, minimal context | 89-90% | 95% | 930 |

- The list is what makes a small model usable; examples and checks add little to a single answer
  (64% to 66%, within noise).
- Minimal context costs Haiku nothing on this set. Requests that depend on file names it was not given
  ("open the log") will suffer; the set has few of those.
- The remaining local failures are mostly missing `sudo` and `xargs` quoting.

## 14. Answers without a model (2026-12-27)

"update claude" got `claude update` from every model. On a machine where mise installed it, that command
only prints "managed by a package manager" and exits 0, so no validator catches it. `installed.rs` knows:

- **Aliases** (bash, zsh). The shell passes the output of `alias` in the environment. An alias whose name (two
  words or more) is in the request, and that covers every other word of it, is the answer, shown expanded.
  Aliases stay in the daemon: they are in no prompt and not in the log.
- **Tool managers.** "update X" where mise or Homebrew installed the X that runs gives `mise upgrade X` or
  `brew upgrade X`. A model's `X update` is rewritten the same way, whatever the request's language.

These run first; when one matches, no tier is asked. Not covered: programs from the system package manager
(left to the model), and fish and nu aliases.

## 15. What an existing command does (2026-12-27)

For a line that starts with a command that exists, `suggest --explain` returns a check mark and one line about
what this exact line will do. `daemon/explain.rs`:

- When the line is a tldr example, that example's text. Otherwise a sentence from a local tier, which gets the
  tool's page as reference; aliases are looked through. Remote tiers are never asked.
- The tool's own description is not shown next to arguments: "fast package manager" does not say what
  `pnpm -g upgrade` will do. It is the fallback for a bare command or a subcommand with its own page; otherwise,
  and for tools nobody described (a model would guess from the name), only the name is shown.
- Certain mistakes come instead: an unknown command later in the line, an option the man page lacks (never the
  word being typed), a mise shim with no active version, a self-update of a tool that mise or Homebrew owns, with the right command as Alt-1.
