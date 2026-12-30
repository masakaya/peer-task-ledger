#!/bin/sh
# peer-task-ledger installer.
#
# Downloads the prebuilt `ptl` for this OS/CPU from GitHub Releases,
# verifies its SHA-256 checksum, and installs it to ~/.local/bin. If no
# prebuilt binary can be obtained (unsupported platform, no network, no
# release yet, no checksum tool, or the binary does not run here), it
# falls back to building from source with Cargo.
#
# A checksum MISMATCH is never papered over: the installer stops with an
# error and installs nothing.
#
# Usage: install.sh [--version vX.Y.Z] [--install-dir DIR] [--from-source]
#                   [--verify-attestation] [--base-url URL]
#
# Environment (flags take precedence):
#   PTL_VERSION             release tag to install (default: latest)
#   PTL_INSTALL_DIR         install directory (default: ~/.local/bin)
#   PTL_FROM_SOURCE=1       skip the download and build with Cargo
#   PTL_VERIFY_ATTESTATION=1  also require `gh attestation verify` to pass
#   PTL_REPO                GitHub repository (default: masakaya/peer-task-ledger)
#   PTL_RELEASE_BASE_URL    base URL holding the release assets (mirrors/tests;
#                           default: GitHub Releases of PTL_REPO)
set -eu

REPO="${PTL_REPO:-masakaya/peer-task-ledger}"
VERSION="${PTL_VERSION:-latest}"
INSTALL_DIR="${PTL_INSTALL_DIR:-$HOME/.local/bin}"
FROM_SOURCE="${PTL_FROM_SOURCE:-0}"
VERIFY_ATTESTATION="${PTL_VERIFY_ATTESTATION:-0}"
BASE_URL="${PTL_RELEASE_BASE_URL:-}"
APP=peer-task-ledger

while [ $# -gt 0 ]; do
    case "$1" in
        --version) VERSION="$2"; shift 2 ;;
        --install-dir) INSTALL_DIR="$2"; shift 2 ;;
        --from-source) FROM_SOURCE=1; shift ;;
        --verify-attestation) VERIFY_ATTESTATION=1; shift ;;
        --base-url) BASE_URL="$2"; shift 2 ;;
        -h|--help) sed -n '2,23p' "$0"; exit 0 ;;
        *) echo "unknown option: $1 (see --help)" >&2; exit 2 ;;
    esac
done

say() { echo "install.sh: $*" >&2; }

# Directory of this script if it is run from a source checkout (empty when
# piped through `curl ... | sh`).
SCRIPT_DIR=""
case "$0" in
    */install.sh|install.sh)
        d="$(cd "$(dirname "$0")" 2>/dev/null && pwd)" || d=""
        [ -n "$d" ] && [ -f "$d/Cargo.toml" ] && SCRIPT_DIR="$d"
        ;;
esac

TMP="$(mktemp -d 2>/dev/null || mktemp -d -t ptl-install)"
trap 'rm -rf "$TMP"' EXIT INT TERM

# --- platform detection -----------------------------------------------------

detect_target() {
    os="$(uname -s)"
    arch="$(uname -m)"
    case "$arch" in
        x86_64|amd64) arch=x86_64 ;;
        aarch64|arm64) arch=aarch64 ;;
        *) return 1 ;;
    esac
    case "$os" in
        Linux) echo "$arch-unknown-linux-gnu" ;;
        Darwin)
            # An x86_64 shell under Rosetta 2 on Apple silicon: use the native build.
            if [ "$arch" = x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ]; then
                arch=aarch64
            fi
            echo "$arch-apple-darwin"
            ;;
        # Windows: download the .zip from the Releases page (see README).
        *) return 1 ;;
    esac
}

# --- download helpers -------------------------------------------------------

fetch() { # url dest
    if command -v curl >/dev/null 2>&1; then
        curl --proto '=https,file' --tlsv1.2 -fsSL --retry 2 -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "$2" "$1"
    else
        say "neither curl nor wget found"
        return 1
    fi
}

sha256_of() { # file
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d' ' -f1
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | cut -d' ' -f1
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 -r "$1" | cut -d' ' -f1
    else
        return 1
    fi
}

# Returns 0 and leaves the binary at $TMP/ptl on success; 1 if a prebuilt
# binary is unavailable (caller falls back); exits on checksum mismatch.
install_prebuilt() {
    target="$(detect_target)" || { say "no prebuilt binary for $(uname -s)/$(uname -m)"; return 1; }
    asset="$APP-$target.tar.gz"
    if [ -z "$BASE_URL" ]; then
        if [ "$VERSION" = latest ]; then
            BASE_URL="https://github.com/$REPO/releases/latest/download"
        else
            BASE_URL="https://github.com/$REPO/releases/download/$VERSION"
        fi
    fi

    say "downloading $asset ($VERSION) from $BASE_URL"
    fetch "$BASE_URL/$asset" "$TMP/$asset" || { say "download failed"; return 1; }
    fetch "$BASE_URL/$asset.sha256" "$TMP/$asset.sha256" || { say "checksum file not available"; return 1; }

    # dist writes "<hex>  <name>" (or "<hex> *<name>"); only the hash matters.
    expected="$(cut -d' ' -f1 <"$TMP/$asset.sha256" | tr 'A-F' 'a-f')"
    actual="$(sha256_of "$TMP/$asset")" || { say "no sha256sum/shasum/openssl to verify with"; return 1; }
    case "$expected" in
        *[!0-9a-f]*|"") say "malformed checksum file"; return 1 ;;
    esac
    if [ ${#expected} -ne 64 ]; then
        say "malformed checksum file"
        return 1
    fi
    if [ "$expected" != "$actual" ]; then
        say "CHECKSUM MISMATCH for $asset"
        say "  expected $expected"
        say "  actual   $actual"
        say "Refusing to install. Nothing was changed."
        exit 1
    fi
    say "sha256 OK ($actual)"

    if [ "$VERIFY_ATTESTATION" = 1 ]; then
        command -v gh >/dev/null 2>&1 || { say "--verify-attestation needs the GitHub CLI (gh)"; exit 1; }
        if ! gh attestation verify "$TMP/$asset" --repo "$REPO" >&2; then
            say "ATTESTATION VERIFICATION FAILED for $asset. Refusing to install."
            exit 1
        fi
        say "build provenance attestation OK"
    fi

    mkdir "$TMP/x"
    tar -xzf "$TMP/$asset" -C "$TMP/x"
    bin="$TMP/x/$APP-$target/ptl"
    [ -f "$bin" ] || bin="$TMP/x/ptl"
    [ -f "$bin" ] || { say "ptl not found inside $asset"; return 1; }
    chmod +x "$bin"
    # e.g. a too-old glibc: better to build than to install a broken binary.
    if ! "$bin" -V >/dev/null 2>&1; then
        say "the prebuilt binary does not run on this system"
        return 1
    fi
    mv "$bin" "$TMP/ptl"
}

# --- source build fallback --------------------------------------------------

ensure_cargo() {
    command -v cargo >/dev/null 2>&1 && return 0
    if [ -x "$HOME/.cargo/bin/cargo" ]; then
        PATH="$HOME/.cargo/bin:$PATH"
        export PATH
        return 0
    fi
    say "cargo not found. Installing Rust via rustup..."
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
    PATH="$HOME/.cargo/bin:$PATH"
    export PATH
}

build_from_source() {
    ensure_cargo
    if [ -n "$SCRIPT_DIR" ]; then
        say "building ptl from $SCRIPT_DIR (cargo build --release --locked)"
        (cd "$SCRIPT_DIR" && cargo build --release --locked)
        cp "$SCRIPT_DIR/target/release/ptl" "$TMP/ptl"
    else
        set -- --locked --git "https://github.com/$REPO" --root "$TMP/root"
        [ "$VERSION" != latest ] && set -- "$@" --tag "$VERSION"
        say "building ptl with cargo install $*"
        cargo install "$@" peer-task-ledger
        cp "$TMP/root/bin/ptl" "$TMP/ptl"
    fi
}

# --- main -------------------------------------------------------------------

if [ "$FROM_SOURCE" = 1 ] || ! install_prebuilt; then
    [ "$FROM_SOURCE" = 1 ] || say "falling back to building from source"
    build_from_source
fi

mkdir -p "$INSTALL_DIR"
# Copy then rename, so a running ptl is never left half-written.
cp "$TMP/ptl" "$INSTALL_DIR/.ptl.new"
chmod 755 "$INSTALL_DIR/.ptl.new"
mv -f "$INSTALL_DIR/.ptl.new" "$INSTALL_DIR/ptl"

echo "Installed: $INSTALL_DIR/ptl"
"$INSTALL_DIR/ptl" --version

case ":$PATH:" in
    *":$INSTALL_DIR:"*) ;;
    *)
        echo "Note: $INSTALL_DIR is not on your PATH. Add it, e.g.:"
        echo "  export PATH=\"$INSTALL_DIR:\$PATH\""
        ;;
esac

echo "Next: ptl init   # create your node identity"
