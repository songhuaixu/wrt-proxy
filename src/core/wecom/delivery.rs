use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use sha2::{Digest, Sha256};

use super::status::Delivery;
use super::{BotConfig, Config, ONLINE, config_lock, load, now, private_file, replace};

pub(super) use crate::core::notifications::Outcome;
use crate::core::notifications::Route;
pub(super) type Outbox = crate::core::notifications::Outbox<Delivery, Destination>;
pub(super) type Attempt = crate::core::notifications::Attempt<Delivery, Destination>;

const PATH: &str = "etc/wrt-proxy-wecom-alert-mode";
const USAGE: &str = "用法：wrt-proxy wecom alerts [text|cards|cards-with-webhook|cards-both]";
const TEST_REQUEST: &str = "var/run/wrt-proxy-wecom.card-test";

fn mute_path(root: &Path, service: usize) -> std::path::PathBuf {
    root.join(format!("etc/wrt-proxy-wecom-muted-{service}"))
}

pub(super) fn muted_until(root: &Path, service: usize) -> Option<u64> {
    let file = private_file(&mute_path(root, service)).ok()?;
    let mut value = String::new();
    file.take(24).read_to_string(&mut value).ok()?;
    let expires: u64 = value.parse().ok()?;
    (expires > now()).then_some(expires)
}

pub(super) fn mute(root: &Path, service: usize) -> Result<(), &'static str> {
    let _lock = config_lock(root)?;
    if muted_until(root, service).is_none() {
        let until = now() + 30 * 60;
        replace(
            &mute_path(root, service),
            until.to_string().as_bytes(),
            0o600,
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum Mode {
    Text,
    Cards,
    CardsWithWebhook,
    CardsBoth,
}

impl Mode {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Text => "文字",
            Self::Cards => "卡片",
            Self::CardsWithWebhook => "卡片，群 Webhook 备用",
            Self::CardsBoth => "卡片，发送到群和私聊",
        }
    }
}

fn fallback_binding(config: &BotConfig) -> Option<String> {
    let group = config.group.as_ref()?;
    let webhook = config.webhook.as_ref()?;
    let mut digest = Sha256::new();
    digest.update(&config.bot_id);
    digest.update([0]);
    digest.update(&group.chat_id);
    digest.update([0]);
    digest.update(webhook);
    Some(format!(
        "cards-with-webhook {}",
        crate::core::lower_hex(&digest.finalize())
    ))
}

pub(super) fn mode(root: &Path, config: &BotConfig) -> Mode {
    let Ok(file) = private_file(&root.join(PATH)) else {
        return Mode::Text;
    };
    let mut stored = String::new();
    if file.take(128).read_to_string(&mut stored).is_err() {
        return Mode::Text;
    }
    if stored == "cards" {
        return Mode::Cards;
    }
    if stored == "cards-both" && config.group.is_some() {
        return Mode::CardsBoth;
    }
    if fallback_binding(config).as_deref() == Some(stored.as_str()) {
        return Mode::CardsWithWebhook;
    }
    Mode::Text
}

pub(super) fn configure(root: &Path, args: &[&str]) -> Result<(), &'static str> {
    let _lock = config_lock(root)?;
    let config = load(root)?;
    let needs_bot = "卡片告警需要已配置的企微智能机器人。";
    match args {
        [] => {
            let selected = match &config {
                Config::Bot(bot) => mode(root, bot),
                _ => Mode::Text,
            };
            println!("告警方式：{}", selected.label());
            return Ok(());
        }
        ["text"] => match fs::remove_file(root.join(PATH)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("无法恢复企微文字告警设置。"),
        },
        ["cards"] => {
            if !matches!(config, Config::Bot(_)) {
                return Err(needs_bot);
            }
            replace(&root.join(PATH), b"cards", 0o600)?;
        }
        ["cards-both"] => {
            if !matches!(config, Config::Bot(ref bot) if bot.group.is_some()) {
                return Err("同时投递需要已配置的智能机器人和已绑定的群。");
            }
            replace(&root.join(PATH), b"cards-both", 0o600)?;
        }
        ["cards-with-webhook"] => {
            let Config::Bot(bot) = config else {
                return Err(needs_bot);
            };
            let stored =
                fallback_binding(&bot).ok_or("请先绑定目标群，并配置同一群的 Webhook。")?;
            replace(&root.join(PATH), stored.as_bytes(), 0o600)?;
        }
        _ => return Err(USAGE),
    }
    println!("已保存告警方式。运行 wrt-proxy wecom enable 加载。");
    Ok(())
}

pub(super) fn schedule_test(root: &Path) -> Result<(), &'static str> {
    let _lock = config_lock(root)?;
    if !matches!(load(root)?, Config::Bot(_)) || !root.join(ONLINE).is_file() {
        return Err("请先启用智能机器人并确认长连接在线。");
    }
    if root.join(TEST_REQUEST).is_file() {
        if read_test(root).is_some() {
            return Err("已有告警卡测试等待发送。");
        }
        fs::remove_file(root.join(TEST_REQUEST)).map_err(|_| "无法清理已过期的告警卡测试。")?;
    }
    let reference = format!("test-{}-{}", now(), std::process::id());
    replace(&root.join(TEST_REQUEST), reference.as_bytes(), 0o600)?;
    println!("告警卡测试已排队，事件编号 {reference}。请在企微查看。");
    Ok(())
}

fn read_test(root: &Path) -> Option<String> {
    let file = private_file(&root.join(TEST_REQUEST)).ok()?;
    let age = file.metadata().ok()?.modified().ok()?.elapsed().ok()?;
    if age > Duration::from_secs(90) {
        return None;
    }
    let mut reference = String::new();
    file.take(50).read_to_string(&mut reference).ok()?;
    let valid = reference.strip_prefix("test-").is_some_and(|id| {
        !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit() || byte == b'-')
    });
    valid.then_some(reference)
}

pub(super) fn take_test(root: &Path) -> Option<Delivery> {
    if !root.join(TEST_REQUEST).is_file() {
        return None;
    }
    let _lock = config_lock(root).ok()?;
    let queued = read_test(root);
    fs::remove_file(root.join(TEST_REQUEST)).ok()?;
    Some(Delivery {
        service: 2,
        reference: queued?,
        text: "测试告警 · 企微卡片投递检查。路由器业务无需处理。".into(),
        outage: None,
    })
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Destination {
    Bot {
        chat_id: String,
        group: bool,
        card: bool,
    },
    Webhook(String),
}

pub(super) struct Plan {
    pub(super) routes: Vec<Route<Destination>>,
    pub(super) sample_routes: Vec<Route<Destination>>,
}

impl Plan {
    pub(super) fn new(config: &BotConfig, mode: Mode) -> Self {
        let private = Destination::Bot {
            chat_id: config.user_id.clone(),
            group: false,
            card: true,
        };
        let default_card = config.group.as_ref().map_or_else(
            || private.clone(),
            |group| Destination::Bot {
                chat_id: group.chat_id.clone(),
                group: true,
                card: true,
            },
        );
        let webhook = config
            .webhook
            .as_ref()
            .map(|url| Destination::Webhook(url.clone()));
        let mut sample_routes = vec![Route {
            recipient: default_card.clone(),
            backup: None,
        }];
        if matches!(mode, Mode::CardsBoth) && default_card != private {
            sample_routes.push(Route {
                recipient: private,
                backup: None,
            });
        }
        let routes = match mode {
            Mode::Text => vec![Route {
                recipient: webhook.clone().unwrap_or_else(|| Destination::Bot {
                    chat_id: config.user_id.clone(),
                    group: false,
                    card: false,
                }),
                backup: None,
            }],
            Mode::CardsWithWebhook => vec![Route {
                recipient: default_card,
                backup: webhook,
            }],
            _ => sample_routes.clone(),
        };
        Self {
            routes,
            sample_routes,
        }
    }

    pub(super) fn can_send_offline(&self) -> bool {
        self.routes.iter().any(|route| {
            matches!(route.recipient, Destination::Webhook(_)) || route.backup.is_some()
        })
    }
}
