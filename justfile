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

lint:
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings

fmt:
    cargo fmt

# ask round-trip + live latency benchmarks (needs hyperfine)
bench: build
    @echo "benchmarks not implemented yet (sl-05n.11)"
