# shellllm task runner

default:
    @just --list

build:
    cargo build --release

test:
    cargo test

# live API tests, need ANTHROPIC_API_KEY
test-live:
    cargo test -- --ignored

# shell widget tests in a real pty (fish, nu, zsh, bash), against a stub shellllm
test-shell:
    cargo build -q
    uv run -q tests/shell/fish_widget.py target/debug/shellllm
    uv run -q tests/shell/nu_widget.py target/debug/shellllm
    uv run -q tests/shell/posix_widget.py target/debug/shellllm
    uv run -q tests/shell/ble_live.py target/debug/shellllm

lint:
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings

fmt:
    cargo fmt

# live latency benchmark through the daemon (real API calls, ~fractions of a cent)
bench rounds="2": build
    uv run -q bench/live.py {{justfile_directory()}}/target/release/shellllm {{rounds}}

# API latency floor: trivial prompt on a warm connection
bench-floor:
    cargo test -q --lib floor -- --ignored --nocapture
