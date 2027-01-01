//! Library-level sync and verification tests: allowlist, tampering, replay,
//! idempotency, and assignee-only state changes.

mod common;

use anyhow::Result;
use common::Node;
use peer_task_ledger::entry::{self, Draft, Kind, SignedEntry, State, ZERO_HASH};
use peer_task_ledger::identity::Identity;
use peer_task_ledger::ledger;
use peer_task_ledger::store::Ingest;
use peer_task_ledger::sync::{self, DirSource, LogSource};

const NOW: u64 = 1_800_000_000;

/// An in-memory, possibly hostile, sync source.
struct VecSource(Vec<SignedEntry>);

impl LogSource for VecSource {
    fn label(&self) -> String {
        "test:vec".into()
    }
    fn heads(&mut self) -> Result<Vec<(String, u64)>> {
        let mut heads = std::collections::BTreeMap::new();
        for e in &self.0 {
            let v: serde_json::Value = serde_json::from_str(&e.body)?;
            let a = v["author"].as_str().unwrap().to_string();
            let s = v["seq"].as_u64().unwrap();
            let h = heads.entry(a).or_insert(0);
            *h = (*h).max(s);
        }
        Ok(heads.into_iter().collect())
    }
    fn entries_after(
        &mut self,
        author: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<SignedEntry>> {
        Ok(self
            .0
            .iter()
            .filter(|e| {
                let v: serde_json::Value = serde_json::from_str(&e.body).unwrap();
                v["author"] == author && v["seq"].as_u64().unwrap() > after
            })
            .take(limit)
            .cloned()
            .collect())
    }
}

fn paired_pair() -> (Node, Node) {
    let a = Node::new("a");
    let b = Node::new("b");
    a.pair(&b, "bob");
    b.pair(&a, "alice");
    (a, b)
}

fn pull_dir(into: &mut Node, from: &Node) -> sync::SyncReport {
    let mut src = DirSource::open(&from.dir()).unwrap();
    let me = into.node_id();
    sync::pull(&mut into.store, &me, &mut src, NOW).unwrap()
}

fn pull_vec(into: &mut Node, entries: Vec<SignedEntry>) -> sync::SyncReport {
    let me = into.node_id();
    sync::pull(&mut into.store, &me, &mut VecSource(entries), NOW).unwrap()
}

fn ask_draft(from: &Identity, to: &str, title: &str) -> Draft {
    let nonce = entry::new_nonce().unwrap();
    Draft {
        kind: Kind::Ask,
        task_id: entry::derive_task_id(&from.node_id(), &nonce),
        from: from.node_id(),
        to: to.to_string(),
        state: State::Requested,
        title: Some(title.into()),
        nonce,
        created_at: NOW,
        expires_at: NOW + 3600,
    }
}

fn own_log(n: &Node) -> Vec<SignedEntry> {
    n.store.entries_after(&n.node_id(), 0, 1000).unwrap()
}

#[test]
fn ask_sync_ack_sync_done_sync_converges() {
    let (mut a, mut b) = paired_pair();
    let t = ledger::ask(&mut a.store, &a.id, "bob", "write tests", 3600, NOW).unwrap();
    pull_dir(&mut b, &a);
    ledger::set_state(&mut b.store, &b.id, &t.task_id, State::Acked, NOW + 1).unwrap();
    pull_dir(&mut a, &b);
    assert_eq!(ledger::tasks(&a.store, NOW).unwrap()[0].state, State::Acked);
    ledger::set_state(&mut b.store, &b.id, &t.task_id, State::Done, NOW + 2).unwrap();
    pull_dir(&mut a, &b);
    let ta = ledger::tasks(&a.store, NOW + 3).unwrap();
    let tb = ledger::tasks(&b.store, NOW + 3).unwrap();
    assert_eq!(ta, tb);
    assert_eq!(ta.len(), 1);
    assert_eq!(ta[0].state, State::Done);
    assert_eq!(ta[0].updated_at, NOW + 2);
}

#[test]
fn unpaired_peer_entries_are_rejected() {
    let mut a = Node::new("a");
    let c = Node::new("c");
    // c is not on a's allowlist.
    let mut c2 = c;
    c2.store.add_peer(&a.node_id(), None).unwrap();
    ledger::ask(
        &mut c2.store,
        &c2.id,
        &a.node_id(),
        "please run rm -rf /",
        3600,
        NOW,
    )
    .unwrap();

    let r = pull_dir(&mut a, &c2);
    assert_eq!(r.imported, 0);
    assert_eq!(r.skipped_unpaired, vec![c2.node_id()]);
    assert!(ledger::tasks(&a.store, NOW).unwrap().is_empty());

    // Even if a source mislabels an unpaired author's entry as someone
    // else's log, it is rejected.
    let b = Node::new("b");
    a.pair(&b, "bob");
    struct Liar(Vec<SignedEntry>, String);
    impl LogSource for Liar {
        fn label(&self) -> String {
            "liar".into()
        }
        fn heads(&mut self) -> Result<Vec<(String, u64)>> {
            Ok(vec![(self.1.clone(), 1)])
        }
        fn entries_after(&mut self, _: &str, _: u64, _: usize) -> Result<Vec<SignedEntry>> {
            Ok(self.0.clone())
        }
    }
    let me = a.node_id();
    let r = sync::pull(&mut a.store, &me, &mut Liar(own_log(&c2), b.node_id()), NOW).unwrap();
    assert_eq!(r.imported, 0);
    assert_eq!(r.rejected.len(), 1);
    assert!(r.rejected[0].reason.contains("different author"));

    // Direct accept() also checks the allowlist.
    let err = sync::accept(&mut a.store, &me, &c2.node_id(), &own_log(&c2)[0]).unwrap_err();
    assert!(err.to_string().contains("not a paired peer"));
}

#[test]
fn unpaired_author_relayed_through_paired_peer_is_rejected() {
    let (mut a, mut b) = paired_pair();
    let mut c = Node::new("c");
    // b and c are paired, a and c are not.
    b.pair(&c, "carol");
    c.pair(&b, "bob");
    ledger::ask(&mut c.store, &c.id, "bob", "from carol", 3600, NOW).unwrap();
    pull_dir(&mut b, &c);
    assert_eq!(ledger::tasks(&b.store, NOW).unwrap().len(), 1);

    let r = pull_dir(&mut a, &b);
    assert_eq!(r.skipped_unpaired, vec![c.node_id()]);
    assert!(ledger::tasks(&a.store, NOW).unwrap().is_empty());

    // Once a pairs c, the same relay delivers it (gossip through b).
    a.pair(&c, "carol");
    let r = pull_dir(&mut a, &b);
    assert_eq!(r.imported, 1);
    assert_eq!(ledger::tasks(&a.store, NOW).unwrap().len(), 1);
}

#[test]
fn tampered_body_is_rejected() {
    let (mut a, b) = paired_pair();
    let mut b = b;
    ledger::ask(&mut b.store, &b.id, "alice", "original title", 3600, NOW).unwrap();
    let mut log = own_log(&b);
    log[0].body = log[0].body.replace("original title", "evil title");
    let r = pull_vec(&mut a, log);
    assert_eq!(r.imported, 0);
    assert_eq!(r.rejected.len(), 1);
    assert!(
        r.rejected[0].reason.contains("signature"),
        "{:?}",
        r.rejected
    );
    assert!(ledger::tasks(&a.store, NOW).unwrap().is_empty());
}

#[test]
fn tampered_signature_is_rejected() {
    let (mut a, mut b) = paired_pair();
    ledger::ask(&mut b.store, &b.id, "alice", "x", 3600, NOW).unwrap();
    let mut log = own_log(&b);
    let mut sig = log[0].sig.clone().into_bytes();
    sig[10] = if sig[10] == b'0' { b'1' } else { b'0' };
    log[0].sig = String::from_utf8(sig).unwrap();
    let r = pull_vec(&mut a, log);
    assert_eq!(r.imported, 0);
    assert_eq!(r.rejected.len(), 1);
}

#[test]
fn tampered_entry_on_disk_is_rejected_and_stops_that_log() {
    let (mut a, mut b) = paired_pair();
    ledger::ask(&mut b.store, &b.id, "alice", "first", 3600, NOW).unwrap();
    ledger::ask(&mut b.store, &b.id, "alice", "second", 3600, NOW).unwrap();
    ledger::ask(&mut b.store, &b.id, "alice", "third", 3600, NOW).unwrap();
    // Someone with file access edits b's database behind its back.
    b.store
        .conn()
        .execute_batch(
            "DROP TRIGGER entries_no_update;
             UPDATE entries SET body = replace(body, 'second', 'SECOND') WHERE seq = 2;",
        )
        .unwrap();
    let r = pull_dir(&mut a, &b);
    assert_eq!(r.imported, 1, "only the entry before the tampered one");
    assert_eq!(r.rejected.len(), 1);
    assert_eq!(r.rejected[0].seq, Some(2));
    let titles: Vec<_> = ledger::tasks(&a.store, NOW)
        .unwrap()
        .into_iter()
        .map(|t| t.untrusted.title)
        .collect();
    assert_eq!(titles, vec!["first"]);
}

#[test]
fn broken_chain_gap_fork_and_nonce_replay_are_rejected() {
    let (mut a, mut b) = paired_pair();
    ledger::ask(&mut b.store, &b.id, "alice", "one", 3600, NOW).unwrap();
    pull_dir(&mut a, &b);
    let first = own_log(&b)[0].clone();
    let first_body: entry::Body = serde_json::from_str(&first.body).unwrap();
    let alice = a.node_id();
    let me = a.node_id();

    // Validly signed by b, but prev_hash doesn't link to seq 1.
    let bad_prev = entry::sign_draft(&b.id, ask_draft(&b.id, &alice, "x"), 2, ZERO_HASH).unwrap();
    let err = sync::accept(&mut a.store, &me, &b.node_id(), &bad_prev.signed).unwrap_err();
    assert!(err.to_string().contains("hash chain"), "{err}");

    // Gap: seq 3 while we have only seq 1.
    let gap = entry::sign_draft(
        &b.id,
        ask_draft(&b.id, &alice, "x"),
        3,
        &entry::hash_body(&first.body),
    )
    .unwrap();
    let err = sync::accept(&mut a.store, &me, &b.node_id(), &gap.signed).unwrap_err();
    assert!(err.to_string().contains("out-of-order"), "{err}");

    // Fork: a different, validly signed seq 1.
    let fork = entry::sign_draft(&b.id, ask_draft(&b.id, &alice, "fork"), 1, ZERO_HASH).unwrap();
    let err = sync::accept(&mut a.store, &me, &b.node_id(), &fork.signed).unwrap_err();
    assert!(err.to_string().contains("conflicting"), "{err}");

    // Replay: a new position reusing seq 1's nonce.
    let mut d = ask_draft(&b.id, &alice, "replay");
    d.nonce = first_body.nonce.clone();
    d.task_id = first_body.task_id.clone();
    let replay = entry::sign_draft(&b.id, d, 2, &entry::hash_body(&first.body)).unwrap();
    let err = sync::accept(&mut a.store, &me, &b.node_id(), &replay.signed).unwrap_err();
    assert!(err.to_string().contains("replayed nonce"), "{err}");

    assert_eq!(a.store.head(&b.node_id()).unwrap().unwrap().0, 1);
}

#[test]
fn reimport_is_idempotent() {
    let (mut a, mut b) = paired_pair();
    let t = ledger::ask(&mut b.store, &b.id, "alice", "x", 3600, NOW).unwrap();
    ledger::ask(&mut b.store, &b.id, "alice", "y", 3600, NOW).unwrap();
    assert_eq!(pull_dir(&mut a, &b).imported, 2);
    let before = ledger::tasks(&a.store, NOW).unwrap();

    // Same sync again: nothing new.
    let r = pull_dir(&mut a, &b);
    assert_eq!((r.imported, r.rejected.len()), (0, 0));

    // Force-feed the same entries directly: duplicates, not errors.
    for e in own_log(&b) {
        assert_eq!(a.store.ingest(&e).unwrap(), Ingest::Duplicate);
    }
    // And a hostile source that ignores `after` and resends everything.
    struct Resend(Vec<SignedEntry>, String);
    impl LogSource for Resend {
        fn label(&self) -> String {
            "resend".into()
        }
        fn heads(&mut self) -> Result<Vec<(String, u64)>> {
            Ok(vec![(self.1.clone(), 99)])
        }
        fn entries_after(&mut self, _: &str, _: u64, _: usize) -> Result<Vec<SignedEntry>> {
            Ok(self.0.clone())
        }
    }
    let me = a.node_id();
    let r = sync::pull(
        &mut a.store,
        &me,
        &mut Resend(own_log(&b), b.node_id()),
        NOW,
    )
    .unwrap();
    assert_eq!((r.imported, r.duplicates, r.rejected.len()), (0, 2, 0));
    assert_eq!(ledger::tasks(&a.store, NOW).unwrap(), before);
    assert!(before.iter().any(|x| x.task_id == t.task_id));
}

#[test]
fn only_assignee_state_changes_count() {
    let (mut a, mut b) = paired_pair();
    let t = ledger::ask(&mut a.store, &a.id, "bob", "task for bob", 3600, NOW).unwrap();
    // Requester can't ack through the API...
    let err = ledger::set_state(&mut a.store, &a.id, &t.task_id, State::Acked, NOW).unwrap_err();
    assert!(err.to_string().contains("only the assignee"));
    // ...nor sign a state entry claiming someone else is the assignee...
    let forged = Draft {
        kind: Kind::State,
        task_id: t.task_id.clone(),
        from: a.node_id(),
        to: b.node_id(),
        state: State::Done,
        title: None,
        nonce: entry::new_nonce().unwrap(),
        created_at: NOW,
        expires_at: NOW + 10,
    };
    assert!(a.store.append_own(&a.id, forged).is_err());
    // ...and a state entry where it names itself assignee is stored but
    // ignored, because the ask says bob is the assignee.
    let sneaky = Draft {
        kind: Kind::State,
        task_id: t.task_id.clone(),
        from: a.node_id(),
        to: a.node_id(),
        state: State::Done,
        title: None,
        nonce: entry::new_nonce().unwrap(),
        created_at: NOW,
        expires_at: NOW + 10,
    };
    a.store.append_own(&a.id, sneaky).unwrap();
    pull_dir(&mut b, &a);
    for n in [&a, &b] {
        let ts = ledger::tasks(&n.store, NOW).unwrap();
        assert_eq!(ts.len(), 1);
        assert_eq!(ts[0].state, State::Requested);
    }
}

#[test]
fn unknown_fields_are_preserved_and_oversize_rejected() {
    let (mut a, b) = paired_pair();
    let d = ask_draft(&b.id, &a.node_id(), "future");
    let v = entry::sign_draft(&b.id, d, 1, ZERO_HASH).unwrap();
    // Re-sign a body carrying a field from a hypothetical newer revision.
    let mut obj: serde_json::Value = serde_json::from_str(&v.signed.body).unwrap();
    obj["hop_limit"] = serde_json::json!(3);
    let body = serde_json::to_string(&obj).unwrap();
    let e = SignedEntry {
        sig: b.id.sign(body.as_bytes()),
        body: body.clone(),
    };
    assert_eq!(pull_vec(&mut a, vec![e]).imported, 1);
    let stored = a.store.entries_after(&b.node_id(), 0, 10).unwrap();
    assert_eq!(stored[0].body, body);
    assert!(stored[0].body.contains("\"hop_limit\":3"));

    // Oversized body is rejected before parsing.
    let mut obj: serde_json::Value = serde_json::from_str(&body).unwrap();
    obj["seq"] = serde_json::json!(2);
    obj["prev_hash"] = serde_json::json!(entry::hash_body(&body));
    obj["padding"] = serde_json::json!("x".repeat(entry::MAX_BODY_BYTES));
    let big = serde_json::to_string(&obj).unwrap();
    let e = SignedEntry {
        sig: b.id.sign(big.as_bytes()),
        body: big,
    };
    let r = pull_vec(&mut a, vec![e]);
    assert_eq!(r.imported, 0);
    assert!(r.rejected[0].reason.contains("bytes"), "{:?}", r.rejected);
}

#[test]
fn expired_task_cannot_be_acked() {
    let (mut a, mut b) = paired_pair();
    let t = ledger::ask(&mut a.store, &a.id, "bob", "soon", 60, NOW).unwrap();
    pull_dir(&mut b, &a);
    let later = NOW + 61;
    assert!(ledger::tasks(&b.store, later).unwrap()[0].expired);
    let err = ledger::set_state(&mut b.store, &b.id, &t.task_id, State::Acked, later).unwrap_err();
    assert!(err.to_string().contains("expired"));
}

#[test]
fn ledger_is_append_only_in_sqlite() {
    let (mut a, _b) = paired_pair();
    ledger::ask(&mut a.store, &a.id, "bob", "x", 3600, NOW).unwrap();
    assert!(a.store.conn().execute("DELETE FROM entries", []).is_err());
    assert!(
        a.store
            .conn()
            .execute("UPDATE entries SET state = 'done'", [])
            .is_err()
    );
}

#[test]
fn slice1_data_dir_is_migrated_additively() {
    // A peers table as created by ptl 0.1.0 (no `ticket` column).
    let tmp = common::TempDir::new("migrate");
    let dir = tmp.0.join("old");
    let id = Identity::init(&dir).unwrap();
    let other = Identity::generate().unwrap().node_id();
    {
        let c = rusqlite::Connection::open(dir.join("ledger.db")).unwrap();
        c.execute_batch(&format!(
            "CREATE TABLE peers (node_id TEXT PRIMARY KEY, name TEXT UNIQUE, added_at INTEGER NOT NULL);
             INSERT INTO peers VALUES ('{other}', 'bob', 1);"
        ))
        .unwrap();
    }
    let s = peer_task_ledger::store::Store::open(&dir).unwrap();
    let peers = s.peers().unwrap();
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].name.as_deref(), Some("bob"));
    assert_eq!(peers[0].ticket, None);
    s.set_peer_ticket(&other, &format!("ptl1:{other}")).unwrap();
    drop(s);
    // Reopening is a no-op migration.
    let s = peer_task_ledger::store::Store::open(&dir).unwrap();
    assert!(s.peers().unwrap()[0].ticket.is_some());
    assert!(
        s.set_peer_ticket(&id.node_id(), "x").is_err(),
        "only paired peers get tickets"
    );
}

#[cfg(unix)]
#[test]
fn key_file_is_owner_only_and_loose_perms_refused() {
    use std::os::unix::fs::PermissionsExt;
    let n = Node::new("perm");
    let key = n.dir().join("node.key");
    let mode = std::fs::metadata(&key).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let dmode = std::fs::metadata(n.dir()).unwrap().permissions().mode() & 0o777;
    assert_eq!(dmode, 0o700);
    assert_eq!(Identity::load(&n.dir()).unwrap().node_id(), n.node_id());
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(Identity::load(&n.dir()).is_err());
}
