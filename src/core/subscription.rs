use serde_json::{Map, Value};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::path::Path;

pub(super) mod groups;
pub(in crate::core) mod transaction;

pub(super) use transaction::{
    UsageAlert, active_profile, alert_usage, subscription_sample, valid_name,
};

pub(super) const URL_MAX_BYTES: usize = 4096;
const PROVIDER_ERROR: &str = "无法读取 Mihomo 配置，或 primary 订阅配置无效。";
const FILTER_ERROR: &str = "无法读取已保存的订阅筛选。";
const INVALID_INPUT: &str = "订阅核心命令参数无效。";
const OUTPUT_ERROR: &str = "无法输出订阅核心结果。";
const FILTER_KEYS: [&str; 3] = ["filter", "exclude-filter", "exclude-type"];
const SAVED_AGENT_KEY: &str = "user-agent";
const HEADER_AGENT_KEY: &str = "User-Agent";

type JsonObject = Map<String, Value>;

pub(super) fn run(args: &[OsString]) -> Result<(), String> {
    execute(args, io::stdin().lock(), io::stdout().lock())
}

fn execute(args: &[OsString], input: impl Read, mut output: impl Write) -> Result<(), String> {
    match args {
        [op, path, rest @ ..] if op == "router-subscription" => {
            transaction::run(Path::new(path), rest, input, output)
        }
        [op, config] if op == "subscription-check" => {
            let mut config = read_config(Path::new(config))?;
            primary_provider(&mut config)?;
            Ok(())
        }
        [op, config] if op == "subscription-filters" => {
            let mut config = read_config(Path::new(config))?;
            let filters = capture_filters(primary_provider(&mut config)?);
            write_json(&mut output, &Value::Object(filters))
        }
        [op, config, filters, agent] if op == "subscription-render" => {
            let url = read_url(input)?;
            let agent = agent.to_str().ok_or(INVALID_INPUT)?;
            let config = render_config(
                Path::new(config),
                (!filters.is_empty()).then(|| Path::new(filters)),
                (!agent.is_empty()).then_some(agent),
                &url,
            )?;
            write_json(&mut output, &config)
        }
        [op, mode, running, agent, cached] if op == "subscription-plan" => {
            let mode = match mode.to_str() {
                Some("set") => Mode::Set,
                Some("use") => Mode::Use,
                Some("update") => Mode::Update,
                _ => return Err(INVALID_INPUT.into()),
            };
            let plan = plan(mode, flag(running)?, flag(agent)?, flag(cached)?)?;
            plan.write(output)
        }
        _ => Err(INVALID_INPUT.into()),
    }
}

/// Parses the arguments of a router-subscription command, after the router root.
pub(super) fn parse<'a>(args: &[&'a str]) -> Result<transaction::Request<'a>, String> {
    transaction::parse(args)
}

pub(super) fn submit(root: &Path, args: &[OsString], input: &[u8]) -> Result<(), String> {
    transaction::run(root, args, input, io::stdout().lock())
}

pub(super) fn router_command(
    root: &Path,
    args: &[&str],
    output: &mut impl Write,
) -> Result<(), String> {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    transaction::run(root, &args, io::empty(), output)
}

pub(super) fn guarded_router_command(
    root: &Path,
    args: &[&str],
    active: &str,
    output: &mut impl Write,
) -> Result<(), String> {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    transaction::run_guarded(root, &args, io::empty(), output, Some(active))
}

fn render_config(
    config: &Path,
    filters: Option<&Path>,
    agent: Option<&str>,
    url: &str,
) -> Result<Value, String> {
    if agent.is_some_and(|agent| !valid_user_agent(agent)) {
        return Err("订阅请求标识无效。".into());
    }
    let mut config = read_config(config)?;
    let provider = primary_provider(&mut config)?;
    provider.insert("url".into(), Value::String(url.into()));
    if let Some(filters) = filters {
        apply_filters(provider, read_filters(filters)?);
    }
    if let Some(agent) = agent {
        set_user_agent(provider, vec![Value::String(agent.into())]);
    }
    Ok(config)
}

pub(super) fn read_config(path: &Path) -> Result<Value, String> {
    let file = File::open(path).map_err(|_| PROVIDER_ERROR)?;
    serde_json::from_reader(BufReader::new(file)).map_err(|_| PROVIDER_ERROR.into())
}

pub(super) fn primary_provider(config: &mut Value) -> Result<&mut JsonObject, String> {
    let provider = config
        .get_mut("proxy-providers")
        .and_then(|providers| providers.get_mut("primary"))
        .and_then(Value::as_object_mut)
        .ok_or(PROVIDER_ERROR)?;
    if provider.get("type").and_then(Value::as_str) != Some("http")
        || !matches!(
            provider.get("path").and_then(Value::as_str),
            Some("./providers/primary.yaml" | "providers/primary.yaml")
        )
    {
        return Err(PROVIDER_ERROR.into());
    }
    Ok(provider)
}

fn read_url(input: impl Read) -> Result<String, String> {
    let error = "请输入有效的 HTTP(S) 订阅 URL。";
    let mut url = String::new();
    input
        .take((URL_MAX_BYTES + 1) as u64)
        .read_to_string(&mut url)
        .map_err(|_| error)?;
    if !valid_url(&url) {
        return Err(error.into());
    }
    Ok(url)
}

pub(super) fn read_submitted_url(input: impl Read) -> Result<String, String> {
    let error = "请输入有效的 HTTP(S) 订阅 URL。";
    let mut line = String::new();
    input
        .take((URL_MAX_BYTES + 2) as u64)
        .read_to_string(&mut line)
        .map_err(|_| error)?;
    if line.ends_with('\n') {
        line.pop();
    }
    if !valid_url(&line) {
        return Err(error.into());
    }
    Ok(line)
}

pub(super) fn valid_url(url: &str) -> bool {
    if url.len() > URL_MAX_BYTES
        || url
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return false;
    }
    let Some((scheme, suffix)) = url.split_once("://") else {
        return false;
    };
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return false;
    }
    let authority = suffix.split(['/', '?', '#']).next().unwrap_or_default();
    let host = match authority.split_once('@') {
        Some(("", _)) => return false,
        Some((_, host)) => host,
        None => authority,
    };
    if let Some(bracketed) = host.strip_prefix('[') {
        let Some((address, tail)) = bracketed.split_once(']') else {
            return false;
        };
        return !address.is_empty()
            && address
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.'))
            && (tail.is_empty() || tail.strip_prefix(':').is_some_and(valid_port));
    }
    let (name, port) = host
        .split_once(':')
        .map_or((host, None), |(name, port)| (name, Some(port)));
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
        && port.is_none_or(valid_port)
}

fn valid_port(port: &str) -> bool {
    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
}

pub(super) fn valid_user_agent(agent: &str) -> bool {
    agent.len() <= 128
        && agent
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && agent.bytes().all(|b| (b' '..=b'~').contains(&b))
}

fn read_filters(path: &Path) -> Result<JsonObject, String> {
    match File::open(path) {
        Ok(file) => serde_json::from_reader(BufReader::new(file)).map_err(|_| FILTER_ERROR.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Map::new()),
        Err(_) => Err(FILTER_ERROR.into()),
    }
}

fn capture_filters(provider: &JsonObject) -> JsonObject {
    let mut filters = Map::new();
    for key in FILTER_KEYS {
        if let Some(value @ Value::String(_)) = provider.get(key) {
            filters.insert(key.into(), value.clone());
        }
    }
    if let Some(headers) = provider.get("header").and_then(Value::as_object) {
        let agent = headers.iter().find_map(|(key, value)| {
            key.eq_ignore_ascii_case(HEADER_AGENT_KEY)
                .then(|| value.as_array())
                .flatten()
        });
        if let Some(values) = agent.filter(|values| !values.is_empty()) {
            filters.insert(SAVED_AGENT_KEY.into(), Value::Array(values.clone()));
        }
    }
    filters
}

fn apply_filters(provider: &mut JsonObject, mut filters: JsonObject) {
    for key in FILTER_KEYS {
        match filters.remove(key) {
            Some(value @ Value::String(_)) => {
                provider.insert(key.into(), value);
            }
            _ => {
                provider.remove(key);
            }
        }
    }
    let values = match filters.remove(SAVED_AGENT_KEY) {
        Some(Value::Array(values)) => values,
        _ => Vec::new(),
    };
    set_user_agent(provider, values);
}

fn set_user_agent(provider: &mut JsonObject, values: Vec<Value>) {
    if !values.is_empty() && !provider.get("header").is_some_and(Value::is_object) {
        provider.insert("header".into(), Value::Object(Map::new()));
    }
    if let Some(headers) = provider.get_mut("header").and_then(Value::as_object_mut) {
        headers.retain(|key, _| !key.eq_ignore_ascii_case(HEADER_AGENT_KEY));
        if !values.is_empty() {
            headers.insert(HEADER_AGENT_KEY.into(), Value::Array(values));
        }
        if headers.is_empty() {
            provider.remove("header");
        }
    }
}

fn write_json(mut output: impl Write, value: &impl serde::Serialize) -> Result<(), String> {
    serde_json::to_writer(&mut output, value).map_err(|_| OUTPUT_ERROR)?;
    writeln!(&mut output).map_err(|_| OUTPUT_ERROR.into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Set,
    Use,
    Update,
}

#[derive(PartialEq, Eq)]
enum CacheAction {
    Keep,
    Reuse,
    Clear,
}

struct Plan {
    rewrite: bool,
    pending: bool,
    remember: bool,
    read_pin: bool,
    stop_before_cache: bool,
    cache: CacheAction,
    refresh_provider: bool,
}

fn flag(value: &OsString) -> Result<bool, String> {
    match value.to_str() {
        Some("0") => Ok(false),
        Some("1") => Ok(true),
        _ => Err(INVALID_INPUT.into()),
    }
}

fn plan(mode: Mode, running: bool, agent: bool, cached: bool) -> Result<Plan, String> {
    if mode == Mode::Update && !running {
        return Err("Mihomo 未运行，无法更新订阅。".into());
    }
    let switching = mode == Mode::Use;
    let rewrite = mode != Mode::Update || agent;
    let cache = match (switching, cached) {
        (false, _) => CacheAction::Keep,
        (true, true) => CacheAction::Reuse,
        (true, false) => CacheAction::Clear,
    };
    let refresh_provider = running && cache != CacheAction::Reuse;
    Ok(Plan {
        rewrite,
        pending: mode == Mode::Set && !running,
        remember: running && switching,
        read_pin: running && rewrite,
        stop_before_cache: running && switching,
        cache,
        refresh_provider,
    })
}

impl Plan {
    fn write(self, mut output: impl Write) -> Result<(), String> {
        let config = if self.rewrite { "rewrite" } else { "refresh" };
        let state = if self.pending { "pending" } else { "ready" };
        let cache = match self.cache {
            CacheAction::Keep => "keep",
            CacheAction::Reuse => "reuse",
            CacheAction::Clear => "clear",
        };
        writeln!(
            output,
            "{config} {state} {} {} {} {cache} {}",
            u8::from(self.remember),
            u8::from(self.read_pin),
            u8::from(self.stop_before_cache),
            u8::from(self.refresh_provider)
        )
        .map_err(|_| OUTPUT_ERROR.into())
    }
}

#[cfg(test)]
mod tests;
