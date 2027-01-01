//! Ledger entries: the signed, hash-chained unit of every per-author log.
//!
//! An entry is transported and stored as `{ body, sig }` where `body` is the
//! exact JSON text that was signed. Verifiers never re-serialize the body, so
//! fields this version does not understand are preserved byte-for-byte.
//!
//! The entry hash is `BLAKE3(body)`; each entry's `prev_hash` is the hash of
//! the same author's previous entry (all zeros for `seq = 1`). Because
//! `author`, `seq`, `prev_hash` and `nonce` are all inside the signed body, an
//! old entry cannot be replayed at a new position.
//!
//! Entries are *records*. Nothing in this module (or anywhere in the ledger)
//! interprets the free text of an entry as an instruction.

use crate::identity::{self, Identity};
use crate::util::{hex_encode, is_lower_hex, random_bytes};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const SCHEMA_VERSION: u32 = 1;
/// Hard cap on the size of a signed body; larger entries are rejected
/// before parsing so sync cannot be used to bloat peers.
pub const MAX_BODY_BYTES: usize = 8 * 1024;
pub const MAX_TITLE_BYTES: usize = 1024;
pub const ZERO_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Requested,
    Acked,
    Done,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Requested => "requested",
            State::Acked => "acked",
            State::Done => "done",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A new task request, authored by the requester (`from`).
    Ask,
    /// A state change, authored by the assignee (`to`).
    State,
}

/// The signed body. `from` / `to` always name the task's requester and
/// assignee (not the sender/receiver of this particular event).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Body {
    pub schema_version: u32,
    pub author: String,
    pub seq: u64,
    pub prev_hash: String,
    pub kind: Kind,
    pub task_id: String,
    pub from: String,
    pub to: String,
    pub state: State,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub nonce: String,
    pub created_at: u64,
    pub expires_at: u64,
    /// Fields from newer schema revisions; kept, never dropped.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Wire/storage form of an entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedEntry {
    pub body: String,
    pub sig: String,
}

/// An entry whose size, schema and signature have been checked.
#[derive(Debug, Clone)]
pub struct VerifiedEntry {
    pub signed: SignedEntry,
    pub body: Body,
    pub hash: String,
}

pub fn hash_body(body: &str) -> String {
    hex_encode(blake3::hash(body.as_bytes()).as_bytes())
}

/// Task IDs are derived from the requester's key and the ask's nonce, so a
/// peer cannot mint an ask that collides with (hijacks) someone else's task.
pub fn derive_task_id(author: &str, nonce: &str) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"peer-task-ledger/task-id/v1\0");
    h.update(author.as_bytes());
    h.update(b"\0");
    h.update(nonce.as_bytes());
    hex_encode(&h.finalize().as_bytes()[..16])
}

pub fn new_nonce() -> Result<String> {
    Ok(hex_encode(&random_bytes::<16>()?))
}

/// Fields the caller chooses when appending an entry; the log position
/// (`seq`, `prev_hash`) is filled in by the store.
pub struct Draft {
    pub kind: Kind,
    pub task_id: String,
    pub from: String,
    pub to: String,
    pub state: State,
    pub title: Option<String>,
    pub nonce: String,
    pub created_at: u64,
    pub expires_at: u64,
}

pub fn sign_draft(id: &Identity, draft: Draft, seq: u64, prev_hash: &str) -> Result<VerifiedEntry> {
    let body = Body {
        schema_version: SCHEMA_VERSION,
        author: id.node_id(),
        seq,
        prev_hash: prev_hash.to_string(),
        kind: draft.kind,
        task_id: draft.task_id,
        from: draft.from,
        to: draft.to,
        state: draft.state,
        title: draft.title,
        nonce: draft.nonce,
        created_at: draft.created_at,
        expires_at: draft.expires_at,
        extra: Default::default(),
    };
    let text = serde_json::to_string(&body)?;
    let signed = SignedEntry {
        sig: id.sign(text.as_bytes()),
        body: text,
    };
    // Run our own entries through the same checks as peers' entries.
    verify_entry(&signed)
}

/// Check size, schema and signature of a single entry. Log-position checks
/// (seq continuity, prev_hash, nonce reuse) are done by the store, which
/// knows the author's current head.
pub fn verify_entry(signed: &SignedEntry) -> Result<VerifiedEntry> {
    if signed.body.len() > MAX_BODY_BYTES {
        bail!(
            "entry body is {} bytes (max {})",
            signed.body.len(),
            MAX_BODY_BYTES
        );
    }
    if !is_lower_hex(&signed.sig, 128) {
        bail!("malformed signature");
    }
    // Peek at the schema version first so we give a clear error for future
    // versions instead of a confusing field error.
    let raw: serde_json::Value =
        serde_json::from_str(&signed.body).context("entry body is not JSON")?;
    match raw.get("schema_version").and_then(|v| v.as_u64()) {
        Some(v) if v == SCHEMA_VERSION as u64 => {}
        Some(v) => bail!("unsupported schema_version {v}"),
        None => bail!("missing schema_version"),
    }
    let body: Body = serde_json::from_value(raw).context("entry body does not match schema")?;
    check_schema(&body)?;
    identity::verify(&body.author, signed.body.as_bytes(), &signed.sig)?;
    Ok(VerifiedEntry {
        hash: hash_body(&signed.body),
        body,
        signed: signed.clone(),
    })
}

fn check_schema(b: &Body) -> Result<()> {
    for (name, v) in [("author", &b.author), ("from", &b.from), ("to", &b.to)] {
        if !is_lower_hex(v, 64) {
            bail!("`{name}` is not a node ID");
        }
        identity::parse_node_id(v).with_context(|| format!("`{name}` is not a valid key"))?;
    }
    if b.seq == 0 {
        bail!("seq must start at 1");
    }
    // Stored as SQLite INTEGER (i64).
    if [b.seq, b.created_at, b.expires_at]
        .iter()
        .any(|&n| n > i64::MAX as u64)
    {
        bail!("numeric field out of range");
    }
    if !is_lower_hex(&b.prev_hash, 64) {
        bail!("malformed prev_hash");
    }
    if b.seq == 1 && b.prev_hash != ZERO_HASH {
        bail!("first entry must have a zero prev_hash");
    }
    if !is_lower_hex(&b.nonce, 32) {
        bail!("malformed nonce");
    }
    if !is_lower_hex(&b.task_id, 32) {
        bail!("malformed task_id");
    }
    if b.expires_at <= b.created_at {
        bail!("expires_at must be after created_at");
    }
    match b.kind {
        Kind::Ask => {
            if b.author != b.from {
                bail!("an ask must be authored by its requester");
            }
            if b.state != State::Requested {
                bail!("an ask must have state `requested`");
            }
            match &b.title {
                Some(t) if t.len() <= MAX_TITLE_BYTES => {}
                Some(_) => bail!("title too long (max {MAX_TITLE_BYTES} bytes)"),
                None => bail!("an ask needs a title"),
            }
            if b.task_id != derive_task_id(&b.author, &b.nonce) {
                bail!("task_id does not match author and nonce");
            }
        }
        Kind::State => {
            if b.author != b.to {
                bail!("only the assignee may change a task's state");
            }
            if b.state == State::Requested {
                bail!("a state change cannot go back to `requested`");
            }
            if b.title.is_some() {
                bail!("a state change carries no title");
            }
        }
    }
    Ok(())
}
