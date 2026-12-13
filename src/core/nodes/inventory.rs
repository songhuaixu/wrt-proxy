use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Write;

use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::labels::PrivateLabels;
use super::{
    Controller, OUTPUT_ERROR, PROVIDER, PROVIDER_ERROR, node_snapshot, valid_selection, write_json,
};

#[derive(Deserialize)]
struct Provider<T> {
    proxies: Vec<T>,
}

#[derive(Deserialize)]
struct NodeIdentity {
    name: String,
}

#[derive(Deserialize)]
struct Node {
    name: String,
    alive: bool,
    #[serde(default, deserialize_with = "latest_delay")]
    history: Option<Delay>,
    #[serde(default)]
    server: Value,
    #[serde(default)]
    port: Value,
    #[serde(default)]
    password: Value,
    #[serde(default)]
    uuid: Value,
    #[serde(default)]
    url: Value,
}

#[derive(Serialize)]
struct NodeRow<'a> {
    label: Cow<'a, str>,
    alive: bool,
    delay_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delay_at: Option<u64>,
}

struct Delay {
    ms: u64,
    at: Option<u64>,
}

fn latest_delay<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Delay>, D::Error> {
    struct Latest;

    impl<'de> Visitor<'de> for Latest {
        type Value = Option<Delay>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a Mihomo delay history")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
            let mut last = Value::Null;
            while let Some(sample) = sequence.next_element::<Value>()? {
                last = sample;
            }
            Ok(last["delay"]
                .as_u64()
                .filter(|&delay| delay > 0)
                .map(|ms| Delay {
                    ms,
                    at: last["time"]
                        .as_str()
                        .and_then(crate::core::time::parse_timestamp),
                }))
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
            Ok(None)
        }
    }

    deserializer.deserialize_any(Latest)
}

pub(super) fn show_nodes(
    controller: &Controller,
    config: &Value,
    json: bool,
    output: &mut impl Write,
) -> Result<(), String> {
    let provider: Provider<Node> = controller.get_json(PROVIDER, 3, PROVIDER_ERROR)?;
    let private = private_labels(config, &provider.proxies);
    let rows = provider.proxies.iter().map(|node| NodeRow {
        label: if json {
            private.line_label(&node.name)
        } else {
            private.label(&node.name).into()
        },
        alive: node.alive,
        delay_ms: node.history.as_ref().map(|delay| delay.ms),
        delay_at: node.history.as_ref().and_then(|delay| delay.at),
    });
    if json {
        #[derive(Serialize)]
        struct Inventory<'a> {
            snapshot: String,
            nodes: Vec<NodeRow<'a>>,
        }
        return write_json(
            output,
            &Inventory {
                snapshot: node_snapshot(provider.proxies.iter().map(|node| node.name.as_str()))?,
                nodes: rows.collect(),
            },
        );
    }
    for row in rows {
        let name = serde_json::to_string(&row.label).map_err(|_| OUTPUT_ERROR)?;
        let delay = row
            .delay_ms
            .map_or_else(|| "-".into(), |delay| delay.to_string());
        writeln!(output, "NODE={name} ALIVE={} DELAY_MS={delay}", row.alive)
            .map_err(|_| OUTPUT_ERROR)?;
    }
    Ok(())
}

fn private_labels<'a>(config: &'a Value, nodes: &'a [Node]) -> PrivateLabels<'a> {
    let mut private = PrivateLabels::new(config, []);
    for node in nodes {
        for field in [
            &node.server,
            &node.port,
            &node.password,
            &node.uuid,
            &node.url,
        ] {
            private.add(field);
        }
    }
    private
}

pub(super) fn healthy_labels(
    controller: &Controller,
    config: &Value,
) -> Result<BTreeSet<String>, String> {
    let provider: Provider<Node> = controller.get_json(PROVIDER, 3, PROVIDER_ERROR)?;
    let private = private_labels(config, &provider.proxies);
    let mut known = BTreeMap::new();
    for node in &provider.proxies {
        let label = private.line_label(&node.name);
        known
            .entry(label)
            .and_modify(|value| *value = false)
            .or_insert(node.alive && node.history.is_some());
    }
    Ok(known
        .into_iter()
        .filter_map(|(label, healthy)| healthy.then(|| label.into_owned()))
        .collect())
}

pub(super) fn selected_name(
    controller: &Controller,
    snapshot: &str,
    index: usize,
    unique: bool,
) -> Result<String, String> {
    let mut provider: Provider<NodeIdentity> = controller.get_json(PROVIDER, 3, PROVIDER_ERROR)?;
    if node_snapshot(provider.proxies.iter().map(|node| node.name.as_str()))? != snapshot {
        return Err("节点列表已变更，请刷新后重试。".into());
    }
    let selected = provider
        .proxies
        .get(index)
        .filter(|node| valid_selection(&node.name))
        .ok_or("无效的节点选择，请刷新后重试。")?;
    if unique
        && provider
            .proxies
            .iter()
            .filter(|node| node.name == selected.name)
            .take(2)
            .count()
            > 1
    {
        return Err("存在同名节点，无法单独测速。".into());
    }
    Ok(provider.proxies.swap_remove(index).name)
}

pub(super) fn ordered_names(controller: &Controller) -> Result<Vec<String>, String> {
    let provider: Provider<NodeIdentity> = controller.get_json(PROVIDER, 3, PROVIDER_ERROR)?;
    Ok(provider.proxies.into_iter().map(|node| node.name).collect())
}

pub(super) fn display_names(
    controller: &Controller,
    config: &Value,
    names: &[String],
) -> Result<Vec<String>, String> {
    let provider = verified_provider(controller, names)?;
    let private = private_labels(config, &provider.proxies);
    Ok(names
        .iter()
        .map(|name| private.line_label(name).into_owned())
        .collect())
}

pub(super) fn score_nodes(
    controller: &Controller,
    config: &Value,
    names: &[String],
) -> Result<Vec<super::scores::NodeMetadata>, String> {
    let provider = verified_provider(controller, names)?;
    let private = private_labels(config, &provider.proxies);
    Ok(provider
        .proxies
        .iter()
        .map(|node| {
            let label = private.rule_label(&node.name);
            super::scores::NodeMetadata {
                multiplier: crate::exit_score::billing_multiplier(&label),
                label,
                delay_ms: node.history.as_ref().map(|delay| delay.ms),
                delay_at: node.history.as_ref().and_then(|delay| delay.at),
            }
        })
        .collect())
}

pub(super) fn cached_delays(controller: &Controller) -> Vec<(u64, u64)> {
    let Ok(provider) = controller.get_json::<Provider<Node>>(PROVIDER, 2, PROVIDER_ERROR) else {
        return Vec::new();
    };
    provider
        .proxies
        .into_iter()
        .filter_map(|node| {
            let delay = node
                .history
                .map(|delay| delay.ms)
                .or_else(|| (!node.alive).then_some(0))?;
            Some((super::node_key(&node.name), delay))
        })
        .collect()
}

fn verified_provider(controller: &Controller, names: &[String]) -> Result<Provider<Node>, String> {
    let provider: Provider<Node> = controller.get_json(PROVIDER, 3, PROVIDER_ERROR)?;
    if !provider.proxies.iter().map(|node| &node.name).eq(names) {
        return Err("查询期间节点列表已变更，请刷新后重试。".into());
    }
    Ok(provider)
}
