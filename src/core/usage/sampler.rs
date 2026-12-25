use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use signal_hook::consts::signal;
use signal_hook::flag;

use super::flows;
use super::ledger::{Ledger, Store};
use super::neighbors::Neighbors;
use super::tally::{self, Delta, Open};
use crate::core::nodes::Controller;
use crate::core::router::Lock;
use crate::core::time::utc_offset;
use crate::core::wecom::routing_monitor;

const INTERVAL: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const NAP: Duration = Duration::from_millis(500);
const RUNTIME_EVERY: Duration = Duration::from_secs(60);
const DURABLE_EVERY: Duration = Duration::from_secs(3600);
const ZONE_EVERY: Duration = Duration::from_secs(3600);
const LOCK: &str = "var/run/wrt-proxy-usage.lock";
const CONFIG: &str = "etc/mihomo/config.json";
const SAVE_ERROR: &str = "无法保存设备流量记录。";

pub(super) fn run(root: &Path) -> Result<(), String> {
    let stop = Arc::new(AtomicBool::new(false));
    for number in [signal::SIGTERM, signal::SIGINT, signal::SIGHUP] {
        flag::register(number, Arc::clone(&stop))
            .map_err(|_| "无法设置设备流量统计的退出信号。")?;
    }
    let _lock = Lock::exclusive(&root.join(LOCK), true).map_err(|_| "设备流量统计已在运行。")?;
    let mut sampler = Sampler::start(root)?;
    let mut routing = None;
    while !stop.load(Ordering::Relaxed) {
        let round = Instant::now();
        if routing.as_ref().is_none_or(thread::JoinHandle::is_finished) {
            routing = routing_monitor::usage_worker(root);
        }
        sampler.step();
        while !stop.load(Ordering::Relaxed) && round.elapsed() < INTERVAL {
            thread::sleep(NAP.min(INTERVAL.saturating_sub(round.elapsed())));
        }
    }
    let saved = sampler.finish();
    if let Some(worker) = routing {
        worker.join().map_err(|_| "出口监控线程异常退出。")?;
    }
    saved
}

struct Sampler<'a> {
    root: &'a Path,
    store: Store,
    ledger: Ledger,
    open: Option<Open>,
    controller: Option<Controller>,
    zone: Zone,
    runtime: Pending,
    durable: Pending,
}

impl<'a> Sampler<'a> {
    fn start(root: &'a Path) -> Result<Self, String> {
        let store = Store::new(root);
        let ledger = store.load().unwrap_or_else(|| Ledger::new(super::now()));
        store.save_runtime(&ledger).map_err(|_| SAVE_ERROR)?;
        Ok(Self {
            root,
            store,
            ledger,
            open: None,
            controller: None,
            zone: Zone::default(),
            runtime: Pending::new(RUNTIME_EVERY),
            durable: Pending::new(DURABLE_EVERY),
        })
    }

    fn step(&mut self) {
        let Some(delta) = self.sample() else {
            return;
        };
        if !delta.is_empty() {
            let now = super::now();
            self.ledger.record(self.zone.date(self.root, now), &delta);
            self.runtime.dirty = true;
            self.durable.dirty = true;
        }
        if self.runtime.due() {
            self.runtime
                .settle(self.store.save_runtime(&self.ledger).is_ok());
        }
        if self.durable.due() {
            self.durable
                .settle(self.store.save_durable(&self.ledger).is_ok());
        }
    }

    /// One snapshot compared with the previous one, or None when Mihomo did not answer.
    fn sample(&mut self) -> Option<Delta> {
        if self.controller.is_none() {
            self.controller = Controller::from_config(&self.root.join(CONFIG)).ok();
        }
        let Ok(snapshot) = flows::read(self.controller.as_ref()?, REQUEST_TIMEOUT) else {
            self.controller = None;
            return None;
        };
        let mut neighbors = None;
        let resolve = |client| {
            neighbors
                .get_or_insert_with(|| Neighbors::read(self.root))
                .source(client)
        };
        let (open, delta) = match &self.open {
            Some(previous) => tally::advance(previous, &snapshot, resolve),
            None => (tally::baseline(&snapshot, resolve), Delta::default()),
        };
        self.open = Some(open);
        Some(delta)
    }

    fn finish(self) -> Result<(), String> {
        let runtime = !self.runtime.dirty || self.store.save_runtime(&self.ledger).is_ok();
        let durable = !self.durable.dirty || self.store.save_durable(&self.ledger).is_ok();
        (runtime && durable)
            .then_some(())
            .ok_or_else(|| SAVE_ERROR.into())
    }
}

/// Unsaved changes to one copy of the ledger, and when that copy may next be written.
struct Pending {
    dirty: bool,
    since: Instant,
    every: Duration,
}

impl Pending {
    fn new(every: Duration) -> Self {
        Self {
            dirty: false,
            since: Instant::now(),
            every,
        }
    }

    fn due(&self) -> bool {
        self.dirty && self.since.elapsed() >= self.every
    }

    fn settle(&mut self, saved: bool) {
        self.dirty = !saved;
        self.since = Instant::now();
    }
}

/// The router's offset from UTC, looked up again every hour.
#[derive(Default)]
struct Zone {
    offset: i64,
    checked: Option<Instant>,
}

impl Zone {
    fn date(&mut self, root: &Path, now: u64) -> u32 {
        if self.checked.is_none_or(|at| at.elapsed() >= ZONE_EVERY) {
            self.offset = utc_offset(root, now).unwrap_or(self.offset);
            self.checked = Some(Instant::now());
        }
        super::local_date(now, self.offset)
    }
}
