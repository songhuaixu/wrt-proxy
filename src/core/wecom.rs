use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::router::{Lock, TempFile};
use actions::Rules;
use session::Stop;
use status::Monitor;

mod actions;
mod binding;
mod capture;
mod cards;
mod commands;
mod delivery;
mod health;
pub(super) mod history;
pub(in crate::core) mod routing_monitor;
mod scores;
mod session;
mod socket;
mod status;
mod switches;
mod webhook;

const INIT: &str = "etc/init.d/wrt-proxy-wecom";
pub(super) const CONFIG: &str = "etc/wrt-proxy-wecom.json";
const ONLINE: &str = "var/run/wrt-proxy-wecom.online";
const VPN_STOP: &str = "var/run/wrt-proxy-wecom.vpn-stop";
const CERTS: &str = "etc/ssl/certs/ca-certificates.crt";
const CONFIG_ERROR: &str =
    "企微配置无效。请输入群机器人 Webhook 地址，或提供 bot_id、secret 和 user_id。";
const USAGE: &str = "用法：wrt-proxy wecom configure|enable|disable|status|doctor|capture|test|bind|alerts|actions|name";
/// The name alerts and cards call this router by; `wecom name` sets it.
const DEVICE_NAME: &str = "etc/wrt-proxy-device-name";
const DEFAULT_DEVICE_NAME: &str = "路由器";
const NAME_USAGE: &str =
    "用法：wrt-proxy wecom name [<名称>]。名称为 1–16 个字符，不含空白和控制字符。";
const INIT_SCRIPT: &[u8] = include_bytes!("wecom/init.sh");

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BotConfig {
    bot_id: String,
    secret: String,
    user_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<GroupConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    webhook: Option<String>,
    #[serde(skip_deserializing, skip_serializing_if = "Rules::is_empty")]
    actions: Rules,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GroupConfig {
    chat_id: String,
    bot_name: String,
    member_ids: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WebhookConfig {
    webhook: String,
}

enum Config {
    Bot(BotConfig),
    Webhook(WebhookConfig),
}

impl Config {
    fn ready(&self, root: &Path) -> Result<(), &'static str> {
        if matches!(self, Self::Bot(_)) {
            tls_ready(root)?;
        }
        if self.webhook().is_some() {
            webhook::ready(root)?;
        }
        Ok(())
    }

    fn webhook(&self) -> Option<&str> {
        match self {
            Self::Bot(bot) => bot.webhook.as_deref(),
            Self::Webhook(value) => Some(&value.webhook),
        }
    }
}

pub(super) enum Operation<'a> {
    Configure,
    Enable,
    Disable,
    Status,
    Doctor,
    Capture(&'a [&'a str]),
    Bind(&'a [&'a str]),
    Alerts(&'a [&'a str]),
    Actions(&'a [&'a str]),
    Name(Option<&'a str>),
    TestCard,
    Test,
    Run,
}

/// Parses the arguments after `wecom`; `bind`, `alerts` and `actions` parse the rest themselves.
pub(super) fn parse<'a>(args: &'a [&'a str]) -> Result<Operation<'a>, &'static str> {
    Ok(match args {
        ["configure"] => Operation::Configure,
        ["enable"] => Operation::Enable,
        ["disable"] => Operation::Disable,
        ["status"] => Operation::Status,
        ["doctor"] => Operation::Doctor,
        ["capture", args @ ..] => Operation::Capture(args),
        ["bind", args @ ..] => Operation::Bind(args),
        ["alerts", args @ ..] => Operation::Alerts(args),
        ["actions", args @ ..] => Operation::Actions(args),
        ["name"] => Operation::Name(None),
        ["name", name] if valid_device_name(name) => Operation::Name(Some(name)),
        ["name", ..] => return Err(NAME_USAGE),
        ["test", "card"] => Operation::TestCard,
        ["test"] => Operation::Test,
        ["run"] => Operation::Run,
        _ => return Err(USAGE),
    })
}

pub(super) fn run(root: &Path, operation: Operation<'_>) -> Result<(), String> {
    let init = root.join(INIT);
    match operation {
        Operation::Configure => {
            let input = if io::stdin().is_terminal() {
                super::cli::input::hidden_line("企微群机器人 Webhook URL：", "企微 Webhook 地址")?
            } else {
                read_config_bytes(io::stdin().lock())?
            };
            let bytes = match config(&input)? {
                Config::Webhook(value) => serde_json::to_vec(&value).map_err(|_| CONFIG_ERROR)?,
                Config::Bot(_) => input,
            };
            let _lock = config_lock(root)?;
            binding::discard(root)?;
            replace(&root.join(CONFIG), &bytes, 0o600)?;
            println!("企微配置已保存。运行 wrt-proxy wecom enable 启用服务和开机自启。");
        }
        Operation::Enable => {
            let _lock = config_lock(root)?;
            load(root)?.ready(root)?;
            install_init(&init)?;
            let enabled = init_action(root, &init, "enabled");
            if (!enabled && !init_action(root, &init, "enable"))
                || !init_action(root, &init, "enabled")
            {
                return Err("无法启用企微服务开机自启。".into());
            }
            let action = if init_action(root, &init, "running") {
                "restart"
            } else {
                "start"
            };
            if !init_action(root, &init, action) {
                if !enabled {
                    init_action(root, &init, "disable");
                }
                return Err("无法启动企微服务。".into());
            }
            println!("企微服务已启动并启用开机自启。");
        }
        Operation::Disable => {
            let _lock = config_lock(root)?;
            if managed_init(&init)? {
                if init_action(root, &init, "enabled") && !init_action(root, &init, "disable") {
                    return Err("无法关闭企微开机自启。".into());
                }
                if init_action(root, &init, "running") && !init_action(root, &init, "stop") {
                    return Err("无法停止企微服务。".into());
                }
            }
            println!("企微服务已停止，开机自启已关闭。");
        }
        Operation::Status => {
            let (enabled, running) = service_status(root, &init)?;
            println!(
                "WECOM_AUTOSTART={}\nWECOM_SERVICE={}",
                if enabled { "enabled" } else { "disabled" },
                if running { "running" } else { "stopped" },
            );
            let config = load(root);
            if matches!(config, Ok(Config::Webhook(_))) {
                println!("WECOM_MODE=webhook");
            } else {
                println!(
                    "WECOM_CONNECTION={}",
                    if running && root.join(ONLINE).is_file() {
                        "online"
                    } else {
                        "offline"
                    }
                );
                if let Ok(Config::Bot(bot)) = config {
                    if bot.webhook.is_some() {
                        println!("WECOM_MODE=bot+webhook");
                    }
                    if bot.group.is_some() {
                        println!("WECOM_GROUP_QUERIES=enabled");
                    }
                }
            }
        }
        Operation::Doctor => doctor(root, &init)?,
        Operation::Capture(args) => capture::run(root, args)?,
        Operation::Bind(args) => binding::run(root, &init, args)?,
        Operation::Alerts(args) => delivery::configure(root, args)?,
        Operation::Actions(args) => actions::run(root, &init, args)?,
        Operation::Name(None) => println!("{}", device_name(root)),
        Operation::Name(Some(name)) => {
            replace(
                &root.join(DEVICE_NAME),
                format!("{name}\n").as_bytes(),
                0o644,
            )?;
            println!("企微告警和卡片改用名称「{name}」，下一条消息起生效。");
        }
        Operation::TestCard => delivery::schedule_test(root)?,
        Operation::Test => {
            let cfg = load(root)?;
            let url = cfg
                .webhook()
                .ok_or("这条测试命令用于企微群机器人 Webhook。")?;
            webhook::ready(root)?;
            webhook::send(
                root,
                url,
                &format!("{} · 这是一条企微告警通道测试。", device_name(root)),
            )?;
            println!("企微已接受测试消息，请查看目标群。");
        }
        Operation::Run => {
            let cfg = load(root)?;
            cfg.ready(root)?;
            let _lock = Lock::exclusive(&root.join("var/run/wrt-proxy-wecom.lock"), true)
                .map_err(|_| "企微服务已在运行，或无法获取服务锁。")?;
            let stop = Stop::new()?;
            let monitor = Monitor::new(root);
            match cfg {
                Config::Bot(value) => session::run(root, &value, &stop, monitor),
                Config::Webhook(value) => webhook::watch(root, &value.webhook, &stop, monitor),
            }
        }
    }
    Ok(())
}

fn service_status(root: &Path, init: &Path) -> Result<(bool, bool), &'static str> {
    let installed = managed_init(init)?;
    Ok((
        installed && init_action(root, init, "enabled"),
        installed && init_action(root, init, "running"),
    ))
}

fn doctor(root: &Path, init: &Path) -> Result<(), &'static str> {
    let (enabled, running) = service_status(root, init)?;
    println!(
        "开机自启：{}\n企微服务：{}",
        if enabled { "已启用" } else { "未启用" },
        if running { "运行中" } else { "已停止" },
    );
    let config = match load(root) {
        Ok(config) => config,
        Err(error) => {
            println!("企微配置：{error}");
            return Ok(());
        }
    };
    if let Config::Bot(bot) = &config {
        println!(
            "智能机器人：{}\n长连接依赖：{}",
            if running && root.join(ONLINE).is_file() {
                "在线"
            } else {
                "离线"
            },
            tls_ready(root).err().unwrap_or("就绪"),
        );
        if let Some(group) = &bot.group {
            println!("群查询：已授权 {} 名成员", group.member_ids.len());
        } else {
            println!("群查询：未绑定");
        }
        println!("告警方式：{}", delivery::mode(root, bot).label());
        println!("卡片最近投递：{}", session::card_delivery_status(root));
    }
    if let Some(url) = config.webhook() {
        println!(
            "Webhook HTTPS：{}",
            webhook::ready(root).err().unwrap_or("就绪")
        );
        webhook::print_receipts(root, url);
    }
    println!("历史存储：{}", history::status(root));
    Ok(())
}

fn config_lock(root: &Path) -> Result<Lock, &'static str> {
    lock_config(root, false)
}

fn lock_config(root: &Path, nonblocking: bool) -> Result<Lock, &'static str> {
    Lock::exclusive(
        &root.join("var/run/wrt-proxy-wecom-config.lock"),
        nonblocking,
    )
    .map_err(|_| "无法锁定企微配置。")
}

fn read_config_bytes(input: impl Read) -> Result<Vec<u8>, &'static str> {
    let mut bytes = Vec::new();
    input
        .take(4097)
        .read_to_end(&mut bytes)
        .map_err(|_| CONFIG_ERROR)?;
    if bytes.len() > 4096 {
        return Err(CONFIG_ERROR);
    }
    Ok(bytes)
}

fn config(bytes: &[u8]) -> Result<Config, &'static str> {
    let text = std::str::from_utf8(bytes).map_err(|_| CONFIG_ERROR)?.trim();
    if text.starts_with("https://") {
        return webhook_config(text.to_owned());
    }
    if let Ok(value) = serde_json::from_slice::<WebhookConfig>(bytes) {
        return webhook_config(value.webhook);
    }
    let mut value: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| CONFIG_ERROR)?;
    let actions = Rules::parse(
        value
            .as_object_mut()
            .and_then(|fields| fields.remove("actions")),
    )?;
    let data = BotConfig {
        actions,
        ..serde_json::from_value(value).map_err(|_| CONFIG_ERROR)?
    };
    if [&data.bot_id, &data.secret, &data.user_id]
        .iter()
        .any(|value| !valid_id(value))
        || data.group.as_ref().is_some_and(|group| {
            !valid_id(&group.chat_id)
                || !valid_bot_name(&group.bot_name)
                || group.member_ids.is_empty()
                || group.member_ids.iter().any(|id| !valid_id(id))
        })
    {
        return Err(CONFIG_ERROR);
    }
    if let Some(webhook) = &data.webhook {
        validate_webhook(webhook)?;
    }
    Ok(Config::Bot(data))
}

fn valid_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 512 && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn valid_bot_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.trim() == name
        && !name.chars().any(char::is_control)
}

fn webhook_config(webhook: String) -> Result<Config, &'static str> {
    validate_webhook(&webhook)?;
    Ok(Config::Webhook(WebhookConfig { webhook }))
}

fn validate_webhook(webhook: &str) -> Result<(), &'static str> {
    let valid = webhook
        .strip_prefix("https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=")
        .is_some_and(|key| {
            (1..=128).contains(&key.len())
                && key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        });
    if valid {
        Ok(())
    } else {
        Err("请输入企微群机器人的完整 HTTPS Webhook 地址。")
    }
}

fn load(root: &Path) -> Result<Config, &'static str> {
    config(&read_config_bytes(private_file(&root.join(CONFIG))?)?)
}

fn private_file(path: &Path) -> Result<File, &'static str> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| CONFIG_ERROR)?;
    let metadata = file.metadata().map_err(|_| CONFIG_ERROR)?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        return Err("企微配置必须是仅所有者可读写的文件。");
    }
    Ok(file)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn format_time(root: &Path, epoch: u64) -> String {
    super::time::router_time(root, epoch, c"%Y-%m-%d %H:%M:%S %z")
        .unwrap_or_else(|| epoch.to_string())
}

fn stored_time(root: &Path, text: &str) -> String {
    super::time::parse_saved_timestamp(text)
        .map_or_else(|| text.into(), |time| format_time(root, time))
}

fn valid_device_name(name: &str) -> bool {
    (1..=16).contains(&name.chars().count())
        && !name.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The name set with `wecom name`, or 路由器 when none is set.
pub(super) fn device_name(root: &Path) -> String {
    fs::read_to_string(root.join(DEVICE_NAME))
        .ok()
        .map(|text| text.trim_end_matches('\n').to_owned())
        .filter(|name| valid_device_name(name))
        .unwrap_or_else(|| DEFAULT_DEVICE_NAME.into())
}

fn replace(path: &Path, bytes: &[u8], mode: u32) -> Result<(), &'static str> {
    let error = "无法保存企微服务文件。";
    let mut draft =
        TempFile::new(path.parent().ok_or(error)?, ".wrt-proxy-wecom").map_err(|_| error)?;
    draft.file().write_all(bytes).map_err(|_| error)?;
    draft
        .file()
        .set_permissions(Permissions::from_mode(mode))
        .map_err(|_| error)?;
    draft.file().sync_all().map_err(|_| error)?;
    fs::rename(draft.path(), path).map_err(|_| error)
}

fn managed_init(init: &Path) -> Result<bool, &'static str> {
    match fs::symlink_metadata(init) {
        Ok(metadata)
            if metadata.is_file()
                && metadata.len() <= 4096
                && fs::read(init).is_ok_and(|bytes| {
                    bytes.starts_with(b"#!/bin/sh /etc/rc.common\n# wrt-proxy-wecom managed\n")
                }) =>
        {
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        _ => Err("已有同名企微启动脚本，请核对其来源。"),
    }
}

fn install_init(init: &Path) -> Result<(), &'static str> {
    if !managed_init(init)? || !fs::read(init).is_ok_and(|bytes| bytes == INIT_SCRIPT) {
        replace(init, INIT_SCRIPT, 0o755)?;
    }
    Ok(())
}

fn init_action(root: &Path, init: &Path, action: &str) -> bool {
    quiet(
        Command::new("/bin/sh")
            .arg(root.join("etc/rc.common"))
            .arg(init)
            .arg(action),
    )
}

fn quiet(command: &mut Command) -> bool {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn tls_ready(root: &Path) -> Result<(), &'static str> {
    if !root.join(CERTS).is_file() {
        return Err("企微 TLS 需要 OpenSSL 命令与系统 CA 证书（openssl-util、ca-bundle）。");
    }
    let flags = Command::new("openssl")
        .args(["s_client", "-help"])
        .stdin(Stdio::null())
        .output();
    if flags.is_ok_and(|output| {
        output.status.success()
            && [b"-verify_hostname".as_slice(), b"-verify_return_error"]
                .iter()
                .all(|flag| {
                    [&output.stdout, &output.stderr]
                        .iter()
                        .any(|bytes| bytes.windows(flag.len()).any(|part| part == *flag))
                })
    }) {
        Ok(())
    } else {
        Err("企微 TLS 需要支持主机名校验的 OpenSSL 命令（openssl-util）。")
    }
}

pub(super) fn vpn_stop_intent(root: &Path, stopped: bool) {
    if root.join(CONFIG).is_file() {
        let path = root.join(VPN_STOP);
        if stopped {
            let _ = replace(&path, b"", 0o600);
        } else {
            let _ = fs::remove_file(path);
        }
    }
}
