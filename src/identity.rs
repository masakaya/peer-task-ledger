//! Node identity: an Ed25519 key pair whose public key is the node ID.
//!
//! The private key is stored as hex in `<data_dir>/node.key` with owner-only
//! permissions (0600; data dir 0700). Loading refuses a key file that is
//! readable by group or others, like ssh does.

use crate::util::{hex_decode, hex_encode, random_bytes};
use anyhow::{Context, Result, bail};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const KEY_FILE: &str = "node.key";
pub const DB_FILE: &str = "ledger.db";

/// Domain separator so ledger signatures can never be confused with
/// signatures this key makes for any other purpose.
const SIG_DOMAIN: &[u8] = b"peer-task-ledger/entry/v1\0";

pub struct Identity {
    key: SigningKey,
}

impl Identity {
    pub fn generate() -> Result<Self> {
        let seed: [u8; 32] = random_bytes()?;
        Ok(Self {
            key: SigningKey::from_bytes(&seed),
        })
    }

    pub fn node_id(&self) -> String {
        hex_encode(self.key.verifying_key().as_bytes())
    }

    /// The same Ed25519 key authenticates this node on the iroh transport,
    /// so the iroh endpoint ID *is* the node ID. Ledger signatures are
    /// domain-separated (`SIG_DOMAIN`) from the TLS 1.3 / relay-handshake
    /// signatures iroh makes, so neither can be replayed as the other.
    /// Crate-private: the secret never leaves the process.
    pub(crate) fn transport_secret(&self) -> [u8; 32] {
        self.key.to_bytes()
    }

    pub fn sign(&self, body: &[u8]) -> String {
        let sig: Signature = self.key.sign(&signing_message(body));
        hex_encode(&sig.to_bytes())
    }

    /// Create a new identity in `data_dir`. Fails if one already exists.
    pub fn init(data_dir: &Path) -> Result<Self> {
        create_private_dir(data_dir)?;
        let path = data_dir.join(KEY_FILE);
        if path.exists() {
            bail!(
                "{} already exists; refusing to overwrite an identity",
                path.display()
            );
        }
        let id = Self::generate()?;
        let mut f = open_owner_only_new(&path)?;
        writeln!(f, "{}", hex_encode(&id.key.to_bytes()))?;
        f.sync_all()?;
        Ok(id)
    }

    pub fn load(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join(KEY_FILE);
        if !path.exists() {
            bail!(
                "no identity at {} (run `ptl init` first, or pass --data-dir)",
                path.display()
            );
        }
        check_owner_only(&path)?;
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let seed: [u8; 32] = hex_decode(&text).context("corrupt key file")?;
        Ok(Self {
            key: SigningKey::from_bytes(&seed),
        })
    }
}

fn signing_message(body: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(SIG_DOMAIN.len() + body.len());
    m.extend_from_slice(SIG_DOMAIN);
    m.extend_from_slice(body);
    m
}

/// Parse a node ID (64 lowercase hex chars) into a verifying key.
pub fn parse_node_id(id: &str) -> Result<VerifyingKey> {
    let bytes: [u8; 32] = hex_decode(id).context("node ID must be 64 hex characters")?;
    VerifyingKey::from_bytes(&bytes)
        .map_err(|_| anyhow::anyhow!("node ID is not a valid Ed25519 public key"))
}

pub fn verify(node_id: &str, body: &[u8], sig_hex: &str) -> Result<()> {
    let vk = parse_node_id(node_id)?;
    let sig_bytes: [u8; 64] = hex_decode(sig_hex).context("bad signature encoding")?;
    let sig = Signature::from_bytes(&sig_bytes);
    // verify_strict rejects weak keys and malleable signatures.
    vk.verify_strict(&signing_message(body), &sig)
        .map_err(|_| anyhow::anyhow!("signature verification failed"))
}

pub fn default_data_dir() -> PathBuf {
    match std::env::var_os("HOME") {
        Some(h) => PathBuf::from(h).join(".peer-task-ledger"),
        None => PathBuf::from(".peer-task-ledger"),
    }
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if !dir.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("creating {}", dir.display()))?;
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    Ok(())
}

#[cfg(unix)]
fn open_owner_only_new(path: &Path) -> Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))
}

#[cfg(not(unix))]
fn open_owner_only_new(path: &Path) -> Result<fs::File> {
    Ok(fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?)
}

#[cfg(unix)]
fn check_owner_only(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(path)?.permissions().mode();
    if mode & 0o077 != 0 {
        bail!(
            "{} is accessible by group/others (mode {:o}); run `chmod 600` on it",
            path.display(),
            mode & 0o777
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_owner_only(_path: &Path) -> Result<()> {
    Ok(())
}
