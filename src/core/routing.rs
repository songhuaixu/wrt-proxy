//! Rust owns the inner selector only. The outer one is always the user's choice.
use std::path::Path;

use super::nodes::Controller;
use serde_json::Value;

mod config;
mod engine;

pub(super) use config::configure;
pub(super) use engine::{Ticket, begin, failover, seed};

pub(super) const AUTO: &str = "WRT-AUTO";
pub(super) const FLAG: &str = "etc/wrt-proxy-routing";

pub(super) fn enabled(root: &Path) -> bool {
    root.join(FLAG)
        .symlink_metadata()
        .is_ok_and(|m| m.is_file())
}

fn live_mode(root: &Path) -> Option<&'static str> {
    let api = Controller::from_config(&root.join("etc/mihomo/config.json")).ok()?;
    let outer: Value = api.get_json("/proxies/PROXY", 2, "").ok()?;
    let members = outer["all"].as_array()?;
    let current = outer["now"].as_str()?;
    if outer["type"] != "Selector"
        || !members.iter().any(|v| v == AUTO)
        || !members.iter().any(|v| v == current)
    {
        return None;
    }
    if current != AUTO {
        return Some("手动固定，暂停自动切换");
    }
    let inner: Value = api.get_json("/proxies/WRT-AUTO", 2, "").ok()?;
    (inner["type"] == "Selector"
        && inner["now"].is_string()
        && inner["all"].as_array()?.contains(&inner["now"]))
    .then_some("自动选择，稳定优先")
}

pub(super) fn run(root: &Path, action: &str) -> Result<(), String> {
    match action {
        "status" => {
            if enabled(root) {
                println!(
                    "Rust 选路：已启用（{}）",
                    live_mode(root).unwrap_or("运行配置或控制器未就绪")
                );
                if let Some(result) = engine::last_result(root) {
                    println!("最近一次故障转移：{result}");
                }
            } else {
                println!("Rust 选路：未启用");
            }
        }
        "enable" | "disable" => {
            let on = action == "enable";
            config::toggle(root, on)?;
            println!("Rust 选路：{}", if on { "已启用" } else { "未启用" });
        }
        _ => return Err("用法：wrt-proxy nodes routing status|enable|disable".into()),
    }
    Ok(())
}
