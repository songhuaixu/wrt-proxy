use std::ffi::OsString;

pub(crate) mod cli;
mod dashboard;
mod diagnostic;
mod http;
mod monitor;
mod network;
mod nodes;
mod notifications;
pub(crate) mod outcome;
mod overview;
mod router;
mod routing;
mod services;
pub(crate) use services::VPN_MISSING;
mod setup;
mod subscription;
pub(crate) mod time;
mod tls_pipe;
mod usage;
mod vpn_socks;
mod wecom;

fn lower_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        encoded.push(char::from(DIGITS[usize::from(byte >> 4)]));
        encoded.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    encoded
}

/// Parses a router domain command's arguments (after the router root) without running it.
fn parse(domain: &str, args: &[&str]) -> Result<(), String> {
    fn checked<T, E: Into<String>>(result: Result<T, E>) -> Result<(), String> {
        result.map(|_| ()).map_err(Into::into)
    }
    let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
    match domain {
        "router-network" => checked(network::lifecycle::parse(&os_args)),
        "router-diagnostic" => checked(diagnostic::parse(&os_args)),
        "router-nodes" => checked(nodes::parse(&os_args)),
        "router-monitor" => checked(monitor::parse(&os_args)),
        "router-services" => checked(services::parse(&os_args)),
        "router-subscription" => checked(subscription::parse(args)),
        "router-vpn-socks" => checked(vpn_socks::parse(&os_args)),
        "router-usage" => checked(usage::parse(&os_args)),
        _ => Err("不支持的 Rust 核心操作。".into()),
    }
}

pub(crate) fn run(args: &[OsString]) -> Result<(), String> {
    let Some(operation) = args.first().and_then(|value| value.to_str()) else {
        return Err("缺少 Rust 核心操作。".into());
    };
    match operation {
        "network-check" | "network-rules" | "network-runtime" => network::run(args),
        "router-network" => network::lifecycle::run(args),
        "router-diagnostic" => diagnostic::run(args),
        "router-nodes" => nodes::run(args),
        "router-monitor" => monitor::run(args),
        "router-services" => services::run(args),
        "router-vpn-socks" => vpn_socks::run(args),
        "router-usage" => usage::run(args),
        "overview" => overview::run(args),
        "router-subscription"
        | "subscription-check"
        | "subscription-filters"
        | "subscription-render"
        | "subscription-plan" => subscription::run(args),
        _ => Err("不支持的 Rust 核心操作。".into()),
    }
}
