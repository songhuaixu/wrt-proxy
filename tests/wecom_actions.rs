use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

const MEMBER_HELP_WITHOUT_STATUS: &str = "可用命令：分流状态。\n查询订阅、切换订阅 名称、查询分组、查询节点 [页码] [分组]、查询节点延迟 序号、更换节点 序号。";

struct Root(PathBuf);

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Root {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("wrt-wecom-actions-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        for dir in ["bin", "etc/init.d", "etc/ssl/certs", "var/run"] {
            fs::create_dir_all(path.join(dir)).unwrap();
        }
        let root = Self(path);
        fs::write(root.0.join("etc/ssl/certs/ca-certificates.crt"), b"fixture").unwrap();
        root.executable(
            "etc/rc.common",
            "#!/bin/sh\ncase \"$2\" in\n  running) test -f \"$WECOM_FIXTURE/running\";;\n  restart) touch \"$WECOM_FIXTURE/restarted\";;\n  *) exit 2;;\nesac\n",
        );
        fs::write(
            root.0.join("etc/init.d/wrt-proxy-wecom"),
            "#!/bin/sh /etc/rc.common\n# wrt-proxy-wecom managed\n",
        )
        .unwrap();
        root.executable(
            "bin/openssl",
            include_str!("fixtures/wecom-actions-peer.py"),
        );
        let config = root.config_path();
        fs::write(
            &config,
            r#"{"bot_id": "testbot", "secret": "test-secret", "user_id": "owner",
                "group": {"chat_id": "testgroup", "bot_name": "测试路由", "member_ids": ["owner", "teammate"]}}"#,
        )
        .unwrap();
        fs::set_permissions(config, fs::Permissions::from_mode(0o600)).unwrap();
        root
    }

    fn executable(&self, path: &str, body: &str) {
        let path = self.0.join(path);
        fs::write(&path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn config_path(&self) -> PathBuf {
        self.0.join("etc/wrt-proxy-wecom.json")
    }

    fn config(&self) -> Value {
        serde_json::from_slice(&fs::read(self.config_path()).unwrap()).unwrap()
    }

    fn command(&self, args: &[&str]) -> Command {
        let path = std::env::join_paths(
            std::iter::once(self.0.join("bin")).chain(
                std::env::var_os("PATH")
                    .iter()
                    .flat_map(std::env::split_paths),
            ),
        )
        .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"));
        command
            .arg("--router-root")
            .arg(&self.0)
            .arg("wecom")
            .args(args)
            .env("PATH", path)
            .env("WECOM_FIXTURE", &self.0)
            .env("WRT_PROXY_WECOM_TEST_ROOT", &self.0);
        command
    }

    fn wecom(&self, args: &[&str]) -> Output {
        self.command(args).stdin(Stdio::null()).output().unwrap()
    }

    fn status_replies(&self) -> HashMap<String, String> {
        let replies = self.0.join("replies.json");
        let _ = fs::remove_file(&replies);
        let mut bot = self
            .command(&["run"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !replies.is_file() && Instant::now() < deadline && bot.try_wait().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(20));
        }
        let stderr = stop(bot);
        let bytes = fs::read(&replies).unwrap_or_else(|_| panic!("bot did not answer: {stderr}"));
        serde_json::from_slice(&bytes).unwrap()
    }
}

fn stop(mut bot: std::process::Child) -> String {
    if bot.try_wait().unwrap().is_none() {
        // SAFETY: bot still owns the child process and its PID.
        unsafe { libc::kill(bot.id().try_into().unwrap(), libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline && bot.try_wait().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = bot.kill();
    }
    let output = bot.wait_with_output().unwrap();
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn text(output: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn row<'a>(listing: &'a str, id: &str) -> (&'a str, &'a str) {
    let line = listing
        .lines()
        .find(|line| line.split_whitespace().next() == Some(id))
        .unwrap_or_else(|| panic!("{id} missing in {listing}"));
    let mut cells = line.split_whitespace().rev();
    let default = cells.next().unwrap();
    (cells.next().unwrap(), default)
}

#[test]
fn set_rewrites_the_config_privately_and_reloads_only_a_running_service() {
    let root = Root::new("set");
    let saved = root.wecom(&["actions", "set", "node.switch", "admin"]);
    assert!(saved.status.success(), "{saved:?}");
    assert!(!root.0.join("restarted").exists());
    let config = root.config();
    assert_eq!(
        config["actions"],
        serde_json::json!({"node.switch": "admin"})
    );
    assert_eq!(config["secret"], "test-secret");
    assert_eq!(config["group"]["member_ids"][1], "teammate");
    let mode = fs::metadata(root.config_path())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    fs::write(root.0.join("running"), b"").unwrap();
    let reloaded = root.wecom(&["actions", "set", "status", "off"]);
    assert!(reloaded.status.success(), "{reloaded:?}");
    assert!(root.0.join("restarted").exists());
    assert_eq!(
        root.config()["actions"],
        serde_json::json!({"status": "off", "node.switch": "admin"})
    );

    let before = fs::read(root.config_path()).unwrap();
    for args in [
        ["actions", "set", "shell.run", "members"],
        ["actions", "set", "status", "everyone"],
    ] {
        let rejected = root.wecom(&args);
        assert!(!rejected.status.success(), "{args:?} was accepted");
    }
    assert_eq!(fs::read(root.config_path()).unwrap(), before);
}

#[test]
fn listing_shows_current_and_default_values_and_hides_vpn_without_a_client() {
    let root = Root::new("list");
    assert!(
        root.wecom(&["actions", "set", "status", "off"])
            .status
            .success()
    );
    let (listing, _) = text(&root.wecom(&["actions"]));
    assert_eq!(row(&listing, "status"), ("off", "members"));
    assert_eq!(row(&listing, "webhook.test"), ("admin", "admin"));
    assert_eq!(row(&listing, "vpn.connect"), ("off", "members"));
    assert!(listing.contains("l2tp-ipsec-client"), "{listing}");

    root.executable("etc/init.d/l2tp-ipsec-client", "#!/bin/sh\nexit 2\n");
    let (listing, _) = text(&root.wecom(&["actions"]));
    assert_eq!(row(&listing, "vpn.connect"), ("members", "members"));
    assert!(!listing.contains("l2tp-ipsec-client"), "{listing}");
}

#[test]
fn a_bad_actions_entry_stops_the_config_from_loading() {
    let root = Root::new("invalid");
    fs::write(
        root.config_path(),
        r#"{"bot_id": "testbot", "secret": "test-secret", "user_id": "owner", "actions": {"status": "sometimes"}}"#,
    )
    .unwrap();
    let (_, error) = text(&root.wecom(&["actions"]));
    assert!(error.contains("actions 无效"), "{error}");
}

#[test]
fn the_configured_value_decides_who_in_the_group_may_ask_for_status() {
    let root = Root::new("bot");
    let teammate_and_owner = |value: &str| {
        assert!(
            root.wecom(&["actions", "set", "status", value])
                .status
                .success()
        );
        let replies = root.status_replies();
        (replies["teammate"].clone(), replies["owner"].clone())
    };

    let (teammate, owner) = teammate_and_owner("members");
    assert!(
        teammate.contains("分流 · ") && owner.contains("分流 · "),
        "{teammate} / {owner}"
    );

    let (teammate, owner) = teammate_and_owner("admin");
    assert_eq!(teammate, "此操作需要路由器管理员权限。");
    assert!(owner.contains("分流 · "), "{owner}");

    let (teammate, owner) = teammate_and_owner("off");
    assert_eq!(teammate, MEMBER_HELP_WITHOUT_STATUS);
    assert_eq!(owner, MEMBER_HELP_WITHOUT_STATUS);
}
