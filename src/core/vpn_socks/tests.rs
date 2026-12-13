use serde_json::{Value, json};

use super::{Credentials, Settings, apply, parse_credentials, snippet};

const PASSWORD: &str = "0123456789abcdef0123456789abcdef";

fn credentials() -> Credentials {
    parse_credentials(&format!("legacy:{PASSWORD}\n")).unwrap()
}

fn base(rules: &[&str]) -> Value {
    json!({
        "listeners": [{"name": "lan-tproxy", "type": "tproxy", "port": "7893"}],
        "rules": rules,
    })
}

fn socks_listeners(config: &Value) -> Vec<&Value> {
    config["listeners"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|listener| listener["name"] == "vpn-socks")
        .collect()
}

#[test]
fn parses_the_line_earlier_versions_wrote_with_default_settings() {
    let parsed = credentials();
    assert_eq!(parsed.settings.username, "legacy");
    assert_eq!(parsed.settings.proxy_name, "router-vpn");
    assert_eq!(parsed.settings.vpn_node, None);
    assert_eq!(parsed.password, PASSWORD);
}

#[test]
fn parses_the_saved_json_object() {
    let text = json!({"username": "alice", "password": PASSWORD, "proxy_name": "家里",
        "group_name": "内网", "vpn_node": "office-direct", "health_url": "https://intranet.example.test/ok"})
    .to_string();
    let parsed = parse_credentials(&text).unwrap();
    assert_eq!(parsed.settings.username, "alice");
    assert_eq!(parsed.settings.group_name, "内网");
    assert_eq!(parsed.settings.vpn_node.as_deref(), Some("office-direct"));
    assert_eq!(parsed.password, PASSWORD);
}

#[test]
fn settings_are_checked_at_the_boundary() {
    let parsed = Settings::parse(b"{}").unwrap();
    assert_eq!(
        (
            parsed.username.as_str(),
            parsed.proxy_name.as_str(),
            parsed.group_name.as_str()
        ),
        ("vpn", "router-vpn", "内网 VPN")
    );
    for input in [
        r#"[]"#,
        r#"{"password": "0123456789abcdef"}"#,
        r#"{"extra": 1}"#,
        r#"{"username": "has space"}"#,
        r#"{"username": ""}"#,
        r#"{"proxy_name": ""}"#,
        r#"{"group_name": "a,b"}"#,
        r#"{"vpn_node": "line\nbreak"}"#,
        r#"{"health_url": "ftp://intranet.example.test"}"#,
        r#"{"health_url": "https://intranet.example.test/a b"}"#,
    ] {
        assert!(Settings::parse(input.as_bytes()).is_none(), "{input}");
    }
}

#[test]
fn rejects_malformed_credentials() {
    for text in [
        "",
        "legacy",
        "legacy:",
        "a:b:c",
        "legacy:short",
        "legacy:0123456789abcdef\nextra",
        "leg acy:0123456789abcdef",
        "legacy:0123456789abcdef\n\n",
        r#"{"username": "vpn"}"#,
        r#"{"username": "vpn", "password": "short"}"#,
        r#"{"username": "vpn", "password": "0123456789abcdef", "extra": 1}"#,
    ] {
        assert!(parse_credentials(text).is_none(), "{text:?}");
    }
}

#[test]
fn adds_a_listener_and_a_domain_only_sub_rule() {
    let mut config = base(&[
        "DOMAIN-SUFFIX,intranet.example.test,DIRECT",
        "DOMAIN,a.example,DIRECT",
        "DOMAIN-SUFFIX,p.example,PROXY",
        "IP-CIDR,10.0.0.0/8,DIRECT,no-resolve",
        "MATCH,PROXY",
    ]);
    apply(&mut config, Some(&credentials())).unwrap();
    assert_eq!(
        config["listeners"].as_array().unwrap().last().unwrap(),
        &json!({
            "name": "vpn-socks",
            "type": "socks",
            "listen": "0.0.0.0",
            "port": 7895,
            "udp": false,
            "users": [{"username": "legacy", "password": PASSWORD}],
            "rule": "vpn-socks",
        })
    );
    assert_eq!(
        config["sub-rules"]["vpn-socks"],
        json!([
            "DOMAIN-SUFFIX,intranet.example.test,DIRECT",
            "DOMAIN,a.example,DIRECT",
            "MATCH,REJECT",
        ])
    );
}

#[test]
fn applying_twice_keeps_one_entry_and_none_removes_it() {
    let mut config = base(&["DOMAIN-SUFFIX,intranet.example.test,DIRECT", "MATCH,PROXY"]);
    apply(&mut config, Some(&credentials())).unwrap();
    apply(&mut config, Some(&credentials())).unwrap();
    assert_eq!(socks_listeners(&config).len(), 1);

    apply(&mut config, None).unwrap();
    assert!(socks_listeners(&config).is_empty());
    assert!(config.get("sub-rules").is_none());
    assert_eq!(config["listeners"][0]["name"], "lan-tproxy");
}

#[test]
fn removing_keeps_other_sub_rules() {
    let mut config = base(&["DOMAIN-SUFFIX,intranet.example.test,DIRECT"]);
    config["sub-rules"] = json!({"other": ["MATCH,DIRECT"]});
    apply(&mut config, Some(&credentials())).unwrap();
    apply(&mut config, None).unwrap();
    assert_eq!(config["sub-rules"], json!({"other": ["MATCH,DIRECT"]}));
}

#[test]
fn refuses_without_direct_domain_rules() {
    let mut config = base(&["MATCH,PROXY"]);
    let error = apply(&mut config, Some(&credentials())).unwrap_err();
    assert_eq!(
        error,
        "基础配置没有直连域名规则，未开启内网 VPN SOCKS 入口。"
    );
    assert!(socks_listeners(&config).is_empty());
    assert!(config.get("sub-rules").is_none());
}

#[test]
fn snippet_without_a_vpn_node_routes_straight_to_the_inbound_and_says_how_to_add_the_group() {
    let config = base(&["DOMAIN-SUFFIX,intranet.example.test,DIRECT", "MATCH,PROXY"]);
    let text = snippet(&credentials(), "", &config);
    assert!(text.contains(&format!(
        "  - {{name: \"router-vpn\", type: socks5, server: <路由器 WAN 地址>, port: 7895, username: \"legacy\", password: \"{PASSWORD}\", udp: false}}"
    )), "{text}");
    assert!(!text.contains("proxy-groups"), "{text}");
    assert!(
        text.contains("  - \"DOMAIN-SUFFIX,intranet.example.test,router-vpn\""),
        "{text}"
    );
    assert!(text.contains("vpn socks configure"), "{text}");
}

#[test]
fn snippet_with_a_vpn_node_adds_a_fallback_group_for_the_rules() {
    let text = json!({"username": "alice", "password": PASSWORD, "proxy_name": "家里内网 VPN",
        "group_name": "内网", "vpn_node": "office-direct", "health_url": "https://intranet.example.test/ok"})
    .to_string();
    let config = base(&["DOMAIN,a.example.test,DIRECT"]);
    let text = snippet(&parse_credentials(&text).unwrap(), "192.0.2.10", &config);
    assert!(text.contains("server: 192.0.2.10"), "{text}");
    assert!(text.contains(
        "  - {name: \"内网\", type: fallback, proxies: [\"office-direct\", \"家里内网 VPN\"], url: \"https://intranet.example.test/ok\", interval: 60}"
    ), "{text}");
    assert!(
        text.ends_with("rules:\n  - \"DOMAIN,a.example.test,内网\""),
        "{text}"
    );
}
