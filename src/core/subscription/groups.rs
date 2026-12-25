use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use saphyr_parser::{Event, Parser, StrInput};
use serde_json::{Value, json};

const MAX_CACHE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_GROUPS: usize = 128;
const MAX_MEMBERS: usize = 512;
const MAX_LABEL_BYTES: usize = 256;
const MAX_YAML_DEPTH: usize = 64;
const INVALID_GROUPS: &str = "订阅分组格式无效或超过限制。";
pub(in crate::core) const BUILTIN: [&str; 6] = [
    "DIRECT",
    "REJECT",
    "REJECT-DROP",
    "PASS",
    "COMPATIBLE",
    "GLOBAL",
];

const AUTOMATIC_KINDS: [&str; 3] = ["url-test", "fallback", "load-balance"];
/// Subscriptions list notices (remaining traffic, expiry, mirror sites) as nodes.
/// Some of them pass the health check, so automatic groups must not pick them.
pub(in crate::core) const INFO_NODE_FILTER: &str =
    "(?i)剩余|到期|过期|重置|官网|发布页|网址|套餐|expire";

type Events<'a> = Parser<'a, StrInput<'a>>;
type Parse<T> = Result<T, &'static str>;

#[derive(Default)]
struct Group {
    name: String,
    kind: String,
    members: Vec<String>,
    hidden: bool,
    tolerance: Option<u32>,
    interval: Option<u32>,
    strategy: Option<String>,
    external_provider: bool,
}

pub(in crate::core) fn apply(
    config: &mut Value,
    base_groups: Option<&Value>,
    cache: Option<&Path>,
) -> Parse<usize> {
    let mut layout = base_groups
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut names = layout
        .iter()
        .filter_map(|g| g["name"].as_str())
        .map(str::to_owned)
        .chain(BUILTIN.map(str::to_owned))
        .chain(std::iter::once(crate::core::nodes::scores::GROUP.into()))
        .chain(
            config["proxy-providers"]
                .as_object()
                .into_iter()
                .flat_map(|providers| providers.keys().cloned()),
        )
        .chain(
            config["proxies"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p["name"].as_str())
                .map(str::to_owned),
        )
        .collect::<HashSet<_>>();
    let original = layout.len();
    let Some(cache) = cache else {
        set_layout(config, base_groups, layout, original)?;
        return Ok(0);
    };
    let groups = read_cache(cache)?;
    let health_url = config["proxy-providers"]["primary"]["health-check"]["url"]
        .as_str()
        .unwrap_or("https://www.gstatic.com/generate_204");
    let mut aliases = HashMap::new();
    for group in &groups {
        let mut label = group.name.clone();
        while !names.insert(label.clone()) {
            label = format!("订阅 · {label}");
        }
        if aliases.insert(group.name.as_str(), label).is_some() {
            return Err(INVALID_GROUPS);
        }
    }
    let mut written = HashSet::new();
    while written.len() < groups.len() {
        let before = written.len();
        for group in &groups {
            if written.contains(group.name.as_str())
                || group.members.iter().any(|name| {
                    aliases.contains_key(name.as_str()) && !written.contains(name.as_str())
                })
            {
                continue;
            }
            layout.push(render_group(group, &aliases, health_url));
            written.insert(group.name.as_str());
        }
        if written.len() == before {
            return Err("订阅分组存在循环引用。");
        }
    }
    set_layout(config, base_groups, layout, original)?;
    Ok(written.len())
}

fn set_layout(
    config: &mut Value,
    base: Option<&Value>,
    layout: Vec<Value>,
    original: usize,
) -> Parse<()> {
    let object = config.as_object_mut().ok_or(INVALID_GROUPS)?;
    if layout.len() != original || base.is_some_and(Value::is_array) {
        let layout = layout.into_iter().map(exclude_info_nodes).collect();
        object.insert("proxy-groups".into(), Value::Array(layout));
    } else if let Some(base) = base {
        object.insert("proxy-groups".into(), base.clone());
    } else {
        object.remove("proxy-groups");
    }
    Ok(())
}

/// Adds the info-node exclusion to automatic groups that draw from the
/// subscription, unless the group already carries its own exclusion.
fn exclude_info_nodes(group: Value) -> Value {
    let draws_primary = group["use"]
        .as_array()
        .is_some_and(|providers| providers.iter().any(|p| p == "primary"));
    let automatic = group["type"]
        .as_str()
        .is_some_and(|kind| AUTOMATIC_KINDS.contains(&kind));
    let Value::Object(mut fields) = group else {
        return group;
    };
    if draws_primary && automatic && !fields.contains_key("exclude-filter") {
        fields.insert("exclude-filter".into(), json!(INFO_NODE_FILTER));
    }
    Value::Object(fields)
}

fn read_cache(path: &Path) -> Parse<Vec<Group>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err("无法读取订阅缓存。"),
    };
    let mut input = String::new();
    file.take(MAX_CACHE_BYTES + 1)
        .read_to_string(&mut input)
        .map_err(|_| INVALID_GROUPS)?;
    if input.len() as u64 > MAX_CACHE_BYTES {
        return Err(INVALID_GROUPS);
    }
    if let Some((scheme, _)) = input.trim_start().split_once("://")
        && !scheme.is_empty()
        && scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-'))
    {
        return Ok(Vec::new());
    }
    let mut events = Parser::new_from_str(&input);
    let _ = next(&mut events)?;
    if !matches!(next(&mut events)?, Event::DocumentStart(_))
        || !matches!(next(&mut events)?, Event::MappingStart(..))
    {
        // URI and Base64 providers have nodes without a group layout.
        return Ok(Vec::new());
    }
    loop {
        match next(&mut events)? {
            Event::Scalar(key, ..) if key == "proxy-groups" => return read_groups(&mut events),
            Event::Scalar(..) => {
                let event = next(&mut events)?;
                skip(&mut events, event)?;
            }
            Event::MappingEnd => return Ok(Vec::new()),
            _ => return Err(INVALID_GROUPS),
        }
    }
}

fn read_groups(events: &mut Events<'_>) -> Parse<Vec<Group>> {
    let start = next(events)?;
    if !matches!(start, Event::SequenceStart(..)) {
        return if matches!(start, Event::Scalar(ref value, ..) if value.is_empty() || value == "null")
        {
            Ok(Vec::new())
        } else {
            Err(INVALID_GROUPS)
        };
    }
    let mut groups = Vec::new();
    let mut seen = 0;
    loop {
        match next(events)? {
            Event::SequenceEnd => return Ok(groups),
            Event::MappingStart(..) if seen < MAX_GROUPS => {
                seen += 1;
                let group = read_group(events)?;
                if !group.external_provider
                    && !group.members.is_empty()
                    && matches!(
                        group.kind.as_str(),
                        "select" | "url-test" | "fallback" | "load-balance"
                    )
                {
                    groups.push(group);
                }
            }
            _ => return Err(INVALID_GROUPS),
        }
    }
}

fn read_group(events: &mut Events<'_>) -> Parse<Group> {
    let mut group = Group::default();
    loop {
        let key = match next(events)? {
            Event::MappingEnd if valid_label(&group.name) => return Ok(group),
            Event::Scalar(key, ..) => key,
            _ => return Err(INVALID_GROUPS),
        };
        let value = next(events)?;
        match (key.as_ref(), value) {
            ("name", Event::Scalar(value, ..)) => group.name = value.into_owned(),
            ("type", Event::Scalar(value, ..)) => group.kind = value.into_owned(),
            ("hidden", Event::Scalar(value, ..)) => {
                group.hidden = value.eq_ignore_ascii_case("true")
            }
            ("tolerance", Event::Scalar(value, ..)) => group.tolerance = value.parse().ok(),
            ("interval", Event::Scalar(value, ..)) => group.interval = value.parse().ok(),
            ("strategy", Event::Scalar(value, ..)) => group.strategy = Some(value.into_owned()),
            ("proxies", Event::SequenceStart(..)) => loop {
                match next(events)? {
                    Event::SequenceEnd => break,
                    Event::Scalar(name, ..)
                        if valid_label(&name) && group.members.len() < MAX_MEMBERS =>
                    {
                        group.members.push(name.into_owned());
                    }
                    _ => return Err(INVALID_GROUPS),
                }
            },
            // Independent providers and aliases may refer to settings outside this subscription.
            ("use" | "<<" | "proxies", value) => {
                group.external_provider = true;
                skip(events, value)?;
            }
            (_, value) => skip(events, value)?,
        }
    }
}

fn next<'a>(events: &mut Events<'a>) -> Parse<Event<'a>> {
    events
        .next()
        .and_then(Result::ok)
        .map(|(event, _)| event)
        .ok_or(INVALID_GROUPS)
}

fn skip<'a>(events: &mut Events<'a>, mut event: Event<'a>) -> Parse<()> {
    let mut depth = 0usize;
    loop {
        match event {
            Event::SequenceStart(..) | Event::MappingStart(..) if depth < MAX_YAML_DEPTH => {
                depth += 1
            }
            Event::SequenceEnd | Event::MappingEnd => {
                depth = depth.checked_sub(1).ok_or(INVALID_GROUPS)?
            }
            Event::Scalar(..) | Event::Alias(..) => {}
            _ => return Err(INVALID_GROUPS),
        }
        if depth == 0 {
            return Ok(());
        }
        event = next(events)?;
    }
}

fn valid_label(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_LABEL_BYTES && !name.chars().any(char::is_control)
}

fn render_group(group: &Group, aliases: &HashMap<&str, String>, health_url: &str) -> Value {
    let reference = |name: &str| {
        aliases.get(name).map(String::as_str).or_else(|| {
            BUILTIN[..BUILTIN.len() - 1]
                .iter()
                .copied()
                .find(|label| *label == name)
        })
    };
    let mut references = Vec::new();
    let mut filter = String::from(r"\A(?:");
    let mut has_nodes = false;
    for member in &group.members {
        if let Some(name) = reference(member) {
            references.push(name);
        } else {
            if has_nodes {
                filter.push('|');
            }
            has_nodes = true;
            for ch in member.chars() {
                if ch as u32 == 96 {
                    filter.push_str(r"\x60");
                } else {
                    if r"\.^$|?*+()[]{}".contains(ch) {
                        filter.push('\\');
                    }
                    filter.push(ch);
                }
            }
        }
    }
    let mut result =
        json!({"name": aliases[group.name.as_str()], "type": group.kind, "hidden": group.hidden});
    if !references.is_empty() {
        result["proxies"] = json!(references);
    }
    if has_nodes {
        filter.push_str(r")\z");
        result["use"] = json!(["primary"]);
        result["filter"] = json!(filter);
    }
    if group.kind == "select" {
        let first = &group.members[0];
        result["default-selected"] = json!(reference(first).unwrap_or(first));
    } else {
        result["url"] = json!(health_url);
        result["lazy"] = json!(true);
        result["interval"] = json!(group.interval.unwrap_or(300).max(300));
        if group.kind == "url-test"
            && let Some(tolerance) = group.tolerance
        {
            result["tolerance"] = json!(tolerance);
        }
        if group.kind == "load-balance"
            && let Some(strategy @ ("consistent-hashing" | "round-robin" | "sticky-sessions")) =
                group.strategy.as_deref()
        {
            result["strategy"] = json!(strategy);
        }
    }
    result
}

#[cfg(test)]
mod tests;
