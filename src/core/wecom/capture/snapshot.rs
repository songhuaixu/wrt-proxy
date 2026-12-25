use std::fs;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::core::nodes::{Controller, managed_config, node_key};
use crate::core::time::parse_timestamp;

const SAMPLE_WINDOW: Duration = Duration::from_millis(400);
const MAX_HOPS: usize = 16;
const MAX_MEMBERS: usize = 128;

pub(super) fn collect(root: &Path) -> Value {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|time| time.as_secs());
    let mut config = fs::read(root.join("var/run/wrt-proxy/config.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let mem_available_kib = fs::read_to_string(root.join("proc/meminfo"))
        .ok()
        .and_then(|text| mem_available(&text));
    let conntrack_count = read_counter(&root.join("proc/sys/net/netfilter/nf_conntrack_count"));
    let conntrack_max = read_counter(&root.join("proc/sys/net/netfilter/nf_conntrack_max"));
    let controller = config
        .as_ref()
        .and_then(|value| Controller::from_value(value).ok());
    let proxies = controller
        .as_ref()
        .and_then(|api| api.get_json::<Value>("/proxies", 1, "").ok());
    let first = sample(root);
    let sampled_at = Instant::now();
    std::thread::sleep(SAMPLE_WINDOW);
    let second = sample(root);
    let elapsed_ms = sampled_at
        .elapsed()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX);
    let provider = controller.as_ref().and_then(|api| {
        api.get_json::<Value>("/providers/proxies/primary", 1, "")
            .ok()
    });
    if let Some(config) = config.as_mut().filter(|config| managed_config(config)) {
        config["mode"] = controller
            .as_ref()
            .and_then(|api| api.get_json::<Value>("/configs", 1, "").ok())
            .and_then(|live| live.get("mode").cloned())
            .unwrap_or(Value::Null);
    }
    let difference = proc_delta(&first, &second);
    let route = match (config.as_ref(), proxies.as_ref()) {
        (Some(config), Some(proxies)) => route(
            config,
            proxies,
            provider.as_ref().unwrap_or(&Value::Null),
            now.unwrap_or(0),
        ),
        _ => Value::Null,
    };
    json!({
        "route": route,
        "resources": {
            "mem_available_kib": mem_available_kib,
            "cpu_percent": difference.cpu_percent,
            "conntrack_count": conntrack_count,
            "conntrack_max": conntrack_max,
            "interface_drops": difference.interface_drops,
            "tcp_retransmits": difference.tcp_retransmits,
            "interval_ms": elapsed_ms,
        }
    })
}

fn read_counter(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn mem_available(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let amount = line.strip_prefix("MemAvailable:")?;
        let mut fields = amount.split_ascii_whitespace();
        let number = fields.next()?.parse().ok()?;
        (fields.next() == Some("kB")).then_some(number)
    })
}

fn route(config: &Value, proxies: &Value, provider: &Value, now: u64) -> Value {
    if config["mode"].as_str() != Some("rule") {
        return Value::Null;
    }
    let group_name = config["rules"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .filter_map(Value::as_str)
        .find_map(|rule| {
            let mut parts = rule.split(',');
            (parts.next() == Some("MATCH"))
                .then(|| parts.next())
                .flatten()
        });
    let Some(group_name) = group_name else {
        return Value::Null;
    };
    let Some(groups) = proxies["proxies"].as_object() else {
        return Value::Null;
    };
    let Some(group) = groups.get(group_name) else {
        return Value::Null;
    };
    let managed = group_name == "PROXY"
        && managed_config(config)
        && group["type"] == "Selector"
        && group["all"].as_array().is_some_and(|members| {
            members
                .iter()
                .any(|member| member == crate::core::routing::AUTO)
        })
        && groups
            .get(crate::core::routing::AUTO)
            .is_some_and(|inner| inner["type"] == "Selector");
    let group_mode = if managed {
        match group["now"].as_str() {
            Some(name) if name == crate::core::routing::AUTO => Some("auto"),
            Some(_) => Some("fixed"),
            _ => None,
        }
    } else {
        match (group["type"].as_str(), group["fixed"].as_str()) {
            (Some("URLTest" | "Fallback" | "url-test" | "fallback"), Some("")) => Some("auto"),
            (Some("URLTest" | "Fallback" | "url-test" | "fallback"), Some(_)) => Some("fixed"),
            _ => None,
        }
    };
    let mut path = Vec::new();
    let selected = group["now"]
        .as_str()
        .and_then(|name| resolve(name, groups, &mut path));
    let outlet = selected.and_then(|name| match name {
        "DIRECT" => Some("direct"),
        "REJECT" | "REJECT-DROP" => Some("reject"),
        "COMPATIBLE" => None,
        _ => Some("proxy"),
    });
    let node = selected
        .filter(|_| outlet == Some("proxy"))
        .map(|name| node_info(name, groups, provider, now));
    let mut names = Vec::new();
    let mut visited = Vec::new();
    collect_members(group, groups, &mut visited, &mut names);
    let mut candidates = Vec::new();
    for name in names {
        if selected == Some(name) || is_builtin(name) {
            continue;
        }
        let cached = cached_node(name, groups, provider);
        let alive = cached.and_then(|entry| entry["alive"].as_bool());
        let delay = latest(cached)
            .and_then(|point| point["delay"].as_u64())
            .filter(|&ms| ms > 0);
        candidates.push((name, alive, delay));
    }
    candidates.sort_by_key(|(_, alive, delay)| {
        (
            match alive {
                Some(true) => 0,
                None => 1,
                Some(false) => 2,
            },
            delay.unwrap_or(u64::MAX),
        )
    });
    let alternatives: Vec<_> = candidates
        .into_iter()
        .take(2)
        .map(|(name, _, _)| node_info(name, groups, provider, now))
        .collect();
    json!({
        "routing_mode": "rule",
        "group_id": node_key(group_name),
        "group_mode": group_mode,
        "outlet": outlet,
        "node": node,
        "alternatives": alternatives
    })
}

fn is_builtin(name: &str) -> bool {
    matches!(
        name,
        "DIRECT" | "REJECT" | "REJECT-DROP" | "PASS" | "COMPATIBLE" | "GLOBAL"
    )
}

fn is_group(proxy: &Value) -> bool {
    matches!(
        proxy["type"].as_str(),
        Some(
            "URLTest"
                | "Fallback"
                | "Selector"
                | "LoadBalance"
                | "Relay"
                | "url-test"
                | "fallback"
                | "select"
                | "load-balance"
                | "relay"
        )
    )
}

fn resolve<'a>(
    name: &'a str,
    proxies: &'a Map<String, Value>,
    path: &mut Vec<&'a str>,
) -> Option<&'a str> {
    if path.len() == MAX_HOPS || path.contains(&name) {
        return None;
    }
    let Some(group) = proxies.get(name).filter(|proxy| is_group(proxy)) else {
        return Some(name);
    };
    if matches!(
        group["type"].as_str(),
        Some("LoadBalance" | "Relay" | "load-balance" | "relay")
    ) {
        return None;
    }
    path.push(name);
    let found = group["now"]
        .as_str()
        .and_then(|next| resolve(next, proxies, path));
    path.pop();
    found
}

fn collect_members<'a>(
    group: &'a Value,
    proxies: &'a Map<String, Value>,
    path: &mut Vec<&'a str>,
    names: &mut Vec<&'a str>,
) {
    if path.len() == MAX_HOPS || names.len() >= MAX_MEMBERS {
        return;
    }
    for name in group["all"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if names.len() >= MAX_MEMBERS {
            break;
        }
        if let Some(nested) = proxies.get(name).filter(|proxy| is_group(proxy)) {
            if !path.contains(&name) {
                path.push(name);
                collect_members(nested, proxies, path, names);
                path.pop();
            }
        } else if !names.contains(&name) {
            names.push(name);
        }
    }
}

fn cached_node<'a>(
    name: &str,
    proxies: &'a Map<String, Value>,
    provider: &'a Value,
) -> Option<&'a Value> {
    provider["proxies"]
        .as_array()
        .and_then(|nodes| {
            nodes
                .iter()
                .find(|node| node["name"].as_str() == Some(name))
        })
        .or_else(|| proxies.get(name))
}

fn latest(cached: Option<&Value>) -> Option<&Value> {
    cached
        .and_then(|entry| entry["history"].as_array())
        .and_then(|history| history.last())
}

fn node_info(name: &str, proxies: &Map<String, Value>, provider: &Value, now: u64) -> Value {
    let cached = cached_node(name, proxies, provider);
    let history = latest(cached);
    let delay = history
        .and_then(|point| point["delay"].as_u64())
        .filter(|&ms| ms > 0);
    let age = history
        .and_then(|point| point["time"].as_str())
        .and_then(parse_timestamp)
        .and_then(|time| now.checked_sub(time));
    json!({
        "id": node_key(name),
        "alive": cached.and_then(|entry| entry["alive"].as_bool()),
        "delay_ms": delay,
        "age_s": age,
    })
}

struct ProcSample {
    cpu: Option<(u64, u64)>,
    dev: Option<Vec<(String, u64, u64)>>,
    retransmits: Option<u64>,
}

struct ProcDelta {
    cpu_percent: Option<u64>,
    interface_drops: Option<u64>,
    tcp_retransmits: Option<u64>,
}

fn sample(root: &Path) -> ProcSample {
    let stat = fs::read_to_string(root.join("proc/stat")).unwrap_or_default();
    let dev = fs::read_to_string(root.join("proc/net/dev")).unwrap_or_default();
    let snmp = fs::read_to_string(root.join("proc/net/snmp")).unwrap_or_default();
    proc_sample(&stat, &dev, &snmp)
}

fn proc_sample(stat: &str, dev: &str, snmp: &str) -> ProcSample {
    let cpu = stat.lines().find_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        (fields.next() == Some("cpu"))
            .then(|| {
                let mut counters = [0_u64; 8];
                for counter in &mut counters {
                    *counter = fields.next()?.parse().ok()?;
                }
                let total = counters.into_iter().try_fold(0_u64, u64::checked_add)?;
                let idle = counters[3].checked_add(counters[4])?;
                Some((total, total.checked_sub(idle)?))
            })
            .flatten()
    });
    let dev = (dev.lines().take(2).count() == 2)
        .then(|| {
            dev.lines()
                .skip(2)
                .map(|line| {
                    let (name, counters) = line.split_once(':')?;
                    let name = name.trim();
                    if name.is_empty() {
                        return None;
                    }
                    let mut drops = [0; 2];
                    let mut count = 0;
                    for (index, field) in counters.split_ascii_whitespace().enumerate() {
                        let value = field.parse().ok()?;
                        if index == 3 {
                            drops[0] = value;
                        }
                        if index == 11 {
                            drops[1] = value;
                        }
                        count += 1;
                    }
                    (count >= 16).then_some((name.to_owned(), drops[0], drops[1]))
                })
                .collect::<Option<Vec<_>>>()
        })
        .flatten()
        .filter(|rows| !rows.is_empty());
    let retransmits = snmp
        .lines()
        .zip(snmp.lines().skip(1))
        .find_map(|(names, counts)| {
            let header = names.strip_prefix("Tcp:")?;
            let values = counts.strip_prefix("Tcp:")?;
            let index = header
                .split_ascii_whitespace()
                .position(|name| name == "RetransSegs")?;
            values.split_ascii_whitespace().nth(index)?.parse().ok()
        });
    ProcSample {
        cpu,
        dev,
        retransmits,
    }
}

fn proc_delta(first: &ProcSample, second: &ProcSample) -> ProcDelta {
    let cpu_percent = first
        .cpu
        .zip(second.cpu)
        .and_then(|((total1, busy1), (total2, busy2))| {
            let total = total2.checked_sub(total1)?;
            let busy = busy2.checked_sub(busy1)?;
            (total > 0 && busy <= total)
                .then(|| ((u128::from(busy) * 100) / u128::from(total)) as u64)
        });
    let interface_drops = first
        .dev
        .as_ref()
        .zip(second.dev.as_ref())
        .and_then(|(old, new)| {
            if old.len() != new.len() {
                return None;
            }
            old.iter().try_fold(0_u64, |sum, (name, rx, tx)| {
                let (_, rx_new, tx_new) = new.iter().find(|(other, _, _)| other == name)?;
                let drops = rx_new
                    .checked_sub(*rx)?
                    .checked_add(tx_new.checked_sub(*tx)?)?;
                sum.checked_add(drops)
            })
        });
    ProcDelta {
        cpu_percent,
        interface_drops,
        tcp_retransmits: first
            .retransmits
            .zip(second.retransmits)
            .and_then(|(old, new)| new.checked_sub(old)),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn managed_selectors_report_the_real_leaf_and_runtime_mode() {
        let config = json!({
            "mode":"rule",
            "rules":["MATCH,PROXY"],
            "proxy-groups":[
                {"name":"PROXY","type":"select","proxies":["WRT-AUTO","manual"],"use":["primary"]},
                {"name":"WRT-AUTO","type":"select","hidden":true,"use":["primary"]}
            ]
        });
        let mut proxies = json!({"proxies":{
            "PROXY":{"type":"Selector","now":"WRT-AUTO","all":["WRT-AUTO","manual"]},
            "WRT-AUTO":{"type":"Selector","now":"automatic","all":["automatic"]},
            "automatic":{"type":"Shadowsocks","alive":true}
        }});
        let provider =
            json!({"proxies":[{"name":"automatic","alive":true},{"name":"manual","alive":true}]});
        let report = route(&config, &proxies, &provider, 0);
        assert_eq!(report["group_mode"], "auto");
        assert_eq!(report["outlet"], "proxy");
        assert_eq!(report["node"]["id"], node_key("automatic"));
        assert_eq!(report["alternatives"][0]["id"], node_key("manual"));
        proxies["proxies"]["PROXY"]["now"] = json!("manual");
        let report = route(&config, &proxies, &provider, 0);
        assert_eq!(report["group_mode"], "fixed");
        assert_eq!(report["node"]["id"], node_key("manual"));
        let mut unmanaged = config.clone();
        unmanaged["proxy-groups"][1]["type"] = json!("url-test");
        let report = route(&unmanaged, &proxies, &provider, 0);
        assert_eq!(report["group_mode"], Value::Null);
        let mut global = config;
        global["mode"] = json!("global");
        assert_eq!(route(&global, &proxies, &provider, 0), Value::Null);
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn match_route_resolves_nested_leaf_and_prefers_healthy_fast_alternatives() {
        let config =
            json!({"mode":"rule", "rules":["DOMAIN-SUFFIX,private.test,DIRECT", "MATCH,PROXY"]});
        let proxies = json!({"proxies":{
            "PROXY":{"type":"URLTest","now":"nested","fixed":"","all":["nested","other","fast"]},
            "nested":{"type":"Selector","now":"chosen","all":["chosen"]},
            "chosen":{"type":"Shadowsocks"}, "other":{"type":"Shadowsocks"}, "fast":{"type":"Shadowsocks"}
        }});
        let provider = json!({"proxies":[
            {"name":"chosen","alive":true,"history":[{"delay":48,"time":"2026-12-24T15:32:05.135042913Z"}]},
            {"name":"other","alive":false,"history":[{"delay":12,"time":"2026-12-24T15:32:05Z"}]},
            {"name":"fast","alive":true,"history":[{"delay":20,"time":"2026-12-24T15:32:04Z"}]}
        ]});
        let result = route(&config, &proxies, &provider, 1_798_126_326);
        assert_eq!(
            result["group_id"],
            json!(crate::core::nodes::node_key("PROXY"))
        );
        assert_eq!(result["group_mode"], "auto");
        assert_eq!(
            result["node"]["id"],
            json!(crate::core::nodes::node_key("chosen"))
        );
        assert_eq!(result["node"]["alive"], true);
        assert_eq!(result["node"]["delay_ms"], 48);
        assert_eq!(result["node"]["age_s"], 1);
        assert_eq!(
            result["alternatives"][0]["id"],
            json!(crate::core::nodes::node_key("fast"))
        );
        assert_eq!(
            result["alternatives"][1]["id"],
            json!(crate::core::nodes::node_key("other"))
        );
        assert_eq!(result["alternatives"][1]["alive"], false);
        let serialized = result.to_string();
        for secret in ["chosen", "other", "fast", "private.test", "PROXY"] {
            assert!(!serialized.contains(secret));
        }
    }

    #[test]
    fn cache_absence_and_cycle_never_infer_a_working_exit() {
        let config = json!({"mode":"rule", "rules":["MATCH,PROXY"]});
        let proxies = json!({"proxies":{
            "PROXY":{"type":"URLTest","now":"loop","all":["loop","uncached"]},
            "loop":{"type":"Selector","now":"PROXY","all":["PROXY"]},
            "uncached":{"type":"Shadowsocks"}
        }});
        let result = route(&config, &proxies, &json!({"proxies":[]}), 1_798_126_326);
        assert!(result["node"].is_null());
        assert_eq!(
            result["alternatives"][0]["id"],
            json!(crate::core::nodes::node_key("uncached"))
        );
        assert!(result["alternatives"][0]["alive"].is_null());
        assert!(result["alternatives"][0]["delay_ms"].is_null());
        assert!(result["alternatives"][0]["age_s"].is_null());
    }

    #[test]
    fn fixed_group_retains_unknown_health_and_rejects_future_cache_time() {
        let config = json!({"mode":"rule","rules":["MATCH,PROXY"]});
        let proxies = json!({"proxies":{
            "PROXY":{"type":"URLTest","now":"chosen","fixed":"chosen","all":["chosen"]},
            "chosen":{"type":"Shadowsocks"}
        }});
        let provider = json!({"proxies":[{
            "name":"chosen","history":[{"delay":30,"time":"2026-12-24T15:32:07Z"}]
        }]});
        let result = route(&config, &proxies, &provider, 1_798_126_326);
        assert_eq!(result["group_mode"], "fixed");
        assert!(result["node"]["alive"].is_null());
        assert!(result["node"]["age_s"].is_null());
        assert_eq!(result["node"]["delay_ms"], 30);
    }

    #[test]
    fn changed_interfaces_have_no_comparable_drop_delta() {
        let before = proc_sample(
            "",
            "Inter-| Receive | Transmit\n face | fields\n eth0: 0 0 0 2 0 0 0 0 0 0 0 3 0 0 0 0\n",
            "",
        );
        let after = proc_sample(
            "",
            "Inter-| Receive | Transmit\n face | fields\n eth1: 0 0 0 4 0 0 0 0 0 0 0 5 0 0 0 0\n",
            "",
        );
        assert_eq!(proc_delta(&before, &after).interface_drops, None);
    }

    #[test]
    fn unsigned_counters_do_not_wrap_or_fabricate_missing_data() {
        let first = proc_sample(
            "cpu  100 0 20 500 10 0 0 0\n",
            "Inter-| Receive | Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n eth0: 1 2 3 4 0 0 0 0 1 2 3 5 0 0 0 0\n",
            "Tcp: RetransSegs InSegs\nTcp: 7 50\n",
        );
        let second = proc_sample(
            "cpu  120 0 30 530 10 0 0 0\n",
            "Inter-| Receive | Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n eth0: 1 2 3 6 0 0 0 0 1 2 3 8 0 0 0 0\n",
            "Tcp: RetransSegs InSegs\nTcp: 9 51\n",
        );
        let delta = proc_delta(&first, &second);
        assert_eq!(delta.cpu_percent, Some(50));
        assert_eq!(delta.interface_drops, Some(5));
        assert_eq!(delta.tcp_retransmits, Some(2));
        let old = proc_sample(
            "cpu  200 0 30 530 10 0 0 0\n",
            "",
            "Tcp: RetransSegs\nTcp: 10\n",
        );
        let bad = proc_delta(&old, &second);
        assert_eq!(bad.cpu_percent, None);
        assert_eq!(bad.interface_drops, None);
        assert_eq!(bad.tcp_retransmits, None);
    }
}
