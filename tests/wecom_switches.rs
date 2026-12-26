mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use common::{Controller, Reply};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Each test drives a real daemon on its 15 s sampling clock; running two at once starves both.
static SERIAL: Mutex<()> = Mutex::new(());

struct Fixture {
    _serial: MutexGuard<'static, ()>,
    root: PathBuf,
    stage: Arc<AtomicUsize>,
    controller: Controller,
    bot: Option<Child>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(mut bot) = self.bot.take() {
            let _ = bot.kill();
            let _ = bot.wait();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn announces_manual_switches_but_only_the_outages_of_automatic_ones() {
    let mut fixture = Fixture::start(switch_route);
    fixture.wait(|| fixture.snapshots() >= 1);
    assert!(fixture.messages().is_empty());
    assert_eq!(fixture.probes(), 0);

    fixture.stage.store(1, Relaxed);
    fixture.wait(|| !fixture.messages().is_empty());
    let initial = fixture.messages();
    assert_eq!(initial.len(), 1, "{initial:?}");
    assert!(initial[0].contains("节点已切换"));
    assert!(initial[0].contains("分组 · SELECT"));
    assert!(initial[0].contains("原因 · 手动切换"));
    assert!(
        initial[0].contains("旧节点 · old · 评分 87 分 · 延迟 41 ms"),
        "{}",
        initial[0]
    );
    assert!(
        initial[0].contains("新节点 · new · 评分 62 分 · 延迟 55 ms"),
        "{}",
        initial[0]
    );
    assert!(initial[0].contains("切换时间"));
    // The same failed probe covers both groups. Neither the first failure nor
    // its retry one sampling interval later should send an outage.
    assert_eq!(fixture.probes(), 1);
    fixture.wait(|| fixture.snapshots() >= 5);
    assert_eq!(fixture.messages(), initial);
    assert_eq!(fixture.probes(), 2);
    fixture.wait(|| fixture.messages().len() >= 2);
    let messages = fixture.messages();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(messages[1].contains("分组出口中断"));
    assert!(messages[1].contains("AUTO") && messages[1].contains("SELECT"));

    fixture.stage.store(2, Relaxed);
    fixture.wait(|| fixture.messages().len() >= 3);
    let messages = fixture.messages();
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert!(messages[2].contains("分组出口已恢复"));
    assert!(messages[2].contains("AUTO") && messages[2].contains("SELECT"));
    let journal = fixture.journal();
    let operations: Vec<_> = journal
        .iter()
        .filter(|row| row["label"] == "节点切换")
        .collect();
    assert_eq!(operations.len(), 1);
    assert!(
        operations[0]["detail"]
            .as_str()
            .unwrap()
            .contains("分组 · SELECT\n旧节点 · old\n新节点 · new")
    );
    let faults: Vec<_> = journal
        .iter()
        .filter(|row| row["fault"]["phase"] == "Recovered")
        .collect();
    assert_eq!(faults.len(), 2);
    assert_ne!(faults[0]["id"], faults[1]["id"]);

    fixture.stage.store(3, Relaxed);
    let before = fixture.snapshots();
    fixture.wait(|| fixture.messages().len() >= 4);
    fixture.wait(|| fixture.snapshots() >= before + 3);
    let messages = fixture.messages();
    assert_eq!(messages.len(), 4, "{messages:?}");
    assert!(messages[3].contains("节点已切换"));
    assert!(messages[3].contains("分组 · SELECT"));
    assert!(messages[3].contains("新节点 · third · 评分 暂无评分 · 延迟 未测"));
    fixture.stop_bot();
    let requests = fixture.controller.requests();
    assert!(
        requests.iter().all(|request| request.method == "GET"
            && request.authorization.as_deref() == Some("Bearer mock-token")
            && switch_route(&request.target, 0).is_some()),
        "{requests:?}"
    );
}

#[test]
fn managed_auto_leaf_moves_do_not_claim_a_manual_switch() {
    let mut fixture = Fixture::start_managed(managed_switch_route);
    fixture.wait(|| fixture.snapshots() >= 1);
    fixture.stage.store(1, Relaxed);
    let before = fixture.snapshots();
    fixture.wait(|| fixture.snapshots() >= before + 2);
    assert!(
        fixture
            .messages()
            .iter()
            .all(|message| !message.contains("节点已切换")),
        "internal automatic moves must not be reported as manual"
    );
    assert_eq!(fixture.requests_to(|target| target.contains("/delay?")), 0);
    fixture.stage.store(2, Relaxed);
    fixture.wait(|| {
        fixture
            .messages()
            .iter()
            .any(|message| message.contains("原因 · 手动切换"))
    });
    fixture.stop_bot();
    let switches: Vec<_> = fixture
        .journal()
        .into_iter()
        .filter(|record| record["label"] == "节点切换")
        .collect();
    assert_eq!(switches.len(), 1);
}

/// `wrt-proxy subscription update` and `vpn socks enable|disable` restart Mihomo. Until the
/// provider loads, every group that uses it holds only Mihomo's `COMPATIBLE` placeholder. That
/// gap is not an outlet failure, and when the old selection comes back nothing changed.
#[test]
fn a_mihomo_restart_that_briefly_shows_compatible_sends_no_alert() {
    let fixture = Fixture::start(restart_route);
    fixture.wait(|| fixture.snapshots() >= 1);

    fixture.stage.store(LOADING, Relaxed);
    let loading = fixture.snapshots();
    // Two controller reads after the restart: the scan that sees the placeholder has finished.
    fixture.wait(|| fixture.snapshots() >= loading + 2);

    fixture.stage.store(LOADED, Relaxed);
    let loaded = fixture.snapshots();
    fixture.wait(|| fixture.snapshots() > loaded);
    thread::sleep(Duration::from_secs(3));

    let faults: Vec<_> = fixture
        .journal()
        .into_iter()
        .filter(|row| row["kind"]["Fault"]["service"] == 3)
        .collect();
    assert!(
        faults.is_empty(),
        "restart gap recorded as a fault: {faults:#?}"
    );
    let messages = fixture.messages();
    assert!(
        messages.is_empty(),
        "restart gap pushed messages: {messages:#?}"
    );
}

/// A restart can also skip the placeholder: the provider loads at once, and every automatic
/// group starts on its first member before Mihomo has tested any node. That untested default is
/// no outlet either. Once tested, Mihomo moves back to the live node and nothing was down.
#[test]
fn a_mihomo_restart_that_starts_on_an_untested_node_sends_no_alert() {
    let fixture = Fixture::start(untested_route);
    fixture.wait(|| fixture.snapshots() >= 1);

    fs::rename(
        fixture.root.join("proc/4242"),
        fixture.root.join("proc/4343"),
    )
    .unwrap();
    fixture.stage.store(UNTESTED, Relaxed);
    let untested = fixture.snapshots();
    fixture.wait(|| fixture.snapshots() >= untested + 2);

    fixture.stage.store(TESTED, Relaxed);
    let tested = fixture.snapshots();
    fixture.wait(|| fixture.snapshots() > tested);
    thread::sleep(Duration::from_secs(3));

    let faults: Vec<_> = fixture
        .journal()
        .into_iter()
        .filter(|row| row["kind"]["Fault"]["service"] == 3)
        .collect();
    assert!(
        faults.is_empty(),
        "untested default recorded as a fault: {faults:#?}"
    );
    let messages = fixture.messages();
    assert!(
        messages.is_empty(),
        "untested default pushed messages: {messages:#?}"
    );
}

/// The controller's answer for a request target at a test stage, or `None` for a request the
/// daemon should not make.
type Route = fn(&str, usize) -> Option<(u16, Value)>;

impl Fixture {
    fn start(route: Route) -> Self {
        Self::start_with_mode(route, false)
    }

    fn start_managed(route: Route) -> Self {
        Self::start_with_mode(route, true)
    }

    fn start_with_mode(route: Route, managed: bool) -> Self {
        let serial = SERIAL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("wrt-switches-{}-{stamp}", std::process::id()));
        for directory in [
            "bin",
            "etc/mihomo",
            "etc/ssl/certs",
            "var/run/wrt-proxy",
            "proc",
        ] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        shell(&root.join("bin/pidof"), "test \"$1\" = mihomo");
        fs::create_dir_all(root.join("proc/4242")).unwrap();
        fs::write(root.join("proc/4242/comm"), "mihomo\n").unwrap();
        shell(&root.join("bin/nft"), "printf '%s\\n' 'tproxy to :7893'");
        shell(&root.join("bin/ubus"), "exit 1");
        shell(&root.join("bin/openssl"), "exit 1");
        let stage = Arc::new(AtomicUsize::new(0));
        let controller = {
            let stage = stage.clone();
            Controller::start("mock-token", move |request| {
                match route(&request.target, stage.load(Relaxed)) {
                    Some((200, body)) => Reply::ok(body.to_string()),
                    Some((code, _)) => Reply::status(code),
                    None => Reply::status(404),
                }
            })
        };
        shell(
            &root.join("bin/curl"),
            &r#"case "$*" in
  *'-K -'*|*'http://@controller@/'*) exec '@curl@' "$@";;
esac
if [ "$1" = --version ]; then
  printf '%s\n' 'Protocols: http https'
else
  while IFS= read -r line; do
     case "$line" in 'data-binary = '*) printf '%s\n' "${line#data-binary = }" >> "$WRT_PROXY_SWITCH_FIXTURE/messages";; esac
  done
  printf '%s\n' '{"errcode":0}'
fi"#
            .replace("@controller@", &controller.address())
            .replace("@curl@", common::system_curl().to_str().unwrap()),
        );
        fs::write(root.join("etc/ssl/certs/ca-certificates.crt"), b"fixture").unwrap();
        fs::write(root.join("var/run/wrt-proxy/active"), b"").unwrap();
        fs::write(root.join("etc/TZ"), b"CST-8\n").unwrap();
        let config = root.join("etc/wrt-proxy-wecom.json");
        fs::write(
            &config,
            r#"{"webhook":"https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=fixture"}"#,
        )
        .unwrap();
        fs::set_permissions(config, fs::Permissions::from_mode(0o600)).unwrap();
        let key = |name: &str| {
            let digest = Sha256::digest(name.as_bytes());
            u64::from_be_bytes(digest[..8].try_into().unwrap())
        };
        let bytes: Vec<_> = [("old", 87), ("new", 62)]
            .into_iter()
            .flat_map(|(name, score)| key(name).to_be_bytes().into_iter().chain([score]))
            .collect();
        fs::write(root.join("var/run/wrt-proxy-last-scores.v1"), bytes).unwrap();
        let mut config = json!({"external-controller":controller.address(),"secret":"mock-token"});
        if managed {
            config["proxy-groups"] = json!([
                {"name":"PROXY","type":"select","proxies":["WRT-AUTO","old","new","third"],"use":["primary"]},
                {"name":"WRT-AUTO","type":"select","hidden":true,"use":["primary"]}
            ]);
        }
        fs::write(root.join("etc/mihomo/config.json"), config.to_string()).unwrap();
        let path = std::env::join_paths(
            std::iter::once(root.join("bin")).chain(
                std::env::var_os("PATH")
                    .iter()
                    .flat_map(std::env::split_paths),
            ),
        )
        .unwrap();
        let mut fixture = Self {
            _serial: serial,
            root,
            stage,
            controller,
            bot: None,
        };
        let binary = std::env::var_os("WRT_PROXY_WECOM_TEST_BINARY")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_wrt-proxy").into());
        fixture.bot = Some(
            Command::new(binary)
                .arg("--router-root")
                .arg(&fixture.root)
                .args(["wecom", "run"])
                .env("PATH", path)
                .env("WRT_PROXY_SWITCH_FIXTURE", &fixture.root)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        fixture
    }

    fn requests_to(&self, matches: impl Fn(&str) -> bool) -> usize {
        self.controller
            .requests()
            .iter()
            .filter(|request| matches(&request.target))
            .count()
    }

    fn snapshots(&self) -> usize {
        self.requests_to(|target| target == "/group")
    }

    fn probes(&self) -> usize {
        self.requests_to(|target| {
            target.starts_with("/providers/proxies/primary/%6E%65%77/healthcheck?")
        })
    }

    fn wait(&self, ready: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(40);
        while !ready() {
            assert!(
                Instant::now() < until,
                "mock delivery timed out: {:?}",
                self.messages()
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn messages(&self) -> Vec<String> {
        fs::read_to_string(self.root.join("messages"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<String>(line).ok())
            .filter_map(|line| {
                let value: Value = serde_json::from_str(&line).ok()?;
                value["text"]["content"].as_str().map(str::to_owned)
            })
            .collect()
    }

    /// Records as the history reads them back: the last line of each id wins.
    fn journal(&self) -> Vec<Value> {
        let lines: Vec<Value> =
            fs::read_to_string(self.root.join("etc/wrt-proxy-wecom-history.jsonl"))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
        let mut records: Vec<Value> = Vec::new();
        for line in lines {
            match records.iter().position(|record| record["id"] == line["id"]) {
                Some(index) if line["in_place"] == true => records[index] = line,
                Some(index) => {
                    records.remove(index);
                    records.push(line);
                }
                None => records.push(line),
            }
        }
        records
    }

    fn stop_bot(&mut self) {
        let bot = self.bot.as_mut().unwrap();
        // SAFETY: the test still owns the running child.
        assert_eq!(
            unsafe { libc::kill(bot.id().try_into().unwrap(), libc::SIGTERM) },
            0
        );
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(exit) = bot.try_wait().unwrap() {
                assert!(exit.success());
                self.bot = None;
                return;
            }
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(20));
        }
    }
}

fn shell(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn managed_switch_route(target: &str, stage: usize) -> Option<(u16, Value)> {
    if target == "/group" {
        let (outer, inner) = match stage {
            0 => ("WRT-AUTO", "old"),
            1 => ("WRT-AUTO", "new"),
            _ => ("third", "new"),
        };
        return Some((
            200,
            json!({"proxies":[
                {"name":"PROXY","type":"Selector","now":outer,"all":["WRT-AUTO","old","new","third"]},
                {"name":"WRT-AUTO","type":"Selector","now":inner,"all":["old","new","third"]},
                {"name":"__wrt_proxy_ip_score","type":"Selector","now":"old","hidden":true,"all":["old"]}
            ]}),
        ));
    }
    if target == "/providers/proxies/primary" {
        return Some((
            200,
            json!({"proxies":[
                {"name":"old","alive":true,"history":[{"delay":41}]},
                {"name":"new","alive":true,"history":[{"delay":55}]},
                {"name":"third","alive":true,"history":[{"delay":22}]}
            ]}),
        ));
    }
    if target == "/proxies" {
        return Some((200, json!({"proxies":{}})));
    }
    if target.starts_with("/proxies/") && target.contains("/delay?") {
        return Some((200, json!({"delay":41})));
    }
    None
}

fn switch_route(target: &str, stage: usize) -> Option<(u16, Value)> {
    let current = match stage {
        0 => "old",
        3 => "third",
        _ => "new",
    };
    let reply = if target == "/group" {
        (
            200,
            json!({"proxies":[
            {"name":"AUTO","type":"Fallback","now":current,"fixed":"","all":["old","new","third"]},
            {"name":"SELECT","type":"Selector","now":current,"all":["old","new","third"]},
            {"name":"__wrt_proxy_ip_score","type":"Selector","now":current,"hidden":true,"all":["old","new","third"]}
            ]}),
        )
    } else if target == "/providers/proxies/primary" {
        (
            200,
            json!({"proxies":[{"name":"old","alive":true,"history":[{"delay":41}]},{"name":"new","alive":true,"history":[{"delay":55}]}]}),
        )
    } else if target.starts_with("/proxies/DIRECT/delay?") && target.contains("www.baidu.com") {
        (200, json!({"delay":30}))
    } else if target.starts_with("/proxies/%6E%65%77/delay?") && target.contains("expected=204") {
        (404, json!({}))
    } else if target.starts_with("/providers/proxies/primary/%6E%65%77/healthcheck?")
        && target.contains("expected=204")
    {
        if stage == 2 {
            (200, json!({"delay":55}))
        } else {
            (504, json!({}))
        }
    } else if target.starts_with("/proxies/%74%68%69%72%64/delay?") {
        (200, json!({"delay":22}))
    } else if target == "/proxies" {
        (200, json!({"proxies":{}}))
    } else {
        return None;
    };
    Some(reply)
}

/// Mihomo before the restart, right after it while `primary` is still loading, and once loaded.
const LOADING: usize = 1;
const LOADED: usize = 2;

/// While `primary` loads, `PROXY` (a pinned fallback) and `AUTO` (a url-test) hold only
/// `COMPATIBLE`, whose delay test Mihomo answers with 503 as it does for REJECT.
fn restart_route(target: &str, stage: usize) -> Option<(u16, Value)> {
    let reply = if target == "/group" {
        let groups = if stage == LOADING {
            json!([
                {"name":"PROXY","type":"Fallback","now":"COMPATIBLE","fixed":"","all":["COMPATIBLE"]},
                {"name":"AUTO","type":"URLTest","now":"COMPATIBLE","fixed":"","all":["COMPATIBLE"]}
            ])
        } else {
            json!([
                {"name":"PROXY","type":"Fallback","now":"old","fixed":"old","all":["old","new"]},
                {"name":"AUTO","type":"URLTest","now":"old","fixed":"","all":["old","new"]}
            ])
        };
        (200, json!({ "proxies": groups }))
    } else if target.starts_with("/proxies/DIRECT/delay?") && target.contains("www.baidu.com") {
        (200, json!({"delay":30}))
    } else if target.starts_with("/proxies/%43%4F%4D%50%41%54%49%42%4C%45/delay?") {
        (503, json!({}))
    } else if target.starts_with("/proxies/%6F%6C%64/delay?") {
        (200, json!({"delay":41}))
    } else if target == "/providers/proxies/primary" {
        (
            200,
            json!({"proxies":[{"name":"old","alive":true,"history":[{"delay":41}]}]}),
        )
    } else if target == "/proxies" {
        (200, json!({"proxies":{}}))
    } else {
        return None;
    };
    Some(reply)
}

/// Mihomo before the restart, right after it on the untested first member, and once tested.
const UNTESTED: usize = 1;
const TESTED: usize = 2;

/// Both automatic groups list a dead node first. Before any health check Mihomo treats every
/// node as alive, so a fresh process selects it; its delay test fails like any dead node's.
fn untested_route(target: &str, stage: usize) -> Option<(u16, Value)> {
    let reply = if target == "/group" {
        let now = if stage == UNTESTED { "dead" } else { "old" };
        (
            200,
            json!({"proxies":[
                {"name":"PROXY","type":"Fallback","now":now,"fixed":"","all":["dead","old"]},
                {"name":"AUTO","type":"URLTest","now":now,"fixed":"","all":["dead","old"]}
            ]}),
        )
    } else if target.starts_with("/proxies/DIRECT/delay?") && target.contains("www.baidu.com") {
        (200, json!({"delay":30}))
    } else if target.starts_with("/proxies/%64%65%61%64/delay?") {
        (503, json!({}))
    } else if target.starts_with("/proxies/%6F%6C%64/delay?") {
        (200, json!({"delay":41}))
    } else if target == "/providers/proxies/primary" {
        (
            200,
            json!({"proxies":[{"name":"dead","alive":false},{"name":"old","alive":true,"history":[{"delay":41}]}]}),
        )
    } else if target == "/proxies" {
        (200, json!({"proxies":{}}))
    } else {
        return None;
    };
    Some(reply)
}
