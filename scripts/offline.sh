#!/usr/bin/env bash
# Run a command with NO network (only loopback), to prove Harbor works offline.
# Usage: scripts/offline.sh <command> [args...]
set -euo pipefail
if ! command -v bwrap >/dev/null; then echo "bwrap (bubblewrap) not found" >&2; exit 2; fi
exec bwrap --unshare-net --bind / / --dev /dev --proc /proc --die-with-parent "$@"
