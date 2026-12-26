use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, BufReader, Write};
use std::net::Ipv4Addr;
use std::path::Path;

use serde_json::Value;

mod domestic;
pub(super) mod lifecycle;

const RUNTIME_ERROR: &str = "无法生成 Mihomo 运行配置。";
const OUTPUT_ERROR: &str = "无法输出网络核心结果。";

pub(super) fn run(args: &[OsString]) -> Result<(), String> {
    execute(args, &mut io::stdout().lock())
}

fn execute(args: &[OsString], output: &mut impl Write) -> Result<(), String> {
    match args {
        [action, lan, wan, lan_ip, lan_bits, wan_ip, wan_bits] if action == "network-check" => {
            check_network(lan, wan, lan_ip, lan_bits, wan_ip, wan_bits, output)
        }
        [action, source, lan, wan] if action == "network-rules" => {
            render_rules(source, interface_name(lan)?, interface_name(wan)?, output)
        }
        [action, source, address] if action == "network-runtime" => {
            render_runtime(source, address, output)
        }
        _ => Err("无效的网络核心命令。".into()),
    }
}

fn interface_name(value: &OsStr) -> Result<&str, String> {
    value
        .to_str()
        .filter(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_.:-".contains(&byte))
        })
        .ok_or_else(|| "接口名称无效。".into())
}

fn ipv4(value: &OsStr) -> Option<Ipv4Addr> {
    value.to_str()?.parse().ok()
}

fn prefix(value: &OsStr) -> Option<u32> {
    let value = value.to_str()?;
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|&bits| bits <= 32)
}

fn check_network(
    lan: &OsStr,
    wan: &OsStr,
    lan_ip: &OsStr,
    lan_bits: &OsStr,
    wan_ip: &OsStr,
    wan_bits: &OsStr,
    output: &mut impl Write,
) -> Result<(), String> {
    let (lan, wan, lan_ip, wan_ip) =
        verified_network(lan, wan, lan_ip, lan_bits, wan_ip, wan_bits)?;
    writeln!(
        output,
        "独立网段检查通过：LAN={lan}/{lan_ip} WAN={wan}/{wan_ip}"
    )
    .map_err(|_| OUTPUT_ERROR.into())
}

fn verified_network<'a>(
    lan: &'a OsStr,
    wan: &'a OsStr,
    lan_ip: &OsStr,
    lan_bits: &OsStr,
    wan_ip: &OsStr,
    wan_bits: &OsStr,
) -> Result<(&'a str, &'a str, Ipv4Addr, Ipv4Addr), String> {
    if [lan, wan, lan_ip, wan_ip]
        .iter()
        .any(|part| part.is_empty())
    {
        return Err("未检测到独立且有 IPv4 地址的 LAN/WAN；先完成二级路由。未启用分流。".into());
    }
    if lan == wan {
        return Err("LAN/WAN 使用同一个设备，拒绝启用分流。".into());
    }
    let (lan, wan) = (interface_name(lan)?, interface_name(wan)?);
    let (Some(lan_ip), Some(wan_ip), Some(lan_bits), Some(wan_bits)) = (
        ipv4(lan_ip),
        ipv4(wan_ip),
        prefix(lan_bits),
        prefix(wan_bits),
    ) else {
        return Err("LAN 或 WAN 的 IPv4 地址或掩码无效。".into());
    };
    // IPv4 CIDRs overlap exactly when their shared shorter prefix is equal.
    let mask = u32::MAX
        .checked_shl(32 - lan_bits.min(wan_bits))
        .unwrap_or(0);
    if u32::from(lan_ip) & mask == u32::from(wan_ip) & mask {
        return Err("LAN 与 WAN 网段重叠，拒绝启用分流。".into());
    }
    Ok((lan, wan, lan_ip, wan_ip))
}

fn render_rules(
    source: &OsStr,
    lan: &str,
    wan: &str,
    output: &mut impl Write,
) -> Result<(), String> {
    let mut china = File::open(source).map_err(|_| "无法读取国内地址规则。")?;
    io::copy(&mut china, output).map_err(|_| OUTPUT_ERROR)?;
    write!(
        output,
        r#"table inet wrt_proxy {{
 set local4 {{
  type ipv4_addr; flags interval;
  elements = {{ 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16, 172.16.0.0/12, 192.168.0.0/16, 224.0.0.0/4, 240.0.0.0/4 }}
 }}
 set china4 {{ type ipv4_addr; flags interval; elements = $CHINA4; }}
 chain clients {{
  type filter hook prerouting priority -150; policy accept;
  iifname != "{lan}" return
  meta nfproto != ipv4 return
  fib daddr type local return
  meta l4proto {{ tcp, udp }} th dport 53 return
  ip daddr @local4 return
  ip daddr @china4 return
  meta l4proto {{ tcp, udp }} meta mark set meta mark | 0x40000000 tproxy to :7893 accept
 }}
 chain ipv6_guard {{
  type filter hook forward priority -5; policy accept;
  iifname "{lan}" oifname "{wan}" meta nfproto ipv6 reject with icmpv6 type admin-prohibited
 }}
}}
"#
    )
    .map_err(|_| OUTPUT_ERROR.into())
}

fn render_runtime(source: &OsStr, address: &OsStr, output: &mut impl Write) -> Result<(), String> {
    serde_json::to_writer(output, &runtime_config(source, address)?)
        .map_err(|_| OUTPUT_ERROR.into())
}

fn runtime_config(source: &OsStr, address: &OsStr) -> Result<Value, String> {
    let address = ipv4(address).ok_or(RUNTIME_ERROR)?;
    let config_dir = Path::new(source).parent();
    let source = BufReader::new(File::open(source).map_err(|_| RUNTIME_ERROR)?);
    let mut config: Value = serde_json::from_reader(source).map_err(|_| RUNTIME_ERROR)?;
    let listener = config
        .get_mut("listeners")
        .and_then(Value::as_array_mut)
        .and_then(|listeners| listeners.first_mut())
        .and_then(Value::as_object_mut)
        .ok_or(RUNTIME_ERROR)?;
    listener.insert("listen".into(), Value::String(address.to_string()));
    if let Some(dir) = config_dir
        && super::subscription::active_profile(&dir.join("subscriptions/active"))
            .is_ok_and(|profile| profile.ready)
    {
        let base = config.get("proxy-groups").cloned();
        if let Err(error) = super::subscription::groups::apply(
            &mut config,
            base.as_ref(),
            Some(&dir.join("providers/primary.yaml")),
        ) {
            eprintln!("未导入订阅分组，保留基础分组：{error}");
        }
    }
    // The base config sits in etc/mihomo, so the router root is two levels up.
    if let Some(root) = config_dir.and_then(Path::parent).and_then(Path::parent) {
        add_vpn_socks(&mut config, &root.join(super::vpn_socks::CREDENTIALS));
    }
    domestic::configure(&mut config);
    super::nodes::scores::configure(&mut config);
    if let Some(root) = config_dir.and_then(Path::parent).and_then(Path::parent)
        && super::routing::enabled(root)
    {
        super::routing::configure(&mut config)?;
    }
    Ok(config)
}

/// Adds the VPN SOCKS inbound when its credentials are valid; otherwise starts without it.
fn add_vpn_socks(config: &mut Value, credentials: &Path) {
    use super::vpn_socks;
    let added = vpn_socks::read_credentials(credentials)
        .and_then(|credentials| vpn_socks::apply(config, credentials.as_ref()));
    if let Err(error) = added {
        eprintln!("{error}");
        let _ = vpn_socks::apply(config, None);
    }
}

#[cfg(test)]
mod tests;
