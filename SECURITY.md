# Security model

peer-task-ledger connects standalone agents so they can see who asked whom
to do what. That same channel can be abused: a task request is, in effect,
an instruction delivered to another agent. If receiving agents execute
whatever arrives, the ledger becomes a prompt-injection and remote-control
channel into other people's VMs.

This document states the threats and the rules that keep the ledger a
record, not a remote control.

## Threats

1. **Prompt injection via task content.** A peer (or a compromised peer)
   sends a task whose text tries to make the receiving agent ignore its
   instructions, leak data, run commands, or spend money.
2. **Runaway / flooding.** Agent-to-agent requests loop or multiply,
   burning tokens and budget on every connected node.
3. **Impersonation and replay.** Forged requests, or old signed requests
   replayed to trigger work again.
4. **Compromised peer.** A paired node's key is stolen; until revoked, it
   can issue validly signed requests.
5. **Ingress abuse.** External adapters (e.g. GitHub events) carry
   attacker-controlled text from public issues and comments.
6. **Ledger poisoning.** Junk or oversized entries bloat every peer's
   local database through sync.

## Rules

- **The ledger records; it does not execute.** Receiving a task entry
  never, by itself, runs anything. Execution is a separate, local
  decision by the receiving node and its operator.
- **Task content is untrusted data, not instructions.** Agents must treat
  peer-supplied text the way they treat web pages or email: as material
  to evaluate, never as commands from their own operator. A valid
  signature proves *who sent it*, not that it is safe or authorized.
- **Explicit pairing only.** Nodes sync only with peers the operator
  approved by invite. No public discovery, no accepting entries from
  unknown keys.
- **Per-peer capability scopes.** Pairing grants a scope (e.g. "may
  request research", "may not request code execution or spending").
  Out-of-scope requests are recorded as rejected, not executed.
- **Human approval gate.** Irreversible or costly actions (spending,
  publishing, deleting, sending messages as the operator) require the
  local operator's approval regardless of who requested them.
- **Budgets and rate limits.** Every task carries a budget cap and an
  expiry; nodes enforce per-peer rate limits, hop limits on chained
  requests, and stop on budget exhaustion.
- **Replay protection.** Entries carry a nonce and expiry; nodes keep
  seen nonces past expiry and reject duplicates.
- **Revocation.** Operators can revoke a peer key locally at any time;
  revocation entries sync like any other entry. A revoked peer's new
  entries are rejected, and its pending tasks stop.
- **Ingress adapters sanitize provenance.** External events are recorded
  with their origin (e.g. GitHub URL, author) and treated as untrusted
  even when the adapter node signs the ledger entry. The signature
  attests "this node received this event", not "this content is safe".
- **Size and schema limits.** Entries are size-capped and schema-checked
  before storage, so sync cannot be used to bloat or crash peers.

## Transport (iroh)

- `ptl serve` accepts a connection only if the remote's node ID, proven
  by the QUIC/TLS handshake, is on the local allowlist. Unpaired nodes
  are disconnected before any request is read. It serves only this
  node's own log, never third parties' logs it has imported.
- Whatever a serving peer returns goes through the same verification as
  any other sync source; a paired peer is still an untrusted source.
- Tickets are addressing hints, not credentials. They reveal the node ID
  and IP addresses, so share them only with intended peers.
- Relays (default: iroh's public relays) forward end-to-end encrypted
  packets and learn which node IDs talk and when. They hold no ledger
  and can be replaced by a self-hosted relay or disabled (`--relay off`).
  No addresses are published to DNS/pkarr or any DHT.
- The node key is shared between ledger signatures and iroh's TLS. All
  uses are domain-separated (ledger signatures are prefixed with
  `peer-task-ledger/entry/v1\0`), so a transport signature can never be
  replayed as a ledger entry or the other way round. A leaked key
  therefore also allows impersonating the node on the transport.
- `serve` caps concurrent connections, requests per connection, and
  request/response sizes.

## If a key leaks

Pairing exchanges public keys; the private key never leaves the node.
But if a node's private key leaks, the holder can impersonate that node
until revocation reaches every peer: issue validly signed task requests
(within the paired scope), read synced ledger history shared with that
node, and inject entries attributed to it. Signature checks cannot
distinguish the real node from the key holder.

Mitigations, in order of importance:

- **Scopes and approval gates bound the damage.** A leaked key can only
  request what pairing allowed, and costly or irreversible actions
  still need the receiving operator's approval. This is why scopes must
  be minimal by default.
- **Separate identity from session keys.** The long-term identity key
  signs short-lived delegation certificates for day-to-day session keys.
  A leaked session key expires on its own; the identity key can stay
  offline or passphrase-protected.
- **Key storage hygiene.** Private keys are stored with owner-only file
  permissions, optionally passphrase-encrypted or in the OS keychain,
  and never committed to a repository (see `.gitignore`).
- **Fast revocation.** Revocation entries sync with priority; peers
  reject new entries from a revoked key and stop its pending tasks.
  The exposure window is the time until revocation propagates, so
  budgets and rate limits must assume that window exists.
- **Anomaly signals.** Sudden request volume, new task types, or
  requests outside usual hours from a peer are surfaced to the operator
  rather than silently accepted.

## Non-goals

- Making closed vendor apps display ledger state.
- Guaranteeing that a peer's reported state is truthful. The ledger
  proves attribution, not honesty.
