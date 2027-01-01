//! Machine-to-machine sync over iroh, through the real `ptl` binary: each
//! node runs `ptl serve` as a separate process, and `ptl sync --peer` pulls
//! over QUIC on localhost. Relays are disabled so the test never leaves
//! the machine.

mod common;

use common::TempDir;
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// QUIC needs UDP. Some sandboxes refuse every `sendto` (EPERM), even on
/// loopback; there these tests cannot run. They then print SKIPPED and
/// pass, unless `PTL_REQUIRE_UDP=1` is set, which makes that a failure
/// (use it wherever the network tests are expected to really run).
fn udp_available() -> bool {
    let probe = || -> std::io::Result<bool> {
        let a = std::net::UdpSocket::bind("127.0.0.1:0")?;
        let b = std::net::UdpSocket::bind("127.0.0.1:0")?;
        b.send_to(b"ptl", a.local_addr()?)?;
        a.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut buf = [0u8; 3];
        Ok(a.recv_from(&mut buf).is_ok())
    };
    let ok = probe().unwrap_or(false);
    if !ok {
        assert!(
            std::env::var_os("PTL_REQUIRE_UDP").is_none(),
            "PTL_REQUIRE_UDP is set but loopback UDP is blocked in this environment"
        );
        eprintln!("SKIPPED: loopback UDP is blocked here; iroh/QUIC tests did not run");
    }
    ok
}

macro_rules! require_udp {
    () => {
        if !udp_available() {
            return;
        }
    };
}

fn cmd(dir: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_ptl"));
    c.arg("--data-dir")
        .arg(dir)
        .arg("--json")
        .env_remove("PTL_DATA_DIR")
        .env_remove("PTL_RELAY");
    c
}

fn ptl(dir: &Path, args: &[&str]) -> (bool, Value) {
    let out = cmd(dir).args(args).output().expect("run ptl");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let v: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!(
            "bad JSON from {args:?}: {e}: {stdout} / {}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.success(), v)
}

fn ok(dir: &Path, args: &[&str]) -> Value {
    let (success, v) = ptl(dir, args);
    assert!(success, "ptl {args:?} failed: {v}");
    v
}

fn tasks(dir: &Path) -> Value {
    ok(dir, &["ls"])["tasks"].clone()
}

fn sync_peer(dir: &Path, peer: &str) -> Value {
    ok(dir, &["sync", "--peer", peer, "--relay", "off"])
}

/// A `ptl serve` child process, killed on drop.
struct Server {
    child: Child,
    ticket: String,
}

impl Server {
    fn start(dir: &Path) -> Self {
        let mut child = cmd(dir)
            .args(["serve", "--bind", "127.0.0.1:0", "--relay", "off"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ptl serve");
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = BufReader::new(stdout).read_line(&mut line);
            let _ = tx.send(line);
        });
        let line = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("serve did not start");
        let v: Value = serde_json::from_str(line.trim())
            .unwrap_or_else(|e| panic!("bad serve output {line:?}: {e}"));
        let ticket = v["ticket"].as_str().unwrap().to_string();
        assert!(ticket.starts_with("ptl1:"), "{ticket}");
        assert!(
            ticket.contains("addr=127.0.0.1:"),
            "ticket has no loopback address: {ticket}"
        );
        Server { child, ticket }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn two_processes_ask_ack_done_converge_over_iroh() {
    require_udp!();
    let tmp = TempDir::new("net");
    let a = tmp.0.join("alice");
    let b = tmp.0.join("bob");
    let a_id = ok(&a, &["init"])["node_id"].as_str().unwrap().to_string();
    let b_id = ok(&b, &["init"])["node_id"].as_str().unwrap().to_string();

    let sa = Server::start(&a);
    let sb = Server::start(&b);
    // `ptl ticket` reprints what serve wrote.
    assert_eq!(ok(&a, &["ticket"])["ticket"], sa.ticket.as_str());

    // Pairing by ticket stores the node ID and the address.
    let p = ok(&a, &["pair", &sb.ticket, "--name", "bob"]);
    assert_eq!(p["paired"], b_id.as_str());
    ok(&b, &["pair", &sa.ticket, "--name", "alice"]);
    assert_eq!(ok(&a, &["peers"])["peers"][0]["ticket"], sb.ticket.as_str());

    let t = ok(&a, &["ask", "bob", "Review the iroh transport"]);
    let task_id = t["task_id"].as_str().unwrap().to_string();

    let r = sync_peer(&b, "alice");
    assert_eq!(r["imported"], 1, "{r}");
    assert_eq!(r["source"], format!("iroh:{a_id}"));
    assert_eq!(tasks(&a), tasks(&b));

    assert_eq!(ok(&b, &["ack", &task_id[..8]])["state"], "acked");
    let r = sync_peer(&a, "bob");
    assert_eq!(r["imported"], 1, "{r}");
    assert_eq!(tasks(&a), tasks(&b));
    assert_eq!(tasks(&a)[0]["state"], "acked");

    assert_eq!(ok(&b, &["done", &task_id])["state"], "done");
    sync_peer(&a, "bob");
    let la = tasks(&a);
    assert_eq!(la, tasks(&b));
    assert_eq!(la.as_array().unwrap().len(), 1);
    assert_eq!(la[0]["state"], "done");
    assert_eq!(la[0]["from"], a_id.as_str());
    assert_eq!(la[0]["to"], b_id.as_str());

    // Re-syncing both ways is a no-op.
    assert_eq!(sync_peer(&a, "bob")["imported"], 0);
    assert_eq!(sync_peer(&b, "alice")["imported"], 0);
    assert_eq!(tasks(&a), tasks(&b));
    assert!(ok(&a, &["ls"])["last_synced_at"].is_u64());
}

#[test]
fn unpaired_node_is_refused_by_serve() {
    require_udp!();
    let tmp = TempDir::new("net-refuse");
    let a = tmp.0.join("alice");
    let c = tmp.0.join("carol");
    ok(&a, &["init"]);
    let c_id = ok(&c, &["init"])["node_id"].as_str().unwrap().to_string();
    let sa = Server::start(&a);

    // Carol trusts alice, but alice never paired carol: refused.
    ok(&c, &["pair", &sa.ticket, "--name", "alice"]);
    let (success, v) = ptl(&c, &["sync", "--peer", "alice", "--relay", "off"]);
    assert!(!success, "unpaired node must be refused: {v}");
    let err = v["error"].as_str().unwrap();
    assert!(err.contains("not on its allowlist"), "{err}");
    assert_eq!(tasks(&c).as_array().unwrap().len(), 0);
    assert!(
        ok(&c, &["ls"])["last_synced_at"].is_null(),
        "a refused sync is not a sync"
    );

    // Once alice pairs carol, the running server accepts her (no restart).
    ok(&a, &["pair", &c_id, "--name", "carol"]);
    ok(&a, &["ask", "carol", "now you may sync"]);
    let r = sync_peer(&c, "alice");
    assert_eq!(r["imported"], 1, "{r}");
}

#[test]
fn ticket_with_someone_elses_node_id_fails_the_handshake() {
    require_udp!();
    let tmp = TempDir::new("net-impersonate");
    let a = tmp.0.join("alice");
    let b = tmp.0.join("bob");
    let c = tmp.0.join("carol");
    let a_id = ok(&a, &["init"])["node_id"].as_str().unwrap().to_string();
    let b_id = ok(&b, &["init"])["node_id"].as_str().unwrap().to_string();
    let c_id = ok(&c, &["init"])["node_id"].as_str().unwrap().to_string();
    let sa = Server::start(&a);
    ok(&a, &["pair", &c_id]);

    // A ticket claiming to be bob but pointing at alice's address: the
    // server cannot prove it holds bob's key, so nothing is accepted.
    let forged = sa.ticket.replace(&a_id, &b_id);
    ok(&c, &["pair", &forged, "--name", "bob"]);
    let (success, v) = ptl(&c, &["sync", "--peer", "bob", "--relay", "off"]);
    assert!(!success, "{v}");
    assert_eq!(tasks(&c).as_array().unwrap().len(), 0);
}

#[test]
fn sync_peer_without_saved_address_explains_what_to_do() {
    let tmp = TempDir::new("net-noaddr");
    let a = tmp.0.join("alice");
    let b = tmp.0.join("bob");
    ok(&a, &["init"]);
    let b_id = ok(&b, &["init"])["node_id"].as_str().unwrap().to_string();
    ok(&a, &["pair", &b_id, "--name", "bob"]);
    let (success, v) = ptl(&a, &["sync", "--peer", "bob", "--relay", "off"]);
    assert!(!success);
    assert!(
        v["error"].as_str().unwrap().contains("ptl pair <ticket>"),
        "{v}"
    );
    let (success, v) = ptl(&a, &["sync", "--peer", "nobody", "--relay", "off"]);
    assert!(!success);
    assert!(
        v["error"].as_str().unwrap().contains("not a paired peer"),
        "{v}"
    );
}
