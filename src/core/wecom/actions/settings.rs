use std::path::Path;

use super::{ACTIONS, ActionId, Permission};
use crate::core::services::vpn_installed;
use crate::core::wecom::{
    BotConfig, CONFIG, Config, config_lock, init_action, load, replace, service_status,
};

const USAGE: &str = "用法：wrt-proxy wecom actions [set <动作 ID> off|admin|members]";
const UNKNOWN_ID: &str = "未知的动作 ID。运行 wrt-proxy wecom actions 查看全部动作。";
const UNKNOWN_VALUE: &str = "取值只能是 off、admin 或 members。";

pub(in crate::core::wecom) fn run(
    root: &Path,
    init: &Path,
    args: &[&str],
) -> Result<(), &'static str> {
    match args {
        [] => list(root),
        ["set", name, value] => set(root, init, name, value),
        _ => Err(USAGE),
    }
}

fn bot(root: &Path) -> Result<BotConfig, &'static str> {
    match load(root)? {
        Config::Bot(bot) => Ok(bot),
        Config::Webhook(_) => Err("动作权限需要企微智能机器人长连接。"),
    }
}

fn list(root: &Path) -> Result<(), &'static str> {
    let rules = bot(root)?.actions;
    let vpn = vpn_installed(root);
    let rows: Vec<[&str; 4]> = ACTIONS
        .iter()
        .map(|spec| {
            let current = if spec.vpn && !vpn {
                Permission::Off
            } else {
                rules.get(spec.id)
            };
            [spec.name, spec.label, current.name(), spec.default.name()]
        })
        .collect();
    let header = ["ID", "说明", "当前值", "默认值"];
    let widths: Vec<usize> = (0..header.len())
        .map(|column| {
            std::iter::once(&header)
                .chain(&rows)
                .map(|row| width(row[column]))
                .max()
                .unwrap_or(0)
        })
        .collect();
    for row in std::iter::once(&header).chain(&rows) {
        let line: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, size)| format!("{cell}{}", " ".repeat(size - width(cell))))
            .collect();
        println!("{}", line.join("  ").trim_end());
    }
    if !vpn {
        println!("未安装 l2tp-ipsec-client：内网 VPN 动作按 off 处理，安装后按配置生效。");
    }
    Ok(())
}

fn width(text: &str) -> usize {
    text.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum()
}

fn set(root: &Path, init: &Path, name: &str, value: &str) -> Result<(), &'static str> {
    let id = ActionId::parse(name).ok_or(UNKNOWN_ID)?;
    let permission = Permission::parse(value).ok_or(UNKNOWN_VALUE)?;
    let _lock = config_lock(root)?;
    let current = bot(root)?;
    let updated = BotConfig {
        actions: current.actions.with(id, permission),
        ..current
    };
    let bytes = serde_json::to_vec(&updated).map_err(|_| "无法保存动作设置。")?;
    if bytes.len() > 4096 {
        return Err("企微配置超过 4096 字节。");
    }
    let (_, running) = service_status(root, init)?;
    replace(&root.join(CONFIG), &bytes, 0o600)?;
    if running && !init_action(root, init, "restart") {
        return Err("动作设置已保存。企微服务重启失败，请运行 wecom enable。");
    }
    println!(
        "已将 {name} 设为 {value}。{}",
        if running {
            "企微服务已重新加载。"
        } else {
            "企微服务未运行，下次启动时生效。"
        }
    );
    Ok(())
}
