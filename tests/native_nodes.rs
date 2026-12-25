mod common;

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::{Controller, Reply, Request};
use serde_json::{Value, json};

const SECRET: &str = "private-label";
const PROBE_QUERY: &str =
    "timeout=3000&expected=204&url=https%3A%2F%2Fwww.gstatic.com%2Fgenerate_204";
const PROBE: &str = "/providers/proxies/primary/%70%72%69%76%61%74%65%2D%6C%61%62%65%6C/healthcheck?timeout=3000&expected=204&url=https%3A%2F%2Fwww.gstatic.com%2Fgenerate_204";

struct Router(PathBuf, Controller);

impl Router {
    fn new() -> Self {
        Self::serving(node_controller)
    }

    fn serving(respond: fn(&Path, &Request) -> Reply) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "wrt-proxy-nodes-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        for path in ["bin", "etc/mihomo", "var/run", "tmp"] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        let controller = {
            let root = root.clone();
            Controller::start(SECRET, move |request| respond(&root, request))
        };
        let fixture = Self(root, controller);
        fixture.config(json!({}));
        fixture.write("provider", r#"{"proxies":[{"name":"demo node","alive":true,"history":[{"delay":42}]},{"name":"private-label","alive":false}]}"#);
        fixture.stub(
            "pidof",
            r#"test "$1" = mihomo && test ! -e "$NODE_FIXTURE/stopped""#,
        );
        fixture
    }

    fn config(&self, mut fields: Value) {
        fields["external-controller"] = json!(self.1.address());
        fields["secret"] = json!(SECRET);
        self.write("etc/mihomo/config.json", &fields.to_string());
    }

    /// Every controller request, each checked for the secret and for private names in its target.
    fn requests(&self) -> Vec<Request> {
        let requests = self.1.requests();
        let bearer = format!("Bearer {SECRET}");
        for request in &requests {
            assert_eq!(request.authorization.as_deref(), Some(bearer.as_str()));
            assert!(
                !request.target.contains("private-label") && !request.target.contains("Asia"),
                "{request:?}"
            );
        }
        requests
    }

    fn writes(&self) -> Vec<String> {
        self.requests()
            .iter()
            .filter(|request| request.method != "GET")
            .map(Request::line)
            .collect()
    }

    fn write(&self, path: &str, text: &str) {
        fs::write(self.0.join(path), text).unwrap();
    }

    fn stub(&self, name: &str, body: &str) {
        let file = self.0.join("bin").join(name);
        fs::write(&file, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn run(&self, args: &[&str], input: Option<&str>) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"));
        command
            .args(["--core", "router-nodes"])
            .arg(&self.0)
            .args(args);
        self.output(command, input)
    }

    fn run_cli(&self, args: &[&str]) -> Output {
        self.run_cli_input(args, None)
    }

    fn run_cli_input(&self, args: &[&str], input: Option<&str>) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"));
        command.arg("--router-root").arg(&self.0).args(args);
        self.output(command, input)
    }

    fn route_match(&self, target: &str) -> Output {
        self.run_cli_input(&["tui-api", "v1", "route-match"], Some(target))
    }

    fn output(&self, mut command: Command, input: Option<&str>) -> Output {
        let system_path = std::env::var_os("PATH").unwrap_or_default();
        let paths = std::env::join_paths(
            std::iter::once(self.0.join("bin")).chain(std::env::split_paths(&system_path)),
        )
        .unwrap();
        let mut child = command
            .env("PATH", paths)
            .env("NODE_FIXTURE", &self.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(input) = input {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
        }
        child.wait_with_output().unwrap()
    }
}

impl Drop for Router {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn success(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty());
    String::from_utf8(output.stdout).unwrap()
}

fn failure(output: Output, message: &str) {
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains(message), "{error}");
    assert!(!error.contains("private-label"));
}

/// A failure the panel can recover from carries its own exit code; any other exits 1.
fn failure_with_code(output: Output, message: &str, code: i32) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    failure(output, message);
}

fn node_controller(root: &Path, request: &Request) -> Reply {
    let exists = |name: &str| root.join(name).exists();
    let file = |name: &str| Reply::ok(fs::read(root.join(name)).unwrap_or_default());
    if request.line() == format!("GET {PROBE}") {
        return Reply::ok(if exists("zero-delay") {
            r#"{"delay":0}"#
        } else {
            r#"{"delay":37}"#
        });
    }
    if exists("controller-failed") {
        return Reply::Body(503, b"private-label".to_vec());
    }
    if exists("controller-closed") {
        return Reply::Close;
    }
    if exists("controller-stalled") {
        return Reply::Stall(Duration::from_secs(10));
    }
    match (request.method.as_str(), request.target.as_str()) {
        ("GET", "/providers/proxies/primary") => file("provider"),
        ("GET", "/connections") if exists("new-connections") && exists("sample-seen") => {
            file("new-connections")
        }
        ("GET", "/connections") => {
            let _ = fs::write(root.join("sample-seen"), "");
            file("connections")
        }
        ("GET", "/rules") => file("rules"),
        ("PUT" | "DELETE", "/proxies/PROXY") => Reply::status(204),
        ("GET", "/proxies/PROXY") if exists("verify-failed") => Reply::ok("{}"),
        ("GET", "/proxies/PROXY") => Reply::ok(r#"{"now":"demo node"}"#),
        ("GET", "/proxies") => Reply::ok(
            r#"{"proxies":{"PROXY":{"type":"Fallback","now":"demo node"},"OTHER":{"type":"Selector","now":"private-label"}}}"#,
        ),
        _ => Reply::status(404),
    }
}

/// Raw path segments and the query of a request target.
fn split_target(target: &str) -> (Vec<&str>, &str) {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    (path.split('/').skip(1).collect(), query)
}

fn decode(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let escaped = segment
            .get(index + 1..index + 3)
            .filter(|_| bytes[index] == b'%')
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        decoded.push(escaped.unwrap_or(bytes[index]));
        index += if escaped.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[test]
fn route_match_reads_actual_rules_and_sanitized_chains_for_queried_destinations() {
    let router = Router::new();
    let proxy = json!({
        "metadata": {
            "host":"unused.example", "sniffHost":"EXAMPLE.COM.", "destinationIP":"::ffff:192.0.2.10",
            "sourceIP":"198.51.100.20", "process":"private-app"
        },
        "rule":"DomainSuffix", "rulePayload":"example.com",
        "chains":["node-private-label", "东京", "PROXY"], "id":"private-connection-id"
    });
    let direct = json!({
        "metadata":{"host":"example.com", "sniffHost":"", "destinationIP":"2001:db8::1"},
        "rule":"IPCIDR", "rulePayload":"2001:db8::/32", "chains":["DIRECT"]
    });
    router.write("connections", &json!({
        "uploadTotal":1234, "downloadTotal":4321, "connections": [
            proxy, proxy, direct,
            {"metadata":{"host":"sub.example.com","sourceIP":"192.0.2.10"}, "rule":"private-unrelated"},
        ]
    }).to_string());
    let query = |target| {
        let output = success(router.route_match(target));
        for private in [
            "private-label",
            "198.51.100.20",
            "private-app",
            "private-connection-id",
            "unused.example",
            "private-unrelated",
        ] {
            assert!(!output.contains(private), "{output}");
        }
        serde_json::from_str::<Value>(&output).unwrap()
    };
    let mut result = query("ExAmPlE.CoM.\n");
    for route in result["routes"].as_array_mut().unwrap() {
        let route = route.as_object_mut().unwrap();
        assert_eq!(route.remove("exit_id").unwrap().as_str().unwrap().len(), 64);
        assert_eq!(
            route.remove("rule_key").unwrap().as_str().unwrap().len(),
            64
        );
        route.remove("group_ids");
    }
    assert_eq!(
        result,
        json!({
            "total":3, "omitted":0, "routes":[
                {"count":2,"rule":"DomainSuffix","payload":"example.com","chain":["PROXY","东京","[已隐藏]"]},
                {"count":1,"rule":"IPCIDR","payload":"2001:db8::/32","chain":["DIRECT"]}
            ]
        })
    );
    assert_eq!(query("192.0.2.10\n")["total"], 2);
    assert_eq!(
        query("2001:0db8:0000::1\n")["routes"][0]["chain"],
        json!(["DIRECT"])
    );
    assert_eq!(query("unused.example\n")["total"], 0);
    let requests: Vec<_> = router.requests().iter().map(Request::line).collect();
    assert_eq!(requests, ["GET /connections"; 4]);
}

#[test]
fn route_watch_returns_the_first_matching_sample_and_expires_with_bounded_reads() {
    let router = Router::new();
    let empty = r#"{"connections":[]}"#;
    router.write("connections", empty);
    router.write("new-connections", r#"{"connections":[{"metadata":{"host":"example.org"},"rule":"Match","chains":["DIRECT"]}]}"#);
    let watch = || {
        let output =
            success(router.run_cli_input(&["tui-api", "v1", "route-watch"], Some("EXAMPLE.ORG\n")));
        serde_json::from_str::<Value>(&output).unwrap()
    };
    assert_eq!(watch()["routes"][0]["chain"], json!(["DIRECT"]));
    assert_eq!(router.requests().len(), 2);

    router.write("new-connections", empty);
    let started = Instant::now();
    assert_eq!(watch()["total"], 0);
    assert!(started.elapsed() >= Duration::from_secs(5));
    let requests: Vec<_> = router.requests().iter().map(Request::line).collect();
    assert!((3..=12).contains(&requests.len()), "{requests:?}");
    assert!(requests.iter().all(|line| line == "GET /connections"));
}

#[test]
fn rule_source_checks_the_live_rules_table_without_guessing_or_leaking_configuration() {
    let router = Router::new();
    router.write(
        "connections",
        &json!({"connections":[{
            "metadata":{"host":"example.org"},
            "rule":"RuleSet", "rulePayload":"local-sites",
            "chains":["leaf","private-label policy"]
        }]})
        .to_string(),
    );
    let result: Value =
        serde_json::from_str(&success(router.route_match("example.org\n"))).unwrap();
    let key = result["routes"][0]["rule_key"].as_str().unwrap();
    let actual = json!({"index":6, "type":"RuleSet","payload":"local-sites","proxy":"private-label policy",
        "extra":{"disabled":true}, "url":"https://private-label.invalid/resource"});
    let other = json!({"index":3, "type":"RuleSet","payload":"local-sites","proxy":"DIRECT"});
    let lookup = || router.run_cli(&["tui-api", "v1", "rule-source", key]);
    let decode = || {
        let output = success(lookup());
        assert!(!output.contains("private-label"));
        serde_json::from_str::<Value>(&output).unwrap()
    };

    router.write(
        "rules",
        &json!({"rules":[other, actual], "unused":{"name":"private-label"}}).to_string(),
    );
    assert_eq!(
        decode(),
        json!({"matches":1,"index":6,"policy":"[已隐藏]","disabled":true})
    );
    router.write("rules", &json!({"rules":[actual, actual]}).to_string());
    assert_eq!(
        decode(),
        json!({"matches":2,"index":null,"policy":"[已隐藏]","disabled":false})
    );
    router.write("rules", &json!({"rules":[other]}).to_string());
    assert_eq!(
        decode(),
        json!({"matches":0,"index":null,"policy":null,"disabled":false})
    );
    for invalid in [
        "{}",
        r#"{"rules":{}}"#,
        r#"{"rules":[],"rules":[]}"#,
        r#"{"rules":[]}extra"#,
    ] {
        router.write("rules", invalid);
        failure(lookup(), "无效的规则表");
    }
    failure(
        router.run_cli(&["tui-api", "v1", "rule-source", "bad"]),
        "无效的规则来源",
    );
    router.write("controller-failed", "");
    failure(lookup(), "控制 API 请求失败");
    assert!(router.writes().is_empty());
}

#[test]
fn route_match_bounds_rendered_results_and_distinguishes_empty_from_errors() {
    let router = Router::new();
    let target = "example.org\n";
    let mut routes = (0..10)
        .map(|index| {
            json!({
                "metadata":{"host":"example.org"}, "rule":"Match",
                "rulePayload":format!("路径 {index} {}", "汉".repeat(300)), "chains":["leaf"]
            })
        })
        .collect::<Vec<_>>();
    routes[0]["chains"] = json!(
        (0..20)
            .map(|index| format!("hop {index}"))
            .collect::<Vec<_>>()
    );
    routes.push(routes[0].clone());
    router.write("connections", &json!({"connections":routes}).to_string());
    let report: Value = serde_json::from_str(&success(router.route_match(target))).unwrap();
    assert_eq!(report["total"], 11);
    assert_eq!(report["omitted"], 2);
    assert_eq!(report["routes"].as_array().unwrap().len(), 8);
    let route = &report["routes"][0];
    assert_eq!(route["count"], 2);
    let payload = route["payload"].as_str().unwrap();
    assert!(payload.len() <= 192 && payload.ends_with('…'));
    let chain = route["chain"].as_array().unwrap();
    assert_eq!(chain.len(), 16);
    assert_eq!(chain.first().unwrap(), "hop 19");
    assert_eq!(chain.last().unwrap(), "hop 0");

    for empty in [r#"{"connections":null}"#, r#"{"connections":[]}"#] {
        router.write("connections", empty);
        let report: Value = serde_json::from_str(&success(router.route_match(target))).unwrap();
        assert_eq!(report, json!({"total":0, "omitted":0, "routes":[]}));
    }
    for invalid in [
        "{",
        "{}",
        r#"{"connections":{}}"#,
        r#"{"connections":null,"connections":[]}"#,
        r#"{"connections":[]}extra"#,
    ] {
        router.write("connections", invalid);
        failure(router.route_match(target), "无效的连接快照");
    }
    router.write(
        "connections",
        &format!(r#"{{"connections":[]}}{}"#, " ".repeat(4 * 1024 * 1024)),
    );
    failure(router.route_match(target), "超过 4 MiB");
    for fault in [
        "controller-failed",
        "controller-closed",
        "controller-stalled",
    ] {
        router.write(fault, "");
        let started = Instant::now();
        failure(router.route_match(target), "控制 API 请求失败");
        assert!(started.elapsed() < Duration::from_secs(6), "{fault}");
        fs::remove_file(router.0.join(fault)).unwrap();
    }
    router.write("stopped", "");
    failure(router.route_match(target), "Mihomo 未运行");
}

#[test]
fn route_match_rejects_invalid_targets_before_accessing_the_controller() {
    let router = Router::new();
    let long_label = format!("{}.org\n", "a".repeat(64));
    let long_target = format!("{}\n", "a.".repeat(128));
    for target in [
        "example.org",
        "https://example.org\n",
        "example.org:80\n",
        "192.0.2.0/24\n",
        "*.example.org\n",
        "example.org\nother.org\n",
        "a..org\n",
        "-a.org\n",
        "a-.org\n",
        "example.org\r\n",
        "\n",
        &long_label,
        &long_target,
    ] {
        failure(router.route_match(target), "有效的域名");
    }
    assert!(router.requests().is_empty());
    router.write(
        "etc/mihomo/config.json",
        r#"{"external-controller":"192.0.2.1:9090"}"#,
    );
    failure(router.route_match("example.org\n"), "控制 API 配置");
    assert!(router.requests().is_empty());
}

#[test]
fn supports_node_inventory_and_private_cli_and_tui_writes() {
    let router = Router::new();
    let plain = success(router.run(&["list"], None));
    assert_eq!(
        plain,
        "NODE=\"demo node\" ALIVE=true DELAY_MS=42\nNODE=\"[已隐藏]\" ALIVE=false DELAY_MS=-\n"
    );
    let inventory: Value = serde_json::from_str(&success(router.run(&["json"], None))).unwrap();
    let snapshot = "f13d8b34e0d89dcd4ef0ada18fa99857b9343fd779f835164197f10b5653c87f";
    assert_eq!(inventory["snapshot"], snapshot);
    assert_eq!(
        inventory["nodes"][1],
        json!({"label":"[已隐藏]","alive":false,"delay_ms":null})
    );

    failure(
        router.run(&["select-index", snapshot, "2"], None),
        "无效的节点选择",
    );
    assert!(router.writes().is_empty());
    let result: Value =
        serde_json::from_str(&success(router.run(&["select-index", snapshot, "0"], None))).unwrap();
    assert_eq!(result["message"], "PROXY 已切换到指定节点。");
    assert!(success(router.run(&["auto-json"], None)).contains("已恢复"));
    assert!(success(router.run(&["select-stdin"], Some("demo node\n"))).contains("已切换"));
    assert!(success(router.run(&["auto"], None)).contains("已恢复"));
    assert!(success(router.run(&["select", "demo node"], None)).contains("已切换"));
    let requests = router.requests();
    assert!(
        requests
            .iter()
            .all(|request| !request.target.contains("demo")),
        "{requests:?}"
    );
    let writes: Vec<_> = requests
        .iter()
        .filter(|request| request.method != "GET")
        .map(|request| (request.line(), request.body.as_str()))
        .collect();
    let put = ("PUT /proxies/PROXY".to_owned(), r#"{"name":"demo node"}"#);
    let delete = ("DELETE /proxies/PROXY".to_owned(), "");
    assert_eq!(
        writes,
        [put.clone(), delete.clone(), put.clone(), delete, put]
    );
    assert_eq!(fs::read_dir(router.0.join("tmp")).unwrap().count(), 0);
}

#[test]
fn probes_one_verified_provider_node_without_exposing_its_name_or_writing_configuration() {
    let router = Router::new();
    let snapshot = "f13d8b34e0d89dcd4ef0ada18fa99857b9343fd779f835164197f10b5653c87f";
    failure(
        router.run_cli(&["tui-api", "v1", "probe-node", &"0".repeat(64), "1"]),
        "列表已变更",
    );
    let probes = || {
        let probes: Vec<_> = router
            .requests()
            .iter()
            .filter(|request| request.target.contains("/healthcheck"))
            .map(Request::line)
            .collect();
        assert!(probes.iter().all(|line| *line == format!("GET {PROBE}")));
        probes.len()
    };
    assert_eq!(probes(), 0);

    let result = success(router.run_cli(&["tui-api", "v1", "probe-node", snapshot, "1"]));
    assert_eq!(
        serde_json::from_str::<Value>(&result).unwrap(),
        json!({"delay_ms": 37})
    );
    assert_eq!(probes(), 1);

    router.write("zero-delay", "");
    failure(
        router.run_cli(&["tui-api", "v1", "probe-node", snapshot, "1"]),
        "节点测速未得到有效结果",
    );
    assert!(router.writes().is_empty());
    assert_eq!(fs::read_dir(router.0.join("tmp")).unwrap().count(), 0);

    router.write("provider", r#"{"proxies":[{"name":"private-label","alive":true},{"name":"private-label","alive":true}]}"#);
    let list: Value =
        serde_json::from_str(&success(router.run_cli(&["tui-api", "v1", "nodes"]))).unwrap();
    failure(
        router.run_cli(&[
            "tui-api",
            "v1",
            "probe-node",
            list["snapshot"].as_str().unwrap(),
            "1",
        ]),
        "存在同名节点",
    );
    assert_eq!(probes(), 2);
}

#[test]
fn reports_stale_lists_stopped_services_and_failed_controller_without_data_leaks() {
    let router = Router::new();
    failure(router.run(&[], None), "用法");
    failure(
        router.run(&["select-stdin"], Some("demo node\nextra\n")),
        "一行",
    );
    router.write("stopped", "");
    failure(router.run(&["auto"], None), "未运行");
    assert!(router.requests().is_empty());
    fs::remove_file(router.0.join("stopped")).unwrap();
    router.write("provider", "private-label");
    failure(router.run(&["json"], None), "无效的节点数据");
    router.write(
        "provider",
        r#"{"proxies":[{"name":"demo node","alive":true}]}"#,
    );
    failure(
        router.run(&["select-index", &"0".repeat(64), "0"], None),
        "列表已变更",
    );
    assert!(router.writes().is_empty());
    router.write("controller-failed", "");
    failure(router.run(&["list"], None), "API 请求失败");
    failure(router.run(&["auto"], None), "无法恢复");
    fs::remove_file(router.0.join("controller-failed")).unwrap();
    router.write("verify-failed", "");
    failure(router.run(&["select", "demo node"], None), "未使用指定节点");
}

#[test]
fn reads_large_unused_fields_without_changing_snapshot_redaction_or_delay() {
    let router = Router::new();
    let command = ["tui-api", "v1", "nodes"];
    let mut provider = json!({"proxies": [
        {"name": "demo node", "alive": true, "history": [{"delay":10}, {"delay":42}]},
        {"name": "fixture-password", "alive": false, "history": [{"delay":42}, {"delay":0}]},
        {"name": "other", "alive": true, "password": "fixture-password", "history": {"ignored":true}}
    ]});
    let invalid_histories = [
        Value::Null,
        json!(false),
        json!(-1),
        json!(1),
        json!(1.5),
        json!("stale"),
        json!([{"delay": 42}, null]),
    ];
    for (index, history) in invalid_histories.into_iter().enumerate() {
        provider["proxies"].as_array_mut().unwrap().push(json!({
            "name": format!("history-{index}"),
            "alive": true,
            "history": history,
        }));
    }
    router.write("provider", &provider.to_string());
    let base = success(router.run_cli(&command));
    let inventory: Value = serde_json::from_str(&base).unwrap();
    assert_eq!(inventory["nodes"][0]["delay_ms"], 42);
    assert_eq!(
        inventory["nodes"][1],
        json!({"label":"[已隐藏]","alive":false,"delay_ms":null})
    );
    for node in &inventory["nodes"].as_array().unwrap()[2..] {
        assert_eq!(node["delay_ms"], Value::Null);
    }
    provider["proxies"][0]["unused"] = json!("x".repeat(2_400_000));
    router.write("provider", &provider.to_string());
    assert_eq!(success(router.run_cli(&command)), base);

    let snapshot = inventory["snapshot"].as_str().unwrap();
    provider["proxies"][0]
        .as_object_mut()
        .unwrap()
        .remove("alive");
    router.write("provider", &provider.to_string());
    assert!(
        success(router.run_cli(&["tui-api", "v1", "select-node", snapshot, "0"]))
            .contains("已切换")
    );
    failure(router.run_cli(&command), "无效的节点数据");

    router.write("provider", r#"{"proxies":[{"name":"","alive":true}]}"#);
    failure(router.run_cli(&command), "无效的节点数据");
}

#[test]
fn rejects_an_over_limit_response_without_rendering_or_selecting_nodes() {
    const LIMIT: usize = 4 * 1024 * 1024;
    let router = Router::new();
    let command = ["tui-api", "v1", "nodes"];
    let original = fs::read_to_string(router.0.join("provider")).unwrap();
    let expected = success(router.run_cli(&command));
    let inventory: Value = serde_json::from_str(&expected).unwrap();
    let mut exactly_limit = original.clone() + &" ".repeat(LIMIT - original.len());
    router.write("provider", &exactly_limit);
    assert_eq!(success(router.run_cli(&command)), expected);
    exactly_limit.push(' ');
    router.write("provider", &exactly_limit);
    failure(router.run_cli(&command), "超过 4 MiB");
    failure(
        router.run_cli(&[
            "tui-api",
            "v1",
            "select-node",
            inventory["snapshot"].as_str().unwrap(),
            "0",
        ]),
        "超过 4 MiB",
    );
    assert!(router.writes().is_empty());

    router.write("provider", &original);
    assert_eq!(success(router.run_cli(&command)), expected);
}

#[test]
fn summary_can_report_groups_and_dns_without_repeating_private_values() {
    let router = Router::new();
    router.config(json!({
        "proxy-providers":{"primary":{"type":"http"}},
        "proxy-groups":[{"name":"private-label","type":"Fallback"}],
        "dns":{"enhanced-mode":"fake-ip"}
    }));
    let config = success(router.run(&["subscription-config", "dns"], None));
    assert_eq!(
        config,
        "SUBSCRIPTION=primary TYPE=http\nGROUP=[已隐藏] TYPE=Fallback\nDNS_MODE=fake-ip\n"
    );
    let groups = success(router.run(&["group-selections"], None));
    assert!(groups.contains("GROUP=PROXY CURRENT_NODE=demo node"));
    assert!(groups.contains("GROUP=OTHER CURRENT_NODE=[已隐藏]"));
    assert_eq!(
        success(router.run(&["group-selections", "PROXY"], None)),
        "demo node\n"
    );
    failure(
        router.run(&["group-selections", "absent"], None),
        "API 请求失败",
    );
}

fn grouped_router() -> Router {
    let router = Router::serving(group_controller);
    router.write(
        "groups.json",
        &json!([
            {"name":"PROXY", "type":"Fallback", "now":"node-a", "fixed":"","all":["node-a","private-label","Asia/港"]},
            {"name":"Balance","type":"LoadBalance","all":["node-a","node-b"]},
            {"name":"Asia/港","type":"Selector","now":"JP","all":["JP","DIRECT"]},
            {"name":"Hidden","type":"URLTest","hidden":true,"all":["JP"]}
        ])
        .to_string(),
    );
    router
}

fn group_controller(root: &Path, request: &Request) -> Reply {
    let file = |name: &str| Reply::ok(fs::read(root.join(name)).unwrap_or_default());
    let state = root.join("groups.json");
    let Ok(mut groups) =
        serde_json::from_slice::<Vec<Value>>(&fs::read(&state).unwrap_or_default())
    else {
        return Reply::status(500);
    };
    let (segments, query) = split_target(&request.target);
    match (request.method.as_str(), segments.as_slice()) {
        ("GET", ["providers", "proxies"]) => file("sources.json"),
        ("GET", ["connections"]) => file("connections"),
        ("GET", ["group"]) => Reply::ok(json!({ "proxies": groups }).to_string()),
        ("GET", ["proxies"]) => Reply::ok(json!({
            "proxies": groups.iter().map(|group| (group["name"].as_str().unwrap().to_owned(), group.clone()))
                .collect::<serde_json::Map<String, Value>>()
        }).to_string()),
        (
            "GET",
            ["proxies", member, "delay"] | ["providers", "proxies", _, member, "healthcheck"],
        ) if query == PROBE_QUERY && decode(member) == "private-label" => {
            Reply::ok(if root.join("bad-probe").exists() {
                r#"{"delay":0}"#
            } else {
                r#"{"delay":37}"#
            })
        }
        ("GET", ["group", name] | ["proxies", name]) => {
            let Some(group) = groups.iter().find(|group| group["name"] == decode(name)) else {
                return Reply::status(404);
            };
            if root.join("lost-readback").exists() && root.join("written").exists() {
                Reply::ok("{}")
            } else {
                Reply::ok(group.to_string())
            }
        }
        (method @ ("PUT" | "DELETE"), ["proxies", name]) => {
            let Some(group) = groups
                .iter_mut()
                .find(|group| group["name"] == decode(name))
            else {
                return Reply::status(404);
            };
            if method == "PUT" {
                let Ok(body) = serde_json::from_str::<Value>(&request.body) else {
                    return Reply::status(400);
                };
                let field = if group["type"] == "Selector" {
                    "now"
                } else {
                    "fixed"
                };
                group[field] = body["name"].clone();
            } else {
                group["fixed"] = json!("");
            }
            let _ = fs::write(&state, Value::from(groups).to_string());
            let _ = fs::write(root.join("written"), "");
            Reply::status(204)
        }
        _ => Reply::status(404),
    }
}

fn group_writes(router: &Router) -> Vec<String> {
    router
        .requests()
        .iter()
        .filter(|request| request.method != "GET")
        .map(|request| match split_target(&request.target).0.as_slice() {
            ["proxies", name] => format!("{} {}", request.method, decode(name)),
            _ => request.line(),
        })
        .collect()
}

fn catalog_reads(router: &Router) -> Vec<&'static str> {
    router
        .requests()
        .iter()
        .filter_map(|request| match split_target(&request.target).0.as_slice() {
            ["group"] => Some("catalog"),
            ["group", _] => Some("members"),
            _ => None,
        })
        .collect()
}

fn group_probes(router: &Router) -> Vec<String> {
    router
        .requests()
        .iter()
        .filter_map(|request| match split_target(&request.target).0.as_slice() {
            ["proxies", _, "delay"] => Some("top-level".to_owned()),
            ["providers", "proxies", provider, _, "healthcheck"] => Some(decode(provider)),
            _ => None,
        })
        .collect()
}

fn grouped_json(router: &Router, args: &[&str]) -> Value {
    serde_json::from_str(&success(router.run_cli(args))).unwrap()
}

#[test]
fn managed_proxy_shows_real_leaf_and_restores_auto_with_put_only() {
    let router = grouped_router();
    router.config(json!({"proxy-groups":[
        {"name":"PROXY","type":"select","proxies":["WRT-AUTO","node-a","private-label"],"use":["primary"]},
        {"name":"WRT-AUTO","type":"select","hidden":true,"use":["primary"]}
    ]}));
    router.write(
        "groups.json",
        &json!([
            {"name":"PROXY","type":"Selector","now":"WRT-AUTO","all":["WRT-AUTO","node-a","private-label"]},
            {"name":"WRT-AUTO","type":"Selector","now":"private-label","all":["node-a","private-label"]},
            {"name":"OTHER","type":"Selector","now":"node-a","all":["node-a"]}
        ])
        .to_string(),
    );
    let catalog = grouped_json(&router, &["tui-api", "v1", "node-groups"]);
    assert_eq!(catalog["groups"].as_array().unwrap().len(), 2);
    assert_eq!(catalog["groups"][0]["current"], "[已隐藏]");
    assert_eq!(catalog["groups"][0]["automatic"], true);
    assert_eq!(catalog["groups"][0]["can_auto"], true);
    let key = catalog["snapshot"].as_str().unwrap();
    let details = grouped_json(&router, &["tui-api", "v1", "group-members", key, "0"]);
    assert_eq!(details["members"].as_array().unwrap().len(), 2);
    assert_eq!(details["current"], 1);
    assert_eq!(details["fixed"], Value::Null);
    assert_eq!(details["exit"]["state"], "resolved");
    assert!(!details.to_string().contains("WRT-AUTO"));
    assert_eq!(
        success(router.run(&["group-selections", "PROXY"], None)).trim(),
        "[已隐藏]"
    );
    assert_eq!(
        grouped_json(&router, &["tui-api", "v1", "proxy-selection"]),
        json!({"node":"[已隐藏]","mode":"auto"})
    );

    failure(
        router.run_cli(&["nodes", "select", "WRT-AUTO"]),
        "nodes auto",
    );
    let snapshot = details["snapshot"].as_str().unwrap();
    grouped_json(
        &router,
        &[
            "tui-api",
            "v1",
            "select-group-member",
            key,
            "0",
            snapshot,
            "0",
        ],
    );
    let fixed = grouped_json(&router, &["tui-api", "v1", "group-members", key, "0"]);
    assert_eq!(fixed["group"]["automatic"], false);
    assert_eq!(fixed["group"]["current"], "node-a");
    assert_eq!(fixed["fixed"], 0);
    assert_eq!(fixed["group"]["fixed"], "node-a");
    grouped_json(
        &router,
        &["tui-api", "v1", "auto-group", key, "0", snapshot],
    );
    let restored = grouped_json(&router, &["tui-api", "v1", "group-members", key, "0"]);
    assert_eq!(restored["group"]["automatic"], true);
    assert_eq!(restored["group"]["current"], "[已隐藏]");
    assert_eq!(group_writes(&router), ["PUT PROXY", "PUT PROXY"]);
    let writes: Vec<_> = router
        .requests()
        .into_iter()
        .filter(|request| request.method == "PUT")
        .map(|request| request.body)
        .collect();
    assert_eq!(writes, [r#"{"name":"node-a"}"#, r#"{"name":"WRT-AUTO"}"#]);
}

#[test]
fn selection_uses_runtime_takeover_while_the_base_configuration_stays_urltest() {
    let router = grouped_router();
    router.config(json!({"proxy-groups":[
        {"name":"PROXY","type":"select","proxies":["WRT-AUTO"],"use":["primary"]},
        {"name":"WRT-AUTO","type":"select","hidden":true,"use":["primary"]}
    ]}));
    fs::create_dir_all(router.0.join("var/run/wrt-proxy")).unwrap();
    fs::copy(
        router.0.join("etc/mihomo/config.json"),
        router.0.join("var/run/wrt-proxy/config.json"),
    )
    .unwrap();
    router.config(json!({"proxy-groups":[{"name":"PROXY","type":"url-test","use":["primary"]}]}));
    router.write(
        "groups.json",
        &json!([
            {"name":"PROXY","type":"Selector","now":"WRT-AUTO","all":["WRT-AUTO","node-a"]},
            {"name":"WRT-AUTO","type":"Selector","now":"node-a","hidden":true,"all":["node-a"]}
        ])
        .to_string(),
    );
    assert_eq!(
        grouped_json(&router, &["tui-api", "v1", "proxy-selection"]),
        json!({"node":"node-a","mode":"auto"})
    );
    router.write(
        "connections",
        &json!({"connections":[{
            "metadata":{"host":"example.test"},
            "rule":"Match","chains":["node-a","WRT-AUTO","PROXY"]
        }]})
        .to_string(),
    );
    let route: Value =
        serde_json::from_str(&success(router.route_match("example.test\n"))).unwrap();
    assert_eq!(route["routes"][0]["chain"], json!(["PROXY", "node-a"]));
    assert_eq!(route["routes"][0]["group_ids"].as_array().unwrap().len(), 1);
    success(router.run_cli(&["nodes", "select", "node-a"]));
    success(router.run_cli(&["nodes", "auto"]));
    assert_eq!(group_writes(&router), ["PUT PROXY", "PUT PROXY"]);
    router.write(
        "groups.json",
        &json!([
            {"name":"PROXY","type":"Selector","now":"WRT-AUTO","all":["WRT-AUTO","node-a"]},
            {"name":"WRT-AUTO","type":"Selector","hidden":true,"all":["node-a"]}
        ])
        .to_string(),
    );
    let missing = grouped_json(&router, &["tui-api", "v1", "proxy-selection"]);
    assert!(missing["node"].is_null());
    assert!(!missing.to_string().contains("WRT-AUTO"));
}

#[test]
fn selector_named_like_auto_without_managed_configuration_stays_manual() {
    let router = grouped_router();
    router.write(
        "groups.json",
        &json!([
            {"name":"PROXY","type":"Selector","now":"WRT-AUTO","all":["WRT-AUTO","node-a"]},
            {"name":"WRT-AUTO","type":"Selector","now":"node-a","all":["node-a"]}
        ])
        .to_string(),
    );
    let catalog = grouped_json(&router, &["tui-api", "v1", "node-groups"]);
    assert_eq!(catalog["groups"].as_array().unwrap().len(), 2);
    assert_eq!(catalog["groups"][0]["current"], "WRT-AUTO");
    assert_eq!(catalog["groups"][0]["automatic"], Value::Null);
    assert_eq!(catalog["groups"][0]["can_auto"], false);
    let snapshot = catalog["snapshot"].as_str().unwrap();
    let details = grouped_json(&router, &["tui-api", "v1", "group-members", snapshot, "0"]);
    assert_eq!(details["members"][0]["label"], "WRT-AUTO");
    failure(
        router.run_cli(&[
            "tui-api",
            "v1",
            "auto-group",
            snapshot,
            "0",
            details["snapshot"].as_str().unwrap(),
        ]),
        "没有可清除",
    );
    assert!(router.writes().is_empty());
}

#[test]
fn reads_group_members_and_writes_only_the_confirmed_group() {
    let router = grouped_router();
    let catalog = grouped_json(&router, &["tui-api", "v1", "node-groups"]);
    let key = catalog["snapshot"].as_str().unwrap();
    assert_eq!(catalog["groups"].as_array().unwrap().len(), 3);
    assert_eq!(catalog["groups"][0]["label"], "PROXY");
    assert_eq!(catalog["groups"][1]["label"], "Asia/港");
    assert_eq!(catalog["groups"][1]["current"], "JP");
    assert!(catalog["groups"][2]["current"].is_null());
    assert_eq!(catalog["groups"][2]["can_select"], false);

    let proxy = grouped_json(&router, &["tui-api", "v1", "group-members", key, "0"]);
    let snapshot = proxy["snapshot"].as_str().unwrap();
    assert_eq!(proxy["current"], 0);
    assert_eq!(
        proxy["members"],
        json!([
            {"label":"node-a","group":false,"can_probe":true},
            {"label":"[已隐藏]","group":false,"can_probe":true},
            {"label":"Asia/港","group":true,"can_probe":false}
        ])
    );
    assert!(!proxy.to_string().contains("private-label"));
    let asia = grouped_json(&router, &["tui-api", "v1", "group-members", key, "1"]);
    let asia_snapshot = asia["snapshot"].as_str().unwrap();
    assert_eq!(asia["members"][1]["label"], "DIRECT");
    assert!(router.writes().is_empty());

    let change = grouped_json(
        &router,
        &[
            "tui-api",
            "v1",
            "select-group-member",
            key,
            "1",
            asia_snapshot,
            "1",
        ],
    );
    assert_eq!(change["message"], "已切换组内成员。");
    let updated = grouped_json(&router, &["tui-api", "v1", "group-members", key, "1"]);
    assert_eq!(updated["group"]["current"], "DIRECT");
    assert_eq!(updated["current"], 1);
    let pin = grouped_json(
        &router,
        &[
            "tui-api",
            "v1",
            "select-group-member",
            key,
            "0",
            snapshot,
            "1",
        ],
    );
    assert!(pin["message"].as_str().unwrap().contains("当前仍使用其他"));
    let pinned = grouped_json(&router, &["tui-api", "v1", "group-members", key, "0"]);
    assert_eq!(pinned["group"]["fixed"], "[已隐藏]");
    assert_eq!(pinned["fixed"], 1);
    assert_eq!(pinned["current"], 0);
    let restored = grouped_json(
        &router,
        &["tui-api", "v1", "auto-group", key, "0", snapshot],
    );
    assert_eq!(restored["message"], "已恢复分组自动选择。");
    assert_eq!(
        group_writes(&router),
        ["PUT Asia/港", "PUT PROXY", "DELETE PROXY"]
    );
    assert_eq!(fs::read_dir(router.0.join("tmp")).unwrap().count(), 0);
}

#[test]
fn rejects_stale_group_writes_and_reports_unconfirmed_readback() {
    let router = grouped_router();
    let catalog = grouped_json(&router, &["tui-api", "v1", "node-groups"]);
    let key = catalog["snapshot"].as_str().unwrap();
    let members = |index| grouped_json(&router, &["tui-api", "v1", "group-members", key, index]);
    let proxy = members("0");
    let asia = members("1");
    let balance = members("2");
    let snapshot = |value: &Value| value["snapshot"].as_str().unwrap().to_owned();
    let proxy_snapshot = snapshot(&proxy);
    let asia_snapshot = snapshot(&asia);
    let balance_snapshot = snapshot(&balance);
    for (args, error, code) in [
        (vec!["group-members", "bad", "0"], "无效的分组", 1),
        (vec!["group-members", key], "无效的分组", 1),
        (vec!["group-members", key, "none"], "无效的分组", 1),
        (vec!["group-members", key, "5"], "分组列表已变更", 3),
        (vec!["group-members", key, "0", "extra"], "无效的分组", 1),
        (
            vec!["auto-group", key, "1", &asia_snapshot],
            "没有可清除",
            1,
        ),
        (
            vec!["select-group-member", key, "2", &balance_snapshot, "0"],
            "自动分配",
            1,
        ),
        (
            vec!["select-group-member", key, "1", &proxy_snapshot, "0"],
            "可选成员已变更",
            4,
        ),
        (
            vec!["select-group-member", key, "0", &proxy_snapshot, "99"],
            "可选成员已变更",
            4,
        ),
    ] {
        let mut api = vec!["tui-api", "v1"];
        api.extend(args);
        failure_with_code(router.run_cli(&api), error, code);
    }
    let state = fs::read_to_string(router.0.join("groups.json")).unwrap();
    let mut groups: Value = serde_json::from_str(&state).unwrap();
    groups[0]["all"].as_array_mut().unwrap().reverse();
    router.write("groups.json", &groups.to_string());
    failure_with_code(
        router.run_cli(&[
            "tui-api",
            "v1",
            "select-group-member",
            key,
            "0",
            &proxy_snapshot,
            "0",
        ]),
        "可选成员已变更",
        4,
    );
    groups[0]["all"] = json!(["node-a", "node-a"]);
    router.write("groups.json", &groups.to_string());
    failure_with_code(
        router.run_cli(&[
            "tui-api",
            "v1",
            "select-group-member",
            key,
            "0",
            &snapshot(&members("0")),
            "1",
        ]),
        "同名成员",
        1,
    );
    groups[1]["name"] = json!("Third");
    router.write("groups.json", &groups.to_string());
    failure_with_code(
        router.run_cli(&[
            "tui-api",
            "v1",
            "select-group-member",
            key,
            "1",
            &asia_snapshot,
            "0",
        ]),
        "分组列表已变更",
        3,
    );
    assert!(router.writes().is_empty());

    router.write("groups.json", &state);
    router.write("lost-readback", "");
    failure_with_code(
        router.run_cli(&[
            "tui-api",
            "v1",
            "select-group-member",
            key,
            "1",
            &asia_snapshot,
            "1",
        ]),
        "暂时无法确认",
        5,
    );
    assert_eq!(group_writes(&router), ["PUT Asia/港"]);
}

#[test]
fn resolves_the_effective_exit_through_hidden_groups_and_stops_on_cycles_or_policy() {
    let router = grouped_router();
    let catalog = grouped_json(&router, &["tui-api", "v1", "node-groups"]);
    let key = catalog["snapshot"].as_str().unwrap();
    let path = router.0.join("groups.json");
    let mut rows: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    rows[0]["now"] = json!("Asia/港");
    rows[0]["fixed"] = json!("node-a");
    rows[2]["now"] = json!("Hidden");
    rows[2]["all"] = json!(["JP", "DIRECT", "Hidden"]);
    rows[3]["now"] = json!("private-label");
    let detail = || grouped_json(&router, &["tui-api", "v1", "group-members", key, "0"]);
    router.write("groups.json", &rows.to_string());
    let route = detail();
    assert_eq!(route["group"]["fixed"], "node-a");
    assert_eq!(route["group"]["current"], "Asia/港");
    assert_eq!(
        route["exit"],
        json!({"hops":["PROXY","Asia/港","Hidden","[已隐藏]"],"state":"resolved"})
    );
    assert_eq!(route["catalog"]["groups"].as_array().unwrap().len(), 3);
    assert!(!route.to_string().contains("private-label"));

    rows[3]["now"] = json!("PROXY");
    router.write("groups.json", &rows.to_string());
    assert_eq!(detail()["exit"]["state"], "cycle");

    rows[3]["now"] = Value::Null;
    router.write("groups.json", &rows.to_string());
    assert_eq!(detail()["exit"]["state"], "unavailable");

    rows[2]["now"] = json!("Balance");
    router.write("groups.json", &rows.to_string());
    assert_eq!(
        detail()["exit"],
        json!({"hops":["PROXY","Asia/港","Balance"],"state":"policy"})
    );
    assert!(router.writes().is_empty());
}

#[test]
fn workspace_reads_one_catalog_and_resolves_the_requested_group() {
    let router = grouped_router();
    let default = grouped_json(&router, &["tui-api", "v1", "group-workspace"]);
    let key = default["catalog"]["snapshot"].as_str().unwrap();
    assert_eq!(default["opened"]["index"], 0);
    assert_eq!(default["opened"]["members"]["group"]["label"], "PROXY");
    assert_eq!(catalog_reads(&router), ["catalog", "members"]);
    let remembered = grouped_json(&router, &["tui-api", "v1", "group-workspace", key, "1"]);
    assert_eq!(remembered["opened"]["members"]["group"]["label"], "Asia/港");
    let changed = grouped_json(
        &router,
        &["tui-api", "v1", "group-workspace", &"0".repeat(64), "1"],
    );
    assert!(changed["opened"].is_null());
    assert_eq!(changed["catalog"]["groups"].as_array().unwrap().len(), 3);
    assert_eq!(
        catalog_reads(&router),
        ["catalog", "members", "catalog", "members", "catalog"]
    );
}

#[test]
fn route_group_resolves_the_outermost_visible_group_even_when_labels_collide() {
    let router = grouped_router();
    router.write(
        "groups.json",
        &json!([
            {"name":"private-label alternate","type":"Selector","now":"DIRECT","all":["DIRECT"]},
            {"name":"private-label chosen","type":"Selector","now":"JP","all":["JP"]},
            {"name":"Hidden","type":"Selector","hidden":true,"all":["JP"]}
        ])
        .to_string(),
    );
    router.write(
        "connections",
        &json!({"connections":[{
            "metadata":{"host":"example.com"}, "rule":"Match",
            "chains":["JP","private-label alternate","private-label chosen","Hidden"]
        }]})
        .to_string(),
    );
    let report = success(router.route_match("example.com\n"));
    assert!(!report.contains("private-label"));
    let report: Value = serde_json::from_str(&report).unwrap();
    let ids = report["routes"][0]["group_ids"].as_array().unwrap();
    assert_eq!(ids.len(), 3);
    let mut command = vec!["tui-api", "v1", "route-group"];
    command.extend(ids.iter().map(|id| id.as_str().unwrap()));
    let result = grouped_json(&router, &command);
    assert_eq!(result["catalog"]["groups"][0]["label"], "[已隐藏]");
    assert_eq!(result["catalog"]["groups"][1]["label"], "[已隐藏]");
    assert_eq!(result["opened"]["index"], 1);
    assert_eq!(result["opened"]["members"]["members"][0]["label"], "JP");
    assert_eq!(catalog_reads(&router), ["catalog", "members"]);
    failure(router.run_cli(&command[..4]), "已不可见");
    failure(
        router.run_cli(&["tui-api", "v1", "route-group", "bad"]),
        "无效的查询分组",
    );
    assert!(router.writes().is_empty());
}

#[test]
fn group_probe_verifies_membership_and_only_measures_an_explicit_leaf() {
    let router = grouped_router();
    let catalog = grouped_json(&router, &["tui-api", "v1", "node-groups"]);
    let key = catalog["snapshot"].as_str().unwrap();
    let proxy = grouped_json(&router, &["tui-api", "v1", "group-members", key, "0"]);
    let asia = grouped_json(&router, &["tui-api", "v1", "group-members", key, "1"]);
    let snapshot = proxy["snapshot"].as_str().unwrap();
    let probe = |group, snapshot, index| {
        router.run_cli(&[
            "tui-api",
            "v1",
            "probe-group-member",
            key,
            group,
            snapshot,
            index,
        ])
    };
    let stale = "0".repeat(64);
    failure(probe("0", &stale, "1"), "可选成员已变更");
    failure(probe("0", snapshot, "2"), "具体代理节点");
    failure(
        probe("1", asia["snapshot"].as_str().unwrap(), "1"),
        "具体代理节点",
    );
    assert!(group_probes(&router).is_empty());
    let reply: Value = serde_json::from_str(&success(probe("0", snapshot, "1"))).unwrap();
    assert_eq!(reply["delay_ms"], 37);
    assert_eq!(reply["measured_at"].as_str().unwrap().len(), 19);
    assert_eq!(group_probes(&router), ["top-level"]);
    let config = |providers| router.config(json!({ "proxy-providers": providers }));
    config(json!({"primary":{}}));
    assert!(success(probe("0", snapshot, "1")).contains(r#""delay_ms":37"#));
    config(json!({"primary":{}, "secondary/华":{}}));
    router.write("sources.json", r#"{"providers":{"primary":{"proxies":[{"name":"private-label"}]},"secondary/华":{"proxies":[{"name":"private-label"}]}}}"#);
    failure(probe("0", snapshot, "1"), "多个节点来源");
    router.write("sources.json", r#"{"providers":{"primary":{"proxies":[]},"secondary/华":{"proxies":[{"name":"private-label"}]}}}"#);
    assert!(success(probe("0", snapshot, "1")).contains(r#""delay_ms":37"#));
    assert_eq!(
        group_probes(&router),
        ["top-level", "primary", "secondary/华"]
    );
    router.write("bad-probe", "");
    failure(probe("0", snapshot, "1"), "测速未得到有效结果");
    assert!(router.writes().is_empty());
}
