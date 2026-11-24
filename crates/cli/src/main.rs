use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand};
use syncret_core::{NodeId, NodeKey};
use syncret_engine::Node;
use syncret_net::iroh::{IrohTransport, Options};
use syncret_net::pair::{self, TICKET_TTL};
use syncret_net::run::{self, Settings};
use syncret_net::{Config, Host, PeerStatus, Ticket, Transport, now_ms, vault};
use syncret_store::Meta;

// settings the running node keeps for the commands that cannot open it
const NAME: &str = "name";
const OWN_ADDRS: &str = "own_addrs";
const PEERS: &str = "peers";
const MERGES: &str = "merges";

// the command line for one device
#[derive(Parser)]
#[command(
    name = "syncret",
    version,
    about = "Sync your settings between your own devices"
)]
struct Cli {
    #[arg(
        long,
        global = true,
        help = "Where this device keeps its key and history"
    )]
    data: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "Start a new vault on this device, which becomes its first admin")]
    Init {
        #[arg(long)]
        name: String,
    },
    #[command(about = "Make a one-time ticket that lets another device join")]
    Pair {
        #[arg(help = "Let the new device add and remove devices too", long)]
        admin: bool,
    },
    #[command(about = "Join a vault with a ticket from one of its admins")]
    Join {
        ticket: String,
        #[arg(long)]
        name: String,
        #[command(flatten)]
        net: NetArgs,
    },
    #[command(about = "Run this device, syncing until stopped")]
    Node {
        #[arg(
            help = "The recipes file, ~/.config/syncret/syncret.toml by default",
            long
        )]
        recipes: Option<PathBuf>,
        #[command(flatten)]
        net: NetArgs,
    },
    #[command(about = "Show members, peers and items")]
    Status,
}

#[derive(clap::Args)]
struct NetArgs {
    #[arg(help = "Use only the local network and VPN, no relays", long)]
    no_relays: bool,
    #[arg(
        help = "A fixed UDP port, so other devices find this one again after a restart",
        long
    )]
    port: Option<u16>,
}

impl NetArgs {
    fn options(&self) -> Options {
        Options {
            relays: !self.no_relays,
            port: self.port,
            mdns: true,
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "syncret=info,syncret_net=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    match runtime.block_on(command(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("error: {why}");
            ExitCode::FAILURE
        }
    }
}

// the default data folder beside the other per user data
fn default_data() -> Result<PathBuf, String> {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        return Ok(Path::new(&xdg).join("syncret/node"));
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map_err(|_| "no home folder set, pass --data".to_string())?;
    Ok(Path::new(&home).join(".local/share/syncret/node"))
}

async fn command(cli: Cli) -> Result<(), String> {
    let data = cli.data.map_or_else(default_data, Ok)?;
    match cli.command {
        Command::Init { name } => init(&data, &name),
        Command::Pair { admin } => issue(&data, admin),
        Command::Join { ticket, name, net } => join(&data, &ticket, &name, &net).await,
        Command::Node { recipes, net } => node(&data, recipes, &net).await,
        Command::Status => status(&data),
    }
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn init(data: &Path, name: &str) -> Result<(), String> {
    let node = Node::open(data).map_err(text)?;
    let id = vault::init(&node, name).map_err(text)?;
    node.meta()
        .set_setting(NAME, name.as_bytes())
        .map_err(text)?;
    println!("Started vault {id} with {name} as its admin.");
    println!("Next: list items in ~/.config/syncret/syncret.toml, run `syncret node`,");
    println!("then `syncret pair` to add another device.");
    Ok(())
}

// opens only the store, so it works while the node runs
fn open_meta(data: &Path) -> Result<Meta, String> {
    if !data.join("meta.db").exists() {
        return Err(format!(
            "no device at {}, run init or join first",
            data.display()
        ));
    }
    Meta::open(data).map_err(text)
}

fn own_id(data: &Path) -> Result<NodeId, String> {
    let bytes = std::fs::read(data.join("node.key")).map_err(text)?;
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| "the node key is damaged".to_string())?;
    Ok(NodeKey::from_bytes(&bytes).id())
}

fn issue(data: &Path, admin: bool) -> Result<(), String> {
    let mut meta = open_meta(data)?;
    let addrs: Vec<String> = meta
        .setting(OWN_ADDRS)
        .map_err(text)?
        .and_then(|b| postcard::from_bytes(&b).ok())
        .unwrap_or_default();
    let ticket =
        pair::issue(&mut meta, own_id(data)?, addrs, admin, now_ms(), TICKET_TTL).map_err(text)?;
    println!("{}", ticket.encode());
    eprintln!(
        "On the new device run: syncret join <ticket> --name <device name>\n\
         The ticket works once, for 10 minutes, while `syncret node` runs here."
    );
    Ok(())
}

async fn join(data: &Path, ticket: &str, name: &str, net: &NetArgs) -> Result<(), String> {
    let ticket = Ticket::decode(ticket).map_err(text)?;
    let node = Arc::new(Node::open(data).map_err(text)?);
    let transport = IrohTransport::bind(node.clone(), &net.options())
        .await
        .map_err(text)?;
    let joined = pair::join(
        &node,
        transport.as_ref(),
        &ticket,
        name,
        Duration::from_secs(60),
        now_ms(),
    )
    .await
    .map_err(text)?;
    node.meta()
        .set_setting(NAME, name.as_bytes())
        .map_err(text)?;
    transport.close().await;
    println!(
        "Joined vault {} with {} devices. Next: run `syncret node`.",
        joined.id(),
        joined.members().active().count()
    );
    Ok(())
}

async fn node(data: &Path, recipes: Option<PathBuf>, net: &NetArgs) -> Result<(), String> {
    let node = Arc::new(Node::open(data).map_err(text)?);
    let name = node
        .meta()
        .setting(NAME)
        .map_err(text)?
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let transport = IrohTransport::bind(node.clone(), &net.options())
        .await
        .map_err(text)?;
    let host = Host::new(node.clone(), transport.clone(), Config::default()).map_err(text)?;
    let mut settings = Settings::standard(&name).map_err(text)?;
    if let Some(recipes) = recipes {
        settings.recipes = recipes;
    }
    tracing::info!(device = %name, recipes = %settings.recipes.display(), "node running");
    tokio::spawn(keep_status(host.clone(), transport.clone()));
    tokio::select! {
        result = run::run(host, settings) => result.map_err(text)?,
        _ = tokio::signal::ctrl_c() => tracing::info!("stopping"),
    }
    transport.close().await;
    Ok(())
}

// writes what only the running node knows, for pair and status
async fn keep_status(host: Arc<Host>, transport: Arc<IrohTransport>) {
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    loop {
        tick.tick().await;
        let peers: Vec<(NodeId, PeerStatus)> = host.status().into_iter().collect();
        let mut meta = host.node().meta();
        let saves = [
            (OWN_ADDRS, postcard::to_stdvec(&transport.addrs())),
            (PEERS, postcard::to_stdvec(&peers)),
            (MERGES, postcard::to_stdvec(&host.needs_merge())),
        ];
        for (key, bytes) in saves {
            if let Ok(bytes) = bytes {
                let _ = meta.set_setting(key, &bytes);
            }
        }
    }
}

fn status(data: &Path) -> Result<(), String> {
    let meta = open_meta(data)?;
    let me = own_id(data)?;
    let vault = vault::load(&meta)
        .map_err(text)?
        .ok_or("this device is not in a vault yet")?;
    let peers: Vec<(NodeId, PeerStatus)> = meta
        .setting(PEERS)
        .map_err(text)?
        .and_then(|b| postcard::from_bytes(&b).ok())
        .unwrap_or_default();
    println!("Vault {}", vault.id());
    println!("\nDevices");
    for member in vault.members().all() {
        let role = if member.revoked.is_some() {
            "removed"
        } else if member.admin {
            "admin"
        } else {
            "member"
        };
        let link = if member.node == me {
            "this device".to_string()
        } else {
            match peers.iter().find(|(id, _)| *id == member.node) {
                Some((_, s)) if s.connected => "connected".into(),
                Some((_, s)) => format!(
                    "not reachable: {}",
                    s.last_error.as_deref().unwrap_or("unknown")
                ),
                None => "not seen yet".into(),
            }
        };
        println!("  {:<16} {:<8} {}", member.name, role, link);
    }
    let merges: Vec<String> = meta
        .setting(MERGES)
        .map_err(text)?
        .and_then(|b| postcard::from_bytes(&b).ok())
        .unwrap_or_default();
    println!("\nItems");
    let items: Vec<String> = meta
        .items()
        .map_err(text)?
        .into_iter()
        .filter(|i| i != vault::MEMBERS)
        .collect();
    if items.is_empty() {
        println!("  none yet, list them in ~/.config/syncret/syncret.toml");
    }
    for item in items {
        let heads = meta.heads(&item).map_err(text)?;
        let applied = meta.local(&item).map_err(text)?;
        let state = match heads.as_slice() {
            [head] if applied.as_ref() == Some(head) => "up to date".to_string(),
            [_] => "waiting to apply".to_string(),
            _ if merges.contains(&item) => format!("{} versions to merge", heads.len()),
            _ => format!("{} heads", heads.len()),
        };
        let head = heads
            .first()
            .map(|h| h.id().to_string()[..12].to_string())
            .unwrap_or_default();
        println!("  {item:<32} {head}  {state}");
    }
    Ok(())
}
