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
- Distribution: GitHub Releases binaries (cargo-dist-style archives with
  SHA-256 files and SLSA build provenance), `install.sh`, `cargo install`.
  Homebrew is planned.

## Status

Early dogfooding. Slice 1 (single machine) and slice 2 (machine-to-machine
sync over iroh) are implemented:

- `ptl init / id` — Ed25519 identity (node ID = public key). The key is
  stored in `<data-dir>/node.key` with mode 0600 (data dir 0700); a key
  file readable by group/others is refused.
- `ptl pair <ticket|node-id> [--name N]` / `ptl peers` — explicit
  allowlist. Entries from unpaired authors are never imported. Pairing
  with a ticket also saves the peer's address for `sync --peer`.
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
- `ptl serve [--bind 0.0.0.0:41720] [--relay default|off|<url>]` — serves
  this node's own log over iroh (QUIC) until Ctrl-C. Only connections
  whose authenticated node ID is paired are accepted; others are closed
  immediately (the allowlist is re-read per connection, so `ptl pair`
  takes effect without a restart). Prints and saves this node's ticket.
- `ptl ticket` — prints the ticket written by the last `ptl serve`.
- `ptl sync --peer <name|node-id>` — pulls the missing suffix of that
  peer's log over iroh, through exactly the same verification as
  `--from-dir`.

Every command takes `--data-dir` (or `PTL_DATA_DIR`) and `--json`.
MCP, scopes, revocation, budgets and rate limits are not implemented yet.

### Install

`install.sh` downloads the prebuilt `ptl` for Linux/macOS (x86_64,
aarch64) from GitHub Releases, checks its SHA-256, and installs it to
`~/.local/bin`. On a checksum mismatch it stops and installs nothing. If no
prebuilt binary is usable (other platform, no release, no network, binary
does not run) it builds from source with Cargo instead.

```sh
./install.sh --version v0.1.0          # a specific release (default: latest)
./install.sh --install-dir ~/bin       # or PTL_INSTALL_DIR
./install.sh --from-source             # always build with Cargo
./install.sh --verify-attestation      # also require `gh attestation verify`
```

Windows: download `peer-task-ledger-x86_64-pc-windows-msvc.zip` from the
Releases page. `ptl --version` shows the exact commit the binary was built
from. To check a release end to end (checksum, signed build provenance,
embedded commit, optionally a local rebuild):
`scripts/verify-release.sh [--rebuild] v0.1.0`.

### Releases

Versions and release notes come from commit messages, so commits on `main`
(PR titles, with squash merge) follow
[Conventional Commits](https://www.conventionalcommits.org/) — `feat:`,
`fix:`, `docs:`, `chore:` …; CI checks PR titles. release-please keeps a
"chore: release X.Y.Z" PR open; merging it tags the release, publishes the
notes from `CHANGELOG.md`, and `.github/workflows/release.yml` attaches
the binaries, `.sha256` files and provenance attestations.

### Sync between machines (iroh)

On each machine (the example uses `moka` and `kuro`):

```sh
curl -fsSL https://raw.githubusercontent.com/masakaya/peer-task-ledger/main/install.sh | sh
                                # or ./install.sh from a checkout
ptl init
ptl serve                       # leave running; prints `ticket: ptl1:...`
```

Exchange tickets over any channel you already trust (chat, email, paper).
A ticket is plain text: `ptl1:<node-id>?addr=<ip:port>&...&relay=<url>`.
It is addressing information, not a password — holding it does not let
anyone in — but check the node ID with its owner before pairing, because
pairing is what grants trust.

```sh
# on moka                              # on kuro
ptl pair 'ptl1:<kuro...>' --name kuro   ptl pair 'ptl1:<moka...>' --name moka
ptl ask kuro "Review the iroh notes"
                                        ptl sync --peer moka
                                        ptl ack <task-id-prefix>
ptl sync --peer kuro
                                        ptl done <task-id-prefix>
ptl sync --peer kuro
ptl ls                                  ptl ls      # same task, same state
```

`sync` pulls only; each side pulls from the other. Both sides must be
paired with each other: `serve` refuses a node it has not paired, and
`sync` only dials peers it has paired.

How the connection is made:

- The ledger key is also the iroh key, so the iroh endpoint ID *is* the
  node ID; the QUIC/TLS handshake proves the remote holds it. A ticket
  carrying someone else's node ID fails the handshake.
- iroh tries the direct addresses in the ticket and hole punching first.
  If no direct path works, encrypted packets go through a relay. By
  default these are iroh's public relays (n0); `--relay <url>` uses a
  self-hosted `iroh-relay`, and `--relay off` disables relaying entirely
  (then the peers need a direct path, e.g. same LAN, VPN/Tailscale, or a
  forwarded UDP port). A relay sees only ciphertext and which node IDs
  are talking, holds no ledger, and is not needed for the ledger to
  work — so it is not a central server.
- No address publishing: pkarr/DNS discovery is not enabled, and there
  is no DHT. Addresses travel only inside tickets you hand out. If a
  peer's address changes, get a fresh ticket and run `ptl pair` again.
- `serve` listens on UDP port 41720 by default (`--bind` to change), so
  tickets stay valid across restarts. Firewalls must allow it for direct
  connections.
- `PTL_RELAY` sets the `--relay` default. `--log iroh=debug` prints
  transport diagnostics to stderr.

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

`tests/net.rs` runs the iroh flow with two `ptl serve` processes on
localhost (`--relay off`): ask -> sync -> ack -> sync -> done -> sync with
matching `ls`, refusal of an unpaired node, and a forged ticket. In
sandboxes that block UDP these tests print `SKIPPED` and pass; set
`PTL_REQUIRE_UDP=1` to make that a failure.

### Layout

- `src/identity.rs` — keys, signing, key-file permissions
- `src/entry.rs` — signed entry format and schema/size checks
- `src/store.rs` — SQLite append-only log (UPDATE/DELETE blocked by
  triggers), peers, sync bookkeeping
- `src/ledger.rs` — deterministic task view; `ask` / `ack` / `done`
- `src/sync.rs` — transport-independent diff sync (`LogSource` trait);
  `DirSource` reads another node's `ledger.db` read-only.
- `src/net.rs` — iroh transport: `serve` (allowlist-gated server),
  `IrohSource` (a `LogSource` over QUIC), tickets, relay modes. Uses
  iroh 1.7.0, pinned exactly (`=1.7.0`).

Entry format: `{ "body": "<signed JSON text>", "sig": "<hex>" }`. The
body carries `schema_version, author, seq, prev_hash, kind, task_id,
from, to, state, title?, nonce, created_at, expires_at`; `from` / `to`
are always the task's requester and assignee. The body is stored and
forwarded byte-for-byte, so unknown fields are preserved. `task_id` is
derived from the requester's key and nonce, so a peer cannot mint a task
that collides with someone else's.

## License

MIT
