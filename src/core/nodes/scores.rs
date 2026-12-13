use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Controller, PROVIDER_ERROR, inventory, node_snapshot, valid_selection, write_json};
use crate::core::router::Lock;
use crate::exit_score::{ScoreBatch, ScoreRow, ScoreStatus, measurement_time};

mod https;

pub(in crate::core) const GROUP: &str = "__wrt_proxy_ip_score";
const INBOUND: &str = "wrt-proxy-ip-score";
const PORT: u16 = 17989;
const PATH: &str = "/proxies/__wrt_proxy_ip_score";
const ORIGIN: &str = "https://ipinfo.cv";
const REJECT: &str = "REJECT";
const MAX_NODES: usize = 1024;
const MAX_RESPONSE: usize = 65_542;
const MAX_RETRY_INPUT: u64 = 256 * 1024;
const UNAVAILABLE: &str = "出口评分入站尚未就绪，请同步运行配置后重试。";

pub(in crate::core) fn configure(config: &mut Value) {
    if config["proxy-providers"]["primary"].as_object().is_none()
        || config["listeners"][0]["type"] != "tproxy"
        || config["proxy-groups"].as_array().is_none()
    {
        return;
    }
    let listener = json!({"name": INBOUND, "type": "http", "listen": "127.0.0.1", "port": PORT, "proxy": GROUP});
    let Some(listeners) = config.get_mut("listeners").and_then(Value::as_array_mut) else {
        return;
    };
    if !listeners.iter().any(|item| item["name"] == INBOUND) {
        listeners.push(listener);
    }
    if let Some(groups) = config.get_mut("proxy-groups").and_then(Value::as_array_mut)
        && !groups.iter().any(|item| item["name"] == GROUP)
    {
        groups.push(json!({"name": GROUP, "type": "select", "hidden": true, "proxies": [REJECT], "use": ["primary"], "default-selected": REJECT}));
    }
}

pub(super) fn run(
    root: &Path,
    controller: &Controller,
    base: &Value,
    json: bool,
    retry: bool,
    output: &mut impl Write,
) -> Result<(), String> {
    let previous = if retry {
        Previous::Stdin
    } else {
        Previous::Fresh
    };
    let (names, result, _) = scan(root, controller, previous, None, None, None)?;
    if json {
        return write_json(output, &result);
    }

    let labels = inventory::display_names(controller, base, &names)?;
    let mut ranked: Vec<_> = result.rows.iter().enumerate().collect();
    ranked.sort_unstable_by_key(|(index, row)| (row.order(), *index));
    for (index, row) in ranked {
        let label = &labels[index];
        let ip = row.ip.map_or_else(|| "未知".into(), |ip| ip.to_string());
        let score = row
            .score
            .map_or_else(|| "无评分".into(), |score| score.to_string());
        writeln!(output, "{score}\t{ip}\t{label}").map_err(|_| super::OUTPUT_ERROR)?;
    }
    if result.rate_limited {
        writeln!(
            output,
            "IPinfo.CV 已限流，已停止查询（检查了 {} 个节点）。",
            result.checked
        )
        .map_err(|_| super::OUTPUT_ERROR)?;
    } else if result.blocked {
        writeln!(output, "IPinfo.CV 拒绝了访问，本轮已停止。").map_err(|_| super::OUTPUT_ERROR)?;
    } else if result.checked < names.len() {
        writeln!(
            output,
            "达到查询时间上限，已检查 {} 个节点。",
            result.checked
        )
        .map_err(|_| super::OUTPUT_ERROR)?;
    }
    Ok(())
}

pub(in crate::core) struct Report {
    pub batch: ScoreBatch,
    pub nodes: Vec<NodeMetadata>,
    pub cached_exits: usize,
}

pub(in crate::core) struct NodeMetadata {
    pub label: String,
    pub delay_ms: Option<u64>,
    pub delay_at: Option<u64>,
    pub multiplier: Option<f64>,
}

pub(in crate::core) fn provider(
    root: &Path,
    previous: Option<ScoreBatch>,
    stopping: &AtomicBool,
    cache: &mut ScoreCache,
    force: bool,
) -> Result<Report, String> {
    super::require_running()?;
    let config = super::read_config(&root.join("etc/mihomo/config.json"))?;
    let controller = Controller::from_value(&config)?;
    let kind = if previous.is_some() { "retry" } else { "full" };
    let short_handshake = previous.is_none() && !force;
    let cache = previous.is_none().then_some((cache, force));
    let previous = previous.map_or(Previous::Fresh, Previous::Saved);
    let certs = root.join("etc/ssl/certs/ca-certificates.crt");
    let trace = root.join("var/run/wrt-proxy-ip-score-timing").is_file();
    let client = https::Client::new(&certs, stopping, trace, short_handshake);
    if trace {
        eprintln!("wrt-score-timing begin {kind}");
    }
    let start = Instant::now();
    let result = scan(
        root,
        &controller,
        previous,
        Some(&client),
        Some(stopping),
        cache,
    );
    if trace {
        let checked = result.as_ref().map_or(0, |(_, batch, _)| batch.checked);
        eprintln!(
            "wrt-score-timing end {kind} {checked} {}",
            start.elapsed().as_millis()
        );
        if let Ok((_, batch, _)) = &result {
            let scored: String = batch
                .rows
                .iter()
                .map(|row| if row.score.is_some() { '1' } else { '0' })
                .collect();
            eprintln!("wrt-score-timing coverage {kind} {scored}");
        }
    }
    let (names, batch, cached_exits) = result?;
    let nodes = inventory::score_nodes(&controller, &config, &names)?;
    Ok(Report {
        batch,
        nodes,
        cached_exits,
    })
}

enum Previous {
    Fresh,
    Stdin,
    Saved(ScoreBatch),
}

fn scan(
    root: &Path,
    controller: &Controller,
    previous: Previous,
    client: Option<&https::Client<'_>>,
    stopping: Option<&AtomicBool>,
    cache: Option<(&mut ScoreCache, bool)>,
) -> Result<(Vec<String>, ScoreBatch, usize), String> {
    let _guard = Lock::exclusive(&root.join("var/run/wrt-proxy-ip-score.lock"), true)
        .map_err(|_| "已有出口评分查询正在运行。")?;
    let config =
        super::read_config(&root.join("var/run/wrt-proxy/config.json")).map_err(|_| UNAVAILABLE)?;
    if !ready(&config) || !controller.check_get(PATH, 2) {
        return Err(UNAVAILABLE.into());
    }
    let names = inventory::ordered_names(controller)?;
    if names.len() > MAX_NODES {
        return Err("节点列表超过单次出口查询上限（1024 个）。".into());
    }
    let actual = node_snapshot(names.iter().map(String::as_str))?;
    let batch = match previous {
        Previous::Fresh => new_batch(actual, names.len()),
        Previous::Stdin => read_previous(io::stdin().lock(), &actual, names.len())?,
        Previous::Saved(batch) if batch.snapshot == actual && batch.rows.len() == names.len() => {
            batch
        }
        Previous::Saved(_) => return Err("节点列表已变更，请重新发起全量查询。".into()),
    };
    let cache = cache.map(|(cache, force)| {
        if force {
            cache.entries.clear();
        }
        cache
    });
    let (result, cached_exits) = collect(
        &names,
        batch,
        Duration::from_secs(720),
        |name| select(controller, name).unwrap_or(false),
        client,
        stopping,
        cache,
    );
    let _ = select(controller, REJECT);
    if stopping.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err("评分查询已停止。".into());
    }
    let current = inventory::ordered_names(controller)?;
    if names != current {
        return Err("查询期间节点列表已变更，请刷新后重试。".into());
    }
    super::score_history::save(root, &names, &result.rows);
    Ok((names, result, cached_exits))
}

pub(super) fn candidates(
    root: &Path,
    controller: &Controller,
    names: &[String],
) -> Result<ScoreBatch, String> {
    let _guard = Lock::exclusive(&root.join("var/run/wrt-proxy-ip-score.lock"), true)
        .map_err(|_| "已有出口评分查询正在运行。")?;
    let config =
        super::read_config(&root.join("var/run/wrt-proxy/config.json")).map_err(|_| UNAVAILABLE)?;
    if !ready(&config) || !controller.check_get(PATH, 2) {
        return Err(UNAVAILABLE.into());
    }
    let inventory = inventory::ordered_names(controller)?;
    let targets = names
        .iter()
        .map(|name| {
            if inventory
                .iter()
                .filter(|candidate| *candidate == name)
                .count()
                == 1
            {
                name.clone()
            } else {
                REJECT.into()
            }
        })
        .collect::<Vec<_>>();
    let snapshot = node_snapshot(names.iter().map(String::as_str))?;
    let stop = AtomicBool::new(false);
    let certs = root.join("etc/ssl/certs/ca-certificates.crt");
    let client = https::Client::new(&certs, &stop, false, false);
    let (batch, _) = collect(
        &targets,
        new_batch(snapshot, targets.len()),
        Duration::from_secs(30),
        |name| select(controller, name).unwrap_or(false),
        Some(&client),
        None,
        None,
    );
    let _ = select(controller, REJECT);
    Ok(batch)
}

fn ready(config: &Value) -> bool {
    config["listeners"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|listener| {
            listener["name"] == INBOUND
                && listener["type"] == "http"
                && listener["listen"] == "127.0.0.1"
                && listener["port"] == PORT
                && listener["proxy"] == GROUP
        })
        && config["proxy-groups"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|group| {
                group["name"] == GROUP
                    && group["type"] == "select"
                    && group["hidden"] == true
                    && group["use"] == json!(["primary"])
                    && group["proxies"] == json!([REJECT])
            })
}

fn select(controller: &Controller, name: &str) -> Result<bool, String> {
    #[derive(Deserialize)]
    struct Selected {
        now: String,
    }
    let payload = json!({"name": name}).to_string();
    controller
        .call(
            "PUT",
            PATH,
            Duration::from_secs(2),
            Some(payload.as_bytes()),
            |_| Ok(()),
        )
        .map_err(|_| PROVIDER_ERROR)?;
    Ok(controller
        .get_json::<Selected>(PATH, 2, PROVIDER_ERROR)?
        .now
        == name)
}

fn new_batch(snapshot: String, count: usize) -> ScoreBatch {
    ScoreBatch {
        snapshot,
        rows: vec![ScoreRow::default(); count],
        checked: 0,
        rate_limited: false,
        blocked: false,
    }
}

fn read_previous(input: impl Read, snapshot: &str, count: usize) -> Result<ScoreBatch, String> {
    const INVALID: &str = "评分记录无效或节点列表已变更，请重新查询。";
    let mut input = input.take(MAX_RETRY_INPUT + 1);
    let mut data = Vec::new();
    input.read_to_end(&mut data).map_err(|_| INVALID)?;
    if input.limit() == 0 {
        return Err(INVALID.into());
    }
    let batch: ScoreBatch = serde_json::from_slice(&data).map_err(|_| INVALID)?;
    if batch.snapshot != snapshot
        || batch.rows.len() != count
        || batch.rows.iter().any(|row| {
            row.ip.is_some_and(|ip| public_ip(ip) != Some(ip))
                || row
                    .score
                    .is_some_and(|score| score > 100 || row.ip.is_none())
        })
    {
        return Err(INVALID.into());
    }
    Ok(batch)
}

#[derive(Clone, Copy)]
struct SnapshotResult {
    score: Option<u8>,
    status: ScoreStatus,
    checked_at: Option<u64>,
}

const CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const CACHE_CAPACITY: usize = 128;

#[derive(Default)]
pub(in crate::core) struct ScoreCache {
    entries: VecDeque<CachedScore>,
}

struct CachedScore {
    ip: IpAddr,
    snapshot: SnapshotResult,
    expires: Instant,
}

impl ScoreCache {
    fn get(&self, ip: IpAddr, now: Instant) -> Option<SnapshotResult> {
        self.entries
            .iter()
            .find(|entry| entry.ip == ip && entry.expires > now)
            .map(|entry| entry.snapshot)
    }

    fn store(&mut self, ip: IpAddr, snapshot: SnapshotResult, now: Instant) {
        if snapshot.score.is_none() {
            return;
        }
        self.entries
            .retain(|entry| entry.ip != ip && entry.expires > now);
        if self.entries.len() == CACHE_CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(CachedScore {
            ip,
            snapshot,
            expires: now + CACHE_TTL,
        });
    }
}

struct BatchScores<'a> {
    checked: HashMap<IpAddr, SnapshotResult>,
    cache: Option<&'a mut ScoreCache>,
    hits: usize,
}

impl BatchScores<'_> {
    fn lookup(&mut self, ip: IpAddr, fetch: &mut impl FnMut(&str) -> Fetch) -> SnapshotResult {
        *self.checked.entry(ip).or_insert_with(|| {
            if let Some(hit) = self
                .cache
                .as_deref()
                .and_then(|cache| cache.get(ip, Instant::now()))
            {
                self.hits += 1;
                return hit;
            }
            let result = SnapshotResult::lookup(ip, fetch);
            if let Some(cache) = self.cache.as_deref_mut() {
                cache.store(ip, result, Instant::now());
            }
            result
        })
    }
}

impl SnapshotResult {
    fn lookup(ip: IpAddr, fetch: &mut impl FnMut(&str) -> Fetch) -> Self {
        let (score, status) = match fetch(&format!("/api/seo/pages/ip/{ip}")) {
            Fetch::Content(data) => match score_for(ip, &data) {
                Some(score) => (Some(score), ScoreStatus::Scored),
                None => (None, ScoreStatus::ScoreUnavailable),
            },
            Fetch::Missing => (None, ScoreStatus::SnapshotMissing),
            Fetch::Timeout => (None, ScoreStatus::ScoreTimeout),
            Fetch::Limited => (None, ScoreStatus::RateLimited),
            Fetch::Blocked => (None, ScoreStatus::Blocked),
            Fetch::Unavailable => (None, ScoreStatus::ScoreUnavailable),
        };
        Self {
            score,
            status,
            checked_at: measurement_time(),
        }
    }

    fn apply(self, row: &mut ScoreRow) {
        row.score = self.score;
        row.status = self.status;
        row.score_at = self.checked_at;
    }
}

fn collect(
    names: &[String],
    mut batch: ScoreBatch,
    budget: Duration,
    mut select: impl FnMut(&str) -> bool,
    client: Option<&https::Client<'_>>,
    stopping: Option<&AtomicBool>,
    cache: Option<&mut ScoreCache>,
) -> (ScoreBatch, usize) {
    let mut seen = HashSet::new();
    let mut dupes = HashSet::new();
    for name in names {
        if !seen.insert(name.as_str()) {
            dupes.insert(name.as_str());
        }
    }
    let checked = batch
        .rows
        .iter()
        .filter_map(|row| {
            Some((
                row.ip?,
                SnapshotResult {
                    score: Some(row.score?),
                    status: ScoreStatus::Scored,
                    checked_at: row.score_at,
                },
            ))
        })
        .collect();
    let mut scores = BatchScores {
        checked,
        cache,
        hits: 0,
    };
    batch.checked = 0;
    batch.rate_limited = false;
    batch.blocked = false;
    let end = Instant::now() + budget;
    for (name, row) in names.iter().zip(&mut batch.rows) {
        if row.score.is_some() {
            continue;
        }
        if Instant::now() >= end || stopping.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            break;
        }
        batch.checked += 1;
        let mut node = client.map(https::Client::node);
        check_row(
            name,
            row,
            &dupes,
            &mut scores,
            &mut select,
            &mut |path| match &mut node {
                Some(node) => node.fetch(path),
                None => fetch(path),
            },
        );
        batch.rate_limited = row.status == ScoreStatus::RateLimited;
        batch.blocked = row.status == ScoreStatus::Blocked;
        if batch.rate_limited || batch.blocked {
            break;
        }
    }
    (batch, scores.hits)
}

fn check_row(
    name: &str,
    row: &mut ScoreRow,
    dupes: &HashSet<&str>,
    scores: &mut BatchScores<'_>,
    select: &mut impl FnMut(&str) -> bool,
    fetch: &mut impl FnMut(&str) -> Fetch,
) {
    if let Some(result) = row.ip.and_then(|ip| scores.checked.get(&ip)) {
        result.apply(row);
        return;
    }
    if matches!(
        name,
        "DIRECT" | "REJECT" | "REJECT-DROP" | "PASS" | "COMPATIBLE" | GROUP
    ) || dupes.contains(name)
        || !valid_selection(name)
        || !select(name)
    {
        row.status = ScoreStatus::SelectorUnavailable;
        return;
    }
    if row.ip.is_none() {
        row.score_at = None;
        row.status = match fetch("/ip") {
            Fetch::Content(data) => {
                row.ip = data.trim().parse().ok().and_then(public_ip);
                ScoreStatus::ExitUnavailable
            }
            Fetch::Timeout => ScoreStatus::ExitTimeout,
            Fetch::Limited => ScoreStatus::RateLimited,
            Fetch::Blocked => ScoreStatus::Blocked,
            _ => ScoreStatus::ExitUnavailable,
        };
        row.ip_at = measurement_time();
    }
    if let Some(ip) = row.ip {
        scores.lookup(ip, fetch).apply(row);
    }
}

enum Fetch {
    Content(String),
    Missing,
    Timeout,
    Limited,
    Blocked,
    Unavailable,
}

fn fetch(path: &str) -> Fetch {
    std::thread::sleep(Duration::from_millis(150));
    let _slot = crate::core::tls_pipe::short_request_slot();
    let worker = Command::new("curl")
        .args([
            "-q",
            "-sS",
            "-m",
            "5",
            "--max-filesize",
            "65536",
            "--noproxy",
            "",
            "--proxy",
            "http://127.0.0.1:17989",
            "--proto",
            "=https",
            "-w",
            "\\n%{http_code}",
        ])
        .arg(format!("{ORIGIN}{path}"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut worker) = worker else {
        return Fetch::Unavailable;
    };
    let mut response = Vec::new();
    let read = worker
        .stdout
        .take()
        .expect("curl stdout")
        .take(MAX_RESPONSE as u64 + 1)
        .read_to_end(&mut response);
    if read.is_err() || response.len() > MAX_RESPONSE {
        let _ = worker.kill();
        let _ = worker.wait();
        return Fetch::Unavailable;
    }
    let Ok(status) = worker.wait() else {
        return Fetch::Unavailable;
    };
    let Ok(data) = String::from_utf8(response) else {
        return Fetch::Unavailable;
    };
    match data.rsplit_once('\n') {
        Some((body, "200")) if status.success() => Fetch::Content(body.into()),
        Some((_, "404")) if status.success() => Fetch::Missing,
        Some((_, "429")) => Fetch::Limited,
        Some((_, "401" | "403")) => Fetch::Blocked,
        _ if status.code() == Some(28) => Fetch::Timeout,
        _ => Fetch::Unavailable,
    }
}

fn score_for(ip: IpAddr, input: &str) -> Option<u8> {
    #[derive(Deserialize)]
    struct Snapshot {
        target_value: IpAddr,
        payload: Payload,
    }
    #[derive(Deserialize)]
    struct Payload {
        risk_score: u8,
    }
    let response: Snapshot = serde_json::from_str(input).ok()?;
    (public_ip(response.target_value) == Some(ip) && response.payload.risk_score <= 100)
        .then_some(response.payload.risk_score)
}

fn public_ip(ip: IpAddr) -> Option<IpAddr> {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            (!ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_multicast()
                && !ip.is_documentation()
                && a != 0
                && a < 240
                && !(a == 100 && (64..128).contains(&b)))
            .then_some(ip.into())
        }
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return public_ip(v4.into());
            }
            ((ip.segments()[0] & 0xe000) == 0x2000 && ip.segments()[..2] != [0x2001, 0x0db8])
                .then_some(ip.into())
        }
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn cache_preserves_the_original_timestamp_and_expires_at_fifteen_minutes() {
        let mut cache = ScoreCache::default();
        let now = Instant::now();
        let ip = "8.8.8.8".parse().unwrap();
        let snapshot = SnapshotResult {
            score: Some(0),
            status: ScoreStatus::Scored,
            checked_at: Some(123),
        };
        cache.store(ip, snapshot, now);
        let cached = cache
            .get(ip, now + CACHE_TTL - Duration::from_secs(1))
            .unwrap();
        assert_eq!((cached.score, cached.checked_at), (Some(0), Some(123)));
        assert!(cache.get(ip, now + CACHE_TTL).is_none());
        assert!(cache.get("9.9.9.9".parse().unwrap(), now).is_none());
    }

    #[test]
    fn cache_bounds_memory_and_keeps_failures_eligible_for_retry() {
        let mut cache = ScoreCache::default();
        let now = Instant::now();
        let failed = SnapshotResult {
            score: None,
            status: ScoreStatus::RateLimited,
            checked_at: None,
        };
        let earliest = "8.8.8.1".parse().unwrap();
        cache.store(earliest, failed, now);
        assert!(cache.get(earliest, now).is_none());
        let scored = SnapshotResult {
            score: Some(29),
            status: ScoreStatus::Scored,
            ..failed
        };
        for host in 1..=CACHE_CAPACITY + 1 {
            cache.store(format!("8.8.8.{host}").parse().unwrap(), scored, now);
        }
        assert_eq!(cache.entries.len(), CACHE_CAPACITY);
        assert!(cache.get(earliest, now).is_none());
        assert_eq!(
            cache.get("8.8.8.129".parse().unwrap(), now).unwrap().score,
            Some(29)
        );
    }
}
