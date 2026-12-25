use std::io::Read;
use std::path::Path;
use std::thread::{self, JoinHandle};

use serde_json::Value;

use super::capture::{Check, probes};
use super::health;
use crate::core::router::Lock;
use crate::core::routing::{self, Ticket};

const ROUND_LOCK: &str = "var/run/wrt-proxy-routing-round.lock";
const ROUND_AT: &str = "var/run/wrt-proxy-routing-round.at";
const WECOM_LOCK: &str = "var/run/wrt-proxy-wecom.lock";
const INTERVAL: u64 = 90;

pub(in crate::core) struct Round {
    _lock: Lock,
    ticket: Ticket,
}

// The timestamp and lock are shared by the WeCom daemon and usage, including across restarts.
// Keep the lock until the initial observation, follow-up and potential failover all finish.
fn reserve(root: &Path, at: u64) -> Option<Lock> {
    let lock = Lock::exclusive(&root.join(ROUND_LOCK), true).ok()?;
    let path = root.join(ROUND_AT);
    match super::private_file(&path) {
        Ok(file) => {
            let mut text = String::new();
            file.take(32).read_to_string(&mut text).ok()?;
            let previous = text.trim().parse::<u64>().ok()?;
            if at
                .checked_sub(previous)
                .is_none_or(|elapsed| elapsed < INTERVAL)
            {
                return None;
            }
        }
        Err(_) if matches!(path.try_exists(), Err(_) | Ok(true)) => return None,
        Err(_) => {}
    }
    super::replace(&path, format!("{at}\n").as_bytes(), 0o600).ok()?;
    Some(lock)
}

pub(in crate::core) fn start(root: &Path) -> Option<Round> {
    if !routing::enabled(root) {
        return None;
    }
    let lock = reserve(root, super::now())?;
    Some(Round {
        _lock: lock,
        ticket: routing::begin(root)?,
    })
}

fn wecom_idle(root: &Path) -> bool {
    Lock::exclusive(&root.join(WECOM_LOCK), true).is_ok()
}

fn network_failure(check: &Value) -> bool {
    if !check["status"].is_null()
        || check["tunnel_status"]
            .as_u64()
            .is_some_and(|status| !(200..300).contains(&status))
    {
        return false;
    }
    match check["phase"].as_str() {
        Some("timeout") => check["curl_exit"] == 28,
        Some("proxy_connect" | "tcp" | "tls") => {
            matches!(check["curl_exit"].as_i64(), Some(7 | 28 | 52 | 55 | 56))
        }
        _ => false,
    }
}

fn eligible(proxy: &Check, direct: Option<&Check>, checks: &Value) -> bool {
    proxy.network_failure()
        && direct.is_some_and(|check| check.passed(false) == Some(true))
        && checks["baidu_direct"]["status"]
            .as_u64()
            .is_some_and(|code| (200..400).contains(&code))
        && checks["baidu_direct"]["curl_exit"] == 0
        && ["gstatic", "cloudflare", "github"]
            .iter()
            .all(|name| network_failure(&checks[*name]))
}

impl Round {
    pub(super) fn finish(self, root: &Path, proxy: &Check, direct: Option<&Check>, checks: &Value) {
        if eligible(proxy, direct, checks) {
            routing::failover(root, self.ticket, || {
                health::https(root, true) == Some(true)
            });
        }
    }
}

// The usage daemon takes over only while WeCom is not running. The same round lock
// keeps simultaneous startup and handoff from making a second decision.
pub(in crate::core) fn usage_worker(root: &Path) -> Option<JoinHandle<()>> {
    if !routing::enabled(root)
        || !root.join("var/run/wrt-proxy/active").is_file()
        || !wecom_idle(root)
    {
        return None;
    }
    let lock = reserve(root, super::now())?;
    let root = root.to_path_buf();
    thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(move || {
            if let Some(ticket) = routing::begin(&root) {
                usage_round(
                    &root,
                    Round {
                        _lock: lock,
                        ticket,
                    },
                );
            }
        })
        .ok()
}

fn usage_round(root: &Path, round: Round) {
    let mut proxy = None;
    let mut direct = None;
    let exit = health::proxy_exit(|proxied| {
        let check = health::measure(root, proxied);
        let passed = check.passed(proxied);
        if proxied {
            proxy = Some(check);
        } else {
            direct = Some(check);
        }
        passed
    });
    if exit != Some(false) {
        return;
    }
    let checks = probes::collect();
    if let Some(proxy) = &proxy {
        round.finish(root, proxy, direct.as_ref(), &checks);
    }
}

#[cfg(test)]
mod tests;
