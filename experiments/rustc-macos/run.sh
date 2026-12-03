#!/usr/bin/env bash
# Start an Elastic Build server, run the rustc stage-1 build + full test suite,
# then stop the server.  macOS only.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
RUSTC_SRC="${RUSTC_SRC:-$HOME/rustc-elastic-build}"
PORT="${ELASTIC_PORT:-17890}"
DATA_DIR="${ELASTIC_DATA_DIR:-$HOME/.cache/elastic-build-rustc}"
LLVM_CONFIG="${LLVM_CONFIG:-/opt/homebrew/opt/llvm@23/bin/llvm-config}"
SERVER_BIN="${SERVER_BIN:-$REPO_ROOT/target/debug/elastic-server}"
ORCHESTRATOR="$REPO_ROOT/experiments/rustc-macos/orchestrate.py"

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "this experiment is macOS-only" >&2
  exit 2
fi
if [[ ! -f "$RUSTC_SRC/x.py" ]]; then
  echo "rustc checkout not found: $RUSTC_SRC" >&2
  exit 2
fi
if [[ ! -x "$LLVM_CONFIG" ]]; then
  echo "llvm-config not found: $LLVM_CONFIG" >&2
  exit 2
fi
if [[ ! -x "$SERVER_BIN" ]]; then
  echo "elastic-server not built: $SERVER_BIN" >&2
  echo "run: cargo build -p elastic-server" >&2
  exit 2
fi
if [[ ! -f "$RUSTC_SRC/config.toml" ]]; then
  echo "writing $RUSTC_SRC/config.toml from template"
  sed "s#@LLVM_CONFIG@#$LLVM_CONFIG#" \
    "$REPO_ROOT/experiments/rustc-macos/rustc-config.toml" \
    > "$RUSTC_SRC/config.toml"
else
  echo "using existing $RUSTC_SRC/config.toml"
fi

mkdir -p "$DATA_DIR"
SERVER_CONFIG="$DATA_DIR/server.toml"
cat > "$SERVER_CONFIG" <<EOF
bind = "127.0.0.1"
port = $PORT
data_dir = "$DATA_DIR/data"
start_local_worker = true
worker_poll_ms = 100

[settings]
cache_limit_bytes = 53687091200
trash_enabled = true
trash_limit_bytes = 10737418240
trash_retention_secs = 604800
pin_enabled = true
default_build_profile = "release"
default_optimization = 3
max_concurrent_actions = 10
log_limit_bytes = 67108864
log_keep_files = 3
download_policy = "all"
client_timeout_secs = 3600
action_timeout_secs = 21600
max_action_retries = 1
gc_interval_secs = 0
monitor_interval_secs = 0
alert_cache_percent = 95
EOF

if curl -fsS "http://127.0.0.1:$PORT/health" >/dev/null 2>&1; then
  echo "using already-running server on port $PORT"
  SERVER_PID=""
else
  echo "starting Elastic Build server on port $PORT"
  "$SERVER_BIN" --config "$SERVER_CONFIG" &
  SERVER_PID=$!
fi

cleanup() {
  if [[ -n "${SERVER_PID:-}" ]]; then
    kill "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
  fi
}
trap cleanup EXIT INT TERM

for _ in $(seq 1 100); do
  if curl -fsS "http://127.0.0.1:$PORT/health" >/dev/null 2>&1; then
    break
  fi
  sleep 0.2
done
curl -fsS "http://127.0.0.1:$PORT/health" >/dev/null

echo "rustc source: $RUSTC_SRC"
echo "server:       http://127.0.0.1:$PORT"
echo "server data:  $DATA_DIR"
ELASTIC_SERVER="http://127.0.0.1:$PORT" \
RUSTC_SRC="$RUSTC_SRC" \
python3 -u "$ORCHESTRATOR" | tee "$DATA_DIR/orchestrate.log"
