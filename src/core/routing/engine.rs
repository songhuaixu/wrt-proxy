use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::core::nodes::{Controller, node_key};
use crate::core::router::{Lock, TempFile};
use crate::core::time::parse_timestamp;

use super::{AUTO, enabled};

const OUTER: &str = "/proxies/PROXY";
const INNER: &str = "/proxies/WRT-AUTO";
const PRIMARY: &str = "/providers/proxies/primary";
const STATE: &str = "var/run/wrt-proxy-routing.json";
const LOCK: &str = "var/run/wrt-proxy-lifecycle.lock";
const MAX_AGE: u64 = 35 * 60;
const COOLDOWN: u64 = 10 * 60;
const MAX_NODES: usize = 256;
const MAX_COOLDOWNS: usize = 16;

pub(in crate::core) struct Ticket {
    generation: String,
    current: String,
}

impl Ticket {
    fn from_snapshot(snapshot: Snapshot) -> Self {
        Self {
            generation: snapshot.generation,
            current: snapshot.current,
        }
    }

    fn matches(&self, fresh: &Snapshot, expected: &str) -> bool {
        self.generation == fresh.generation && fresh.current == expected
    }
}

struct Node {
    name: String,
    protocol: String,
    alive: bool,
    samples: Vec<(u64, u64)>,
}

struct Snapshot {
    generation: String,
    current: String,
    updated_at: u64,
    max_age: u64,
    nodes: Vec<Node>,
}

impl Snapshot {
    fn read(root: &Path) -> Option<(Self, Controller)> {
        let config: Value =
            serde_json::from_reader(File::open(root.join("var/run/wrt-proxy/config.json")).ok()?)
                .ok()?;
        let api = Controller::from_value(&config).ok()?;
        let outer = api.get_json(OUTER, 2, "").ok()?;
        let inner = api.get_json(INNER, 2, "").ok()?;
        let provider = api.get_json(PRIMARY, 2, "").ok()?;
        Some((Self::from_values(&config, &outer, &inner, &provider)?, api))
    }

    fn from_values(config: &Value, outer: &Value, inner: &Value, provider: &Value) -> Option<Self> {
        let groups = config["proxy-groups"].as_array()?;
        let configured_outer = groups.iter().find(|group| group["name"] == "PROXY")?;
        let configured_inner = groups.iter().find(|group| group["name"] == AUTO)?;
        if configured_outer["type"] != "select"
            || configured_inner["type"] != "select"
            || !contains(&configured_outer["proxies"], AUTO)
            || !contains(&configured_inner["use"], "primary")
            || provider["testUrl"].as_str()?
                != config["proxy-providers"]["primary"]["health-check"]["url"].as_str()?
        {
            return None;
        }
        Self::from_live(config, outer, inner, provider)
    }

    fn from_live(config: &Value, outer: &Value, inner: &Value, provider: &Value) -> Option<Self> {
        if !automatic(outer, inner) {
            return None;
        }
        let target = provider["testUrl"].as_str().filter(|url| !url.is_empty())?;
        let updated_at = parse_timestamp(provider["updatedAt"].as_str()?)?;
        let current = inner["now"].as_str()?;
        if !contains(&inner["all"], current) || current == "COMPATIBLE" {
            return None;
        }
        let names = inner["all"].as_array()?;
        let records = provider["proxies"].as_array()?;
        if names.len() > MAX_NODES || records.len() > MAX_NODES {
            return None;
        }
        let mut nodes = Vec::new();
        for record in records {
            let name = record["name"].as_str()?;
            if !contains(&inner["all"], name) || !valid_leaf(record) {
                continue;
            }
            if nodes.iter().any(|node: &Node| node.name == name) {
                return None;
            }
            // The top-level history combines unrelated URLs. Only `extra` also
            // respects the expected HTTP status configured for this target.
            let health = &record["extra"][target];
            let samples = health["history"]
                .as_array()
                .into_iter()
                .flatten()
                .rev()
                .take(4)
                .map_while(|entry| {
                    Some((
                        parse_timestamp(entry["time"].as_str()?)?,
                        entry["delay"].as_u64()?,
                    ))
                })
                .collect();
            nodes.push(Node {
                name: name.into(),
                protocol: record["type"].as_str()?.into(),
                alive: health["alive"] == true,
                samples,
            });
        }
        if !nodes.iter().any(|node| node.name == current) {
            return None;
        }
        let mut hash = Sha256::new();
        hash_value(&mut hash, config)?;
        hash_value(&mut hash, &inner["all"])?;
        hash_value(&mut hash, &outer["all"])?;
        hash_value(&mut hash, &provider["updatedAt"])?;
        hash_value(&mut hash, &provider["testUrl"])?;
        for record in records {
            let fields = record.as_object()?;
            for (key, value) in fields {
                if !matches!(key.as_str(), "history" | "alive" | "extra") {
                    hash.update(key.len().to_le_bytes());
                    hash.update(key.as_bytes());
                    hash_value(&mut hash, value)?;
                }
            }
        }
        Some(Self {
            generation: crate::core::lower_hex(&hash.finalize()),
            current: current.into(),
            updated_at,
            max_age: config["proxy-providers"]["primary"]["health-check"]["interval"]
                .as_u64()
                .map_or(MAX_AGE, |period| period.saturating_add(300).min(MAX_AGE)),
            nodes,
        })
    }

    fn candidates<'a>(&'a self, now: u64, state: &State) -> Vec<&'a str> {
        let current_protocol = self
            .nodes
            .iter()
            .find(|node| node.name == self.current)
            .map(|node| node.protocol.as_str());
        let mut choices = Vec::new();
        for (order, node) in self.nodes.iter().enumerate() {
            if node.name == self.current
                || !node.alive
                || state.cooled(&self.generation, &node.name, now)
            {
                continue;
            }
            let Some((latest, delay)) = node.samples.first().copied() else {
                continue;
            };
            if delay == 0
                || latest < self.updated_at
                || now.checked_sub(latest).is_none_or(|age| age > self.max_age)
            {
                continue;
            }
            let mut delays = [0; 4];
            let mut successes = 0;
            let mut total = 0;
            for &(time, delay) in &node.samples {
                if time >= self.updated_at
                    && now.checked_sub(time).is_some_and(|age| age <= self.max_age)
                {
                    total += 1_usize;
                    if delay > 0 {
                        delays[successes] = delay;
                        successes += 1;
                    }
                }
            }
            delays[..successes].sort_unstable();
            let median = u64::midpoint(delays[(successes - 1) / 2], delays[successes / 2]);
            choices.push((
                node,
                order,
                current_protocol == Some(node.protocol.as_str()),
                successes,
                total,
                median,
            ));
        }
        choices.sort_by(|a, b| {
            (b.3 * a.4)
                .cmp(&(a.3 * b.4))
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.5.cmp(&b.5))
                .then_with(|| a.1.cmp(&b.1))
        });
        choices
            .into_iter()
            .take(2)
            .map(|(node, ..)| node.name.as_str())
            .collect()
    }
}

fn automatic(outer: &Value, inner: &Value) -> bool {
    outer["type"] == "Selector"
        && inner["type"] == "Selector"
        && outer["now"] == AUTO
        && contains(&outer["all"], AUTO)
        && outer["fixed"].as_str().is_none_or(|fixed| fixed == AUTO)
        && inner["fixed"]
            .as_str()
            .is_none_or(|fixed| inner["now"] == fixed)
}

fn contains(members: &Value, name: &str) -> bool {
    members
        .as_array()
        .is_some_and(|items| items.iter().any(|member| member.as_str() == Some(name)))
}

fn valid_leaf(record: &Value) -> bool {
    let Some(name) = record["name"].as_str() else {
        return false;
    };
    if name.is_empty()
        || name.len() > 4096
        || name.chars().any(char::is_control)
        || matches!(name, "DIRECT" | "REJECT" | "REJECT-DROP" | "COMPATIBLE")
    {
        return false;
    }
    record["type"].as_str().is_some_and(|kind| {
        !matches!(
            kind,
            "Selector"
                | "URLTest"
                | "Fallback"
                | "LoadBalance"
                | "Relay"
                | "Direct"
                | "Reject"
                | "Compatible"
        )
    })
}

struct HashWriter<'a>(&'a mut Sha256);
impl Write for HashWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn hash_value(hash: &mut Sha256, value: &Value) -> Option<()> {
    serde_json::to_writer(HashWriter(hash), value).ok()
}

#[derive(Default, Deserialize, Serialize)]
struct State {
    generation: String,
    cooldown: Vec<(u64, u64)>,
    result: String,
}

impl State {
    fn read(root: &Path) -> Self {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(root.join(STATE));
        file.ok()
            .and_then(|file| serde_json::from_reader::<_, Self>(file.take(4096)).ok())
            .unwrap_or_default()
    }

    fn save(&self, root: &Path) {
        let parent = root.join("var/run");
        if let Ok(mut temp) = TempFile::new(&parent, ".wrt-proxy-routing")
            && serde_json::to_writer(temp.file(), self).is_ok()
            && temp.file().flush().is_ok()
        {
            let _ = fs::rename(temp.path(), root.join(STATE));
        }
    }

    fn cooled(&self, generation: &str, name: &str, now: u64) -> bool {
        self.generation == generation
            && self
                .cooldown
                .iter()
                .any(|&(key, until)| key == node_key(name) && now < until)
    }

    fn cool(&mut self, generation: &str, name: &str, now: u64) {
        if self.generation != generation {
            self.generation = generation.into();
            self.cooldown.clear();
        }
        self.cooldown.retain(|&(_, until)| now < until);
        let key = node_key(name);
        self.cooldown.retain(|&(seen, _)| seen != key);
        self.cooldown.push((key, now.saturating_add(COOLDOWN)));
        if self.cooldown.len() > MAX_COOLDOWNS {
            self.cooldown.remove(0);
        }
    }

    fn record(&mut self, root: &Path, result: &'static str) {
        self.result = result.into();
        self.save(root);
    }
}

fn now() -> Option<u64> {
    Some(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs())
}

pub(in crate::core) fn begin(root: &Path) -> Option<Ticket> {
    if !enabled(root) {
        return None;
    }
    Some(Ticket::from_snapshot(Snapshot::read(root)?.0))
}

pub(in crate::core) fn last_result(root: &Path) -> Option<String> {
    if !enabled(root) {
        return None;
    }
    let result = State::read(root).result;
    matches!(
        result.as_str(),
        "已切换备选"
            | "备选无效，已恢复原出口"
            | "无合格备选"
            | "路由变更，已取消"
            | "控制器写入失败"
    )
    .then_some(result)
}

/// The caller owns evidence and the single-round lock. The lifecycle lock is acquired only
/// around each controller decision/write; the post-switch network check runs outside it.
pub(in crate::core) fn failover(root: &Path, ticket: Ticket, verify: impl Fn() -> bool) {
    if !enabled(root) {
        return;
    }
    let mut state = State::read(root);
    let mut expected = ticket.current.clone();
    for attempt in 0..=2 {
        let Ok(guard) = Lock::exclusive(&root.join(LOCK), true) else {
            return;
        };
        if !enabled(root) {
            return;
        }
        let Some((fresh, api)) = Snapshot::read(root) else {
            return;
        };
        if !ticket.matches(&fresh, &expected) {
            state.record(root, "路由变更，已取消");
            return;
        }
        let Some(at) = now() else { return };
        // Re-rank only still eligible nodes, excluding every failed outlet.
        let next = (attempt < 2)
            .then(|| fresh.candidates(at, &state))
            .and_then(|v| v.first().copied());
        if next.is_none() && attempt == 0 {
            state.record(root, "无合格备选");
            return;
        }
        let candidate = next.unwrap_or(&ticket.current);
        if !put(&api, candidate) {
            state.record(root, "控制器写入失败");
            return;
        }
        if !Snapshot::read(root).is_some_and(|(current, _)| ticket.matches(&current, candidate)) {
            state.record(root, "路由变更，已取消");
            return;
        }
        if next.is_none() {
            state.record(root, "备选无效，已恢复原出口");
            return;
        }
        drop(guard);
        let healthy = verify();
        let Ok(_guard) = Lock::exclusive(&root.join(LOCK), true) else {
            return;
        };
        if !enabled(root)
            || !Snapshot::read(root).is_some_and(|(current, _)| ticket.matches(&current, candidate))
        {
            return;
        }
        state.cool(&ticket.generation, &ticket.current, at);
        if healthy {
            state.record(root, "已切换备选");
            return;
        }
        state.cool(&ticket.generation, candidate, at);
        state.save(root);
        expected = candidate.to_owned();
    }
}

fn put(api: &Controller, name: &str) -> bool {
    serde_json::to_vec(&serde_json::json!({"name":name}))
        .ok()
        .is_some_and(|body| api.request("PUT", INNER, 3, Some(&body)).is_ok())
}

/// Only called after a real connectivity check failed, under the transaction lock.
pub(in crate::core) fn seed(api: &Controller) -> Result<bool, String> {
    let outer: Value = api.get_json(OUTER, 2, "控制器不可用。")?;
    let inner: Value = api.get_json(INNER, 2, "控制器不可用。")?;
    if !automatic(&outer, &inner) {
        return Ok(false);
    }
    let provider: Value = api.get_json(PRIMARY, 2, "订阅缓存不可用。")?;
    let Some(now) = now() else {
        return Ok(false);
    };
    let Some(snapshot) = Snapshot::from_live(&Value::Null, &outer, &inner, &provider) else {
        return Ok(false);
    };
    let Some(name) = snapshot
        .candidates(now, &State::default())
        .into_iter()
        .next()
    else {
        return Ok(false);
    };
    if !put(api, name) {
        return Err("无法初始化自动出口。".into());
    }
    let selected: Value = api.get_json(INNER, 2, "自动出口读取失败。")?;
    let outside: Value = api.get_json(OUTER, 2, "自动出口读取失败。")?;
    if automatic(&outside, &selected) && selected["now"] == name {
        Ok(true)
    } else {
        Err("自动出口发生外部变更。".into())
    }
}

#[cfg(test)]
mod tests;
