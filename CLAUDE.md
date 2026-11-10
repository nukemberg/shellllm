# shellllm

Natural language → shell command, fast. Press a key in fish/nushell, get an editable command in the buffer. Rust, single static binary, daemon + thin client.

- **SPEC.md** — what and why (goals, user stories, targets, open questions)
- **docs/DESIGN.md** — how (process model, wire protocol, module layout, validation, integrations)
- Work is tracked in bd: one epic per milestone (M0–M6). `bd ready` for next task.

<!-- BEGIN BEADS INTEGRATION v:1 profile:minimal hash:1105d646 -->
## Beads Issue Tracker

This project uses **bd (beads)** for issue tracking. Run `bd prime` to see full workflow context and commands.

### Quick Reference

```bash
bd ready              # Find available work
bd show <id>          # View issue details
bd update <id> --claim  # Claim work
bd close <id>         # Complete work
```

### Rules

- Use `bd` for ALL task tracking — do NOT use TodoWrite, TaskCreate, or markdown TODO lists
- Run `bd prime` for detailed command reference and session close protocol
- Use `bd remember` for persistent knowledge — do NOT use MEMORY.md files

**Architecture in one line:** issues live in a local Dolt DB; sync uses `refs/dolt/data` on your git remote; `.beads/issues.jsonl` is a passive export. See https://github.com/gastownhall/beads/blob/main/docs/core-concepts/sync-concepts.md for details and anti-patterns.

## Agent Context Profiles

The managed Beads block is task-tracking guidance, not permission to override repository, user, or orchestrator instructions.

- **Conservative (default)**: Use `bd` for task tracking. Do not run git commits, git pushes, or Dolt remote sync unless explicitly asked. At handoff, report changed files, validation, and suggested next commands.
- **Minimal**: Keep tool instruction files as pointers to `bd prime`; use the same conservative git policy unless active instructions say otherwise.
- **Team-maintainer**: Only when the repository explicitly opts in, agents may close beads, run quality gates, commit, and push as part of session close. A current "do not commit" or "do not push" instruction still wins.

## Session Completion

This protocol applies when ending a Beads implementation workflow. It is subordinate to explicit user, repository, and orchestrator instructions.

1. **File issues for remaining work** - Create beads for anything that needs follow-up
2. **Run quality gates** (if code changed) - Tests, linters, builds
3. **Update issue status** - Close finished work, update in-progress items
4. **Handle git/sync by active profile**:
   ```bash
   # Conservative/minimal/default: report status and proposed commands; wait for approval.
   git status

   # Team-maintainer opt-in only, unless current instructions forbid it:
   git pull --rebase
   git push
   git status
   ```
5. **Hand off** - Summarize changes, validation, issue status, and any blocked sync/commit/push step

**Critical rules:**
- Explicit user or orchestrator instructions override this Beads block.
- Do not commit or push without clear authority from the active profile or the current user request.
- If a required sync or push is blocked, stop and report the exact command and error.
<!-- END BEADS INTEGRATION -->


## Build & Test

Use `just` (no Makefile). Recipes to maintain in `justfile`:

```bash
just build        # cargo build --release
just test         # cargo test (mock backend, no network)
just test-live    # cargo test -- --ignored (needs ANTHROPIC_API_KEY)
just lint         # cargo fmt --check && cargo clippy -- -D warnings
just bench        # hyperfine on `ask` round trip + live latency set
```

## Architecture Overview

- `shellllm ask` — sync, std-only client. Builds request from flags + NUL-separated history on stdin, talks NDJSON over a unix socket, prints the command. Auto-spawns the daemon if the socket is missing.
- `shellllm daemon` — tokio. Context builder + redactor → tier router (backend → validate → escalate) → sanitized response. Owns warm HTTP clients, caches, SQLite log.
- `shellllm init <shell>` — prints the widget snippet (`src/shells/*`).
- Module map: see docs/DESIGN.md §3.

## Invariants (do not break)

1. **Never execute a generated command.** Not in validation, not in tests, not "just to check". Syntax checks use parse-only modes (`fish -n`, `bash -n`, `nu-check`) with the command passed as an argument, never interpolated into a shell string.
2. **`ask` stays tiny.** No tokio, reqwest, TLS, rusqlite, or regex in the client path. Startup + round trip target < 15 ms; keep the benchmark green.
3. **Everything leaving the machine goes through the redactor**, at a single choke point on the assembled payload. `--dry-run` must show exactly what would be sent.
4. **Model output is untrusted.** Strip control chars/escape sequences, reject newlines (v0) before it reaches a terminal buffer.
5. API keys never in config.toml or logs.

## Conventions & Patterns

- Rust 2024 edition, `anyhow` in binaries/daemon glue, `thiserror` for library-ish module errors.
- XDG paths everywhere, including macOS (see DESIGN §1.2).
- Things marked **(provisional)** in DESIGN.md are deliberately undecided — implement behind a config switch and measure, don't bikeshed.
- Tests use the mock `Backend`; live API tests are `#[ignore]`.
- Search with `rg`/`fd`/`ast-grep`; helper scripts in Python run via `uv`.
- Target shells for dev: fish 4.9, nushell 0.117 (check `nu --version` — the nu `commandline`/keybinding API drifts between versions).
