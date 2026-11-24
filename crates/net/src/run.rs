use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use notify_debouncer_full::notify::RecursiveMode;
use notify_debouncer_full::{DebounceEventResult, new_debouncer};
use syncret_core::recipe::{self, Recipe};
use syncret_core::{Item, Os};

use crate::host::Host;
use crate::{Error, peers};

// the item every device shares its recipes file through
pub const RECIPES: &str = "file:recipes";

// looks up an environment variable for recipe paths
pub type Env = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

// what a running node reads its items from
#[derive(Clone)]
pub struct Settings {
    pub recipes: PathBuf,
    pub device: String,
    pub env: Env,
    // quiet time before a burst of writes becomes one capture
    pub debounce: Duration,
    // how often every item is captured in case the watcher missed a change
    pub rescan: Duration,
}

impl Settings {
    // the recipes file under the home folder, with the real environment
    pub fn standard(device: &str) -> Result<Self, Error> {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .map_err(|_| Error::Refused("no home folder set".into()))?;
        Ok(Self {
            recipes: Path::new(&home).join(".config/syncret/syncret.toml"),
            device: device.to_owned(),
            env: Arc::new(|name| std::env::var(name).ok()),
            debounce: Duration::from_millis(500),
            rescan: Duration::from_secs(300),
        })
    }
}

// the recipes file itself as a file item
fn recipes_item(path: &Path) -> Item {
    let text = path.to_string_lossy().into_owned();
    let recipe = Recipe {
        name: "recipes".into(),
        kind: "file".into(),
        linux: Some(text.clone()),
        windows: Some(text.clone()),
        macos: Some(text),
        ignore: Vec::new(),
        devices: Vec::new(),
        mode: None,
        glob: None,
        run: None,
        target: None,
        capture: Default::default(),
    };
    Item {
        id: RECIPES.into(),
        kind: "file".into(),
        path: Some(path.to_path_buf()),
        ignore: Vec::new(),
        mode: None,
        recipe,
    }
}

// the items for this device and why any recipe was skipped
pub fn load_items(settings: &Settings) -> Result<(Vec<Item>, Vec<String>), Error> {
    let mut items = vec![recipes_item(&settings.recipes)];
    let mut skipped = Vec::new();
    let text = match std::fs::read_to_string(&settings.recipes) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((items, skipped)),
        Err(e) => return Err(e.into()),
    };
    for recipe in recipe::parse(&text)? {
        let resolved = recipe.resolve(Os::current(), &settings.device, &*settings.env);
        match resolved {
            Ok(item) if item.id == RECIPES => skipped.push("the name recipes is taken".into()),
            Ok(item) if syncret_engine::kind(&item.kind).is_err() => {
                skipped.push(format!("{} needs a kind not built yet", item.id));
            }
            Ok(item) => items.push(item),
            Err(why) => skipped.push(why),
        }
    }
    Ok((items, skipped))
}

// captures every item, pushing what changed
async fn rescan(host: &Host, items: &[Item]) {
    let mut changed = Vec::new();
    for item in items {
        if let Ok(Some(_)) = host.node().rescan(item).await {
            changed.push(item.id.clone());
        }
    }
    if let Ok(heads) = host.heads_of(&changed)
        && !changed.is_empty()
    {
        host.changed(heads);
    }
}

// where to watch so edits to item show up, even saves that replace the file
fn watch_point(item: &Item) -> Option<(PathBuf, RecursiveMode)> {
    let path = item.path.as_ref()?;
    if path.is_dir() {
        return Some((path.clone(), RecursiveMode::Recursive));
    }
    path.ancestors()
        .skip(1)
        .find(|p| p.is_dir())
        .map(|p| (p.to_path_buf(), RecursiveMode::NonRecursive))
}

// whether a change at changed concerns item
fn touches(item: &Item, changed: &Path) -> bool {
    item.path
        .as_ref()
        .is_some_and(|p| changed.starts_with(p) || p.starts_with(changed))
}

// runs a node: catch up on start, then serve, sync with peers and watch items until stopped
pub async fn run(host: Arc<Host>, settings: Settings) -> Result<(), Error> {
    let (items, _) = load_items(&settings)?;
    host.set_items(items.clone());
    // changes made while the node was stopped
    rescan(&host, &items).await;
    tokio::spawn(host.clone().serve());
    tokio::spawn(peers::run(host.clone()));
    // versions stored before a restart and not yet applied
    host.reconcile().await?;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DebounceEventResult>();
    let mut debouncer = new_debouncer(settings.debounce, None, move |result| {
        let _ = tx.send(result);
    })
    .map_err(|e| Error::Refused(format!("cannot watch files: {e}")))?;
    let mut watching: BTreeSet<(PathBuf, bool)> = BTreeSet::new();
    let mut rescan_tick = tokio::time::interval(settings.rescan);
    rescan_tick.tick().await;
    loop {
        // watch where items are now, as applies and edits create folders
        let wanted: BTreeSet<(PathBuf, bool)> = host
            .items()
            .iter()
            .filter_map(watch_point)
            .map(|(p, mode)| (p, mode == RecursiveMode::Recursive))
            .collect();
        for (path, _) in watching.difference(&wanted) {
            let _ = debouncer.unwatch(path);
        }
        for (path, recursive) in wanted.difference(&watching) {
            let mode = if *recursive {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            let _ = debouncer.watch(path, mode);
        }
        watching = wanted;

        tokio::select! {
            batch = rx.recv() => {
                let Some(batch) = batch else { return Ok(()) };
                // a watcher error is covered by the next rescan
                let paths: Vec<PathBuf> = batch
                    .unwrap_or_default()
                    .into_iter()
                    .flat_map(|e| e.event.paths)
                    .collect();
                let before: Vec<String> = host.items().into_iter().map(|i| i.id).collect();
                let recipes = recipes_item(&settings.recipes);
                if paths.iter().any(|p| touches(&recipes, p)) {
                    // a broken recipes file keeps the items already loaded
                    if let Ok((items, _)) = load_items(&settings) {
                        host.set_items(items);
                    }
                }
                // items new from the recipes are captured whole, the rest where touched
                let touched: Vec<Item> = host
                    .items()
                    .into_iter()
                    .filter(|item| {
                        !before.contains(&item.id) || paths.iter().any(|p| touches(item, p))
                    })
                    .collect();
                rescan(&host, &touched).await;
                // an item new to this device may already have versions to apply
                host.reconcile().await?;
            }
            _ = rescan_tick.tick() => rescan(&host, &host.items()).await,
        }
    }
}
