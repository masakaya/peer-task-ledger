//! Embeds the source commit into the binary for `ptl --version`.
//!
//! Resolution order for the commit:
//! 1. `PTL_BUILD_COMMIT` (e.g. set by a packager building from a tarball)
//! 2. `git rev-parse HEAD` in the source tree (plus `-dirty` if tracked
//!    files differ from HEAD)
//! 3. `unknown` — a missing `git` binary or a tree without `.git` never
//!    fails the build.
//!
//! Nothing time-dependent is embedded, so two builds of the same commit
//! with the same toolchain produce the same version string.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=PTL_BUILD_COMMIT");
    println!("cargo:rerun-if-env-changed=GIT_DIR");

    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("set by cargo"));
    let (full, dirty) = match std::env::var("PTL_BUILD_COMMIT")
        .ok()
        .map(|s| clean(&s))
        .filter(|s| !s.is_empty())
    {
        Some(c) => (c, false),
        None => match git_commit(&manifest_dir) {
            Some((c, dirty)) => (c, dirty),
            None => ("unknown".to_string(), false),
        },
    };
    let short: String = if full == "unknown" {
        full.clone()
    } else {
        full.chars().take(12).collect()
    };
    let suffix = if dirty { "-dirty" } else { "" };
    let version = std::env::var("CARGO_PKG_VERSION").expect("set by cargo");
    let target = std::env::var("TARGET").unwrap_or_default();

    // `ptl -V`: "0.1.0 (6fe4332abcde)"; `ptl --version` adds the full hash
    // (to match against release attestations) and the target triple. The
    // multi-line string is assembled in main.rs: rustc-env values cannot
    // contain newlines.
    println!("cargo:rustc-env=PTL_GIT_COMMIT={full}{suffix}");
    println!("cargo:rustc-env=PTL_VERSION={version} ({short}{suffix})");
    println!("cargo:rustc-env=PTL_TARGET={target}");
}

/// Keep only characters that are safe in a version string and in
/// `cargo:rustc-env` (no newlines).
fn clean(s: &str) -> String {
    s.trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '.')
        .take(64)
        .collect()
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8(out.stdout).ok()?.trim().to_string())
}

fn git_commit(dir: &Path) -> Option<(String, bool)> {
    let full = clean(&git(dir, &["rev-parse", "HEAD"])?);
    if full.is_empty() {
        return None;
    }
    // Rebuild when HEAD moves or the index changes (commit / checkout).
    if let Some(git_dir) = git(dir, &["rev-parse", "--absolute-git-dir"]) {
        let git_dir = PathBuf::from(git_dir);
        for rel in ["HEAD", "index", "packed-refs"] {
            watch(&git_dir.join(rel));
        }
        if let Some(r) = git(dir, &["symbolic-ref", "-q", "HEAD"]) {
            watch(&git_dir.join(r));
        }
    }
    let dirty =
        git(dir, &["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
    Some((full, dirty))
}

fn watch(p: &Path) {
    // A rerun-if-changed path that does not exist makes cargo rerun the
    // script on every build, so only watch files that are there.
    if p.exists() {
        println!("cargo:rerun-if-changed={}", p.display());
    }
}
