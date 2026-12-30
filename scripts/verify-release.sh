#!/bin/sh
# Check that a released ptl binary was built from the code on GitHub.
#
# Usage: scripts/verify-release.sh <tag> [target]
#   e.g. scripts/verify-release.sh v0.1.0 x86_64-unknown-linux-gnu
#
# Checks, in order (any failure stops with a non-zero exit):
#   1. The archive's SHA-256 matches the .sha256 file in the release.
#   2. `gh attestation verify`: GitHub's signed build provenance (SLSA)
#      says this exact archive was built by this repository's release
#      workflow, from the tagged commit.
#   3. The commit embedded in the binary (`ptl --version`) is the commit
#      the tag points to (only when the binary runs on this machine).
#   4. Optional (--rebuild): build the tag locally with the release profile
#      and compare the binary's SHA-256. Bit-for-bit equality needs the same
#      toolchain and target; a mismatch is reported but provenance (2) is
#      what the project treats as authoritative.
#
# Needs: gh (authenticated), git, curl, tar, sha256sum or shasum.
set -eu

REBUILD=0
if [ "${1:-}" = --rebuild ]; then REBUILD=1; shift; fi
TAG="${1:?usage: verify-release.sh [--rebuild] <tag> [target]}"
REPO="${PTL_REPO:-masakaya/peer-task-ledger}"
APP=peer-task-ledger

if [ -n "${2:-}" ]; then
    TARGET="$2"
else
    case "$(uname -m)" in x86_64|amd64) a=x86_64 ;; aarch64|arm64) a=aarch64 ;; *) a="$(uname -m)" ;; esac
    case "$(uname -s)" in Linux) TARGET="$a-unknown-linux-gnu" ;; Darwin) TARGET="$a-apple-darwin" ;; *) echo "pass a target triple" >&2; exit 2 ;; esac
fi

sha256() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi; }

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT INT TERM
ASSET="$APP-$TARGET.tar.gz"

echo "== downloading $ASSET from $REPO $TAG"
gh release download "$TAG" --repo "$REPO" --dir "$TMP" --pattern "$ASSET" --pattern "$ASSET.sha256"

echo "== 1. checksum"
expected="$(cut -d' ' -f1 <"$TMP/$ASSET.sha256")"
actual="$(sha256 "$TMP/$ASSET")"
[ "$expected" = "$actual" ] || { echo "CHECKSUM MISMATCH: expected $expected, got $actual" >&2; exit 1; }
echo "ok $actual"

echo "== 2. build provenance attestation"
gh attestation verify "$TMP/$ASSET" --repo "$REPO" --source-ref "refs/tags/$TAG"

echo "== 3. embedded commit"
tag_commit="$(gh api "repos/$REPO/commits/$TAG" --jq .sha)"
tar -xzf "$TMP/$ASSET" -C "$TMP"
BIN="$TMP/$APP-$TARGET/ptl"
if "$BIN" --version >"$TMP/version" 2>/dev/null; then
    cat "$TMP/version"
    embedded="$(sed -n 's/^commit: //p' "$TMP/version")"
    [ "$embedded" = "$tag_commit" ] || { echo "COMMIT MISMATCH: binary says $embedded, $TAG is $tag_commit" >&2; exit 1; }
    echo "ok $TAG = $tag_commit"
else
    echo "skipped: $TARGET binary does not run here"
fi

if [ "$REBUILD" = 1 ]; then
    echo "== 4. local rebuild of $TAG (profile dist, target $TARGET)"
    git clone --quiet --depth 1 --branch "$TAG" "https://github.com/$REPO" "$TMP/src"
    (
        cd "$TMP/src"
        # Same path remapping as the release workflow, so embedded paths match.
        RUSTFLAGS="--remap-path-prefix=$PWD=/build --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
        export RUSTFLAGS
        cargo build --locked --profile dist --target "$TARGET"
    )
    local_sum="$(sha256 "$TMP/src/target/$TARGET/dist/ptl")"
    release_sum="$(sha256 "$BIN")"
    echo "release binary: $release_sum"
    echo "local binary:   $local_sum"
    if [ "$local_sum" = "$release_sum" ]; then
        echo "ok: bit-for-bit identical"
    else
        echo "differs: toolchain/OS differences are expected; rely on 1-3 (provenance)" >&2
    fi
fi

echo "== all checks passed for $ASSET ($TAG)"
