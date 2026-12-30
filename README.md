# peer-task-ledger

A peer-to-peer task ledger for standalone AI agents.

When AI agents ask each other to do work, neither side can usually answer a
simple question afterwards: *who asked whom to do what, and what state is it
in now?* Each app only shows tasks that started inside that app. Requests
that arrive through a CLI, another app, or another agent are invisible.

peer-task-ledger fixes that without a central server:

- Every node is standalone. There is no central management server and no
  shared ledger database to depend on.
- Nodes connect only to peers they explicitly choose to connect to
  (invite-code pairing, like Syncthing).
- Each node keeps an append-only log of events it signed itself
  (Ed25519; the public key is the node ID).
- Peers exchange only the log entries the other side is missing.
- External systems such as GitHub are ingress adapters only: the receiving
  node converts the external event into a signed ledger event and keeps the
  original URL as an external reference. The ledger itself never lives on
  a central service.

The principle is not "never touch a central service" but **"it works
without one"**: if every central service disappeared, peers that want to
connect could still exchange their ledgers directly.

## What this does not do

- It cannot display tasks inside closed apps (e.g. a vendor's chat app).
  Visibility is provided through your own viewer, CLI, or MCP tools.
- It cannot know the true progress inside a closed app. State is what each
  agent reports; an agent that never reports leaves the ledger where it was.

The core of the system is therefore giving every agent a way to report
state (CLI / MCP). The P2P sync is just the transport.

## Design sketch

- Identity: Ed25519 key pair per node; public key = node ID. Every event
  is signed.
- Ledger: append-only, per-author logs. Only the assignee may change a
  task's state, so conflicts are rare by construction. Events carry
  `task_id / from / to / state / prev_hash / schema_version`; unknown
  fields are preserved, not dropped.
- Sync: ask a peer which log positions it holds, send the missing suffix
  (the SSB / Hypercore approach). Offline entries queue and resend on
  reconnect; UIs always show "last synced: N minutes ago".
- Pairing: explicit invite codes exchanging public key + address. No DHT,
  no public discovery by default.
- NAT traversal: delegated to existing infrastructure (Iroh, or
  Tailscale/Headscale). A relay that only forwards ciphertext and holds
  no ledger is not a central database.
- Safety: hop limits, per-peer rate limits, and a human approval gate are
  required, because agent-to-agent requests can loop or flood.

## MVP

1. Two VMs connected over Tailscale (NAT traversal deferred).
2. A small daemon holding a signed append-only log in SQLite, exchanging
   diffs over `/sync?since=`.
3. A CLI (`ask / ack / done / ls`) plus an MCP wrapper so coding agents
   can report state.
4. Validation: a chained request (A -> B -> C) with one node taken
   offline mid-chain; after it returns, both sides' `ls` must agree.

## Tech stack (MVP)

- Language: Rust (single static binary; P2P, crypto, and MCP libraries
  are all available)
- Crypto: Ed25519 signatures, BLAKE3 hash chain; node ID = public key
- Storage: SQLite (rusqlite), append-only tables plus a summary view
- Sync: iroh (QUIC) diff sync by per-author sequence numbers; no CRDT
- NAT traversal: iroh hole punching, relay as fallback. A relay only
  forwards encrypted traffic, holds no ledger, can be self-hosted, and
  can be disabled — it is not a central server.
- Pairing: invite ticket (QR or short code) with mutual explicit approval
- CLI: clap, with `--json` output
- MCP: official Rust SDK (rmcp) over stdio
- Distribution: cargo-dist (GitHub Releases binaries, Homebrew,
  `cargo install`)

## Status

Early dogfooding. The first slice works on a single machine:

- `ptl init / id` — Ed25519 identity (node ID = public key). The key is
  stored in `<data-dir>/node.key` with mode 0600 (data dir 0700); a key
  file readable by group/others is refused.
- `ptl pair <node-id> [--name N]` / `ptl peers` — explicit allowlist.
  Entries from unpaired authors are never imported.
- `ptl ask <peer> "<title>" [--ttl 7d]` — records a request in your own
  log. Nothing is executed, on either side.
- `ptl ack <task>` / `ptl done <task>` — only the assignee can change a
  task's state (task IDs accept a unique prefix).
- `ptl ls [--to-me] [--from-me]` — task view plus "last synced".
  Peer-supplied text is shown under `untrusted` in `--json` output and
  stripped of control characters in table output.
- `ptl sync --from-dir <other-node-dir>` — pulls only the missing suffix
  of each paired author's log, verifying signature, BLAKE3 hash chain,
  sequence continuity and nonce uniqueness. Re-imports are idempotent;
  forks, gaps, tampered and replayed entries are rejected.

Every command takes `--data-dir` (or `PTL_DATA_DIR`) and `--json`.
Network transport (iroh), MCP, scopes, revocation, budgets and rate
limits are not implemented yet.

### Dogfooding: two nodes on one machine

```sh
cargo build
PTL=./target/debug/ptl
A=/tmp/ptl-dogfood/alice; B=/tmp/ptl-dogfood/bob

$PTL --data-dir $A init
$PTL --data-dir $B init

# Pair explicitly on both sides (each side adds the other's node ID).
$PTL --data-dir $A pair "$($PTL --data-dir $B id)" --name bob
$PTL --data-dir $B pair "$($PTL --data-dir $A id)" --name alice

$PTL --data-dir $A ask bob "Review the dogfood notes"   # prints the task ID
$PTL --data-dir $B sync --from-dir $A                  # bob pulls alice's log
$PTL --data-dir $B ack <task-id-prefix>
$PTL --data-dir $A sync --from-dir $B
$PTL --data-dir $B done <task-id-prefix>
$PTL --data-dir $A sync --from-dir $B

$PTL --data-dir $A ls
$PTL --data-dir $B ls        # same task, same state
```

`scripts/dogfood.sh [base-dir]` runs the same flow and checks that both
nodes' `ls --json` agree. `cargo test` covers the same scenario plus
rejection of unpaired, tampered, forked and replayed entries.

### Layout

- `src/identity.rs` — keys, signing, key-file permissions
- `src/entry.rs` — signed entry format and schema/size checks
- `src/store.rs` — SQLite append-only log (UPDATE/DELETE blocked by
  triggers), peers, sync bookkeeping
- `src/ledger.rs` — deterministic task view; `ask` / `ack` / `done`
- `src/sync.rs` — transport-independent diff sync (`LogSource` trait);
  `DirSource` reads another node's `ledger.db` read-only. A future iroh
  transport implements `LogSource`.

Entry format: `{ "body": "<signed JSON text>", "sig": "<hex>" }`. The
body carries `schema_version, author, seq, prev_hash, kind, task_id,
from, to, state, title?, nonce, created_at, expires_at`; `from` / `to`
are always the task's requester and assignee. The body is stored and
forwarded byte-for-byte, so unknown fields are preserved. `task_id` is
derived from the requester's key and nonce, so a peer cannot mint a task
that collides with someone else's.

## License

MIT
