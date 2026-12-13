use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::commands::CommandRequest;
use crate::core::outcome::Recoverable;
use crate::exit_score::ScoreBatch;
use crate::route_match::{RouteReport, RuleSource, Target, WATCH_DURATION};

pub(crate) const MAX_GROUP_DETAIL_ROWS: usize = 4096;
const OUTPUT_LIMIT: usize = 256 * 1024;
const COMMAND_OUTPUT_LIMIT: usize = 512 * 1024;

/// Wakes a backend wait when the reader is cancelled or the child's pipes close.
#[derive(Default)]
pub(crate) struct Cancel {
    state: Mutex<Waiting>,
    changed: Condvar,
}

#[derive(Default)]
struct Waiting {
    cancelled: bool,
    open_pipes: usize,
}

impl Cancel {
    pub(crate) fn cancel(&self) {
        self.lock().cancelled = true;
        self.changed.notify_all();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.lock().cancelled
    }

    fn open(&self, pipes: usize) {
        self.lock().open_pipes += pipes;
    }

    fn close(&self) {
        self.lock().open_pipes -= 1;
        self.changed.notify_all();
    }

    /// Blocks until every pipe has closed, or for at most `limit` when one is given.
    fn wait(&self, deadline: Instant, limit: Option<Duration>) -> io::Result<()> {
        let until = limit.map_or(deadline, |limit| deadline.min(Instant::now() + limit));
        let mut state = self.lock();
        loop {
            if state.cancelled {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "读取已取消"));
            }
            if limit.is_none() && state.open_pipes == 0 {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "读取超时"));
            }
            if now >= until {
                return Ok(());
            }
            state = self
                .changed
                .wait_timeout(state, until - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Query {
    Dashboard,
    ProxySelection,
    VpnStatus,
    Nodes,
    NodeScores,
    NodeGroups,
    Subscriptions,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Change {
    SelectNode {
        snapshot: String,
        index: usize,
    },
    AutoNode,
    SelectGroupMember {
        group: GroupRef,
        snapshot: String,
        index: usize,
    },
    AutoGroup {
        group: GroupRef,
        snapshot: String,
    },
    UseSubscription(String),
    UpdateSubscription(String),
    RemoveSubscription(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Request {
    Read(Query),
    RetryNodeScores(String),
    Write(Change),
    ProbeNode {
        snapshot: String,
        index: usize,
    },
    ProbeGroupMember {
        group: GroupRef,
        snapshot: String,
        index: usize,
    },
    GroupWorkspace(Option<GroupRef>),
    GroupMembers(GroupRef),
    /// A profile's details, with the device ranking when it is the active profile.
    SubscriptionDetails {
        name: String,
        active: bool,
    },
    RouteMatch(Target),
    RouteWatch(Target),
    RuleSource(String),
    RouteGroup(Vec<String>),
    Run(CommandRequest),
}

/// What a request was, carried with its result so the panel never has to guess.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Read(Query),
    RetryNodeScores,
    Write,
    ProbeNode,
    ProbeGroupMember,
    GroupWorkspace,
    GroupMembers,
    SubscriptionDetails,
    RouteMatch,
    RouteWatch,
    RuleSource,
    RouteGroup,
    Run,
}

impl Request {
    pub(crate) fn kind(&self) -> Kind {
        match self {
            Self::Read(query) => Kind::Read(*query),
            Self::RetryNodeScores(_) => Kind::RetryNodeScores,
            Self::Write(_) => Kind::Write,
            Self::ProbeNode { .. } => Kind::ProbeNode,
            Self::ProbeGroupMember { .. } => Kind::ProbeGroupMember,
            Self::GroupWorkspace(_) => Kind::GroupWorkspace,
            Self::GroupMembers(_) => Kind::GroupMembers,
            Self::SubscriptionDetails { .. } => Kind::SubscriptionDetails,
            Self::RouteMatch(_) => Kind::RouteMatch,
            Self::RouteWatch(_) => Kind::RouteWatch,
            Self::RuleSource(_) => Kind::RuleSource,
            Self::RouteGroup(_) => Kind::RouteGroup,
            Self::Run(_) => Kind::Run,
        }
    }

    pub(crate) fn is_probe(&self) -> bool {
        matches!(
            self,
            Self::ProbeNode { .. }
                | Self::ProbeGroupMember { .. }
                | Self::Read(Query::NodeScores)
                | Self::RetryNodeScores(_)
        )
    }
}

/// A failed request: what to show, and the kind when the panel can recover from it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Failure {
    pub(crate) text: String,
    pub(crate) recoverable: Option<Recoverable>,
}

impl From<String> for Failure {
    fn from(text: String) -> Self {
        Self {
            text,
            recoverable: None,
        }
    }
}

impl From<&str> for Failure {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

pub(crate) enum Reply {
    Data(Data),
    Changed(String),
    NodeDelay(u32),
    NodeScores(ScoreBatch),
    GroupDelay(GroupDelay),
    GroupWorkspace(Box<GroupWorkspace>),
    SubscriptionDetails(SubscriptionDetails),
    RouteMatch(RouteReport),
    RuleSource(RuleSource),
    Command { text: String, success: bool },
}

impl fmt::Debug for Reply {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Data(data) => formatter.debug_tuple("Data").field(data).finish(),
            Self::Changed(message) => formatter.debug_tuple("Changed").field(message).finish(),
            Self::NodeDelay(delay) => formatter.debug_tuple("NodeDelay").field(delay).finish(),
            Self::NodeScores(_) => formatter.write_str("NodeScores"),
            Self::GroupDelay(delay) => formatter.debug_tuple("GroupDelay").field(delay).finish(),
            Self::GroupWorkspace(_) => formatter.write_str("GroupWorkspace"),
            Self::SubscriptionDetails(_) => formatter.write_str("SubscriptionDetails"),
            Self::RouteMatch(_) => formatter.write_str("RouteMatch"),
            Self::RuleSource(_) => formatter.write_str("RuleSource"),
            Self::Command { success, .. } => formatter
                .debug_struct("Command")
                .field("success", success)
                .finish_non_exhaustive(),
        }
    }
}

#[derive(Debug)]
pub(crate) enum Data {
    Dashboard(DashboardLocal),
    ProxySelection(ProxySelection),
    VpnStatus(VpnPhase),
    Nodes(NodeList),
    NodeGroups(NodeGroups),
    GroupMembers(Box<GroupMembers>),
    Subscriptions(Subscriptions),
    Commands,
}

#[derive(Debug, Deserialize)]
pub(crate) struct DashboardLocal {
    pub active: bool,
    pub mihomo: bool,
    pub available_kib: Option<u64>,
    pub subscription: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ProxySelection {
    pub node: Option<String>,
    pub mode: SelectionMode,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SelectionMode {
    Auto,
    Fixed,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum VpnPhase {
    Connected,
    Connecting,
    Disconnected,
    Disconnecting,
    #[serde(rename = "not_installed")]
    NotInstalled,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct VpnStatus {
    phase: VpnPhase,
}

#[derive(Debug, Deserialize)]
pub(crate) struct NodeList {
    pub snapshot: String,
    pub nodes: Vec<Node>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Node {
    pub label: String,
    pub alive: bool,
    pub delay_ms: Option<u32>,
    pub delay_at: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GroupRef {
    pub catalog: String,
    pub index: usize,
}

#[derive(Debug, Deserialize)]
pub(crate) struct NodeGroups {
    pub snapshot: String,
    pub groups: Vec<ProxyGroup>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct ProxyGroup {
    pub label: String,
    pub kind: String,
    pub current: Option<String>,
    pub fixed: Option<String>,
    pub can_select: bool,
    pub can_auto: bool,
    #[serde(default)]
    pub automatic: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GroupMembers {
    pub group: ProxyGroup,
    #[serde(default)]
    pub identity: Option<String>,
    pub snapshot: String,
    pub members: Vec<GroupMember>,
    pub current: Option<usize>,
    pub fixed: Option<usize>,
    #[serde(default)]
    pub exit: Option<ExitChain>,
    #[serde(default)]
    pub catalog: Option<NodeGroups>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ExitChain {
    pub hops: Vec<String>,
    pub state: ExitState,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExitState {
    Resolved,
    Policy,
    Unavailable,
    Cycle,
    Limit,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GroupWorkspace {
    pub catalog: NodeGroups,
    pub opened: Option<OpenedGroup>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct OpenedGroup {
    pub index: usize,
    pub members: Box<GroupMembers>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GroupDelay {
    pub delay_ms: u32,
    pub measured_at: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GroupMember {
    pub label: String,
    pub group: bool,
    #[serde(default)]
    pub can_probe: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Subscriptions {
    pub active: String,
    pub profiles: Vec<String>,
    #[serde(default)]
    pub summaries: Vec<SubscriptionSummary>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct SubscriptionSummary {
    pub name: String,
    pub used: String,
    pub total: String,
    pub expires: Option<String>,
    #[serde(default)]
    pub exhausted: bool,
    #[serde(default)]
    pub expired: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct SubscriptionDetails {
    pub updated: String,
    pub total: String,
    pub used: String,
    pub remaining: String,
    pub expires: String,
    pub sampled: Option<String>,
    #[serde(skip)]
    pub devices: Option<Result<Box<DeviceUsage>, String>>,
}

/// Proxied traffic per device today and over the last seven days.
#[derive(Debug)]
pub(crate) struct DeviceUsage {
    pub today: UsageRanking,
    pub week: UsageRanking,
}

#[derive(Debug, Deserialize)]
pub(crate) struct UsageRanking {
    pub started: Option<String>,
    pub sources: Vec<UsageSource>,
    pub missed: Traffic,
}

#[derive(Debug, Deserialize)]
pub(crate) struct UsageSource {
    pub label: String,
    pub mac: Option<String>,
    pub up: u64,
    pub down: u64,
}

impl UsageSource {
    pub(crate) fn total(&self) -> u64 {
        self.up.saturating_add(self.down)
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub(crate) struct Traffic {
    pub up: u64,
    pub down: u64,
}

impl Traffic {
    pub(crate) fn total(self) -> u64 {
        self.up.saturating_add(self.down)
    }
}

#[derive(Deserialize)]
struct Protocol {
    version: u32,
}

#[derive(Deserialize)]
struct ProbeResult {
    delay_ms: u32,
}

#[derive(Deserialize)]
struct ChangeResult {
    message: String,
}

struct Execution {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

#[derive(Clone)]
pub(crate) struct Backend {
    path: PathBuf,
    router_root: Option<PathBuf>,
    read_timeout: Duration,
}

impl Backend {
    pub(crate) fn new(path: PathBuf) -> Result<Self, String> {
        if !path.is_absolute() {
            return Err("请指定后端的绝对路径。".into());
        }
        Ok(Self {
            path,
            router_root: None,
            read_timeout: Duration::from_secs(8),
        })
    }

    pub(crate) fn native(router_root: PathBuf) -> Result<Self, String> {
        let path = std::env::current_exe().map_err(|_| "无法找到 wrt-proxy 可执行文件。")?;
        let mut backend = Self::new(path)?;
        backend.router_root = Some(router_root);
        Ok(backend)
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        let protocol: Protocol = self
            .call(&["version"], Some(self.read_timeout), &Cancel::default())
            .map_err(|failure| failure.text)?;
        if protocol.version == 1 {
            Ok(())
        } else {
            Err(format!(
                "不支持后端接口版本 {}，需要版本 1。",
                protocol.version
            ))
        }
    }

    #[cfg(test)]
    fn request(&self, request: Request) -> Result<Reply, Failure> {
        self.request_cancelable(request, &Cancel::default())
    }

    pub(crate) fn request_cancelable(
        &self,
        request: Request,
        cancelled: &Cancel,
    ) -> Result<Reply, Failure> {
        let timeout = Some(self.read_timeout);
        match request {
            Request::Read(Query::Dashboard) => self
                .call(&["dashboard"], timeout, cancelled)
                .map(|result| Reply::Data(Data::Dashboard(result))),
            Request::Read(Query::ProxySelection) => self
                .call(&["proxy-selection"], timeout, cancelled)
                .map(|result| Reply::Data(Data::ProxySelection(result))),
            Request::Read(Query::VpnStatus) => self
                .call::<VpnStatus>(&["vpn-status"], timeout, cancelled)
                .map(|result| Reply::Data(Data::VpnStatus(result.phase))),
            Request::Read(Query::Nodes) => self
                .call(&["nodes"], timeout, cancelled)
                .map(|result| Reply::Data(Data::Nodes(result))),
            Request::Read(Query::NodeScores) => self
                .call(&["node-scores"], Some(Duration::from_secs(745)), cancelled)
                .map(Reply::NodeScores),
            Request::RetryNodeScores(previous) => self
                .call_with_input(
                    &["node-scores", "retry"],
                    Some(&previous),
                    Some(Duration::from_secs(745)),
                    cancelled,
                )
                .map(Reply::NodeScores),
            Request::Read(Query::NodeGroups) => self
                .call(&["node-groups"], timeout, cancelled)
                .map(|result| Reply::Data(Data::NodeGroups(result))),
            Request::Read(Query::Subscriptions) => {
                let result = self
                    .call(&["subscriptions", "--summary"], timeout, cancelled)
                    .or_else(|error| {
                        if cancelled.is_cancelled() {
                            return Err(error);
                        }
                        self.call(&["subscriptions"], timeout, cancelled)
                    })?;
                Ok(Reply::Data(Data::Subscriptions(result)))
            }
            Request::ProbeNode { snapshot, index } => self
                .call::<ProbeResult>(
                    &["probe-node", &snapshot, &index.to_string()],
                    timeout,
                    cancelled,
                )
                .map(|result| Reply::NodeDelay(result.delay_ms)),
            Request::ProbeGroupMember {
                group,
                snapshot,
                index,
            } => self
                .call(
                    &[
                        "probe-group-member",
                        &group.catalog,
                        &group.index.to_string(),
                        &snapshot,
                        &index.to_string(),
                    ],
                    timeout,
                    cancelled,
                )
                .map(Reply::GroupDelay),
            Request::GroupWorkspace(group) => {
                let reply = if let Some(group) = group {
                    self.call(
                        &["group-workspace", &group.catalog, &group.index.to_string()],
                        timeout,
                        cancelled,
                    )
                } else {
                    self.call(&["group-workspace"], timeout, cancelled)
                }?;
                Ok(Reply::GroupWorkspace(reply))
            }
            Request::SubscriptionDetails { name, active } => {
                let mut details: SubscriptionDetails =
                    self.call(&["subscription-details", &name], timeout, cancelled)?;
                if active {
                    let ranking = |days| {
                        self.call(&["device-usage", days], timeout, cancelled)
                            .map_err(|failure: Failure| failure.text)
                    };
                    details.devices = Some(ranking("1").and_then(|today| {
                        Ok(Box::new(DeviceUsage {
                            today,
                            week: ranking("7")?,
                        }))
                    }));
                }
                Ok(Reply::SubscriptionDetails(details))
            }
            Request::RouteMatch(target) => self
                .call_with_input(
                    &["route-match"],
                    Some(&target.to_string()),
                    timeout,
                    cancelled,
                )
                .map(Reply::RouteMatch),
            Request::RouteWatch(target) => self
                .call_with_input(
                    &["route-watch"],
                    Some(&target.to_string()),
                    Some(WATCH_DURATION + Duration::from_millis(250)),
                    cancelled,
                )
                .map(Reply::RouteMatch),
            Request::RuleSource(key) => self
                .call(&["rule-source", &key], timeout, cancelled)
                .map(Reply::RuleSource),
            Request::RouteGroup(ids) => {
                let args: Vec<_> = std::iter::once("route-group")
                    .chain(ids.iter().map(String::as_str))
                    .collect();
                self.call(&args, timeout, cancelled)
                    .map(Reply::GroupWorkspace)
            }
            Request::GroupMembers(group) => self
                .call(
                    &["group-members", &group.catalog, &group.index.to_string()],
                    timeout,
                    cancelled,
                )
                .map(|result| Reply::Data(Data::GroupMembers(result))),
            Request::Write(change) => {
                let result: ChangeResult = match change {
                    Change::SelectNode { snapshot, index } => self.call(
                        &["select-node", &snapshot, &index.to_string()],
                        None,
                        cancelled,
                    ),
                    Change::AutoNode => self.call(&["auto-node"], None, cancelled),
                    Change::SelectGroupMember {
                        group,
                        snapshot,
                        index,
                    } => self.call(
                        &[
                            "select-group-member",
                            &group.catalog,
                            &group.index.to_string(),
                            &snapshot,
                            &index.to_string(),
                        ],
                        None,
                        cancelled,
                    ),
                    Change::AutoGroup { group, snapshot } => self.call(
                        &[
                            "auto-group",
                            &group.catalog,
                            &group.index.to_string(),
                            &snapshot,
                        ],
                        None,
                        cancelled,
                    ),
                    Change::UseSubscription(name) => {
                        self.call(&["use-subscription", &name], None, cancelled)
                    }
                    Change::UpdateSubscription(name) => {
                        self.call(&["update-subscription", &name], None, cancelled)
                    }
                    Change::RemoveSubscription(name) => {
                        self.call(&["remove-subscription", &name], None, cancelled)
                    }
                }?;
                Ok(Reply::Changed(clean_message(&result.message, false)))
            }
            Request::Run(request) => self.run(request, cancelled),
        }
    }

    fn run(&self, request: CommandRequest, cancelled: &Cancel) -> Result<Reply, Failure> {
        let invocation = request.invocation(self.read_timeout)?;
        let result = self.execute(
            invocation.argv,
            invocation.stdin_line,
            invocation.deadline,
            COMMAND_OUTPUT_LIMIT,
            cancelled,
        )?;
        let mut text = clean_report(&result.stdout, &result.stderr, invocation.stdin_line);
        let success = result.status.success();
        if text.is_empty() {
            text = if success {
                "操作已完成。".into()
            } else {
                format!("后端操作失败（{}）。", result.status)
            };
        }
        Ok(Reply::Command { text, success })
    }

    fn call<T: DeserializeOwned>(
        &self,
        args: &[&str],
        timeout: Option<Duration>,
        cancelled: &Cancel,
    ) -> Result<T, Failure> {
        self.call_with_input(args, None, timeout, cancelled)
    }

    fn call_with_input<T: DeserializeOwned>(
        &self,
        args: &[&str],
        input: Option<&str>,
        timeout: Option<Duration>,
        cancelled: &Cancel,
    ) -> Result<T, Failure> {
        let argv = ["tui-api", "v1"].into_iter().chain(args.iter().copied());
        let result = self.execute(argv, input, timeout, OUTPUT_LIMIT, cancelled)?;
        if !result.status.success() {
            let recoverable = result.status.code().and_then(Recoverable::from_exit_code);
            let rolled_back = recoverable == Some(Recoverable::SubscriptionRolledBack);
            let message = clean_message(&String::from_utf8_lossy(&result.stderr), rolled_back);
            let text = if message.is_empty() {
                format!("后端操作失败（{}）。", result.status)
            } else {
                message
            };
            return Err(Failure { text, recoverable });
        }
        serde_json::from_slice(&result.stdout)
            .map_err(|_| "后端返回的 JSON 与当前面板不兼容。".into())
    }

    fn execute<'a>(
        &self,
        args: impl IntoIterator<Item = &'a str>,
        input: Option<&str>,
        timeout: Option<Duration>,
        output_limit: usize,
        cancelled: &Cancel,
    ) -> Result<Execution, String> {
        if timeout.is_some() && cancelled.is_cancelled() {
            return Err("后端查询已取消。".into());
        }
        let stdin = if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        };
        let mut child = {
            let mut command = Command::new(&self.path);
            if let Some(root) = &self.router_root {
                command.arg("--router-root").arg(root);
            }
            command
                .args(args)
                .stdin(stdin)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .spawn()
                .map_err(|error| format!("无法启动后端（{error}）。"))?
        };
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let input_pipe = child.stdin.take().zip(input);
        cancelled.open(2 + usize::from(input_pipe.is_some()));
        let (status, output, diagnostic, written) = thread::scope(|scope| {
            let closing = |result| {
                cancelled.close();
                result
            };
            let output = scope.spawn(move || closing(capture(stdout, output_limit)));
            let diagnostic = scope.spawn(move || closing(capture(stderr, OUTPUT_LIMIT)));
            let input = input_pipe.map(|(mut pipe, value)| {
                scope.spawn(move || {
                    let written = writeln!(pipe, "{value}");
                    drop(pipe);
                    cancelled.close();
                    written
                })
            });
            let status = wait_for(&mut child, timeout, cancelled);
            if status.is_err() {
                // The child owns a process group, so terminating it also closes descendant pipes.
                if let Ok(group) = i32::try_from(child.id()) {
                    // SAFETY: kill accepts numeric process group IDs and has no pointer arguments.
                    unsafe { libc::kill(-group, libc::SIGKILL) };
                }
                let _ = child.wait();
            }
            (
                status,
                output.join().expect("stdout reader"),
                diagnostic.join().expect("stderr reader"),
                input.map_or(Ok(()), |writer| writer.join().expect("stdin writer")),
            )
        });
        let status = status.map_err(|error| format!("后端查询未完成（{error}）。"))?;
        if status.success() {
            written.map_err(|error| format!("无法提交后端输入（{error}）。"))?;
        }
        Ok(Execution {
            status,
            stdout: output.map_err(|error| format!("无法读取后端输出（{error}）。"))?,
            stderr: diagnostic.map_err(|error| format!("无法读取后端诊断（{error}）。"))?,
        })
    }
}

fn wait_for(
    child: &mut Child,
    timeout: Option<Duration>,
    cancelled: &Cancel,
) -> io::Result<ExitStatus> {
    const EXIT_POLL: Duration = Duration::from_millis(10);
    let Some(timeout) = timeout else {
        return child.wait();
    };
    let deadline = Instant::now() + timeout;
    // Keep the process group ID reserved until the readers have finished or we kill it.
    cancelled.wait(deadline, None)?;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        // The child closed its pipes but has not exited yet.
        cancelled.wait(deadline, Some(EXIT_POLL))?;
    }
}

fn capture(mut reader: impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    reader
        .by_ref()
        .take((limit + 1) as u64)
        .read_to_end(&mut output)?;
    if output.len() > limit {
        io::copy(&mut reader, &mut io::sink())?;
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "输出超过大小限制",
        ));
    }
    Ok(output)
}

pub(crate) fn clean_line(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
                '�'
            } else {
                ch
            }
        })
        .collect()
}

/// Keeps the first four lines, or the first three and the last when a rolled-back
/// subscription change put its rollback notice last.
fn clean_message(value: &str, rolled_back: bool) -> String {
    let lines = value.trim().lines();
    let rollback = lines
        .clone()
        .next_back()
        .filter(|_| rolled_back && lines.clone().nth(4).is_some());
    lines
        .take(4 - usize::from(rollback.is_some()))
        .chain(rollback)
        .map(|line| clean_line(&line.chars().take(200).collect::<String>()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn clean_report(stdout: &[u8], stderr: &[u8], secret: Option<&str>) -> String {
    let mut text = String::new();
    for output in [stdout, stderr] {
        let output = String::from_utf8_lossy(output);
        let output = output.trim_end();
        let redacted;
        let output = match secret {
            Some(secret) => {
                redacted = output.replace(secret, "[已隐藏]");
                &redacted
            }
            None => output,
        };
        for line in output.lines() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&clean_line(line));
        }
    }
    text
}

#[cfg(test)]
mod tests;
