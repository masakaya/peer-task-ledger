#!/bin/sh
# peer-task-ledger installer.
#
# Builds ptl from source with Cargo and installs it to ~/.local/bin
# (override with PTL_INSTALL_DIR). Until binary releases are available,
# this is the supported way to install.
set -eu

INSTALL_DIR="${PTL_INSTALL_DIR:-$HOME/.local/bin}"
REPO_DIR="$(cd "$(dirname "$0")" && pwd)"

if ! command -v cargo >/dev/null 2>&1; then
    if [ -x "$HOME/.cargo/bin/cargo" ]; then
        PATH="$HOME/.cargo/bin:$PATH"
        export PATH
    else
        echo "cargo not found. Installing Rust via rustup..." >&2
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
        PATH="$HOME/.cargo/bin:$PATH"
        export PATH
    fi
fi

echo "Building ptl (release)..."
cd "$REPO_DIR"
cargo build --release

mkdir -p "$INSTALL_DIR"
cp target/release/ptl "$INSTALL_DIR/ptl"
chmod +x "$INSTALL_DIR/ptl"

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
