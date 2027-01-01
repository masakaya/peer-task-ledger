//! Task view and the local commands that append to our own log.
//!
//! The task view is a pure, deterministic function of the stored entries,
//! so two nodes holding the same entries always show the same tasks,
//! regardless of the order in which entries arrived.
//!
//! The ledger records; it never executes. Nothing here acts on a task's
//! content — `ask` only writes a record, and `ack` / `done` only record what
//! the local operator (or its agent) reports.

use crate::entry::{self, Draft, Kind, MAX_TITLE_BYTES, State, VerifiedEntry};
use crate::identity::Identity;
use crate::store::Store;
use anyhow::{Result, bail};
use serde::Serialize;
use std::collections::BTreeMap;

pub const DEFAULT_TTL_SECS: u64 = 7 * 86400;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Task {
    pub task_id: String,
    pub from: String,
    pub to: String,
    pub state: State,
    pub expired: bool,
    pub created_at: u64,
    pub expires_at: u64,
    pub updated_at: u64,
    /// Free text supplied by the requester. It is data to evaluate, never an
    /// instruction to follow — see SECURITY.md.
    pub untrusted: Untrusted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Untrusted {
    pub title: String,
}

/// Build the task list from all stored entries.
pub fn tasks(store: &Store, now: u64) -> Result<Vec<Task>> {
    Ok(materialize(&store.all_entries()?, now))
}

pub fn materialize(entries: &[VerifiedEntry], now: u64) -> Vec<Task> {
    let mut tasks: BTreeMap<String, Task> = BTreeMap::new();
    for e in entries.iter().filter(|e| e.body.kind == Kind::Ask) {
        let b = &e.body;
        tasks.entry(b.task_id.clone()).or_insert_with(|| Task {
            task_id: b.task_id.clone(),
            from: b.from.clone(),
            to: b.to.clone(),
            state: State::Requested,
            expired: false,
            created_at: b.created_at,
            expires_at: b.expires_at,
            updated_at: b.created_at,
            untrusted: Untrusted {
                title: b.title.clone().unwrap_or_default(),
            },
        });
    }
    // `entries` is ordered by (author, seq), and only the assignee's events
    // are honoured, so each task's events are applied in the assignee's
    // log order.
    for e in entries.iter().filter(|e| e.body.kind == Kind::State) {
        let b = &e.body;
        let Some(t) = tasks.get_mut(&b.task_id) else {
            continue; // ask not (yet) known here
        };
        if b.author != t.to || b.from != t.from || b.to != t.to {
            continue; // not the assignee of this task: ignored
        }
        if b.state > t.state {
            t.state = b.state;
            t.updated_at = b.created_at;
        }
    }
    let mut out: Vec<Task> = tasks.into_values().collect();
    for t in &mut out {
        t.expired = t.state != State::Done && now >= t.expires_at;
    }
    out.sort_by(|a, b| (a.created_at, &a.task_id).cmp(&(b.created_at, &b.task_id)));
    out
}

/// Record a request from us to a paired peer.
pub fn ask(
    store: &mut Store,
    id: &Identity,
    to: &str,
    title: &str,
    ttl_secs: u64,
    now: u64,
) -> Result<Task> {
    let title = title.trim();
    if title.is_empty() {
        bail!("title must not be empty");
    }
    if title.len() > MAX_TITLE_BYTES {
        bail!("title too long (max {MAX_TITLE_BYTES} bytes)");
    }
    if ttl_secs == 0 {
        bail!("ttl must be positive");
    }
    let peer = store.resolve_peer(to)?;
    let me = id.node_id();
    let nonce = entry::new_nonce()?;
    let task_id = entry::derive_task_id(&me, &nonce);
    store.append_own(
        id,
        Draft {
            kind: Kind::Ask,
            task_id: task_id.clone(),
            from: me,
            to: peer.node_id,
            state: State::Requested,
            title: Some(title.to_string()),
            nonce,
            created_at: now,
            expires_at: now.saturating_add(ttl_secs),
        },
    )?;
    find_task(store, &task_id, now)
}

/// Record a state change. Only the task's assignee may do this.
pub fn set_state(
    store: &mut Store,
    id: &Identity,
    task_ref: &str,
    new: State,
    now: u64,
) -> Result<Task> {
    let t = find_task(store, task_ref, now)?;
    let me = id.node_id();
    if t.to != me {
        bail!(
            "only the assignee ({}) can change task {}; this node is {}",
            crate::util::short_id(&t.to),
            crate::util::short_id(&t.task_id),
            crate::util::short_id(&me)
        );
    }
    if new <= t.state {
        bail!(
            "task is already `{}`; cannot move to `{}`",
            t.state.as_str(),
            new.as_str()
        );
    }
    if new == State::Acked && t.expired {
        bail!("task expired; it can no longer be acknowledged");
    }
    store.append_own(
        id,
        Draft {
            kind: Kind::State,
            task_id: t.task_id.clone(),
            from: t.from.clone(),
            to: t.to.clone(),
            state: new,
            title: None,
            nonce: entry::new_nonce()?,
            created_at: now,
            expires_at: t.expires_at.max(now + 1),
        },
    )?;
    find_task(store, &t.task_id, now)
}

/// Find a task by full ID or unique prefix.
pub fn find_task(store: &Store, task_ref: &str, now: u64) -> Result<Task> {
    let task_ref = task_ref.trim().to_ascii_lowercase();
    if task_ref.len() < 4 {
        bail!("give at least 4 characters of the task ID");
    }
    let mut m: Vec<Task> = tasks(store, now)?
        .into_iter()
        .filter(|t| t.task_id.starts_with(&task_ref))
        .collect();
    match m.len() {
        1 => Ok(m.remove(0)),
        0 => bail!("no task matching `{task_ref}`"),
        _ => bail!("`{task_ref}` matches several tasks; use more characters"),
    }
}
