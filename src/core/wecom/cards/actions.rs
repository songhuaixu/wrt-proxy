use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

use serde::Deserialize;

use super::{View, Visitor};
use crate::core::dashboard::{VpnPhase, read_vpn_health};
use crate::core::services::{VpnAction, set_vpn, vpn_intranet_health};
use crate::core::wecom::actions::{Access, ActionId};
use crate::core::wecom::commands::{
    Catalog, Message, Subscriptions, current_profile, node_data, subscription_data,
};
use crate::core::wecom::{
    INIT, ONLINE, binding, delivery, format_time, health,
    history::{self, Incident},
    load, now, service_status,
    status::Snapshot,
    stored_time, webhook,
};
use crate::core::{diagnostic, monitor, nodes, subscription};
use crate::route_match::{RouteReport, Target};

mod incidents;
mod node;
use node::{Change, Comparison, GroupKey, Member, Window};

const CHANGED: &str = "当前状态已变化，请刷新后重新确认。";
const UNKNOWN: &str = "未知";

#[derive(Clone)]
pub(in crate::core::wecom) enum Action {
    Menu,
    Page(Page),
    Input(Input),
    Read(Read),
    Scores(crate::core::wecom::scores::Command),
    Preview(Write),
    Apply(Write, String),
    Cancel,
}

#[derive(Clone, Copy)]
pub(in crate::core::wecom) enum Page {
    Network,
    Nodes,
    Subscriptions,
    SubscriptionSetup,
    Vpn,
    History,
    Settings,
    ProxySettings,
    Memory,
    Wecom,
}

#[derive(Clone)]
pub(in crate::core::wecom) enum Input {
    Route,
    FindNode(Window),
    Rename,
}

impl Input {
    pub(in crate::core::wecom) fn prompt(&self) -> &'static str {
        match self {
            Self::Route => "发送域名、IPv4 或 IPv6。群里请输入 @机器人 域名。发送「取消」结束。",
            Self::FindNode(_) => "发送要搜索的节点名称片段。群里请先 @机器人。发送「取消」结束。",
            Self::Rename => "发送新的订阅名称。群里请先 @机器人。发送「取消」结束。",
        }
    }

    pub(in crate::core::wecom) fn submit(&self, text: &str) -> Result<Action, &'static str> {
        match self {
            Self::Route => Ok(Action::Read(Read::Observe(Target::parse(text)?, false))),
            Self::FindNode(window)
                if text.chars().count() <= 40 && !text.chars().any(char::is_control) =>
            {
                let mut window = window.clone();
                window.search = text.into();
                window.page = 0;
                Ok(Action::Read(Read::Members(window)))
            }
            Self::FindNode(_) => Err("请输入不超过 40 字的节点名称片段。"),
            Self::Rename if subscription::valid_name(text) => {
                Ok(Action::Preview(Write::Rename(text.into())))
            }
            Self::Rename => Err("名称须为 1–32 个汉字、字母、数字、下划线或连字符。"),
        }
    }
}

#[derive(Clone)]
pub(in crate::core::wecom) enum Read {
    Status,
    Diagnose,
    Check(bool),
    Observe(Target, bool),
    Route(Arc<RouteReading>, Target, usize, usize),
    Rule(String),
    Groups(usize),
    GroupActions(GroupKey),
    Members(Window),
    Member(Member),
    Probe(Member),
    Recommend(GroupKey),
    RecommendMain,
    Comparison(Arc<Comparison>),
    Candidate(Arc<Comparison>, usize, usize),
    Subscriptions(usize),
    Subscription(String),
    Vpn,
    Memory,
    MemoryLog,
    History(history::Filter, usize),
    HistoryDetail(history::Filter, usize, String),
    FollowUp(Incident),
    Recheck(Incident),
    Weekly,
    Doctor,
}

pub(in crate::core::wecom) struct RouteReading {
    report: RouteReport,
    at: u64,
}

#[derive(Clone, Copy)]
pub(in crate::core::wecom) enum Setting {
    Proxy,
    Autostart,
    MemoryMonitor,
}

#[derive(Clone)]
pub(in crate::core::wecom) enum Write {
    Vpn(VpnAction),
    Node(Change),
    Refresh(String),
    Switch(String),
    Rename(String),
    Remove(String),
    Sync,
    Settings(Setting, bool),
    Sample,
    Test,
    Handle(Incident),
    Mute(Incident),
}

impl Action {
    pub(in crate::core::wecom) fn needs_worker(&self) -> bool {
        matches!(self, Self::Read(_) | Self::Preview(_) | Self::Apply(..))
    }

    fn id(&self) -> Option<ActionId> {
        match self {
            Self::Menu | Self::Page(_) | Self::Cancel => None,
            Self::Input(Input::Route) => Some(ActionId::RouteLookup),
            Self::Input(Input::FindNode(_)) => Some(ActionId::NodeList),
            Self::Input(Input::Rename) => Some(ActionId::SubscriptionRename),
            Self::Scores(_) => Some(ActionId::NodeScores),
            Self::Read(read) => Some(read.id()),
            Self::Preview(change) | Self::Apply(change, _) => Some(change.id()),
        }
    }

    pub(in crate::core::wecom) fn allowed(&self, access: &Access) -> bool {
        match self {
            Self::Page(page) => page
                .view(access.group)
                .buttons
                .iter()
                .any(|(_, action)| !matches!(action, Self::Menu) && action.allowed(access)),
            _ => self.id().is_none_or(|id| access.allows(id)),
        }
    }

    pub(in crate::core::wecom) fn run(
        self,
        root: &Path,
        visitor: &Visitor,
        access: &Access,
        snapshot: Snapshot,
    ) -> Result<View, String> {
        if let Some(id) = self.id() {
            access.check(id).map_err(|denied| denied.message())?;
        }
        match self {
            Self::Menu => Ok(menu(&super::super::device_name(root))),
            Self::Page(page) => Ok(page.view(visitor.in_group())),
            Self::Cancel => Ok(View::new("已取消", "").menu()),
            Self::Input(_) | Self::Scores(_) => Err("请从菜单重新发起操作。".into()),
            Self::Read(read) => read.run(root, visitor, access.is_admin(), snapshot),
            Self::Preview(change) => {
                let (stamp, previous) = change.current(root)?;
                let title = change.title();
                let description = format!(
                    "当前 · {previous}\n目标 · {}\n{}",
                    change.target(),
                    change.impact()
                );
                Ok(View::confirm(
                    title,
                    description,
                    Self::Apply(change, stamp),
                ))
            }
            Self::Apply(change, stamp) => {
                let (current, previous) = change.current(root)?;
                if stamp != current {
                    return Err(CHANGED.into());
                }
                let title = change.title();
                let record = history::Operation::start(
                    root,
                    &visitor.user,
                    "企微卡片",
                    title,
                    &previous,
                    &change.target(),
                );
                let outcome = change.execute(root, &stamp);
                let audit_ok = record.finish(root, &outcome);
                let mut view = match outcome {
                    Ok(view) => view,
                    Err(error) => View::new("操作未完成", error).menu(),
                };
                if !audit_ok {
                    view = view.field("操作历史", "未完整写入，请查看自检");
                }
                Ok(view)
            }
        }
    }

    pub(in crate::core::wecom) fn alert_view(
        name: &str,
        service: usize,
        content: &str,
        reference: &str,
    ) -> View {
        let history = Self::Read(Read::History(history::Filter::fault(service), 0));
        let mut view = View::new(format!("{name}告警"), content)
            .field("事件编号", reference)
            .log_times()
            .button("查看时间线", history);
        view = match service {
            2 => view.button("查看内存", Self::Read(Read::Memory)),
            5 => view.button("查看订阅", Self::Read(Read::Subscriptions(0))),
            0 | 4 => view.button("查看内网 VPN", Self::Read(Read::Vpn)),
            _ => view
                .button("立即诊断", Self::Read(Read::Diagnose))
                .button("推荐备用节点", Self::Read(Read::RecommendMain)),
        };
        view.menu()
    }

    pub(in crate::core::wecom) fn incident_alert(
        name: &str,
        incident: Incident,
        content: &str,
    ) -> View {
        incidents::alert(name, incident, content)
    }

    pub(in crate::core::wecom) fn switch_notice(content: &str) -> View {
        let mut view = View::new("节点切换", content.lines().last().unwrap_or_default());
        for line in content.lines() {
            let Some((key, value)) = line.split_once(" · ") else {
                continue;
            };
            match key {
                "分组" | "原因" => view = view.field(key, value),
                "旧节点" | "新节点" => {
                    if let Some((node, stats)) = value.rsplit_once(" · 评分 ") {
                        let stats_key = if key == "旧节点" {
                            "旧节点评测"
                        } else {
                            "新节点评测"
                        };
                        view = view.field_limit(key, node, 48).field_limit(
                            stats_key,
                            format!("评分 {stats}"),
                            40,
                        );
                    }
                }
                _ => {}
            }
        }
        view.button(
            "查看切换记录",
            Self::Read(Read::History(history::Filter::operations(), 0)),
        )
        .menu()
    }
}

fn menu(name: &str) -> View {
    View::new(name, "选择要查看或操作的功能。")
        .button("概览与诊断", Action::Page(Page::Network))
        .button("节点与分组", Action::Page(Page::Nodes))
        .button("订阅", Action::Page(Page::Subscriptions))
        .button("内网 VPN", Action::Page(Page::Vpn))
        .button("告警与历史", Action::Page(Page::History))
        .button("设置与自检", Action::Page(Page::Settings))
}

impl Page {
    fn view(self, group: bool) -> View {
        use Action::{Input as Ask, Page as Open, Preview, Read as Run};
        let view = match self {
            Self::Network => View::new("概览与诊断", "")
                .button("查看状态", Run(Read::Status))
                .button("一键诊断", Run(Read::Diagnose))
                .button("查分流", Ask(Input::Route))
                .button("检查 LAN / WAN", Run(Read::Check(false)))
                .button("检查规则语法", Run(Read::Check(true))),
            Self::Nodes => {
                let view = View::new(
                    "节点与分组",
                    "进入分组后可展开节点、测速、切换和恢复自动选择。",
                )
                .button("查看分组", Run(Read::Groups(0)))
                .button("对比备用节点", Run(Read::RecommendMain));
                if group {
                    view.button(
                        "出口评分",
                        Action::Scores(crate::core::wecom::scores::Command::Open),
                    )
                } else {
                    view
                }
            }
            Self::Subscriptions => View::new("订阅", "")
                .button("查看订阅", Run(Read::Subscriptions(0)))
                .button("高级设置", Open(Self::SubscriptionSetup)),
            Self::SubscriptionSetup => View::new(
                "订阅高级设置",
                "完整地址和原始统计请在路由器的 TUI 或 SSH 输入及查看。",
            )
            .field("新增备用", "订阅页按 A")
            .field("替换、查看地址", "更多 → 订阅管理")
            .field("导入统计", "更多 → 导入订阅统计")
            .field("请求标识", "SSH 中用 subscription update")
            .button("返回订阅列表", Run(Read::Subscriptions(0))),
            Self::Vpn => View::new(
                "内网 VPN",
                "如需二次验证，请在内网 VPN 服务原有的入口完成。",
            )
            .button("刷新状态", Run(Read::Vpn))
            .button("连接", Preview(Write::Vpn(VpnAction::Connect)))
            .button("断开", Preview(Write::Vpn(VpnAction::Disconnect))),
            Self::History => View::new("告警与历史", "")
                .button("最近 7 天网络周报", Run(Read::Weekly))
                .button(
                    "最近 24 小时故障",
                    Run(Read::History(history::Filter::today(), 0)),
                )
                .button(
                    "最近 7 天故障",
                    Run(Read::History(history::Filter::week(), 0)),
                )
                .button(
                    "操作记录",
                    Run(Read::History(history::Filter::operations(), 0)),
                )
                .button("内存与日志", Open(Self::Memory)),
            Self::Settings => View::new("设置与自检", "")
                .button("分流与开机自启", Open(Self::ProxySettings))
                .button("内存监控", Open(Self::Memory))
                .button("企微自检与群绑定", Open(Self::Wecom)),
            Self::ProxySettings => View::new("分流与开机自启", "")
                .button("查看状态", Run(Read::Status))
                .button("启动分流", Preview(Write::Settings(Setting::Proxy, true)))
                .button("停止分流", Preview(Write::Settings(Setting::Proxy, false)))
                .button(
                    "启用开机自启",
                    Preview(Write::Settings(Setting::Autostart, true)),
                )
                .button(
                    "关闭开机自启",
                    Preview(Write::Settings(Setting::Autostart, false)),
                ),
            Self::Memory => View::new("内存监控", "")
                .button("内存详情", Run(Read::Memory))
                .button("最近内存日志", Run(Read::MemoryLog))
                .button("记录一次", Preview(Write::Sample))
                .button(
                    "开启定时采样",
                    Preview(Write::Settings(Setting::MemoryMonitor, true)),
                )
                .button(
                    "关闭定时采样",
                    Preview(Write::Settings(Setting::MemoryMonitor, false)),
                ),
            Self::Wecom => View::new(
                "企微设置与自检",
                "首次接入、凭据更新、服务启停及群授权确认在路由器终端完成。",
            )
            .field("配置和启停", "wecom configure / enable / disable")
            .field("本机确认群绑定", "wecom bind")
            .button("查看运行与绑定状态", Run(Read::Doctor))
            .button("测试群 Webhook", Preview(Write::Test)),
        };
        view.menu()
    }
}

impl Read {
    fn id(&self) -> ActionId {
        match self {
            Self::Status => ActionId::Status,
            Self::Diagnose | Self::Check(_) => ActionId::Diagnose,
            Self::Observe(..) | Self::Route(..) | Self::Rule(_) => ActionId::RouteLookup,
            Self::Groups(_) | Self::GroupActions(_) => ActionId::NodeGroups,
            Self::Members(_)
            | Self::Member(_)
            | Self::Recommend(_)
            | Self::RecommendMain
            | Self::Comparison(_)
            | Self::Candidate(..) => ActionId::NodeList,
            Self::Probe(_) => ActionId::NodeProbe,
            Self::Subscriptions(_) | Self::Subscription(_) => ActionId::SubscriptionList,
            Self::Vpn => ActionId::VpnStatus,
            Self::Memory | Self::MemoryLog => ActionId::MemoryRead,
            Self::History(..)
            | Self::HistoryDetail(..)
            | Self::FollowUp(_)
            | Self::Recheck(_)
            | Self::Weekly => ActionId::HistoryRead,
            Self::Doctor => ActionId::WecomDoctor,
        }
    }

    fn run(
        self,
        root: &Path,
        visitor: &Visitor,
        admin: bool,
        snapshot: Snapshot,
    ) -> Result<View, String> {
        match self {
            Self::Status => Ok(overview(root, snapshot)),
            Self::Diagnose => diagnose(root, snapshot),
            Self::Check(rules) => {
                let (title, action) = if rules {
                    ("防火墙规则语法", "render-check")
                } else {
                    ("LAN / WAN 网段", "check")
                };
                router(root, &[action])
                    .map_err(|_| format!("{title}检查失败，请在 TUI 运行相同检查查看详情。"))?;
                Ok(View::new(title, "检查通过。").menu())
            }
            Self::Observe(target, watch) => {
                let mut bytes = Vec::new();
                nodes::connections::run(root, format!("{target}\n").as_bytes(), &mut bytes, watch)?;
                let report: RouteReport =
                    serde_json::from_slice(&bytes).map_err(|_| "无法读取分流命中。")?;
                let reading = Arc::new(RouteReading { report, at: now() });
                Ok(route_view(root, reading, target, 0, 0))
            }
            Self::Route(report, target, index, chain_at) => {
                Ok(route_view(root, report, target, index, chain_at))
            }
            Self::Rule(key) => {
                let source = nodes::route_rules::source(root, &key)?;
                Ok(View::new("规则来源", "")
                    .field(
                        "位置",
                        source
                            .index
                            .map_or_else(|| UNKNOWN.into(), |index| index.to_string()),
                    )
                    .field("匹配项数", source.matches.to_string())
                    .field("策略", source.policy.unwrap_or_else(|| UNKNOWN.into()))
                    .field("禁用", if source.disabled { "是" } else { "否" })
                    .menu())
            }
            Self::Groups(page) => node::groups(root, page),
            Self::GroupActions(group) => node::actions(root, group),
            Self::Members(window) => node::members(root, window),
            Self::Member(member) => node::member(root, member),
            Self::Probe(member) => node::probe(root, member),
            Self::Recommend(group) => node::recommend(root, group),
            Self::RecommendMain => node::recommend_main(root),
            Self::Comparison(comparison) => Ok(node::comparison_view(comparison)),
            Self::Candidate(comparison, index, page) => {
                node::candidate_view(comparison, index, page)
            }
            Self::Subscriptions(page) => subscription_list(root, page),
            Self::Subscription(name) => subscription_detail(root, name),
            Self::Vpn => Ok(vpn_view(root, snapshot)),
            Self::Memory => Ok(memory(root)),
            Self::MemoryLog => memory_log(root),
            Self::History(filter, page) => {
                history_view(root, filter, page, admin && !visitor.in_group())
            }
            Self::HistoryDetail(filter, page, id) => {
                let entry = history::detail(root, &id, admin && !visitor.in_group())?;
                let mut view = View::new(entry.title, entry.text).log_times();
                if view.fields.is_empty() {
                    view = view.field("记录时间", entry.at);
                }
                if let Some(actor) = entry.actor {
                    view = view.field("发起账号", actor);
                }
                if let Some(incident) = entry.incident {
                    view = view.button("故障跟进", Action::Read(Self::FollowUp(incident)));
                }
                Ok(view
                    .button("返回记录", Action::Read(Read::History(filter, page)))
                    .menu())
            }
            Self::FollowUp(incident) => incidents::follow_up(root, incident),
            Self::Recheck(incident) => incidents::recheck(root, incident),
            Self::Weekly => incidents::weekly(root),
            Self::Doctor => doctor(root),
        }
    }
}

fn overview(root: &Path, snapshot: Snapshot) -> View {
    let boot = router(root, &["autostart", "status"]).ok();
    let profile = current_profile(root).unwrap_or_else(|_| UNKNOWN.into());
    let current = nodes::group_current(&root.join("etc/mihomo/config.json"), "PROXY").ok();
    let available = std::fs::read_to_string(root.join("proc/meminfo"))
        .ok()
        .and_then(|source| {
            monitor::numeric_field(&source, "MemAvailable:").map(|n| format!("{n} KiB"))
        });
    View::new("路由器状态", snapshot.summary())
        .field("当前订阅", profile)
        .field("当前节点", current.unwrap_or_else(|| UNKNOWN.into()))
        .field("可用内存", available.unwrap_or_else(|| UNKNOWN.into()))
        .field("分流自启", enabled(boot.as_deref(), "AUTOSTART"))
        .field("采样时间", snapshot.sample_time(root))
        .button("重新读取", Action::Read(Read::Status))
        .menu()
}

fn diagnose(root: &Path, snapshot: Snapshot) -> Result<View, String> {
    let diagnosis = diagnostic::diagnose(root, &mut io::sink())?;
    let proxy = (diagnosis.proxy_core == "READY")
        .then(|| health::https(root, true))
        .flatten();
    let first = diagnosis
        .first_failed
        .or_else(|| (proxy == Some(false)).then_some("代理出口"));
    let core = match diagnosis.proxy_core {
        "READY" => "正常",
        "DISABLED" => "未启用",
        "STOPPED" => "进程未运行",
        "UNREACHABLE" => "控制接口不可达",
        _ => UNKNOWN,
    };
    let description = format!(
        "首个失败 · {}\nMihomo · {core}  代理出口 · {}\n{}\n{}",
        first.unwrap_or("已检查项无失败"),
        probe_label(proxy),
        snapshot.vpn_summary(),
        format_time(root, now())
    );
    let mut view = View::new("网络诊断", description);
    for (label, result) in diagnosis.checks {
        view = view.field(label, probe_label(result));
    }
    Ok(view
        .field("内网 VPN 观测时间", snapshot.sample_time(root))
        .button("重新诊断", Action::Read(Read::Diagnose))
        .menu())
}

fn probe_label(result: Option<bool>) -> &'static str {
    match result {
        Some(true) => "通过",
        Some(false) => "失败",
        None => "未确定",
    }
}

fn route_view(
    root: &Path,
    reading: Arc<RouteReading>,
    target: Target,
    index: usize,
    chain_at: usize,
) -> View {
    let report = &reading.report;
    let mut view = if let Some(route) = report.routes.get(index) {
        let mut view = View::new(
            "实际分流命中",
            format!(
                "路径 {}/{} · {} 条连接\n当前快照合计 {} 条匹配",
                index + 1,
                report.routes.len(),
                route.count,
                report.total
            ),
        )
        .field("规则", format!("{} {}", route.rule, route.payload))
        .field("出口", route.exit().unwrap_or(UNKNOWN));
        for (offset, hop) in route.chain.iter().enumerate().skip(chain_at).take(4) {
            view = view.field(format!("路径第 {} 跳", offset + 1), hop);
        }
        if chain_at + 4 < route.chain.len() {
            view = view.button(
                "更多策略组",
                Action::Read(Read::Route(
                    reading.clone(),
                    target.clone(),
                    index,
                    chain_at + 4,
                )),
            );
        }
        if index + 1 < report.routes.len() {
            view = view.button(
                "下一条路径",
                Action::Read(Read::Route(reading.clone(), target.clone(), index + 1, 0)),
            );
        }
        if let Some(key) = &route.rule_key {
            view = view.button("查看规则来源", Action::Read(Read::Rule(key.clone())));
        }
        view
    } else {
        View::new("未观察到匹配连接", "请在打开目标网页或产生流量时再观察。")
    };
    if report.omitted > 0 {
        view.text
            .push_str(&format!("\n另有 {} 条路径未展示", report.omitted));
    }
    view.text
        .push_str(&format!("\n观察时间 {}", format_time(root, reading.at)));
    view.button("再观察一次", Action::Read(Read::Observe(target, true)))
        .menu()
}

fn vpn_view(root: &Path, snapshot: Snapshot) -> View {
    let phase = read_vpn_health(root)
        .map(|(phase, _)| phase)
        .unwrap_or(VpnPhase::Unknown);
    let phase_text = match phase {
        VpnPhase::Connected => "隧道已建立",
        VpnPhase::Connecting => "正在连接。如需二次验证，请先完成。",
        VpnPhase::Disconnecting => "正在断开",
        VpnPhase::TunnelMissing => "隧道不可用",
        VpnPhase::Disconnected | VpnPhase::Stopped => "已断开",
        VpnPhase::NotInstalled => crate::core::services::VPN_MISSING,
        VpnPhase::Unknown => UNKNOWN,
    };
    let health = (phase == VpnPhase::Connected)
        .then(vpn_intranet_health)
        .flatten();
    View::new("内网 VPN", phase_text)
        .field("内网", probe_label(health))
        .field("监控摘要", snapshot.vpn_summary())
        .button("刷新状态", Action::Read(Read::Vpn))
        .button("连接", Action::Preview(Write::Vpn(VpnAction::Connect)))
        .button("断开", Action::Preview(Write::Vpn(VpnAction::Disconnect)))
        .menu()
}

fn subscription_list(root: &Path, page: usize) -> Result<View, String> {
    let list: Subscriptions = subscription_data(root, &["list-json"])?;
    let mut view = View::new("订阅列表", format!("当前 · {}", list.active));
    let mut names = vec![list.active];
    names.extend(
        list.profiles
            .into_iter()
            .filter(|name| name != &names[0])
            .collect::<Vec<_>>(),
    );
    for name in names.iter().skip(page * 3).take(3) {
        view = view.button(name, Action::Read(Read::Subscription(name.clone())));
    }
    if (page + 1) * 3 < names.len() {
        view = view.button("下一页", Action::Read(Read::Subscriptions(page + 1)));
    }
    if page > 0 {
        view = view.button("上一页", Action::Read(Read::Subscriptions(page - 1)));
    } else {
        view = view.button("同步本地分组", Action::Preview(Write::Sync));
    }
    Ok(view.menu())
}

#[derive(Deserialize)]
struct Details {
    updated: String,
    total: String,
    used: String,
    remaining: String,
    expires: String,
    sampled: Option<String>,
    sample_source: String,
}

fn subscription_detail(root: &Path, name: String) -> Result<View, String> {
    let detail: Details = subscription_data(root, &["detail-json", &name])?;
    let current = current_profile(root)? == name;
    let sample = subscription::subscription_sample(root, &name);
    let freshness = match sample {
        Some(at) if now().saturating_sub(at) > 86_400 => "统计超过 24 小时",
        Some(_) => "统计为本地最近数据",
        None => "暂无流量统计",
    };
    let mut view = View::new(
        format!("订阅 · {name}"),
        format!("{}\n{freshness}", if current { "使用中" } else { "备用" }),
    )
    .field("总量", detail.total)
    .field("已使用", detail.used)
    .field("剩余", detail.remaining)
    .field("到期", stored_time(root, &detail.expires))
    .field("节点更新", stored_time(root, &detail.updated))
    .field(
        "统计时间",
        detail.sampled.map_or(UNKNOWN.into(), |at| {
            format!("{} {}", stored_time(root, &at), detail.sample_source)
        }),
    );
    if current {
        view = view
            .button("刷新订阅", Action::Preview(Write::Refresh(name)))
            .button("重命名", Action::Input(Input::Rename));
    } else {
        view = view
            .button("切换到此订阅", Action::Preview(Write::Switch(name.clone())))
            .button("删除备用订阅", Action::Preview(Write::Remove(name)));
    }
    Ok(view
        .button("返回订阅列表", Action::Read(Read::Subscriptions(0)))
        .menu())
}

fn memory(root: &Path) -> View {
    let sample = monitor::memory_sample(root).ok();
    let field = |key| {
        sample
            .as_deref()
            .and_then(|line| memory_value(line, key))
            .map_or_else(|| UNKNOWN.into(), |n| format!("{n} KiB"))
    };
    let boot = router(root, &["monitor", "status"]).ok();
    View::new("内存监控", "")
        .field("Mihomo RSS", field("rss_kib="))
        .field("Mihomo RSS 峰值", field("hwm_kib="))
        .field("系统可用内存", field("mem_available_kib="))
        .field("定时采样", enabled(boot.as_deref(), "MEMORY_MONITOR"))
        .button("查看近期日志", Action::Read(Read::MemoryLog))
        .menu()
}

fn memory_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_ascii_whitespace().find_map(|word| {
        word.strip_prefix(key)
            .filter(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn memory_log(root: &Path) -> Result<View, String> {
    let mut tail = history::Tail::<4096>::default();
    monitor::memory_log(root, false, &mut tail)?;
    let bytes = tail.into_bytes();
    let mut view = View::new("最近内存日志", "RSS / 可用内存，单位 KiB");
    for line in String::from_utf8_lossy(&bytes).lines().rev().take(6) {
        let at = line.split_ascii_whitespace().next().filter(|entry| {
            entry.len() <= 25
                && entry
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b"-T:+Z".contains(&b))
        });
        if let Some(at) = at
            && let Some(rss) = memory_value(line, "rss_kib=")
            && let Some(available) = memory_value(line, "mem_available_kib=")
        {
            let at = crate::core::time::parse_saved_timestamp(at)
                .and_then(|epoch| crate::core::time::router_time(root, epoch, c"%m-%d %H:%M"))
                .unwrap_or_else(|| at.into());
            view = view.field(at, format!("{rss} / {available}"));
        }
    }
    if view.fields.is_empty() {
        view.text = "暂无有效采样记录。".into();
    }
    Ok(view.button("内存监控", Action::Page(Page::Memory)).menu())
}

fn history_view(
    root: &Path,
    filter: history::Filter,
    page: usize,
    private: bool,
) -> Result<View, String> {
    let report = history::read(root, filter, page, private)?;
    let mut view = View::new(report.title, report.note);
    for (index, row) in report.rows.into_iter().enumerate() {
        view = view
            .field(
                format!("记录 {}", index + 1),
                format!("{} · {}", row.label, row.summary),
            )
            .button(
                format!("查看记录 {}", index + 1),
                Action::Read(Read::HistoryDetail(filter, page, row.id)),
            );
    }
    if report.more {
        view = view.button("下一页", Action::Read(Read::History(filter, page + 1)));
    }
    if page > 0 {
        view = view.button("上一页", Action::Read(Read::History(filter, page - 1)));
    }
    Ok(view.button("告警与历史", Action::Page(Page::History)))
}

fn doctor(root: &Path) -> Result<View, String> {
    let (enabled, running) = service_status(root, &root.join(INIT))?;
    let config = load(root)?;
    let group = match config {
        crate::core::wecom::Config::Bot(ref bot) => bot.group.as_ref(),
        _ => None,
    };
    let binding = binding::summary(root, group.map(|g| g.member_ids.len()));
    let webhook_receipt = config
        .webhook()
        .map_or("未配置", |url| webhook::delivery_status(root, url));
    Ok(View::new(
        "企微自检",
        if enabled {
            "开机自启已开启"
        } else {
            "开机自启已关闭"
        },
    )
    .field("企微服务", if running { "运行中" } else { "已停止" })
    .field(
        "长连接",
        if running && root.join(ONLINE).is_file() {
            "在线"
        } else {
            "离线"
        },
    )
    .field("群绑定", binding)
    .field(
        "卡片投递",
        super::super::session::card_delivery_status(root),
    )
    .field("Webhook 投递", webhook_receipt)
    .field("历史存储", history::status(root))
    .button("刷新", Action::Read(Read::Doctor))
    .menu())
}

impl Write {
    fn id(&self) -> ActionId {
        match self {
            Self::Vpn(VpnAction::Connect) => ActionId::VpnConnect,
            Self::Vpn(VpnAction::Disconnect) => ActionId::VpnDisconnect,
            Self::Node(_) => ActionId::NodeSwitch,
            Self::Refresh(_) => ActionId::SubscriptionRefresh,
            Self::Switch(_) => ActionId::SubscriptionSwitch,
            Self::Rename(_) => ActionId::SubscriptionRename,
            Self::Remove(_) => ActionId::SubscriptionRemove,
            Self::Sync => ActionId::SubscriptionSync,
            Self::Settings(Setting::Proxy, _) => ActionId::ProxyToggle,
            Self::Settings(Setting::Autostart, _) => ActionId::ProxyAutostart,
            Self::Settings(Setting::MemoryMonitor, _) => ActionId::MemoryMonitor,
            Self::Sample => ActionId::MemorySample,
            Self::Test => ActionId::WebhookTest,
            Self::Handle(_) => ActionId::IncidentHandle,
            Self::Mute(_) => ActionId::IncidentMute,
        }
    }

    fn title(&self) -> &'static str {
        match self {
            Self::Vpn(VpnAction::Connect) => "连接内网 VPN",
            Self::Vpn(VpnAction::Disconnect) => "断开内网 VPN",
            Self::Node(change) => change.title(),
            Self::Refresh(_) => "刷新订阅",
            Self::Switch(_) => "切换订阅",
            Self::Rename(_) => "重命名订阅",
            Self::Remove(_) => "删除备用订阅",
            Self::Sync => "同步本地订阅分组",
            Self::Settings(Setting::Proxy, true) => "启动分流",
            Self::Settings(Setting::Proxy, false) => "停止分流",
            Self::Settings(Setting::Autostart, true) => "开启分流自启",
            Self::Settings(Setting::Autostart, false) => "关闭分流自启",
            Self::Settings(Setting::MemoryMonitor, true) => "开启内存采样",
            Self::Settings(Setting::MemoryMonitor, false) => "关闭内存采样",
            Self::Sample => "记录一次内存",
            Self::Test => "发送 Webhook 测试消息",
            Self::Handle(_) => "标记已处理",
            Self::Mute(_) => "静音 30 分钟",
        }
    }

    fn target(&self) -> String {
        match self {
            Self::Node(change) => change.target(),
            Self::Refresh(name) | Self::Switch(name) | Self::Rename(name) | Self::Remove(name) => {
                name.clone()
            }
            Self::Handle(incident) | Self::Mute(incident) => incident.id(),
            _ => self.title().into(),
        }
    }

    fn impact(&self) -> &'static str {
        match self {
            Self::Refresh(_) | Self::Switch(_) | Self::Sync | Self::Settings(Setting::Proxy, _) => {
                "代理连接可能短暂中断。确认有效期 60 秒。"
            }
            Self::Vpn(_) => "会影响内网连接。确认有效期 60 秒。",
            Self::Remove(_) => "删除本机备用档案及其节点缓存。确认有效期 60 秒。",
            Self::Mute(_) => "暂停此服务的告警投递。监测与历史持续记录。",
            _ => "确认有效期 60 秒。",
        }
    }

    fn current(&self, root: &Path) -> Result<(String, String), String> {
        match self {
            Self::Node(change) => change.current(root),
            Self::Vpn(_) => {
                let phase = read_vpn_health(root)
                    .map(|(phase, _)| phase)
                    .unwrap_or(VpnPhase::Unknown);
                let label = match phase {
                    VpnPhase::Connected => "已连接",
                    VpnPhase::Connecting => "正在连接",
                    VpnPhase::Disconnecting => "正在断开",
                    VpnPhase::TunnelMissing => "隧道不可用",
                    VpnPhase::Disconnected | VpnPhase::Stopped => "已断开",
                    VpnPhase::NotInstalled => "未安装客户端",
                    VpnPhase::Unknown => UNKNOWN,
                };
                Ok((format!("{phase:?}"), label.into()))
            }
            Self::Settings(setting, _) => {
                let value = match setting {
                    Setting::Proxy => {
                        if root.join("var/run/wrt-proxy/active").is_file() {
                            "已启用"
                        } else {
                            "已关闭"
                        }
                    }
                    Setting::Autostart => {
                        enabled(Some(&router(root, &["autostart", "status"])?), "AUTOSTART")
                    }
                    Setting::MemoryMonitor => enabled(
                        Some(&router(root, &["monitor", "status"])?),
                        "MEMORY_MONITOR",
                    ),
                };
                Ok((value.into(), value.into()))
            }
            Self::Sample => Ok(("sample".into(), "单次采样".into())),
            Self::Test => {
                let config = load(root)?;
                config.webhook().ok_or("尚未配置群 Webhook。")?;
                Ok(("webhook".into(), "已配置群 Webhook".into()))
            }
            Self::Handle(incident) | Self::Mute(incident) => {
                let follow_up = history::follow_up(root, *incident)?;
                let current = if matches!(self, Self::Handle(_)) {
                    follow_up.handled_at
                } else {
                    delivery::muted_until(root, incident.service)
                };
                let label = match self {
                    Self::Handle(_) => current.map_or_else(
                        || "待处理".into(),
                        |at| format!("已处理 · {}", format_time(root, at)),
                    ),
                    _ => current.map_or_else(
                        || "投递已开启".into(),
                        |at| format!("静音至 {}", format_time(root, at)),
                    ),
                };
                Ok((
                    format!("{}:{current:?}", follow_up.phase.label()),
                    format!("{} · {label}", follow_up.label),
                ))
            }
            _ => {
                let list: Subscriptions = subscription_data(root, &["list-json"])?;
                match self {
                    Self::Refresh(name) if *name != list.active => return Err(CHANGED.into()),
                    Self::Switch(name) | Self::Remove(name)
                        if *name == list.active || !list.profiles.contains(name) =>
                    {
                        return Err(CHANGED.into());
                    }
                    _ => {}
                }
                Ok((list.active.clone(), format!("使用中 · {}", list.active)))
            }
        }
    }

    fn execute(self, root: &Path, stamp: &str) -> Result<View, String> {
        let title = self.title();
        let text = match self {
            Self::Node(change) => return change.execute(root, stamp),
            Self::Vpn(action) => {
                let text = set_vpn(root, action)?;
                return Ok(View::new(title, text)
                    .button("刷新状态", Action::Read(Read::Vpn))
                    .menu());
            }
            Self::Refresh(name) => {
                let before = counts(root);
                let result = subscription_write(root, &["update-json", &name], stamp, true)?;
                let after = counts(root);
                return Ok(View::new(title, result)
                    .field("订阅节点", count_change(before.0, after.0))
                    .field("策略分组", count_change(before.1, after.1))
                    .button("订阅详情", Action::Read(Read::Subscription(name)))
                    .menu());
            }
            Self::Switch(name) => subscription_write(root, &["use-json", &name], stamp, true)?,
            Self::Remove(name) => subscription_write(root, &["remove-json", &name], stamp, true)?,
            Self::Rename(name) => subscription_write(root, &["rename", &name], stamp, false)?,
            Self::Sync => subscription_write(root, &["sync-groups"], stamp, false)?,
            Self::Settings(setting, enable) => match setting {
                Setting::Proxy => {
                    router(root, &[if enable { "start" } else { "stop" }])?;
                    let active = root.join("var/run/wrt-proxy/active").is_file();
                    if active != enable {
                        return Err("分流状态待核对，请重新读取实际状态。".into());
                    }
                    if active {
                        "分流已启用。"
                    } else {
                        "分流已停止。"
                    }
                    .into()
                }
                Setting::Autostart => enabled(
                    Some(&router(
                        root,
                        &["autostart", if enable { "enable" } else { "disable" }],
                    )?),
                    "AUTOSTART",
                )
                .into(),
                Setting::MemoryMonitor => {
                    router(root, &["monitor", if enable { "start" } else { "stop" }])?;
                    enabled(
                        Some(&router(root, &["monitor", "status"])?),
                        "MEMORY_MONITOR",
                    )
                    .into()
                }
            },
            Self::Sample => {
                monitor::memory_log(root, true, &mut io::sink())?;
                "内存样本已记录。".into()
            }
            Self::Test => {
                let config = load(root)?;
                let url = config.webhook().ok_or("尚未配置群 Webhook。")?;
                webhook::ready(root)?;
                webhook::send(
                    root,
                    url,
                    &format!("{} · Webhook 测试消息。", super::super::device_name(root)),
                )?;
                "企微已接受 Webhook 测试消息。".into()
            }
            Self::Handle(incident) => {
                history::mark_handled(root, incident)?;
                return Ok(View::new(title, "已记录处理状态。监测继续运行。")
                    .button("故障详情", Action::Read(Read::FollowUp(incident)))
                    .menu());
            }
            Self::Mute(incident) => {
                delivery::mute(root, incident.service)?;
                return incidents::follow_up(root, incident);
            }
        };
        Ok(View::new(title, text).menu())
    }
}

fn subscription_write(
    root: &Path,
    args: &[&str],
    stamp: &str,
    json: bool,
) -> Result<String, String> {
    let mut output = Vec::new();
    subscription::guarded_router_command(root, args, stamp, &mut output).map_err(|error| {
        if error == "当前订阅已变更，请刷新列表后重试。" {
            CHANGED.to_owned()
        } else if crate::core::outcome::take(&error)
            == Some(crate::core::outcome::Recoverable::SubscriptionRolledBack)
        {
            "操作失败，已恢复旧订阅并通过回退验证。".to_owned()
        } else if matches!(args.first(), Some(&"update-json" | &"use-json")) {
            "订阅操作失败，旧配置和代理连通性需核对。".to_owned()
        } else {
            "订阅操作失败，请检查订阅状态和本机详情。".to_owned()
        }
    })?;
    if json {
        let result: Message =
            serde_json::from_slice(&output).map_err(|_| "结果待核对，请重新读取订阅状态。")?;
        Ok(result.message)
    } else {
        String::from_utf8(output).map_err(|_| "结果待核对，请重新读取订阅状态。".into())
    }
}

fn counts(root: &Path) -> (Option<usize>, Option<usize>) {
    let nodes = nodes::provider_size(root).ok();
    let groups = node_data::<Catalog>(root, &["node-groups"])
        .ok()
        .map(|catalog| catalog.groups.len());
    (nodes, groups)
}

fn count_change(before: Option<usize>, after: Option<usize>) -> String {
    let display = |count: Option<usize>| count.map_or_else(|| UNKNOWN.into(), |n| n.to_string());
    format!("{} → {}", display(before), display(after))
}

fn enabled(response: Option<&str>, key: &str) -> &'static str {
    match response.and_then(|result| {
        result
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
    }) {
        Some("enabled") => "已启用",
        Some("disabled") => "已关闭",
        _ => UNKNOWN,
    }
}

fn router(root: &Path, args: &[&str]) -> Result<String, String> {
    let domain = match args.first().copied() {
        Some("check" | "render-check" | "start" | "stop") => "router-network",
        Some("autostart") => "router-services",
        Some("monitor") => "router-monitor",
        _ => return Err("不支持此路由器操作。".into()),
    };
    let output = Command::new(std::env::current_exe().map_err(|_| "无法定位路由器程序。")?)
        .args(["--core", domain])
        .arg(root)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|_| "无法执行路由器操作。")?;
    if !output.status.success() {
        return Err("路由器操作失败，请在 TUI 查看详情。".into());
    }
    String::from_utf8(output.stdout).map_err(|_| "无法读取路由器操作结果。".into())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::core::wecom::{BotConfig, Config, config};

    fn bot(actions: &str) -> BotConfig {
        let text = format!(r#"{{"bot_id": "b", "secret": "s", "user_id": "owner"{actions}}}"#);
        match config(text.as_bytes()) {
            Ok(Config::Bot(bot)) => bot,
            _ => panic!("bot config expected"),
        }
    }

    fn labels(view: View, access: &Access) -> Vec<String> {
        let view = view.permit(access);
        view.buttons.into_iter().map(|(label, _)| label).collect()
    }

    #[test]
    fn menus_offer_only_what_the_visitor_may_run() {
        let root = std::env::temp_dir().join(format!("wrt-wecom-menu-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let default = bot("");
        let member = Access::new(&root, &default, "teammate", true);
        let admin = Access::new(&root, &default, "owner", true);
        assert_eq!(
            labels(menu("路由器"), &member),
            [
                "概览与诊断",
                "节点与分组",
                "订阅",
                "告警与历史",
                "设置与自检"
            ]
        );
        assert_eq!(
            labels(Page::ProxySettings.view(true), &member),
            ["查看状态", "返回菜单"]
        );
        assert_eq!(labels(Page::ProxySettings.view(true), &admin).len(), 6);
        let quiet =
            bot(r#", "actions": {"status": "off", "diagnose": "off", "route.lookup": "off"}"#);
        let admin = Access::new(&root, &quiet, "owner", true);
        assert!(!labels(menu("路由器"), &admin).contains(&"概览与诊断".to_owned()));
        fs::create_dir_all(root.join("etc/init.d")).unwrap();
        fs::write(root.join("etc/init.d/l2tp-ipsec-client"), "#!/bin/sh\n").unwrap();
        let member = Access::new(&root, &default, "teammate", true);
        assert!(labels(menu("路由器"), &member).contains(&"内网 VPN".to_owned()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_member_who_clicks_an_admin_only_button_on_a_group_alert_is_refused() {
        let root = std::env::temp_dir().join(format!("wrt-wecom-alert-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let config = bot(
            r#", "group": {"chat_id": "g", "bot_name": "测试路由", "member_ids": ["owner", "teammate"]},
                "actions": {"diagnose": "admin"}"#,
        );
        let alert = Action::alert_view("路由器", 3, "分流出口 · 异常", "fault-3-1");
        let shown = labels(alert, &Access::anyone(&root, &config, true));
        assert!(shown.contains(&"立即诊断".to_owned()), "{shown:?}");

        let body = serde_json::json!({
            "aibotid": "b", "from": {"userid": "teammate"}, "chattype": "group", "chatid": "g",
        });
        let teammate = Visitor::authorized(&config, &body).unwrap();
        let access = Access::new(&root, &config, &teammate.user, teammate.in_group());
        let snapshot = crate::core::wecom::status::Monitor::new(&root).snapshot();
        let refused = Action::Read(Read::Diagnose).run(&root, &teammate, &access, snapshot);
        assert_eq!(
            refused.err().as_deref(),
            Some("此操作需要路由器管理员权限。")
        );
        fs::remove_dir_all(root).unwrap();
    }
}
