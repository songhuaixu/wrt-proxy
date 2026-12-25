use std::io::{self, ErrorKind, Read, Write};
use std::path::Path;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use serde_json::{Value, json};

use super::{format_time, history::Incident, now, private_file, replace};

pub(in crate::core) mod probes;
mod snapshot;
#[cfg(test)]
mod tests;

const PATH: &str = "var/run/wrt-proxy-exit.jsonl";
const LIMIT: usize = 256 * 1024;
const USAGE: &str = "用法：wrt-proxy wecom capture [fault-3-<时间戳>|since <Unix秒>|check]";
const ERROR: &str = "无法读写分流出口现场记录。";

pub(super) struct Check {
    result: Result<u16, ErrorKind>,
    ms: u64,
}

impl Check {
    pub(super) fn new(result: io::Result<u16>, ms: u64) -> Self {
        Self {
            result: result.map_err(|e| e.kind()),
            ms,
        }
    }

    pub(super) fn passed(&self, proxy: bool) -> Option<bool> {
        match self.result {
            Ok(code) if proxy => Some(code == 204),
            Ok(code) => Some((200..400).contains(&code)),
            Err(ErrorKind::NotFound) => None,
            Err(_) => Some(false),
        }
    }

    pub(in crate::core) fn network_failure(&self) -> bool {
        matches!(
            self.result,
            Err(ErrorKind::TimedOut
                | ErrorKind::ConnectionRefused
                | ErrorKind::ConnectionReset
                | ErrorKind::BrokenPipe
                | ErrorKind::NotConnected)
        )
    }

    pub(super) fn value(&self) -> Value {
        let error = self.result.err().map(|kind| match kind {
            ErrorKind::TimedOut => "timeout",
            ErrorKind::NotFound => "unavailable",
            ErrorKind::InvalidData => "invalid_response",
            ErrorKind::UnexpectedEof => "eof",
            _ => "unknown",
        });
        json!({"ms":self.ms, "status":self.result.ok(), "error":error})
    }
}

pub(super) struct Trace {
    at: u64,
    pub(super) proxy: Check,
    pub(super) direct: Option<Check>,
    snapshot: Option<JoinHandle<Value>>,
    round: Option<super::routing_monitor::Round>,
}

impl Trace {
    // Start observing immediately, without waiting for the WAN check or the next monitor tick.
    pub(super) fn new(
        root: &Path,
        proxy: Check,
        first: bool,
        round: Option<super::routing_monitor::Round>,
    ) -> Self {
        let at = now();
        let snapshot = if first && proxy.passed(true) == Some(false) {
            let root = root.to_owned();
            worker().spawn(move || snapshot::collect(&root)).ok()
        } else {
            None
        };
        Self {
            at,
            proxy,
            direct: None,
            snapshot,
            round,
        }
    }
}

fn worker() -> thread::Builder {
    thread::Builder::new().stack_size(512 * 1024)
}

#[derive(Default)]
pub(super) struct Recorder {
    job: Option<JoinHandle<()>>,
    last_probes: Option<Instant>,
}

impl Recorder {
    pub(super) fn record(
        &mut self,
        root: &Path,
        mut trace: Trace,
        started: u64,
        phase: &'static str,
    ) {
        if self.job.as_ref().is_some_and(|j| !j.is_finished()) {
            return;
        }
        let probe = matches!(phase, "first" | "unattributed")
            && trace.proxy.passed(true) == Some(false)
            && self.last_probes.is_none_or(|t| t.elapsed().as_secs() >= 90);
        if probe {
            self.last_probes = Some(Instant::now());
        }
        let round = trace.round.take().filter(|_| {
            trace.proxy.network_failure()
                && trace
                    .direct
                    .as_ref()
                    .is_some_and(|check| check.passed(false) == Some(true))
        });
        let root = root.to_owned();
        self.job = worker().spawn(move || {
            let id = Incident { service: 3, started, group: None }.id();
            let snapshot = match trace.snapshot {
                Some(handle) => handle.join().unwrap_or(Value::Null),
                None => snapshot::collect(&root),
            };
            let entry = json!({"id":id, "at":trace.at, "time":format_time(&root, trace.at),
                "phase":phase, "proxy":trace.proxy.value(), "direct":trace.direct.as_ref().map(Check::value),
                "snapshot":snapshot, "followup":probe || round.is_some()});
            // Persist before active checks: a stalled destination must not cost the original snapshot.
            if append(&root, &entry).is_err() {
                eprintln!("{ERROR}");
                return;
            }
            if probe || round.is_some() {
                let at = now();
                let checks = probes::collect();
                let entry = json!({"id":id,"phase":"followup","at":at,"time":format_time(&root, at),"checks":checks});
                if append(&root, &entry).is_err() {
                    eprintln!("{ERROR}");
                    return;
                }
                if let Some(round) = round {
                    round.finish(&root, &trace.proxy, trace.direct.as_ref(), &checks);
                }
            }
        }).ok();
    }

    pub(super) fn retry(&mut self, root: &Path, mut trace: Trace) {
        if self.job.as_ref().is_some_and(|j| !j.is_finished()) {
            return;
        }
        let Some(round) = trace.round.take() else {
            return;
        };
        if !trace.proxy.network_failure()
            || trace
                .direct
                .as_ref()
                .is_none_or(|d| d.passed(false) != Some(true))
        {
            return;
        }
        let root = root.to_owned();
        self.job = worker()
            .spawn(move || {
                let checks = probes::collect();
                round.finish(&root, &trace.proxy, trace.direct.as_ref(), &checks);
            })
            .ok();
    }
}

fn read(root: &Path) -> Result<Vec<u8>, &'static str> {
    let path = root.join(PATH);
    if !path.try_exists().map_err(|_| ERROR)? {
        return Ok(Vec::new());
    }
    let mut bytes = Vec::new();
    private_file(&path)
        .map_err(|_| ERROR)?
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ERROR)?;
    if bytes.len() > LIMIT {
        return Err(ERROR);
    }
    Ok(bytes)
}

// Only the monitor writes. Atomic replacement also gives concurrent readers a complete snapshot.
fn append(root: &Path, record: &Value) -> Result<(), &'static str> {
    let mut bytes = read(root)?;
    serde_json::to_writer(&mut bytes, record).map_err(|_| ERROR)?;
    bytes.push(b'\n');
    let start = if bytes.len() > LIMIT {
        let excess = bytes.len() - LIMIT;
        excess
            + bytes[excess - 1..]
                .iter()
                .position(|b| *b == b'\n')
                .ok_or(ERROR)?
    } else {
        0
    };
    if start == bytes.len() {
        return Err(ERROR);
    }
    replace(&root.join(PATH), &bytes[start..], 0o600)
}

fn query(root: &Path, args: &[&str], out: &mut dyn Write) -> Result<(), &'static str> {
    let (id, since) = match args {
        [] => (None, 0),
        ["since", seconds] => (None, seconds.parse::<u64>().map_err(|_| USAGE)?),
        [id] if id
            .strip_prefix("fault-3-")
            .is_some_and(|s| s.parse::<u64>().is_ok()) =>
        {
            (Some(*id), 0)
        }
        _ => return Err(USAGE),
    };
    let bytes = read(root)?;
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        let row: Value = serde_json::from_slice(line).map_err(|_| ERROR)?;
        if id.is_none_or(|id| row["id"] == id) && row["at"].as_u64().is_some_and(|at| at >= since) {
            out.write_all(line).map_err(|_| ERROR)?;
        }
    }
    Ok(())
}

pub(super) fn run(root: &Path, args: &[&str]) -> Result<(), &'static str> {
    if args == ["check"] {
        let snapshot = snapshot::collect(root);
        let checks = probes::collect();
        println!(
            "{}",
            json!({"phase":"check", "snapshot":snapshot, "checks":checks})
        );
        return Ok(());
    }
    query(root, args, &mut io::stdout().lock())
}
