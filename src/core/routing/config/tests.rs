use super::*;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

fn base() -> Value {
    json!({
        "proxy-providers": {"primary": {"type": "http", "url": "https://example.test/subscription", "path": "./providers/primary.yaml"}},
        "proxy-groups": [
            {"name": "PROXY", "type": "url-test", "use": ["primary"], "proxies": ["leaf"],
             "url": "https://www.gstatic.com/generate_204", "interval": 1800,
             "tolerance": 100, "exclude-filter": "(?i)剩余|到期|过期|重置|官网|发布页|网址|套餐|expire"},
            {"name": "OTHER", "type": "select", "proxies": ["DIRECT"]}
        ],
        "rules": ["MATCH,PROXY"]
    })
}

#[test]
fn converts_only_proxy_and_keeps_filtered_provider_candidates() {
    let mut value = base();
    configure(&mut value).unwrap();
    let groups = value["proxy-groups"].as_array().unwrap();
    assert_eq!(groups[0]["type"], "select");
    assert_eq!(groups[0]["proxies"], json!(["WRT-AUTO", "leaf"]));
    assert_eq!(groups[0]["use"], json!(["primary"]));
    assert_eq!(
        groups[0]["exclude-filter"],
        "(?i)剩余|到期|过期|重置|官网|发布页|网址|套餐|expire"
    );
    assert_eq!(groups[1], base()["proxy-groups"][1]);
    assert_eq!(groups[2]["type"], "select");
    assert_eq!(groups[2]["hidden"], true);
    assert_eq!(groups[2]["use"], json!(["primary"]));
    assert_eq!(
        groups[2]["exclude-filter"],
        "(?i)剩余|到期|过期|重置|官网|发布页|网址|套餐|expire"
    );
    assert!(groups[2].get("url").is_none());
    assert!(groups[2].get("proxies").is_none());
    assert_eq!(value["rules"], json!(["MATCH,PROXY"]));
    assert_eq!(
        value["proxy-providers"]["primary"]["health-check"]["enable"],
        true
    );
    assert_eq!(
        value["proxy-providers"]["primary"]["health-check"]["interval"],
        1800
    );
    assert_eq!(
        value["proxy-providers"]["primary"]["health-check"]["url"],
        "https://www.gstatic.com/generate_204"
    );
    assert_eq!(
        value["proxy-providers"]["primary"]["health-check"]["lazy"],
        false
    );
    let once = value.clone();
    configure(&mut value).unwrap();
    assert_eq!(value, once);
}

#[test]
fn rejects_custom_group_filters_and_disabled_provider_checks_without_mutation() {
    for (key, filter) in [
        ("filter", "^node-"),
        ("exclude-type", "Selector"),
        ("exclude-filter", "WRT-AUTO"),
    ] {
        let mut value = base();
        value["proxy-groups"][0][key] = json!(filter);
        let previous = value.clone();
        assert!(configure(&mut value).is_err());
        assert_eq!(value, previous);
    }

    let mut disabled = base();
    disabled["proxy-providers"]["primary"]["health-check"] = json!({
        "enable": false, "url":"https://example.test/health", "interval":1800
    });
    let previous = disabled.clone();
    assert!(configure(&mut disabled).is_err());
    assert_eq!(disabled, previous);
}

#[test]
fn rejects_auto_name_collisions_without_partially_changing_layout() {
    for field in ["proxy-groups", "proxy-providers", "proxies"] {
        let mut value = base();
        match field {
            "proxy-groups" => value[field]
                .as_array_mut()
                .unwrap()
                .push(json!({"name": "WRT-AUTO", "type": "select", "proxies": ["DIRECT"]})),
            "proxy-providers" => {
                value[field]["WRT-AUTO"] = json!({"type":"file", "path":"other.yaml"})
            }
            "proxies" => value[field] = json!([{"name": "WRT-AUTO", "type": "direct"}]),
            _ => unreachable!(),
        }
        let before = value.clone();
        assert!(configure(&mut value).is_err(), "{field}");
        assert_eq!(value, before, "{field}");
    }
}

#[test]
fn rejects_unsupported_proxy_topology_without_mutation() {
    for group in [
        json!({"name":"PROXY", "type":"fallback", "use":["primary"]}),
        json!({"name":"PROXY", "type":"url-test", "use":["secondary"]}),
        json!({"name":"PROXY", "type":"url-test", "use":["primary"], "proxies":["OTHER"]}),
    ] {
        let mut value = base();
        value["proxy-groups"][0] = group;
        let before = value.clone();
        assert!(configure(&mut value).is_err());
        assert_eq!(value, before);
    }
}

#[test]
fn migrates_existing_group_probe_settings_and_keeps_provider_filters() {
    let mut value = base();
    value["proxy-groups"][0]["timeout"] = json!(4000);
    value["proxy-groups"][0]["expected-status"] = json!("204");
    value["proxy-providers"]["primary"]["filter"] = json!("^node-");
    configure(&mut value).unwrap();
    let check = &value["proxy-providers"]["primary"]["health-check"];
    assert_eq!(check["timeout"], 4000);
    assert_eq!(check["expected-status"], "204");
    assert_eq!(value["proxy-providers"]["primary"]["filter"], "^node-");
}

#[test]
fn keeps_existing_provider_health_check_instead_of_replacing_its_schedule() {
    let mut value = base();
    value["proxy-providers"]["primary"]["health-check"] = json!({
        "enable": true, "url": "https://example.test/204", "interval": 300,
        "lazy": false
    });
    configure(&mut value).unwrap();
    assert_eq!(
        value["proxy-providers"]["primary"]["health-check"],
        json!({
            "enable": true, "url": "https://example.test/204", "interval": 300,
            "lazy": false
        })
    );
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "wrt-proxy-routing-config-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(root.join("etc/mihomo")).unwrap();
        fs::create_dir_all(root.join("usr/bin")).unwrap();
        fs::create_dir_all(root.join("var/run/wrt-proxy")).unwrap();
        fs::write(
            root.join("etc/mihomo/config.json"),
            serde_json::to_vec(&base()).unwrap(),
        )
        .unwrap();
        Self(root)
    }

    fn executable(&self, path: &str, body: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn failed_validation_does_not_enable_or_replace_running_configuration() {
    let fixture = Fixture::new();
    let original = serde_json::to_vec(&base()).unwrap();
    fs::write(fixture.0.join("var/run/wrt-proxy/config.json"), &original).unwrap();
    fixture.executable("usr/bin/mihomo", "exit 1");
    assert!(toggle(&fixture.0, true).is_err());
    assert!(!fixture.0.join("etc/wrt-proxy-routing").exists());
    assert_eq!(
        fs::read(fixture.0.join("var/run/wrt-proxy/config.json")).unwrap(),
        original
    );
}

#[test]
fn disabling_without_a_running_proxy_preserves_original_base_config() {
    let fixture = Fixture::new();
    fixture.executable("usr/bin/mihomo", "exit 0");
    let original = fs::read(fixture.0.join("etc/mihomo/config.json")).unwrap();
    toggle(&fixture.0, true).unwrap();
    assert!(fixture.0.join("etc/wrt-proxy-routing").is_file());
    toggle(&fixture.0, false).unwrap();
    assert!(!fixture.0.join("etc/wrt-proxy-routing").exists());
    assert_eq!(
        fs::read(fixture.0.join("etc/mihomo/config.json")).unwrap(),
        original
    );
}
