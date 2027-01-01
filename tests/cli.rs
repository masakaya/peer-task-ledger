//! End-to-end through the real `ptl` binary: two nodes in separate data
//! directories on one machine.

mod common;

use common::TempDir;
use serde_json::Value;
use std::path::Path;
use std::process::Command;

fn ptl(dir: &Path, args: &[&str]) -> (bool, Value) {
    let out = Command::new(env!("CARGO_BIN_EXE_ptl"))
        .arg("--data-dir")
        .arg(dir)
        .arg("--json")
        .args(args)
        .env_remove("PTL_DATA_DIR")
        .output()
        .expect("run ptl");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let v: Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("bad JSON from {args:?}: {e}: {stdout}"));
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

#[test]
fn two_nodes_ask_ack_done_converge() {
    let tmp = TempDir::new("cli");
    let a = tmp.0.join("alice");
    let b = tmp.0.join("bob");
    let a_id = ok(&a, &["init"])["node_id"].as_str().unwrap().to_string();
    let b_id = ok(&b, &["init"])["node_id"].as_str().unwrap().to_string();
    assert_eq!(ok(&a, &["id"])["node_id"], a_id.as_str());

    ok(&a, &["pair", &b_id, "--name", "bob"]);
    ok(&b, &["pair", &a_id, "--name", "alice"]);

    // ask: recorded in alice's own log only.
    let t = ok(&a, &["ask", "bob", "Summarize the Q3 report"]);
    let task_id = t["task_id"].as_str().unwrap().to_string();
    assert_eq!(t["state"], "requested");
    assert_eq!(t["untrusted"]["title"], "Summarize the Q3 report");
    assert_eq!(tasks(&b).as_array().unwrap().len(), 0);

    // sync -> bob sees it.
    let r = ok(&b, &["sync", "--from-dir", a.to_str().unwrap()]);
    assert_eq!(r["imported"], 1);
    assert_eq!(tasks(&a), tasks(&b));

    // Only the assignee may change state.
    let (success, v) = ptl(&a, &["ack", &task_id]);
    assert!(!success);
    assert!(
        v["error"].as_str().unwrap().contains("only the assignee"),
        "{v}"
    );

    // ack (by prefix) -> sync back.
    let short = &task_id[..8];
    assert_eq!(ok(&b, &["ack", short])["state"], "acked");
    ok(&a, &["sync", "--from-dir", b.to_str().unwrap()]);
    assert_eq!(tasks(&a), tasks(&b));
    assert_eq!(tasks(&a)[0]["state"], "acked");

    // done -> sync back.
    assert_eq!(ok(&b, &["done", &task_id])["state"], "done");
    ok(&a, &["sync", "--from-dir", b.to_str().unwrap()]);
    let la = tasks(&a);
    assert_eq!(la, tasks(&b));
    assert_eq!(la.as_array().unwrap().len(), 1);
    assert_eq!(la[0]["state"], "done");
    assert_eq!(la[0]["from"], a_id.as_str());
    assert_eq!(la[0]["to"], b_id.as_str());

    // Cannot go backwards / repeat.
    let (success, _) = ptl(&b, &["ack", &task_id]);
    assert!(!success);

    // Re-syncing in both directions is a no-op.
    let r1 = ok(&a, &["sync", "--from-dir", b.to_str().unwrap()]);
    let r2 = ok(&b, &["sync", "--from-dir", a.to_str().unwrap()]);
    assert_eq!(r1["imported"], 0);
    assert_eq!(r2["imported"], 0);
    assert_eq!(tasks(&a), tasks(&b));

    // to-me / from-me filters.
    assert_eq!(
        ok(&b, &["ls", "--to-me"])["tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        ok(&b, &["ls", "--from-me"])["tasks"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert!(ok(&a, &["ls"])["last_synced_at"].is_u64());
}

#[test]
fn ask_requires_paired_peer_and_init_does_not_overwrite() {
    let tmp = TempDir::new("cli2");
    let a = tmp.0.join("a");
    ok(&a, &["init"]);
    let (success, _) = ptl(&a, &["init"]);
    assert!(!success, "init must not overwrite an existing identity");
    let (success, v) = ptl(&a, &["ask", "nobody", "hi"]);
    assert!(!success);
    assert!(
        v["error"].as_str().unwrap().contains("not a paired peer"),
        "{v}"
    );
}

fn ptl_stdout(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_ptl"))
        .args(args)
        .output()
        .expect("run ptl");
    assert!(out.status.success(), "ptl {args:?} failed");
    String::from_utf8(out.stdout).expect("utf-8")
}

#[test]
fn version_shows_package_version_and_commit() {
    let version = env!("CARGO_PKG_VERSION");
    // Commit as embedded by build.rs (full hash, `-dirty`, or `unknown`).
    let commit = env!("PTL_GIT_COMMIT");
    let (hash, dirty) = match commit.strip_suffix("-dirty") {
        Some(h) => (h, "-dirty"),
        None => (commit, ""),
    };
    assert!(
        hash == "unknown" || (hash.len() >= 7 && hash.chars().all(|c| c.is_ascii_hexdigit())),
        "unexpected commit {commit:?}"
    );
    let short: String = hash.chars().take(12).collect();

    // -V: one line, "ptl <version> (<short-commit>)".
    assert_eq!(
        ptl_stdout(&["-V"]).trim_end(),
        format!("ptl {version} ({short}{dirty})")
    );

    // --version: same first line, then the full commit and target triple.
    let long = ptl_stdout(&["--version"]);
    let lines: Vec<&str> = long.lines().collect();
    assert_eq!(
        lines[0],
        format!("ptl {version} ({short}{dirty})"),
        "{long}"
    );
    assert_eq!(lines[1], format!("commit: {commit}"), "{long}");
    assert!(
        lines[2].starts_with("target: ") && lines[2].len() > "target: ".len(),
        "{long}"
    );

    // When built from a git checkout (and not overridden), the hash is HEAD.
    if option_env!("PTL_BUILD_COMMIT").is_none() {
        if let Ok(out) = Command::new("git")
            .args(["-C", env!("CARGO_MANIFEST_DIR"), "rev-parse", "HEAD"])
            .output()
        {
            if out.status.success() {
                assert_eq!(hash, String::from_utf8_lossy(&out.stdout).trim());
            }
        }
    }
}

#[test]
fn unpaired_source_is_skipped() {
    let tmp = TempDir::new("cli3");
    let a = tmp.0.join("a");
    let b = tmp.0.join("b");
    let a_id = ok(&a, &["init"])["node_id"].as_str().unwrap().to_string();
    ok(&b, &["init"]);
    // b pairs a and asks it something, but a never paired b.
    ok(&b, &["pair", &a_id]);
    ok(&b, &["ask", &a_id[..10], "do something"]);
    let r = ok(&a, &["sync", "--from-dir", b.to_str().unwrap()]);
    assert_eq!(r["imported"], 0);
    assert_eq!(r["skipped_unpaired"].as_array().unwrap().len(), 1);
    assert_eq!(tasks(&a).as_array().unwrap().len(), 0);
}
