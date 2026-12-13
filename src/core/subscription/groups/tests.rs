use super::*;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Cache(PathBuf);

impl Cache {
    fn new(contents: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "wrt-proxy-groups-{}-{}.yaml",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&path, contents).unwrap();
        Self(path)
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn base_groups() -> Value {
    json!([{"name": "PROXY", "type": "fallback", "use": ["primary"],
            "url": "https://www.gstatic.com/generate_204", "interval": 1800}])
}

fn runtime(base: &Value, cache: Option<&str>) -> Vec<Value> {
    let cache = cache.map(Cache::new);
    let mut config = json!({"proxy-providers": {"primary": {"type": "http"}}});
    apply(
        &mut config,
        Some(base),
        cache.as_ref().map(|c| c.0.as_path()),
    )
    .unwrap();
    config["proxy-groups"].as_array().unwrap().clone()
}

fn group<'a>(groups: &'a [Value], name: &str) -> &'a Value {
    groups.iter().find(|g| g["name"] == name).unwrap()
}

#[test]
fn imported_automatic_group_excludes_subscription_info_nodes() {
    let cache = "proxy-groups:\n  - {name: 自动选择, type: url-test, proxies: [\"发布页: vx.example\", \"日本 03\"]}\n";

    let groups = runtime(&base_groups(), Some(cache));

    let auto = group(&groups, "自动选择");
    assert_eq!(auto["exclude-filter"], INFO_NODE_FILTER);
    assert_eq!(auto["use"], json!(["primary"]));
}

#[test]
fn imported_select_group_keeps_every_member_selectable() {
    let cache = "proxy-groups:\n  - {name: 节点选择, type: select, proxies: [\"官网: example\", \"日本 03\"]}\n";

    let groups = runtime(&base_groups(), Some(cache));

    assert!(group(&groups, "节点选择").get("exclude-filter").is_none());
}

#[test]
fn base_automatic_group_excludes_info_nodes_without_subscription_groups() {
    let groups = runtime(&base_groups(), None);

    assert_eq!(group(&groups, "PROXY")["exclude-filter"], INFO_NODE_FILTER);
}

#[test]
fn explicit_group_exclude_filter_is_kept() {
    let base = json!([{"name": "PROXY", "type": "url-test", "use": ["primary"],
                       "exclude-filter": "美国"}]);

    let groups = runtime(&base, None);

    assert_eq!(group(&groups, "PROXY")["exclude-filter"], "美国");
}

#[test]
fn automatic_group_without_primary_provider_is_unchanged() {
    let base = json!([{"name": "Local", "type": "fallback", "proxies": ["DIRECT"]}]);

    let groups = runtime(&base, None);

    assert!(group(&groups, "Local").get("exclude-filter").is_none());
}

#[test]
fn info_node_filter_names_common_subscription_notices() {
    let filter = INFO_NODE_FILTER;

    for keyword in [
        "剩余",
        "到期",
        "过期",
        "重置",
        "官网",
        "发布页",
        "网址",
        "套餐",
    ] {
        assert!(filter.contains(keyword), "{keyword}");
    }
    assert!(filter.starts_with("(?i)"));
}
