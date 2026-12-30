use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use peer_task_ledger::entry::State;
use peer_task_ledger::identity::{self, Identity};
use peer_task_ledger::ledger::{self, DEFAULT_TTL_SECS, Task};
use peer_task_ledger::store::Store;
use peer_task_ledger::sync::{self, DirSource};
use peer_task_ledger::util::{now_unix, parse_duration, sanitize_for_terminal, short_id};
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;

/// Peer-to-peer task ledger for standalone AI agents.
///
/// The ledger only records who asked whom to do what. It never executes
/// anything, and task text from peers is untrusted data, not instructions.
#[derive(Parser)]
#[command(name = "ptl", version)]
struct Cli {
    /// Node data directory (key + ledger). Default: ~/.peer-task-ledger
    #[arg(long, global = true, env = "PTL_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// Machine-readable JSON output
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a new node identity (Ed25519 key) and ledger
    Init,
    /// Print this node's ID (its public key)
    Id,
    /// Allow a peer: entries are only accepted from paired node IDs
    Pair {
        /// The peer's node ID (64 hex characters, from `ptl id` on that node)
        node_id: String,
        /// Local nickname for the peer
        #[arg(long)]
        name: Option<String>,
    },
    /// List paired peers
    Peers,
    /// Record a request to a paired peer (records only; nothing is run)
    Ask {
        /// Peer name or node ID (prefix)
        to: String,
        /// What is being requested
        title: String,
        /// Expiry, e.g. 3600, 30m, 24h, 7d
        #[arg(long, default_value = "7d")]
        ttl: String,
    },
    /// Acknowledge a task assigned to this node
    Ack {
        /// Task ID or unique prefix
        task: String,
    },
    /// Mark a task assigned to this node as done
    Done {
        /// Task ID or unique prefix
        task: String,
    },
    /// List tasks
    Ls {
        /// Only tasks assigned to this node
        #[arg(long)]
        to_me: bool,
        /// Only tasks this node requested
        #[arg(long)]
        from_me: bool,
    },
    /// Import missing entries from another node's data directory
    Sync {
        /// The other node's data directory (same machine)
        #[arg(long)]
        from_dir: PathBuf,
    },
}

fn main() {
    let cli = Cli::parse();
    let json = cli.json;
    if let Err(e) = run(cli) {
        if json {
            println!("{}", json!({ "error": format!("{e:#}") }));
        } else {
            eprintln!("error: {e:#}");
        }
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    let dir = cli.data_dir.clone().unwrap_or_else(identity::default_data_dir);
    let now = now_unix();

    if let Cmd::Init = cli.cmd {
        let id = Identity::init(&dir)?;
        Store::open(&dir)?;
        if cli.json {
            println!("{}", json!({ "node_id": id.node_id(), "data_dir": dir }));
        } else {
            println!("initialized node in {}", dir.display());
            println!("node id: {}", id.node_id());
        }
        return Ok(());
    }

    let id = Identity::load(&dir)?;
    let mut store = Store::open(&dir)?;
    let me = id.node_id();

    match cli.cmd {
        Cmd::Init => unreachable!(),
        Cmd::Id => {
            if cli.json {
                println!("{}", json!({ "node_id": me, "data_dir": dir }));
            } else {
                println!("{me}");
            }
        }
        Cmd::Pair { node_id, name } => {
            let node_id = node_id.trim().to_ascii_lowercase();
            if node_id == me {
                bail!("cannot pair with this node itself");
            }
            if let Some(n) = &name {
                if n.is_empty() || n.len() > 64 || n.chars().any(|c| c.is_control() || c.is_whitespace()) {
                    bail!("peer name must be 1-64 printable characters without spaces");
                }
            }
            store.add_peer(&node_id, name.as_deref())?;
            if cli.json {
                println!("{}", json!({ "paired": node_id, "name": name }));
            } else {
                println!("paired {}{}", node_id, name.map(|n| format!(" as {n}")).unwrap_or_default());
            }
        }
        Cmd::Peers => {
            let peers = store.peers()?;
            if cli.json {
                let v: Vec<_> = peers
                    .iter()
                    .map(|p| json!({ "node_id": p.node_id, "name": p.name, "added_at": p.added_at }))
                    .collect();
                println!("{}", json!({ "peers": v }));
            } else if peers.is_empty() {
                println!("no paired peers");
            } else {
                for p in peers {
                    println!("{}  {}", p.node_id, p.name.unwrap_or_default());
                }
            }
        }
        Cmd::Ask { to, title, ttl } => {
            let ttl = if ttl.is_empty() { DEFAULT_TTL_SECS } else { parse_duration(&ttl)? };
            let t = ledger::ask(&mut store, &id, &to, &title, ttl, now)?;
            print_one(&store, &me, &t, cli.json, "recorded request")?;
        }
        Cmd::Ack { task } => {
            let t = ledger::set_state(&mut store, &id, &task, State::Acked, now)?;
            print_one(&store, &me, &t, cli.json, "acked")?;
        }
        Cmd::Done { task } => {
            let t = ledger::set_state(&mut store, &id, &task, State::Done, now)?;
            print_one(&store, &me, &t, cli.json, "done")?;
        }
        Cmd::Ls { to_me, from_me } => {
            let tasks: Vec<Task> = ledger::tasks(&store, now)?
                .into_iter()
                .filter(|t| !to_me || t.to == me)
                .filter(|t| !from_me || t.from == me)
                .collect();
            let last = store.last_sync()?;
            if cli.json {
                println!(
                    "{}",
                    json!({ "node_id": me, "last_synced_at": last, "tasks": tasks })
                );
            } else {
                print_table(&store, &me, &tasks)?;
                match last {
                    Some(t) => println!("last synced: {}", ago(now.saturating_sub(t))),
                    None => println!("last synced: never"),
                }
            }
        }
        Cmd::Sync { from_dir } => {
            let from_dir = std::fs::canonicalize(&from_dir).unwrap_or(from_dir);
            if std::fs::canonicalize(&dir).ok().as_ref() == Some(&from_dir) {
                bail!("cannot sync a node with itself");
            }
            let mut src = DirSource::open(&from_dir)?;
            let r = sync::pull(&mut store, &me, &mut src, now)?;
            if cli.json {
                println!("{}", serde_json::to_string(&r)?);
            } else {
                let names = names(&store, &me)?;
                println!("synced from {}: {} new, {} duplicate", r.source, r.imported, r.duplicates);
                for a in &r.authors {
                    println!("  {:<12} +{} (head {})", label(&names, &a.author), a.imported, a.head);
                }
                for x in &r.rejected {
                    println!(
                        "  REJECTED {} seq {}: {}",
                        label(&names, &x.author),
                        x.seq.map(|s| s.to_string()).unwrap_or("?".into()),
                        x.reason
                    );
                }
                for a in &r.skipped_unpaired {
                    println!("  skipped unpaired author {}", short_id(a));
                }
            }
            if !r.rejected.is_empty() {
                std::process::exit(2);
            }
        }
    }
    Ok(())
}

fn names(store: &Store, me: &str) -> Result<HashMap<String, String>> {
    let mut m: HashMap<String, String> = store
        .peers()?
        .into_iter()
        .filter_map(|p| p.name.map(|n| (p.node_id, n)))
        .collect();
    m.insert(me.to_string(), "me".to_string());
    Ok(m)
}

fn label(names: &HashMap<String, String>, id: &str) -> String {
    names.get(id).cloned().unwrap_or_else(|| short_id(id).to_string())
}

fn print_one(store: &Store, me: &str, t: &Task, json: bool, verb: &str) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(t)?);
    } else {
        println!("{verb}: {}", t.task_id);
        print_table(store, me, std::slice::from_ref(t))?;
    }
    Ok(())
}

fn print_table(store: &Store, me: &str, tasks: &[Task]) -> Result<()> {
    if tasks.is_empty() {
        println!("no tasks");
        return Ok(());
    }
    let names = names(store, me)?;
    println!("{:<12}  {:<19}  {:<12}  {:<12}  TITLE (untrusted peer text)", "TASK", "STATE", "FROM", "TO");
    for t in tasks {
        let state = if t.expired {
            format!("{} (expired)", t.state.as_str())
        } else {
            t.state.as_str().to_string()
        };
        println!(
            "{:<12}  {:<19}  {:<12}  {:<12}  {}",
            short_id(&t.task_id),
            state,
            label(&names, &t.from),
            label(&names, &t.to),
            sanitize_for_terminal(&t.untrusted.title)
        );
    }
    Ok(())
}

fn ago(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s ago"),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86400 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86400),
    }
}
