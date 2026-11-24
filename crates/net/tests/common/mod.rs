// shared setup for tests on the fake network
#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use syncret_engine::Node;
use syncret_net::fake::{FakeNet, FakeTransport};
use syncret_net::pair::{self, TICKET_TTL};
use syncret_net::{Host, Ticket, Transport, now_ms, vault};

pub const TIMEOUT: Duration = Duration::from_secs(2);

// short waits so failures and retries show up quickly
pub fn config() -> syncret_net::Config {
    syncret_net::Config {
        timeout: Duration::from_millis(300),
        backoff_min: Duration::from_millis(50),
        backoff_max: Duration::from_millis(400),
        resync: Duration::from_secs(3600),
        keepalive: Duration::from_millis(100),
        members_poll: Duration::from_millis(50),
    }
}

// one device with its own data folder on the fake network
pub struct Device {
    pub dir: tempfile::TempDir,
    pub node: Arc<Node>,
    pub transport: Arc<FakeTransport>,
}

impl Device {
    pub fn new(net: &FakeNet) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let node = Arc::new(Node::open(&dir.path().join("data")).unwrap());
        let transport = Arc::new(net.join(node.id()));
        Self {
            dir,
            node,
            transport,
        }
    }

    // a host answering on the network
    pub fn serve(&self) -> Arc<Host> {
        let host = Host::new(self.node.clone(), self.transport.clone(), config()).unwrap();
        tokio::spawn(host.clone().serve());
        host
    }

    pub fn ticket(&self, admin: bool) -> Ticket {
        pair::issue(
            &mut self.node.meta(),
            self.node.id(),
            vec![],
            admin,
            now_ms(),
            TICKET_TTL,
        )
        .unwrap()
    }

    pub async fn join(
        &self,
        ticket: &Ticket,
        name: &str,
    ) -> Result<vault::Vault, syncret_net::Error> {
        pair::join(
            &self.node,
            self.transport.as_ref(),
            ticket,
            name,
            TIMEOUT,
            now_ms(),
        )
        .await
    }
}

// a first device that started a vault and serves it
pub fn admin(net: &FakeNet) -> (Device, Arc<Host>) {
    let device = Device::new(net);
    vault::init(&device.node, "pc").unwrap();
    let host = device.serve();
    (device, host)
}

impl Device {
    // a new version of item on this device, with made up content
    pub fn edit(&self, item: &str, parents: &[&syncret_core::Version]) -> syncret_core::Version {
        let content = syncret_core::Hash::of(&self.node.tick().wall_ms.to_le_bytes());
        let parents = parents.iter().map(|v| v.id()).collect();
        let version = self.node.sign(item, parents, content, vec![]);
        self.node.insert(&version).unwrap();
        version
    }

    // the head ids of every item, for comparing two devices
    pub fn all_heads(&self) -> Vec<(String, Vec<syncret_core::Hash>)> {
        let meta = self.node.meta();
        meta.items()
            .unwrap()
            .into_iter()
            .map(|item| {
                let mut heads: Vec<_> = meta.heads(&item).unwrap().iter().map(|v| v.id()).collect();
                heads.sort();
                (item, heads)
            })
            .collect()
    }
}

// a vault of an admin and a second admin, both serving
pub async fn pair_of(net: &FakeNet) -> (Device, Arc<Host>, Device, Arc<Host>) {
    let (pc, pc_host) = admin(net);
    let laptop = Device::new(net);
    laptop.join(&pc.ticket(true), "laptop").await.unwrap();
    let laptop_host = laptop.serve();
    (pc, pc_host, laptop, laptop_host)
}

// waits until check holds, failing after a few seconds
pub async fn eventually(mut check: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !check() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition never held"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// a file item at a folder under this device's temp dir
pub fn file_item(device: &Device, name: &str) -> syncret_core::Item {
    let path = device.dir.path().join(name);
    let text = format!(
        "[[item]]\nname = \"{name}\"\nkind = \"file\"\nlinux = \"{}\"\nmacos = \"{0}\"\nwindows = \"{0}\"\n",
        path.display()
    );
    syncret_core::recipe::parse(&text).unwrap()[0]
        .resolve(syncret_core::Os::current(), "any", &|_| None)
        .unwrap()
}

pub fn write(item: &syncret_core::Item, rel: &str, bytes: &[u8]) {
    let path = item.path.as_ref().unwrap().join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

// how many blobs a device holds
pub fn blob_count(device: &Device) -> usize {
    let root = device.node.data().join("blobs");
    std::fs::read_dir(root)
        .unwrap()
        .map(|d| std::fs::read_dir(d.unwrap().path()).unwrap().count())
        .sum()
}

impl Device {
    // a host that serves and keeps a loop per peer
    pub fn run(&self) -> Arc<Host> {
        let host = self.serve();
        tokio::spawn(syncret_net::peers::run(host.clone()));
        host
    }

    // an edit on this device pushed to its peers, as the watcher will do
    pub fn edit_and_push(&self, host: &Host, item: &str) -> syncret_core::Version {
        let parents = self.node.heads(item).unwrap();
        let parents: Vec<&syncret_core::Version> = parents.iter().collect();
        let version = self.edit(item, &parents);
        host.changed(host.heads_of(&[item.to_string()]).unwrap());
        version
    }

    pub fn has(&self, version: &syncret_core::Version) -> bool {
        self.node.meta().get(&version.id()).unwrap().is_some()
    }
}

// a vault of count devices, the first an admin, all joined but none serving
pub async fn vault_of(net: &FakeNet, count: usize) -> Vec<Device> {
    let first = Device::new(net);
    vault::init(&first.node, "d0").unwrap();
    let mut devices = vec![first];
    for i in 1..count {
        let device = Device::new(net);
        let ticket = devices[0].ticket(true);
        // the admin answers this one pair request by hand, so no host keeps running
        let admin = devices[0].node.clone();
        let transport = devices[0].transport.clone();
        let answer = tokio::spawn(async move {
            let mut incoming = transport.accept().await.unwrap();
            let vault = std::sync::Mutex::new(vault::load(&admin.meta()).unwrap().unwrap());
            pair::answer(&admin, &vault, &mut incoming.stream, now_ms())
                .await
                .unwrap();
        });
        device.join(&ticket, &format!("d{i}")).await.unwrap();
        answer.await.unwrap();
        devices.push(device);
    }
    devices
}

// every file under a folder with its bytes, for comparing two disks
pub fn tree(root: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, std::fs::read(&path).unwrap()));
            }
        }
    }
    out.sort();
    out
}

impl Device {
    // a home folder of its own, so recipes with ~ land under this device
    pub fn home(&self) -> std::path::PathBuf {
        self.dir.path().join("home")
    }

    pub fn settings(&self) -> syncret_net::run::Settings {
        let home = self.home();
        let lookup = home.to_string_lossy().into_owned();
        syncret_net::run::Settings {
            recipes: home.join(".config/syncret/syncret.toml"),
            device: "any".into(),
            env: Arc::new(move |name| {
                (name == "HOME" || name == "USERPROFILE").then(|| lookup.clone())
            }),
            debounce: Duration::from_millis(100),
            rescan: Duration::from_secs(3600),
        }
    }

    pub fn write_recipes(&self, text: &str) {
        let path = self.settings().recipes;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    // the whole node, watching included
    pub fn start(&self) -> Arc<Host> {
        let host = Host::new(self.node.clone(), self.transport.clone(), config()).unwrap();
        tokio::spawn(syncret_net::run::run(host.clone(), self.settings()));
        host
    }

    // how many versions an item has
    pub fn version_count(&self, item: &str) -> usize {
        let meta = self.node.meta();
        meta.heads(item)
            .unwrap()
            .iter()
            .flat_map(|h| meta.ancestors(&h.id()).unwrap())
            .collect::<std::collections::HashSet<_>>()
            .len()
    }
}

pub const NOTES: &str = "[[item]]\nname = \"notes\"\nkind = \"file\"\nlinux = \"~/notes\"\nmacos = \"~/notes\"\nwindows = \"~/notes\"\n";
