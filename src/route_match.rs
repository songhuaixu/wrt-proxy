use std::fmt;
use std::net::IpAddr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub(crate) const MAX_TARGET_BYTES: usize = 254;
pub(crate) const MAX_ROUTE_HOPS: usize = 16;
pub(crate) const WATCH_DURATION: Duration = Duration::from_secs(5);
pub(crate) const INVALID_TARGET: &str = "请输入有效的域名、IPv4 或 IPv6。";

#[derive(Clone, Eq, PartialEq)]
pub(crate) enum Target {
    Host(String),
    Ip(IpAddr),
}

impl Target {
    pub(crate) fn parse(text: &str) -> Result<Self, &'static str> {
        if text.len() > MAX_TARGET_BYTES || text.chars().any(char::is_control) {
            return Err(INVALID_TARGET);
        }
        let text = text.trim();
        if let Ok(ip) = text.parse::<IpAddr>() {
            return Ok(Self::Ip(ip.to_canonical()));
        }
        let host = without_root_dot(text);
        if host.len() > 253 || !host.split('.').all(valid_label) {
            return Err(INVALID_TARGET);
        }
        Ok(Self::Host(host.to_ascii_lowercase()))
    }

    pub(crate) fn matches(&self, host: &str, destination_ip: &str) -> bool {
        match self {
            Self::Host(target) => target.eq_ignore_ascii_case(without_root_dot(host)),
            Self::Ip(target) => destination_ip
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.to_canonical() == *target),
        }
    }
}

fn without_root_dot(host: &str) -> &str {
    host.strip_suffix('.').unwrap_or(host)
}

fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl fmt::Display for Target {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host(host) => formatter.write_str(host),
            Self::Ip(ip) => ip.fmt(formatter),
        }
    }
}

impl fmt::Debug for Target {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Target(…)")
    }
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct RouteReport {
    pub total: usize,
    pub omitted: usize,
    pub routes: Vec<Route>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Route {
    pub count: usize,
    pub rule: String,
    pub payload: String,
    pub chain: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_key: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct RuleSource {
    pub matches: usize,
    pub index: Option<u32>,
    pub policy: Option<String>,
    pub disabled: bool,
}

impl Route {
    pub(crate) fn exit(&self) -> Option<&str> {
        self.chain.last().map(String::as_str)
    }
}
