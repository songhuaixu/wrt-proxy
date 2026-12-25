use std::collections::HashMap;
use std::fmt::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::actions::{ActionId, Found, split};
use crate::core::services::{VpnAction, set_vpn};
use crate::core::{nodes, subscription};

const PAGE_SIZE: usize = 8;
const VIEW_VALID: Duration = Duration::from_secs(300);
const CONFIRM_VALID: Duration = Duration::from_secs(60);
const STALE_VIEW: &str = "请先发「查询节点」，再使用该页显示的节点序号。";

#[derive(Default)]
pub(super) struct Commands {
    members: HashMap<String, Member>,
    sequence: u32,
}

#[derive(Default)]
struct Member {
    view: Option<NodePage>,
    pending: Option<Confirmation>,
}

struct Confirmation {
    code: u32,
    until: Instant,
    task: Task,
}

struct NodePage {
    group: GroupTarget,
    snapshot: String,
    profile: String,
    first: usize,
    rows: Vec<Row>,
    can_select: bool,
    until: Instant,
}

#[derive(Clone)]
struct GroupTarget {
    catalog: String,
    index: usize,
    label: String,
}

#[derive(Deserialize)]
pub(super) struct Row {
    pub(super) label: String,
    pub(super) can_probe: bool,
}

pub(super) enum Answer {
    Text(String),
    Work(Task),
}

pub(super) enum Task {
    Vpn(VpnAction),
    Subscriptions(usize),
    Groups(usize),
    Nodes { label: Option<String>, page: usize },
    Switch(String),
    Member(MemberTarget),
}

pub(super) struct MemberTarget {
    group: GroupTarget,
    snapshot: String,
    index: usize,
    label: String,
    profile: String,
    measure: bool,
}

pub(super) struct ResultMessage {
    pub(super) text: String,
    view: Option<NodePage>,
}

impl Commands {
    pub(super) fn prepare(&mut self, owner: &str, found: Found<'_>) -> Option<Answer> {
        let argument = found.argument;
        Some(match found.id {
            ActionId::SubscriptionList => match page_number(argument) {
                Some(page) => Answer::Work(Task::Subscriptions(page)),
                None => Answer::Text("请使用「查询订阅 [页码]」。".into()),
            },
            ActionId::NodeGroups => match page_number(argument) {
                Some(page) => Answer::Work(Task::Groups(page)),
                None => Answer::Text("请使用「查询分组 [页码]」。".into()),
            },
            ActionId::NodeList => {
                let (first, trailing) = split(argument);
                let (page, label) = if let Some(page) = number(first) {
                    (page, trailing)
                } else {
                    (1, argument)
                };
                Answer::Work(Task::Nodes {
                    label: (!label.is_empty()).then(|| label.to_owned()),
                    page,
                })
            }
            ActionId::SubscriptionSwitch if subscription::valid_name(argument) => self
                .confirmation(
                    owner,
                    Task::Switch(argument.to_owned()),
                    format!("切换订阅为 {argument}"),
                ),
            ActionId::NodeProbe | ActionId::NodeSwitch => {
                let measure = found.id == ActionId::NodeProbe;
                match self.member_target(owner, argument, measure) {
                    Ok(target) if measure => Answer::Work(Task::Member(target)),
                    Ok(target) => {
                        let summary =
                            format!("{} · 更换节点为 {}", target.group.label, target.label);
                        self.confirmation(owner, Task::Member(target), summary)
                    }
                    Err(error) => Answer::Text(error.into()),
                }
            }
            _ => return None,
        })
    }

    fn member_target(
        &self,
        owner: &str,
        argument: &str,
        measure: bool,
    ) -> Result<MemberTarget, &'static str> {
        let view = self
            .members
            .get(owner)
            .and_then(|state| state.view.as_ref())
            .filter(|view| Instant::now() < view.until)
            .ok_or(STALE_VIEW)?;
        let index = number(argument).ok_or("请填写查询结果中显示的节点序号。")? - 1;
        let row = index
            .checked_sub(view.first)
            .and_then(|offset| view.rows.get(offset))
            .ok_or("这个序号不在你最近查询的节点页，请重新查询。")?;
        if measure && !row.can_probe {
            return Err("请选择可测速的具体代理节点。");
        }
        if !measure && !view.can_select {
            return Err("此分组由 Mihomo 自动分配。");
        }
        Ok(MemberTarget {
            group: view.group.clone(),
            snapshot: view.snapshot.clone(),
            index,
            label: row.label.clone(),
            profile: view.profile.clone(),
            measure,
        })
    }

    fn confirmation(&mut self, owner: &str, task: Task, summary: String) -> Answer {
        self.sequence = (self.sequence + 1) % 1_000_000;
        let code = self.sequence;
        self.members.entry(owner.into()).or_default().pending = Some(Confirmation {
            code,
            until: Instant::now() + CONFIRM_VALID,
            task,
        });
        Answer::Text(format!(
            "待确认 · {summary}\n请在 60 秒内 @ 我发送「确认 {code:06}」。"
        ))
    }

    pub(super) fn accept(&mut self, owner: &str, key: &str, busy: bool) -> Answer {
        let Some(pending) = self.members.get_mut(owner).map(|state| &mut state.pending) else {
            return Answer::Text("请先发起切换操作。".into());
        };
        let valid = pending.as_ref().is_some_and(|pending| {
            Instant::now() < pending.until
                && key.len() == 6
                && key.bytes().all(|digit| digit.is_ascii_digit())
                && key.parse::<u32>() == Ok(pending.code)
        });
        if !valid {
            return Answer::Text("确认码无效或已超时，请核对消息。".into());
        }
        if busy {
            return Answer::Text("已有操作正在执行，请稍后再确认。".into());
        }
        Answer::Work(pending.take().expect("validated confirmation").task)
    }

    pub(super) fn remember_view(&mut self, owner: &str, result: ResultMessage) {
        if let Some(view) = result.view {
            self.members.entry(owner.into()).or_default().view = Some(view);
        }
    }
}

impl Task {
    pub(super) fn audit(&self) -> Option<(&'static str, String)> {
        Some(match self {
            Self::Vpn(VpnAction::Connect) => ("连接内网 VPN", "内网 VPN".into()),
            Self::Vpn(VpnAction::Disconnect) => ("断开内网 VPN", "内网 VPN".into()),
            Self::Switch(name) => ("切换订阅", name.clone()),
            Self::Member(target) if !target.measure => (
                "切换节点",
                format!("{} → {}", target.group.label, target.label),
            ),
            _ => return None,
        })
    }

    pub(super) fn is_vpn(&self) -> bool {
        matches!(self, Self::Vpn(_))
    }

    pub(super) fn changes_state(&self) -> bool {
        matches!(self, Self::Vpn(_) | Self::Switch(_))
            || matches!(self, Self::Member(target) if !target.measure)
    }

    pub(super) fn run(self, root: &Path) -> Result<ResultMessage, String> {
        let text = match self {
            Self::Vpn(action) => set_vpn(root, action)?.into(),
            Self::Subscriptions(page) => subscriptions(root, page)?,
            Self::Groups(page) => groups(root, page)?,
            Self::Nodes { label, page } => return node_page(root, label.as_deref(), page),
            Self::Switch(name) => {
                let result: Message = subscription_data(root, &["use-json", &name])?;
                result.message
            }
            Self::Member(target) => target.run(root)?,
        };
        Ok(ResultMessage { text, view: None })
    }
}

impl MemberTarget {
    fn run(self, root: &Path) -> Result<String, String> {
        if current_profile(root)? != self.profile {
            return Err("当前订阅已变更，请重新查询节点。".into());
        }
        let command = if self.measure {
            "probe-group-member"
        } else {
            "select-group-member"
        };
        let args = [
            command,
            &self.group.catalog,
            &self.group.index.to_string(),
            &self.snapshot,
            &self.index.to_string(),
        ];
        if self.measure {
            let delay: Delay = node_data(root, &args)?;
            Ok(format!("{} · {} ms", self.label, delay.delay_ms))
        } else {
            let result: Message = node_data(root, &args)?;
            Ok(format!("{} · {}", self.label, result.message))
        }
    }
}

pub(super) fn node_data<T: serde::de::DeserializeOwned>(
    root: &Path,
    args: &[&str],
) -> Result<T, String> {
    let mut bytes = Vec::new();
    nodes::group_command(root, args, &mut bytes)?;
    serde_json::from_slice(&bytes).map_err(|_| "无法读取分组或节点结果。".into())
}

pub(super) fn subscription_data<T: serde::de::DeserializeOwned>(
    root: &Path,
    args: &[&str],
) -> Result<T, String> {
    let mut bytes = Vec::new();
    subscription::router_command(root, args, &mut bytes)?;
    serde_json::from_slice(&bytes).map_err(|_| "无法读取订阅结果。".into())
}

#[derive(Deserialize)]
pub(super) struct Message {
    pub(super) message: String,
}

#[derive(Deserialize)]
pub(super) struct Delay {
    pub(super) delay_ms: u64,
}

#[derive(Deserialize)]
pub(super) struct Catalog {
    pub(super) snapshot: String,
    pub(super) groups: Vec<Group>,
}

#[derive(Deserialize)]
pub(super) struct Group {
    pub(super) label: String,
    pub(super) current: Option<String>,
    pub(super) can_select: bool,
    #[serde(default)]
    pub(super) can_auto: bool,
    #[serde(default)]
    pub(in crate::core) automatic: Option<bool>,
}

#[derive(Deserialize)]
pub(super) struct GroupMembers {
    pub(super) group: Group,
    pub(super) snapshot: String,
    pub(super) members: Vec<Row>,
    pub(super) current: Option<usize>,
    pub(super) fixed: Option<usize>,
    pub(super) exit: Option<GroupExit>,
}

#[derive(Deserialize)]
pub(super) struct GroupExit {
    pub(super) hops: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct Subscriptions {
    pub(super) active: String,
    pub(super) profiles: Vec<String>,
}

fn subscriptions(root: &Path, page: usize) -> Result<String, String> {
    let result: Subscriptions = subscription_data(root, &["list-json"])?;
    let standby: Vec<_> = result
        .profiles
        .iter()
        .filter(|name| **name != result.active)
        .collect();
    let (first, pages) = page_start(standby.len(), page)?;
    let mut text = format!(
        "当前订阅 · {}\n备用订阅 · 第 {page}/{pages} 页",
        result.active
    );
    for name in standby.into_iter().skip(first).take(PAGE_SIZE) {
        let _ = write!(text, "\n备用 · {name}");
    }
    text.push_str("\n切换请发送「切换订阅 名称」。");
    Ok(text)
}

fn groups(root: &Path, page: usize) -> Result<String, String> {
    let catalog: Catalog = node_data(root, &["node-groups"])?;
    let (first, pages) = page_start(catalog.groups.len(), page)?;
    let mut text = format!("分流分组 · 第 {page}/{pages} 页");
    for group in catalog.groups.iter().skip(first).take(PAGE_SIZE) {
        let _ = write!(text, "\n{}", short(&group.label));
        if let Some(current) = &group.current {
            let _ = write!(text, " · {}", short(current));
        }
    }
    text.push_str("\n查看成员请发送「查询节点 分组全名」。");
    Ok(text)
}

fn node_page(root: &Path, label: Option<&str>, page: usize) -> Result<ResultMessage, String> {
    let profile = current_profile(root)?;
    let catalog: Catalog = node_data(root, &["node-groups"])?;
    let index = if let Some(label) = label {
        let mut matches = catalog
            .groups
            .iter()
            .enumerate()
            .filter(|(_, group)| group.label == label || short(&group.label) == label);
        let (index, _) = matches.next().ok_or("找不到该分组，请查询分组列表。")?;
        if matches.next().is_some() {
            return Err("分组显示名称重复，请在终端面板选择。".into());
        }
        index
    } else {
        if catalog.groups.is_empty() {
            return Err("未找到可查看的分组。".into());
        }
        0
    };
    let target = GroupTarget {
        catalog: catalog.snapshot,
        index,
        label: short(&catalog.groups[index].label),
    };
    let details: GroupMembers = node_data(
        root,
        &["group-members", &target.catalog, &index.to_string()],
    )?;
    let (first, pages) = page_start(details.members.len(), page)?;
    let mut text = format!("{} · 第 {page}/{pages} 页", short(&details.group.label));
    if let Some(current) = &details.group.current {
        let _ = write!(text, "\n当前 · {}", short(current));
    }
    let rows: Vec<_> = details
        .members
        .into_iter()
        .skip(first)
        .take(PAGE_SIZE)
        .map(|row| Row {
            label: short(&row.label),
            can_probe: row.can_probe,
        })
        .collect();
    for (offset, row) in rows.iter().enumerate() {
        let index = first + offset;
        let mark = if details.current == Some(index) {
            "（当前）"
        } else {
            ""
        };
        let _ = write!(text, "\n{}. {}{mark}", index + 1, row.label);
    }
    text.push_str("\n查询节点延迟 序号 ｜ 更换节点 序号");
    let view = NodePage {
        group: target,
        snapshot: details.snapshot,
        profile,
        first,
        rows,
        can_select: details.group.can_select,
        until: Instant::now() + VIEW_VALID,
    };
    Ok(ResultMessage {
        text,
        view: Some(view),
    })
}

pub(super) fn current_profile(root: &Path) -> Result<String, String> {
    subscription::active_profile(&root.join("etc/mihomo/subscriptions/active"))
        .map(|profile| profile.name)
}

fn page_start(count: usize, page: usize) -> Result<(usize, usize), String> {
    let pages = count.div_ceil(PAGE_SIZE).max(1);
    if page > pages {
        return Err(format!("页码超出范围，可查询第 1–{pages} 页。"));
    }
    Ok(((page - 1) * PAGE_SIZE, pages))
}

fn page_number(value: &str) -> Option<usize> {
    if value.is_empty() {
        Some(1)
    } else {
        number(value)
    }
}

fn number(value: &str) -> Option<usize> {
    (value.len() <= 6)
        .then_some(value)?
        .parse::<usize>()
        .ok()
        .filter(|value| *value > 0)
}

pub(super) fn short(label: &str) -> String {
    label.chars().take(40).collect()
}
