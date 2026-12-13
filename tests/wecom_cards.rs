mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use common::{Controller, Reply, Request};
use serde_json::{Value, json};

/// Scoring-group members and the keys the IPinfo stub uses for their exits.
const SCORE_NODES: [(&str, &str); 7] = [
    ("Alpha | 2x", "alpha"),
    ("Mirror | 0.5x", "mirror"),
    ("Beta | 1x", "beta"),
    ("Delta", "delta"),
    ("Hidden fixture-token", "hidden"),
    ("second", "second"),
    ("REJECT", "REJECT"),
];

const INVENTORY: &str = r#"{"proxies":[{"name":"first","alive":true,"history":[{"delay":14}]},{"name":"second","alive":true,"history":[{"delay":36}]},{"name":"unused","alive":true,"history":[{"delay":50}]},{"name":"unused","alive":false}],"updatedAt":"2026-12-04T11:03:00Z"}"#;

fn executable(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn card_controller(root: &Path, request: &Request) -> Reply {
    let read = |name: &str| fs::read_to_string(root.join(name)).ok();
    let body = serde_json::from_str::<Value>(&request.body).unwrap_or_default();
    match (request.method.as_str(), request.target.as_str()) {
        ("GET", "/proxies/__wrt_proxy_ip_score") => {
            let selected = read("score-node").unwrap_or_default();
            match SCORE_NODES.iter().find(|(_, key)| *key == selected) {
                Some((name, _)) => Reply::ok(json!({ "now": name }).to_string()),
                None => Reply::status(500),
            }
        }
        ("PUT", "/proxies/__wrt_proxy_ip_score") => {
            let node = SCORE_NODES
                .iter()
                .find(|(name, _)| body["name"] == *name)
                .filter(|_| request.content_type.as_deref() == Some("application/json"));
            let Some((_, key)) = node else {
                return Reply::status(400);
            };
            let _ = fs::write(root.join("score-node"), key);
            Reply::status(204)
        }
        ("GET", "/providers/proxies/primary") => {
            Reply::Chunked(read("all-scores").unwrap_or(INVENTORY.into()).into_bytes())
        }
        ("GET", "/connections") => Reply::ok(
            r#"{"connections":[{"metadata":{"host":"example.com"},"rule":"DomainSuffix","rulePayload":"example.com","chains":["node-fixture-token","PROXY"]}]}"#,
        ),
        ("GET", "/proxies") => Reply::ok(
            r#"{"proxies":{"PROXY":{"name":"PROXY","type":"Fallback","now":"first","fixed":""}}}"#,
        ),
        ("GET", "/group") => Reply::ok(
            r#"{"proxies":[{"name":"PROXY","type":"Fallback","now":"first","fixed":"","all":["first","second"]}]}"#,
        ),
        ("GET", target) if target.starts_with("/group/") => {
            let fixed = read("group-pin").unwrap_or_default();
            let fixed = fixed.trim_end();
            let now = if fixed.is_empty() { "first" } else { fixed };
            Reply::ok(
                json!({"name":"PROXY","type":"Fallback","now":now,"fixed":fixed,"all":["first","second"]})
                    .to_string(),
            )
        }
        ("GET", target) if target.contains("/healthcheck?") => Reply::ok(r#"{"delay":37}"#),
        (method @ ("PUT" | "DELETE"), target) if target.starts_with("/proxies/") => {
            let pin = root.join("group-pin");
            let _ = match (method, body["name"].as_str()) {
                ("PUT", Some(name)) => fs::write(pin, format!("{name}\n")),
                ("DELETE", _) => fs::remove_file(pin),
                _ => return Reply::status(400),
            };
            let log = fs::read_to_string(root.join("node-writes")).unwrap_or_default();
            let _ = fs::write(root.join("node-writes"), log + "changed\n");
            Reply::status(204)
        }
        _ => Reply::status(404),
    }
}

#[test]
fn bot_serves_cards_and_only_executes_the_initiators_confirmation_once() {
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("wrt-wecom-cards-{}-{stamp}", std::process::id()));
    for path in [
        "bin",
        "etc/ssl/certs",
        "etc/mihomo/subscriptions",
        "tmp",
        "var/run",
        "var/run/wrt-proxy",
        "proc",
        "etc/init.d",
    ] {
        fs::create_dir_all(root.join(path)).unwrap();
    }
    executable(
        &root.join("bin/openssl"),
        include_str!("fixtures/wecom-card-peer.py"),
    );
    executable(
        &root.join("bin/ubus"),
        r#"#!/bin/sh
if [ "$3" = stop ]; then
    printf '%s\n' stop >> "$WRT_PROXY_WECOM_TEST_ROOT/vpn-changes"
    printf '%s\n' '{"ok": true}'
else
    printf '%s\n' '{"running": false}'
fi
"#,
    );
    executable(&root.join("bin/pidof"), "#!/bin/sh\ntest \"$1\" = mihomo\n");
    executable(
        &root.join("etc/init.d/l2tp-ipsec-client"),
        "#!/bin/sh\nexit 2\n",
    );
    fs::create_dir_all(root.join("proc/4242")).unwrap();
    fs::write(root.join("proc/4242/comm"), "mihomo\n").unwrap();
    let controller = {
        let root = root.clone();
        Controller::start("fixture-token", move |request| {
            card_controller(&root, request)
        })
    };
    executable(
        &root.join("bin/curl"),
        &r#"#!/bin/sh
case "$*" in
  *'--proxy http://127.0.0.1:17989'*'https://ipinfo.cv/ip')
    node=$(cat "$WRT_PROXY_WECOM_TEST_ROOT/score-node")
    printf 'ip %s\n' "$node" >> "$WRT_PROXY_WECOM_TEST_ROOT/score-requests"
    case "$node" in
      alpha)
        i=0
        while [ ! -f "$WRT_PROXY_WECOM_TEST_ROOT/status-checked" ] && [ "$i" -lt 80 ]; do
          i=$((i+1))
          sleep .025
        done
        [ -f "$WRT_PROXY_WECOM_TEST_ROOT/status-checked" ] || exit 92
        printf '8.8.8.8\n200';;
      mirror|second) printf '8.8.8.8\n200';;
      beta)
        if [ -f "$WRT_PROXY_WECOM_TEST_ROOT/change-exit" ]; then
          printf '9.9.9.10\n200'
        else
          printf '9.9.9.9\n200'
        fi;;
      delta) printf '1.1.1.1\n200';;
      hidden) [ -f "$WRT_PROXY_WECOM_TEST_ROOT/retry-score" ] || exit 7
        printf '8.8.8.8\n200';;
      *) exit 92;;
    esac;;
  *'--proxy http://127.0.0.1:17989'*'https://ipinfo.cv/api/seo/pages/ip/'*)
    for last_arg do :; done
    ip=$(basename "$last_arg")
    printf 'score %s\n' "$ip" >> "$WRT_PROXY_WECOM_TEST_ROOT/score-requests"
    case "$ip" in
      8.8.8.8)
        if [ -f "$WRT_PROXY_WECOM_TEST_ROOT/all-scores" ]; then score=92; else score=27; fi
        printf '{"target_value":"8.8.8.8","payload":{"risk_score":%s}}\n200' "$score";;
      9.9.9.9) printf '{"target_value":"9.9.9.9","payload":{"risk_score":20}}\n200';;
      9.9.9.10) printf '{"target_value":"9.9.9.10","payload":{"risk_score":21}}\n200';;
      1.1.1.1)
        if [ -f "$WRT_PROXY_WECOM_TEST_ROOT/retry-score" ]; then
          printf '{"target_value":"1.1.1.1","payload":{"risk_score":0}}\n200'
        else
          printf '{}\n404'
        fi;;
      *) exit 93;;
    esac;;
  *'-K -'*|*'http://@controller@/'*) exec '@curl@' "$@";;
  *) exit 22;;
esac
"#
        .replace("@controller@", &controller.address())
        .replace("@curl@", common::system_curl().to_str().unwrap()),
    );
    fs::write(
        root.join("etc/mihomo/config.json"),
        json!({
            "external-controller": controller.address(), "secret": "fixture-token",
            "proxy-providers": {"primary": {"type": "http", "url": "https://fixture.invalid/private-subscription"}}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(root.join("score-node"), "REJECT").unwrap();
    fs::write(root.join("etc/TZ"), "CST-8\n").unwrap();
    fs::write(
        root.join("var/run/wrt-proxy/config.json"),
        r#"{"listeners":[{"name":"wrt-proxy-ip-score","type":"http","listen":"127.0.0.1","port":17989,"proxy":"__wrt_proxy_ip_score"}],"proxy-groups":[{"name":"__wrt_proxy_ip_score","type":"select","hidden":true,"use":["primary"],"proxies":["REJECT"]}]}"#,
    ).unwrap();
    fs::write(root.join("etc/ssl/certs/ca-certificates.crt"), b"fixture").unwrap();
    fs::write(root.join("var/run/wrt-proxy-ip-score-timing"), b"").unwrap();
    let config = root.join("etc/wrt-proxy-wecom.json");
    fs::write(
        &config,
        r#"{
            "bot_id": "testbot", "secret": "test-secret", "user_id": "owner",
            "group": {"chat_id": "testgroup", "bot_name": "测试路由", "member_ids": ["owner", "teammate"]}
        }"#,
    )
    .unwrap();
    fs::set_permissions(config, fs::Permissions::from_mode(0o600)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(root.join("bin")).chain(
            std::env::var_os("PATH")
                .iter()
                .flat_map(std::env::split_paths),
        ),
    )
    .unwrap();
    let mut bot = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
        .arg("--router-root")
        .arg(&root)
        .args(["wecom", "run"])
        .env("PATH", path)
        .env("WRT_PROXY_WECOM_TEST_ROOT", &root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(34);
    let result = loop {
        if let Ok(value) = fs::read_to_string(root.join("peer-result"))
            && !value.is_empty()
        {
            break value;
        }
        if Instant::now() >= deadline || bot.try_wait().unwrap().is_some() {
            break "模拟企微没有收到完整的卡片对话".into();
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // Let the daemon finish its worker and flush coverage on normal shutdown.
    if bot.try_wait().unwrap().is_none() {
        // SAFETY: bot still owns the child process and its PID.
        let signaled = unsafe { libc::kill(bot.id().try_into().unwrap(), libc::SIGTERM) } == 0;
        let deadline = Instant::now() + Duration::from_secs(6);
        while signaled && Instant::now() < deadline && bot.try_wait().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(20));
        }
        if bot.try_wait().unwrap().is_none() {
            let _ = bot.kill();
        }
    }
    let output = bot.wait_with_output().unwrap();
    let local = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
        .arg("--router-root")
        .arg(&root)
        .args(["subscription", "rename", "本机备用"])
        .output()
        .unwrap();
    let history =
        fs::read_to_string(root.join("etc/wrt-proxy-wecom-history.jsonl")).unwrap_or_default();
    let requests = controller.requests();
    fs::remove_dir_all(root).unwrap();
    assert_eq!(
        result.trim(),
        "passed",
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{output:?}");
    let timing = String::from_utf8_lossy(&output.stderr);
    for event in [
        "wrt-score-timing exit connect 0 ok",
        "wrt-score-timing exit connect 0 timeout",
        "wrt-score-timing snapshot response 1 ok",
        "wrt-score-timing snapshot response 1 closed",
        "wrt-score-timing end full 5",
        "wrt-score-timing end retry 2",
    ] {
        assert!(timing.contains(event), "{event} missing in {timing}");
    }
    let handshake_timeout = timing
        .lines()
        .find_map(|line| {
            line.strip_prefix("wrt-score-timing exit connect 0 timeout ")
                .and_then(|value| value.parse::<u32>().ok())
        })
        .unwrap();
    assert!(
        (4250..5000).contains(&handshake_timeout),
        "{handshake_timeout}"
    );
    assert!(local.status.success(), "{local:?}");
    assert!(history.contains("本机操作") && history.contains("本机备用"));
    assert!(
        requests.iter().all(|request| {
            request.authorization.as_deref() == Some("Bearer fixture-token")
                && !request.target.contains("fixture-token")
        }),
        "{requests:?}"
    );
}
