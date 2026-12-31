#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
WORK_DIR="$PROJECT_ROOT/.wp-logs/gdb-smoke"
mkdir -p "$WORK_DIR"

GDB_BIN=""
for candidate in \
    "${MACHINA_GDB:-}" \
    riscv64-elf-gdb \
    riscv64-unknown-elf-gdb \
    gdb-multiarch \
    rust-gdb \
    gdb; do
    if [ -n "$candidate" ] && command -v "$candidate" >/dev/null 2>&1; then
        GDB_BIN="$candidate"
        break
    fi
done

if [ -z "$GDB_BIN" ]; then
    echo "Error: no GDB binary found (tried riscv64-elf-gdb, gdb-multiarch, rust-gdb, gdb)" >&2
    exit 1
fi

if [ -n "${MACHINA_BIN:-}" ]; then
    if [ ! -x "$MACHINA_BIN" ]; then
        echo "Error: MACHINA_BIN is not executable: $MACHINA_BIN" >&2
        exit 1
    fi
else
    MACHINA_BIN="$PROJECT_ROOT/target/debug/machina"
    (cd "$PROJECT_ROOT" && cargo build -p machina-emu)
fi

GUEST_BIN="$WORK_DIR/guest.bin"
PORT="$(python3 - "$GUEST_BIN" <<'PY'
import socket, struct, sys

out_path = sys.argv[1]
# Minimal RV64 program at RAM_BASE (0x80000000):
#   addi a0, x0, 0x42
#   addi a1, x0, 0x123
#   csrrw x0, mscratch, a0
#   jal x0, 0
insns = [
    (0x042 << 20) | (0 << 15) | (0 << 12) | (10 << 7) | 0x13,
    (0x123 << 20) | (0 << 15) | (0 << 12) | (11 << 7) | 0x13,
    (0x340 << 20) | (10 << 15) | (1 << 12) | (0 << 7) | 0x73,
    0x0000006F,
]
with open(out_path, "wb") as f:
    for w in insns:
        f.write(struct.pack("<I", w))

with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
    s.bind(("127.0.0.1", 0))
    print(s.getsockname()[1])
PY
)"

MACHINA_PID=""
cleanup() {
    if [ -n "$MACHINA_PID" ] && kill -0 "$MACHINA_PID" 2>/dev/null; then
        kill "$MACHINA_PID" 2>/dev/null || true
        wait "$MACHINA_PID" 2>/dev/null || true
    fi
}
trap cleanup EXIT

"$MACHINA_BIN" \
    -M riscv64-ref \
    -nographic \
    -bios none \
    -kernel "$GUEST_BIN" \
    -gdb "tcp:127.0.0.1:$PORT" \
    -S \
    >"$WORK_DIR/machina.log" 2>&1 &
MACHINA_PID=$!

# Wait until machina prints that its gdbstub is waiting on the TCP port.
python3 - "$WORK_DIR/machina.log" <<'PY'
import sys, time
log_path = sys.argv[1]
deadline = time.monotonic() + 10.0
while time.monotonic() < deadline:
    try:
        with open(log_path, encoding="utf-8", errors="replace") as f:
            if "gdbstub waiting on" in f.read():
                sys.exit(0)
    except OSError:
        pass
    time.sleep(0.05)
sys.exit(1)
PY

PASS_MARKER="$WORK_DIR/smoke.ok"
rm -f "$PASS_MARKER"

echo "Running Machina GDB helper smoke test with $GDB_BIN on 127.0.0.1:$PORT..."
(
    cd "$PROJECT_ROOT"
    MACHINA_SMOKE_OK="$PASS_MARKER" "$GDB_BIN" --batch \
        -ex "set pagination off" \
        -ex "set confirm off" \
        -ex "set python print-stack full" \
        -ex "source scripts/gdb/machina-gdb.py" \
        -ex "source scripts/gdb/machina-gdb.py" \
        -ex "machina-connect 127.0.0.1:$PORT" \
        -ex "python import os, sys; sys.path.insert(0, os.path.abspath('scripts/gdb/test')); import smoke; smoke.run_all()"
)

if [ ! -f "$PASS_MARKER" ]; then
    echo "Error: GDB smoke test aborted before completing all checks" >&2
    exit 1
fi
