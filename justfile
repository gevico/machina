set shell := ["bash", "-cu"]

default: build

# Build all crates (debug); same as `build`
all: build

# Build all crates (debug)
build:
    cargo build --workspace

# Build all crates (release)
release:
    cargo build --workspace --release

# Run all tests
test:
    cargo test --workspace

# Run backend tests only
test-backend:
    cargo test -p machina-tests backend

# Run frontend tests only
test-frontend:
    cargo test -p machina-tests frontend

# Run integration and exec tests
test-integration:
    cargo test -p machina-tests integration
    cargo test -p machina-tests exec

# Lint with -D warnings
clippy:
    cargo clippy --workspace -- -D warnings -A clippy::pedantic -A clippy::nursery

# Auto-format all code
fmt:
    cargo fmt --all

# Check formatting
fmt-check:
    cargo fmt --all --check

# Generate rustdocs
docs:
    cargo doc --workspace

# Validate agent skill metadata
check-agent-skills:
    python3 scripts/check-agent-skills.py

# Clean build artifacts
clean:
    cargo clean

# Run all tests for the x86_64-apple-darwin target (via Rosetta 2)
test-x86_64:
    cargo test --workspace --target x86_64-apple-darwin

# Check-only clippy run for the Linux x86_64 target
clippy-linux:
    cargo clippy --workspace --target x86_64-unknown-linux-gnu -- -D warnings -A clippy::pedantic -A clippy::nursery

# Check-only clippy run for the Windows x86_64 (GNU) target
clippy-windows:
    cargo clippy --workspace --target x86_64-pc-windows-gnu -- -D warnings -A clippy::pedantic -A clippy::nursery

# Full pre-submit gate: fmt-check, clippy, test
check: fmt-check clippy test
