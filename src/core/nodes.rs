use std::borrow::Cow;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufReader, IsTerminal, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{router::Lock, routing};

pub(super) mod connections;
pub(super) mod group_health;
mod groups;
pub(super) use groups::score_members;
mod inventory;
mod labels;
mod local_http;
pub(super) mod route_rules;
pub(super) mod score_history;
pub(in crate::core) mod scores;
pub(super) mod summary;
#[cfg(test)]
mod tests;

pub(super) use summary::group_current;

pub(super) fn provider_size(root: &Path) -> Result<usize, String> {
    #[derive(serde::Deserialize)]
    struct Count {
        proxies: Vec<serde::de::IgnoredAny>,
    }

    let controller = Controller::from_config(&root.join("etc/mihomo/config.json"))?;
    let data: Count = controller.get_json(PROVIDER, 3, PROVIDER_ERROR)?;
    Ok(data.proxies.len())
}

pub(super) fn provider_healthy_labels(
    root: &Path,
) -> Result<std::collections::BTreeSet<String>, String> {
    let config = read_config(&root.join("etc/mihomo/config.json"))?;
    let controller = Controller::from_value(&config)?;
    inventory::healthy_labels(&controller, &config)
}

const PROVIDER: &str = "/providers/proxies/primary";
const PROXY: &str = "/proxies/PROXY";
const CONFIG_ERROR: &str = "无法读取 Mihomo 本机控制 API 配置。";
const REQUEST_ERROR: &str = "Mihomo 控制 API 请求失败。";
const PROVIDER_ERROR: &str = "Mihomo 控制 API 返回了无效的节点数据。";
const MAX_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_NODE_NAME_BYTES: usize = 4096;
const SELECT_ERROR: &str = "无法选中该节点，请核对完整名称。";
const OUTPUT_ERROR: &str = "无法输出节点操作结果。";

pub(in crate::core) fn managed_config(config: &Value) -> bool {
    let groups = config["proxy-groups"].as_array();
    let group = |name: &str| {
        groups?
            .iter()
            .find(|group| group["name"].as_str() == Some(name))
    };
    let (Some(outer), Some(inner)) = (group("PROXY"), group(routing::AUTO)) else {
        return false;
    };
    outer["type"] == "select"
        && inner["type"] == "select"
        && inner["hidden"] == true
        && outer["proxies"]
            .as_array()
            .is_some_and(|names| names.first().and_then(Value::as_str) == Some(routing::AUTO))
        && outer["use"]
            .as_array()
            .is_some_and(|names| names.len() == 1 && names[0] == "primary")
        && inner["use"]
            .as_array()
            .is_some_and(|names| names.len() == 1 && names[0] == "primary")
}
const USAGE: &str =
    "用法：wrt-proxy nodes [select <完整节点名称>|auto|routing status|enable|disable]";

pub(super) fn node_key(name: &str) -> u64 {
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&Sha256::digest(name)[..8]);
    u64::from_be_bytes(bytes)
}

pub(super) struct Controller {
    address: String,
    secret: String,
}

pub(super) enum ResponseError {
    Transport,
    Http(u16),
    TooLarge,
    Invalid,
}

impl ResponseError {
    pub(super) fn message(&self, invalid: &str) -> String {
        match self {
            Self::Transport | Self::Http(_) => REQUEST_ERROR,
            Self::TooLarge => "Mihomo 控制 API 响应超过 4 MiB 上限。",
            Self::Invalid => invalid,
        }
        .into()
    }
}

impl Controller {
    pub(super) fn from_config(path: &Path) -> Result<Self, String> {
        Self::from_value(&read_config(path)?)
    }

    pub(super) fn from_value(config: &Value) -> Result<Self, String> {
        let address = config["external-controller"].as_str().ok_or(CONFIG_ERROR)?;
        let port = address
            .strip_prefix("127.0.0.1:")
            .or_else(|| address.strip_prefix("[::1]:"))
            .ok_or(CONFIG_ERROR)?;
        if port.len() > 5
            || !port.bytes().all(|byte| byte.is_ascii_digit())
            || port.parse::<u16>().ok().filter(|&port| port > 0).is_none()
        {
            return Err(CONFIG_ERROR.into());
        }
        let secret = match &config["secret"] {
            Value::Null => "",
            Value::String(secret) if !secret.chars().any(char::is_control) => secret,
            _ => return Err(CONFIG_ERROR.into()),
        };
        Ok(Self {
            address: address.into(),
            secret: secret.into(),
        })
    }

    pub(super) fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        timeout: u32,
        invalid: &str,
    ) -> Result<T, String> {
        let decode = |reader: &mut dyn Read| {
            serde_json::from_reader(reader).map_err(|_| ResponseError::Invalid)
        };
        self.call("GET", path, seconds(timeout), None, decode)
            .map_err(|error| error.message(invalid))
    }

    pub(super) fn check_get(&self, path: &str, timeout: u32) -> bool {
        self.call("GET", path, seconds(timeout), None, |_| Ok(()))
            .is_ok()
    }

    pub(super) fn request(
        &self,
        method: &str,
        path: &str,
        timeout: u32,
        payload: Option<&[u8]>,
    ) -> Result<String, String> {
        self.call(method, path, seconds(timeout), payload, |reader| {
            let mut output = String::new();
            reader
                .read_to_string(&mut output)
                .map_err(|_| ResponseError::Transport)?;
            Ok(output)
        })
        .map_err(|error| error.message(REQUEST_ERROR))
    }

    fn sample_delay(&self, name: &str, scope: ProbeScope<'_>) -> Result<u32, String> {
        const ERROR: &str = "节点测速未得到有效结果。";
        #[derive(Deserialize)]
        struct Latency {
            delay: u32,
        }

        let name_segment = encode_segment(name);
        let (base, action) = match scope {
            ProbeScope::Provider("primary") => (Cow::Borrowed(PROVIDER), "healthcheck"),
            ProbeScope::Provider(name) => (
                Cow::Owned(format!("/providers/proxies/{}", encode_segment(name))),
                "healthcheck",
            ),
            ProbeScope::TopLevel => (Cow::Borrowed("/proxies"), "delay"),
        };
        let path = format!(
            "{base}/{name_segment}/{action}?timeout=3000&expected=204&url=https%3A%2F%2Fwww.gstatic.com%2Fgenerate_204"
        );
        let measured: Latency = self
            .call("GET", &path, seconds(4), None, |reader| {
                serde_json::from_reader(reader).map_err(|_| ResponseError::Invalid)
            })
            .map_err(|_| ERROR)?;
        if measured.delay == 0 {
            return Err(ERROR.into());
        }
        Ok(measured.delay)
    }

    pub(super) fn put_node(&self, name: &str) -> Result<(), String> {
        let body = selection_body(name)?;
        self.request("PUT", PROXY, 10, Some(&body))
            .map(|_| ())
            .map_err(|_| SELECT_ERROR.into())
    }
}

fn seconds(timeout: u32) -> Duration {
    Duration::from_secs(timeout.into())
}

enum ProbeScope<'a> {
    Provider(&'a str),
    TopLevel,
}

fn encode_segment(name: &str) -> String {
    let mut encoded = String::with_capacity(name.len() * 3);
    for byte in name.bytes() {
        write!(&mut encoded, "%{byte:02X}").expect("formatting into String");
    }
    encoded
}

fn selection_body(name: &str) -> Result<Vec<u8>, String> {
    if !valid_selection(name) {
        return Err(SELECT_ERROR.into());
    }
    serde_json::to_vec(&serde_json::json!({"name": name})).map_err(|_| SELECT_ERROR.into())
}

#[derive(Deserialize)]
struct GroupSelection {
    now: Option<String>,
    fixed: Option<String>,
    #[serde(rename = "type")]
    group_type: Option<String>,
}

#[derive(Serialize)]
struct ProxySelection<'a> {
    node: Option<Cow<'a, str>>,
    mode: SelectionMode,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum SelectionMode {
    Auto,
    Fixed,
    Unknown,
}

impl GroupSelection {
    fn selection<'a>(&'a self, config: &Value, leaf: Option<&'a str>) -> ProxySelection<'a> {
        let name = self.now.as_deref().filter(|name| !name.is_empty());
        let mode = if leaf.is_some() {
            SelectionMode::Auto
        } else {
            match (self.fixed.as_deref(), self.group_type.as_deref(), name) {
                (Some(""), _, _) => SelectionMode::Auto,
                (Some(_), _, _) | (None, Some("Selector"), Some(_)) => SelectionMode::Fixed,
                _ => SelectionMode::Unknown,
            }
        };
        ProxySelection {
            node: leaf
                .or(name)
                .filter(|name| name.len() <= MAX_NODE_NAME_BYTES)
                .map(|name| labels::PrivateLabels::new(config, []).line_label(name)),
            mode,
        }
    }
}

pub(super) fn proxy_selection(path: &Path, output: &mut impl Write) -> Result<(), String> {
    let config = read_config(path)?;
    let controller = Controller::from_value(&config)?;
    let group: GroupSelection = controller.get_json(PROXY, 2, REQUEST_ERROR)?;
    if group.now.is_none() && group.fixed.is_none() {
        return Err(REQUEST_ERROR.into());
    }
    let leaf = if managed_config(&config)
        && group.group_type.as_deref() == Some("Selector")
        && group.now.as_deref() == Some(routing::AUTO)
    {
        let inner: GroupSelection =
            controller.get_json(&format!("/proxies/{}", routing::AUTO), 2, REQUEST_ERROR)?;
        if inner.group_type.as_deref() != Some("Selector") {
            return Err(REQUEST_ERROR.into());
        }
        inner.now.filter(|name| {
            valid_selection(name)
                && !matches!(
                    name.as_str(),
                    "PROXY" | "COMPATIBLE" | "DIRECT" | "REJECT" | "REJECT-DROP"
                )
                && name != routing::AUTO
                && name != scores::GROUP
        })
    } else {
        None
    };
    let mut selection = group.selection(&config, leaf.as_deref());
    if managed_config(&config)
        && group.group_type.as_deref() == Some("Selector")
        && group.now.as_deref() == Some(routing::AUTO)
        && leaf.is_none()
    {
        selection.node = None;
        selection.mode = SelectionMode::Unknown;
    }
    write_json(output, &selection)
}

pub(in crate::core) enum NodeCommand<'a> {
    List {
        json: bool,
    },
    Auto {
        json: bool,
    },
    Select(&'a str),
    SelectStdin,
    Scores {
        json: bool,
        retry: bool,
    },
    SelectIndex {
        snapshot: &'a str,
        index: usize,
        probe: bool,
    },
}

impl<'a> NodeCommand<'a> {
    fn parse(args: &'a [OsString]) -> Result<Self, &'static str> {
        match args {
            [action] if action == "list" => Ok(Self::List { json: false }),
            [action] if action == "json" => Ok(Self::List { json: true }),
            [action] if action == "auto" => Ok(Self::Auto { json: false }),
            [action] if action == "auto-json" => Ok(Self::Auto { json: true }),
            [action] if action == "select-stdin" => Ok(Self::SelectStdin),
            [action]
                if action == "scores" || action == "scores-json" || action == "scores-retry" =>
            {
                Ok(Self::Scores {
                    json: action != "scores",
                    retry: action == "scores-retry",
                })
            }
            [action, name] if action == "select" => {
                Ok(Self::Select(name.to_str().ok_or(SELECT_ERROR)?))
            }
            [action, snapshot, index] if action == "select-index" || action == "probe-index" => {
                let snapshot = snapshot
                    .to_str()
                    .filter(|value| valid_snapshot(value))
                    .ok_or("无效的节点列表标识。")?;
                let index = index
                    .to_str()
                    .filter(|value| {
                        value.len() <= 7 && value.bytes().all(|byte| byte.is_ascii_digit())
                    })
                    .and_then(|value| value.parse().ok())
                    .ok_or("无效的节点序号。")?;
                Ok(Self::SelectIndex {
                    snapshot,
                    index,
                    probe: action == "probe-index",
                })
            }
            _ => Err(USAGE),
        }
    }
}

pub(in crate::core) enum Operation<'a> {
    Routing(&'a str),
    Group(groups::Operation<'a>),
    Summary(summary::Query<'a>),
    Node(NodeCommand<'a>),
}

/// Parses the arguments after the router root.
pub(in crate::core) fn parse(args: &[OsString]) -> Result<Operation<'_>, String> {
    if args.first().is_some_and(|argument| argument == "routing") {
        return match args {
            [_, action] if matches!(action.to_str(), Some("status" | "enable" | "disable")) => {
                Ok(Operation::Routing(action.to_str().expect("matched action")))
            }
            _ => Err(USAGE.into()),
        };
    }
    if let Some(operation) = groups::Operation::parse(args)? {
        return Ok(Operation::Group(operation));
    }
    if matches!(
        args.first().and_then(|argument| argument.to_str()),
        Some("group-selections" | "subscription-config")
    ) {
        return Ok(Operation::Summary(summary::Query::parse(args)?));
    }
    Ok(Operation::Node(NodeCommand::parse(args)?))
}

pub(super) fn run(args: &[OsString]) -> Result<(), String> {
    let [_, root, command @ ..] = args else {
        return Err(USAGE.into());
    };
    let root = Path::new(root);
    if !root.is_absolute() {
        return Err("路由器根目录必须是绝对路径。".into());
    }
    let command = match parse(command)? {
        Operation::Routing(action) => return routing::run(root, action),
        Operation::Group(operation) => {
            return groups::run(root, operation, &mut io::stdout().lock());
        }
        Operation::Summary(query) => {
            return summary::run(
                &root.join("etc/mihomo/config.json"),
                query,
                &mut io::stdout().lock(),
            );
        }
        Operation::Node(command) => command,
    };
    let input_name = if matches!(command, NodeCommand::SelectStdin) {
        let stdin = io::stdin();
        if stdin.is_terminal() {
            return Err("终端面板通过管道提交节点名称。".into());
        }
        read_stdin_name(stdin.lock())?
    } else {
        String::new()
    };
    let _lock = if matches!(
        command,
        NodeCommand::List { .. }
            | NodeCommand::SelectIndex { probe: true, .. }
            | NodeCommand::Scores { .. }
    ) {
        None
    } else {
        Some(
            Lock::exclusive(&root.join("var/run/wrt-proxy-lifecycle.lock"), true)
                .map_err(|_| "已有分流或订阅操作正在运行。")?,
        )
    };
    require_running()?;
    let config = read_config(&root.join("etc/mihomo/config.json"))?;
    let controller = Controller::from_value(&config)?;
    let output = &mut io::stdout().lock();
    match command {
        NodeCommand::List { json } => inventory::show_nodes(&controller, &config, json, output),
        NodeCommand::Scores { json, retry } => {
            scores::run(root, &controller, &config, json, retry, output)
        }
        NodeCommand::Auto { json } => {
            let managed = if managed_config(&config) {
                let outer: GroupSelection = controller.get_json(PROXY, 3, REQUEST_ERROR)?;
                let inner: GroupSelection = controller.get_json(
                    &format!("/proxies/{}", routing::AUTO),
                    3,
                    REQUEST_ERROR,
                )?;
                outer.group_type.as_deref() == Some("Selector")
                    && inner.group_type.as_deref() == Some("Selector")
            } else {
                false
            };
            if managed {
                controller
                    .put_node(routing::AUTO)
                    .map_err(|_| "无法恢复 PROXY 自动选节点。")?;
                let actual: GroupSelection = controller.get_json(PROXY, 3, REQUEST_ERROR)?;
                if actual.now.as_deref() != Some(routing::AUTO) {
                    return Err("自动选择请求已提交，当前选择无法确认。".into());
                }
            } else {
                controller
                    .request("DELETE", PROXY, 3, None)
                    .map_err(|_| "无法恢复 PROXY 自动选节点。")?;
            }
            write_result(output, "PROXY 已恢复自动选节点。", json)
        }
        NodeCommand::Select(name) => {
            if managed_config(&config) && name == routing::AUTO {
                return Err("请用 nodes auto 恢复自动选择。".into());
            }
            select(&controller, name, false, output)
        }
        NodeCommand::SelectStdin => {
            if managed_config(&config) && input_name == routing::AUTO {
                return Err("请用 nodes auto 恢复自动选择。".into());
            }
            select(&controller, &input_name, false, output)
        }
        NodeCommand::SelectIndex {
            snapshot,
            index,
            probe,
        } => {
            let name = inventory::selected_name(&controller, snapshot, index, probe)?;
            if probe {
                let delay_ms = controller.sample_delay(&name, ProbeScope::Provider("primary"))?;
                write_json(output, &serde_json::json!({ "delay_ms": delay_ms }))
            } else {
                select(&controller, &name, true, output)
            }
        }
    }
}

pub(super) fn group_command(
    root: &Path,
    args: &[&str],
    output: &mut impl Write,
) -> Result<(), String> {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let operation = groups::Operation::parse(&args)?.ok_or(USAGE)?;
    groups::run(root, operation, output)
}

pub(super) struct GroupPrecondition<'a> {
    pub(super) profile: &'a str,
    pub(super) current: Option<usize>,
    pub(super) fixed: Option<usize>,
}

pub(super) fn guarded_group_command(
    root: &Path,
    args: &[&str],
    expected: GroupPrecondition<'_>,
    output: &mut impl Write,
) -> Result<(), String> {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let operation = groups::Operation::parse(&args)?.ok_or(USAGE)?;
    groups::run_guarded(root, operation, Some(expected), output)
}

fn require_running() -> Result<(), String> {
    let alive = Command::new("pidof")
        .arg("mihomo")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    alive.then_some(()).ok_or_else(|| "Mihomo 未运行。".into())
}

fn read_stdin_name(input: impl Read) -> Result<String, String> {
    let error = "请提交一行有效的节点名称。";
    let mut line = String::new();
    input
        .take(MAX_NODE_NAME_BYTES as u64 + 2)
        .read_to_string(&mut line)
        .map_err(|_| error)?;
    let name = line
        .strip_suffix('\n')
        .filter(|name| {
            !name.is_empty() && name.len() <= MAX_NODE_NAME_BYTES && !name.contains(['\0', '\n'])
        })
        .ok_or(error)?;
    Ok(name.into())
}

fn read_config(path: &Path) -> Result<Value, String> {
    let root = path
        .parent()
        .filter(|parent| {
            path.file_name().is_some_and(|name| name == "config.json")
                && parent.ends_with("etc/mihomo")
        })
        .and_then(|parent| parent.parent()?.parent());
    if let Some(root) = root {
        let runtime = root.join("var/run/wrt-proxy/config.json");
        if runtime.is_file() {
            match read_config_file(&runtime) {
                Ok(config) if managed_config(&config) => return Ok(config),
                Err(error) if routing::enabled(root) => return Err(error),
                _ => {}
            }
        }
    }
    read_config_file(path)
}

fn read_config_file(path: &Path) -> Result<Value, String> {
    let file = File::open(path).map_err(|_| CONFIG_ERROR)?;
    let value: Value = serde_json::from_reader(BufReader::new(file)).map_err(|_| CONFIG_ERROR)?;
    if !value.is_object() {
        return Err(CONFIG_ERROR.into());
    }
    Ok(value)
}

fn valid_selection(name: &str) -> bool {
    !name.is_empty() && !name.chars().any(char::is_control)
}

fn node_snapshot<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<String, String> {
    struct DigestWriter<'a>(&'a mut Sha256);

    impl Write for DigestWriter<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let error = "无法校验节点列表。";
    let mut hash = Sha256::new();
    // Keep the snapshots compatible with the v1 ucode array encoding.
    hash.update(b"[");
    for (index, name) in names.into_iter().enumerate() {
        if name.is_empty() {
            return Err(PROVIDER_ERROR.into());
        }
        hash.update(if index == 0 { &b" "[..] } else { &b", "[..] });
        serde_json::to_writer(DigestWriter(&mut hash), name).map_err(|_| error)?;
    }
    hash.update(b" ]");
    Ok(super::lower_hex(&hash.finalize()))
}

fn valid_snapshot(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn select(
    controller: &Controller,
    name: &str,
    json: bool,
    output: &mut impl Write,
) -> Result<(), String> {
    controller.put_node(name)?;
    let response = controller
        .request("GET", PROXY, 3, None)
        .map_err(|_| "节点切换请求已提交，当前选择无法确认。")?;
    let group: Value = serde_json::from_str(&response)
        .map_err(|_| "PROXY 当前未使用指定节点，请查看节点状态。")?;
    if group["now"].as_str() != Some(name) {
        return Err("PROXY 当前未使用指定节点，请查看节点状态。".into());
    }
    write_result(output, "PROXY 已切换到指定节点。", json)
}

fn write_result(output: &mut impl Write, message: &str, json: bool) -> Result<(), String> {
    if json {
        write_json(output, &serde_json::json!({"message": message}))
    } else {
        writeln!(output, "{message}").map_err(|_| OUTPUT_ERROR.into())
    }
}

fn write_json(output: &mut impl Write, value: &impl serde::Serialize) -> Result<(), String> {
    serde_json::to_writer(&mut *output, value).map_err(|_| OUTPUT_ERROR)?;
    writeln!(output).map_err(|_| OUTPUT_ERROR.into())
}
