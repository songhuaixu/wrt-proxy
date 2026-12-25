use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use super::actions::ActionId;
use super::{VPN_STOP, device_name, format_time, now, vpn_stop_intent};
use super::{
    capture, delivery, health,
    history::{self, Incident, Phase},
    switches,
};
use crate::core::dashboard::{VpnPhase, read_vpn_health};
use crate::core::monitor::numeric_field;
use crate::core::subscription::alert_usage;

const INTERVAL: Duration = Duration::from_secs(15);
const USAGE_INTERVAL: Duration = Duration::from_secs(300);
const SERVICES: [&str; 5] = ["内网 VPN", "分流", "内存", "分流出口", "内网"];
pub(super) const NETWORK_SERVICES: [usize; 4] = [0, 1, 3, 4];

pub(super) fn label(service: usize) -> &'static str {
    SERVICES.get(service).copied().unwrap_or("订阅")
}

#[derive(Clone, Copy)]
enum State {
    Unknown,
    Paused,
    Starting,
    Up(Option<u64>),
    Down(Issue),
}

impl State {
    fn label(self) -> &'static str {
        match self {
            Self::Unknown => "状态未知",
            Self::Paused => "未启用",
            Self::Starting => "正在连接",
            Self::Up(_) => "运行正常",
            Self::Down(Issue::Service(reason)) => reason,
            Self::Down(Issue::Memory { .. }) => "内存占用过高",
        }
    }
}

#[derive(Clone, Copy)]
struct Outage {
    since: Instant,
    at: u64,
    reason: Issue,
    last_good: Option<u64>,
}

#[derive(Clone, Copy)]
enum Issue {
    Service(&'static str),
    Memory {
        used_tenths: u16,
        available_kib: u64,
    },
}

#[derive(Clone, Copy)]
enum Event {
    Outage {
        outage: Outage,
        recovered: Option<(u64, Duration)>,
    },
    Connected(u64),
}

impl Event {
    fn delivery_key(self, service: usize) -> String {
        match self {
            Self::Connected(at) => format!("{service}-{at}-connected"),
            Self::Outage {
                outage,
                recovered: None,
            } => format!("{service}-{}-down", outage.at),
            Self::Outage {
                outage,
                recovered: Some((at, _)),
            } => format!("{service}-{}-{at}-up", outage.at),
        }
    }

    fn text(self, root: &Path, service: &str, replay: bool) -> String {
        let name = device_name(root);
        let (Outage { at, reason, .. }, recovered) = match self {
            Self::Connected(at) => {
                return format!(
                    "{name} · {service} 连接成功。\n连接时间 {}",
                    format_time(root, at)
                );
            }
            Self::Outage { outage, recovered } => (outage, recovered),
        };
        let started = format_time(root, at);
        let prefix = if replay { "补报 · " } else { "" };
        match (reason, recovered) {
            (Issue::Service(reason), None) => {
                format!("{name} · {service}中断（{reason}）。\n掉线时间 {started}")
            }
            (Issue::Service(reason), Some((at, duration))) => format!(
                "{prefix}{name} · {service}已恢复，中断 {} 秒（{reason}）。\n掉线时间 {started}\n恢复时间 {}",
                duration.as_secs(),
                format_time(root, at)
            ),
            (
                Issue::Memory {
                    used_tenths,
                    available_kib,
                },
                None,
            ) => format!(
                "{name} · 内存告警。占用 {}.{}%，可用 {available_kib} KiB。\n告警时间 {started}",
                used_tenths / 10,
                used_tenths % 10
            ),
            (Issue::Memory { .. }, Some((at, duration))) => format!(
                "{prefix}{name} · 内存占用已恢复到 90% 以下，高占用持续 {} 秒。\n告警时间 {started}\n恢复时间 {}",
                duration.as_secs(),
                format_time(root, at)
            ),
        }
    }

    fn same_outage(self, other: Self) -> bool {
        match (self, other) {
            (Self::Outage { outage: first, .. }, Self::Outage { outage: second, .. }) => {
                first.since == second.since
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
struct Pending {
    event: Event,
    replay: bool,
}

#[derive(Default)]
struct Service {
    armed: bool,
    notify_connect: bool,
    waiting_connection: bool,
    connected_at: Option<u64>,
    candidate: Option<Outage>,
    outage: Option<Outage>,
    pending: [Option<Pending>; 2],
    skipped: u32,
    last: Option<Event>,
    history: Option<Event>,
    last_good: Option<u64>,
}

impl Service {
    fn update(&mut self, state: State, sampled: Instant, at: u64) {
        match state {
            State::Up(connected_at) => {
                self.armed = true;
                self.candidate = None;
                self.last_good = Some(at);
                let new_session = self
                    .connected_at
                    .zip(connected_at)
                    .is_some_and(|(previous, current)| previous != current);
                self.connected_at = connected_at;
                let connected = std::mem::take(&mut self.waiting_connection) || new_session;
                if let Some(outage) = self.outage.take() {
                    self.record(Event::Outage {
                        outage,
                        recovered: Some((at, sampled.duration_since(outage.since))),
                    });
                } else if connected {
                    self.record(Event::Connected(connected_at.unwrap_or(at)));
                }
            }
            State::Down(reason) if self.armed && self.outage.is_none() => {
                if let Some(outage) = self.candidate.take() {
                    self.outage = Some(outage);
                    self.record(Event::Outage {
                        outage,
                        recovered: None,
                    });
                } else {
                    self.candidate = Some(Outage {
                        since: sampled,
                        at,
                        reason,
                        last_good: self.last_good,
                    });
                }
            }
            State::Paused => {
                self.armed = false;
                self.waiting_connection = self.notify_connect;
                self.candidate = None;
            }
            State::Starting | State::Down(_) if !self.armed => {
                self.waiting_connection = self.notify_connect;
            }
            _ => self.candidate = None,
        }
    }

    // Use the same outage start as history, including for the first unconfirmed sample.
    fn capture_event(
        &self,
        previous: Option<Outage>,
        state: State,
        at: u64,
    ) -> Option<(u64, &'static str)> {
        if let Some(Event::Outage { outage, recovered }) = self.history {
            return Some((
                outage.at,
                if recovered.is_some() {
                    "recovered"
                } else {
                    "confirmed"
                },
            ));
        }
        if self.outage.is_some() {
            return None;
        }
        if let Some(first) = self.candidate {
            return Some((first.at, "first"));
        }
        match (previous, state) {
            (Some(first), State::Up(_)) => Some((first.at, "transient")),
            (previous, State::Unknown | State::Paused) => {
                Some((previous.map_or(at, |p| p.at), "unattributed"))
            }
            _ => None,
        }
    }

    fn record(&mut self, event: Event) {
        self.history = Some(event);
        if matches!(event, Event::Outage { .. }) {
            self.last = Some(event);
        }
        if let Some(pending) = self
            .pending
            .iter_mut()
            .flatten()
            .find(|pending| pending.event.same_outage(event))
        {
            *pending = Pending {
                event,
                replay: true,
            };
        } else {
            let item = Some(Pending {
                event,
                replay: false,
            });
            if let Some(slot) = self.pending.iter_mut().find(|slot| slot.is_none()) {
                *slot = item;
            } else {
                self.pending = [self.pending[1], item];
                self.skipped = self.skipped.saturating_add(1);
            }
        }
    }

    fn next_alert(&self, root: &Path, label: &str) -> Option<String> {
        let pending = self.pending[0]?;
        let mut text = pending.event.text(root, label, pending.replay);
        if self.skipped > 0 {
            use std::fmt::Write as _;
            let _ = write!(text, "\n另有 {} 条更早的待发记录已合并", self.skipped);
        }
        Some(text)
    }

    fn acknowledge(&mut self) {
        self.pending = [self.pending[1], None];
        self.skipped = 0;
    }
}

pub(super) struct Monitor<'a> {
    root: &'a Path,
    next_sample: Instant,
    next_usage: Instant,
    states: [State; SERVICES.len()],
    sampled_at: u64,
    services: [Service; SERVICES.len()],
    connectivity: health::Network,
    recorder: capture::Recorder,
    switches: switches::Watch,
    subscription: health::Subscription,
    manual_stop_observed: bool,
}

impl<'a> Monitor<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        Self {
            root,
            next_sample: Instant::now(),
            next_usage: Instant::now(),
            states: [State::Unknown; SERVICES.len()],
            sampled_at: 0,
            services: [
                Service {
                    notify_connect: true,
                    ..Service::default()
                },
                Service {
                    armed: root.join("var/run/wrt-proxy/active").is_file(),
                    ..Service::default()
                },
                Service {
                    armed: true,
                    ..Service::default()
                },
                Service::default(),
                Service::default(),
            ],
            connectivity: health::Network::new(),
            recorder: capture::Recorder::default(),
            switches: switches::Watch::default(),
            subscription: health::Subscription::load(root),
            manual_stop_observed: false,
        }
    }

    pub(super) fn sample(&mut self) -> bool {
        self.switches.finish();
        let sampled = Instant::now();
        if sampled < self.next_sample {
            return false;
        }
        self.next_sample = sampled + INTERVAL;
        let mut vpn = vpn(self.root, self.services[0].armed);
        if let Ok(marker) = fs::metadata(self.root.join(VPN_STOP)) {
            let resumed_after_stop = match vpn {
                State::Up(Some(at)) => marker
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .is_some_and(|stopped| at > stopped.as_secs()),
                _ => false,
            };
            if matches!(vpn, State::Up(_)) && (self.manual_stop_observed || resumed_after_stop) {
                // The tunnel was brought back through the VPN management page.
                vpn_stop_intent(self.root, false);
                self.services[0].waiting_connection = true;
                self.manual_stop_observed = false;
            } else {
                self.manual_stop_observed |=
                    matches!(vpn, State::Paused | State::Starting | State::Down(_));
                vpn = State::Paused;
            }
        } else {
            self.manual_stop_observed = false;
        }
        let at = now();
        self.sampled_at = at;
        self.states[..3].copy_from_slice(&[vpn, proxy(self.root), memory(self.root)]);
        for (service, &state) in self.services.iter_mut().zip(&self.states[..3]) {
            service.update(state, sampled, at);
        }
        let connected = [
            matches!(self.states[1], State::Up(_)),
            matches!(self.states[0], State::Up(_)),
        ];
        match self.states[1] {
            State::Up(_) => self.switches.sample(self.root, true),
            State::Paused => self.switches.sample(self.root, false),
            _ => {}
        }
        let exit = &self.services[3];
        let mut probes = self.connectivity.sample(
            self.root,
            sampled,
            connected[0],
            connected[1],
            exit.candidate.is_none() && exit.outage.is_none(),
        );
        let causes = [
            "通过当前代理的 HTTPS 请求失败，WAN 直连可用",
            "隧道已建立，配置的探测目标不可达",
        ];
        for (index, service) in self.services[3..].iter_mut().enumerate() {
            let state = if !connected[index] {
                State::Paused
            } else if let Some(probes) = &probes {
                service.armed = true;
                match probes.states[index] {
                    Some(true) => State::Up(None),
                    Some(false) => State::Down(Issue::Service(causes[index])),
                    None => State::Unknown,
                }
            } else {
                continue;
            };
            let previous = service.candidate;
            self.states[index + 3] = state;
            service.update(state, sampled, at);
            // The service can stop between launching a failed probe and collecting its result.
            if index == 0
                && let Some(trace) = probes.as_mut().and_then(|p| p.trace.take())
            {
                match service.capture_event(previous, state, at) {
                    Some((started, phase))
                        if phase != "unattributed" || trace.proxy.passed(true) == Some(false) =>
                    {
                        self.recorder.record(self.root, trace, started, phase);
                    }
                    _ if matches!(state, State::Down(_)) => self.recorder.retry(self.root, trace),
                    _ => {}
                }
            }
        }
        for (index, service) in self.services.iter_mut().enumerate() {
            if let Some(event) = service.history.take() {
                let (started, when, phase, last_good) = match event {
                    Event::Outage {
                        outage,
                        recovered: None,
                    } => (outage.at, outage.at, Phase::Open, outage.last_good),
                    Event::Outage {
                        outage,
                        recovered: Some((at, _)),
                    } => (outage.at, at, Phase::Recovered, outage.last_good),
                    Event::Connected(at) => (at, at, Phase::Connected, None),
                };
                let label = SERVICES[index];
                history::fault(
                    self.root,
                    Incident {
                        service: index,
                        started,
                        group: None,
                    },
                    label,
                    when,
                    phase,
                    last_good,
                    &event.text(self.root, label, false),
                );
            }
        }
        if sampled >= self.next_usage {
            self.next_usage = sampled + USAGE_INTERVAL;
            if let Some(usage) = alert_usage(self.root) {
                self.subscription.observe(self.root, usage, at);
                if let Some(notice) = self.subscription.take_notice() {
                    history::fault(
                        self.root,
                        Incident {
                            service: SERVICES.len(),
                            started: at,
                            group: None,
                        },
                        "订阅",
                        at,
                        Phase::Reminder,
                        None,
                        &notice,
                    );
                }
            }
        }
        self.discard_muted();
        true
    }

    pub(super) fn deadline(&self) -> Instant {
        self.next_sample
    }

    fn discard_muted(&mut self) {
        if !self.switches.pending.is_empty()
            && delivery::muted_until(self.root, switches::SERVICE).is_some()
        {
            self.switches
                .pending
                .retain(|notice| notice.outage.is_none());
        }
        for (index, service) in self.services.iter_mut().enumerate() {
            if service.pending[0].is_some() && delivery::muted_until(self.root, index).is_some() {
                service.pending = [None; 2];
                service.skipped = 0;
            }
        }
    }

    fn next_alert(&self) -> Option<(usize, String)> {
        self.services
            .iter()
            .enumerate()
            .find_map(|(index, service)| {
                service
                    .next_alert(self.root, SERVICES[index])
                    .map(|text| (index, text))
            })
            .or_else(|| {
                self.subscription
                    .next()
                    .map(|content| (SERVICES.len(), content))
            })
    }

    fn acknowledge(&mut self, index: usize) {
        if let Some(service) = self.services.get_mut(index) {
            service.acknowledge();
        } else {
            self.subscription.acknowledge();
        }
    }

    pub(super) fn next_delivery(&mut self) -> Option<Delivery> {
        self.discard_muted();
        if let Some(notice) = self.switches.pending.front() {
            return Some(notice.clone());
        }
        let (service, text) = self.next_alert()?;
        let event = self
            .services
            .get(service)
            .and_then(|entry| entry.pending[0])
            .map(|pending| pending.event);
        let reference = match event {
            Some(event) => event.delivery_key(service),
            None => crate::core::lower_hex(&Sha256::digest(text.as_bytes())[..8]),
        };
        let outage = match event {
            Some(Event::Outage { outage, recovered }) => Some((
                Incident {
                    service,
                    started: outage.at,
                    group: None,
                },
                recovered.is_none(),
            )),
            _ => None,
        };
        Some(Delivery {
            service,
            reference,
            text,
            outage,
        })
    }

    pub(super) fn delivered(&mut self, delivery: &Delivery) {
        if self
            .switches
            .pending
            .front()
            .is_some_and(|notice| notice.reference == delivery.reference)
        {
            self.switches.pending.pop_front();
            return;
        }
        let reference = if let Some(service) = self.services.get(delivery.service) {
            service.pending[0].map(|pending| pending.event.delivery_key(delivery.service))
        } else {
            self.subscription
                .next()
                .map(|text| crate::core::lower_hex(&Sha256::digest(text.as_bytes())[..8]))
        };
        if reference.as_ref() == Some(&delivery.reference) {
            self.acknowledge(delivery.service);
        }
    }

    pub(super) fn snapshot(&self) -> Snapshot {
        Snapshot {
            states: self.states,
            sampled_at: self.sampled_at,
            recent: [self.services[0].last, self.services[1].last],
        }
    }
}

#[derive(Clone)]
pub(super) struct Delivery {
    pub(super) service: usize,
    pub(super) reference: String,
    pub(super) text: String,
    pub(super) outage: Option<(Incident, bool)>,
}

impl Delivery {
    pub(super) fn event_number(&self) -> std::borrow::Cow<'_, str> {
        match self.outage {
            Some((incident, _)) => incident.id().into(),
            None => self.reference.as_str().into(),
        }
    }
}

pub(super) fn recheck(root: &Path, service: usize) -> &'static str {
    use crate::core::services::vpn_intranet_health;
    match service {
        0 => vpn(root, true).label(),
        1 => proxy(root).label(),
        2 => memory(root).label(),
        3 if matches!(proxy(root), State::Up(_)) => {
            match health::proxy_exit(|proxied| health::https(root, proxied)) {
                Some(true) => "代理出口连通",
                Some(false) => "代理出口不可达，WAN 直连可用",
                None => "暂时无法确认代理出口状态",
            }
        }
        4 if matches!(vpn(root, true), State::Up(_)) => match vpn_intranet_health() {
            Some(true) => "内网探测通过",
            Some(false) => "隧道已建立，内网探测失败",
            None => "内网探测目标未配置或状态未知",
        },
        3 | 4 => "相关服务未就绪，无法复测",
        _ => "无可用的复测项目",
    }
}

#[derive(Clone, Copy)]
pub(super) struct Snapshot {
    states: [State; SERVICES.len()],
    sampled_at: u64,
    recent: [Option<Event>; 2],
}

impl Snapshot {
    pub(super) fn sample_time(self, root: &Path) -> String {
        if self.sampled_at > 0 {
            format_time(root, self.sampled_at)
        } else {
            "暂无样本".into()
        }
    }

    pub(super) fn summary(self) -> String {
        SERVICES
            .iter()
            .zip(self.states)
            .map(|(label, state)| format!("{label} · {}", state.label()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(super) fn vpn_summary(self) -> String {
        format!(
            "内网 VPN · {}\n内网 · {}",
            self.states[0].label(),
            self.states[4].label()
        )
    }

    pub(super) fn answer(&self, root: &Path, query: Query) -> String {
        match query {
            Query::All => format!(
                "内网 VPN · {}\n分流 · {}",
                self.states[0].label(),
                self.states[1].label()
            ),
            Query::Vpn => format!("内网 VPN · {}", self.states[0].label()),
            Query::Proxy => format!("分流 · {}", self.states[1].label()),
            Query::Recent => self
                .recent
                .iter()
                .zip(SERVICES)
                .map(|(event, label)| {
                    event.map_or_else(
                        || format!("{label} · 本次运行暂无中断记录"),
                        |event| event.text(root, label, false),
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Query {
    All,
    Vpn,
    Proxy,
    Recent,
}

impl Query {
    pub(super) fn of(id: ActionId) -> Option<Self> {
        match id {
            ActionId::Status => Some(Self::All),
            ActionId::VpnStatus => Some(Self::Vpn),
            ActionId::ProxyStatus => Some(Self::Proxy),
            ActionId::HistoryRead => Some(Self::Recent),
            _ => None,
        }
    }
}

fn vpn(root: &Path, armed: bool) -> State {
    match read_vpn_health(root) {
        Ok((VpnPhase::Connected, at)) => State::Up(at),
        Ok((VpnPhase::Connecting, _)) if !armed => State::Starting,
        Ok((VpnPhase::Disconnecting | VpnPhase::Stopped | VpnPhase::NotInstalled, _)) => {
            State::Paused
        }
        Ok((VpnPhase::Disconnected, _)) if !armed => State::Paused,
        Ok((VpnPhase::Disconnected | VpnPhase::Connecting | VpnPhase::TunnelMissing, _)) => {
            State::Down(Issue::Service("隧道未建立"))
        }
        _ => State::Unknown,
    }
}

fn proxy(root: &Path) -> State {
    if !root.join("var/run/wrt-proxy/active").is_file() {
        return State::Paused;
    }
    match mihomo_running(&root.join("proc")) {
        Some(false) => return State::Down(Issue::Service("Mihomo 已退出")),
        Some(true) => {}
        None => return State::Unknown,
    }
    let Ok(mut child) = Command::new("nft")
        .args(["list", "chain", "inet", "wrt_proxy", "clients"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return State::Unknown;
    };
    let mut rules = Vec::new();
    let output = child
        .stdout
        .take()
        .expect("piped nft output")
        .take(8193)
        .read_to_end(&mut rules);
    let status = child.wait();
    if output.is_err() || rules.len() > 8192 {
        return State::Unknown;
    }
    match status.ok().and_then(|status| status.code()) {
        Some(0)
            if rules
                .windows(b"tproxy to :7893".len())
                .any(|part| part == b"tproxy to :7893") =>
        {
            State::Up(None)
        }
        Some(0 | 1) => State::Down(Issue::Service("透明分流规则不可用")),
        _ => State::Unknown,
    }
}

/// Whether a process named exactly `mihomo` runs, or `None` when `proc` cannot be listed.
fn mihomo_running(proc: &Path) -> Option<bool> {
    mihomo_pid(proc).map(|pid| pid.is_some())
}

/// The pid of a process named exactly `mihomo`, or `None` when `proc` cannot be listed.
/// A process that exits mid-scan has no `comm` left to read and is skipped.
pub(super) fn mihomo_pid(proc: &Path) -> Option<Option<u32>> {
    let processes = fs::read_dir(proc).ok()?;
    Some(processes.flatten().find_map(|process| {
        let pid = process.file_name().to_str()?.parse().ok()?;
        fs::read(process.path().join("comm"))
            .is_ok_and(|comm| comm.strip_suffix(b"\n").unwrap_or(&comm) == b"mihomo")
            .then_some(pid)
    }))
}

fn memory(root: &Path) -> State {
    fs::read_to_string(root.join("proc/meminfo")).map_or(State::Unknown, |info| memory_state(&info))
}

fn memory_state(info: &str) -> State {
    let kib = |name| numeric_field(info, name)?.parse::<u64>().ok();
    let (Some(total), Some(available_kib)) = (kib("MemTotal:"), kib("MemAvailable:")) else {
        return State::Unknown;
    };
    if total == 0 || available_kib > total {
        return State::Unknown;
    }
    // Keep an active alert through the gap between the trigger and recovery thresholds.
    if available_kib <= total / 20 {
        State::Down(Issue::Memory {
            used_tenths: ((u128::from(total - available_kib) * 1_000) / u128::from(total)) as u16,
            available_kib,
        })
    } else if available_kib > total / 10 {
        State::Up(None)
    } else {
        State::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rusage_cpu_us() -> u64 {
        let total = |who| {
            let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
            // SAFETY: getrusage fills the zeroed struct it is given and only reads `who`.
            let usage = unsafe {
                libc::getrusage(who, usage.as_mut_ptr());
                usage.assume_init()
            };
            let micros = |time: libc::timeval| time.tv_sec as u64 * 1_000_000 + time.tv_usec as u64;
            micros(usage.ru_utime) + micros(usage.ru_stime)
        };
        total(libc::RUSAGE_SELF) + total(libc::RUSAGE_CHILDREN)
    }

    fn proc_fixture(name: &str, processes: &[(&str, Option<&str>)]) -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("wrt-status-{name}-{}-{stamp}", std::process::id()));
        fs::create_dir_all(root.join("var/run/wrt-proxy")).unwrap();
        fs::write(root.join("var/run/wrt-proxy/active"), "").unwrap();
        for (pid, comm) in processes {
            let directory = root.join("proc").join(pid);
            fs::create_dir_all(&directory).unwrap();
            if let Some(comm) = comm {
                fs::write(directory.join("comm"), format!("{comm}\n")).unwrap();
            }
        }
        root
    }

    #[test]
    fn proxy_is_down_when_no_process_is_named_mihomo() {
        let root = proc_fixture("down", &[("7", Some("mihomo-alpha")), ("8", Some("sh"))]);

        assert_eq!(mihomo_running(&root.join("proc")), Some(false));
        assert!(matches!(
            proxy(&root),
            State::Down(Issue::Service("Mihomo 已退出"))
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn proxy_skips_processes_that_vanish_while_scanning() {
        let root = proc_fixture(
            "vanish",
            &[("7", None), ("self", None), ("9", Some("mihomo"))],
        );

        assert_eq!(mihomo_running(&root.join("proc")), Some(true));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn alerts_start_with_the_configured_device_name() {
        let root = proc_fixture("device-name", &[]);
        let connected = Event::Connected(1_800_000_000);
        assert!(
            connected
                .text(&root, "内网 VPN", false)
                .starts_with("路由器 · 内网 VPN 连接成功")
        );
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::write(root.join("etc/wrt-proxy-device-name"), "书房\n").unwrap();
        assert!(
            connected
                .text(&root, "内网 VPN", false)
                .starts_with("书房 · 内网 VPN 连接成功")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn vpn_without_a_client_is_paused_and_never_alerts() {
        let root = proc_fixture("no-vpn-client", &[]);

        assert!(matches!(vpn(&root, true), State::Paused));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn proxy_is_unknown_when_proc_is_unreadable() {
        let root = proc_fixture("unreadable", &[]);

        assert_eq!(mihomo_running(&root.join("proc")), None);
        assert!(matches!(proxy(&root), State::Unknown));
        fs::remove_dir_all(root).unwrap();
    }

    /// Cost of one hour of proxy samples (240 at the 15 s interval). WRT_PROXY_BENCH_ROOT names a
    /// prepared root; otherwise <temp>/wrt-status-bench is built with pidof and nft stubs that
    /// count their runs, which take effect with <temp>/wrt-status-bench/bin first in PATH.
    #[test]
    #[ignore]
    fn status_sample_cost() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::var_os("WRT_PROXY_BENCH_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                let root = std::env::temp_dir().join("wrt-status-bench");
                for directory in ["var/run/wrt-proxy", "proc/4242", "bin"] {
                    fs::create_dir_all(root.join(directory)).unwrap();
                }
                fs::write(root.join("var/run/wrt-proxy/active"), "").unwrap();
                fs::write(root.join("proc/4242/comm"), "mihomo\n").unwrap();
                let children = root.join("children");
                let _ = fs::remove_file(&children);
                for (name, body) in [
                    ("pidof", "test \"$1\" = mihomo"),
                    ("nft", "echo 'meta l4proto tcp tproxy to :7893 accept'"),
                ] {
                    let script = format!("#!/bin/sh\necho >> '{}'\n{body}\n", children.display());
                    fs::write(root.join("bin").join(name), script).unwrap();
                    fs::set_permissions(
                        root.join("bin").join(name),
                        fs::Permissions::from_mode(0o700),
                    )
                    .unwrap();
                }
                root
            });
        let (cpu, started) = (rusage_cpu_us(), Instant::now());
        let up = (0..240)
            .filter(|_| matches!(proxy(&root), State::Up(_)))
            .count();
        let children = fs::read_to_string(root.join("children"))
            .map_or_else(|_| "n/a".into(), |text| text.lines().count().to_string());
        println!(
            "samples=240 up={up} elapsed_ms={} cpu_ms={} children={children}",
            started.elapsed().as_millis(),
            (rusage_cpu_us() - cpu) / 1_000
        );
    }

    fn tick(service: &mut Service, start: Instant, state: State, step: u32) {
        service.update(
            state,
            start + step * INTERVAL,
            1_800_000_000 + u64::from(step) * INTERVAL.as_secs(),
        );
    }

    #[test]
    fn memory_pressure_requires_two_high_readings_and_recovers_below_ninety_percent() {
        let start = Instant::now();
        let mut service = Service {
            armed: true,
            ..Service::default()
        };
        let memory = |available| {
            memory_state(&format!(
                "MemTotal: 100000 kB\nMemAvailable: {available} kB\n"
            ))
        };
        assert!(matches!(
            memory_state("MemTotal: 100000 kB"),
            State::Unknown
        ));
        assert!(matches!(
            memory_state("MemTotal: 0 kB\nMemAvailable: 0 kB"),
            State::Unknown
        ));
        assert!(matches!(memory(100001), State::Unknown));
        for (step, available) in [(0, 5000), (1, 5001), (2, 5000)] {
            tick(&mut service, start, memory(available), step);
            assert!(service.next_alert(Path::new("/"), "内存").is_none());
        }
        tick(&mut service, start, memory(2500), 3);
        let notice = service.next_alert(Path::new("/"), "内存").unwrap();
        assert!(notice.contains("内存告警"));
        assert!(notice.contains("95.0%，可用 5000 KiB"));
        service.acknowledge();
        for (step, available) in [(4, 2500), (5, 10000)] {
            tick(&mut service, start, memory(available), step);
            assert!(service.next_alert(Path::new("/"), "内存").is_none());
        }
        tick(&mut service, start, memory(10001), 6);
        let recovery = service.next_alert(Path::new("/"), "内存").unwrap();
        assert!(recovery.contains("恢复到 90% 以下"));
        assert!(recovery.contains("高占用持续 60 秒"));
        service.acknowledge();
        tick(&mut service, start, memory(10001), 7);
        assert!(service.next_alert(Path::new("/"), "内存").is_none());
    }

    #[test]
    fn capture_tracks_first_failure_without_raising_or_repeating_alerts() {
        let mut service = Service {
            armed: true,
            ..Service::default()
        };
        let down = State::Down(Issue::Service("probe"));
        let mut sample = |state, at| {
            let candidate = service.candidate;
            service.update(state, Instant::now(), at);
            let event = service.capture_event(candidate, state, at);
            let notified = service.history.take().is_some();
            (event, notified)
        };
        assert_eq!(sample(down, 100), (Some((100, "first")), false));
        assert_eq!(
            sample(State::Up(None), 190),
            (Some((100, "transient")), false)
        );
        assert_eq!(sample(down, 280), (Some((280, "first")), false));
        assert_eq!(sample(down, 370), (Some((280, "confirmed")), true));
        assert_eq!(sample(down, 460), (None, false));
        assert_eq!(sample(State::Unknown, 550), (None, false));
        assert_eq!(
            sample(State::Up(None), 640),
            (Some((280, "recovered")), true)
        );
        assert_eq!(sample(State::Up(None), 730), (None, false));
        assert_eq!(sample(down, 740), (Some((740, "first")), false));
        assert_eq!(
            sample(State::Paused, 750),
            (Some((740, "unattributed")), false)
        );
        assert_eq!(
            sample(State::Paused, 760),
            (Some((760, "unattributed")), false)
        );
        assert_eq!(
            sample(State::Unknown, 820),
            (Some((820, "unattributed")), false)
        );
    }

    #[test]
    fn reports_a_new_vpn_connection_once_and_retains_outage_history() {
        let start = Instant::now();
        let mut service = Service {
            notify_connect: true,
            ..Service::default()
        };
        tick(&mut service, start, State::Up(None), 0);
        assert!(service.next_alert(Path::new("/"), "内网 VPN").is_none());

        let down = State::Down(Issue::Service("隧道未建立"));
        tick(&mut service, start, down, 1);
        tick(&mut service, start, down, 2);
        service.acknowledge();
        tick(&mut service, start, State::Up(None), 3);
        let recovery = service.next_alert(Path::new("/"), "内网 VPN").unwrap();
        assert!(recovery.contains("已恢复"));
        service.acknowledge();
        assert!(service.next_alert(Path::new("/"), "内网 VPN").is_none());

        tick(&mut service, start, State::Paused, 4);
        tick(&mut service, start, State::Starting, 5);
        assert!(service.next_alert(Path::new("/"), "内网 VPN").is_none());
        let first_connection = 1_800_000_100;
        tick(&mut service, start, State::Up(Some(first_connection)), 6);
        let notice = service.next_alert(Path::new("/"), "内网 VPN").unwrap();
        assert!(notice.contains("内网 VPN 连接成功"));
        assert!(notice.contains(&format_time(Path::new("/"), first_connection)));
        service.acknowledge();
        tick(&mut service, start, State::Up(Some(first_connection)), 7);
        assert!(service.next_alert(Path::new("/"), "内网 VPN").is_none());
        assert_eq!(
            service
                .last
                .unwrap()
                .text(Path::new("/"), "内网 VPN", false),
            recovery
        );

        let next_connection = first_connection + 10;
        tick(&mut service, start, State::Up(Some(next_connection)), 8);
        assert!(
            service
                .next_alert(Path::new("/"), "内网 VPN")
                .unwrap()
                .contains(&format_time(Path::new("/"), next_connection))
        );
        service.acknowledge();
        tick(&mut service, start, State::Up(Some(next_connection)), 9);
        assert!(service.next_alert(Path::new("/"), "内网 VPN").is_none());

        let mut proxy = Service::default();
        tick(&mut proxy, start, State::Paused, 0);
        tick(&mut proxy, start, State::Up(None), 1);
        assert!(proxy.next_alert(Path::new("/"), "分流").is_none());
    }

    #[test]
    fn reports_a_confirmed_outage_once_then_its_duration_and_ignores_manual_stop() {
        let start = Instant::now();
        let down = State::Down(Issue::Service("隧道未建立"));
        let mut service = Service::default();
        tick(&mut service, start, down, 0);
        assert!(service.next_alert(Path::new("/"), "内网 VPN").is_none());
        tick(&mut service, start, State::Up(None), 1);
        tick(&mut service, start, down, 2);
        tick(&mut service, start, State::Unknown, 3);
        tick(&mut service, start, down, 4);
        assert!(service.next_alert(Path::new("/"), "内网 VPN").is_none());
        tick(&mut service, start, down, 5);
        assert!(
            service
                .next_alert(Path::new("/"), "内网 VPN")
                .unwrap()
                .contains("内网 VPN中断")
        );
        service.acknowledge();
        tick(&mut service, start, down, 6);
        assert!(service.next_alert(Path::new("/"), "内网 VPN").is_none());
        tick(&mut service, start, State::Up(None), 7);
        let notice = service.next_alert(Path::new("/"), "内网 VPN").unwrap();
        assert!(notice.contains("中断 45 秒"));
        assert!(!notice.contains("补报"));
        service.acknowledge();
        tick(&mut service, start, State::Paused, 8);
        tick(&mut service, start, down, 9);
        tick(&mut service, start, down, 10);
        assert!(service.next_alert(Path::new("/"), "内网 VPN").is_none());
    }

    #[test]
    fn pausing_a_probe_preserves_undelivered_alerts_and_allows_recovery_replay() {
        let start = Instant::now();
        let down = State::Down(Issue::Service("出口不可达"));
        let mut service = Service::default();
        tick(&mut service, start, State::Up(None), 0);
        tick(&mut service, start, down, 1);
        tick(&mut service, start, down, 2);
        let pending = service.next_alert(Path::new("/"), "分流出口").unwrap();
        assert!(pending.contains("出口不可达"));
        tick(&mut service, start, State::Paused, 3);
        tick(&mut service, start, State::Paused, 4);
        assert_eq!(
            service.next_alert(Path::new("/"), "分流出口").unwrap(),
            pending
        );
        tick(&mut service, start, State::Up(None), 5);
        let replay = service.next_alert(Path::new("/"), "分流出口").unwrap();
        assert!(replay.contains("补报"));
        assert!(replay.contains("中断 60 秒"));
        service.acknowledge();
        assert!(service.next_alert(Path::new("/"), "分流出口").is_none());
    }

    #[test]
    fn coalesces_unsent_outages_and_bounds_the_number_of_retained_alerts() {
        let start = Instant::now();
        let down = State::Down(Issue::Service("隧道未建立"));
        let mut service = Service::default();
        tick(&mut service, start, State::Up(None), 0);
        for step in [1, 4, 7] {
            tick(&mut service, start, down, step);
            tick(&mut service, start, down, step + 1);
            tick(&mut service, start, State::Up(None), step + 2);
        }
        let oldest = service.next_alert(Path::new("/"), "内网 VPN").unwrap();
        for part in ["补报", "中断 30 秒", "掉线时间", "恢复时间", "另有 1 条"] {
            assert!(oldest.contains(part), "{oldest}");
        }
        service.acknowledge();
        let newest = service.next_alert(Path::new("/"), "内网 VPN").unwrap();
        assert!(newest.contains("补报"));
        assert!(!newest.contains("另有"));
        service.acknowledge();
        assert!(service.next_alert(Path::new("/"), "内网 VPN").is_none());
    }

    #[test]
    fn restarted_daemon_does_not_resend_an_expiry_reminder_it_already_sent() {
        let stamp = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("wrt-wecom-renotify-{stamp}"));
        let store = root.join("etc/mihomo/subscriptions");
        fs::create_dir_all(&store).unwrap();
        fs::create_dir_all(root.join("var/run")).unwrap();
        let url = "https://sub.example.invalid/fixture";
        fs::write(
            root.join("etc/mihomo/config.json"),
            format!(r#"{{"proxy-providers":{{"primary":{{"type":"http","url":"{url}"}}}}}}"#),
        )
        .unwrap();
        fs::write(store.join("active"), "夜煞云 ready\n").unwrap();
        let key = crate::core::lower_hex(&Sha256::digest(url.as_bytes()));
        let stats = |sampled: u64, expiry: u64| {
            fs::write(
                store.join(format!(".info-{key}")),
                format!("router {sampled} 1 1 100 {expiry}\n"),
            )
            .unwrap();
        };
        let current = now();
        // Incident shape: stats sampled ~4 days ago say the plan ends in ~12 hours.
        stats(current - 4 * 86_400, current + 12 * 3_600);
        let subscription_notice = |monitor: &mut Monitor<'_>| {
            assert!(monitor.sample());
            monitor
                .next_delivery()
                .filter(|delivery| delivery.service == SERVICES.len())
        };

        let mut before_restart = Monitor::new(&root);
        let sent = subscription_notice(&mut before_restart).expect("first run reminds once");
        assert!(sent.text.contains("订阅将在 3 天内到期"), "{}", sent.text);
        before_restart.delivered(&sent);
        drop(before_restart);

        let mut restarted = Monitor::new(&root);
        let resent = subscription_notice(&mut restarted);

        // A real change after the restart is still announced.
        stats(current - 4 * 86_400, current + 2 * 86_400);
        let changed = subscription_notice(&mut Monitor::new(&root));
        fs::remove_dir_all(&root).unwrap();
        assert!(
            resent.is_none(),
            "restart re-sent: {}",
            resent.map(|d| d.text).unwrap_or_default()
        );
        assert!(changed.is_some_and(|d| d.text.contains("订阅将在 3 天内到期")));
    }
}
