use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use super::services::{VPN_CLIENT, vpn_installed};
use super::{nodes, overview, subscription};

const VPN_STATUS_ERROR: &str = "无法读取内网 VPN 状态。";

pub(super) fn local(root: &Path) -> Result<(), String> {
    let subscription = subscription::active_profile(&root.join("etc/mihomo/subscriptions/active"))
        .map(|profile| profile.name)
        .unwrap_or_default();
    overview::write(&overview::local(
        &root.join("var/run/wrt-proxy/active"),
        &root.join("proc/meminfo"),
        subscription,
    ))
}

pub(super) fn proxy_selection(root: &Path) -> Result<(), String> {
    nodes::proxy_selection(
        &root.join("etc/mihomo/config.json"),
        &mut io::stdout().lock(),
    )
}

pub(super) fn vpn_status(root: &Path) -> Result<(), String> {
    #[derive(Serialize)]
    struct VpnStatus {
        phase: VpnPhase,
    }

    let phase = read_vpn_phase(root)?;
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, &VpnStatus { phase }).map_err(|_| VPN_STATUS_ERROR)?;
    writeln!(output).map_err(|_| VPN_STATUS_ERROR.into())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum VpnPhase {
    Connected,
    Connecting,
    Disconnected,
    Stopped,
    Disconnecting,
    TunnelMissing,
    NotInstalled,
    Unknown,
}

#[derive(Deserialize)]
struct VpnRecord {
    phase: RecordedPhase,
    updated: Option<u64>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RecordedPhase {
    Connected,
    Disconnected,
    Disconnecting,
    #[serde(
        alias = "resolving",
        alias = "ipsec",
        alias = "ppp",
        alias = "retrying"
    )]
    Connecting,
    #[serde(other)]
    Unknown,
}

fn read_vpn_phase(root: &Path) -> Result<VpnPhase, &'static str> {
    read_vpn_health(root).map(|(state, _)| match state {
        VpnPhase::TunnelMissing => VpnPhase::Unknown,
        VpnPhase::Stopped => VpnPhase::Disconnected,
        state => state,
    })
}

pub(super) fn read_vpn_health(root: &Path) -> Result<(VpnPhase, Option<u64>), &'static str> {
    if !vpn_installed(root) {
        return Ok((VpnPhase::NotInstalled, None));
    }
    // The worker checks its IPsec SA periodically. Its status RPC also probes
    // remote reachability, so this view reads local state and liveness only.
    let state = root.join("var/run/l2tp-ipsec-client");
    let record = read_state(&state.join("status.json"), 8192)?
        .map(|bytes| serde_json::from_slice::<VpnRecord>(&bytes).map_err(|_| VPN_STATUS_ERROR))
        .transpose()?;
    let phase = record.as_ref().map(|record| record.phase);
    let worker = process_running(root, &state.join("worker.pid"))?;
    if worker {
        let tunnel_present = matches!(phase, Some(RecordedPhase::Connected))
            && state.join("ppp.up").is_file()
            && root.join("sys/class/net/l2tp-vpn").is_dir()
            && process_running(root, &state.join("charon.pid"))?;
        if matches!(phase, Some(RecordedPhase::Connected)) && !tunnel_present {
            return Ok((VpnPhase::TunnelMissing, None));
        }
        let connected_at = record
            .filter(|_| tunnel_present)
            .and_then(|record| record.updated);
        return Ok((running_phase(phase, tunnel_present), connected_at));
    }

    let stopped = match phase {
        Some(RecordedPhase::Disconnected) => VpnPhase::Stopped,
        _ => VpnPhase::Disconnected,
    };
    // procd can have started the worker before its PID file is written.
    let status = Command::new(root.join(VPN_CLIENT))
        .arg("running")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| VPN_STATUS_ERROR)?;
    match status.code() {
        Some(0) => Ok((VpnPhase::Connecting, None)),
        Some(1) => Ok((stopped, None)),
        _ => Err(VPN_STATUS_ERROR),
    }
}

fn running_phase(recorded: Option<RecordedPhase>, tunnel_present: bool) -> VpnPhase {
    match recorded {
        None | Some(RecordedPhase::Connecting | RecordedPhase::Disconnected) => {
            VpnPhase::Connecting
        }
        Some(RecordedPhase::Connected) if tunnel_present => VpnPhase::Connected,
        Some(RecordedPhase::Disconnecting) => VpnPhase::Disconnecting,
        Some(RecordedPhase::Connected | RecordedPhase::Unknown) => VpnPhase::Unknown,
    }
}

fn process_running(root: &Path, path: &Path) -> Result<bool, &'static str> {
    let Some(bytes) = read_state(path, 32)? else {
        return Ok(false);
    };
    let pid = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|pid| pid.trim().parse::<libc::pid_t>().ok())
        .filter(|&pid| pid > 1);
    let Some(pid) = pid else {
        return Err(VPN_STATUS_ERROR);
    };
    // SAFETY: a positive PID and signal 0 only test whether the process exists.
    if unsafe { libc::kill(pid, 0) } != 0
        && io::Error::last_os_error().raw_os_error() != Some(libc::EPERM)
    {
        return Ok(false);
    }
    let state = read_state(&root.join(format!("proc/{pid}/stat")), 4096)
        .ok()
        .flatten()
        .and_then(|bytes| String::from_utf8(bytes).ok());
    Ok(!state.as_deref().is_some_and(|stat| {
        stat.rsplit_once(") ")
            .is_some_and(|(_, rest)| rest.starts_with("Z "))
    }))
}

fn read_state(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, &'static str> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(VPN_STATUS_ERROR),
    };
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| VPN_STATUS_ERROR)?;
    if bytes.len() as u64 > limit {
        return Err(VPN_STATUS_ERROR);
    }
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_worker_reports_dial_and_connection_separately() {
        for recorded in ["resolving", "ipsec", "ppp", "retrying"] {
            let phase = serde_json::from_value::<VpnRecord>(serde_json::json!({"phase": recorded}))
                .unwrap()
                .phase;
            assert_eq!(running_phase(Some(phase), false), VpnPhase::Connecting);
        }
        assert_eq!(
            running_phase(Some(RecordedPhase::Connected), true),
            VpnPhase::Connected
        );
        assert_eq!(
            running_phase(Some(RecordedPhase::Connected), false),
            VpnPhase::Unknown
        );
    }
}
