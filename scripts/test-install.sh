#!/bin/sh
# Offline test of install.sh's prebuilt-binary path, using a fake release
# served from a file:// URL:
#   1. a correct archive + checksum is installed and runs;
#   2. a tampered archive is refused (exit 1) and nothing is installed;
#   3. a missing checksum file falls back to a source build (skipped
#      unless --with-source, because it compiles).
#
# Usage: scripts/test-install.sh [--with-source] [work-dir]
#   (default work-dir: ./target/test-install)
set -eu

WITH_SOURCE=0
if [ "${1:-}" = --with-source ]; then WITH_SOURCE=1; shift; fi
cd "$(dirname "$0")/.."
ROOT="$PWD"
WORK="${1:-$ROOT/target/test-install}"
rm -rf "$WORK"
mkdir -p "$WORK"
APP=peer-task-ledger

cargo build --quiet
case "$(uname -m)" in x86_64|amd64) a=x86_64 ;; aarch64|arm64) a=aarch64 ;; *) echo "skip: unsupported arch"; exit 0 ;; esac
case "$(uname -s)" in
    Linux) TARGET="$a-unknown-linux-gnu" ;;
    Darwin) TARGET="$a-apple-darwin"
        [ "$a" = x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ] && TARGET=aarch64-apple-darwin ;;
    *) echo "skip: unsupported OS"; exit 0 ;;
esac

sha256() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi; }

make_release() { # dir
    mkdir -p "$1/stage/$APP-$TARGET"
    cp target/debug/ptl "$1/stage/$APP-$TARGET/ptl"
    tar -czf "$1/$APP-$TARGET.tar.gz" -C "$1/stage" "$APP-$TARGET"
    echo "$(sha256 "$1/$APP-$TARGET.tar.gz")  $APP-$TARGET.tar.gz" >"$1/$APP-$TARGET.tar.gz.sha256"
}

fail() { echo "FAIL: $*" >&2; exit 1; }

echo "== 1. valid release installs"
make_release "$WORK/good"
sh install.sh --base-url "file://$WORK/good" --install-dir "$WORK/bin1" >"$WORK/out1" 2>&1 || { cat "$WORK/out1"; fail "install failed"; }
grep -q "sha256 OK" "$WORK/out1" || { cat "$WORK/out1"; fail "checksum not reported"; }
"$WORK/bin1/ptl" -V >/dev/null || fail "installed ptl does not run"
echo ok

echo "== 2. tampered archive is refused"
make_release "$WORK/bad"
printf 'x' >>"$WORK/bad/$APP-$TARGET.tar.gz"
if sh install.sh --base-url "file://$WORK/bad" --install-dir "$WORK/bin2" >"$WORK/out2" 2>&1; then
    cat "$WORK/out2"; fail "tampered archive was accepted"
fi
grep -q "CHECKSUM MISMATCH" "$WORK/out2" || { cat "$WORK/out2"; fail "no mismatch message"; }
[ ! -e "$WORK/bin2/ptl" ] || fail "something was installed despite the mismatch"
grep -q "falling back" "$WORK/out2" && fail "mismatch must not fall back to a source build"
echo ok

if [ "$WITH_SOURCE" = 1 ]; then
    echo "== 3. missing checksum falls back to a source build"
    make_release "$WORK/nosum"
    rm "$WORK/nosum/$APP-$TARGET.tar.gz.sha256"
    sh install.sh --base-url "file://$WORK/nosum" --install-dir "$WORK/bin3" >"$WORK/out3" 2>&1 || { cat "$WORK/out3"; fail "fallback failed"; }
    grep -q "falling back" "$WORK/out3" || { cat "$WORK/out3"; fail "no fallback"; }
    "$WORK/bin3/ptl" -V >/dev/null || fail "fallback ptl does not run"
    echo ok
fi

echo "== install.sh tests passed"
