use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::capture::{Check, Trace};
use super::{CERTS, format_time, routing_monitor};
use crate::core::http;
use crate::core::services::vpn_intranet_health;
use crate::core::subscription::UsageAlert;
use crate::core::tls_pipe::{self, Trust};

const PROBE_INTERVAL: Duration = Duration::from_secs(90);
const SOON_SECONDS: u64 = 3 * 24 * 3_600;
const USAGE_MAX_AGE: u64 = 24 * 3_600;
const NOTIFIED: &str = "etc/wrt-proxy-wecom-subscription-notified";

pub(super) struct Network {
    next: Instant,
    worker: Option<JoinHandle<Sample>>,
}

pub(super) struct Sample {
    pub(super) states: [Option<bool>; 2],
    pub(super) trace: Option<Trace>,
}

impl Network {
    pub(super) fn new() -> Self {
        Self {
            next: Instant::now() + PROBE_INTERVAL,
            worker: None,
        }
    }

    pub(super) fn sample(
        &mut self,
        root: &Path,
        at: Instant,
        proxy: bool,
        vpn: bool,
        first: bool,
    ) -> Option<Sample> {
        let result = if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.is_finished())
        {
            self.worker.take().and_then(|worker| worker.join().ok())
        } else {
            None
        };
        if at >= self.next && self.worker.is_none() {
            self.next = at + PROBE_INTERVAL;
            if proxy || vpn {
                let root = root.to_path_buf();
                self.worker = thread::Builder::new()
                    .stack_size(256 * 1024)
                    .spawn(move || {
                        let mut trace = None;
                        let mut round = if proxy {
                            routing_monitor::start(&root)
                        } else {
                            None
                        };
                        let exit = if proxy {
                            proxy_exit(|proxied| {
                                let check = measure(&root, proxied);
                                let passed = check.passed(proxied);
                                if proxied {
                                    trace = Some(Trace::new(&root, check, first, round.take()));
                                } else if let Some(trace) = &mut trace {
                                    trace.direct = Some(check);
                                }
                                passed
                            })
                        } else {
                            None
                        };
                        let intranet = if vpn { vpn_intranet_health() } else { None };
                        Sample {
                            states: [exit, intranet],
                            trace,
                        }
                    })
                    .ok();
            }
        }
        result
    }
}

pub(super) fn proxy_exit(mut check: impl FnMut(bool) -> Option<bool>) -> Option<bool> {
    if check(true)? {
        Some(true)
    } else {
        check(false)?.then_some(false)
    }
}

pub(super) fn https(root: &Path, proxy: bool) -> Option<bool> {
    measure(root, proxy).passed(proxy)
}

pub(super) fn measure(root: &Path, proxy: bool) -> Check {
    let certs = root.join(CERTS);
    if !certs.is_file() {
        return Check::new(Err(std::io::ErrorKind::NotFound.into()), 0);
    }
    let started = Instant::now();
    let (origin, path, tunnel) = if proxy {
        (
            ("www.gstatic.com", "www.gstatic.com:443"),
            "/generate_204",
            Some("127.0.0.1:7890"),
        )
    } else {
        (("www.baidu.com", "www.baidu.com:443"), "/", None)
    };
    let result = tls_pipe::get(
        &Trust::system(&certs),
        origin,
        path,
        tunnel,
        &AtomicBool::new(false),
        Duration::from_secs(4),
        http::status,
    );
    Check::new(result, started.elapsed().as_millis() as u64)
}

#[derive(Default)]
pub(super) struct Subscription {
    profiles: VecDeque<Notified>,
    pending: VecDeque<String>,
    last_notice: Option<String>,
}

struct Notified {
    key: String,
    expiry: Option<u64>,
    expiry_level: u8,
    volume_level: u8,
}

impl Notified {
    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.split(' ');
        let key = fields.next()?.to_owned();
        let expiry = match fields.next()? {
            "-" => None,
            value => Some(value.parse().ok()?),
        };
        let expiry_level = fields.next()?.parse().ok()?;
        let volume_level = fields.next()?.parse().ok()?;
        fields.next().is_none().then_some(Self {
            key,
            expiry,
            expiry_level,
            volume_level,
        })
    }
}

fn encode(profiles: &VecDeque<Notified>) -> String {
    profiles
        .iter()
        .map(|entry| {
            let expiry = entry.expiry.map_or("-".into(), |at| at.to_string());
            format!(
                "{} {expiry} {} {}\n",
                entry.key, entry.expiry_level, entry.volume_level
            )
        })
        .collect()
}

impl Subscription {
    pub(super) fn load(root: &Path) -> Self {
        let profiles = std::fs::read_to_string(root.join(NOTIFIED))
            .unwrap_or_default()
            .lines()
            .filter_map(Notified::parse)
            .take(8)
            .collect();
        Self {
            profiles,
            ..Self::default()
        }
    }

    pub(super) fn observe(&mut self, root: &Path, usage: UsageAlert, now: u64) {
        let before = encode(&self.profiles);
        let mut seen = self
            .profiles
            .iter()
            .position(|entry| entry.key == usage.key)
            .and_then(|index| self.profiles.remove(index))
            .unwrap_or(Notified {
                key: usage.key,
                expiry: usage.expiry,
                expiry_level: 0,
                volume_level: 0,
            });
        if seen.expiry != usage.expiry {
            seen.expiry = usage.expiry;
            seen.expiry_level = 0;
        }
        let mut issues = Vec::new();
        if let Some(expiry) = usage.expiry {
            let level = if now >= expiry {
                2
            } else {
                u8::from(expiry - now <= SOON_SECONDS)
            };
            if level > seen.expiry_level {
                let reason = if level == 2 {
                    "订阅已到期"
                } else {
                    "订阅将在 3 天内到期"
                };
                issues.push(format!("{reason} · {}", format_time(root, expiry)));
            }
            seen.expiry_level = level;
        }
        if let Some((used, capacity)) = usage.amounts
            && (1..=now).contains(&usage.sampled)
            && now - usage.sampled <= USAGE_MAX_AGE
        {
            let percentage = u128::from(used) * 100 / u128::from(capacity);
            let level = if percentage >= 100 {
                2
            } else {
                u8::from(percentage >= 90)
            };
            if level > seen.volume_level {
                let reason = if level == 2 {
                    "流量已用完"
                } else {
                    "流量已使用至少 90%"
                };
                issues.push(format!(
                    "{reason} · 剩余 {} MiB",
                    capacity.saturating_sub(used) / 1_048_576
                ));
            }
            seen.volume_level = level;
        }
        if self.profiles.len() == 8 {
            self.profiles.pop_front();
        }
        self.profiles.push_back(seen);
        let after = encode(&self.profiles);
        if after != before {
            let _ = super::replace(&root.join(NOTIFIED), after.as_bytes(), 0o600);
        }
        if !issues.is_empty() {
            if self.pending.len() == 2 {
                self.pending.pop_front();
            }
            let content = format!(
                "{} · 当前订阅 {}\n{}\n统计时间 {}",
                super::device_name(root),
                usage.name,
                issues.join("\n"),
                format_time(root, usage.sampled)
            );
            self.last_notice = Some(content.clone());
            self.pending.push_back(content);
        }
    }

    pub(super) fn next(&self) -> Option<String> {
        self.pending.front().cloned()
    }

    pub(super) fn take_notice(&mut self) -> Option<String> {
        self.last_notice.take()
    }

    pub(super) fn acknowledge(&mut self) {
        self.pending.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, process::Command};

    #[test]
    fn network_worker_uses_bounded_proxy_and_vpn_probes() {
        let root = std::env::temp_dir().join(format!("wrt-wecom-network-{}", std::process::id()));
        fs::create_dir_all(root.join("etc/ssl/certs")).unwrap();
        fs::write(root.join(CERTS), b"fixture").unwrap();
        let programs = [
            (
                "openssl",
                r#"#!/bin/sh
IFS= read -r request
case "$*" in
  *"-verify_hostname www.gstatic.com"*"-proxy 127.0.0.1:7890"*)
    case "$request" in "GET /generate_204 HTTP/1.1"*) printf 'HTTP/1.1 503 Unavailable\r\n';; *) exit 1;; esac;;
  *"-verify_hostname www.baidu.com"*"-no_ign_eof"*)
    case "$request" in "GET / HTTP/1.1"*) printf 'HTTP/1.1 200 OK\r\n';; *) exit 1;; esac;;
  *) exit 1;;
esac
"#,
            ),
            (
                "ubus",
                r#"#!/bin/sh
[ "$*" = '-t 8 call l2tp-ipsec-client status {}' ] || exit 1
IFS= read -r state < "$WRT_PROXY_WECOM_HEALTH_FIXTURE/state" || exit 1
printf '%s\n' "$state"
"#,
            ),
        ];
        for (name, content) in programs {
            let path = root.join(name);
            fs::write(&path, content).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let result = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "core::wecom::health::tests::fixture_worker"])
            .env("PATH", &root)
            .env("WRT_PROXY_WECOM_HEALTH_FIXTURE", &root)
            .output();
        fs::remove_dir_all(&root).unwrap();
        let result = result.unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
    }

    #[test]
    fn fixture_worker() {
        let Some(root) = std::env::var_os("WRT_PROXY_WECOM_HEALTH_FIXTURE") else {
            return;
        };
        let root = PathBuf::from(root);
        let state = root.join("state");
        for (json, reachable) in [
            (r#"{"phase":"connected","reachable":"yes"}"#, Some(true)),
            (
                r#"{"phase":"connected","reachable":"no_route"}"#,
                Some(false),
            ),
            (r#"{"phase":"connected","reachable":"unknown"}"#, None),
            (r#"{"phase":"disconnected","reachable":"no"}"#, None),
        ] {
            fs::write(&state, format!("{json}\n")).unwrap();
            assert_eq!(vpn_intranet_health(), reachable);
        }
        fs::write(&state, "{\"phase\":\"connected\",\"reachable\":\"yes\"}\n").unwrap();
        let mut network = Network::new();
        let scheduled = Instant::now() + PROBE_INTERVAL + Duration::from_secs(1);
        assert!(
            network
                .sample(&root, scheduled, true, true, false)
                .is_none()
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(result) = network.sample(&root, scheduled, true, true, false) {
                assert_eq!(result.states, [Some(false), Some(true)]);
                let trace = result.trace.unwrap();
                assert_eq!(trace.proxy.value()["status"], 503);
                assert_eq!(trace.direct.unwrap().value()["status"], 200);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "mock connectivity check timed out"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn attributes_an_exit_failure_only_when_wan_can_reach_the_web() {
        assert_eq!(
            proxy_exit(|proxied| {
                assert!(proxied, "a healthy proxy needs no direct probe");
                Some(true)
            }),
            Some(true)
        );
        assert_eq!(proxy_exit(|proxied| Some(!proxied)), Some(false));
        assert_eq!(proxy_exit(|_| Some(false)), None);
        assert_eq!(proxy_exit(|_| None), None);
    }

    #[test]
    fn subscription_reminds_on_threshold_changes_and_skips_stale_quota() {
        let root = std::env::temp_dir().join(format!(
            "wrt-wecom-reminders-{}-{:?}",
            std::process::id(),
            Instant::now()
        ));
        std::fs::create_dir_all(root.join("etc")).unwrap();
        let root = root.as_path();
        let mut alerts = Subscription::default();
        let now = 1_900_000_000;
        let expiry = now + 100;
        let usage = |sampled, traffic, expiry| UsageAlert {
            key: "fixture".into(),
            name: "备用".into(),
            sampled,
            expiry: Some(expiry),
            amounts: Some((traffic, 100)),
        };
        alerts.observe(root, usage(now - USAGE_MAX_AGE - 1, 100, expiry), now);
        let first = alerts.next().unwrap();
        assert!(first.contains("将在 3 天内到期"));
        assert!(!first.contains("流量已用完"));
        alerts.acknowledge();
        alerts.observe(root, usage(now, 90, expiry), now);
        assert!(alerts.next().unwrap().contains("流量已使用至少 90%"));
        alerts.acknowledge();
        alerts.observe(root, usage(now, 99, expiry), now);
        assert!(alerts.next().is_none());
        alerts.observe(root, usage(now + 100, 100, expiry), now + 100);
        let threshold = alerts.next().unwrap();
        assert!(threshold.contains("订阅已到期") && threshold.contains("流量已用完"));
        alerts.acknowledge();
        alerts.observe(root, usage(now + 101, 101, expiry), now + 101);
        assert!(alerts.next().is_none());
        let renewal = expiry + SOON_SECONDS + 86_400;
        alerts.observe(root, usage(now + 101, 1, renewal), now + 101);
        assert!(alerts.next().is_none());
        alerts.observe(root, usage(now + 102, 90, renewal), now + 102);
        assert!(alerts.next().unwrap().contains("流量已使用至少 90%"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
