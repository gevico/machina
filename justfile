set shell := ["bash", "-cu"]

PREFIX := env("PREFIX", "/usr/local")
DESTDIR := env("DESTDIR", "")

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

# Debug the host machina binary with Machina GDB helpers preloaded
gdb *ARGS:
    cargo build -p machina-emu
    rust-gdb -ex "source scripts/gdb/machina-gdb.py" --args target/debug/machina {{ARGS}}

# Connect a RISC-V GDB client to Machina's -s / -gdb stub with helpers preloaded
gdb-guest PORT="1234" *ARGS:
    GDB_BIN="$(command -v riscv64-elf-gdb || command -v riscv64-unknown-elf-gdb || command -v gdb-multiarch || command -v rust-gdb || command -v gdb)"; \
    if [ -z "$GDB_BIN" ]; then echo "Error: no GDB binary found" >&2; exit 1; fi; \
    "$GDB_BIN" -ex "source scripts/gdb/machina-gdb.py" -ex "machina-connect localhost:{{PORT}}" {{ARGS}}

# Run the Machina GDB helper smoke test against a live machina gdbstub
gdb-smoke-test:
    ./scripts/gdb/test/run_smoke.sh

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

# Install machina binary and catalog data into DESTDIR/PREFIX
install:
    cargo build --release -p machina-emu
    mkdir -p "{{DESTDIR}}{{PREFIX}}/bin"
    mkdir -p "{{DESTDIR}}{{PREFIX}}/share/machina"
    mkdir -p "{{DESTDIR}}{{PREFIX}}/share/doc/machina"
    install -m 755 target/release/machina "{{DESTDIR}}{{PREFIX}}/bin/machina"
    if [ -f "{{DESTDIR}}{{PREFIX}}/share/machina/.installed-manifest" ]; then \
        while IFS= read -r rel; do \
            [ -n "$rel" ] && rm -f "{{DESTDIR}}{{PREFIX}}/share/machina/$rel"; \
        done < "{{DESTDIR}}{{PREFIX}}/share/machina/.installed-manifest"; \
    fi
    cp -R catalog/boards catalog/socs catalog/include catalog/snippets catalog/firmware "{{DESTDIR}}{{PREFIX}}/share/machina/"
    target/release/machina --catalog-version > "{{DESTDIR}}{{PREFIX}}/share/machina/VERSION"
    (cd catalog && find boards socs include snippets firmware -type f | LC_ALL=C sort) > "{{DESTDIR}}{{PREFIX}}/share/machina/.installed-manifest"
    echo "VERSION" >> "{{DESTDIR}}{{PREFIX}}/share/machina/.installed-manifest"
    install -m 644 README.md LICENSE "{{DESTDIR}}{{PREFIX}}/share/doc/machina/"

# Remove installed machina binary and catalog files recorded in manifest
uninstall:
    rm -f "{{DESTDIR}}{{PREFIX}}/bin/machina"
    if [ -f "{{DESTDIR}}{{PREFIX}}/share/machina/.installed-manifest" ]; then \
        while IFS= read -r rel; do \
            [ -n "$rel" ] && rm -f "{{DESTDIR}}{{PREFIX}}/share/machina/$rel"; \
        done < "{{DESTDIR}}{{PREFIX}}/share/machina/.installed-manifest"; \
        rm -f "{{DESTDIR}}{{PREFIX}}/share/machina/.installed-manifest"; \
        find "{{DESTDIR}}{{PREFIX}}/share/machina" -depth -type d -empty -exec rmdir {} + 2>/dev/null || true; \
    fi
    rm -f "{{DESTDIR}}{{PREFIX}}/share/doc/machina/README.md" "{{DESTDIR}}{{PREFIX}}/share/doc/machina/LICENSE"
    rmdir "{{DESTDIR}}{{PREFIX}}/share/doc/machina" 2>/dev/null || true
