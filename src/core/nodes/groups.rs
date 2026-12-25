use crate::core::outcome::Recoverable;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::time::local_time;
use crate::route_match::MAX_ROUTE_HOPS;

use super::{
    Controller, Lock, MAX_NODE_NAME_BYTES, ProbeScope, ResponseError, encode_segment,
    labels::PrivateLabels, managed_config, node_snapshot, read_config, require_running,
    selection_body, valid_selection, valid_snapshot, write_json, write_result,
};

const MAX_EXIT_HOPS: usize = 16;
const BAD_GROUP: &str = "Mihomo 返回了无效的分组数据。";

pub(in crate::core) enum Operation<'a> {
    Catalog,
    Workspace(Option<Target<'a>>),
    RouteWorkspace(&'a [OsString]),
    Probe(Target<'a>, &'a str, usize),
    Members(Target<'a>),
    Select(Target<'a>, &'a str, usize),
    Auto(Target<'a>, &'a str),
}

pub(in crate::core) struct Target<'a> {
    catalog: &'a str,
    index: usize,
}

impl<'a> Operation<'a> {
    pub(super) fn parse(args: &'a [OsString]) -> Result<Option<Self>, String> {
        let Some(command) = args.first().and_then(|arg| arg.to_str()) else {
            return Ok(None);
        };
        if command == "node-groups" && args.len() == 1 {
            return Ok(Some(Self::Catalog));
        }
        if command == "group-workspace" && args.len() == 1 {
            return Ok(Some(Self::Workspace(None)));
        }
        if command == "route-group" {
            let ids = &args[1..];
            if ids.is_empty()
                || ids.len() >= MAX_ROUTE_HOPS
                || !ids.iter().all(|id| id.to_str().is_some_and(valid_snapshot))
            {
                return Err("无效的查询分组标识。".into());
            }
            return Ok(Some(Self::RouteWorkspace(ids)));
        }
        if !matches!(
            command,
            "group-members"
                | "select-group-member"
                | "auto-group"
                | "group-workspace"
                | "probe-group-member"
        ) {
            return Ok(None);
        }
        let invalid = "无效的分组或成员标识。";
        let [_, catalog, index, rest @ ..] = args else {
            return Err(invalid.into());
        };
        let digest = |value: &'a OsString| value.to_str().filter(|value| valid_snapshot(value));
        let index_value = |value: &OsString| {
            value
                .to_str()
                .filter(|value| value.len() <= 7)?
                .parse::<usize>()
                .ok()
        };
        let target = Target {
            catalog: digest(catalog).ok_or(invalid)?,
            index: index_value(index).ok_or(invalid)?,
        };
        match (command, rest) {
            ("group-members", []) => Ok(Some(Self::Members(target))),
            ("group-workspace", []) => Ok(Some(Self::Workspace(Some(target)))),
            ("probe-group-member", [snapshot, index]) => Ok(Some(Self::Probe(
                target,
                digest(snapshot).ok_or(invalid)?,
                index_value(index).ok_or(invalid)?,
            ))),
            ("select-group-member", [snapshot, index]) => Ok(Some(Self::Select(
                target,
                digest(snapshot).ok_or(invalid)?,
                index_value(index).ok_or(invalid)?,
            ))),
            ("auto-group", [snapshot]) => {
                Ok(Some(Self::Auto(target, digest(snapshot).ok_or(invalid)?)))
            }
            _ => Err(invalid.into()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
enum Kind {
    Selector,
    Fallback,
    URLTest,
    LoadBalance,
    Relay,
    #[serde(other)]
    Unknown,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Selector => "Selector",
            Self::Fallback => "Fallback",
            Self::URLTest => "URLTest",
            Self::LoadBalance => "LoadBalance",
            Self::Relay => "Relay",
            Self::Unknown => "Unknown",
        }
    }
}

#[derive(Serialize)]
struct GroupView<'a> {
    label: Cow<'a, str>,
    kind: Kind,
    current: Option<Cow<'a, str>>,
    fixed: Option<Cow<'a, str>>,
    can_select: bool,
    can_auto: bool,
    automatic: Option<bool>,
}

#[derive(Serialize)]
struct CatalogView<'a> {
    snapshot: &'a str,
    groups: Vec<GroupView<'a>>,
}

#[derive(Serialize)]
struct MemberView<'a> {
    label: Cow<'a, str>,
    group: bool,
    can_probe: bool,
}

#[derive(Serialize)]
struct MembersView<'a> {
    group: GroupView<'a>,
    identity: String,
    snapshot: String,
    members: Vec<MemberView<'a>>,
    current: Option<usize>,
    fixed: Option<usize>,
    exit: ExitView<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    catalog: Option<CatalogView<'a>>,
}

#[derive(Serialize)]
struct WorkspaceView<'a> {
    catalog: CatalogView<'a>,
    opened: Option<OpenedGroup<'a>>,
    error: Option<String>,
}

#[derive(Serialize)]
struct OpenedGroup<'a> {
    index: usize,
    members: MembersView<'a>,
}

#[derive(Serialize)]
struct ExitView<'a> {
    hops: Vec<Cow<'a, str>>,
    state: ExitState,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum ExitState {
    Resolved,
    Policy,
    Unavailable,
    Cycle,
    Limit,
}

#[derive(Deserialize)]
pub(super) struct Group<Members> {
    pub(super) name: String,
    #[serde(rename = "type")]
    kind: Kind,
    now: Option<String>,
    pub(super) fixed: Option<String>,
    all: Option<Members>,
    #[serde(default)]
    hidden: bool,
}

impl<T> Group<T> {
    pub(super) fn can_auto(&self) -> bool {
        matches!(self.kind, Kind::Fallback | Kind::URLTest)
    }

    pub(super) fn can_select(&self) -> bool {
        self.can_auto() || self.kind == Kind::Selector
    }

    pub(super) fn current(&self) -> Option<&str> {
        self.now.as_deref().filter(|name| valid_name(name))
    }

    fn fixed(&self) -> Option<&str> {
        self.fixed.as_deref().filter(|name| valid_name(name))
    }

    fn display<'a>(
        &'a self,
        labels: &PrivateLabels<'_>,
        managed_leaf: Option<Option<&'a str>>,
    ) -> GroupView<'a> {
        let automatic =
            managed_leaf.is_some() && self.current() == Some(crate::core::routing::AUTO);
        GroupView {
            label: labels.line_label(&self.name),
            kind: self.kind,
            current: if automatic {
                managed_leaf.flatten().map(|name| labels.line_label(name))
            } else {
                self.current().map(|name| labels.line_label(name))
            },
            fixed: if managed_leaf.is_some() && !automatic {
                self.current().map(|name| labels.line_label(name))
            } else {
                self.fixed().map(|name| labels.line_label(name))
            },
            can_select: self.can_select(),
            can_auto: managed_leaf.is_some() || self.can_auto(),
            automatic: if managed_leaf.is_some() {
                Some(automatic)
            } else {
                self.fixed
                    .as_ref()
                    .filter(|_| self.can_auto())
                    .map(String::is_empty)
            },
        }
    }
}

pub(super) struct Catalog {
    pub(super) groups: Vec<Group<IgnoredAny>>,
    visible: Vec<usize>,
    snapshot: String,
    routing_leaf: Option<Option<String>>,
}

impl Catalog {
    pub(super) fn load(controller: &Controller, config: &Value) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Response {
            proxies: Option<Vec<Group<IgnoredAny>>>,
        }
        let mut groups = controller
            .get_json::<Response>("/group", 2, BAD_GROUP)?
            .proxies
            .unwrap_or_default();
        groups.retain(|group| group.all.is_some());
        if groups.iter().any(|group| !valid_name(&group.name)) {
            return Err(BAD_GROUP.into());
        }
        groups.sort_unstable_by(|left, right| {
            (left.name != "PROXY", &left.name).cmp(&(right.name != "PROXY", &right.name))
        });
        if groups.windows(2).any(|pair| pair[0].name == pair[1].name) {
            return Err(BAD_GROUP.into());
        }
        let routing_leaf = if managed_config(config) {
            let outer = groups.iter().find(|group| group.name == "PROXY");
            let inner = groups
                .iter()
                .find(|group| group.name == crate::core::routing::AUTO);
            match (outer, inner) {
                (Some(outer), Some(inner))
                    if outer.kind == Kind::Selector && inner.kind == Kind::Selector =>
                {
                    Some(
                        inner
                            .current()
                            .filter(|name| {
                                !builtin(name) && !groups.iter().any(|group| group.name == *name)
                            })
                            .map(str::to_owned),
                    )
                }
                _ => return Err(BAD_GROUP.into()),
            }
        } else {
            None
        };
        let visible: Vec<_> = groups
            .iter()
            .enumerate()
            .filter_map(|(index, group)| {
                (!group.hidden
                    && !(routing_leaf.is_some() && group.name == crate::core::routing::AUTO))
                    .then_some(index)
            })
            .collect();
        let snapshot = node_snapshot(visible.iter().map(|&index| groups[index].name.as_str()))?;
        Ok(Self {
            groups,
            visible,
            snapshot,
            routing_leaf,
        })
    }

    fn display<'a>(&'a self, labels: &PrivateLabels<'_>) -> CatalogView<'a> {
        CatalogView {
            snapshot: &self.snapshot,
            groups: self
                .visible
                .iter()
                .map(|&index| {
                    self.groups[index].display(labels, self.managed_leaf(&self.groups[index]))
                })
                .collect(),
        }
    }

    pub(in crate::core) fn managed_leaf<T>(&self, group: &Group<T>) -> Option<Option<&str>> {
        (group.name == "PROXY")
            .then(|| self.routing_leaf.as_ref().map(|leaf| leaf.as_deref()))
            .flatten()
    }

    pub(in crate::core) fn managed(&self) -> bool {
        self.routing_leaf.is_some()
    }

    fn resolve(&self, target: Target<'_>) -> Result<&Group<IgnoredAny>, String> {
        if self.snapshot != target.catalog {
            return Err(Recoverable::CatalogChanged.raise());
        }
        self.visible
            .get(target.index)
            .map(|&index| &self.groups[index])
            .ok_or_else(|| Recoverable::CatalogChanged.raise())
    }

    fn has_group(&self, name: &str) -> bool {
        self.groups.iter().any(|group| group.name == name)
    }

    fn route_index(&self, ids: &[OsString]) -> Result<usize, String> {
        self.visible
            .iter()
            .enumerate()
            .filter_map(|(index, &actual)| {
                let identity = node_snapshot([self.groups[actual].name.as_str()]).ok()?;
                let priority = ids.iter().position(|id| *id == identity.as_str())?;
                Some((priority, index))
            })
            .min()
            .map(|(_, index)| index)
            .ok_or_else(|| "命中链路中的分组已不可见。".into())
    }

    fn exit<'a>(&'a self, members: &'a Members, labels: &PrivateLabels<'_>) -> ExitView<'a> {
        let (names, state) = self.exit_path(members);
        let managed = self.managed_leaf(members).is_some();
        ExitView {
            hops: names
                .into_iter()
                .filter(|name| !(managed && *name == crate::core::routing::AUTO))
                .map(|name| labels.line_label(name))
                .collect(),
            state,
        }
    }

    fn exit_path<'a, T>(&'a self, group: &'a Group<T>) -> (Vec<&'a str>, ExitState) {
        let mut names = vec![group.name.as_str()];
        let mut kind = group.kind;
        let mut current = group.current();
        let state = loop {
            if matches!(kind, Kind::LoadBalance | Kind::Relay) {
                break ExitState::Policy;
            }
            let Some(name) = current else {
                break ExitState::Unavailable;
            };
            if names.contains(&name) {
                break ExitState::Cycle;
            }
            if names.len() == MAX_EXIT_HOPS {
                break ExitState::Limit;
            }
            names.push(name);
            let Some(next) = self.groups.iter().find(|group| group.name == name) else {
                break ExitState::Resolved;
            };
            kind = next.kind;
            current = next.current();
        };
        (names, state)
    }

    pub(super) fn exit_node<'a>(&'a self, group: &'a Group<IgnoredAny>) -> Option<&'a str> {
        let (names, state) = self.exit_path(group);
        match state {
            ExitState::Resolved => names.last().copied(),
            _ => None,
        }
    }
}

type Members = Group<Vec<String>>;

impl Members {
    fn load(controller: &Controller, name: &str, managed: bool) -> Result<Self, String> {
        let mut group: Self = group_request(controller, "GET", "group", name, None, decode)?;
        if group.name != name || group.hidden || group.all.is_none() {
            return Err(Recoverable::CatalogChanged.raise());
        }
        if let Some(members) = &mut group.all {
            members.retain(|member| {
                member != super::scores::GROUP
                    && !(managed && name == "PROXY" && member == crate::core::routing::AUTO)
            });
        }
        Ok(group)
    }

    fn choices(&self) -> Result<&[String], String> {
        let choices = self.all.as_deref().ok_or(BAD_GROUP)?;
        if choices.iter().any(|name| !valid_name(name)) {
            return Err(BAD_GROUP.into());
        }
        Ok(choices)
    }

    fn snapshot(&self, members: &[String]) -> Result<String, String> {
        node_snapshot(
            [self.name.as_str(), self.kind.name()]
                .into_iter()
                .chain(members.iter().map(String::as_str)),
        )
    }

    fn view<'a>(
        &'a self,
        catalog: &'a Catalog,
        labels: &PrivateLabels<'_>,
        include_catalog: bool,
    ) -> Result<MembersView<'a>, String> {
        let members = self.choices()?;
        let managed_leaf = catalog.managed_leaf(self);
        let current =
            if managed_leaf.is_some() && self.current() == Some(crate::core::routing::AUTO) {
                managed_leaf.flatten()
            } else {
                self.current()
            }
            .and_then(|name| members.iter().position(|m| m == name));
        let fixed = if managed_leaf.is_some() {
            if self.current() == Some(crate::core::routing::AUTO) {
                None
            } else {
                current
            }
        } else {
            self.fixed()
                .and_then(|name| members.iter().position(|m| m == name))
        };
        let rows = members
            .iter()
            .map(|member| {
                let group = catalog.has_group(member);
                MemberView {
                    label: labels.line_label(member),
                    group,
                    can_probe: !group && !builtin(member),
                }
            })
            .collect();
        Ok(MembersView {
            group: self.display(labels, managed_leaf),
            identity: node_snapshot([self.name.as_str()])?,
            snapshot: self.snapshot(members)?,
            members: rows,
            current,
            fixed,
            exit: catalog.exit(self, labels),
            catalog: include_catalog.then(|| catalog.display(labels)),
        })
    }
}

fn builtin(name: &str) -> bool {
    matches!(
        name,
        "DIRECT" | "REJECT" | "REJECT-DROP" | "PASS" | "COMPATIBLE"
    )
}

fn valid_name(name: &str) -> bool {
    name.len() <= MAX_NODE_NAME_BYTES && valid_selection(name)
}

pub(super) fn run(
    root: &Path,
    operation: Operation<'_>,
    output: &mut impl Write,
) -> Result<(), String> {
    run_guarded(root, operation, None, output)
}

pub(super) fn run_guarded(
    root: &Path,
    operation: Operation<'_>,
    expected: Option<super::GroupPrecondition<'_>>,
    output: &mut impl Write,
) -> Result<(), String> {
    let _lock = if matches!(operation, Operation::Select(..) | Operation::Auto(..)) {
        Some(
            Lock::exclusive(&root.join("var/run/wrt-proxy-lifecycle.lock"), true)
                .map_err(|_| "已有分流或订阅操作正在运行。")?,
        )
    } else {
        None
    };
    if let Some(expected) = &expected
        && crate::core::subscription::active_profile(&root.join("etc/mihomo/subscriptions/active"))?
            .name
            != expected.profile
    {
        return Err("当前订阅已变更，请重新查询节点。".into());
    }
    require_running()?;
    let config = read_config(&root.join("etc/mihomo/config.json"))?;
    let controller = Controller::from_value(&config)?;
    let labels = PrivateLabels::new(&config, []);
    let catalog = Catalog::load(&controller, &config)?;
    match operation {
        Operation::Catalog => write_json(output, &catalog.display(&labels)),
        Operation::Members(target) => {
            let members = Members::load(
                &controller,
                &catalog.resolve(target)?.name,
                catalog.managed(),
            )?;
            write_json(output, &members.view(&catalog, &labels, true)?)
        }
        Operation::Workspace(target) => workspace(&controller, &catalog, &labels, target, output),
        Operation::RouteWorkspace(ids) => {
            let index = catalog.route_index(ids)?;
            workspace(
                &controller,
                &catalog,
                &labels,
                Some(Target {
                    catalog: &catalog.snapshot,
                    index,
                }),
                output,
            )
        }
        Operation::Probe(target, snapshot, index) => {
            let group = Members::load(
                &controller,
                &catalog.resolve(target)?.name,
                catalog.managed(),
            )?;
            let member = confirmed_member(&group, snapshot, index)?;
            if catalog.has_group(member) || builtin(member) {
                return Err("请选择可测速的具体代理节点。".into());
            }
            let scope = member_scope(&controller, &config, member)?;
            let delay = controller.sample_delay(member, scope)?;
            let at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|time| local_time(time.as_secs(), c"%Y-%m-%d %H:%M:%S"));
            write_json(
                output,
                &serde_json::json!({"delay_ms": delay, "measured_at": at}),
            )
        }
        Operation::Select(target, snapshot, index) => change(
            &controller,
            &catalog,
            &catalog.resolve(target)?.name,
            snapshot,
            Some(index),
            expected,
            output,
        ),
        Operation::Auto(target, snapshot) => change(
            &controller,
            &catalog,
            &catalog.resolve(target)?.name,
            snapshot,
            None,
            expected,
            output,
        ),
    }
}

fn member_scope<'a>(
    controller: &Controller,
    config: &'a Value,
    member: &str,
) -> Result<ProbeScope<'a>, String> {
    let Some(providers) = config["proxy-providers"]
        .as_object()
        .filter(|map| !map.is_empty())
    else {
        return Ok(ProbeScope::TopLevel);
    };
    let inline = config["proxies"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|proxy| proxy["name"].as_str() == Some(member));
    if providers.len() == 1 && !inline {
        return Ok(ProbeScope::Provider(providers.keys().next().unwrap()));
    }

    // Mihomo keeps provider endpoints separate from the top-level proxy map.
    #[derive(Deserialize)]
    struct Inventory {
        providers: BTreeMap<String, Provider>,
    }
    #[derive(Deserialize)]
    struct Provider {
        proxies: Vec<Identity>,
    }
    #[derive(Deserialize)]
    struct Identity {
        name: String,
    }
    let inventory: Inventory =
        controller.get_json("/providers/proxies", 2, "Mihomo 返回了无效的节点来源。")?;
    let mut sources = providers.keys().filter(|name| {
        inventory
            .providers
            .get(*name)
            .is_some_and(|provider| provider.proxies.iter().any(|node| node.name == member))
    });
    let provider = sources.next();
    match (inline, provider, sources.next()) {
        (true, None, _) => Ok(ProbeScope::TopLevel),
        (false, Some(name), None) => Ok(ProbeScope::Provider(name)),
        (false, None, _) => Err("找不到该节点当前的来源，请刷新分组。".into()),
        _ => Err("多个节点来源包含同名成员，无法确认测速目标。".into()),
    }
}

fn workspace(
    controller: &Controller,
    catalog: &Catalog,
    labels: &PrivateLabels<'_>,
    target: Option<Target<'_>>,
    output: &mut impl Write,
) -> Result<(), String> {
    let index = match target {
        None => Some(0),
        Some(target) if target.catalog == catalog.snapshot => Some(target.index),
        Some(_) => None,
    };
    let candidate =
        index.and_then(|index| catalog.visible.get(index).map(|&actual| (index, actual)));
    let members = candidate
        .map(|(_, actual)| {
            Members::load(controller, &catalog.groups[actual].name, catalog.managed())
        })
        .transpose();
    let (opened, error) = match (candidate, members) {
        (Some((index, _)), Ok(Some(members))) => match members.view(catalog, labels, false) {
            Ok(view) => {
                return write_json(
                    output,
                    &WorkspaceView {
                        catalog: catalog.display(labels),
                        opened: Some(OpenedGroup {
                            index,
                            members: view,
                        }),
                        error: None,
                    },
                );
            }
            Err(error) => (None, Some(error)),
        },
        (_, Err(error)) => (None, Some(error)),
        _ => (None, None),
    };
    write_json(
        output,
        &WorkspaceView {
            catalog: catalog.display(labels),
            opened,
            error,
        },
    )
}

fn confirmed_member<'a>(
    group: &'a Members,
    snapshot: &str,
    index: usize,
) -> Result<&'a str, String> {
    let members = group.choices()?;
    if group.snapshot(members)? != snapshot {
        return Err(Recoverable::MembersChanged.raise());
    }
    let member = members
        .get(index)
        .ok_or_else(|| Recoverable::MembersChanged.raise())?;
    if members
        .iter()
        .filter(|candidate| *candidate == member)
        .count()
        > 1
    {
        return Err("此分组存在同名成员，无法确认目标。".into());
    }
    Ok(member)
}

pub(in crate::core) fn score_members(
    root: &Path,
    catalog_snapshot: &str,
    group_index: usize,
    member_snapshot: &str,
    indices: &[usize],
) -> Result<crate::exit_score::ScoreBatch, String> {
    if indices.is_empty() || indices.len() > 3 {
        return Err("每次可对比 1 到 3 个候选节点。".into());
    }
    require_running()?;
    let config = read_config(&root.join("etc/mihomo/config.json"))?;
    let controller = Controller::from_value(&config)?;
    let catalog = Catalog::load(&controller, &config)?;
    let target = Target {
        catalog: catalog_snapshot,
        index: group_index,
    };
    let group = Members::load(
        &controller,
        &catalog.resolve(target)?.name,
        catalog.managed(),
    )?;
    let names = indices
        .iter()
        .map(|&index| {
            let member = confirmed_member(&group, member_snapshot, index)?;
            if catalog.has_group(member) || builtin(member) {
                return Err("请选择具体代理节点。".into());
            }
            Ok(member.to_owned())
        })
        .collect::<Result<Vec<_>, String>>()?;
    super::scores::candidates(root, &controller, &names)
}

fn change(
    controller: &Controller,
    catalog: &Catalog,
    name: &str,
    snapshot: &str,
    index: Option<usize>,
    expected: Option<super::GroupPrecondition<'_>>,
    output: &mut impl Write,
) -> Result<(), String> {
    let group = Members::load(controller, name, catalog.managed())?;
    let managed_leaf = catalog.managed_leaf(&group);
    if let Some(expected) = expected {
        let members = group.choices()?;
        let index_of = |name: Option<&str>| {
            name.and_then(|name| members.iter().position(|member| member == name))
        };
        let current =
            if managed_leaf.is_some() && group.current() == Some(crate::core::routing::AUTO) {
                managed_leaf.flatten()
            } else {
                group.current()
            };
        let fixed = if managed_leaf.is_some() {
            (group.current() != Some(crate::core::routing::AUTO))
                .then_some(current)
                .flatten()
        } else {
            group.fixed()
        };
        if index_of(current) != expected.current || index_of(fixed) != expected.fixed {
            return Err("当前节点选择已变化，请重新确认。".into());
        }
    }
    let selected = if let Some(index) = index {
        if !group.can_select() {
            return Err("此分组由 Mihomo 自动分配。".into());
        }
        let member = confirmed_member(&group, snapshot, index)?;
        let body = selection_body(member)?;
        group_request(controller, "PUT", "proxies", name, Some(&body), |_| Ok(()))?;
        Some(member)
    } else {
        if group.snapshot(group.choices()?)? != snapshot {
            return Err(Recoverable::MembersChanged.raise());
        }
        if managed_leaf.is_some() {
            let body = selection_body(crate::core::routing::AUTO)?;
            group_request(controller, "PUT", "proxies", name, Some(&body), |_| Ok(()))?;
        } else {
            if !group.can_auto() {
                return Err("此分组没有可清除的固定选择。".into());
            }
            group_request(controller, "DELETE", "proxies", name, None, |_| Ok(()))?;
        }
        None
    };
    let actual = Members::load(controller, name, catalog.managed())
        .map_err(|_| Recoverable::WriteUnverified.raise())?;
    let applied = if managed_leaf.is_some() {
        actual.current() == Some(selected.unwrap_or(crate::core::routing::AUTO))
    } else {
        match selected {
            Some(member) if !actual.can_auto() => actual.current() == Some(member),
            _ => actual.fixed() == selected && actual.fixed.is_some(),
        }
    };
    if !applied || actual.kind != group.kind {
        return Err(Recoverable::WriteUnverified.raise());
    }
    let message = if selected.is_none() {
        "已恢复分组自动选择。"
    } else if actual.current() == selected {
        "已切换组内成员。"
    } else {
        "已固定该成员，Mihomo 当前仍使用其他成员。"
    };
    write_result(output, message, true)
}

fn decode<T: DeserializeOwned>(reader: &mut dyn Read) -> Result<T, ResponseError> {
    serde_json::from_reader(reader).map_err(|_| ResponseError::Invalid)
}

fn group_request<T>(
    controller: &Controller,
    method: &str,
    namespace: &str,
    name: &str,
    body: Option<&[u8]>,
    decode: impl FnOnce(&mut dyn Read) -> Result<T, ResponseError>,
) -> Result<T, String> {
    let path = format!("/{namespace}/{}", encode_segment(name));
    controller
        .call(method, &path, Duration::from_secs(3), body, decode)
        .map_err(|error| error.message(BAD_GROUP))
}
