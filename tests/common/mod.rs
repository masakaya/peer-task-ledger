#![allow(dead_code)]

use peer_task_ledger::identity::Identity;
use peer_task_ledger::store::Store;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// A fresh, unique temp directory (`<tmp>/ptl-test-...`), removed on drop.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let p = std::env::temp_dir().join(format!(
            "ptl-test-{}-{}-{}-{}",
            std::process::id(),
            n,
            nanos,
            tag
        ));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct Node {
    pub tmp: TempDir,
    pub id: Identity,
    pub store: Store,
}

impl Node {
    pub fn new(tag: &str) -> Self {
        let tmp = TempDir::new(tag);
        let dir = tmp.0.join("node");
        let id = Identity::init(&dir).unwrap();
        let store = Store::open(&dir).unwrap();
        Node { tmp, id, store }
    }
    pub fn dir(&self) -> PathBuf {
        self.tmp.0.join("node")
    }
    pub fn node_id(&self) -> String {
        self.id.node_id()
    }
    pub fn pair(&self, other: &Node, name: &str) {
        self.store.add_peer(&other.node_id(), Some(name)).unwrap();
    }
}
