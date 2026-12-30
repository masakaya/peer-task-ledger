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

Design phase. Not yet usable.

## License

MIT
