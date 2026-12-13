//! An authenticated SOCKS inbound that only reaches the domains the router sends direct,
//! such as the ones a VPN on the router serves.
//!
//! Its credentials and client snippet settings live in their own file, so rewrites of the
//! Mihomo base config keep them.
//! The inbound's own rules allow only the base config's direct domain rules, so the
//! inbound never lends the router's proxy to whoever learns the password.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::network::lifecycle::proxy_listening;
use super::router::{Lock, TempFile};

pub(super) const PORT: u16 = 7895;
pub(super) const CREDENTIALS: &str = "etc/wrt-proxy-vpn-socks";
const NAME: &str = "vpn-socks";
const INVALID: &str = "内网 VPN SOCKS 入口凭据无效，未开启入口。";
const NO_DOMAINS: &str = "基础配置没有直连域名规则，未开启内网 VPN SOCKS 入口。";
const SHAPE: &str = "Mihomo 配置结构无效，未开启内网 VPN SOCKS 入口。";
const USAGE: &str = "用法：wrt-proxy vpn socks enable|disable|status|show|configure";
const SAVE_ERROR: &str = "无法保存内网 VPN SOCKS 入口凭据。";
const RELOAD_ERROR: &str = "无法更新 Mihomo 运行配置，入口设置未生效。";
const RUNTIME: &str = "var/run/wrt-proxy/config.json";
const BASE: &str = "etc/mihomo/config.json";
const BASE_ERROR: &str = "无法读取 Mihomo 基础配置。";
const REPLACED: &str =
    "原凭据无效，已生成新密码；请运行 wrt-proxy vpn socks show 重新获取客户端配置。";
const SETTINGS_ERROR: &str = "内网 VPN SOCKS 入口设置无效：需要一个 JSON 对象，只能含 username、proxy_name、group_name、vpn_node、health_url。username 为 1–32 位英文字母或数字；名称为 1–64 个字符，不含逗号和控制字符；health_url 为 http(s) 地址。";
const NOT_OPEN: &str = "内网 VPN SOCKS 入口未开启。";
/// The longest `configure` input read from stdin.
const SETTINGS_MAX_BYTES: u64 = 4096;
const STILL_OPEN: &str = "未关闭内网 VPN SOCKS 入口，凭据已保留。";
/// Seconds to wait for Mihomo's proxy port after a restart, as the proxy start does.
const READY_ATTEMPTS: u32 = 30;
/// Each fallback member is reachable only on one network (inside the VPN's network or away
/// from it), so a long interval leaves the group on a dead member for minutes after the
/// laptop moves.
const FALLBACK_CHECK_SECONDS: u32 = 60;

#[derive(Clone, Copy)]
pub(super) enum Action {
    Enable,
    Disable,
    Status,
    Show,
    Configure,
}

/// What `vpn socks configure` sets: the SOCKS username and the names the client snippet uses.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    #[serde(default = "default_username")]
    username: String,
    /// This inbound's proxy name in the client config.
    #[serde(default = "default_proxy_name")]
    proxy_name: String,
    /// The fallback group that prefers `vpn_node` and falls back to this inbound.
    #[serde(default = "default_group_name")]
    group_name: String,
    /// The client's existing node that reaches the VPN network directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vpn_node: Option<String>,
    /// A URL that only answers through the VPN, for the group's health check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    health_url: Option<String>,
}

fn default_username() -> String {
    "vpn".into()
}

fn default_proxy_name() -> String {
    "router-vpn".into()
}

fn default_group_name() -> String {
    "内网 VPN".into()
}

impl Settings {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let object: Map<String, Value> = serde_json::from_slice(bytes).ok()?;
        Self::from_object(object)
    }

    fn from_object(object: Map<String, Value>) -> Option<Self> {
        serde_json::from_value::<Self>(Value::Object(object))
            .ok()
            .filter(Self::valid)
    }

    fn valid(&self) -> bool {
        let name = |value: &str| {
            (1..=64).contains(&value.chars().count())
                && !value.chars().any(|c| c == ',' || c.is_control())
        };
        let url = |value: &str| {
            (value.starts_with("http://") || value.starts_with("https://"))
                && value.len() <= 256
                && !value.chars().any(|c| c.is_whitespace() || c.is_control())
        };
        alphanumeric(&self.username, 1..=32)
            && [&self.proxy_name, &self.group_name]
                .into_iter()
                .chain(&self.vpn_node)
                .all(|value| name(value))
            && self.health_url.as_deref().is_none_or(url)
    }
}

pub(super) struct Credentials {
    settings: Settings,
    password: String,
}

fn alphanumeric(value: &str, lengths: std::ops::RangeInclusive<usize>) -> bool {
    lengths.contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// Reads the saved JSON object, or the `username:password` line earlier versions wrote.
pub(super) fn parse_credentials(text: &str) -> Option<Credentials> {
    let (object, password) = match text.strip_suffix('\n').unwrap_or(text).split_once(':') {
        Some((username, password)) if !text.starts_with('{') => (
            Map::from_iter([("username".into(), username.into())]),
            password.into(),
        ),
        _ => {
            let mut object: Map<String, Value> = serde_json::from_str(text).ok()?;
            match object.remove("password")? {
                Value::String(password) => (object, password),
                _ => return None,
            }
        }
    };
    let settings = Settings::from_object(object)?;
    alphanumeric(&password, 16..=128).then_some(Credentials { settings, password })
}

pub(super) fn read_credentials(path: &Path) -> Result<Option<Credentials>, &'static str> {
    match fs::read_to_string(path) {
        Ok(text) => parse_credentials(&text).map(Some).ok_or(INVALID),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(INVALID),
    }
}

/// Removes the inbound from `config`, then adds it back when `credentials` is given.
pub(super) fn apply(
    config: &mut Value,
    credentials: Option<&Credentials>,
) -> Result<(), &'static str> {
    let root = config.as_object_mut().ok_or(SHAPE)?;
    remove(root);
    let Some(credentials) = credentials else {
        return Ok(());
    };
    let mut allowed: Vec<Value> = direct_domains(root).map(Value::from).collect();
    if allowed.is_empty() {
        return Err(NO_DOMAINS);
    }
    allowed.push("MATCH,REJECT".into());
    let listener = json!({
        "name": NAME,
        "type": "socks",
        "listen": "0.0.0.0",
        "port": PORT,
        "udp": false,
        "users": [{"username": credentials.settings.username, "password": credentials.password}],
        "rule": NAME,
    });
    root.entry("listeners")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or(SHAPE)?
        .push(listener);
    root.entry("sub-rules")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or(SHAPE)?
        .insert(NAME.into(), Value::Array(allowed));
    Ok(())
}

fn remove(root: &mut Map<String, Value>) {
    if let Some(listeners) = root.get_mut("listeners").and_then(Value::as_array_mut) {
        listeners.retain(|listener| listener["name"] != NAME);
    }
    if let Some(sub_rules) = root.get_mut("sub-rules").and_then(Value::as_object_mut) {
        sub_rules.remove(NAME);
        if sub_rules.is_empty() {
            root.remove("sub-rules");
        }
    }
}

/// The config's `DOMAIN` and `DOMAIN-SUFFIX` rules whose target is `DIRECT`.
fn direct_domains(root: &Map<String, Value>) -> impl Iterator<Item = &str> {
    root.get("rules")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|rule| is_direct_domain(rule))
}

/// A `DOMAIN` or `DOMAIN-SUFFIX` rule whose target is `DIRECT`.
fn is_direct_domain(rule: &str) -> bool {
    let mut fields = rule.split(',');
    matches!(fields.next(), Some("DOMAIN" | "DOMAIN-SUFFIX"))
        && fields.next().is_some_and(|domain| !domain.is_empty())
        && fields.next() == Some("DIRECT")
}

/// Parses the arguments after the router root.
pub(super) fn parse(args: &[OsString]) -> Result<Action, &'static str> {
    let [action] = args else {
        return Err(USAGE);
    };
    match action.to_str() {
        Some("enable") => Ok(Action::Enable),
        Some("disable") => Ok(Action::Disable),
        Some("status") => Ok(Action::Status),
        Some("show") => Ok(Action::Show),
        Some("configure") => Ok(Action::Configure),
        _ => Err(USAGE),
    }
}

pub(super) fn run(args: &[OsString]) -> Result<(), String> {
    let [_, root, rest @ ..] = args else {
        return Err(USAGE.into());
    };
    let root = Path::new(root);
    if !root.is_absolute() {
        return Err("无效的路由器根目录。".into());
    }
    let message = match parse(rest)? {
        Action::Enable => change(root, true)?,
        Action::Disable => change(root, false)?,
        Action::Status => match read_credentials(&root.join(CREDENTIALS))? {
            Some(_) => format!("VPN_SOCKS=on PORT={PORT}"),
            None => "VPN_SOCKS=off".into(),
        },
        Action::Show => show(root)?,
        Action::Configure => configure(root)?,
    };
    println!("{message}");
    Ok(())
}

fn change(root: &Path, enable: bool) -> Result<String, String> {
    let _lock = Lock::exclusive(&root.join("var/run/wrt-proxy-lifecycle.lock"), true)
        .map_err(|_| "已有分流或订阅操作正在运行。")?;
    if enable { open(root) } else { close(root) }
}

/// Keeps saved credentials; credentials created here are removed again when enabling fails.
fn open(root: &Path) -> Result<String, String> {
    let path = root.join(CREDENTIALS);
    let saved = read_credentials(&path);
    let was_invalid = saved.is_err();
    let (credentials, is_new) = match saved {
        Ok(Some(credentials)) => (credentials, false),
        _ => (create(&path)?, true),
    };
    let result = match reload(root, Some(&credentials)) {
        Ok(true) => Ok(format!(
            "内网 VPN SOCKS 入口已开启：端口 {PORT}，用户名 {}。运行 wrt-proxy vpn socks show 获取客户端配置。",
            credentials.settings.username
        )),
        Ok(false) => base_config(root)
            .and_then(|mut base| apply(&mut base, Some(&credentials)))
            .map(|()| "内网 VPN SOCKS 入口已开启，下次启动分流时生效。".into())
            .map_err(String::from),
        Err(error) => Err(error),
    };
    match result {
        Ok(message) if was_invalid => Ok(format!("{REPLACED}\n{message}")),
        Ok(message) => Ok(message),
        Err(error) if is_new && fs::remove_file(&path).is_err() => Err(format!(
            "{error}无法删除本次生成的凭据，请运行 wrt-proxy vpn socks disable。"
        )),
        Err(error) => Err(error),
    }
}

/// Deletes the credentials only once the running config no longer has the inbound.
fn close(root: &Path) -> Result<String, String> {
    reload(root, None).map_err(|error| format!("{error}{STILL_OPEN}"))?;
    match fs::remove_file(root.join(CREDENTIALS)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err("无法删除内网 VPN SOCKS 入口凭据，下次启动分流时入口会重新开启。".into())
        }
        _ => Ok("内网 VPN SOCKS 入口已关闭。".into()),
    }
}

/// Saves new random credentials with default settings.
fn create(path: &Path) -> Result<Credentials, &'static str> {
    let mut secret = [0u8; 24];
    File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut secret))
        .map_err(|_| SAVE_ERROR)?;
    let credentials = Credentials {
        settings: Settings::parse(b"{}").ok_or(SAVE_ERROR)?,
        password: super::lower_hex(&secret),
    };
    save(path, &credentials)?;
    Ok(credentials)
}

/// Atomically replaces the credentials file; staged files are created readable by root only.
fn save(path: &Path, credentials: &Credentials) -> Result<(), &'static str> {
    let mut object = match serde_json::to_value(&credentials.settings) {
        Ok(Value::Object(object)) => object,
        _ => return Err(SAVE_ERROR),
    };
    object.insert("password".into(), credentials.password.as_str().into());
    let mut bytes = serde_json::to_vec(&object).map_err(|_| SAVE_ERROR)?;
    bytes.push(b'\n');
    let parent = path.parent().ok_or(SAVE_ERROR)?;
    stage(parent, &bytes)
        .and_then(|draft| fs::rename(draft.path(), path))
        .map_err(|_| SAVE_ERROR)
}

/// Replaces the settings of an open inbound from one JSON object on stdin, keeping the
/// password. A new username reaches a running proxy through a reload.
fn configure(root: &Path) -> Result<String, String> {
    let mut input = Vec::new();
    io::stdin()
        .take(SETTINGS_MAX_BYTES + 1)
        .read_to_end(&mut input)
        .map_err(|_| SETTINGS_ERROR)?;
    if input.len() as u64 > SETTINGS_MAX_BYTES {
        return Err(SETTINGS_ERROR.into());
    }
    let settings = Settings::parse(&input).ok_or(SETTINGS_ERROR)?;
    let _lock = Lock::exclusive(&root.join("var/run/wrt-proxy-lifecycle.lock"), true)
        .map_err(|_| "已有分流或订阅操作正在运行。")?;
    let path = root.join(CREDENTIALS);
    let saved = read_credentials(&path)?
        .ok_or("内网 VPN SOCKS 入口未开启，先运行 wrt-proxy vpn socks enable。")?;
    let renamed = settings.username != saved.settings.username;
    let updated = Credentials {
        settings,
        password: saved.password.clone(),
    };
    save(&path, &updated)?;
    if renamed && let Err(error) = reload(root, Some(&updated)) {
        let restored = save(&path, &saved).is_ok();
        return Err(if restored {
            format!("{error}设置未保存。")
        } else {
            format!("{error}无法恢复原设置，请重新运行 wrt-proxy vpn socks configure。")
        });
    }
    Ok("内网 VPN SOCKS 入口设置已保存。运行 wrt-proxy vpn socks show 获取客户端配置。".into())
}

/// A synced temporary file in `dir` holding `bytes`, removed on drop unless renamed.
fn stage(dir: &Path, bytes: &[u8]) -> io::Result<TempFile> {
    let mut draft = TempFile::new(dir, ".vpn-socks")?;
    draft.file().write_all(bytes)?;
    draft.file().sync_all()?;
    Ok(draft)
}

fn base_config(root: &Path) -> Result<Value, &'static str> {
    fs::read(root.join(BASE))
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok())
        .ok_or(BASE_ERROR)
}

/// Rewrites the running config with or without the inbound and restarts Mihomo on it.
/// Returns `false` when the proxy is not running; its next start renders the inbound.
/// When Mihomo does not come back, the original config is written back and restarted.
fn reload(root: &Path, credentials: Option<&Credentials>) -> Result<bool, String> {
    let runtime = root.join(RUNTIME);
    let text = match fs::read(&runtime) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(RELOAD_ERROR.into()),
    };
    let mut config: Value = serde_json::from_slice(&text).map_err(|_| RELOAD_ERROR)?;
    apply(&mut config, credentials)?;
    let rendered = serde_json::to_vec(&config).map_err(|_| RELOAD_ERROR)?;
    let dir = runtime.parent().ok_or(RELOAD_ERROR)?;
    let draft = stage(dir, &rendered).map_err(|_| RELOAD_ERROR)?;
    if !valid(root, draft.path()) {
        return Err("Mihomo 配置校验失败，入口设置未生效。".into());
    }
    fs::rename(draft.path(), &runtime).map_err(|_| RELOAD_ERROR)?;
    if restart(root) {
        return Ok(true);
    }
    let restored = stage(dir, &text)
        .and_then(|original| fs::rename(original.path(), &runtime))
        .is_ok();
    Err(match (restored, restored && restart(root)) {
        (true, true) => "Mihomo 重启失败，已恢复原配置。",
        (true, false) => {
            "Mihomo 重启失败，已恢复原配置，但 Mihomo 仍未就绪，请运行 wrt-proxy stop 恢复直连。"
        }
        (false, _) => "Mihomo 重启失败，且无法恢复原配置，请运行 wrt-proxy stop 恢复直连。",
    }
    .into())
}

fn valid(root: &Path, config: &Path) -> bool {
    Command::new(root.join("usr/bin/mihomo"))
        .arg("-t")
        .arg("-d")
        .arg(root.join("etc/mihomo"))
        .arg("-f")
        .arg(config)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Restarts Mihomo and waits for its local proxy port; procd reports success even when
/// the daemon exits right after starting.
fn restart(root: &Path) -> bool {
    let restarted = Command::new(root.join("etc/init.d/mihomo-lite"))
        .arg("restart")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    restarted
        && (0..READY_ATTEMPTS).any(|attempt| {
            if attempt > 0 {
                thread::sleep(Duration::from_secs(1));
            }
            proxy_listening()
        })
}

/// A Clash snippet that reaches the direct domains through this inbound. The fallback group
/// is left out until `vpn_node` and `health_url` are configured; the rules then target the
/// inbound itself, and a trailing YAML comment says how to add the group.
fn show(root: &Path) -> Result<String, String> {
    let credentials = read_credentials(&root.join(CREDENTIALS))?.ok_or(NOT_OPEN)?;
    let base = base_config(root)?;
    let (_, address, _) = super::network::lifecycle::interface("network.interface.wan");
    Ok(snippet(&credentials, &address, &base))
}

fn snippet(credentials: &Credentials, address: &str, base: &Value) -> String {
    let quote = |text: &str| Value::from(text).to_string();
    let settings = &credentials.settings;
    let proxy = quote(&settings.proxy_name);
    let server = if address.is_empty() {
        "<路由器 WAN 地址>"
    } else {
        address
    };
    let mut text = format!(
        "proxies:\n  - {{name: {proxy}, type: socks5, server: {server}, port: {PORT}, username: {}, password: {}, udp: false}}\n",
        quote(&settings.username),
        quote(&credentials.password),
    );
    let target = match (&settings.vpn_node, &settings.health_url) {
        (Some(node), Some(url)) => {
            text.push_str(&format!(
                "proxy-groups:\n  - {{name: {}, type: fallback, proxies: [{}, {proxy}], url: {}, interval: {FALLBACK_CHECK_SECONDS}}}\n",
                quote(&settings.group_name),
                quote(node),
                quote(url),
            ));
            &settings.group_name
        }
        _ => &settings.proxy_name,
    };
    text.push_str("rules:\n");
    for rule in base.as_object().into_iter().flat_map(direct_domains) {
        let mut fields = rule.split(',');
        if let (Some(kind), Some(domain)) = (fields.next(), fields.next()) {
            text.push_str(&format!(
                "  - {}\n",
                quote(&format!("{kind},{domain},{target}"))
            ));
        }
    }
    if settings.vpn_node.is_none() || settings.health_url.is_none() {
        text.push_str("# 未配置 vpn_node 和 health_url，没有生成 fallback 分组，规则直接走本入口。\n# 客户端在内网 VPN 所在网络里另有直连节点时，用 wrt-proxy vpn socks configure 导入这两项。\n");
    }
    text.trim_end().into()
}

#[cfg(test)]
mod tests;
