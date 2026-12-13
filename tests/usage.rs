mod common;

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::{Controller, Reply};
use serde_json::{Value, json};

const SECRET: &str = "usage-secret";
const PHONE: &str = "0f4b6c2e-1a2b-4c3d-8e9f-a0b1c2d3e4f1";
const DIRECT: &str = "0f4b6c2e-1a2b-4c3d-8e9f-a0b1c2d3e4f2";
const GUEST: &str = "0f4b6c2e-1a2b-4c3d-8e9f-a0b1c2d3e4f3";

fn connection(id: &str, source: &str, up: u64, down: u64, leaf: &str) -> Value {
    json!({
        "id": id,
        "metadata": {"network": "tcp", "sourceIP": source, "inboundName": "lan-tproxy"},
        "upload": up,
        "download": down,
        "chains": [leaf, "PROXY"],
        "rule": "MATCH",
    })
}

/// The first snapshot is the baseline. Every later one adds proxied and direct traffic.
fn snapshot(round: usize) -> Value {
    if round == 0 {
        return json!({
            "uploadTotal": 100,
            "downloadTotal": 1000,
            "connections": [
                connection(PHONE, "198.51.100.23", 10, 100, "香港 01"),
                connection(DIRECT, "198.51.100.23", 5, 5, "DIRECT"),
            ],
            "memory": 0,
        });
    }
    json!({
        "uploadTotal": 400,
        "downloadTotal": 5000,
        "connections": [
            connection(PHONE, "198.51.100.23", 110, 2100, "香港 01"),
            connection(DIRECT, "198.51.100.23", 25, 25, "DIRECT"),
            connection(GUEST, "198.51.100.99", 50, 500, "日本 02"),
        ],
        "memory": 0,
    })
}

struct Router {
    root: PathBuf,
    controller: Controller,
    snapshots: Arc<AtomicUsize>,
}

impl Router {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "wrt-proxy-usage-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for directory in ["etc/mihomo", "var/run", "tmp", "proc/net"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        let snapshots = Arc::new(AtomicUsize::new(0));
        let controller = {
            let snapshots = Arc::clone(&snapshots);
            Controller::start(SECRET, move |request| {
                if request.target != "/connections" {
                    return Reply::status(404);
                }
                let round = snapshots.fetch_add(1, Ordering::SeqCst);
                Reply::ok(snapshot(round).to_string())
            })
        };
        let router = Self {
            root,
            controller,
            snapshots,
        };
        router.write(
            "etc/mihomo/config.json",
            &json!({"external-controller": router.controller.address(), "secret": SECRET})
                .to_string(),
        );
        router.write("etc/TZ", "UTC0\n");
        router.write(
            "proc/net/arp",
            "IP address       HW type     Flags       HW address            Mask     Device\n\
             198.51.100.23    0x1         0x2         02:00:00:00:a1:b2     *        br-lan\n",
        );
        router.write(
            "tmp/dhcp.leases",
            "1765300000 02:00:00:00:a1:b2 198.51.100.23 MacBook-Pro 01:02:00:00:00:a1:b2\n",
        );
        router
    }

    fn write(&self, path: &str, text: &str) {
        fs::write(self.root.join(path), text).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"));
        command.arg("--router-root").arg(&self.root).args(args);
        command
    }

    fn sampler(&self) -> Child {
        self.command(&["usage", "run"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.command(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn wait_for_snapshots(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.snapshots.load(Ordering::SeqCst) < count {
            assert!(Instant::now() < deadline, "the sampler stopped polling");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Router {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn terminate(child: Child) -> Output {
    let pid = i32::try_from(child.id()).unwrap();
    // SAFETY: kill only sends a signal to the child this test started.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    child.wait_with_output().unwrap()
}

#[test]
fn the_sampler_ranks_proxied_bytes_by_device_and_saves_them_on_exit() {
    let router = Router::new();
    let empty = router.json(&["usage", "show"]);
    assert_eq!(
        empty,
        json!({"days": 1, "started": null, "sources": [], "missed": {"up": 0, "down": 0}})
    );

    let sampler = router.sampler();
    router.wait_for_snapshots(2);
    let second = router.command(&["usage", "run"]).output().unwrap();
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("已在运行"));
    let stopped = terminate(sampler);
    assert!(stopped.status.success(), "{stopped:?}");
    for copy in ["etc/wrt-proxy-usage.json", "var/run/wrt-proxy-usage.json"] {
        assert!(router.root.join(copy).is_file(), "{copy}");
    }

    let week = router.json(&["usage", "show", "--days", "7"]);
    assert_eq!(week["days"], 7);
    assert!(
        week["started"].as_str().unwrap().ends_with("+0000"),
        "{week}"
    );
    assert_eq!(
        week["sources"],
        json!([
            {"label": "MacBook-Pro", "ip": "198.51.100.23", "mac": "a1:b2", "up": 100, "down": 2000},
            {"label": "198.51.100.99", "ip": "198.51.100.99", "mac": null, "up": 50, "down": 500},
        ])
    );
    assert_eq!(week["missed"], json!({"up": 130, "down": 1480}));
    let today = router.json(&["tui-api", "v1", "device-usage", "1"]);
    assert_eq!(today["sources"], week["sources"]);
    assert_eq!(today["started"], week["started"]);

    fs::remove_file(router.root.join("var/run/wrt-proxy-usage.json")).unwrap();
    let restarted = router.sampler();
    router.wait_for_snapshots(router.snapshots.load(Ordering::SeqCst) + 1);
    assert!(terminate(restarted).status.success());
    let reloaded = router.json(&["usage", "show", "--days", "7"]);
    assert_eq!(reloaded, week);
}

#[test]
fn usage_show_rejects_a_window_outside_one_to_eight_days() {
    let router = Router::new();
    for days in ["0", "9", "x"] {
        let output = router
            .command(&["usage", "show", "--days", days])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{days}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("用法：wrt-proxy usage"));
    }
}
