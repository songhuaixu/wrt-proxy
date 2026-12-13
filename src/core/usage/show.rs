use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::io::Write;
use std::net::Ipv4Addr;
use std::path::Path;

use serde::Serialize;

use super::ledger::{Ledger, Store};
use super::neighbors::{ARP, parse_arp, parse_leases, read_table};
use super::{Bytes, Mac, Source};
use crate::core::time::{router_time, utc_offset};

const LEASES: &str = "tmp/dhcp.leases";
const OUTPUT_ERROR: &str = "无法输出设备流量。";

#[derive(Serialize)]
struct Report {
    days: u8,
    started: Option<String>,
    sources: Vec<Row>,
    missed: Bytes,
}

#[derive(Serialize)]
struct Row {
    label: String,
    ip: Option<Ipv4Addr>,
    mac: Option<String>,
    up: u64,
    down: u64,
}

pub(super) fn run(root: &Path, days: u8, mut output: impl Write) -> Result<(), String> {
    let report = match Store::new(root).load() {
        Some(ledger) => report(root, &ledger, days),
        None => Report {
            days,
            started: None,
            sources: Vec::new(),
            missed: Bytes::default(),
        },
    };
    serde_json::to_writer_pretty(&mut output, &report).map_err(|_| OUTPUT_ERROR)?;
    writeln!(output).map_err(|_| OUTPUT_ERROR.into())
}

fn report(root: &Path, ledger: &Ledger, days: u8) -> Report {
    let now = super::now();
    let today = super::local_date(now, utc_offset(root, now).unwrap_or(0));
    let (totals, missed) = window(ledger, today, days);
    let names = Names {
        leases: parse_leases(&read_table(&root.join(LEASES))),
        arp: parse_arp(&read_table(&root.join(ARP))),
    };
    let mut sources: Vec<_> = totals
        .into_iter()
        .map(|(source, bytes)| names.row(source, bytes))
        .collect();
    sources.sort_by_key(|row| Reverse(row.up.saturating_add(row.down)));
    Report {
        days,
        started: Some(
            router_time(root, ledger.started_at, c"%Y-%m-%d %H:%M:%S %z")
                .unwrap_or_else(|| ledger.started_at.to_string()),
        ),
        sources,
        missed,
    }
}

/// Proxied bytes per source and unattributed bytes over the `days` days ending `today`.
fn window(ledger: &Ledger, today: u32, days: u8) -> (BTreeMap<Source, Bytes>, Bytes) {
    let first = today.saturating_sub(u32::from(days) - 1);
    let mut totals = BTreeMap::new();
    let mut missed = Bytes::default();
    for day in ledger.days.iter().filter(|day| day.date >= first) {
        for (&source, &bytes) in &day.proxied {
            let total: &mut Bytes = totals.entry(source).or_default();
            *total = total.plus(bytes);
        }
        missed = missed.plus(day.missed);
    }
    (totals, missed)
}

struct Names {
    leases: Vec<(Mac, Ipv4Addr, Option<String>)>,
    arp: Vec<(Ipv4Addr, Mac)>,
}

impl Names {
    fn row(&self, source: Source, bytes: Bytes) -> Row {
        let (label, ip, mac) = match source {
            Source::Router => ("路由器自身".into(), None, None),
            Source::Other => ("其他来源".into(), None, None),
            Source::Unresolved(ip) => (ip.to_string(), Some(ip), None),
            Source::Device(mac) => {
                let lease = self.leases.iter().find(|(leased, ..)| *leased == mac);
                let ip = lease.map(|&(_, ip, _)| ip).or_else(|| {
                    self.arp
                        .iter()
                        .find(|(_, known)| *known == mac)
                        .map(|&(ip, _)| ip)
                });
                let label = lease
                    .and_then(|(.., name)| name.clone())
                    .or_else(|| ip.map(|ip| ip.to_string()))
                    .unwrap_or_else(|| "未知设备".into());
                (label, ip, Some(mac.tail()))
            }
        };
        Row {
            label,
            ip,
            mac,
            up: bytes.up,
            down: bytes.down,
        }
    }
}
