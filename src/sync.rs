//! Diff sync by per-author sequence numbers, independent of transport.
//!
//! A [`LogSource`] is anything that can answer "which log positions do you
//! hold?" and "give me author X's entries after seq N". [`pull`] asks only
//! for what we are missing and runs every entry through full verification
//! (allowlist, schema, signature, seq continuity, hash chain, nonce reuse).
//! The source itself is untrusted: it may be a stale, buggy or hostile peer.
//!
//! This release ships [`DirSource`] (another node's data directory on the
//! same machine, for dogfooding). An iroh/QUIC transport only needs to
//! implement `LogSource` on top of a request/response stream.

use crate::entry::{self, SignedEntry};
use crate::store::{Ingest, Store};
use anyhow::Result;
use serde::Serialize;
use std::path::{Path, PathBuf};

pub const BATCH: usize = 256;

pub trait LogSource {
    /// Human-readable label recorded as the sync source.
    fn label(&self) -> String;
    /// `(author, highest seq held)` for each author the source holds.
    fn heads(&mut self) -> Result<Vec<(String, u64)>>;
    /// Up to `limit` entries by `author` with seq > `after`, in seq order.
    fn entries_after(&mut self, author: &str, after: u64, limit: usize)
    -> Result<Vec<SignedEntry>>;
}

/// Reads another node's `ledger.db` read-only. The peer's key file is never
/// opened.
pub struct DirSource {
    path: PathBuf,
    store: Store,
}

impl DirSource {
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            store: Store::open_read_only(path)?,
        })
    }
}

impl LogSource for DirSource {
    fn label(&self) -> String {
        format!("dir:{}", self.path.display())
    }
    fn heads(&mut self) -> Result<Vec<(String, u64)>> {
        self.store.heads()
    }
    fn entries_after(
        &mut self,
        author: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<SignedEntry>> {
        self.store.entries_after(author, after, limit)
    }
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct SyncReport {
    pub source: String,
    pub imported: u64,
    pub duplicates: u64,
    pub authors: Vec<AuthorReport>,
    pub rejected: Vec<Rejection>,
    /// Authors present at the source that are not on our allowlist; none
    /// of their entries were looked at.
    pub skipped_unpaired: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuthorReport {
    pub author: String,
    pub imported: u64,
    pub head: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Rejection {
    pub author: String,
    pub seq: Option<u64>,
    pub reason: String,
}

/// Pull everything we are missing from `source` into `local`.
///
/// Entries are accepted only from our own node ID and paired peers. For
/// each author, import stops at the first invalid entry, because nothing
/// after a broken link can be verified.
pub fn pull(
    local: &mut Store,
    me: &str,
    source: &mut dyn LogSource,
    now: u64,
) -> Result<SyncReport> {
    let mut report = SyncReport {
        source: source.label(),
        ..Default::default()
    };
    for (author, remote_head) in source.heads()? {
        if author != me && !local.is_peer(&author)? {
            report.skipped_unpaired.push(author);
            continue;
        }
        let mut have = local.head(&author)?.map(|(s, _)| s).unwrap_or(0);
        let mut imported = 0;
        'author: while have < remote_head {
            let batch = source.entries_after(&author, have, BATCH)?;
            if batch.is_empty() {
                break;
            }
            let mut progressed = false;
            for signed in &batch {
                match accept(local, me, &author, signed) {
                    Ok(Ingest::Appended) => {
                        imported += 1;
                        progressed = true;
                    }
                    Ok(Ingest::Duplicate) => report.duplicates += 1,
                    Err(e) => {
                        report.rejected.push(Rejection {
                            author: author.clone(),
                            seq: claimed_seq(signed),
                            reason: format!("{e:#}"),
                        });
                        break 'author;
                    }
                }
            }
            if !progressed {
                break; // source keeps sending what we already have
            }
            have = local.head(&author)?.map(|(s, _)| s).unwrap_or(0);
        }
        report.imported += imported;
        report.authors.push(AuthorReport {
            author: author.clone(),
            imported,
            head: local.head(&author)?.map(|(s, _)| s).unwrap_or(0),
        });
    }
    local.record_sync(&report.source, now)?;
    Ok(report)
}

/// Offer one entry from the source for `expected_author`'s log.
pub fn accept(
    local: &mut Store,
    me: &str,
    expected_author: &str,
    signed: &SignedEntry,
) -> Result<Ingest> {
    let v = entry::verify_entry(signed)?;
    if v.body.author != expected_author {
        anyhow::bail!("source sent an entry by a different author");
    }
    if v.body.author != me && !local.is_peer(&v.body.author)? {
        anyhow::bail!("author is not a paired peer");
    }
    local.ingest(signed)
}

fn claimed_seq(signed: &SignedEntry) -> Option<u64> {
    if signed.body.len() > entry::MAX_BODY_BYTES {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(&signed.body)
        .ok()?
        .get("seq")?
        .as_u64()
}
