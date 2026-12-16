#!/usr/bin/env bash
# Full verification, everything with the network cut (scripts/offline.sh). Takes a few minutes.
#   scripts/verify-all.sh            run it all
# Steps: unit + property tests, contract artifacts reproducible, reth binary pin, live chain
# (cadence + transfers), exchange deployed and compared with the reference matcher, bot replay hash,
# dashboard endpoints.
set -euo pipefail
cd "$(dirname "$0")/.."
OFFLINE=scripts/offline.sh
if ! command -v bwrap >/dev/null; then OFFLINE=""; echo "warning: bwrap not found, running WITHOUT network isolation"; fi
step() { printf '\n== %s\n' "$*"; }
D="${HARBOR_VERIFY_DATA:-$(mktemp -d)/data}"

step "build (release, offline)";            $OFFLINE cargo build --release --offline
step "all tests (release, offline)";        $OFFLINE cargo test --release --offline --workspace
step "reth binary matches its pin";         scripts/verify-reth.sh
if command -v node >/dev/null && [ -d contracts/node_modules/solc ]; then
  step "contract artifacts are reproducible"
  cp -r contracts/artifacts "$D.artifacts.bak" 2>/dev/null || { mkdir -p "$(dirname "$D")"; cp -r contracts/artifacts "$D.artifacts.bak"; }
  (cd contracts && node build.mjs >/dev/null 2>&1)
  diff -r contracts/artifacts "$D.artifacts.bak" && echo "artifacts identical after rebuild"
fi
step "live chain + exchange + dashboard (one network-less sandbox)"
$OFFLINE scripts/stack-check.sh "$D" bash -c '
  set -e
  H=./target/release/harbor
  $H deploy --data '"$D"'
  $H check-exchange --data '"$D"'
  $H check --data '"$D"'
  $H bots --data '"$D"' --seed 1 --blocks 600
  $H dashboard --data '"$D"' --port 18090 >/dev/null 2>&1 & DP=$!
  sleep 2
  for p in / /api/report /api/blocks /api/deployment; do
    code=$(curl -s -o /dev/null -w "%{http_code}" http://localhost:18090$p); echo "dashboard $p -> $code"; [ "$code" = 200 ]
  done
  kill $DP
'
step "same seed, same trade-log hash"
H1=$(./target/release/harbor bots --data "$D" --seed 1 --blocks 600 | grep -o '0x[0-9a-f]\{64\}')
H2=$(./target/release/harbor bots --data "$D" --seed 1 --blocks 600 | grep -o '0x[0-9a-f]\{64\}')
[ "$H1" = "$H2" ] && echo "replay hash identical: $H1"
echo; echo "ALL CHECKS PASSED"
