#!/usr/bin/env bash
# Start the chain, run a check command against it, stop the chain. All in one process tree,
# so it can run inside scripts/offline.sh (one network namespace shared by up and the check).
# Usage: scripts/stack-check.sh <data-dir> <check command...>   e.g.  scripts/stack-check.sh /tmp/h ./target/release/harbor check --data /tmp/h
set -euo pipefail
DATA="$1"; shift
BIN="$(dirname "$0")/../target/release/harbor"
rm -rf "$DATA"; mkdir -p "$DATA"
"$BIN" up --data "$DATA" >"$DATA/up.out" 2>&1 &
UP=$!
trap 'kill -INT $UP 2>/dev/null; wait $UP 2>/dev/null || true' EXIT
for i in $(seq 1 60); do
  if curl -s -m 1 -X POST -H 'content-type: application/json' --data '{"jsonrpc":"2.0","id":1,"method":"eth_blockNumber","params":[]}' http://localhost:8545 | grep -q result; then break; fi
  sleep 1
done
"$@"
