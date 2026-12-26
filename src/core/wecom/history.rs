use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::{format_time, now, replace, stored_time};
use crate::core::router::Lock;

const PATH: &str = "etc/wrt-proxy-wecom-history.jsonl";
const LOCK: &str = "var/run/wrt-proxy-wecom-history.lock";
const ERROR_MARKER: &str = "var/run/wrt-proxy-wecom.history-error";
const MAX_BYTES: usize = 256 * 1024;
// Compaction rewrites the history down to this size, so it runs once per ~64 KiB of appends.
const COMPACT_BYTES: usize = 192 * 1024;
const RETENTION: u64 = 14 * 86_400;
const PAGE: usize = 3;
const STORE_ERROR: &str = "历史存储不可用，请查看企微自检。";
static SERIAL: AtomicU64 = AtomicU64::new(0);
/// Version of every line written since history became append-only. The release
/// before it reads only version 1 and keeps every such line, so it must not see an
/// appended version: after a rollback it drops these lines instead of misreading them.
const VERSION: u8 = 2;
const PREVIOUS_VERSION: u8 = 1;

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    version: u8,
    id: String,
    at: u64,
    kind: Kind,
    label: String,
    summary: String,
    detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fault: Option<Fault>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    episode: Option<Box<super::switches::Episode>>,
    /// Marks a line that updates an earlier record without moving it to newest.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    in_place: bool,
}

/// Where an updated record sits in the history once read back.
#[derive(Clone, Copy, PartialEq)]
enum Placement {
    Latest,
    InPlace,
}

#[derive(Clone, Serialize, Deserialize)]
enum Kind {
    Fault {
        service: usize,
    },
    Operation {
        actor: String,
        source: String,
        outcome: String,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::core::wecom) struct Incident {
    pub(super) service: usize,
    pub(super) started: u64,
    pub(super) group: Option<u64>,
}

impl Incident {
    pub(super) fn id(self) -> String {
        match self.group {
            Some(group) => format!("fault-{}-{}-{group:016x}", self.service, self.started),
            None => format!("fault-{}-{}", self.service, self.started),
        }
    }

    pub(super) fn from_id(id: &str) -> Option<Self> {
        let (service, value) = id.strip_prefix("fault-")?.split_once('-')?;
        let (started, group) = match value.split_once('-') {
            Some((started, group)) => (started, Some(u64::from_str_radix(group, 16).ok()?)),
            None => (value, None),
        };
        Some(Self {
            service: service.parse().ok()?,
            started: started.parse().ok()?,
            group,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(super) enum Phase {
    Open,
    Recovered,
    Connected,
    Reminder,
}

impl Phase {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Open => "异常",
            Self::Recovered => "已恢复",
            Self::Connected => "已连接",
            Self::Reminder => "提醒",
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Fault {
    phase: Phase,
    last_good: Option<u64>,
    handled_at: Option<u64>,
    // The selected outlet can change before recovery. Never infer the original
    // shared failure from the selection seen after a daemon restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    switch_node: Option<u64>,
}

impl Record {
    fn incident(&self) -> Option<(Incident, Fault)> {
        let Kind::Fault { service } = self.kind else {
            return None;
        };
        let incident = Incident::from_id(&self.id).filter(|id| id.service == service)?;
        let fault = self.fault.or_else(|| {
            let phase = match self.summary.rsplit_once(" · ")?.1 {
                "异常" => Phase::Open,
                "已恢复" => Phase::Recovered,
                _ => return None,
            };
            Some(Fault {
                phase,
                last_good: None,
                handled_at: None,
                switch_node: None,
            })
        })?;
        matches!(fault.phase, Phase::Open | Phase::Recovered).then_some((incident, fault))
    }
}

#[derive(Clone, Copy)]
pub(in crate::core::wecom) struct Filter {
    service: Option<usize>,
    seconds: u64,
    operations: bool,
}

impl Filter {
    pub(super) fn today() -> Self {
        Self {
            service: None,
            seconds: 86_400,
            operations: false,
        }
    }
    pub(super) fn week() -> Self {
        Self {
            seconds: 7 * 86_400,
            ..Self::today()
        }
    }
    pub(super) fn fault(service: usize) -> Self {
        Self {
            service: Some(service),
            ..Self::week()
        }
    }
    pub(super) fn operations() -> Self {
        Self {
            operations: true,
            ..Self::week()
        }
    }

    fn includes(self, record: &Record) -> bool {
        match &record.kind {
            Kind::Fault { service } => {
                !self.operations && self.service.is_none_or(|selected| selected == *service)
            }
            Kind::Operation { .. } => self.operations,
        }
    }
}

pub(super) struct Report {
    pub(super) title: &'static str,
    pub(super) note: &'static str,
    pub(super) rows: Vec<Row>,
    pub(super) more: bool,
}

pub(super) struct Row {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) summary: String,
}

pub(super) fn read(
    root: &Path,
    filter: Filter,
    page: usize,
    private: bool,
) -> Result<Report, String> {
    let (entries, damaged) = records(root)?;
    let current = now();
    let mut selected = entries
        .iter()
        .rev()
        .filter(|record| {
            current.saturating_sub(record.at) <= filter.seconds && filter.includes(record)
        })
        .skip(page.saturating_mul(PAGE))
        .take(PAGE + 1)
        .map(|record| Row {
            id: record.id.clone(),
            label: crate::core::time::router_time(root, record.at, c"%m-%d %H:%M")
                .unwrap_or_else(|| record.at.to_string()),
            summary: match &record.kind {
                Kind::Fault { .. } => record.summary.clone(),
                Kind::Operation {
                    actor,
                    source,
                    outcome,
                } if private && !actor.is_empty() => {
                    format!("{} · {outcome} · {actor}", record.label)
                }
                Kind::Operation {
                    source, outcome, ..
                } => format!("{} · {outcome} · {source}", record.label),
            },
        })
        .collect::<Vec<_>>();
    let more = selected.len() > PAGE;
    selected.truncate(PAGE);
    let note = if damaged {
        "部分记录损坏，以下为可读取的记录。"
    } else if selected.is_empty() {
        "所选时段暂无记录。"
    } else if filter.operations {
        "最近 7 天。打开记录查看操作和结果。"
    } else if filter.seconds == 86_400 {
        "最近 24 小时。监测停机期间可能有观测空白。"
    } else {
        "最近 7 天。监测停机期间可能有观测空白。"
    };
    Ok(Report {
        title: if filter.operations {
            "操作记录"
        } else {
            "故障与告警时间线"
        },
        note,
        rows: selected,
        more,
    })
}

pub(super) struct Entry {
    pub(super) title: String,
    pub(super) text: String,
    pub(super) at: String,
    pub(super) actor: Option<String>,
    pub(super) incident: Option<Incident>,
}

pub(super) fn detail(root: &Path, id: &str, private: bool) -> Result<Entry, String> {
    let (records, _) = records(root)?;
    let record = records
        .into_iter()
        .find(|record| record.id == id)
        .ok_or("记录已过期或已轮换。")?;
    if now().saturating_sub(record.at) > RETENTION {
        return Err("记录已过期或已轮换。".into());
    }
    let at = format_time(root, record.at);
    let incident = record.incident().map(|(incident, _)| incident);
    let (text, actor) = match record.kind {
        Kind::Fault { .. } => {
            let text = record
                .detail
                .lines()
                .map(|line| {
                    if let Some((prefix, time)) =
                        line.split_at_checked(line.len().saturating_sub(25))
                    {
                        format!("{prefix}{}", stored_time(root, time))
                    } else {
                        line.into()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            (text, None)
        }
        Kind::Operation {
            actor,
            source,
            outcome,
        } => (
            format!("{outcome} · {source}\n{}", record.detail),
            (private && !actor.is_empty()).then_some(actor),
        ),
    };
    Ok(Entry {
        title: record.label,
        at,
        text,
        actor,
        incident,
    })
}

pub(super) fn fault(
    root: &Path,
    incident: Incident,
    label: &str,
    at: u64,
    phase: Phase,
    last_good: Option<u64>,
    detail: &str,
) {
    let record = fault_record(incident, label, at, phase, last_good, detail);
    let _ = save(root, record);
}

// A switch ends observation, not necessarily the failure. Keep the row
// readable on older releases without inventing an open or recovered incident.
pub(super) fn interrupted(root: &Path, incident: Incident, at: u64, detail: &str) {
    let record = Record {
        version: VERSION,
        id: incident.id(),
        at,
        kind: Kind::Fault {
            service: incident.service,
        },
        label: "分流出口".into(),
        summary: "分流出口 · 换线前未确认".into(),
        detail: detail.chars().take(300).collect(),
        fault: None,
        episode: None,
        in_place: false,
    };
    let _ = save(root, record);
}

pub(super) fn switch_open(
    root: &Path,
    incident: Incident,
    last_good: Option<u64>,
    detail: &str,
    node: u64,
) {
    let mut record = fault_record(
        incident,
        "分流出口",
        incident.started,
        Phase::Open,
        last_good,
        detail,
    );
    record.fault.as_mut().unwrap().switch_node = Some(node);
    let _ = save(root, record);
}

fn fault_record(
    incident: Incident,
    label: &str,
    at: u64,
    phase: Phase,
    last_good: Option<u64>,
    detail: &str,
) -> Record {
    Record {
        version: VERSION,
        id: incident.id(),
        at,
        kind: Kind::Fault {
            service: incident.service,
        },
        label: label.into(),
        summary: format!("{label} · {}", phase.label()),
        detail: detail.chars().take(300).collect(),
        fault: Some(Fault {
            phase,
            last_good,
            handled_at: None,
            switch_node: None,
        }),
        episode: None,
        in_place: false,
    }
}

pub(super) struct FollowUp {
    pub(super) label: String,
    pub(super) phase: Phase,
    pub(super) last_good: Option<u64>,
    pub(super) handled_at: Option<u64>,
}

pub(super) fn follow_up(root: &Path, incident: Incident) -> Result<FollowUp, String> {
    let id = incident.id();
    let (entries, _) = records(root)?;
    let entry = entries
        .into_iter()
        .find(|entry| entry.id == id && now().saturating_sub(entry.at) <= RETENTION)
        .ok_or("故障记录已过期或已轮换。")?;
    let (_, fault) = entry.incident().ok_or("该记录没有故障跟进状态。")?;
    Ok(FollowUp {
        label: entry.label,
        phase: fault.phase,
        last_good: fault.last_good,
        handled_at: fault.handled_at,
    })
}

#[derive(Default)]
pub(super) struct SwitchHistory {
    pub open: Vec<(Incident, Option<u64>, Option<u64>)>,
    pub episodes: Vec<super::switches::Episode>,
}

pub(super) fn switch_history(root: &Path) -> SwitchHistory {
    use crate::core::nodes::group_health::MAX_GROUPS;
    let mut state = SwitchHistory::default();
    let Ok((entries, _)) = records(root) else {
        return state;
    };
    for entry in entries.into_iter().rev() {
        let Some((incident, fault)) = entry.incident() else {
            continue;
        };
        if incident.group.is_none() {
            continue;
        }
        if fault.phase == Phase::Open && state.open.len() < MAX_GROUPS {
            state
                .open
                .push((incident, fault.last_good, fault.switch_node));
        }
        if let Some(episode) = entry.episode
            && state.episodes.len() < MAX_GROUPS
            && episode.primary == incident
        {
            state.episodes.push(*episode);
        }
    }
    state
}

// Keep the notification identity on the original record even if that group
// recovers first. Updating it must not reorder the per-group timeline.
pub(super) fn checkpoint(root: &Path, episode: &super::switches::Episode, active: bool) {
    let id = episode.primary.id();
    let _ = store(root, |entries, _| {
        let mut record = entries
            .iter()
            .find(|r| r.id == id)
            .ok_or(STORE_ERROR)?
            .clone();
        record.episode = active.then(|| Box::new(episode.clone()));
        Ok((record, Placement::InPlace))
    });
}

pub(super) fn mark_handled(root: &Path, incident: Incident) -> Result<(), String> {
    let id = incident.id();
    store(root, |entries, current| {
        let entry = entries
            .iter()
            .find(|entry| entry.id == id)
            .ok_or("故障记录已过期或已轮换。")?;
        let (_, mut fault) = entry.incident().ok_or("该记录没有故障跟进状态。")?;
        fault.handled_at.get_or_insert(current);
        let handled = Record {
            fault: Some(fault),
            ..entry.clone()
        };
        Ok((handled, Placement::InPlace))
    })?;
    Ok(())
}

#[derive(Default)]
pub(super) struct WeeklyTotal {
    pub(super) count: u32,
    pub(super) unresolved: u32,
    pub(super) longest_recovered: Option<u64>,
}

pub(super) fn weekly(root: &Path, services: &[usize]) -> Result<(Vec<WeeklyTotal>, bool), String> {
    let (entries, damaged) = records(root)?;
    let current = now();
    let start = current.saturating_sub(Filter::week().seconds);
    let mut totals: Vec<WeeklyTotal> = services.iter().map(|_| WeeklyTotal::default()).collect();
    for (incident, fault, at) in entries.into_iter().filter_map(|entry| {
        entry
            .incident()
            .map(|(incident, fault)| (incident, fault, entry.at))
    }) {
        let Some(index) = services
            .iter()
            .position(|service| *service == incident.service)
        else {
            continue;
        };
        if incident.started > current || at > current || at < start {
            continue;
        }
        let total = &mut totals[index];
        if fault.phase == Phase::Open {
            total.unresolved += 1;
        } else if at >= incident.started {
            let within_window = at - incident.started.max(start);
            total.longest_recovered = total.longest_recovered.max(Some(within_window));
        }
        total.count += 1;
    }
    Ok((totals, damaged))
}

pub(in crate::core) struct Operation {
    record: Record,
    stored: bool,
}

pub(super) fn node_switch(root: &Path, at: u64, reason: &str, group: &str, old: &str, new: &str) {
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    let bounded = |label: &str| label.chars().take(80).collect::<String>();
    let record = Record {
        version: VERSION,
        id: format!("switch-{at}-{}-{serial}", std::process::id()),
        at,
        kind: Kind::Operation {
            actor: String::new(),
            source: format!("Mihomo · {reason}"),
            outcome: "已切换".into(),
        },
        label: "节点切换".into(),
        summary: String::new(),
        detail: format!(
            "分组 · {}\n旧节点 · {}\n新节点 · {}",
            bounded(group),
            bounded(old),
            bounded(new),
        ),
        fault: None,
        episode: None,
        in_place: false,
    };
    let _ = save(root, record);
}

impl Operation {
    pub(in crate::core) fn start(
        root: &Path,
        actor: &str,
        source: &str,
        label: &str,
        before: &str,
        target: &str,
    ) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        let record = Record {
            version: VERSION,
            id: format!("op-{}-{}-{serial}", stamp.as_nanos(), std::process::id()),
            at: stamp.as_secs(),
            kind: Kind::Operation {
                actor: actor.chars().take(128).collect(),
                source: source.into(),
                outcome: "结果待核对".into(),
            },
            label: label.into(),
            summary: String::new(),
            detail: format!("此前 · {before}\n目标 · {target}")
                .chars()
                .take(300)
                .collect(),
            fault: None,
            episode: None,
            in_place: false,
        };
        let stored = save(root, record.clone()).is_ok();
        Self { record, stored }
    }

    pub(in crate::core) fn finish<T>(mut self, root: &Path, result: &Result<T, String>) -> bool {
        if let Kind::Operation { outcome, .. } = &mut self.record.kind {
            *outcome = match result {
                Ok(_) => "已处理",
                Err(error) if error.contains("已恢复旧订阅") => "已回退",
                Err(error) if error.contains("待核对") || error.contains("需核对") => {
                    "结果待核对"
                }
                Err(_) => "失败",
            }
            .into();
        }
        let written = save(root, self.record).is_ok();
        self.stored && written
    }
}

pub(super) fn status(root: &Path) -> &'static str {
    if root.join(ERROR_MARKER).is_file() {
        "最近写入失败"
    } else if root.join(PATH).is_file() {
        "已记录"
    } else {
        "暂无记录"
    }
}

fn records(root: &Path) -> Result<(VecDeque<Record>, bool), &'static str> {
    let (entries, stored) = stored_records(root)?;
    Ok((entries, stored.damaged))
}

/// What a write must know about the stored lines besides the records they hold.
#[derive(Default)]
struct Stored {
    /// A line could not be read, or the last line lacks its newline.
    damaged: bool,
    /// A line from the release before append-only history.
    previous: bool,
}

fn stored_records(root: &Path) -> Result<(VecDeque<Record>, Stored), &'static str> {
    let mut stored = Stored::default();
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(PATH))
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((VecDeque::new(), stored));
        }
        Err(_) => return Err(STORE_ERROR),
    };
    let metadata = file.metadata().map_err(|_| STORE_ERROR)?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(STORE_ERROR);
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| STORE_ERROR)?;
    // Appending after a line without its newline would join the two into one bad line.
    stored.damaged = bytes.len() > MAX_BYTES || (!bytes.is_empty() && !bytes.ends_with(b"\n"));
    bytes.truncate(MAX_BYTES);
    // Each line is a full version of its record: the last line wins, and the
    // record sits where its last line that was not an in-place update sits.
    let mut slots: HashMap<String, usize> = HashMap::new();
    let mut merged: Vec<(usize, Record)> = Vec::new();
    for (position, line) in bytes
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.is_empty())
        .enumerate()
    {
        let record = match serde_json::from_slice::<Record>(line) {
            Ok(record) if record.version == VERSION => record,
            Ok(record) if record.version == PREVIOUS_VERSION => {
                stored.previous = true;
                record
            }
            _ => {
                stored.damaged = true;
                continue;
            }
        };
        match slots.get(&record.id) {
            Some(&slot) => {
                let kept = if record.in_place {
                    merged[slot].0
                } else {
                    position
                };
                merged[slot] = (kept, record);
            }
            None => {
                slots.insert(record.id.clone(), merged.len());
                merged.push((position, record));
            }
        }
    }
    merged.sort_by_key(|(position, _)| *position);
    let current = now();
    let entries = merged
        .into_iter()
        .map(|(_, record)| record)
        .filter(|record| current.saturating_sub(record.at) <= RETENTION)
        .collect();
    Ok((entries, stored))
}

fn save(root: &Path, record: Record) -> Result<(), &'static str> {
    store(root, |entries, _| {
        let mut record = record;
        if let Some(previous) = entries.iter().find(|entry| entry.id == record.id)
            && let Some((_, prior)) = previous.incident()
            && let Some(fault) = &mut record.fault
        {
            record.episode.clone_from(&previous.episode);
            fault.handled_at = prior.handled_at;
            fault.last_good = prior.last_good.or(fault.last_good);
        }
        Ok((record, Placement::Latest))
    })
}

/// Appends one version of a record, or rewrites the history when the append would
/// pass `MAX_BYTES`, the file holds a damaged line, or a line from the previous release.
fn store(
    root: &Path,
    update: impl FnOnce(&VecDeque<Record>, u64) -> Result<(Record, Placement), &'static str>,
) -> Result<(), &'static str> {
    let result = (|| {
        let _lock = Lock::exclusive(&root.join(LOCK), false).map_err(|_| STORE_ERROR)?;
        let (entries, stored) = stored_records(root)?;
        let (record, placement) = update(&entries, now())?;
        let record = Record {
            version: VERSION,
            in_place: placement == Placement::InPlace,
            ..record
        };
        let mut line = serde_json::to_vec(&record).map_err(|_| STORE_ERROR)?;
        line.push(b'\n');
        let path = root.join(PATH);
        let size = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata.len() as usize,
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(_) => return Err(STORE_ERROR),
        };
        if stored.damaged || stored.previous || size + line.len() > MAX_BYTES {
            compact(&path, entries, record, placement)
        } else {
            append(&path, &line)
        }
    })();
    if result.is_err() {
        let _ = replace(&root.join(ERROR_MARKER), b"write-error", 0o600);
    } else {
        let _ = fs::remove_file(root.join(ERROR_MARKER));
    }
    result
}

fn append(path: &Path, line: &[u8]) -> Result<(), &'static str> {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| STORE_ERROR)?;
    append_whole(&file, line, &mut &file).map_err(|_| STORE_ERROR)
}

/// Appends `line` to `file` through `out`, the writer onto that file, or cuts the file back
/// to its old length. A part-written line would send every later save to compaction, which
/// needs room for a whole new file that a nearly full flash cannot give.
fn append_whole(file: &fs::File, line: &[u8], out: &mut impl Write) -> io::Result<()> {
    let length = file.metadata()?.len();
    let written = out.write_all(line).and_then(|()| file.sync_data());
    if written.is_err() {
        let _ = file.set_len(length);
    }
    written
}

/// Rewrites one line per record, dropping the oldest until it fits `COMPACT_BYTES`.
fn compact(
    path: &Path,
    mut entries: VecDeque<Record>,
    record: Record,
    placement: Placement,
) -> Result<(), &'static str> {
    let existing = entries.iter().position(|entry| entry.id == record.id);
    match (placement, existing) {
        (Placement::InPlace, Some(index)) => entries[index] = record,
        (_, existing) => {
            if let Some(index) = existing {
                entries.remove(index);
            }
            entries.push_back(record);
        }
    }
    let mut bytes = Vec::new();
    for entry in entries {
        let entry = Record {
            version: VERSION,
            in_place: false,
            ..entry
        };
        serde_json::to_writer(&mut bytes, &entry).map_err(|_| STORE_ERROR)?;
        bytes.push(b'\n');
    }
    let start = if bytes.len() > COMPACT_BYTES {
        let over = bytes.len() - COMPACT_BYTES;
        over + bytes[over..]
            .iter()
            .position(|&byte| byte == b'\n')
            .ok_or(STORE_ERROR)?
            + 1
    } else {
        0
    };
    replace(path, &bytes[start..], 0o600)
}

pub(super) struct Tail<const LIMIT: usize>(Vec<u8>);

impl<const LIMIT: usize> Default for Tail<LIMIT> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<const LIMIT: usize> Tail<LIMIT> {
    pub(super) fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

impl<const LIMIT: usize> Write for Tail<LIMIT> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let keep = bytes.len().min(LIMIT);
        let discard = (self.0.len() + keep).saturating_sub(LIMIT);
        self.0.drain(..discard);
        self.0.extend_from_slice(&bytes[bytes.len() - keep..]);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fault_and_write_records_survive_reopen_with_group_redaction() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("wrt-wecom-history-{}-{stamp}", std::process::id()));
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(root.join("var/run")).unwrap();
        let now = now();
        let incident = Incident {
            service: 3,
            started: now - 100,
            group: None,
        };
        fault(
            &root,
            incident,
            "分流出口",
            now - 100,
            Phase::Open,
            Some(now - 115),
            "连接失败",
        );
        mark_handled(&root, incident).unwrap();
        let handled_at = follow_up(&root, incident).unwrap().handled_at;
        assert!(handled_at.is_some());
        fault(
            &root,
            incident,
            "分流出口",
            now,
            Phase::Recovered,
            None,
            "持续 100 秒",
        );
        fault(
            &root,
            Incident {
                service: 0,
                started: now - 100,
                group: None,
            },
            "内网 VPN",
            now,
            Phase::Recovered,
            None,
            "持续 100 秒",
        );
        let follow_up = follow_up(&root, incident).unwrap();
        assert_eq!(follow_up.last_good, Some(now - 115));
        assert_eq!(follow_up.handled_at, handled_at);
        assert!(follow_up.phase == Phase::Recovered);
        let (weekly, damaged) = weekly(&root, &[3, 0, 1]).unwrap();
        assert!(!damaged);
        assert_eq!(weekly[0].count, 1);
        assert_eq!(weekly[0].unresolved, 0);
        assert_eq!(weekly[0].longest_recovered, Some(100));
        assert_eq!(weekly[1].longest_recovered, Some(100));
        assert_eq!(weekly[2].count, 0);
        let op = Operation::start(
            &root,
            "fixture-owner",
            "企微卡片",
            "切换节点",
            "原节点",
            "备用节点",
        );
        let previous = read(&root, Filter::operations(), 0, false).unwrap();
        assert!(previous.rows[0].summary.contains("结果待核对"));
        assert!(op.finish(&root, &Ok(())));

        let faults = read(&root, Filter::fault(3), 0, false).unwrap();
        assert_eq!(faults.rows.len(), 1);
        assert_eq!(
            detail(&root, &faults.rows[0].id, false).unwrap().text,
            "持续 100 秒"
        );
        let ops = read(&root, Filter::operations(), 0, false).unwrap();
        assert_eq!(ops.rows.len(), 1);
        assert!(!ops.rows[0].summary.contains("fixture-owner"));
        assert!(
            detail(&root, &ops.rows[0].id, false)
                .unwrap()
                .actor
                .is_none()
        );
        assert_eq!(
            detail(&root, &ops.rows[0].id, true)
                .unwrap()
                .actor
                .as_deref(),
            Some("fixture-owner")
        );
        assert_eq!(status(&root), "已记录");
        let scoped = Incident {
            group: Some(5),
            ..incident
        };
        fault(
            &root,
            scoped,
            "分流出口",
            now,
            Phase::Open,
            None,
            "连接失败",
        );
        assert_eq!(switch_history(&root).open[0].0.id(), scoped.id());
        fault(
            &root,
            scoped,
            "分流出口",
            now,
            Phase::Recovered,
            None,
            "已恢复",
        );
        assert!(switch_history(&root).open.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    fn fixture_root(name: &str) -> std::path::PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "wrt-wecom-history-{name}-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(root.join("var/run")).unwrap();
        root
    }

    fn open_fault(root: &Path, service: usize, started: u64, detail: &str) -> Incident {
        let incident = Incident {
            service,
            started,
            group: None,
        };
        fault(
            root,
            incident,
            "分流出口",
            started,
            Phase::Open,
            None,
            detail,
        );
        incident
    }

    fn finished_operation(root: &Path, target: &str) {
        let op = Operation::start(root, "owner", "企微卡片", "切换节点", "原节点", target);
        assert!(op.finish(root, &Ok(())));
    }

    #[test]
    fn records_older_than_retention_are_not_read() {
        let root = fixture_root("retention");
        let now = now();
        let expired = open_fault(&root, 3, now - RETENTION - 3_600, "过期");
        let kept = open_fault(&root, 3, now - RETENTION + 3_600, "保留");
        finished_operation(&root, "备用节点");

        assert!(follow_up(&root, expired).is_err());
        assert_eq!(follow_up(&root, kept).unwrap().label, "分流出口");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn history_never_exceeds_the_size_limit() {
        let root = fixture_root("size");
        let now = now();
        let detail = "连接失败".repeat(75);
        let mut latest = None;
        for started in 0..400 {
            latest = Some(open_fault(&root, 3, now - 3_600 + started, &detail));
            let size = fs::metadata(root.join(PATH)).unwrap().len() as usize;
            assert!(size <= MAX_BYTES, "history grew to {size} bytes");
        }

        assert_eq!(follow_up(&root, latest.unwrap()).unwrap().label, "分流出口");
        let report = read(&root, Filter::fault(3), 0, false).unwrap();
        assert_eq!(report.note, "最近 7 天。监测停机期间可能有观测空白。");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn repeated_updates_read_back_the_latest_version() {
        let root = fixture_root("updates");
        let now = now();
        finished_operation(&root, "备用节点");
        let incident = open_fault(&root, 3, now - 100, "连接失败");
        mark_handled(&root, incident).unwrap();
        fault(
            &root,
            incident,
            "分流出口",
            now,
            Phase::Recovered,
            None,
            "已恢复",
        );

        let ops = read(&root, Filter::operations(), 0, false).unwrap();
        assert_eq!(ops.rows.len(), 1);
        assert!(ops.rows[0].summary.contains("已处理"));
        let faults = read(&root, Filter::fault(3), 0, false).unwrap();
        assert_eq!(faults.rows.len(), 1);
        assert!(faults.rows[0].summary.ends_with("已恢复"));
        let latest = follow_up(&root, incident).unwrap();
        assert!(latest.phase == Phase::Recovered);
        assert!(latest.handled_at.is_some());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_torn_last_line_keeps_every_earlier_record() {
        let root = fixture_root("torn");
        for target in ["节点一", "节点二"] {
            finished_operation(&root, target);
        }
        let mut file = OpenOptions::new()
            .append(true)
            .open(root.join(PATH))
            .unwrap();
        file.write_all(br#"{"version":1,"id":"op-torn","at":"#)
            .unwrap();
        drop(file);

        let report = read(&root, Filter::operations(), 0, false).unwrap();
        assert_eq!(report.rows.len(), 2);
        assert_eq!(report.note, "部分记录损坏，以下为可读取的记录。");
        finished_operation(&root, "节点三");
        let report = read(&root, Filter::operations(), 0, false).unwrap();
        assert_eq!(report.rows.len(), 3);
        assert_eq!(report.note, "最近 7 天。打开记录查看操作和结果。");
        let newest = detail(&root, &report.rows[0].id, false).unwrap().text;
        assert!(newest.contains("节点三"));
        fs::remove_dir_all(root).unwrap();
    }

    /// Lines the release before append-only history reads: it keeps every version-1 line.
    fn previous_release_lines(root: &Path) -> usize {
        fs::read_to_string(root.join(PATH))
            .unwrap()
            .lines()
            .filter(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .is_ok_and(|value| value["version"] == 1)
            })
            .count()
    }

    #[test]
    fn a_rolled_back_release_reads_none_of_the_appended_versions() {
        let root = fixture_root("rollback");
        let started = Operation::start(&root, "owner", "企微卡片", "切换节点", "甲", "乙");
        assert!(started.finish(&root, &Ok(())));
        let fault = open_fault(&root, 3, now() - 100, "中断");
        mark_handled(&root, fault).unwrap();

        assert_eq!(previous_release_lines(&root), 0);
        assert_eq!(
            read(&root, Filter::operations(), 0, false)
                .unwrap()
                .rows
                .len(),
            1
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_first_save_after_an_upgrade_rewrites_the_previous_lines() {
        let root = fixture_root("upgrade");
        finished_operation(&root, "节点一");
        let upgraded: String = fs::read_to_string(root.join(PATH))
            .unwrap()
            .lines()
            .map(|line| {
                let mut value: serde_json::Value = serde_json::from_str(line).unwrap();
                value["version"] = 1.into();
                format!("{value}\n")
            })
            .collect();
        fs::write(root.join(PATH), upgraded).unwrap();
        assert_eq!(
            read(&root, Filter::operations(), 0, false)
                .unwrap()
                .rows
                .len(),
            1
        );

        finished_operation(&root, "节点二");
        assert_eq!(previous_release_lines(&root), 0);
        let report = read(&root, Filter::operations(), 0, false).unwrap();
        assert_eq!(report.rows.len(), 2);
        assert_eq!(report.note, "最近 7 天。打开记录查看操作和结果。");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_last_line_missing_its_newline_survives_the_next_append() {
        let root = fixture_root("unterminated");
        finished_operation(&root, "节点一");
        // A record whose only line lost its newline, as power failing mid-append can leave.
        Operation::start(&root, "owner", "企微卡片", "切换节点", "甲", "节点二");
        let bytes = fs::read(root.join(PATH)).unwrap();
        fs::write(root.join(PATH), bytes.strip_suffix(b"\n").unwrap()).unwrap();

        Operation::start(&root, "owner", "企微卡片", "切换节点", "甲", "节点三");
        let report = read(&root, Filter::operations(), 0, false).unwrap();
        assert_eq!(report.rows.len(), 3);
        assert_eq!(report.note, "最近 7 天。打开记录查看操作和结果。");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn finishing_moves_an_operation_to_newest_but_handling_keeps_a_fault_in_place() {
        let root = fixture_root("order");
        let now = now();
        let first = Operation::start(&root, "owner", "企微卡片", "切换节点", "甲", "乙");
        finished_operation(&root, "丙");
        assert!(first.finish(&root, &Ok(())));
        let older = open_fault(&root, 3, now - 200, "较早");
        let newer = open_fault(&root, 3, now - 100, "较晚");
        mark_handled(&root, older).unwrap();

        let ops = read(&root, Filter::operations(), 0, false).unwrap();
        assert!(
            detail(&root, &ops.rows[0].id, false)
                .unwrap()
                .text
                .contains("乙")
        );
        let faults = read(&root, Filter::fault(3), 0, false).unwrap();
        assert_eq!(faults.rows[0].id, newer.id());
        assert_eq!(faults.rows[1].id, older.id());
        fs::remove_dir_all(root).unwrap();
    }

    /// Writes through to the file until `room` bytes are used, then fails as a full flash does.
    struct Full<'a> {
        file: &'a fs::File,
        room: usize,
    }

    impl Write for Full<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.room == 0 {
                return Err(io::Error::from(io::ErrorKind::StorageFull));
            }
            let written = self.file.write(&bytes[..bytes.len().min(self.room)])?;
            self.room -= written;
            Ok(written)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn an_append_the_flash_cuts_short_leaves_the_history_appendable() {
        let root = fixture_root("full");
        finished_operation(&root, "节点一");
        let path = root.join(PATH);
        let before = fs::read(&path).unwrap();
        let file = OpenOptions::new().append(true).open(&path).unwrap();
        let line = br#"{"version":2,"id":"op-cut"}"#.repeat(4);

        assert!(
            append_whole(
                &file,
                &line,
                &mut Full {
                    file: &file,
                    room: 10
                }
            )
            .is_err()
        );

        assert_eq!(fs::read(&path).unwrap(), before);
        let first = inode(&root);
        finished_operation(&root, "节点二");
        assert_eq!(inode(&root), first, "the next save rewrote the file");
        let report = read(&root, Filter::operations(), 0, false).unwrap();
        assert_eq!(report.rows.len(), 2);
        assert_eq!(report.note, "最近 7 天。打开记录查看操作和结果。");
        fs::remove_dir_all(root).unwrap();
    }

    fn inode(root: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(root.join(PATH)).unwrap().ino()
    }

    #[test]
    fn appends_do_not_rewrite_the_file() {
        let root = fixture_root("append");
        let now = now();
        open_fault(&root, 3, now - 1_000, "首条");
        let first = inode(&root);
        for started in 1..50 {
            let before = fs::metadata(root.join(PATH)).unwrap().len();
            open_fault(&root, 3, now - 1_000 + started, "连接失败");
            let text = fs::read_to_string(root.join(PATH)).unwrap();
            let last = text.trim_end_matches('\n').rsplit('\n').next().unwrap();
            assert_eq!(inode(&root), first, "save {started} rewrote the file");
            assert_eq!(text.len() as u64 - before, last.len() as u64 + 1);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn compaction_keeps_the_latest_version_and_drops_below_the_low_mark() {
        let root = fixture_root("compact");
        let now = now();
        let filler = "连接失败".repeat(75);
        let unique = 220;
        let incidents: Vec<_> = (0..unique)
            .map(|index| open_fault(&root, 3, now - 3_600 + index, &filler))
            .collect();
        let before = inode(&root);
        let mut updated = 0;
        while inode(&root) == before {
            assert!(updated < unique as usize, "history never compacted");
            let incident = incidents[updated];
            let text = format!("第 {updated} 次更新{filler}");
            fault(
                &root,
                incident,
                "分流出口",
                now,
                Phase::Recovered,
                None,
                &text,
            );
            updated += 1;
        }

        let text = fs::read_to_string(root.join(PATH)).unwrap();
        assert!(
            text.len() <= COMPACT_BYTES,
            "compacted to {} bytes",
            text.len()
        );
        let ids: Vec<String> = text
            .lines()
            .map(|line| serde_json::from_str::<Record>(line).unwrap().id)
            .collect();
        let distinct: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(distinct.len(), ids.len(), "a record kept two versions");
        for (index, incident) in incidents[..updated].iter().enumerate() {
            let latest = detail(&root, &incident.id(), false).unwrap().text;
            let expected: String = format!("第 {index} 次更新{filler}")
                .chars()
                .take(300)
                .collect();
            assert_eq!(latest, expected);
        }
        assert!(follow_up(&root, incidents[updated]).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    /// Bytes written to the history per save, counting a new inode as a whole-file rewrite.
    /// The file is prefilled to WRT_PROXY_BENCH_PREFILL_BYTES (default: the router's 10737 bytes).
    #[test]
    #[ignore]
    fn history_write_cost() {
        use std::os::unix::fs::MetadataExt;
        let prefill = std::env::var("WRT_PROXY_BENCH_PREFILL_BYTES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(10_737_u64);
        let root = fixture_root("cost");
        let now = now();
        let size = |root: &Path| fs::metadata(root.join(PATH)).map(|m| (m.ino(), m.len()));
        let mut started = now - 86_400;
        while size(&root).map_or(0, |(_, len)| len) < prefill {
            open_fault(&root, 3, started, "历史故障");
            started += 1;
        }
        let (mut inode, mut len) = size(&root).unwrap();
        let (mut saves, mut bytes, mut rewrites) = (0_u64, 0_u64, 0_u64);
        let started_at = std::time::Instant::now();
        let mut measure = |root: &Path| {
            let (next_inode, next_len) = size(root).unwrap();
            saves += 1;
            if next_inode == inode {
                bytes += next_len.saturating_sub(len);
            } else {
                rewrites += 1;
                bytes += next_len;
            }
            (inode, len) = (next_inode, next_len);
        };
        for index in 0..100 {
            let op = Operation::start(&root, "owner", "企微卡片", "切换节点", "原节点", "备用");
            measure(&root);
            assert!(op.finish(&root, &Ok(())), "operation {index}");
            measure(&root);
        }
        for index in 0..20 {
            let incident = open_fault(&root, 4, now - 1_000 + index, "连接失败");
            measure(&root);
            mark_handled(&root, incident).unwrap();
            measure(&root);
        }
        let elapsed = started_at.elapsed().as_micros() as u64;
        println!(
            "prefill={prefill} saves={saves} bytes={bytes} rewrites={rewrites} bytes_per_save={} us_per_save={} final={len}",
            bytes / saves,
            elapsed / saves
        );
        fs::remove_dir_all(root).unwrap();
    }
}
