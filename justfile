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

# shell widget tests in a real pty (fish, nu), against a stub shellllm
test-shell:
    cargo build -q
    uv run -q tests/shell/fish_widget.py target/debug/shellllm
    uv run -q tests/shell/nu_widget.py target/debug/shellllm

lint:
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings

fmt:
    cargo fmt

# ask round-trip + live latency benchmarks (needs hyperfine)
bench: build
    @echo "benchmarks not implemented yet (sl-05n.11)"
