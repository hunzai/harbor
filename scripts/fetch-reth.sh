#!/usr/bin/env bash
# Download the pinned official reth release, verify it, install under tools/reth/.
# Verifies: SHA-256 against config/reth.lock AND the PGP signature against the pinned key fingerprint.
# Usage: scripts/fetch-reth.sh [--force] [--no-pgp] [--from-dir DIR]
#   --from-dir DIR  install from DIR/<asset> and DIR/<asset>.asc (carried in on a machine with no internet);
#                   nothing is downloaded. Verification is identical.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=/dev/null
source "$root/config/reth.lock"
force=0; pgp=1; from_dir=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --force) force=1 ;;
    --no-pgp) pgp=0 ;;
    --from-dir) shift; from_dir="$(cd "${1:?--from-dir needs a directory}" && pwd)" ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
  shift
done

dest="$root/tools/reth/$RETH_VERSION"
if [[ -x "$dest/reth" && $force -eq 0 ]]; then
  echo "already installed: $dest/reth"
  ln -sfn "$RETH_VERSION" "$root/tools/reth/current"
  "$dest/reth" --version | head -1
  exit 0
fi

work="$(mktemp -d)"          # fresh empty dir: downloads are untrusted until verified
trap 'rm -rf "$work"' EXIT
cd "$work"

if [[ -n "$from_dir" ]]; then
  echo "using $from_dir/$RETH_ASSET"
  [[ -f "$from_dir/$RETH_ASSET" ]] || { echo "missing $from_dir/$RETH_ASSET" >&2; exit 1; }
  cp "$from_dir/$RETH_ASSET" "$RETH_ASSET"
else
  echo "downloading $RETH_ASSET"
  curl -fsSL --proto '=https' --tlsv1.2 -o "$RETH_ASSET" "$RETH_URL"
fi

echo "checking sha256"
echo "$RETH_SHA256  $RETH_ASSET" | sha256sum -c --quiet - || { echo "SHA-256 MISMATCH, refusing to install" >&2; exit 1; }

if [[ $pgp -eq 1 ]]; then
  echo "checking PGP signature"
  command -v gpg >/dev/null || { echo "gpg not found: install it, or pass --no-pgp to rely on the pinned SHA-256 only" >&2; exit 1; }
  if [[ -n "$from_dir" ]]; then
    [[ -f "$from_dir/$RETH_ASSET.asc" ]] || { echo "missing $from_dir/$RETH_ASSET.asc" >&2; exit 1; }
    cp "$from_dir/$RETH_ASSET.asc" "$RETH_ASSET.asc"
  else
    curl -fsSL --proto '=https' --tlsv1.2 -o "$RETH_ASSET.asc" "$RETH_URL.asc"
  fi
  export GNUPGHOME="$work/gnupg"; mkdir -m 700 "$GNUPGHOME"
  keyfile="$root/config/reth-release-key.asc"
  if [[ -f "$keyfile" ]]; then
    # public key kept in the repo (no keyserver needed); it must carry exactly the pinned fingerprint
    gpg --batch --quiet --with-colons --import-options show-only --import "$keyfile" | grep -q "^fpr:::::::::$RETH_PGP_FINGERPRINT:" \
      || { echo "$keyfile does not contain the pinned key $RETH_PGP_FINGERPRINT" >&2; exit 1; }
    gpg --batch --quiet --import "$keyfile"
  else
    gpg --batch --quiet --keyserver hkps://keyserver.ubuntu.com --recv-keys "$RETH_PGP_FINGERPRINT"
  fi
  status="$(gpg --batch --status-fd 1 --verify "$RETH_ASSET.asc" "$RETH_ASSET" 2>/dev/null || true)"
  # VALIDSIG's first field is the full fingerprint of the signing key: it must be exactly the pinned one.
  grep -q "^\[GNUPG:\] VALIDSIG $RETH_PGP_FINGERPRINT " <<<"$status" \
    || { echo "PGP signature not valid for pinned key $RETH_PGP_FINGERPRINT, refusing to install" >&2; exit 1; }
else
  echo "WARNING: PGP check skipped (--no-pgp); relying on the pinned SHA-256 only" >&2
fi

# Refuse archives with absolute paths or '..' before extracting.
if tar -tzf "$RETH_ASSET" | grep -E '(^/|(^|/)\.\.(/|$))' >/dev/null; then
  echo "archive contains unsafe paths, refusing to extract" >&2; exit 1
fi
mkdir x && tar -xzf "$RETH_ASSET" -C x
[[ -x x/reth ]] || { echo "archive has no reth binary" >&2; exit 1; }

if [[ -n "${RETH_BIN_SHA256:-}" ]]; then
  echo "$RETH_BIN_SHA256  x/reth" | sha256sum -c --quiet - || { echo "extracted binary does not match RETH_BIN_SHA256, refusing to install" >&2; exit 1; }
fi

mkdir -p "$dest"
install -m 755 x/reth "$dest/reth"
[[ -d x/LICENSES ]] && cp -r x/LICENSES "$dest/"
ln -sfn "$RETH_VERSION" "$root/tools/reth/current"
echo "installed $dest/reth"
"$dest/reth" --version | head -1
