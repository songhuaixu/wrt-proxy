use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::net::Ipv4Addr;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use super::nodes::{Controller, summary};

const USAGE: &str = "用法：wrt-proxy status|diagnose";
const OUTPUT_ERROR: &str = "无法输出网络诊断结果。";
const LOCAL_DNS: &str = "127.0.0.1";
const UPSTREAM_DNS: &str = "223.5.5.5";
const DNS_SERVER_KEY: &str = "dhcp.@dnsmasq[0].server";
const DNS_NORESOLV_KEY: &str = "dhcp.@dnsmasq[0].noresolv";
const NETWORK_KEYS: &[&str] = &[
    "network.lan.proto",
    "network.lan.device",
    "network.lan.ipaddr",
    "network.lan.netmask",
    "network.lan.gateway",
    "network.lan.dns",
    "network.wan.proto",
    "network.wan.device",
    "network.wan.ifname",
    "network.wan.peerdns",
    "network.wan.defaultroute",
    "network.wan.dns",
    "dhcp.lan.interface",
    "dhcp.lan.ignore",
];

pub(in crate::core) enum Operation {
    Status,
    Diagnose,
}

/// Parses the arguments after the router root.
pub(in crate::core) fn parse(args: &[OsString]) -> Result<Operation, &'static str> {
    match args {
        [action] if action == "status" => Ok(Operation::Status),
        [action] if action == "diagnose" => Ok(Operation::Diagnose),
        _ => Err(USAGE),
    }
}

pub(super) fn run(args: &[OsString]) -> Result<(), String> {
    let [_, root, rest @ ..] = args else {
        return Err(USAGE.into());
    };
    let root = Path::new(root);
    if !root.is_absolute() {
        return Err(USAGE.into());
    }

    let operation = parse(rest)?;
    let mut output = io::stdout().lock();
    match operation {
        Operation::Status => status(root, &mut output),
        Operation::Diagnose => diagnose(root, &mut output).map(|_| ()),
    }
}

fn status(root: &Path, output: &mut impl Write) -> Result<(), String> {
    let transparent_proxy = if root.join("var/run/wrt-proxy/active").is_file() {
        "active"
    } else {
        "disabled"
    };
    let mihomo = query("pidof", &["mihomo"]);
    writeln!(
        output,
        "TRANSPARENT_PROXY={transparent_proxy}\nMIHOMO_PID={mihomo}"
    )
    .map_err(|_| OUTPUT_ERROR)?;

    let memory =
        fs::read_to_string(root.join("proc/meminfo")).map_err(|_| "无法读取 /proc/meminfo。")?;
    let available = memory
        .lines()
        .find(|line| line.starts_with("MemAvailable:"))
        .ok_or("无法读取 MemAvailable。")?;
    writeln!(output, "{available}").map_err(|_| OUTPUT_ERROR)?;
    if super::services::vpn_installed(root) {
        show_command(
            output,
            "ubus",
            &["call", "l2tp-ipsec-client", "status", "{}"],
            true,
        )?;
    } else {
        writeln!(output, "VPN=not_installed").map_err(|_| OUTPUT_ERROR)?;
    }
    show_vpn_identity(root, &mihomo, output).map(|_| ())
}

pub(super) struct Diagnosis {
    pub(super) first_failed: Option<&'static str>,
    pub(super) proxy_core: &'static str,
    pub(super) checks: [(&'static str, Option<bool>); 5],
}

pub(super) fn diagnose(root: &Path, output: &mut impl Write) -> Result<Diagnosis, String> {
    section(output, "系统信息（只读）")?;
    show_command(output, "date", &[], true)?;
    show_command(output, "uptime", &[], true)?;
    show_file(root, "etc/openwrt_release", None, output)?;

    section(output, "接口地址与路由")?;
    show_command(output, "ip", &["-4", "address", "show"], true)?;
    show_command(output, "ip", &["-4", "route", "show"], true)?;
    writeln!(output, "-- policy rules --").map_err(|_| OUTPUT_ERROR)?;
    show_command(output, "ip", &["-4", "rule", "show"], true)?;
    writeln!(output, "-- proxy route table 19651 --").map_err(|_| OUTPUT_ERROR)?;
    show_command(
        output,
        "ip",
        &["-4", "route", "show", "table", "19651"],
        false,
    )?;
    writeln!(output, "-- nft table names --").map_err(|_| OUTPUT_ERROR)?;
    show_command(output, "nft", &["list", "tables"], false)?;

    section(output, "非敏感网络与 DNS 配置")?;
    for key in NETWORK_KEYS {
        writeln!(output, "{key}={}", uci(key)).map_err(|_| OUTPUT_ERROR)?;
    }
    let dns_server = uci(DNS_SERVER_KEY);
    let dns_noresolv = uci(DNS_NORESOLV_KEY);
    writeln!(
        output,
        "{DNS_SERVER_KEY}={dns_server}\n{DNS_NORESOLV_KEY}={dns_noresolv}"
    )
    .map_err(|_| OUTPUT_ERROR)?;
    writeln!(output, "-- /tmp/resolv.conf --").map_err(|_| OUTPUT_ERROR)?;
    show_file(root, "tmp/resolv.conf", None, output)?;
    writeln!(output, "-- automatic WAN resolvers --").map_err(|_| OUTPUT_ERROR)?;
    for file in ["tmp/resolv.conf.d/resolv.conf.auto", "tmp/resolv.conf.auto"] {
        show_file(root, file, Some(&format!("/{file}")), output)?;
    }
    let dnsmasq = query("pidof", &["dnsmasq"]);
    let mihomo = query("pidof", &["mihomo"]);
    writeln!(output, "DNSMASQ_PID={dnsmasq}\nMIHOMO_PID={mihomo}").map_err(|_| OUTPUT_ERROR)?;
    let controller_ready = show_vpn_identity(root, &mihomo, output)?;
    let proxy_core = if !root.join("var/run/wrt-proxy/active").is_file() {
        "DISABLED"
    } else if mihomo.is_empty() {
        "STOPPED"
    } else if !controller_ready {
        "UNREACHABLE"
    } else {
        "READY"
    };
    writeln!(output, "PROXY_CORE={proxy_core}").map_err(|_| OUTPUT_ERROR)?;
    let dns_stale = mihomo.is_empty()
        && dns_server
            .split_ascii_whitespace()
            .any(|server| server == "127.0.0.1#1054");
    let dns_stale_value = if dns_stale { "YES" } else { "NO" };
    writeln!(output, "DNS_STALE={dns_stale_value}").map_err(|_| OUTPUT_ERROR)?;
    if dns_stale {
        writeln!(
            output,
            "发现 DNS 指向 127.0.0.1#1054，但 Mihomo 未运行。先保留现场，不要重启或恢复出厂。"
        )
        .map_err(|_| OUTPUT_ERROR)?;
    }

    section(output, "路由器自身连通性")?;
    let probes = connectivity(output)?;
    section(output, "诊断结论")?;
    let first_failed = match proxy_core {
        "STOPPED" => Some("Mihomo 进程"),
        "UNREACHABLE" => Some("代理控制接口"),
        _ if dns_stale => Some("本机 DNS 转发"),
        _ => probes.first_failed(),
    };
    if let Some(item) = first_failed {
        writeln!(output, "FIRST_FAILED={item}").map_err(|_| OUTPUT_ERROR)?;
    }
    let (code, conclusion) = probes.conclusion();
    writeln!(output, "DIAGNOSIS={code}\n{conclusion}").map_err(|_| OUTPUT_ERROR)?;
    Ok(Diagnosis {
        first_failed,
        proxy_core,
        checks: [
            ("WAN 网关", probes.gateway_ok),
            ("公网 IPv4", Some(probes.public_ipv4)),
            ("本机 DNS", Some(probes.local_dns)),
            ("上游 DNS", Some(probes.direct_dns)),
            ("直连 HTTPS", Some(probes.https_ok)),
        ],
    })
}

fn show_vpn_identity(root: &Path, mihomo: &str, output: &mut impl Write) -> Result<bool, String> {
    writeln!(
        output,
        "\n=== 代理配置摘要（不含 URL、凭据或节点连接信息） ==="
    )
    .map_err(|_| OUTPUT_ERROR)?;
    let config = root.join("etc/mihomo/config.json");
    let unavailable =
        if summary::run(&config, summary::Query::Config { dns: true }, output).is_err() {
            "VPN_CONFIG=无法读取脱敏配置"
        } else if mihomo.is_empty() {
            "CURRENT_NODE=代理未运行，控制 API 不可用"
        } else if Controller::from_config(&config).is_err() {
            "CURRENT_NODE=未配置控制 API"
        } else if summary::run(&config, summary::Query::Selections(None), output).is_err() {
            "CURRENT_NODE=控制 API 读取失败"
        } else {
            return Ok(true);
        };
    writeln!(output, "{unavailable}").map_err(|_| OUTPUT_ERROR)?;
    Ok(false)
}

fn connectivity(output: &mut impl Write) -> Result<Probes, String> {
    let route = query("ip", &["-4", "route", "show", "default"]);
    let gateway = first_gateway(&route).map(|address| address.to_string());
    writeln!(
        output,
        "WAN_DEFAULT_GATEWAY={}",
        gateway.as_deref().unwrap_or_default()
    )
    .map_err(|_| OUTPUT_ERROR)?;
    let gateway_ok = if let Some(gateway) = gateway {
        Some(ping(output, "WAN 到上级网关", &gateway)?)
    } else {
        writeln!(output, "FAIL: 没有 IPv4 默认路由").map_err(|_| OUTPUT_ERROR)?;
        None
    };
    let public_ipv4 = ping(output, "公网 IPv4（不经过 DNS）", UPSTREAM_DNS)?;
    let local_dns = lookup(output, "路由器本机 dnsmasq", LOCAL_DNS)?;
    let direct_dns = lookup(output, "直接查询上游 DNS", UPSTREAM_DNS)?;
    let https = capture(
        "curl",
        &[
            "-q",
            "-4",
            "-sS",
            "-m",
            "12",
            "-o",
            "/dev/null",
            "-w",
            "HTTP=%{http_code}\n",
            "https://www.baidu.com/",
        ],
    );
    let https_ok = match https {
        Ok(https) => {
            output.write_all(&https.stdout).map_err(|_| OUTPUT_ERROR)?;
            https.status.success()
        }
        Err(_) => false,
    };
    writeln!(output, "ROUTER_HTTPS={}", pass(https_ok)).map_err(|_| OUTPUT_ERROR)?;
    Ok(Probes {
        gateway_ok,
        public_ipv4,
        local_dns,
        direct_dns,
        https_ok,
    })
}

fn first_gateway(route: &str) -> Option<Ipv4Addr> {
    let mut fields = route.lines().next()?.split_ascii_whitespace();
    match (fields.next(), fields.next(), fields.next()) {
        (Some("default"), Some("via"), Some(address)) => address.parse().ok(),
        _ => None,
    }
}

struct Probes {
    gateway_ok: Option<bool>,
    public_ipv4: bool,
    local_dns: bool,
    direct_dns: bool,
    https_ok: bool,
}

impl Probes {
    fn first_failed(&self) -> Option<&'static str> {
        [
            (self.gateway_ok.is_none(), "IPv4 默认路由"),
            (self.gateway_ok == Some(false), "WAN 网关"),
            (!self.public_ipv4, "公网 IPv4"),
            (!self.local_dns, "本机 DNS"),
            (!self.direct_dns, "上游 DNS"),
            (!self.https_ok, "路由器 HTTPS"),
        ]
        .into_iter()
        .find_map(|(failed, label)| failed.then_some(label))
    }

    fn conclusion(&self) -> (&'static str, &'static str) {
        if !self.local_dns && self.direct_dns {
            (
                "LOCAL_DNS",
                "故障边界：路由器本机 DNS。路由器自身 HTTPS 即使通过，LAN 客户端仍可能因 DNS 无法上网。不要启动分流。",
            )
        } else if self.https_ok {
            (
                "ROUTER_OK",
                "路由器自身 DNS 和 HTTPS 已通过；若客户端仍断网，检查客户端的 Wi-Fi、TUN、系统代理和 DNS。",
            )
        } else if self.gateway_ok.is_none() {
            (
                "NO_DEFAULT_ROUTE",
                "故障边界：路由器缺少 IPv4 默认路由。不要启动分流。",
            )
        } else if self.gateway_ok == Some(false) {
            (
                "WAN_GATEWAY",
                "故障边界：路由器 WAN 到上级网关。检查 WAN 地址、网线和上级连接，不要修改 LAN。",
            )
        } else if !self.public_ipv4 {
            (
                "WAN_UPSTREAM",
                "故障边界：上级路由/NAT/公网 IPv4。单个 ICMP 失败也可能被拦截，需结合完整报告判断。",
            )
        } else if !self.local_dns && !self.direct_dns {
            (
                "DNS_UPSTREAM",
                "故障边界：本机和直接上游 DNS 都失败。公网 IP 能通时重点检查 DNS 通路。",
            )
        } else {
            (
                "ROUTER_HTTPS",
                "IP/DNS 检查未形成单一结论，但 HTTPS 失败；保留完整输出继续排查。",
            )
        }
    }
}

fn ping(output: &mut impl Write, label: &str, address: &str) -> Result<bool, String> {
    probe(
        output,
        label,
        address,
        "ping",
        &["-c", "2", "-W", "2", address],
    )
}

fn lookup(output: &mut impl Write, label: &str, server: &str) -> Result<bool, String> {
    probe(
        output,
        label,
        server,
        "nslookup",
        &["www.baidu.com", server],
    )
}

fn probe(
    output: &mut impl Write,
    label: &str,
    target: &str,
    tool: &str,
    args: &[&str],
) -> Result<bool, String> {
    let successful = Command::new(tool)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    writeln!(output, "{}: {label} ({target})", pass(successful)).map_err(|_| OUTPUT_ERROR)?;
    Ok(successful)
}

fn pass(successful: bool) -> &'static str {
    if successful { "PASS" } else { "FAIL" }
}

fn section(output: &mut impl Write, title: &str) -> Result<(), String> {
    writeln!(output, "\n===== {title} =====").map_err(|_| OUTPUT_ERROR.into())
}

fn show_file(
    root: &Path,
    file: &str,
    heading: Option<&str>,
    output: &mut impl Write,
) -> Result<(), String> {
    if let Ok(content) = fs::read(root.join(file)) {
        if let Some(heading) = heading {
            writeln!(output, "{heading}").map_err(|_| OUTPUT_ERROR)?;
        }
        output.write_all(&content).map_err(|_| OUTPUT_ERROR)?;
    }
    Ok(())
}

fn capture(tool: &str, args: &[&str]) -> io::Result<Output> {
    Command::new(tool).args(args).stdin(Stdio::null()).output()
}

fn show_command(
    output: &mut impl Write,
    tool: &str,
    args: &[&str],
    required: bool,
) -> Result<(), String> {
    if let Ok(result) = capture(tool, args) {
        output.write_all(&result.stdout).map_err(|_| OUTPUT_ERROR)?;
        if result.status.success() {
            return Ok(());
        }
    }
    if required {
        Err(format!("系统命令 {tool} 执行失败。"))
    } else {
        Ok(())
    }
}

fn query(tool: &str, args: &[&str]) -> String {
    capture(tool, args)
        .ok()
        .filter(|result| result.status.success())
        .and_then(|result| String::from_utf8(result.stdout).ok())
        .unwrap_or_default()
        .trim_end_matches('\n')
        .to_owned()
}

fn uci(key: &str) -> String {
    query("uci", &["-q", "get", key])
}

#[cfg(test)]
mod tests;
