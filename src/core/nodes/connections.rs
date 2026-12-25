use std::io::{Read, Write};
use std::net::IpAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};

use super::labels::PrivateLabels;
use super::route_rules::rule_key;
use super::{Controller, ResponseError, node_snapshot, read_config, require_running};
use crate::route_match::{
    INVALID_TARGET, MAX_ROUTE_HOPS, MAX_TARGET_BYTES, Route, RouteReport, Target, WATCH_DURATION,
};

const MAX_ROUTES: usize = 8;
const WATCH_INTERVAL: Duration = Duration::from_millis(500);
const MAX_SAMPLE_DURATION: Duration = Duration::from_secs(2);

pub(in crate::core) fn run(
    root: &Path,
    input: impl Read,
    mut output: impl Write,
    watch: bool,
) -> Result<(), String> {
    let mut line = String::new();
    input
        .take(MAX_TARGET_BYTES as u64 + 2)
        .read_to_string(&mut line)
        .map_err(|_| INVALID_TARGET)?;
    let target = Target::parse(line.strip_suffix('\n').ok_or(INVALID_TARGET)?)?;
    require_running()?;
    let config = read_config(&root.join("etc/mihomo/config.json"))?;
    let snapshot = Snapshot {
        target: &target,
        labels: &PrivateLabels::new(&config, []),
        managed: super::managed_config(&config),
    };
    let controller = Controller::from_value(&config)?;
    let report = if watch {
        observe(WATCH_DURATION, WATCH_INTERVAL, |timeout| {
            snapshot.read(&controller, timeout)
        })
    } else {
        snapshot.read(&controller, MAX_SAMPLE_DURATION)
    }
    .map_err(|error| error.message("Mihomo 返回了无效的连接快照。"))?;
    serde_json::to_writer(&mut output, &report).map_err(|_| "无法输出分流命中结果。")?;
    writeln!(output).map_err(|_| "无法输出分流命中结果。".into())
}

fn observe(
    window: Duration,
    interval: Duration,
    mut read: impl FnMut(Duration) -> Result<RouteReport, ResponseError>,
) -> Result<RouteReport, ResponseError> {
    let started = Instant::now();
    loop {
        let remaining = window.saturating_sub(started.elapsed());
        // A zero timeout cannot bound a request. Leave the last sub-millisecond unsampled.
        if remaining.as_millis() == 0 {
            return Ok(RouteReport::default());
        }
        let report = read(remaining.min(MAX_SAMPLE_DURATION))?;
        if report.total > 0 {
            return Ok(report);
        }
        std::thread::sleep(interval.min(window.saturating_sub(started.elapsed())));
    }
}

impl Snapshot<'_> {
    fn read(
        &self,
        controller: &Controller,
        timeout: Duration,
    ) -> Result<RouteReport, ResponseError> {
        controller.call("GET", "/connections", timeout, None, |reader| {
            let mut parser = serde_json::Deserializer::from_reader(reader);
            let result = parser
                .deserialize_map(*self)
                .map_err(|_| ResponseError::Invalid)?;
            parser.end().map_err(|_| ResponseError::Invalid)?;
            Ok(result)
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection {
    metadata: Metadata,
    rule: Option<String>,
    rule_payload: Option<String>,
    chains: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Metadata {
    host: Option<String>,
    #[serde(rename = "sniffHost")]
    sniff_host: Option<String>,
    #[serde(rename = "destinationIP")]
    destination_ip: Option<String>,
}

#[derive(Clone, Copy)]
struct Snapshot<'a> {
    target: &'a Target,
    labels: &'a PrivateLabels<'a>,
    managed: bool,
}

impl<'de> Visitor<'de> for Snapshot<'_> {
    type Value = RouteReport;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a Mihomo connections snapshot")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<RouteReport, M::Error> {
        let mut report = None;
        while let Some(field) = map.next_key::<String>()? {
            if field == "connections" {
                if report.is_some() {
                    return Err(de::Error::duplicate_field("connections"));
                }
                report = Some(map.next_value_seed(&self)?);
            } else {
                map.next_value::<de::IgnoredAny>()?;
            }
        }
        report.ok_or_else(|| de::Error::missing_field("connections"))
    }
}

impl<'de> DeserializeSeed<'de> for &Snapshot<'_> {
    type Value = RouteReport;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<RouteReport, D::Error> {
        deserializer.deserialize_option(self)
    }
}

impl<'de> Visitor<'de> for &Snapshot<'_> {
    type Value = RouteReport;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a connections array or null")
    }

    fn visit_none<E: de::Error>(self) -> Result<RouteReport, E> {
        Ok(RouteReport::default())
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<RouteReport, D::Error> {
        deserializer.deserialize_seq(self)
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut sequence: S) -> Result<RouteReport, S::Error> {
        let mut report = RouteReport::default();
        let mut paths = Vec::new();
        while let Some(connection) = sequence.next_element::<Connection>()? {
            let metadata = &connection.metadata;
            // Mihomo uses a sniffed host in preference to the original host for domain rules.
            let host = metadata
                .sniff_host
                .as_deref()
                .filter(|name| !name.is_empty())
                .or(metadata.host.as_deref())
                .unwrap_or_default();
            if self
                .target
                .matches(host, metadata.destination_ip.as_deref().unwrap_or_default())
            {
                self.record(&mut report, &mut paths, connection);
            }
        }
        Ok(report)
    }
}

impl Snapshot<'_> {
    fn record(&self, report: &mut RouteReport, paths: &mut Vec<[u8; 32]>, connection: Connection) {
        let raw_rule = connection.rule.as_deref().unwrap_or_default();
        let raw_payload = connection.rule_payload.as_deref().unwrap_or_default();
        let mut raw_chain = connection.chains.unwrap_or_default();
        if self.managed {
            raw_chain.retain(|name| name != crate::core::routing::AUTO);
        }
        let mut path = Sha256::new();
        for part in [raw_rule, raw_payload]
            .into_iter()
            .chain(raw_chain.iter().map(String::as_str))
        {
            path.update((part.len() as u64).to_le_bytes());
            path.update(part.as_bytes());
        }
        let path = path.finalize().into();
        report.total += 1;
        if let Some(index) = paths.iter().position(|saved| saved == &path) {
            report.routes[index].count += 1;
            return;
        }
        if paths.len() == MAX_ROUTES {
            report.omitted += 1;
            return;
        }

        let rule = self.labels.rule_label(raw_rule);
        let payload = if matches!(raw_rule, "IPCIDR" | "IPCIDR6")
            && valid_cidr(raw_payload)
            && !self.labels.contains_configured_value(raw_payload)
        {
            raw_payload.into()
        } else {
            self.labels.rule_label(raw_payload)
        };
        // Mihomo lists the leaf first. Keep it even when we shorten a deep chain.
        let group_count = if raw_chain.len() > MAX_ROUTE_HOPS {
            MAX_ROUTE_HOPS - 2
        } else {
            raw_chain.len().saturating_sub(1)
        };
        let group_ids: Vec<_> = raw_chain
            .iter()
            .rev()
            .take(group_count)
            .filter_map(|name| node_snapshot([name.as_str()]).ok())
            .collect();
        let exit_id = raw_chain
            .first()
            .and_then(|name| node_snapshot([name.as_str()]).ok());
        let rule_key = raw_chain
            .last()
            .filter(|name| !name.is_empty() && !raw_rule.is_empty())
            .map(|policy| rule_key(raw_rule, raw_payload, policy));
        let mut chain: Vec<_> = raw_chain
            .iter()
            .rev()
            .take(MAX_ROUTE_HOPS - 1)
            .map(|name| self.labels.rule_label(name))
            .collect();
        if raw_chain.len() >= MAX_ROUTE_HOPS {
            if raw_chain.len() > MAX_ROUTE_HOPS {
                chain.pop();
                chain.push("…".into());
            }
            chain.push(self.labels.rule_label(&raw_chain[0]));
        }

        paths.push(path);
        report.routes.push(Route {
            count: 1,
            rule,
            payload,
            chain,
            group_ids,
            exit_id,
            rule_key,
        });
    }
}

fn valid_cidr(text: &str) -> bool {
    text.len() <= 64
        && text.split_once('/').is_some_and(|(ip, prefix)| {
            ip.parse::<IpAddr>().is_ok_and(|ip| {
                prefix
                    .parse::<u8>()
                    .is_ok_and(|width| width <= if ip.is_ipv4() { 32 } else { 128 })
            })
        })
}
