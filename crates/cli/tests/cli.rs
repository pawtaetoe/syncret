// two devices on this machine driven through the syncret binary, relays off
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_syncret");

struct Device {
    home: PathBuf,
    data: PathBuf,
}

impl Device {
    fn new(root: &Path, name: &str) -> Self {
        let home = root.join(name);
        std::fs::create_dir_all(&home).unwrap();
        Self {
            data: home.join("data"),
            home,
        }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.arg("--data").arg(&self.data).args(args);
        cmd.env("HOME", &self.home).env_remove("XDG_DATA_HOME");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    // the node in the background, its log kept for a failing test to show
    fn start(&self) -> Running {
        let log = std::fs::File::create(self.home.join("node.log")).unwrap();
        Running(
            self.cmd(&["node", "--no-relays"])
                .stdout(Stdio::null())
                .stderr(log)
                .spawn()
                .unwrap(),
        )
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.home.join("node.log")).unwrap_or_default()
    }
}

// a node process killed when the test ends
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for(what: &str, devices: &[&Device], mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !check() {
        if Instant::now() > deadline {
            let logs: Vec<String> = devices.iter().map(|d| d.log()).collect();
            panic!(
                "timed out waiting for {what}, node logs:\n{}",
                logs.join("\n---\n")
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

const NOTES: &str = "[[item]]\nname = \"notes\"\nkind = \"file\"\nlinux = \"~/notes\"\nmacos = \"~/notes\"\nwindows = \"~/notes\"\n";

#[test]
fn two_devices_pair_and_sync_a_file_through_the_binary() {
    let root = tempfile::tempdir().unwrap();
    let pc = Device::new(root.path(), "pc");
    let laptop = Device::new(root.path(), "laptop");
    pc.ok(&["init", "--name", "pc"]);
    let _pc_node = pc.start();
    // the running node records its addresses for the ticket
    std::thread::sleep(Duration::from_secs(3));
    let ticket = pc.ok(&["pair", "--admin"]);
    let ticket = ticket.trim();
    assert!(ticket.starts_with("syncret-"));
    laptop.ok(&["join", ticket, "--name", "laptop", "--no-relays"]);
    let _laptop_node = laptop.start();

    let recipes = pc.home.join(".config/syncret/syncret.toml");
    std::fs::create_dir_all(recipes.parent().unwrap()).unwrap();
    std::fs::write(&recipes, NOTES).unwrap();
    std::fs::create_dir_all(pc.home.join("notes")).unwrap();
    std::fs::write(pc.home.join("notes/todo.txt"), "buy milk").unwrap();
    let arrived = laptop.home.join("notes/todo.txt");
    wait_for("the file on the laptop", &[&pc, &laptop], || {
        std::fs::read_to_string(&arrived).is_ok_and(|t| t == "buy milk")
    });

    wait_for("status to show the connection", &[&pc, &laptop], || {
        let status = pc.ok(&["status"]);
        status.contains("laptop") && status.contains("connected")
    });
    let status = pc.ok(&["status"]);
    assert!(
        status.contains("pc") && status.contains("this device"),
        "{status}"
    );
    assert!(
        status.contains("file:notes") && status.contains("up to date"),
        "{status}"
    );
    assert!(status.contains("file:recipes"), "{status}");
}

#[test]
fn errors_are_one_plain_line() {
    let root = tempfile::tempdir().unwrap();
    let pc = Device::new(root.path(), "pc");
    pc.ok(&["init", "--name", "pc"]);
    let out = pc.run(&["join", "syncret-garbage", "--name", "x", "--no-relays"]);
    assert!(!out.status.success());
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(err.trim().lines().count(), 1, "{err}");
    assert!(err.contains("damaged"), "{err}");

    let _node = pc.start();
    wait_for("the node to hold the folder", &[&pc], || {
        let out = pc.run(&["init", "--name", "again"]);
        String::from_utf8_lossy(&out.stderr).contains("in use")
    });
    let out = pc.run(&["node", "--no-relays"]);
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(!out.status.success());
    assert_eq!(err.trim().lines().count(), 1, "{err}");

    let stranger = Device::new(root.path(), "stranger");
    let out = stranger.run(&["status"]);
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("run init or join first"), "{err}");
}
