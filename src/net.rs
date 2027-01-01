//! Machine-to-machine sync over iroh (QUIC, hole punching, relay fallback).
//!
//! - Identity: the node's ledger key is also its iroh key, so the iroh
//!   endpoint ID equals the node ID. The TLS handshake proves the remote
//!   holds that key; there is no separate transport identity to bind.
//! - Serving ([`serve`]): a connection is accepted only if the remote's
//!   authenticated node ID is on the local allowlist (`ptl pair`). The
//!   allowlist is re-read for every connection, so pairing takes effect
//!   without a restart. Only this node's *own* log is served.
//! - Pulling ([`IrohSource`]): implements [`LogSource`], so every entry
//!   still goes through `sync::pull`'s full verification. The serving peer
//!   is untrusted exactly like a directory source.
//! - Addressing: no DNS/pkarr publishing and no DHT. Peers exchange a
//!   [`Ticket`] (node ID + direct addresses + optional home relay) out of
//!   band and store it at pairing time.
//! - Relays: by default iroh's public relays help with hole punching and
//!   forward end-to-end encrypted QUIC packets when a direct path fails.
//!   They hold no ledger and cannot read traffic. `--relay off` disables
//!   them; `--relay <url>` uses a self-hosted relay.
//!
//! Wire protocol (ALPN `peer-task-ledger/sync/1`): one bidirectional stream
//! per request; the client writes one JSON request and finishes, the server
//! writes one JSON response and finishes.

use crate::entry::{self, SignedEntry};
use crate::identity::{self, Identity};
use crate::store::Store;
use crate::sync::{BATCH, LogSource};
use anyhow::{Context, Result, anyhow, bail};
use iroh::endpoint::{Connection, VarInt, presets};
use iroh::{
    Endpoint, EndpointAddr, PublicKey, RelayMap, RelayMode, RelayUrl, SecretKey, TransportAddr,
};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

pub const ALPN: &[u8] = b"peer-task-ledger/sync/1";
pub const DEFAULT_PORT: u16 = 41720;
pub const TICKET_FILE: &str = "ticket";
const TICKET_PREFIX: &str = "ptl1:";
const MAX_TICKET_LEN: usize = 2048;
const MAX_TICKET_ADDRS: usize = 16;
const MAX_REQUEST_BYTES: usize = 4 * 1024;
/// A full batch, allowing for JSON escaping of every body.
const MAX_RESPONSE_BYTES: usize = BATCH * (2 * entry::MAX_BODY_BYTES + 512) + 1024;
const MAX_CONCURRENT_CONNECTIONS: usize = 32;
const MAX_REQUESTS_PER_CONNECTION: u32 = 10_000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const IDLE_STREAM_TIMEOUT: Duration = Duration::from_secs(60);
/// QUIC application close code sent to peers that are not on the allowlist.
pub const CLOSE_NOT_PAIRED: u32 = 403;

// ---- relay mode -----------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Relay {
    /// iroh's default public relays (number 0).
    Default,
    /// No relay: direct (hole-punched or reachable) paths only.
    Disabled,
    /// A self-hosted relay.
    Custom(RelayUrl),
}

impl FromStr for Relay {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "default" => Ok(Relay::Default),
            "off" | "disabled" | "none" => Ok(Relay::Disabled),
            url => Ok(Relay::Custom(url.parse().map_err(|e| {
                anyhow!("--relay must be `default`, `off` or a relay URL: {e}")
            })?)),
        }
    }
}

impl fmt::Display for Relay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Relay::Default => write!(f, "default"),
            Relay::Disabled => write!(f, "off"),
            Relay::Custom(u) => write!(f, "{u}"),
        }
    }
}

impl Relay {
    fn mode(&self) -> RelayMode {
        match self {
            Relay::Default => RelayMode::Default,
            Relay::Disabled => RelayMode::Disabled,
            Relay::Custom(u) => RelayMode::Custom(RelayMap::from_iter([u.clone()])),
        }
    }
}

// ---- tickets --------------------------------------------------------------

/// How to reach a node: `ptl1:<node-id>?addr=<ip:port>&...&relay=<url>`.
///
/// A ticket is addressing information, not a credential: holding one does
/// not let anyone connect (the server checks its own allowlist), and the
/// node ID inside is verified by the QUIC/TLS handshake on every connect.
/// It is plain text on purpose, so an operator can see what they pair with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ticket {
    pub node_id: String,
    pub addrs: Vec<SocketAddr>,
    pub relay: Option<RelayUrl>,
}

impl fmt::Display for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{TICKET_PREFIX}{}", self.node_id)?;
        let mut sep = '?';
        for a in &self.addrs {
            write!(f, "{sep}addr={a}")?;
            sep = '&';
        }
        if let Some(r) = &self.relay {
            write!(f, "{sep}relay={r}")?;
        }
        Ok(())
    }
}

impl FromStr for Ticket {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let s = s.trim();
        if s.len() > MAX_TICKET_LEN {
            bail!("ticket too long");
        }
        let rest = s
            .strip_prefix(TICKET_PREFIX)
            .context("not a ptl ticket (expected `ptl1:...`)")?;
        let (id, query) = rest.split_once('?').unwrap_or((rest, ""));
        identity::parse_node_id(id).context("ticket has a bad node ID")?;
        if id != id.to_ascii_lowercase() {
            bail!("ticket node ID must be lowercase hex");
        }
        let mut t = Ticket {
            node_id: id.to_string(),
            addrs: Vec::new(),
            relay: None,
        };
        for part in query.split('&').filter(|p| !p.is_empty()) {
            match part.split_once('=') {
                Some(("addr", v)) => {
                    if t.addrs.len() >= MAX_TICKET_ADDRS {
                        bail!("ticket has too many addresses");
                    }
                    t.addrs.push(
                        v.parse()
                            .with_context(|| format!("bad address in ticket: {v}"))?,
                    );
                }
                Some(("relay", v)) => {
                    if t.relay.is_some() {
                        bail!("ticket has more than one relay");
                    }
                    t.relay = Some(
                        v.parse()
                            .map_err(|e| anyhow!("bad relay URL in ticket: {e}"))?,
                    );
                }
                // Unknown keys from newer versions are ignored, not fatal.
                Some(_) => {}
                None => bail!("malformed ticket"),
            }
        }
        Ok(t)
    }
}

impl Ticket {
    pub fn is_ticket(s: &str) -> bool {
        s.trim().starts_with(TICKET_PREFIX)
    }

    fn endpoint_addr(&self) -> Result<EndpointAddr> {
        let id = endpoint_id(&self.node_id)?;
        let mut addrs: Vec<TransportAddr> =
            self.addrs.iter().copied().map(TransportAddr::Ip).collect();
        if let Some(r) = &self.relay {
            addrs.push(TransportAddr::Relay(r.clone()));
        }
        Ok(EndpointAddr::from_parts(id, addrs))
    }
}

fn endpoint_id(node_id: &str) -> Result<PublicKey> {
    let bytes = identity::parse_node_id(node_id)?.to_bytes();
    PublicKey::from_bytes(&bytes).map_err(|e| anyhow!("node ID is not a valid key: {e}"))
}

pub fn ticket_path(data_dir: &Path) -> PathBuf {
    data_dir.join(TICKET_FILE)
}

// ---- endpoint -------------------------------------------------------------

async fn bind_endpoint(
    id: &Identity,
    relay: &Relay,
    bind: Option<SocketAddr>,
    serve: bool,
) -> Result<Endpoint> {
    // `Minimal`: crypto provider only. No pkarr/DNS address publishing, so
    // nothing about this node is announced publicly.
    let mut b = Endpoint::builder(presets::Minimal)
        .secret_key(SecretKey::from_bytes(&id.transport_secret()))
        .relay_mode(relay.mode());
    if serve {
        b = b.alpns(vec![ALPN.to_vec()]);
    }
    if let Some(addr) = bind {
        b = b
            .clear_ip_transports()
            .bind_addr(addr)
            .map_err(|e| anyhow!("bad bind address: {e}"))?;
        if addr.ip().is_unspecified() && addr.is_ipv4() {
            // Also listen on IPv6 at the same port when available.
            let v6 = SocketAddr::new(std::net::Ipv6Addr::UNSPECIFIED.into(), addr.port());
            b = b
                .bind_addr_with_opts(
                    v6,
                    iroh::endpoint::BindOpts::default().set_is_required(false),
                )
                .map_err(|e| anyhow!("bad bind address: {e}"))?;
        }
    }
    b.bind()
        .await
        .map_err(|e| anyhow!("binding iroh endpoint: {e}"))
}

/// Build this node's ticket from the endpoint's current addresses.
async fn current_ticket(ep: &Endpoint, me: &str, relay: &Relay) -> Ticket {
    if *relay != Relay::Disabled {
        // Wait (bounded) for a home relay, so the ticket includes it.
        let _ = tokio::time::timeout(Duration::from_secs(10), ep.online()).await;
    }
    let mut addr = ep.addr();
    // Give interface enumeration a moment if no IP address is known yet.
    for _ in 0..40 {
        if addr.ip_addrs().next().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        addr = ep.addr();
    }
    let mut addrs: Vec<SocketAddr> = addr.ip_addrs().copied().collect();
    for s in ep.bound_sockets() {
        if !s.ip().is_unspecified() && !addrs.contains(&s) {
            addrs.push(s);
        }
    }
    addrs.sort();
    addrs.dedup();
    addrs.truncate(MAX_TICKET_ADDRS);
    Ticket {
        node_id: me.to_string(),
        addrs,
        relay: addr.relay_urls().next().cloned(),
    }
}

// ---- wire messages --------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    Heads,
    EntriesAfter {
        author: String,
        after: u64,
        limit: usize,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct Response {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    heads: Option<Vec<(String, u64)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    entries: Option<Vec<SignedEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

// ---- server ---------------------------------------------------------------

pub struct ServeOptions {
    pub bind: SocketAddr,
    pub relay: Relay,
}

/// Events reported by [`serve`] (the CLI prints them).
pub enum ServeEvent {
    Ready(Ticket),
    Accepted { peer: String },
    Rejected { peer: String },
    Error(String),
}

/// Serve this node's own log to paired peers until `shutdown` resolves.
pub async fn serve(
    data_dir: &Path,
    id: &Identity,
    opts: ServeOptions,
    on_event: impl Fn(ServeEvent) + Send + Sync + 'static,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<()> {
    // Opening read-write once runs schema migrations; requests then use
    // fresh read-only connections, so CLI writes are never blocked long.
    Store::open(data_dir)?;
    let me = id.node_id();
    let ep = bind_endpoint(id, &opts.relay, Some(opts.bind), true).await?;
    let ticket = current_ticket(&ep, &me, &opts.relay).await;
    write_ticket(data_dir, &ticket)?;
    let on_event = Arc::new(on_event);
    on_event(ServeEvent::Ready(ticket));

    let dir = Arc::new(data_dir.to_path_buf());
    let me = Arc::new(me);
    let limit = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    tokio::pin!(shutdown);
    loop {
        let incoming = tokio::select! {
            _ = &mut shutdown => break,
            inc = ep.accept() => match inc {
                Some(i) => i,
                None => break,
            },
        };
        let Ok(permit) = limit.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let (dir, me, on_event) = (dir.clone(), me.clone(), on_event.clone());
        tokio::spawn(async move {
            let _permit = permit;
            let conn = match tokio::time::timeout(CONNECT_TIMEOUT, incoming).await {
                Ok(Ok(c)) => c,
                Ok(Err(e)) => return on_event(ServeEvent::Error(format!("handshake failed: {e}"))),
                Err(_) => return on_event(ServeEvent::Error("handshake timed out".into())),
            };
            // Authenticated by the TLS handshake: the remote holds this key.
            let peer = conn.remote_id().to_string();
            let allowed = {
                let (dir, peer) = (dir.clone(), peer.clone());
                tokio::task::spawn_blocking(move || -> Result<bool> {
                    Store::open_read_only(&dir)?.is_peer(&peer)
                })
                .await
                .map_err(|e| anyhow!("{e}"))
                .and_then(|r| r)
            };
            match allowed {
                Ok(true) => {}
                Ok(false) => {
                    conn.close(VarInt::from_u32(CLOSE_NOT_PAIRED), b"not paired");
                    return on_event(ServeEvent::Rejected { peer });
                }
                Err(e) => {
                    conn.close(VarInt::from_u32(500), b"internal error");
                    return on_event(ServeEvent::Error(format!("allowlist check failed: {e:#}")));
                }
            }
            on_event(ServeEvent::Accepted { peer: peer.clone() });
            if let Err(e) = serve_connection(&conn, &dir, &me).await {
                on_event(ServeEvent::Error(format!(
                    "{}: {e:#}",
                    crate::util::short_id(&peer)
                )));
            }
        });
    }
    ep.close().await;
    Ok(())
}

fn write_ticket(data_dir: &Path, t: &Ticket) -> Result<()> {
    let path = ticket_path(data_dir);
    std::fs::write(&path, format!("{t}\n")).with_context(|| format!("writing {}", path.display()))
}

async fn serve_connection(conn: &Connection, dir: &Arc<PathBuf>, me: &Arc<String>) -> Result<()> {
    for _ in 0..MAX_REQUESTS_PER_CONNECTION {
        let (mut send, mut recv) =
            match tokio::time::timeout(IDLE_STREAM_TIMEOUT, conn.accept_bi()).await {
                Ok(Ok(s)) => s,
                Ok(Err(_)) | Err(_) => return Ok(()), // closed or idle
            };
        let req = tokio::time::timeout(REQUEST_TIMEOUT, recv.read_to_end(MAX_REQUEST_BYTES))
            .await
            .context("request timed out")?
            .context("reading request")?;
        let (dir, me) = (dir.clone(), me.clone());
        let resp = tokio::task::spawn_blocking(move || handle(&dir, &me, &req))
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let bytes = serde_json::to_vec(&resp)?;
        send.write_all(&bytes).await.context("writing response")?;
        send.finish().context("finishing response")?;
    }
    conn.close(VarInt::from_u32(429), b"too many requests");
    Ok(())
}

fn handle(dir: &Path, me: &str, raw: &[u8]) -> Response {
    let fail = |e: String| Response {
        heads: None,
        entries: None,
        error: Some(e),
    };
    let req: Request = match serde_json::from_slice(raw) {
        Ok(r) => r,
        Err(e) => return fail(format!("bad request: {e}")),
    };
    let store = match Store::open_read_only(dir) {
        Ok(s) => s,
        Err(e) => return fail(format!("{e:#}")),
    };
    match req {
        // Only our own log is offered (see module docs).
        Request::Heads => match store.head(me) {
            Ok(h) => Response {
                heads: Some(
                    h.map(|(seq, _)| vec![(me.to_string(), seq)])
                        .unwrap_or_default(),
                ),
                entries: None,
                error: None,
            },
            Err(e) => fail(format!("{e:#}")),
        },
        Request::EntriesAfter {
            author,
            after,
            limit,
        } => {
            if author != me {
                return Response {
                    heads: None,
                    entries: Some(Vec::new()),
                    error: None,
                };
            }
            match store.entries_after(me, after, limit.min(BATCH)) {
                Ok(v) => Response {
                    heads: None,
                    entries: Some(v),
                    error: None,
                },
                Err(e) => fail(format!("{e:#}")),
            }
        }
    }
}

// ---- client ---------------------------------------------------------------

fn decode_response(bytes: &[u8]) -> Result<Response> {
    let r: Response = serde_json::from_slice(bytes).context("peer sent a malformed response")?;
    if let Some(e) = r.error {
        // Peer-supplied text: shown, never acted on.
        bail!("peer error: {}", crate::util::sanitize_for_terminal(&e));
    }
    Ok(r)
}

/// A [`LogSource`] backed by an iroh connection to one paired peer.
///
/// The methods block on an internal runtime, so `sync::pull` (synchronous,
/// transport-independent) runs unchanged on top of it.
pub struct IrohSource {
    rt: tokio::runtime::Runtime,
    ep: Endpoint,
    conn: Connection,
    peer: String,
}

impl IrohSource {
    /// Connect to `ticket.node_id`. The TLS handshake fails unless the
    /// remote proves it holds that node's key.
    pub fn connect(id: &Identity, ticket: &Ticket, relay: &Relay) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let addr = ticket.endpoint_addr()?;
        let (ep, conn) = rt.block_on(async {
            let ep = bind_endpoint(id, relay, None, false).await?;
            let conn = tokio::time::timeout(CONNECT_TIMEOUT, ep.connect(addr, ALPN))
                .await
                .context("connection timed out")?
                .map_err(|e| {
                    anyhow!(
                        "connecting to {}: {e}",
                        crate::util::short_id(&ticket.node_id)
                    )
                })?;
            Ok::<_, anyhow::Error>((ep, conn))
        })?;
        Ok(Self {
            rt,
            ep,
            conn,
            peer: ticket.node_id.clone(),
        })
    }

    fn call(&mut self, req: &Request) -> Result<Response> {
        let body = serde_json::to_vec(req)?;
        let conn = self.conn.clone();
        let resp = self.rt.block_on(async move {
            tokio::time::timeout(REQUEST_TIMEOUT, async {
                let (mut send, mut recv) = conn.open_bi().await?;
                send.write_all(&body).await?;
                send.finish()?;
                let bytes = recv.read_to_end(MAX_RESPONSE_BYTES).await?;
                Ok::<_, anyhow::Error>(bytes)
            })
            .await
            .context("request timed out")?
        });
        let bytes = resp.map_err(|e| self.explain(e))?;
        decode_response(&bytes)
    }

    /// Turn "connection closed with code 403" into an actionable message.
    fn explain(&self, e: anyhow::Error) -> anyhow::Error {
        if let Some(iroh::endpoint::ConnectionError::ApplicationClosed(c)) =
            self.conn.close_reason()
        {
            if c.error_code == VarInt::from_u32(CLOSE_NOT_PAIRED) {
                return anyhow!(
                    "peer {} refused the connection: this node is not on its allowlist (ask them to `ptl pair` your node ID)",
                    crate::util::short_id(&self.peer)
                );
            }
        }
        e
    }

    pub fn close(self) {
        self.conn.close(VarInt::from_u32(0), b"done");
        self.rt.block_on(self.ep.close());
    }
}

impl LogSource for IrohSource {
    fn label(&self) -> String {
        format!("iroh:{}", self.peer)
    }
    fn heads(&mut self) -> Result<Vec<(String, u64)>> {
        Ok(self.call(&Request::Heads)?.heads.unwrap_or_default())
    }
    fn entries_after(
        &mut self,
        author: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<SignedEntry>> {
        let r = self.call(&Request::EntriesAfter {
            author: author.to_string(),
            after,
            limit,
        })?;
        let mut v = r.entries.unwrap_or_default();
        v.truncate(limit); // a hostile peer may ignore the limit
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_roundtrip_and_validation() {
        let owned = Identity::generate().unwrap().node_id();
        #[allow(non_snake_case)]
        let ID = owned.as_str();
        let t = Ticket {
            node_id: ID.into(),
            addrs: vec![
                "192.168.1.5:41720".parse().unwrap(),
                "[::1]:41720".parse().unwrap(),
            ],
            relay: Some("https://relay.example.org".parse().unwrap()),
        };
        let s = t.to_string();
        assert!(s.starts_with(&format!("ptl1:{ID}?addr=")));
        assert_eq!(s.parse::<Ticket>().unwrap(), t);
        let bare: Ticket = format!("ptl1:{ID}").parse().unwrap();
        assert!(bare.addrs.is_empty() && bare.relay.is_none());
        // Unknown keys are ignored (forward compatibility).
        assert!(format!("ptl1:{ID}?future=1").parse::<Ticket>().is_ok());
        assert!("ptl1:nothex".parse::<Ticket>().is_err());
        assert!(
            format!("ptl1:{ID}?addr=notanaddr")
                .parse::<Ticket>()
                .is_err()
        );
        assert!(
            format!("ptl1:{}", ID.to_uppercase())
                .parse::<Ticket>()
                .is_err()
        );
        assert!(
            format!("ptl1:{ID}?{}", "addr=1.2.3.4:5&".repeat(20))
                .parse::<Ticket>()
                .is_err()
        );
        assert!(ID.parse::<Ticket>().is_err());
    }

    /// The wire protocol without QUIC: JSON request -> server `handle` ->
    /// JSON response -> client decoding, driven by the unchanged `sync::pull`.
    struct Wire<'a> {
        dir: &'a Path,
        me: String,
    }
    impl LogSource for Wire<'_> {
        fn label(&self) -> String {
            "test:wire".into()
        }
        fn heads(&mut self) -> Result<Vec<(String, u64)>> {
            Ok(self.call(&Request::Heads)?.heads.unwrap_or_default())
        }
        fn entries_after(
            &mut self,
            author: &str,
            after: u64,
            limit: usize,
        ) -> Result<Vec<SignedEntry>> {
            let req = Request::EntriesAfter {
                author: author.into(),
                after,
                limit,
            };
            Ok(self.call(&req)?.entries.unwrap_or_default())
        }
    }
    impl Wire<'_> {
        fn call(&self, req: &Request) -> Result<Response> {
            let raw = serde_json::to_vec(req)?;
            let resp = serde_json::to_vec(&handle(self.dir, &self.me, &raw))?;
            decode_response(&resp)
        }
    }

    fn node(base: &Path, name: &str) -> (PathBuf, Identity, Store) {
        let d = base.join(name);
        let id = Identity::init(&d).unwrap();
        let s = Store::open(&d).unwrap();
        (d, id, s)
    }

    #[test]
    fn server_serves_only_its_own_log_and_pull_verifies_it() {
        let base = std::env::temp_dir().join(format!("ptl-net-unit-{}", std::process::id()));
        let (da, ia, mut sa) = node(&base, "a");
        let (_db, ib, mut sb) = node(&base, "b");
        let (dc, ic, mut sc) = node(&base, "c");
        let (a, b, c) = (ia.node_id(), ib.node_id(), ic.node_id());
        sa.add_peer(&b, Some("bob")).unwrap();
        sa.add_peer(&c, Some("carol")).unwrap();
        sb.add_peer(&a, Some("alice")).unwrap();
        sc.add_peer(&a, Some("alice")).unwrap();
        sb.add_peer(&c, Some("carol")).unwrap();
        sc.add_peer(&b, Some("bob")).unwrap();

        // carol asks alice; alice imports carol's log, then asks bob twice.
        crate::ledger::ask(&mut sc, &ic, "alice", "from carol", 3600, 1_000).unwrap();
        crate::sync::pull(
            &mut sa,
            &a,
            &mut crate::sync::DirSource::open(&dc).unwrap(),
            1_000,
        )
        .unwrap();
        let t = crate::ledger::ask(&mut sa, &ia, "bob", "one", 3600, 1_000).unwrap();
        crate::ledger::ask(&mut sa, &ia, "bob", "two", 3600, 1_000).unwrap();

        // Heads advertise only alice's own log, not carol's.
        let w = Wire {
            dir: &da,
            me: a.clone(),
        };
        let heads = w.call(&Request::Heads).unwrap().heads.unwrap();
        assert_eq!(heads, vec![(a.clone(), 2)]);
        // Asking for a third party's log yields nothing.
        let r = w
            .call(&Request::EntriesAfter {
                author: c.clone(),
                after: 0,
                limit: 10,
            })
            .unwrap();
        assert!(r.entries.unwrap().is_empty());
        // The limit is honoured.
        let r = w
            .call(&Request::EntriesAfter {
                author: a.clone(),
                after: 0,
                limit: 1,
            })
            .unwrap();
        assert_eq!(r.entries.unwrap().len(), 1);
        // Garbage requests get an error, which the client surfaces.
        let resp = serde_json::to_vec(&handle(&da, &a, b"{\"op\":\"rm -rf\"}")).unwrap();
        assert!(
            decode_response(&resp)
                .unwrap_err()
                .to_string()
                .contains("bad request")
        );

        // bob pulls through the wire: alice's two asks, nothing of carol's.
        let mut w = Wire {
            dir: &da,
            me: a.clone(),
        };
        let rep = crate::sync::pull(&mut sb, &b, &mut w, 1_001).unwrap();
        assert_eq!((rep.imported, rep.rejected.len()), (2, 0));
        assert_eq!(sb.head(&c).unwrap(), None);
        let tasks = crate::ledger::tasks(&sb, 1_001).unwrap();
        assert!(tasks.iter().any(|x| x.task_id == t.task_id));
        assert_eq!(tasks.len(), 2);
        // Again: idempotent.
        let rep = crate::sync::pull(&mut sb, &b, &mut w, 1_002).unwrap();
        assert_eq!(rep.imported, 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn relay_option_parses() {
        assert_eq!("default".parse::<Relay>().unwrap(), Relay::Default);
        assert_eq!("off".parse::<Relay>().unwrap(), Relay::Disabled);
        assert!(matches!(
            "https://r.example.org".parse::<Relay>().unwrap(),
            Relay::Custom(_)
        ));
        assert!("not a url".parse::<Relay>().is_err());
    }
}
