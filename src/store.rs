//! SQLite storage: an append-only table of signed entries, the peer
//! allowlist, and sync bookkeeping.
//!
//! Append-only is enforced in the database itself with triggers that abort
//! any UPDATE or DELETE on `entries`.

use crate::entry::{self, Draft, SignedEntry, VerifiedEntry, ZERO_HASH};
use crate::identity::{self, DB_FILE, Identity};
use crate::util::now_unix;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::path::Path;

pub struct Store {
    conn: Connection,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub node_id: String,
    pub name: Option<String>,
    pub added_at: u64,
    /// Last connection ticket received for this peer (`ptl1:...`), used by
    /// `ptl sync --peer`. Only addressing hints; never trusted for identity.
    pub ticket: Option<String>,
}

const PEER_COLS: &str = "node_id, name, added_at, ticket";

fn peer_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Peer> {
    Ok(Peer {
        node_id: r.get(0)?,
        name: r.get(1)?,
        added_at: r.get::<_, i64>(2)? as u64,
        ticket: r.get(3)?,
    })
}

/// Additive schema changes for data directories created by older versions.
fn migrate(conn: &Connection) -> Result<()> {
    let has_ticket = conn
        .prepare("SELECT 1 FROM pragma_table_info('peers') WHERE name = 'ticket'")?
        .exists([])?;
    if !has_ticket {
        conn.execute_batch("ALTER TABLE peers ADD COLUMN ticket TEXT")?;
    }
    Ok(())
}

/// Result of offering one entry to the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ingest {
    Appended,
    /// The exact same entry is already stored (idempotent re-import).
    Duplicate,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS entries (
    author      TEXT    NOT NULL,
    seq         INTEGER NOT NULL,
    hash        TEXT    NOT NULL UNIQUE,
    prev_hash   TEXT    NOT NULL,
    body        TEXT    NOT NULL,
    sig         TEXT    NOT NULL,
    kind        TEXT    NOT NULL,
    task_id     TEXT    NOT NULL,
    from_id     TEXT    NOT NULL,
    to_id       TEXT    NOT NULL,
    state       TEXT    NOT NULL,
    nonce       TEXT    NOT NULL,
    created_at  INTEGER NOT NULL,
    expires_at  INTEGER NOT NULL,
    received_at INTEGER NOT NULL,
    PRIMARY KEY (author, seq),
    UNIQUE (author, nonce)
);
CREATE INDEX IF NOT EXISTS entries_task ON entries(task_id);
CREATE TRIGGER IF NOT EXISTS entries_no_update BEFORE UPDATE ON entries
    BEGIN SELECT RAISE(ABORT, 'entries are append-only'); END;
CREATE TRIGGER IF NOT EXISTS entries_no_delete BEFORE DELETE ON entries
    BEGIN SELECT RAISE(ABORT, 'entries are append-only'); END;

CREATE TABLE IF NOT EXISTS peers (
    node_id  TEXT PRIMARY KEY,
    name     TEXT UNIQUE,
    added_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sync_log (
    source         TEXT PRIMARY KEY,
    last_synced_at INTEGER NOT NULL
);
"#;

impl Store {
    pub fn open(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join(DB_FILE);
        let conn =
            Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        // `ptl serve` reads while CLI commands write; wait instead of failing.
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        Ok(Self { conn })
    }

    /// Open another node's database strictly read-only (used by the
    /// directory sync source). Never touches that node's key file.
    pub fn open_read_only(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join(DB_FILE);
        if !path.exists() {
            bail!("no ledger at {}", path.display());
        }
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening {} read-only", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(Self { conn })
    }

    // ---- per-author logs -------------------------------------------------

    /// Highest seq and its hash for `author`, if any.
    pub fn head(&self, author: &str) -> Result<Option<(u64, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT seq, hash FROM entries WHERE author = ?1 ORDER BY seq DESC LIMIT 1",
                params![author],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?)),
            )
            .optional()?)
    }

    /// `(author, max seq)` for every author present.
    pub fn heads(&self) -> Result<Vec<(String, u64)>> {
        let mut st = self
            .conn
            .prepare("SELECT author, MAX(seq) FROM entries GROUP BY author ORDER BY author")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Entries by `author` with seq > `after`, in order, at most `limit`.
    pub fn entries_after(
        &self,
        author: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<SignedEntry>> {
        let mut st = self.conn.prepare(
            "SELECT body, sig FROM entries WHERE author = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
        )?;
        let rows = st.query_map(params![author, after as i64, limit as i64], |r| {
            Ok(SignedEntry {
                body: r.get(0)?,
                sig: r.get(1)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// All entries, ordered by (author, seq). Used to materialize tasks.
    pub fn all_entries(&self) -> Result<Vec<VerifiedEntry>> {
        let mut st = self
            .conn
            .prepare("SELECT body, sig, hash FROM entries ORDER BY author, seq")?;
        let rows = st.query_map([], |r| {
            Ok((
                SignedEntry {
                    body: r.get(0)?,
                    sig: r.get(1)?,
                },
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (signed, hash) = row?;
            let body: entry::Body = serde_json::from_str(&signed.body)?;
            out.push(VerifiedEntry { signed, body, hash });
        }
        Ok(out)
    }

    /// Sign and append a new entry to our own log.
    pub fn append_own(&mut self, id: &Identity, draft: Draft) -> Result<VerifiedEntry> {
        let tx = self.conn.transaction()?;
        let me = id.node_id();
        let (seq, prev) = match head_tx(&tx, &me)? {
            Some((s, h)) => (s + 1, h),
            None => (1, ZERO_HASH.to_string()),
        };
        let v = entry::sign_draft(id, draft, seq, &prev)?;
        insert_checked(&tx, &v)?;
        tx.commit()?;
        Ok(v)
    }

    /// Verify and store an entry received from elsewhere. The caller is
    /// responsible for the allowlist check (see `sync`).
    pub fn ingest(&mut self, signed: &SignedEntry) -> Result<Ingest> {
        let v = entry::verify_entry(signed)?;
        let tx = self.conn.transaction()?;
        // Same position already stored?
        let existing: Option<String> = tx
            .query_row(
                "SELECT hash FROM entries WHERE author = ?1 AND seq = ?2",
                params![v.body.author, v.body.seq as i64],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(h) = existing {
            if h == v.hash {
                return Ok(Ingest::Duplicate);
            }
            bail!(
                "conflicting entry for seq {} (author forked its log)",
                v.body.seq
            );
        }
        insert_checked(&tx, &v)?;
        tx.commit()?;
        Ok(Ingest::Appended)
    }

    // ---- peers -----------------------------------------------------------

    pub fn add_peer(&self, node_id: &str, name: Option<&str>) -> Result<()> {
        identity::parse_node_id(node_id)?;
        if let Some(n) = name {
            if let Some(other) = self.peer_by_name(n)? {
                if other.node_id != node_id {
                    bail!("name `{n}` is already used by another peer");
                }
            }
        }
        self.conn.execute(
            "INSERT INTO peers(node_id, name, added_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(node_id) DO UPDATE SET name = COALESCE(excluded.name, peers.name)",
            params![node_id, name, now_unix() as i64],
        )?;
        Ok(())
    }

    /// Remember how to reach an already paired peer.
    pub fn set_peer_ticket(&self, node_id: &str, ticket: &str) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE peers SET ticket = ?2 WHERE node_id = ?1",
            params![node_id, ticket],
        )?;
        if n == 0 {
            bail!("{node_id} is not a paired peer");
        }
        Ok(())
    }

    pub fn peers(&self) -> Result<Vec<Peer>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {PEER_COLS} FROM peers ORDER BY added_at, node_id"
        ))?;
        let rows = st.query_map([], peer_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn is_peer(&self, node_id: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM peers WHERE node_id = ?1",
                params![node_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    fn peer_by_name(&self, name: &str) -> Result<Option<Peer>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {PEER_COLS} FROM peers WHERE name = ?1"),
                params![name],
                peer_row,
            )
            .optional()?)
    }

    /// Resolve a peer by name, full node ID, or unique node-ID prefix.
    pub fn resolve_peer(&self, who: &str) -> Result<Peer> {
        if let Some(p) = self.peer_by_name(who)? {
            return Ok(p);
        }
        let matches: Vec<Peer> = self
            .peers()?
            .into_iter()
            .filter(|p| p.node_id.starts_with(who))
            .collect();
        match matches.len() {
            1 => Ok(matches.into_iter().next().unwrap()),
            0 => bail!("`{who}` is not a paired peer (use `ptl pair <node-id>` first)"),
            _ => bail!("`{who}` matches several peers; use more characters"),
        }
    }

    // ---- sync bookkeeping -------------------------------------------------

    pub fn record_sync(&self, source: &str, at: u64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO sync_log(source, last_synced_at) VALUES (?1, ?2)
             ON CONFLICT(source) DO UPDATE SET last_synced_at = excluded.last_synced_at",
            params![source, at as i64],
        )?;
        Ok(())
    }

    pub fn last_sync(&self) -> Result<Option<u64>> {
        Ok(self
            .conn
            .query_row("SELECT MAX(last_synced_at) FROM sync_log", [], |r| {
                r.get::<_, Option<i64>>(0)
            })?
            .map(|v| v as u64))
    }

    #[doc(hidden)]
    /// Test hook: raw connection access (e.g. to simulate on-disk tampering).
    pub fn conn(&self) -> &Connection {
        &self.conn
    }
}

fn head_tx(tx: &rusqlite::Transaction<'_>, author: &str) -> Result<Option<(u64, String)>> {
    Ok(tx
        .query_row(
            "SELECT seq, hash FROM entries WHERE author = ?1 ORDER BY seq DESC LIMIT 1",
            params![author],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?)),
        )
        .optional()?)
}

/// Enforce log continuity and nonce uniqueness, then insert.
fn insert_checked(tx: &rusqlite::Transaction<'_>, v: &VerifiedEntry) -> Result<()> {
    let b = &v.body;
    let (expected_seq, expected_prev) = match head_tx(tx, &b.author)? {
        Some((s, h)) => (s + 1, h),
        None => (1, ZERO_HASH.to_string()),
    };
    if b.seq != expected_seq {
        bail!(
            "out-of-order entry: expected seq {expected_seq}, got {}",
            b.seq
        );
    }
    if b.prev_hash != expected_prev {
        bail!("hash chain broken at seq {}", b.seq);
    }
    let nonce_seen = tx
        .query_row(
            "SELECT 1 FROM entries WHERE author = ?1 AND nonce = ?2",
            params![b.author, b.nonce],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if nonce_seen {
        bail!("replayed nonce");
    }
    tx.execute(
        "INSERT INTO entries(author, seq, hash, prev_hash, body, sig, kind, task_id, from_id, to_id,
                             state, nonce, created_at, expires_at, received_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            b.author,
            b.seq as i64,
            v.hash,
            b.prev_hash,
            v.signed.body,
            v.signed.sig,
            match b.kind {
                entry::Kind::Ask => "ask",
                entry::Kind::State => "state",
            },
            b.task_id,
            b.from,
            b.to,
            b.state.as_str(),
            b.nonce,
            b.created_at as i64,
            b.expires_at as i64,
            now_unix() as i64,
        ],
    )?;
    Ok(())
}
