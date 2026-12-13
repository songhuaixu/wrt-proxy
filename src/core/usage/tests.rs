use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::ledger::{Ledger, MAX_DAYS, Store};
use super::tally::{Delta, Exit, Flow, FlowKey, Snapshot, advance, baseline};
use super::{Bytes, Mac, Source, local_date};

const PHONE: Source = Source::Device(Mac([2, 0, 0, 0, 0, 1]));
const LAPTOP: Source = Source::Device(Mac([2, 0, 0, 0, 0, 2]));

fn bytes(up: u64, down: u64) -> Bytes {
    Bytes { up, down }
}

fn flow(key: u128, up: u64, down: u64, exit: Exit) -> Flow {
    Flow {
        key: FlowKey(key),
        client: Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, key as u8))),
        bytes: bytes(up, down),
        exit: Some(exit),
    }
}

fn snapshot(totals: Option<(u64, u64)>, flows: Vec<Flow>) -> Snapshot {
    Snapshot {
        totals: totals.map(|(up, down)| bytes(up, down)),
        flows,
    }
}

fn phone(_: Option<IpAddr>) -> Source {
    PHONE
}

/// Feeds each snapshot in turn, starting from a baseline, and returns every round's delta.
fn rounds(snapshots: Vec<Snapshot>) -> Vec<Delta> {
    let mut snapshots = snapshots.into_iter();
    let mut open = baseline(&snapshots.next().unwrap(), phone);
    snapshots
        .map(|next| {
            let (after, delta) = advance(&open, &next, phone);
            open = after;
            delta
        })
        .collect()
}

fn proxied(entries: &[(Source, (u64, u64))]) -> BTreeMap<Source, Bytes> {
    entries
        .iter()
        .map(|&(source, (up, down))| (source, bytes(up, down)))
        .collect()
}

#[test]
fn a_baseline_counts_nothing_and_later_rounds_count_new_and_grown_flows() {
    let deltas = rounds(vec![
        snapshot(Some((100, 1000)), vec![flow(1, 100, 1000, Exit::Node)]),
        snapshot(
            Some((130, 1500)),
            vec![flow(1, 110, 1300, Exit::Node), flow(2, 20, 200, Exit::Node)],
        ),
    ]);
    assert_eq!(
        deltas,
        [Delta {
            proxied: proxied(&[(PHONE, (30, 500))]),
            missed: Bytes::default(),
        }]
    );
}

#[test]
fn a_flow_keeps_the_source_it_had_when_first_seen() {
    let open = baseline(&snapshot(None, vec![flow(1, 0, 0, Exit::Node)]), |_| LAPTOP);
    let (_, delta) = advance(
        &open,
        &snapshot(None, vec![flow(1, 5, 50, Exit::Node)]),
        phone,
    );
    assert_eq!(delta.proxied, proxied(&[(LAPTOP, (5, 50))]));
}

#[test]
fn only_flows_whose_leaf_is_a_node_count_as_proxied_but_all_flows_count_as_seen() {
    let deltas = rounds(vec![
        snapshot(Some((0, 0)), vec![]),
        snapshot(
            Some((70, 700)),
            vec![
                flow(1, 10, 100, Exit::Node),
                flow(2, 20, 200, Exit::Builtin),
                Flow {
                    exit: None,
                    ..flow(3, 30, 300, Exit::Node)
                },
            ],
        ),
    ]);
    assert_eq!(
        deltas,
        [Delta {
            proxied: proxied(&[(PHONE, (10, 100))]),
            missed: bytes(10, 100),
        }]
    );
}

#[test]
fn a_flow_that_closed_is_forgotten_and_counts_in_full_if_its_key_returns() {
    let deltas = rounds(vec![
        snapshot(None, vec![flow(1, 10, 10, Exit::Node)]),
        snapshot(None, vec![]),
        snapshot(None, vec![flow(1, 12, 12, Exit::Node)]),
    ]);
    assert_eq!(deltas[0], Delta::default());
    assert_eq!(deltas[1].proxied, proxied(&[(PHONE, (12, 12))]));
}

#[test]
fn a_counter_that_went_backwards_resets_the_baseline_for_that_round() {
    let deltas = rounds(vec![
        snapshot(
            None,
            vec![flow(1, 50, 50, Exit::Node), flow(2, 1, 1, Exit::Node)],
        ),
        snapshot(
            None,
            vec![flow(1, 10, 60, Exit::Node), flow(2, 9, 9, Exit::Node)],
        ),
        snapshot(
            None,
            vec![flow(1, 15, 70, Exit::Node), flow(2, 10, 10, Exit::Node)],
        ),
    ]);
    assert_eq!(deltas[0], Delta::default());
    assert_eq!(deltas[1].proxied, proxied(&[(PHONE, (6, 11))]));
}

#[test]
fn falling_global_totals_mean_mihomo_restarted_and_count_nothing() {
    let deltas = rounds(vec![
        snapshot(Some((500, 500)), vec![flow(1, 400, 400, Exit::Node)]),
        snapshot(Some((20, 20)), vec![flow(2, 20, 20, Exit::Node)]),
        snapshot(Some((50, 60)), vec![flow(2, 30, 30, Exit::Node)]),
    ]);
    assert_eq!(deltas[0], Delta::default());
    assert_eq!(
        deltas[1],
        Delta {
            proxied: proxied(&[(PHONE, (10, 10))]),
            missed: bytes(20, 30),
        }
    );
}

#[test]
fn missed_bytes_never_go_below_zero() {
    let deltas = rounds(vec![
        snapshot(Some((0, 0)), vec![]),
        snapshot(Some((5, 5)), vec![flow(1, 10, 1, Exit::Node)]),
    ]);
    assert_eq!(deltas[0].missed, bytes(0, 4));
}

#[test]
fn growth_of_zero_adds_no_source() {
    let deltas = rounds(vec![
        snapshot(None, vec![flow(1, 3, 3, Exit::Node)]),
        snapshot(None, vec![flow(1, 3, 3, Exit::Node)]),
    ]);
    assert!(deltas[0].is_empty());
}

fn delta(entries: &[(Source, (u64, u64))], missed: (u64, u64)) -> Delta {
    Delta {
        proxied: proxied(entries),
        missed: bytes(missed.0, missed.1),
    }
}

#[test]
fn a_ledger_adds_up_a_day_and_starts_a_new_one_when_the_date_moves_on() {
    let mut ledger = Ledger::new(7);
    ledger.record(20_000, &delta(&[(PHONE, (1, 2))], (3, 4)));
    ledger.record(
        20_000,
        &delta(&[(PHONE, (10, 20)), (LAPTOP, (5, 5))], (0, 0)),
    );
    ledger.record(20_001, &delta(&[(LAPTOP, (1, 1))], (1, 1)));
    ledger.record(19_999, &delta(&[(LAPTOP, (2, 2))], (0, 0)));
    assert_eq!(ledger.started_at, 7);
    let days: Vec<_> = ledger
        .days
        .iter()
        .map(|day| (day.date, day.proxied.clone(), day.missed))
        .collect();
    assert_eq!(
        days,
        [
            (
                20_000,
                proxied(&[(PHONE, (11, 22)), (LAPTOP, (5, 5))]),
                bytes(3, 4)
            ),
            (20_001, proxied(&[(LAPTOP, (3, 3))]), bytes(1, 1)),
        ]
    );
}

#[test]
fn an_empty_delta_does_not_open_a_day() {
    let mut ledger = Ledger::new(0);
    ledger.record(20_000, &Delta::default());
    assert!(ledger.days.is_empty());
}

#[test]
fn a_ledger_keeps_the_newest_eight_days() {
    let mut ledger = Ledger::new(0);
    for date in 100..110 {
        ledger.record(date, &delta(&[(PHONE, (1, 1))], (0, 0)));
    }
    let dates: Vec<_> = ledger.days.iter().map(|day| day.date).collect();
    assert_eq!(dates, (102..110).collect::<Vec<_>>());
    assert_eq!(usize::from(MAX_DAYS), dates.len());
}

#[test]
fn sources_past_sixty_four_in_a_day_fold_into_other() {
    let device = |index: u8| Source::Device(Mac([2, 0, 0, 0, 1, index]));
    let mut ledger = Ledger::new(0);
    for index in 0..70 {
        ledger.record(1, &delta(&[(device(index), (1, 10))], (0, 0)));
    }
    ledger.record(1, &delta(&[(device(3), (1, 10))], (0, 0)));
    let day = &ledger.days[0];
    assert_eq!(day.proxied.len(), 65);
    assert_eq!(day.proxied[&Source::Other], bytes(6, 60));
    assert_eq!(day.proxied[&device(3)], bytes(2, 20));
    assert!(!day.proxied.contains_key(&device(64)));
}

fn sample_ledger() -> Ledger {
    let mut ledger = Ledger::new(1_765_000_000);
    ledger.record(
        20_430,
        &delta(
            &[
                (PHONE, (1, 2)),
                (Source::Router, (3, 4)),
                (Source::Unresolved(Ipv4Addr::new(192, 168, 0, 39)), (5, 6)),
                (Source::Other, (7, 8)),
            ],
            (9, 10),
        ),
    );
    ledger.record(20_431, &delta(&[(LAPTOP, (u64::MAX, 0))], (0, 0)));
    ledger
}

#[test]
fn a_ledger_reads_back_what_it_wrote() {
    let ledger = sample_ledger();
    assert_eq!(Ledger::decode(&ledger.encode()), Some(ledger));
}

#[test]
fn a_ledger_from_another_version_or_out_of_bounds_reads_as_none() {
    let text = String::from_utf8(sample_ledger().encode()).unwrap();
    let other_version = text.replacen("\"version\":1", "\"version\":2", 1);
    assert_ne!(other_version, text);
    let reordered = text.replacen("20430", "20432", 1);
    assert_ne!(reordered, text);
    for bad in [&other_version, &reordered, "{}", "not json", ""] {
        assert_eq!(Ledger::decode(bad.as_bytes()), None, "{bad}");
    }
    let mut long = Ledger::new(0);
    for date in 1..9 {
        long.record(date, &delta(&[(PHONE, (1, 1))], (0, 0)));
    }
    let nine_days = String::from_utf8(long.encode()).unwrap().replacen(
        "\"days\":[",
        "\"days\":[{\"date\":0,\"proxied\":{},\"missed\":{\"up\":0,\"down\":0}},",
        1,
    );
    assert!(Ledger::decode(&long.encode()).is_some());
    assert_eq!(Ledger::decode(nine_days.as_bytes()), None);
}

fn temporary_root() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "wrt-proxy-usage-unit-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    for directory in ["etc", "var/run"] {
        fs::create_dir_all(root.join(directory)).unwrap();
    }
    root
}

#[test]
fn a_store_loads_the_newer_copy_that_still_reads_back() {
    let root = temporary_root();
    let store = Store::new(&root);
    assert_eq!(store.load(), None);
    let older = Ledger::new(1);
    let newer = sample_ledger();
    store.save_durable(&older).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    store.save_runtime(&newer).unwrap();
    assert_eq!(store.load(), Some(sample_ledger()));
    fs::write(root.join("var/run/wrt-proxy-usage.json"), "{\"version\":9}").unwrap();
    assert_eq!(store.load(), Some(Ledger::new(1)));
    let leftovers: Vec<_> = fs::read_dir(root.join("etc"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(leftovers, ["wrt-proxy-usage.json"]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn local_dates_follow_the_zone_offset() {
    let midnight_utc = 20_431 * 86_400;
    assert_eq!(local_date(midnight_utc, 0), 20_431);
    assert_eq!(local_date(midnight_utc - 1, 0), 20_430);
    assert_eq!(local_date(midnight_utc - 1, 8 * 3600), 20_431);
    assert_eq!(local_date(midnight_utc, -3600), 20_430);
    assert_eq!(local_date(0, -3600), 0);
}

#[test]
fn macs_and_sources_parse_back_from_their_text() {
    let mac: Mac = "AA:bb:0c:dd:ee:0f".parse().unwrap();
    assert_eq!(mac.to_string(), "aa:bb:0c:dd:ee:0f");
    assert_eq!(mac.tail(), "ee:0f");
    for bad in [
        "00:00:00:00:00:00",
        "aa:bb:cc:dd:ee",
        "aa:bb:cc:dd:ee:ff:00",
        "aa:bb:cc:dd:ee:f",
    ] {
        assert!(bad.parse::<Mac>().is_err(), "{bad}");
    }
    for source in [
        Source::Router,
        Source::Other,
        Source::Device(mac),
        Source::Unresolved(Ipv4Addr::new(10, 0, 0, 1)),
    ] {
        assert_eq!(source.to_string().parse(), Ok(source));
    }
    for bad in ["mac:zz", "ip:300.1.1.1", "phone", "ip"] {
        assert!(bad.parse::<Source>().is_err(), "{bad}");
    }
}

fn decoded(body: &str) -> Option<Snapshot> {
    super::flows::decode(&mut body.as_bytes()).ok()
}

#[test]
fn a_connections_snapshot_yields_totals_and_one_flow_per_valid_id() {
    let body = r#"{"downloadTotal":2000,"uploadTotal":300,"connections":[
        {"id":"0f4b6c2e-1a2b-4c3d-8e9f-a0b1c2d3e4f5","metadata":{"network":"tcp","sourceIP":"192.168.1.23","inboundName":"lan-tproxy","nested":{"deep":[1,2,{"x":null}]}},"upload":10,"download":20,"chains":["香港 01","PROXY"],"rule":"MATCH"},
        {"id":"0f4b6c2e-1a2b-4c3d-8e9f-a0b1c2d3e4f6","metadata":{"sourceIP":"::ffff:192.168.0.39"},"upload":1,"download":2,"chains":["DIRECT"]},
        {"id":"not-a-uuid","metadata":{"sourceIP":"192.168.1.9"},"upload":5,"download":5,"chains":["节点"]},
        {"id":"0f4b6c2e-1a2b-4c3d-8e9f-a0b1c2d3e4f7","metadata":{},"chains":null},
        {"id":"0f4b6c2e-1a2b-4c3d-8e9f-a0b1c2d3e4f8","metadata":{"sourceIP":""},"upload":3,"download":4,"chains":[]}
    ],"memory":0}"#;
    let snapshot = decoded(body).unwrap();
    assert_eq!(snapshot.totals, Some(bytes(300, 2000)));
    let flows: Vec<_> = snapshot
        .flows
        .iter()
        .map(|flow| (flow.key.0 & 0xff, flow.client, flow.bytes, flow.exit))
        .collect();
    assert_eq!(
        flows,
        [
            (
                0xf5,
                Some("192.168.1.23".parse().unwrap()),
                bytes(10, 20),
                Some(Exit::Node)
            ),
            (
                0xf6,
                Some("::ffff:192.168.0.39".parse().unwrap()),
                bytes(1, 2),
                Some(Exit::Builtin)
            ),
            (0xf7, None, bytes(0, 0), None),
            (0xf8, None, bytes(3, 4), None),
        ]
    );
    assert_eq!(
        snapshot.flows[0].key,
        FlowKey(0x0f4b6c2e_1a2b_4c3d_8e9f_a0b1c2d3e4f5)
    );
}

#[test]
fn a_snapshot_without_connections_or_totals_is_still_a_snapshot() {
    let empty = decoded(r#"{"downloadTotal":5,"uploadTotal":6,"connections":null}"#).unwrap();
    assert_eq!(empty.totals, Some(bytes(6, 5)));
    assert!(empty.flows.is_empty());
    let partial = decoded(r#"{"connections":[]}"#).unwrap();
    assert_eq!(partial.totals, None);
    for bad in [
        "",
        "[]",
        r#"{"connections":{}}"#,
        r#"{"connections":[{"id":"x","upload":-1}]}"#,
        r#"{"connections":[]} trailing"#,
    ] {
        assert!(decoded(bad).is_none(), "{bad}");
    }
}

#[test]
fn ids_must_be_canonical_uuids() {
    for id in [
        "0f4b6c2e-1a2b-4c3d-8e9f-a0b1c2d3e4f",
        "0f4b6c2e-1a2b-4c3d-8e9f-a0b1c2d3e4f55",
        "0f4b6c2e1a2b-4c3d-8e9f-a0b1c2d3e4f5-",
        "0f4b6c2e-1a2b-4c3d-8e9f-a0b1c2d3e4fg",
    ] {
        let body = format!(r#"{{"connections":[{{"id":"{id}","upload":1}}]}}"#);
        assert!(decoded(&body).unwrap().flows.is_empty(), "{id}");
    }
}

fn neighbors() -> super::neighbors::Neighbors {
    super::neighbors::Neighbors {
        own: vec![
            Ipv4Addr::new(192, 168, 0, 19),
            Ipv4Addr::new(192, 168, 1, 1),
        ],
        arp: super::neighbors::parse_arp(
            "IP address       HW type     Flags       HW address            Mask     Device\n\
             192.168.1.23     0x1         0x2         02:00:00:00:00:01     *        br-lan\n\
             192.168.1.40     0x1         0x0         00:00:00:00:00:00     *        br-lan\n\
             192.168.0.39     0x1         0x2         02:00:00:00:00:02     *        eth0\n",
        ),
    }
}

#[test]
fn clients_resolve_to_the_router_a_device_or_their_address() {
    let table = neighbors();
    let source = |ip: &str| table.source(ip.parse().ok());
    assert_eq!(source("127.0.0.1"), Source::Router);
    assert_eq!(source("::1"), Source::Router);
    assert_eq!(source("192.168.0.19"), Source::Router);
    assert_eq!(source("192.168.1.23"), PHONE);
    assert_eq!(source("::ffff:192.168.0.39"), LAPTOP);
    assert_eq!(
        source("192.168.1.40"),
        Source::Unresolved(Ipv4Addr::new(192, 168, 1, 40))
    );
    assert_eq!(source("2001:db8::1"), Source::Other);
    assert_eq!(source(""), Source::Other);
}

#[test]
fn leases_give_names_and_skip_anonymous_or_broken_lines() {
    let leases = super::neighbors::parse_leases(
        "1765300000 02:00:00:00:00:01 192.168.1.23 MacBook-Pro 01:02:00:00:00:00:01\n\
         1765300000 02:00:00:00:00:02 192.168.1.24 * *\n\
         broken line\n",
    );
    assert_eq!(
        leases,
        [
            (
                Mac([2, 0, 0, 0, 0, 1]),
                Ipv4Addr::new(192, 168, 1, 23),
                Some("MacBook-Pro".into())
            ),
            (
                Mac([2, 0, 0, 0, 0, 2]),
                Ipv4Addr::new(192, 168, 1, 24),
                None
            ),
        ]
    );
}
