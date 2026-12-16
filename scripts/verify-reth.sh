#!/usr/bin/env bash
# Offline check of the reth binary: its SHA-256 must equal the pin in config/reth.lock.
set -euo pipefail
cd "$(dirname "$0")/.."
# shellcheck disable=SC1091
. config/reth.lock
BIN="${1:-tools/reth/$RETH_VERSION/reth}"
[ -x "$BIN" ] || { echo "no executable at $BIN" >&2; exit 1; }
echo "$RETH_BIN_SHA256  $BIN" | sha256sum -c --quiet - || { echo "reth binary does not match the pinned SHA-256" >&2; exit 1; }
"$BIN" --version | head -1
echo "reth binary OK ($RETH_VERSION)"
