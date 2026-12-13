use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{
    BotConfig, CONFIG, Config, GroupConfig, config_lock, init_action, load, lock_config, now,
    private_file, read_config_bytes, replace, service_status, valid_bot_name, valid_id,
};

const PATH: &str = "var/run/wrt-proxy-wecom.binding";
const TTL: u64 = 180;
const EXPIRED: &str = "没有有效的群绑定请求，请重新运行 wecom bind start。";
const USAGE: &str = "用法：wrt-proxy wecom bind start <机器人名称> | status | confirm <群 ID> [成员 User ID...] | cancel";

pub(super) fn summary(root: &Path, members: Option<usize>) -> String {
    if let Ok(ticket) = Ticket::load(root) {
        if ticket.chat_id.is_some() {
            return "候选群待本机确认".into();
        }
        return "等待目标群提交绑定码".into();
    }
    members.map_or_else(|| "未绑定".into(), |count| format!("已授权 {count} 名成员"))
}

#[derive(Deserialize, Serialize)]
struct Ticket {
    started: u64,
    code: String,
    bot_name: String,
    chat_id: Option<String>,
}

pub(super) fn run(root: &Path, init: &Path, args: &[&str]) -> Result<(), &'static str> {
    let _lock = config_lock(root)?;
    match args {
        [] => println!("{USAGE}"),
        ["start", bot_name] if valid_bot_name(bot_name) => {
            bot(root)?;
            let mut random = [0_u8; 8];
            File::open("/dev/urandom")
                .and_then(|mut file| file.read_exact(&mut random))
                .map_err(|_| "无法生成群绑定码。")?;
            let ticket = Ticket {
                started: now(),
                code: format!("{:016x}", u64::from_ne_bytes(random)),
                bot_name: (*bot_name).into(),
                chat_id: None,
            };
            ticket.save(root)?;
            println!(
                "请由当前授权管理员在目标群发送（{TTL} 秒内）：\n@{bot_name} 绑定 {}",
                ticket.code
            );
        }
        ["status"] => {
            let ticket = Ticket::load(root)?;
            if let Some(chat) = ticket.chat_id {
                println!("候选群 ID：{chat}\n请在路由器终端确认群 ID 和成员名单。");
            } else {
                println!("等待授权管理员在目标群提交绑定码。");
            }
        }
        ["confirm", chat_id, members @ ..] => {
            let ticket = Ticket::load(root)?;
            if !valid_id(chat_id) || ticket.chat_id.as_deref() != Some(chat_id) {
                return Err("群 ID 与候选群不一致，请检查 wecom bind status。");
            }
            if members.iter().any(|member| !valid_id(member)) {
                return Err("成员 User ID 无效。");
            }
            let mut bot = bot(root)?;
            let member_ids = if members.is_empty() {
                vec![bot.user_id.clone()]
            } else {
                members.iter().map(|member| (*member).to_owned()).collect()
            };
            bot.group = Some(GroupConfig {
                chat_id: (*chat_id).into(),
                bot_name: ticket.bot_name,
                member_ids,
            });
            let bytes = serde_json::to_vec(&bot).map_err(|_| "无法保存群授权。")?;
            if bytes.len() > 4096 {
                return Err("企微配置超过 4096 字节。");
            }
            let (_, running) = service_status(root, init)?;
            discard(root)?;
            replace(&root.join(CONFIG), &bytes, 0o600)?;
            if running && !init_action(root, init, "restart") {
                return Err("群授权已保存。企微服务重启失败，请运行 wecom enable。");
            }
            println!("群授权已保存。");
        }
        ["cancel"] => {
            discard(root)?;
            println!("群绑定已取消。");
        }
        _ => return Err(USAGE),
    }
    Ok(())
}

pub(super) fn capture(
    root: &Path,
    active: &BotConfig,
    user: &str,
    chat_id: &str,
    text: &str,
) -> Option<&'static str> {
    if user != active.user_id || !text.contains("绑定 ") || !valid_id(chat_id) {
        return None;
    }
    // A daemon callback never waits behind a CLI request that may restart it.
    let _lock = lock_config(root, true).ok()?;
    let mut ticket = Ticket::load(root).ok()?;
    if ticket.chat_id.is_some()
        || super::session::after_mention(text, &ticket.bot_name)?.strip_prefix("绑定 ")?
            != ticket.code
    {
        return None;
    }
    let current = bot(root).ok()?;
    if current.bot_id != active.bot_id
        || current.user_id != active.user_id
        || current.secret != active.secret
    {
        return None;
    }
    ticket.chat_id = Some(chat_id.into());
    ticket.save(root).ok()?;
    Some("已收到群绑定请求，请在路由器终端确认。")
}

fn bot(root: &Path) -> Result<BotConfig, &'static str> {
    match load(root)? {
        Config::Bot(bot) => Ok(bot),
        Config::Webhook(_) => Err("群绑定需要配置企微智能机器人长连接。"),
    }
}

impl Ticket {
    fn load(root: &Path) -> Result<Self, &'static str> {
        let file = private_file(&root.join(PATH)).map_err(|_| EXPIRED)?;
        let bytes = read_config_bytes(file).map_err(|_| EXPIRED)?;
        let ticket: Self = serde_json::from_slice(&bytes).map_err(|_| EXPIRED)?;
        if now()
            .checked_sub(ticket.started)
            .is_none_or(|age| age >= TTL)
        {
            return Err(EXPIRED);
        }
        Ok(ticket)
    }

    fn save(&self, root: &Path) -> Result<(), &'static str> {
        let bytes = serde_json::to_vec(self).map_err(|_| "无法保存群绑定请求。")?;
        replace(&root.join(PATH), &bytes, 0o600)
    }
}

pub(super) fn discard(root: &Path) -> Result<(), &'static str> {
    match fs::remove_file(root.join(PATH)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("无法清除群绑定请求。"),
    }
}
