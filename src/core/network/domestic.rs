//! Resolves popular Chinese sites through mainland DNS servers. The proxied DNS sees the exit
//! node's location, so CDNs answer it with addresses abroad and the traffic takes the proxy.
use std::collections::HashSet;

use serde_json::{Map, Value, json};

/// The 1500 most popular registrable domains (Tranco top 1M, 2026-12-26) in the `cn` list of
/// v2fly/domain-list-community 2c22408 (MIT), without 13 that serve users abroad, plus the
/// list's top-level domains.
const DOMAINS: &str = include_str!("domestic.txt");
/// AliDNS and DNSPod over HTTPS, reached directly. Over plain UDP, AliDNS at times answers with a
/// referral and no address, and Mihomo takes whichever answer arrives first.
const SERVERS: [&str; 2] = [
    "https://223.5.5.5/dns-query",
    "https://120.53.53.53/dns-query",
];
/// Mihomo reads the config as YAML, which rejects keys longer than 1024 characters.
const MAX_KEY: usize = 1000;

/// Adds the DNS policy to a generated runtime whose default DNS goes through the proxy. The
/// user's own policy always wins.
pub(super) fn configure(config: &mut Value) {
    let Some(dns) = config.get_mut("dns").and_then(Value::as_object_mut) else {
        return;
    };
    let proxied = dns
        .get("nameserver")
        .and_then(Value::as_array)
        .is_some_and(|servers| {
            servers
                .iter()
                .any(|server| server.as_str().is_some_and(|url| url.ends_with("#PROXY")))
        });
    if !proxied {
        return;
    }
    let policy = dns
        .entry("nameserver-policy")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(policy) = policy.as_object_mut() else {
        return;
    };
    // Mihomo tries sets in key order after the plain domains before them, so ours would win.
    if policy
        .keys()
        .map(|key| key.to_ascii_lowercase())
        .any(|key| key.starts_with("geosite:") || key.starts_with("rule-set:"))
    {
        return;
    }
    for key in keys(policy) {
        policy.insert(key, json!(SERVERS));
    }
}

/// Joins the domains the user's policy does not name, directly or through a parent domain, into
/// as few keys as the length limit allows.
fn keys(policy: &Map<String, Value>) -> Vec<String> {
    let taken: HashSet<String> = policy
        .keys()
        .flat_map(|key| key.split(','))
        .map(|name| {
            name.trim_start_matches(['+', '*', '.'])
                .to_ascii_lowercase()
        })
        .collect();
    let mut keys: Vec<String> = Vec::new();
    for domain in DOMAINS.lines() {
        let mut parents = std::iter::successors(Some(domain), |name| Some(name.split_once('.')?.1));
        if parents.any(|name| taken.contains(name)) {
            continue;
        }
        let name = format!("+.{domain}");
        match keys.last_mut() {
            Some(key) if key.len() + 1 + name.len() <= MAX_KEY => {
                key.push(',');
                key.push_str(&name);
            }
            _ => keys.push(name),
        }
    }
    keys
}
