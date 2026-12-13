use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use super::subscription::active_profile;

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Overview {
    pub active: bool,
    pub mihomo: bool,
    pub available_kib: Option<u64>,
    pub vpn: Option<bool>,
    pub subscription: String,
}

pub(super) fn run(args: &[OsString]) -> Result<(), String> {
    let [_, active, profile, meminfo] = args else {
        return Err("概览核心命令参数无效。".into());
    };
    let subscription = active_profile(Path::new(profile))?.name;
    let mut report = local(Path::new(active), Path::new(meminfo), subscription);
    report.vpn = vpn_running();
    write(&report)
}

pub(super) fn local(active: &Path, meminfo: &Path, subscription: String) -> Overview {
    let mihomo = Command::new("pidof")
        .arg("mihomo")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    let available_kib = fs::read_to_string(meminfo)
        .ok()
        .as_deref()
        .and_then(available_memory);
    Overview {
        active: active.is_file(),
        mihomo,
        available_kib,
        vpn: None,
        subscription,
    }
}

pub(super) fn write(report: &Overview) -> Result<(), String> {
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, report).map_err(|_| "无法输出概览。")?;
    writeln!(output).map_err(|_| "无法输出概览。".into())
}

fn available_memory(meminfo: &str) -> Option<u64> {
    meminfo.lines().find_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        if fields.next() != Some("MemAvailable:") {
            return None;
        }
        let kib = fields
            .next()
            .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))?;
        kib.parse().ok()
    })
}

fn vpn_running() -> Option<bool> {
    let response = Command::new("ubus")
        .args(["call", "l2tp-ipsec-client", "status", "{}"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !response.status.success() {
        return None;
    }
    let status: VpnStatus = serde_json::from_slice(&response.stdout).ok()?;
    status.running
}

#[derive(Deserialize)]
struct VpnStatus {
    running: Option<bool>,
}
