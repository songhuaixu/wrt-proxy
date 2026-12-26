use super::*;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

fn execute_to_buffer(arguments: &[&str]) -> (Result<(), String>, Vec<u8>) {
    let args: Vec<OsString> = arguments.iter().map(OsString::from).collect();
    let mut output = Vec::new();
    let result = execute(&args, &mut output);
    (result, output)
}

#[test]
fn distinct_subnets_preserve_the_check_message() {
    let (result, message) = execute_to_buffer(&[
        "network-check",
        "br-lan",
        "wan.10",
        "192.168.1.1",
        "24",
        "192.168.0.19",
        "24",
    ]);
    assert_eq!(result, Ok(()));
    assert_eq!(
        String::from_utf8(message).unwrap(),
        "独立网段检查通过：LAN=br-lan/192.168.1.1 WAN=wan.10/192.168.0.19\n"
    );
}

#[test]
fn rejects_overlap_in_either_direction_when_masks_differ() {
    for (lan_bits, wan_bits) in [("24", "16"), ("16", "24"), ("32", "0")] {
        let (result, output) = execute_to_buffer(&[
            "network-check",
            "br-lan",
            "eth0",
            "192.168.1.1",
            lan_bits,
            "192.168.2.19",
            wan_bits,
        ]);
        assert_eq!(result.unwrap_err(), "LAN 与 WAN 网段重叠，拒绝启用分流。");
        assert!(output.is_empty());
    }
}

#[test]
fn rejects_missing_invalid_and_duplicate_interfaces_without_printing_inputs() {
    for (lan, wan, address, prefix, want) in [
        (
            "",
            "eth1",
            "192.168.1.1",
            "24",
            "未检测到独立且有 IPv4 地址的 LAN/WAN；先完成二级路由。未启用分流。",
        ),
        (
            "eth0",
            "eth0",
            "192.168.1.1",
            "24",
            "LAN/WAN 使用同一个设备，拒绝启用分流。",
        ),
        (
            "br-lan\nprivate",
            "eth1",
            "192.168.1.1",
            "24",
            "接口名称无效。",
        ),
        (
            "br-lan",
            "eth1",
            "192.168.1.999",
            "24",
            "LAN 或 WAN 的 IPv4 地址或掩码无效。",
        ),
        (
            "br-lan",
            "eth1",
            "192.168.1.1",
            "33",
            "LAN 或 WAN 的 IPv4 地址或掩码无效。",
        ),
        (
            "br-lan",
            "eth1",
            "192.168.1.1",
            "+4",
            "LAN 或 WAN 的 IPv4 地址或掩码无效。",
        ),
    ] {
        let (result, stdout) = execute_to_buffer(&[
            "network-check",
            lan,
            wan,
            address,
            prefix,
            "192.168.0.19",
            "24",
        ]);
        assert_eq!(result.unwrap_err(), want);
        assert!(stdout.is_empty());
    }
}

struct Fixture(PathBuf);

impl Fixture {
    fn new(data: &[u8]) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "wrt-proxy-network-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("input"), data).unwrap();
        Self(dir)
    }

    fn input(&self) -> String {
        self.0.join("input").into_os_string().into_string().unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn nft_render_keeps_the_prefix_and_full_rule_policy() {
    let fixture = Fixture::new(b"define CHINA4 = { 198.18.0.0/24 }\n");
    let (result, output) =
        execute_to_buffer(&["network-rules", &fixture.input(), "lan.10", "wan:1"]);
    assert_eq!(result, Ok(()));
    assert_eq!(
        String::from_utf8(output).unwrap(),
        r#"define CHINA4 = { 198.18.0.0/24 }
table inet wrt_proxy {
 set local4 {
  type ipv4_addr; flags interval;
  elements = { 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16, 172.16.0.0/12, 192.168.0.0/16, 224.0.0.0/4, 240.0.0.0/4 }
 }
 set china4 { type ipv4_addr; flags interval; elements = $CHINA4; }
 chain clients {
  type filter hook prerouting priority -150; policy accept;
  iifname != "lan.10" return
  meta nfproto != ipv4 return
  fib daddr type local return
  meta l4proto { tcp, udp } th dport 53 return
  ip daddr @local4 return
  ip daddr @china4 return
  meta l4proto { tcp, udp } meta mark set meta mark | 0x40000000 tproxy to :7893 accept
 }
 chain ipv6_guard {
  type filter hook forward priority -5; policy accept;
  iifname "lan.10" oifname "wan:1" meta nfproto ipv6 reject with icmpv6 type admin-prohibited
 }
}
"#
    );
}

#[test]
fn nft_render_rejects_bad_interfaces_and_unreadable_prefixes_before_writing() {
    let fixture = Fixture::new(b"private input");
    let (result, output) =
        execute_to_buffer(&["network-rules", &fixture.input(), "br-lan", "\"bad"]);
    assert_eq!(result.unwrap_err(), "接口名称无效。");
    assert!(output.is_empty());

    let (result, output) = execute_to_buffer(&[
        "network-rules",
        &(fixture.input() + ".missing"),
        "br-lan",
        "eth0",
    ]);
    assert_eq!(result.unwrap_err(), "无法读取国内地址规则。");
    assert!(output.is_empty());
}

#[test]
fn runtime_config_changes_only_the_first_listener_address() {
    let mut expected = json!({
        "listeners": [
            {"listen": "127.0.0.1", "port": 7890},
            {"listen": "127.0.0.1", "port": 7891}
        ],
        "nested": {"secret": "example-token", "enabled": true},
    });
    let fixture = Fixture::new(&serde_json::to_vec(&expected).unwrap());
    let (result, output) = execute_to_buffer(&["network-runtime", &fixture.input(), "192.168.1.1"]);
    assert_eq!(result, Ok(()));
    expected["listeners"][0]["listen"] = json!("192.168.1.1");
    assert_eq!(serde_json::from_slice::<Value>(&output).unwrap(), expected);
}

#[test]
fn runtime_config_fails_closed_for_invalid_inputs() {
    let good = Fixture::new(br#"{"listeners":[{}]}"#);
    let bad_json = Fixture::new(b"private JSON parse diagnostic");
    let wrong_shape = Fixture::new(br#"{"listeners":[null],"secret":"example-token"}"#);
    for (path, address) in [
        (good.input(), "::1"),
        (bad_json.input(), "192.168.1.1"),
        (wrong_shape.input(), "192.168.1.1"),
        (good.input() + ".missing", "192.168.1.1"),
    ] {
        let (result, output) = execute_to_buffer(&["network-runtime", &path, address]);
        let error = result.unwrap_err();
        assert!(error.contains("无法生成 Mihomo 运行配置"), "{error}");
        assert!(output.is_empty());
    }
}

#[test]
fn rejects_incomplete_or_unknown_commands() {
    for args in [&[][..], &["network-check", "br-lan"], &["start"]] {
        let (result, output) = execute_to_buffer(args);
        assert_eq!(result.unwrap_err(), "无效的网络核心命令。");
        assert!(output.is_empty());
    }
}

/// A router root holding `etc/mihomo/config.json` and, when given, the VPN SOCKS credentials.
fn router_root(credentials: Option<&str>) -> Fixture {
    let fixture = Fixture::new(b"");
    let config = fixture.0.join("etc/mihomo/config.json");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(
        &config,
        br#"{"listeners":[{"listen":"127.0.0.1"}],"rules":["DOMAIN-SUFFIX,intranet.example.test,DIRECT","MATCH,PROXY"]}"#,
    )
    .unwrap();
    if let Some(credentials) = credentials {
        fs::write(fixture.0.join("etc/wrt-proxy-vpn-socks"), credentials).unwrap();
    }
    fixture
}

fn render_root(fixture: &Fixture) -> Value {
    let config = fixture.0.join("etc/mihomo/config.json");
    let (result, output) =
        execute_to_buffer(&["network-runtime", config.to_str().unwrap(), "192.168.1.1"]);
    assert_eq!(result, Ok(()));
    serde_json::from_slice(&output).unwrap()
}

#[test]
fn runtime_config_adds_the_vpn_socks_entry_when_credentials_exist() {
    let password = "0123456789abcdef0123456789abcdef";
    let config = render_root(&router_root(Some(&format!("legacy:{password}\n"))));
    let listener = &config["listeners"][1];
    assert_eq!(listener["name"], "vpn-socks");
    assert_eq!(listener["users"][0]["password"], password);
    assert_eq!(
        config["sub-rules"]["vpn-socks"],
        json!(["DOMAIN-SUFFIX,intranet.example.test,DIRECT", "MATCH,REJECT"])
    );
}

#[test]
fn runtime_config_skips_the_entry_for_missing_or_broken_credentials() {
    for credentials in [None, Some("broken")] {
        let config = render_root(&router_root(credentials));
        assert_eq!(
            config["listeners"].as_array().unwrap().len(),
            1,
            "{credentials:?}"
        );
        assert!(config.get("sub-rules").is_none());
    }
}

/// The domains the generated policy sends to the built-in mainland servers.
fn policy_domains(config: &Value) -> Vec<String> {
    let servers = json!([
        "https://223.5.5.5/dns-query",
        "https://120.53.53.53/dns-query"
    ]);
    config["dns"]["nameserver-policy"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(_, value)| **value == servers)
        .flat_map(|(key, _)| key.split(','))
        .map(String::from)
        .collect()
}

#[test]
fn runtime_config_resolves_popular_chinese_sites_through_mainland_dns() {
    let source = json!({"listeners": [{}], "dns": {
        "nameserver": ["https://192.0.2.1/dns-query#PROXY"],
    }});
    let fixture = Fixture::new(&serde_json::to_vec(&source).unwrap());
    let (result, output) = execute_to_buffer(&["network-runtime", &fixture.input(), "192.168.1.1"]);
    assert_eq!(result, Ok(()));
    let config: Value = serde_json::from_slice(&output).unwrap();
    let domains = policy_domains(&config);
    for name in ["cn", "taobao.com", "jd.com", "douyin.com", "163.com"] {
        assert!(domains.contains(&format!("+.{name}")), "{name}");
    }
    for name in ["google.com", "github.com", "com"] {
        assert!(!domains.contains(&format!("+.{name}")), "{name}");
    }
    assert_eq!(config["dns"]["nameserver"], source["dns"]["nameserver"]);
    // Mihomo refuses to start when a YAML key is longer than 1024 characters.
    for key in config["dns"]["nameserver-policy"]
        .as_object()
        .unwrap()
        .keys()
    {
        assert!(key.len() < 1024, "{}", key.len());
    }
}

#[test]
fn runtime_config_keeps_the_dns_policy_the_user_wrote() {
    let custom = json!("192.0.2.99");
    let source = json!({"listeners": [{}], "dns": {
        "nameserver": ["https://192.0.2.1/dns-query#PROXY"],
        "nameserver-policy": {
            "+.taobao.com": custom,
            "+.JD.com,.163.com,weibo.com": custom,
            "*.zhihu.com": custom,
            "+.net": custom,
            "+.intranet.example.test": custom,
        },
    }});
    let fixture = Fixture::new(&serde_json::to_vec(&source).unwrap());
    let (result, output) = execute_to_buffer(&["network-runtime", &fixture.input(), "192.168.1.1"]);
    assert_eq!(result, Ok(()));
    let config: Value = serde_json::from_slice(&output).unwrap();
    for (key, value) in source["dns"]["nameserver-policy"].as_object().unwrap() {
        assert_eq!(&config["dns"]["nameserver-policy"][key], value, "{key}");
    }
    let domains = policy_domains(&config);
    for name in [
        "taobao.com",
        "jd.com",
        "163.com",
        "weibo.com",
        "zhihu.com",
        "csdn.net",
    ] {
        assert!(!domains.contains(&format!("+.{name}")), "{name}");
    }
    assert!(domains.contains(&"+.douyin.com".into()));
}

#[test]
fn runtime_config_leaves_dns_alone_when_it_cannot_add_the_policy() {
    for dns in [
        json!({"enable": true}),
        json!({"nameserver": ["192.0.2.53"], "default-nameserver": ["192.0.2.53"]}),
        json!({"nameserver": ["https://192.0.2.1/dns-query#PROXY"], "nameserver-policy": "broken"}),
        json!({"nameserver": ["https://192.0.2.1/dns-query#PROXY"], "nameserver-policy": {"GeoSite:cn": "192.0.2.99"}}),
        json!({"nameserver": ["https://192.0.2.1/dns-query#PROXY"], "nameserver-policy": {"rule-set:cn": "192.0.2.99"}}),
    ] {
        let source = json!({"listeners": [{}], "dns": dns});
        let fixture = Fixture::new(&serde_json::to_vec(&source).unwrap());
        let (result, output) =
            execute_to_buffer(&["network-runtime", &fixture.input(), "192.168.1.1"]);
        assert_eq!(result, Ok(()));
        let config: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(config["dns"], source["dns"]);
    }
}
