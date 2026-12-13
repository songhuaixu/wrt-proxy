use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use super::tally::Delta;
use super::{Bytes, Source};
use crate::core::router::TempFile;

pub(super) const MAX_DAYS: u8 = 8;
const MAX_SOURCES: usize = 64;
const VERSION: u8 = 1;
const MAX_FILE_BYTES: u64 = 128 * 1024;
const RUNTIME: &str = "var/run/wrt-proxy-usage.json";
const DURABLE: &str = "etc/wrt-proxy-usage.json";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Day {
    pub(super) date: u32,
    pub(super) proxied: BTreeMap<Source, Bytes>,
    pub(super) missed: Bytes,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Ledger {
    version: u8,
    pub(super) started_at: u64,
    pub(super) days: Vec<Day>,
}

impl Ledger {
    pub(super) fn new(started_at: u64) -> Self {
        Self {
            version: VERSION,
            started_at,
            days: Vec::new(),
        }
    }

    /// Adds `delta` to the day `date`, or to the newest day when the clock went back.
    pub(super) fn record(&mut self, date: u32, delta: &Delta) {
        if delta.is_empty() {
            return;
        }
        if self.days.last().is_none_or(|last| last.date < date) {
            self.days.push(Day {
                date,
                proxied: BTreeMap::new(),
                missed: Bytes::default(),
            });
            if self.days.len() > usize::from(MAX_DAYS) {
                self.days.remove(0);
            }
        }
        if let Some(day) = self.days.last_mut() {
            day.add(delta);
        }
    }

    /// The ledger in `bytes`, or None when it has another version or breaks a bound.
    pub(super) fn decode(bytes: &[u8]) -> Option<Self> {
        let ledger: Self = serde_json::from_slice(bytes).ok()?;
        let valid = ledger.version == VERSION
            && ledger.days.len() <= usize::from(MAX_DAYS)
            && ledger
                .days
                .windows(2)
                .all(|pair| pair[0].date < pair[1].date)
            && ledger.days.iter().all(|day| day.named() <= MAX_SOURCES);
        valid.then_some(ledger)
    }

    pub(super) fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a ledger always serializes")
    }
}

impl Day {
    /// Adds `delta`, folding sources past the day's limit into `Source::Other`.
    fn add(&mut self, delta: &Delta) {
        for (&source, &bytes) in &delta.proxied {
            let source = if self.proxied.contains_key(&source) || self.named() < MAX_SOURCES {
                source
            } else {
                Source::Other
            };
            let total = self.proxied.entry(source).or_default();
            *total = total.plus(bytes);
        }
        self.missed = self.missed.plus(delta.missed);
    }

    fn named(&self) -> usize {
        self.proxied.len() - usize::from(self.proxied.contains_key(&Source::Other))
    }
}

/// The ledger's copy in tmpfs, written often, and its copy in flash, written rarely.
pub(super) struct Store {
    runtime: PathBuf,
    durable: PathBuf,
}

impl Store {
    pub(super) fn new(root: &Path) -> Self {
        Self {
            runtime: root.join(RUNTIME),
            durable: root.join(DURABLE),
        }
    }

    /// The newer of the two copies that still reads back.
    pub(super) fn load(&self) -> Option<Ledger> {
        [&self.runtime, &self.durable]
            .into_iter()
            .filter_map(|path| read(path))
            .max_by_key(|(modified, _)| *modified)
            .map(|(_, ledger)| ledger)
    }

    pub(super) fn save_runtime(&self, ledger: &Ledger) -> io::Result<()> {
        write(&self.runtime, &ledger.encode(), false)
    }

    pub(super) fn save_durable(&self, ledger: &Ledger) -> io::Result<()> {
        write(&self.durable, &ledger.encode(), true)
    }
}

fn read(path: &Path) -> Option<(SystemTime, Ledger)> {
    let file = File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES).read_to_end(&mut bytes).ok()?;
    Some((metadata.modified().ok()?, Ledger::decode(&bytes)?))
}

fn write(path: &Path, bytes: &[u8], durable: bool) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut draft = TempFile::new(parent, ".wrt-proxy-usage")?;
    draft.file().write_all(bytes)?;
    if durable {
        draft.file().sync_all()?;
    }
    fs::rename(draft.path(), path)
}
