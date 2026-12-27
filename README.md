# shellllm

Natural language → shell command, fast. Type what you want at the prompt, press
**Ctrl-G**, and the buffer is replaced with a command you can edit before running.

```
$ find files over 100mb changed this week      ⟵ type, press Ctrl-G
$ fd --size +100m --changed-within 1w          ⟵ edit or press Enter
```

- **fish**, **nushell**, **zsh** and **bash** (4+).
- **Fast.** A small client talks to a background daemon that keeps the HTTP
  connection warm. A typical answer takes under a second.
- **Context-aware.** The model sees your cwd, recent history, last exit code,
  git state, and which modern tools you have installed (`fd`, `rg`, `jq`, ...).
- **Never runs anything.** The command only goes into your buffer. Secrets are
  redacted before anything leaves your machine.

## Install

Needs a Rust toolchain (2024 edition).

```sh
cargo install --path .        # puts `shellllm` in ~/.cargo/bin; make sure that's on $PATH
shellllm install fish         # or: nu, zsh, bash
```

Open a new shell and you're done. `shellllm install` writes:

| Shell | File | Notes |
|---|---|---|
| fish | `~/.config/fish/conf.d/shellllm.fish` | Loader that runs `shellllm init fish`. Stays in sync with the binary. |
| nu | `<first $nu.user-autoload-dirs>/shellllm.nu` | Copy of the snippet. **Run `shellllm install nu` again after upgrading.** |
| zsh | `${ZDOTDIR:-~}/.zshrc` | Appends a two-line loader that evals `shellllm init zsh`. |
| bash | `~/.bashrc` | Same, with `shellllm init bash`. Needs bash 4+ (macOS ships 3.2). |

Options: `--dry-run` shows the file and its path without writing it. `--path FILE`
writes somewhere else. `--force` overwrites a fish/nu file that shellllm didn't
create. Running the command again is safe.

macOS: the system bash is 3.2 and too old; use a newer bash (e.g. from Homebrew).
Login shells there only read `~/.bashrc` if `~/.bash_profile` sources it.

To uninstall, delete that file (zsh, bash: the two added lines).

<details><summary>Manual setup</summary>

```fish
# ~/.config/fish/config.fish
shellllm init fish | source
```

```nu
# nu: autoload runs after config.nu, so hooks added there are kept
shellllm init nu | save -f ($nu.user-autoload-dirs | first | path join shellllm.nu)
```

```sh
# ~/.zshrc or ~/.bashrc
eval "$(shellllm init zsh)"   # or: bash
```
</details>

## API key

The default backend is Anthropic: Haiku first, then Sonnet if Haiku's answer
fails validation. shellllm looks for a key in this order:

1. `ANTHROPIC_API_KEY` (or `ANTHROPIC_AUTH_TOKEN`) in the environment the daemon starts in
2. `~/.config/shellllm/anthropic.key`, which must be mode `0600`
3. the `ant` CLI's active login (`ant auth login`)

Keys are never read from `config.toml`.

## Usage

| Key / command | Does |
|---|---|
| **Ctrl-G** with text in the buffer | Replaces the text with a command |
| **Ctrl-G** on an empty buffer after a failure | Suggests a fix for the last command |
| `?? <request>` | Same as Ctrl-G, typed as a command. The answer shows up in the next prompt. Quote requests that contain `> \| ; & ( ) '` |
| `??` | Fixes the last failed command |

bash can't prefill the next prompt, so there `??` prints the command and Ctrl-G on
the empty prompt inserts it. Quote globs (`*`) in bash `??` requests.

To use a key other than Ctrl-G (Alt-G here):

```fish
set -U shellllm_key alt-g            # fish, then open a new shell
```
```sh
shellllm_key='^[g'                   # ~/.zshrc, above the shellllm line
shellllm_key='\eg'                   # ~/.bashrc, above the shellllm line
```

nu: change `modifier` and `keycode` in the installed `shellllm.nu`. Re-running
`shellllm install nu` overwrites that edit.

Opt-in: offer a fix when you type an unknown command. The failed line and the
usual context are sent to the model.

```fish
set -U shellllm_not_found 1          # fish
```
```nu
$env.SHELLLLM_NOT_FOUND = true       # nu
```
```sh
shellllm_not_found=1                 # zsh, bash
```

Other commands:

```sh
shellllm ask --shell fish --dry-run list big files   # show the exact payload, send nothing
shellllm log --recent 20                            # stats + recent requests
shellllm log --purge                                # delete the local log
```

## Configuration

Optional. Lives in `~/.config/shellllm/config.toml` (XDG paths on macOS too).
The daemon reads it at startup, so after editing it run `pkill -f 'shellllm daemon'`.
The next request starts a fresh daemon.

```toml
# Tiers are tried in order. A tier's answer is passed on to the next one when it
# fails validation (bad syntax, unknown binary).
[[tier]]
backend = "anthropic"
model = "claude-haiku-5-5"
effort = "low"
thinking = "disabled"

[[tier]]
backend = "anthropic"
model = "claude-sonnet-5-5"
effort = "low"

# Any OpenAI-compatible endpoint: OpenRouter, llama.cpp, vLLM, ...
# [[tier]]
# backend = "openai-compat"
# base_url = "https://openrouter.ai/api"
# model = "deepseek/deepseek-v4.1-flash"
# api_key_env = "OPENROUTER_API_KEY"
# api_key_file = "~/.config/shellllm/openrouter.key"

[router]
max_total_ms = 6000          # stop escalating after this long

[context]
history_lines = 10
include_ls = true
include_git = true
hints = ["prefer fd over find", "prefer rg over grep"]

[privacy]
redact = true
```

`bench/configs/` has more tier setups. `bench/eval.py` scores them for accuracy (fish and
nu only so far); results are summarized in [docs/DESIGN.md](docs/DESIGN.md).

## Candidates while you type

Needs a local tier (below) and bash. Two ways, both opt-in, set above the shellllm
line in `~/.bashrc`:

```sh
shellllm_live=1    # with ble.sh: candidates appear below the line when you pause
shellllm_menu=1    # with fzf: Ctrl-G opens a menu under the prompt instead
```

```
$ apt install curl
Alt-1  sudo pacman -S curl
Alt-2  sudo pacman -Syu curl
```

- **Live** asks only when the line does not look like a command: an unknown first word,
  or plain words after a known one. Alt-1 to Alt-4 insert a candidate. The shellllm line
  must come before `ble-attach`.
- **The menu** refreshes as you type. Ctrl-G inside it asks the remote tiers, Enter takes a
  candidate, Esc keeps your text.
- Typing only ever reaches tiers on this machine (`base_url` on loopback). Remote tiers are
  asked when you press the key.
- **A command that exists** gets a check mark and one line saying what it will do (from tldr when
  it is a documented example, else from the local tier), or a certain mistake and its fix. Live only;
  `shellllm_explain=0` turns it off.
- "update X" is answered without a model when one of your aliases says it, or when mise or
  Homebrew installed X.
- What you pick is remembered in the local log and offered first next time.

## Local models

Any server with an OpenAI-compatible chat API works (llama.cpp, Ollama, vLLM,
LM Studio), through the `openai-compat` backend. Start the server, for example:

```sh
llama-server -m /path/to/model.gguf --port 8081
```

Then point a tier at it in `~/.config/shellllm/config.toml`:

```toml
[[tier]]
backend = "openai-compat"
base_url = "http://127.0.0.1:8081"   # without /v1; Ollama: http://127.0.0.1:11434
model = "qwen3-4b-instruct-2507"     # Ollama: a name from `ollama list`
temperature = 0.0
max_tokens = 256

# Optional cloud fallback. Leave it out to stay fully local.
# [[tier]]
# backend = "anthropic"
# model = "claude-haiku-5-5"
# effort = "low"
# thinking = "disabled"
```

Restart the daemon with `pkill -f 'shellllm daemon'`. A local tier needs no API key.

Thinking models can spend all of `max_tokens` before they answer. For Qwen3 on
llama.cpp, turn thinking off in the tier:

```toml
extra = { chat_template_kwargs = { enable_thinking = false } }
```

Small models do much better with help, so give a local tier reference examples and keep
the remote one on a need-to-know basis:

```toml
[[tier]]                   # Ctrl-G asks this one first
backend = "anthropic"
model = "claude-haiku-5-5"
effort = "low"
thinking = "disabled"
context = "minimal"        # request, shell, OS, package manager, installed tools, your `hints`; nothing else

[[tier]]                   # live candidates and the menu; also the fallback when offline
backend = "openai-compat"
base_url = "http://127.0.0.1:8092"
model = "gemma-4-e4b"
temperature = 0.0
max_tokens = 256
examples = 6               # tldr pages + your own past requests that match
```

Knowledge flows one way. Answers from the remote tier are logged locally and shown to the
local model when a similar request comes up; your directory, history and the local model's
answers are never sent to a `minimal` tier. In fix mode the failed command is the request, so
that is sent. Past requests are only ever added to prompts for a loopback `base_url`.

The tldr pages are a download of about 3 MB:

```sh
mkdir -p ~/.local/share/shellllm/tldr && cd ~/.local/share/shellllm/tldr
curl -fL https://github.com/tldr-pages/tldr/releases/latest/download/tldr-pages.en.zip -o t.zip
unzip -q t.zip && rm t.zip
```

Every tier's answer is also checked for long options that the installed man page does not
mention (`check_flags = false` under `[router]` turns that off).

Without that help, expect lower accuracy than with the default models. In our fish/nu eval, Qwen3-4B
scored 28% and Qwen3-8B 53%, against 95% for Claude Haiku. The fallback tier only
sees answers with bad syntax or unknown binaries, so invented flags get through:
Qwen3-8B with a Haiku fallback scored 62%. Details are in
[docs/DESIGN.md](docs/DESIGN.md).

With a fallback tier configured, a request that fails locally is sent to the cloud,
along with its context.

## Files

| Path | What |
|---|---|
| `~/.config/shellllm/config.toml` | config |
| `~/.local/share/shellllm/log.db` | request log (SQLite, local only) |
| `~/.local/state/shellllm/daemon.log` | daemon log |
| `$XDG_RUNTIME_DIR/shellllm/sock` (or `$TMPDIR/shellllm-$UID/sock`) | daemon socket, `0600` |

## Development

```sh
just test         # unit + integration tests against a mock backend, no network
just test-shell   # widget tests in a real pty (fish, nu, zsh, bash)
just lint
just bench        # live latency
```

[SPEC.md](SPEC.md) covers the goals. [docs/DESIGN.md](docs/DESIGN.md) covers the internals.
