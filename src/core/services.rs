use std::ffi::{CString, OsString};
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

use super::router::Lock;

/// Present while autostart is off, under the router root.
const AUTOSTART_OFF: &str = "etc/wrt-proxy-autostart-off";
/// The same file as the boot script names it.
const SCRIPT_FLAG: &[u8] = b"/etc/wrt-proxy-autostart-off";
const BOOT_USAGE: &str = "用法：wrt-proxy autostart enable|disable|status";
const VPN_USAGE: &str = "用法：wrt-proxy vpn connect|disconnect";
const VPN_STATUS_ERROR: &str = "无法读取内网 VPN 状态。";
const SERVICE_ERROR: &str = "无效的服务命令。";
pub(in crate::core) const VPN_CLIENT: &str = "etc/init.d/l2tp-ipsec-client";
pub(crate) const VPN_MISSING: &str = "未安装内网 VPN 客户端 l2tp-ipsec-client。";

/// Whether the router has `l2tp-ipsec-client`, the only VPN client this tool drives.
pub(in crate::core) fn vpn_installed(root: &Path) -> bool {
    root.join(VPN_CLIENT).is_file()
}

pub(in crate::core) enum Operation {
    Autostart(Boot),
    Vpn(VpnAction),
}

#[derive(Clone, Copy, PartialEq)]
pub(in crate::core) enum Boot {
    Enable,
    Disable,
    Status,
}

/// Parses the arguments after the router root.
pub(in crate::core) fn parse(args: &[OsString]) -> Result<Operation, &'static str> {
    let [service, action @ ..] = args else {
        return Err(SERVICE_ERROR);
    };
    let action = match action {
        [action] => action.to_str(),
        _ => None,
    };
    match service.to_str() {
        Some("autostart") => Ok(Operation::Autostart(match action {
            Some("enable") => Boot::Enable,
            Some("disable") => Boot::Disable,
            Some("status") => Boot::Status,
            _ => return Err(BOOT_USAGE),
        })),
        Some("vpn") => Ok(Operation::Vpn(match action {
            Some("connect") => VpnAction::Connect,
            Some("disconnect") => VpnAction::Disconnect,
            _ => return Err(VPN_USAGE),
        })),
        _ => Err(SERVICE_ERROR),
    }
}

pub(super) fn run(args: &[OsString]) -> Result<(), String> {
    let [_, root, rest @ ..] = args else {
        return Err(SERVICE_ERROR.into());
    };
    let root = Path::new(root);
    if !root.is_absolute() {
        return Err("无效的路由器根目录。".into());
    }
    let message = match parse(rest)? {
        Operation::Autostart(boot) => autostart(root, boot)?,
        Operation::Vpn(action) => set_vpn(root, action)?,
    };
    println!("{message}");
    Ok(())
}

fn autostart(root: &Path, boot: Boot) -> Result<&'static str, &'static str> {
    // Only a change rewrites the script: status stays read-only, and reads a first-release
    // script, which ignores the flag, correctly as it is.
    if boot != Boot::Status
        && let Err(error) = super::setup::refresh_boot_script(root)
    {
        eprintln!("{error}");
    }
    let script = BootScript::new(root);
    let path = CString::new(script.init.as_os_str().as_bytes())
        .map_err(|_| "找不到 wrt-proxy 开机服务。")?;
    // SAFETY: path holds a NUL-terminated pathname for the duration of access.
    if unsafe { libc::access(path.as_ptr(), libc::X_OK) } != 0 {
        return Err("找不到 wrt-proxy 开机服务。");
    }

    let changed = match boot {
        Boot::Enable => script.turn_on(),
        Boot::Disable => script.turn_off(),
        Boot::Status => Ok(()),
    };
    changed.map_err(|_| "无法更新开机自启设置。")?;
    match (boot, script.on()) {
        (Boot::Disable, true) => Err("开机自启仍处于启用状态。"),
        (Boot::Enable, false) => Err("开机自启未成功启用。"),
        (_, true) => Ok("AUTOSTART=enabled"),
        (_, false) => Ok("AUTOSTART=disabled"),
    }
}

/// Keeps autostart off on a router whose boot script an older release disabled, the old
/// meaning of off, once that script is enabled again to restore DNS at boot.
pub(in crate::core) fn keep_autostart_off(root: &Path) -> Result<(), &'static str> {
    let script = BootScript::new(root);
    if !script.init.is_file() || script.enabled() {
        return Ok(());
    }
    script.turn_off().map_err(|_| "无法更新开机自启设置。")
}

/// `/etc/init.d/wrt-proxy` and the file that turns autostart off. The released script stays
/// enabled while autostart is off, so boot can restore DNS that split routing left pointed
/// at Mihomo.
struct BootScript {
    init: PathBuf,
    off: PathBuf,
}

impl BootScript {
    fn new(root: &Path) -> Self {
        Self {
            init: root.join("etc/init.d/wrt-proxy"),
            off: root.join(AUTOSTART_OFF),
        }
    }

    fn on(&self) -> bool {
        self.enabled() && !(self.reads_flag() && self.off.exists())
    }

    fn enabled(&self) -> bool {
        quiet_success(Command::new(&self.init).arg("enabled"))
    }

    /// Whether the script checks the flag. A hand-edited one that does not is only off
    /// while disabled.
    fn reads_flag(&self) -> bool {
        fs::read(&self.init).is_ok_and(|script| {
            script
                .windows(SCRIPT_FLAG.len())
                .any(|window| window == SCRIPT_FLAG)
        })
    }

    fn turn_on(&self) -> io::Result<()> {
        if let Err(error) = fs::remove_file(&self.off)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
        }
        self.init_action("enable")
    }

    /// The flag goes first: a disabled script enabled without it would boot into split
    /// routing.
    fn turn_off(&self) -> io::Result<()> {
        if !self.reads_flag() {
            return self.init_action("disable");
        }
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.off)?
            .sync_all()?;
        if self.enabled() {
            Ok(())
        } else {
            self.init_action("enable")
        }
    }

    fn init_action(&self, action: &str) -> io::Result<()> {
        if quiet_success(Command::new(&self.init).arg(action)) {
            Ok(())
        } else {
            Err(io::Error::other(action.to_owned()))
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::core) enum VpnAction {
    Connect,
    Disconnect,
}

pub(super) fn set_vpn(root: &Path, action: VpnAction) -> Result<&'static str, &'static str> {
    if !vpn_installed(root) {
        return Err(VPN_MISSING);
    }
    let _lock = Lock::exclusive(&root.join("var/run/wrt-proxy-vpn.lock"), true)
        .map_err(|_| "已有内网 VPN 操作正在执行。")?;
    match action {
        VpnAction::Connect => {
            let result = connect(root);
            if result.is_ok() {
                super::wecom::vpn_stop_intent(root, false);
            }
            result
        }
        VpnAction::Disconnect => {
            super::wecom::vpn_stop_intent(root, true);
            if let Err(error) = request("stop") {
                super::wecom::vpn_stop_intent(root, false);
                return Err(error);
            }
            Ok("内网 VPN 已断开。")
        }
    }
}

fn connect(root: &Path) -> Result<&'static str, &'static str> {
    let status = rpc("status").map_err(|_| VPN_STATUS_ERROR)?;
    match rpc_flag(&status["running"]) {
        Some(true) => {
            return if status["phase"].as_str().map(|s| s.trim_end_matches('\n'))
                == Some("connected")
            {
                Ok("内网 VPN 已连接。")
            } else {
                Ok("内网 VPN 正在连接或结束上一次连接，请查看当前状态。")
            };
        }
        Some(false) => {}
        None => return Err(VPN_STATUS_ERROR),
    }
    // procd can already be running while the worker is writing its PID file.
    if quiet_success(Command::new(root.join(VPN_CLIENT)).arg("running")) {
        return Ok("内网 VPN 正在连接。如需二次验证，请先完成。");
    }

    request("start")?;
    Ok("已发起内网 VPN 连接。如需二次验证，完成后再用 wrt-proxy status 查看。")
}

fn request(method: &str) -> Result<(), &'static str> {
    match rpc(method) {
        Ok(reply) if rpc_flag(&reply["ok"]) == Some(true) => Ok(()),
        Err(RpcError::Transport) => {
            Err("无法确认内网 VPN 操作，请用 wrt-proxy status 查看当前状态。")
        }
        Ok(_) | Err(RpcError::InvalidReply) => Err("内网 VPN 操作未完成，请查看管理页的连接日志。"),
    }
}

enum RpcError {
    Transport,
    InvalidReply,
}

fn rpc(method: &str) -> Result<Value, RpcError> {
    rpc_with_options(method, &[])
}

fn rpc_with_options(method: &str, options: &[&str]) -> Result<Value, RpcError> {
    let output = Command::new("ubus")
        .args(options)
        .args(["call", "l2tp-ipsec-client", method, "{}"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|_| RpcError::Transport)?;
    if !output.status.success() {
        return Err(RpcError::Transport);
    }
    serde_json::from_slice(&output.stdout).map_err(|_| RpcError::InvalidReply)
}

pub(super) fn vpn_intranet_health() -> Option<bool> {
    let reply = rpc_with_options("status", &["-t", "8"]).ok()?;
    if reply["phase"].as_str()?.trim() != "connected" {
        return None;
    }
    match reply["reachable"].as_str()?.trim() {
        "yes" => Some(true),
        "no" | "no_route" | "resolve_failed" => Some(false),
        _ => None,
    }
}

fn rpc_flag(value: &Value) -> Option<bool> {
    value
        .as_bool()
        .or_else(|| match value.as_str()?.trim_end_matches('\n') {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        })
}

fn quiet_success(command: &mut Command) -> bool {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}
