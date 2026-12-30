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

## Non-goals

- Making closed vendor apps display ledger state.
- Guaranteeing that a peer's reported state is truthful. The ledger
  proves attribution, not honesty.
