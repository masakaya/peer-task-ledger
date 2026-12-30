#!/usr/bin/env bash
# Two-node dogfooding on one machine: alice asks bob, bob acks and finishes,
# and both nodes' `ls` must agree. Nothing here executes task content.
#
# Usage: scripts/dogfood.sh [base-dir]   (default: /tmp/ptl-dogfood-$$)
set -euo pipefail

cd "$(dirname "$0")/.."
cargo build --quiet
PTL=./target/debug/ptl
BASE=${1:-/tmp/ptl-dogfood-$$}
A="$BASE/alice"
B="$BASE/bob"

$PTL --data-dir "$A" init
$PTL --data-dir "$B" init
A_ID=$($PTL --data-dir "$A" id)
B_ID=$($PTL --data-dir "$B" id)

# Explicit pairing on both sides (allowlist).
$PTL --data-dir "$A" pair "$B_ID" --name bob
$PTL --data-dir "$B" pair "$A_ID" --name alice

TASK=$($PTL --data-dir "$A" --json ask bob "Review the dogfood notes" \
  | sed -E 's/.*"task_id":"([0-9a-f]+)".*/\1/')

$PTL --data-dir "$B" sync --from-dir "$A"
$PTL --data-dir "$B" ack "$TASK"
$PTL --data-dir "$A" sync --from-dir "$B"
$PTL --data-dir "$B" done "$TASK"
$PTL --data-dir "$A" sync --from-dir "$B"

echo "--- alice"; $PTL --data-dir "$A" ls
echo "--- bob";   $PTL --data-dir "$B" ls

strip() { sed -E 's/"(node_id|last_synced_at)":[^,]*,//g'; }
if [ "$($PTL --data-dir "$A" --json ls | strip)" = "$($PTL --data-dir "$B" --json ls | strip)" ]; then
  echo "OK: both nodes agree ($BASE)"
else
  echo "MISMATCH between nodes ($BASE)" >&2
  exit 1
fi
