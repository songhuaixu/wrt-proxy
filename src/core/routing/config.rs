use std::fs::{self, DirBuilder};
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

use crate::core::router::{Lock, TempFile};
use crate::core::subscription::{groups, transaction};

use super::{AUTO, FLAG, enabled};

const SHAPE: &str = "仅支持原有 PROXY url-test、单 primary 订阅和无嵌套成员，未改变配置。";
const COLLISION: &str = "WRT-AUTO 与已有节点、provider 或策略组重名，未改变配置。";
const RUNTIME: &str = "无法更新选路运行配置。";

/// Changes only the managed PROXY group in a generated runtime; the base config is untouched.
pub(in crate::core) fn configure(config: &mut Value) -> Result<(), String> {
    if !config["rules"]
        .as_array()
        .is_some_and(|rules| rules.iter().any(|rule| rule == "MATCH,PROXY"))
    {
        return Err(SHAPE.into());
    }
    if config["proxy-providers"].get(AUTO).is_some()
        || config["proxies"]
            .as_array()
            .is_some_and(|nodes| nodes.iter().any(|node| node["name"] == AUTO))
    {
        return Err(COLLISION.into());
    }
    let groups = config["proxy-groups"].as_array().ok_or(SHAPE)?;
    let mut proxy = groups.iter().filter(|group| group["name"] == "PROXY");
    let group = proxy.next().ok_or(SHAPE)?;
    if proxy.next().is_some() {
        return Err(SHAPE.into());
    }
    if group.get("filter").is_some()
        || group.get("exclude-type").is_some()
        || group
            .get("exclude-filter")
            .is_some_and(|filter| filter != groups::INFO_NODE_FILTER)
    {
        return Err("仅支持默认受管候选过滤，未改变配置。".into());
    }
    let primary = config["proxy-providers"]["primary"]
        .as_object()
        .ok_or(SHAPE)?;
    if primary.get("type").and_then(Value::as_str) != Some("http") {
        return Err(SHAPE.into());
    }
    if let Some(check) = primary.get("health-check")
        && (check["enable"] != true
            || check["interval"].as_u64().is_none_or(|value| value == 0)
            || check["url"]
                .as_str()
                .is_none_or(|url| !url.starts_with("https://") && !url.starts_with("http://")))
    {
        return Err("primary 订阅需要已启用的定时健康检查。".into());
    }
    let existing = groups.iter().find(|group| group["name"] == AUTO);
    if let Some(inner) = existing {
        if group["type"] == "select"
            && group["proxies"]
                .as_array()
                .is_some_and(|members| members.first() == Some(&json!(AUTO)))
            && inner["type"] == "select"
            && inner["hidden"] == true
            && inner["use"] == json!(["primary"])
            && inner["exclude-filter"] == group["exclude-filter"]
            && group["use"] == json!(["primary"])
            && inner.get("proxies").is_none()
            && inner.get("filter").is_none()
            && inner.get("exclude-type").is_none()
            && primary.contains_key("health-check")
            && groups.iter().filter(|group| group["name"] == AUTO).count() == 1
        {
            return Ok(());
        }
        return Err(COLLISION.into());
    }
    if group["type"] != "url-test"
        || group["use"] != json!(["primary"])
        || group.get("include-all").is_some()
        || group.get("include-all-providers").is_some()
        || group.get("include-all-proxies").is_some()
    {
        return Err(SHAPE.into());
    }
    let explicit = group["proxies"].as_array();
    let group_names: Vec<_> = groups
        .iter()
        .filter_map(|other| other["name"].as_str())
        .collect();
    if explicit.is_some_and(|members| {
        members.iter().any(|member| {
            member.as_str().is_none_or(|name| {
                group_names.contains(&name) || groups::BUILTIN.contains(&name) || name == AUTO
            })
        })
    }) {
        return Err(SHAPE.into());
    }
    let url = group["url"]
        .as_str()
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
        .ok_or(SHAPE)?;
    let interval = group["interval"]
        .as_u64()
        .filter(|interval| *interval > 0)
        .ok_or(SHAPE)?;
    let health = (!primary.contains_key("health-check")).then(|| {
        let mut check = json!({"enable":true, "url":url, "interval":interval, "lazy":false});
        for key in ["timeout", "expected-status"] {
            if let Some(value) = group.get(key) {
                check[key] = value.clone();
            }
        }
        check
    });
    let mut outer = group.clone();
    let mut inner = json!({"name": AUTO, "type": "select", "hidden": true, "use": ["primary"]});
    for key in ["filter", "exclude-filter", "exclude-type"] {
        if let Some(value) = outer.get(key) {
            inner[key] = value.clone();
        }
    }
    if inner.get("exclude-filter").is_none() {
        inner["exclude-filter"] = json!(groups::INFO_NODE_FILTER);
        outer["exclude-filter"] = json!(groups::INFO_NODE_FILTER);
    }
    let outer_fields = outer.as_object_mut().ok_or(SHAPE)?;
    let mut members = vec![json!(AUTO)];
    if let Some(leaves) = explicit {
        members.extend(leaves.iter().cloned());
    }
    outer_fields.insert("type".into(), json!("select"));
    outer_fields.insert("proxies".into(), Value::Array(members));
    outer_fields.remove("url");
    outer_fields.remove("interval");
    outer_fields.remove("tolerance");
    outer_fields.remove("timeout");
    outer_fields.remove("expected-status");
    let groups = config["proxy-groups"].as_array_mut().ok_or(SHAPE)?;
    *groups
        .iter_mut()
        .find(|entry| entry["name"] == "PROXY")
        .ok_or(SHAPE)? = outer;
    groups.push(inner);
    if let Some(health) = health {
        config["proxy-providers"]["primary"]["health-check"] = health;
    }
    Ok(())
}

/// This owns the same lifecycle lock as network start and subscription publication.
pub(in crate::core) fn toggle(root: &Path, on: bool) -> Result<(), String> {
    let _lock = Lock::exclusive(&root.join("var/run/wrt-proxy-lifecycle.lock"), true)
        .map_err(|_| "已有分流或订阅操作正在运行。")?;
    let marker = root.join(FLAG);
    let metadata = marker.symlink_metadata();
    if metadata
        .as_ref()
        .is_ok_and(|metadata| !metadata.file_type().is_file())
    {
        return Err("选路开关不是普通文件，未改变配置。".into());
    }
    if metadata.is_err_and(|error| error.kind() != std::io::ErrorKind::NotFound) {
        return Err("无法读取选路开关，未改变配置。".into());
    }
    if enabled(root) == on {
        return Ok(());
    }
    let base = root.join("etc/mihomo/config.json");
    let mut candidate: Value =
        serde_json::from_slice(&fs::read(&base).map_err(|_| "无法读取 Mihomo 基础配置。")?)
            .map_err(|_| "无法读取 Mihomo 基础配置。")?;
    if on {
        configure(&mut candidate)?;
    }
    let state = root.join("var/run/wrt-proxy");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&state)
        .map_err(|_| RUNTIME)?;
    let mut draft = TempFile::new(&state, ".routing").map_err(|_| RUNTIME)?;
    serde_json::to_writer(draft.file(), &candidate).map_err(|_| RUNTIME)?;
    if !valid(root, &base) || !valid(root, draft.path()) {
        return Err("Mihomo 配置校验失败，选路设置未改变。".into());
    }
    let running = state.join("active").is_file();
    let mut flag_backup = TempFile::new(&root.join("etc"), ".routing-flag")
        .map_err(|_| "无法准备选路开关，未改变配置。")?;
    if on {
        flag_backup
            .file()
            .write_all(b"on\n")
            .and_then(|()| flag_backup.file().sync_all())
            .and_then(|()| fs::hard_link(flag_backup.path(), &marker))
            .map_err(|_| "无法保存选路开关，未改变配置。")?;
    } else {
        fs::rename(&marker, flag_backup.path()).map_err(|_| "无法关闭选路开关，未改变配置。")?;
    }
    if running && let Err(error) = transaction::sync_routing(root) {
        let restored = if on {
            fs::remove_file(&marker)
        } else {
            fs::rename(flag_backup.path(), &marker)
        };
        return Err(if restored.is_ok() {
            format!("{error} 选路开关已恢复。")
        } else {
            format!("{error} 无法恢复选路开关，请停止分流后修复。")
        });
    }
    Ok(())
}

fn valid(root: &Path, path: &Path) -> bool {
    Command::new(root.join("usr/bin/mihomo"))
        .arg("-t")
        .arg("-d")
        .arg(root.join("etc/mihomo"))
        .arg("-f")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests;
