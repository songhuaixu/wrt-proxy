use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::core::{nodes::group_current, time::local_time};

use super::usage::{EPOCH_MAX, provider_updated_at, url_key};
use super::{
    ActiveProfile, Controller, Environment, active_profile, config_url, running, valid_name,
    write_json, write_private,
};

const OUTPUT_ERROR: &str = "无法输出订阅信息。";

pub(super) enum List {
    Names,
    Details,
    Json,
    Summaries,
}

pub(super) fn list(
    env: &Environment<'_>,
    output: &mut impl Write,
    format: List,
) -> Result<(), String> {
    let active = active_profile(&env.current)?;
    let mut standby = Vec::new();
    if let Ok(entries) = fs::read_dir(&env.store) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str().and_then(|name| name.strip_suffix(".url")) else {
                continue;
            };
            if name != active.name && valid_name(name) && entry.path().is_file() {
                standby.push(name.to_owned());
            }
        }
        standby.sort_unstable();
    }

    if matches!(format, List::Json | List::Summaries) {
        let profiles: Vec<&str> = std::iter::once(active.name.as_str())
            .chain(standby.iter().map(String::as_str))
            .collect();
        if matches!(format, List::Summaries) {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|value| value.as_secs());
            let summaries: Vec<_> = profiles
                .iter()
                .filter_map(|name| local_summary(env, name, *name == active.name, now))
                .collect();
            return write_json(
                output,
                &serde_json::json!({
                    "active": active.name,
                    "profiles": profiles,
                    "summaries": summaries,
                }),
            );
        }
        return write_json(
            output,
            &serde_json::json!({"active": active.name, "profiles": profiles}),
        );
    }

    writeln!(output, "{} (active)", active.name).map_err(|_| OUTPUT_ERROR)?;
    if matches!(format, List::Details) {
        print_details(env, &active.name, Some(&active), output)?;
    }
    for name in standby {
        writeln!(output, "{name}").map_err(|_| OUTPUT_ERROR)?;
        if matches!(format, List::Details) {
            print_details(env, &name, None, output)?;
        }
    }
    Ok(())
}

pub(super) fn read_import(input: impl Read) -> Result<String, String> {
    let mut line = String::new();
    BufReader::new(input.take(4098))
        .read_line(&mut line)
        .map_err(|_| "未读取到订阅统计。")?;
    if line.pop() != Some('\n') {
        return Err("未读取到订阅统计。".into());
    }
    Ok(line)
}

pub(super) fn import(env: &Environment<'_>, name: &str, line: &str) -> Result<String, String> {
    let active = active_profile(&env.current)?;
    let key = profile_key(env, name, name == active.name).ok_or("找不到指定订阅。")?;
    let error = "订阅统计格式错误，或与指定订阅不匹配。";
    let mut fields = line.split_ascii_whitespace();
    if fields.next() != Some(key.as_str()) {
        return Err(error.into());
    }
    let record = Record::parse("clash", fields).ok_or(error)?;
    if record.sampled == 0
        || record.sampled > EPOCH_MAX
        || record.expire > EPOCH_MAX
        || record.upload.is_none()
        || record.download.is_none()
        || record.total.is_none()
    {
        return Err(error.into());
    }
    let path = env.store.join(format!(".info-{key}"));
    if Record::read(&path).is_some_and(|previous| previous.sampled > record.sampled) {
        return Ok(format!("{name} 已有更新的订阅统计。"));
    }
    env.prepare_store()?;
    let content = format!(
        "clash {} {} {} {} {}\n",
        record.sampled,
        record.upload.unwrap_or_default(),
        record.download.unwrap_or_default(),
        record.total.unwrap_or_default(),
        record.expire,
    );
    write_private(&path, content.as_bytes()).map_err(|_| "无法保存订阅统计。")?;
    Ok(format!("已保存 {name} 的订阅统计。"))
}

#[derive(Serialize)]
struct Summary<'a> {
    name: &'a str,
    used: String,
    total: String,
    expires: Option<String>,
    exhausted: bool,
    expired: bool,
}

fn local_summary<'a>(
    env: &Environment<'_>,
    name: &'a str,
    active: bool,
    now: Option<u64>,
) -> Option<Summary<'a>> {
    let key = profile_key(env, name, active)?;
    let record = Record::read(&env.store.join(format!(".info-{key}")))?;
    let used = record.used();
    let total = record.capacity();
    let expiry = (0 < record.expire && record.expire <= EPOCH_MAX).then_some(record.expire);
    Some(Summary {
        name,
        used: format_size(used),
        total: format_size(total),
        expires: expiry.and_then(|value| {
            local_time(value, c"%Y-%m-%d")
                .or_else(|| format_date(value).get(..10).map(str::to_owned))
        }),
        exhausted: used.zip(total).is_some_and(|(used, cap)| used >= cap),
        expired: now.zip(expiry).is_some_and(|(now, expiry)| now >= expiry),
    })
}

#[derive(Serialize)]
struct Details {
    updated: String,
    updated_info: Option<String>,
    total: String,
    used: String,
    remaining: String,
    expires: String,
    sampled: Option<String>,
    sample_source: &'static str,
    node: Option<String>,
}

pub(super) fn detail(
    env: &Environment<'_>,
    name: &str,
    output: &mut impl Write,
) -> Result<(), String> {
    let active = active_profile(&env.current)?;
    let current = (name == active.name).then_some(&active);
    if current.is_none() && !env.profile_file(name, "url").is_file() {
        return Err("找不到此订阅，请刷新列表。".into());
    }
    write_json(output, &load_details(env, name, current, false))
}

fn load_details(
    env: &Environment<'_>,
    name: &str,
    active: Option<&ActiveProfile>,
    include_node: bool,
) -> Details {
    let key = profile_key(env, name, active.is_some());
    let record = key
        .as_ref()
        .and_then(|key| Record::read(&env.store.join(format!(".info-{key}"))))
        .unwrap_or_default();
    let mut updated = key
        .and_then(|key| read_timestamp(&env.store.join(format!(".updated-{key}"))))
        .unwrap_or_default();
    let mut node = None;
    if let Some(active) = active.filter(|_| running())
        && let Ok(controller) = Controller::from_config(&env.base)
    {
        if include_node {
            node = group_current(&env.base, "PROXY").ok();
        }
        if active.ready
            && let Some(live) = provider_updated_at(&controller)
        {
            updated = live;
        }
    }
    let (timestamp, source) = if updated > 0 {
        (updated, "Mihomo")
    } else if record.sampled > 0 && !record.router {
        (record.sampled, "Clash Verge")
    } else {
        (0, "")
    };
    let used = record.used();
    let cap = record.capacity();
    let remaining = cap.zip(used).map(|(cap, used)| cap.saturating_sub(used));
    Details {
        updated: format_date(timestamp),
        updated_info: (timestamp != 0).then(|| format!("{}，{source}", format_age(timestamp))),
        total: format_size(cap),
        used: format_size(used),
        remaining: format_size(remaining),
        expires: format_date(record.expire),
        sampled: (record.sampled > 0).then(|| format_date(record.sampled)),
        sample_source: if record.router {
            "订阅服务商"
        } else {
            "Clash Verge"
        },
        node,
    }
}

fn print_details(
    env: &Environment<'_>,
    name: &str,
    active: Option<&ActiveProfile>,
    output: &mut impl Write,
) -> Result<(), String> {
    let details = load_details(env, name, active, true);
    write!(output, "  节点更新时间：{}", details.updated).map_err(|_| OUTPUT_ERROR)?;
    if let Some(info) = &details.updated_info {
        write!(output, "（{info}）").map_err(|_| OUTPUT_ERROR)?;
    }
    writeln!(
        output,
        "\n  总量 {} · 已用 {} · 剩余 {}\n  到期时间：{}",
        details.total, details.used, details.remaining, details.expires,
    )
    .map_err(|_| OUTPUT_ERROR)?;
    if let Some(time) = &details.sampled {
        writeln!(
            output,
            "  流量统计时间：{time}（{}）",
            details.sample_source
        )
        .map_err(|_| OUTPUT_ERROR)?;
    }
    if active.is_some() {
        writeln!(
            output,
            "  当前节点：{}",
            details.node.as_deref().unwrap_or("暂不可用")
        )
        .map_err(|_| OUTPUT_ERROR)?;
    }
    Ok(())
}

fn profile_key(env: &Environment<'_>, name: &str, is_active: bool) -> Option<String> {
    let url = if is_active {
        config_url(&env.base)?
    } else {
        fs::read_to_string(env.profile_file(name, "url")).ok()?
    };
    let url = url.trim_end_matches('\n');
    (!url.is_empty()).then(|| url_key(url))
}

pub(in crate::core) struct UsageAlert {
    pub(in crate::core) key: String,
    pub(in crate::core) name: String,
    pub(in crate::core) sampled: u64,
    pub(in crate::core) expiry: Option<u64>,
    pub(in crate::core) amounts: Option<(u64, u64)>,
}

pub(super) fn alert_usage(env: &Environment<'_>) -> Option<UsageAlert> {
    let name = active_profile(&env.current).ok()?.name;
    let key = profile_key(env, &name, true)?;
    let record = Record::read(&env.store.join(format!(".info-{key}")))?;
    Some(UsageAlert {
        key,
        name,
        sampled: record.sampled,
        expiry: (0 < record.expire && record.expire <= EPOCH_MAX).then_some(record.expire),
        amounts: record.used().zip(record.capacity()),
    })
}

pub(super) fn sample_time(env: &Environment<'_>, name: &str) -> Option<u64> {
    let active = active_profile(&env.current).ok()?;
    let key = profile_key(env, name, active.name == name)?;
    let record = Record::read(&env.store.join(format!(".info-{key}")))?;
    (record.sampled > 0).then_some(record.sampled)
}

fn read_timestamp(path: &Path) -> Option<u64> {
    let value = fs::read_to_string(path).ok()?;
    bounded_number(value.trim())
}

#[derive(Default)]
struct Record {
    router: bool,
    sampled: u64,
    upload: Option<u64>,
    download: Option<u64>,
    total: Option<u64>,
    expire: u64,
}

impl Record {
    fn used(&self) -> Option<u64> {
        self.upload.zip(self.download).map(|(up, down)| up + down)
    }

    fn capacity(&self) -> Option<u64> {
        self.total.filter(|&total| total > 0)
    }

    fn read(path: &Path) -> Option<Self> {
        let content = fs::read_to_string(path).ok()?;
        let line = content.lines().next()?;
        let mut fields = line.split_ascii_whitespace();
        Self::parse(fields.next()?, fields)
    }

    fn parse<'a>(source: &str, mut fields: impl Iterator<Item = &'a str>) -> Option<Self> {
        let record = Self {
            router: source == "router",
            sampled: bounded_number(fields.next()?)?,
            upload: bounded_number(fields.next()?),
            download: bounded_number(fields.next()?),
            total: bounded_number(fields.next()?),
            expire: bounded_number(fields.next()?)?,
        };
        fields.next().is_none().then_some(record)
    }
}

fn bounded_number(value: &str) -> Option<u64> {
    (value.len() <= 18 && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}

fn format_date(timestamp: u64) -> String {
    if timestamp > 0 && timestamp <= EPOCH_MAX {
        let spec = format!("@{timestamp}");
        let unix = timestamp.to_string();
        for (flag, value) in [("-d", spec.as_str()), ("-r", unix.as_str())] {
            if let Ok(result) = Command::new("date")
                .args([flag, value, "+%Y-%m-%d %H:%M:%S %z"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                && result.status.success()
            {
                return String::from_utf8_lossy(&result.stdout)
                    .trim_end()
                    .to_owned();
            }
        }
    }
    "未知".into()
}

fn format_age(timestamp: u64) -> String {
    let Some(elapsed) = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|now| now.as_secs().checked_sub(timestamp))
    else {
        return "设备时间待核对".into();
    };
    match elapsed {
        0..=59 => "刚刚".into(),
        60..=3599 => format!("{} 分钟前", elapsed / 60),
        3600..=86399 => format!("{} 小时 {} 分钟前", elapsed / 3600, elapsed / 60 % 60),
        _ => format!("{} 天 {} 小时前", elapsed / 86400, elapsed / 3600 % 24),
    }
}

fn format_size(amount: Option<u64>) -> String {
    let Some(amount) = amount else {
        return "未知".into();
    };
    if amount < 1024 {
        return format!("{amount} B");
    }
    let mut size = amount as f64 / 1024.0;
    for unit in ["KiB", "MiB", "GiB", "TiB"] {
        if size < 1024.0 {
            return format!("{size:.2} {unit}");
        }
        size /= 1024.0;
    }
    format!("{size:.2} PiB")
}
