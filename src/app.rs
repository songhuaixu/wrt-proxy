use crate::backend::Subscriptions;
use crate::backend::{
    Change, DashboardLocal, Data, Failure, Kind, ProxySelection, Query, Reply, Request, VpnPhase,
    clean_line,
};
use crate::commands::{ACTIONS, CommandRequest, action_index, is_diagnostic};
use crate::core::outcome::Recoverable;

pub(crate) mod command;
pub(crate) mod diagnostic;
pub(crate) mod groups;
pub(crate) mod nodes;
pub(crate) mod panels;
pub(crate) mod route_match;
mod search;
pub(crate) mod subscriptions;
use command::{CommandForm, CommandResult};
use diagnostic::{Action as DiagnosticAction, DiagnosticResult};
use groups::{GroupScreen, Groups};
use nodes::{NodeBrowser, Row};
use panels::{Help, Latency, NodeDetails};
use subscriptions::{DetailsPanel, DetailsState};

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Effect {
    None,
    Redraw,
    CancelRead,
    LoadOverview,
    Submit(Request),
    EnqueueProbe(Request),
    CancelProbe,
    Exit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Page {
    Overview,
    Nodes,
    Subscriptions,
    Diagnostics,
    More,
    Vpn,
}

pub(crate) enum Reading<T> {
    Loading(Option<T>),
    Fresh(T),
    Unknown,
    Stale(T),
}

impl<T> Reading<T> {
    fn start(&mut self) {
        *self = Self::Loading(self.take_previous());
    }

    fn finish(&mut self, value: Option<T>) {
        *self = match value {
            Some(value) => Self::Fresh(value),
            None => self.take_previous().map_or(Self::Unknown, Self::Stale),
        };
    }

    fn take_previous(&mut self) -> Option<T> {
        match std::mem::replace(self, Self::Unknown) {
            Self::Loading(previous) => previous,
            Self::Fresh(previous) | Self::Stale(previous) => Some(previous),
            Self::Unknown => None,
        }
    }
}

pub(crate) struct Dashboard {
    pub local: Reading<DashboardLocal>,
    pub proxy: Reading<ProxySelection>,
    pub vpn: Reading<VpnPhase>,
}

pub(crate) enum Input {
    Visit(Page),
    OpenVpn,
    SearchNodes,
    SortNodes,
    ScoreNodes,
    RetryNodeScores,
    LocateNode,
    RouteHistory,
    WatchRoute,
    BrowseGroups,
    ProviderNodes,
    Details,
    Probe,
    AddSubscription,
    UpdateSubscription,
    RemoveSubscription,
    Help,
    PreviousRow,
    NextRow,
    PreviousBlock,
    NextBlock,
    FirstRow,
    LastRow,
    ColumnLeft,
    ColumnRight,
    Enter,
    Cancel,
    DeletePrevious,
    Character(char),
    Paste(String),
    PasteTooLong,
    Refresh,
    Quit,
}

pub(crate) struct Confirmation {
    pub label: String,
    pub from: String,
    change: Change,
}

impl Confirmation {
    pub(crate) fn subscription_action(&self) -> Option<(&str, &str, Option<&str>)> {
        match &self.change {
            Change::UpdateSubscription(name) => Some((&self.label, name, None)),
            Change::RemoveSubscription(name) => {
                Some((&self.label, name, Some("将清理本地档案与节点缓存。")))
            }
            _ => None,
        }
    }

    pub(crate) fn group_action(&self) -> Option<(&str, &str, &str)> {
        let title = match self.change {
            Change::SelectGroupMember { .. } => "切换组内成员？",
            Change::AutoGroup { .. } => "恢复分组自动选择？",
            _ => return None,
        };
        Some((title, &self.from, &self.label))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Outcome {
    Applied,
    Failed,
    RolledBack,
    Pending,
}

pub(crate) struct Feedback {
    pub text: String,
    pub outcome: Outcome,
}

pub(crate) enum ListActivity {
    Browsing,
    Confirm(Confirmation),
    Writing { leave: bool },
    Reloading,
    Stale,
}

pub(crate) enum Body {
    Loading,
    Overview,
    Diagnostics {
        cursor: usize,
    },
    Vpn {
        cursor: usize,
    },
    DiagnosticResult,
    RouteMatch(route_match::Panel),
    RouteHistory {
        cursor: usize,
        return_to: Option<Box<route_match::Panel>>,
    },
    Ready {
        data: Data,
        cursor: usize,
        activity: ListActivity,
    },
    Unavailable,
    CommandForm(CommandForm),
    RunningCommand {
        action: usize,
        leave: bool,
    },
    CommandResult(CommandResult),
}

pub(crate) struct App {
    pub page: Page,
    pub body: Body,
    pub feedback: Option<Feedback>,
    pub dashboard: Dashboard,
    pub diagnostic: Option<DiagnosticResult>,
    pub route_history: route_match::History,
    pub(super) route_return: Option<Box<route_match::Panel>>,
    pub nodes: NodeBrowser,
    pub groups: Groups,
    pub details: Option<NodeDetails>,
    pub help: Option<Help>,
    pub subscription_details: Option<DetailsPanel>,
    subscription_list: Option<(Subscriptions, usize)>,
}

impl App {
    pub(crate) fn new(page: Page) -> Self {
        let mut groups = Groups::default();
        groups.enter();
        Self {
            page,
            body: Body::Loading,
            feedback: None,
            dashboard: Dashboard {
                local: Reading::Unknown,
                proxy: Reading::Unknown,
                vpn: Reading::Unknown,
            },
            diagnostic: None,
            route_history: route_match::History::default(),
            route_return: None,
            nodes: NodeBrowser::default(),
            groups,
            details: None,
            help: None,
            subscription_details: None,
            subscription_list: None,
        }
    }

    pub(crate) fn input(&mut self, input: Input) -> Effect {
        if let Input::Quit = input {
            let write_pending = match &mut self.body {
                Body::Ready {
                    activity: ListActivity::Writing { leave },
                    ..
                } => Some(leave),
                Body::RunningCommand { action, leave } if !ACTIONS[*action].is_read() => {
                    Some(leave)
                }
                _ => None,
            };
            if let Some(leave) = write_pending {
                *leave = true;
                return Effect::Redraw;
            }
            return Effect::Exit;
        }
        if matches!(input, Input::Help) && !self.is_editing() {
            if self.help.take().is_none() {
                self.help = Some(Help::open(
                    self.page,
                    self.details.is_some(),
                    !matches!(self.groups.screen, GroupScreen::Provider),
                ));
            }
            return Effect::Redraw;
        }
        if let Some(help) = &mut self.help {
            return match input {
                Input::Cancel => {
                    self.help = None;
                    Effect::Redraw
                }
                other => help.scroll(other),
            };
        }
        if self.details.is_some() {
            return self.detail_input(input);
        }
        if self.subscription_details.is_some() {
            return self.subscription_details_input(input);
        }
        if self.groups.detail_top.is_some() {
            return self.group_detail_input(input);
        }
        match &mut self.body {
            Body::Ready {
                activity: ListActivity::Writing { .. },
                ..
            }
            | Body::RunningCommand { .. } => Effect::None,
            Body::CommandForm(_) => self.edit_command(input),
            Body::RouteMatch(_) => self.route_match_input(input),
            Body::RouteHistory { .. } => self.route_history_input(input),
            Body::Diagnostics { .. } if matches!(input, Input::RouteHistory) => {
                self.show_route_history()
            }
            Body::CommandResult(result) => match input {
                Input::Cancel => {
                    let cursor = result.action;
                    self.show_commands(cursor)
                }
                Input::Visit(page) => self.visit(page),
                Input::Refresh if result.can_refresh() => {
                    let action = result.action;
                    self.prepare_command(action)
                }
                other => result.scroll(other),
            },
            Body::DiagnosticResult => match input {
                Input::Cancel => self.return_from_command(action_index(&["diagnose"])),
                Input::Visit(page) => self.visit(page),
                other => self
                    .diagnostic
                    .as_mut()
                    .map_or(Effect::None, |result| result.report.scroll(other)),
            },
            Body::Ready {
                activity: ListActivity::Confirm(_),
                ..
            } => self.confirm(input),
            _ => match input {
                Input::Visit(page) => self.visit(page),
                Input::OpenVpn if self.page == Page::Overview => self.visit(Page::Vpn),
                Input::Cancel if self.page == Page::Vpn => self.visit(Page::Overview),
                Input::Cancel if self.route_return.is_some() && !self.groups.search.editing => {
                    self.return_to_route_match()
                }
                Input::Refresh if self.page != Page::More => {
                    self.nodes.scoring = false;
                    if !self.groups.awaiting_readback() {
                        self.feedback = None;
                    }
                    self.refresh()
                }
                other
                    if self.page == Page::Nodes
                        && (!matches!(self.groups.screen, GroupScreen::Provider)
                            || matches!(other, Input::BrowseGroups | Input::ProviderNodes)) =>
                {
                    self.group_input(other)
                }
                other => self.navigate(other),
            },
        }
    }

    fn read_completed(&mut self, query: Query, result: Result<Reply, Failure>) -> Effect {
        match query {
            Query::Dashboard => {
                self.dashboard.local.finish(match result {
                    Ok(Reply::Data(Data::Dashboard(data))) => Some(data),
                    _ => None,
                });
            }
            Query::VpnStatus => {
                self.dashboard.vpn.finish(match result {
                    Ok(Reply::Data(Data::VpnStatus(phase))) => Some(phase),
                    _ => None,
                });
            }
            Query::ProxySelection => {
                self.dashboard.proxy.finish(match result {
                    Ok(Reply::Data(Data::ProxySelection(selection))) => Some(selection),
                    _ => None,
                });
                if let Body::Ready {
                    data: Data::Nodes(list),
                    activity,
                    ..
                } = &self.body
                    && !matches!(activity, ListActivity::Stale | ListActivity::Reloading)
                {
                    self.nodes.mark_current(list, &self.dashboard.proxy);
                    let actual = match &self.dashboard.proxy {
                        Reading::Fresh(selection) => selection
                            .node
                            .as_deref()
                            .filter(|name| !name.is_empty())
                            .map_or_else(|| "未知".into(), clean_line),
                        _ => "读取失败".into(),
                    };
                    self.show_readback(format!("实际节点 {actual}"));
                }
            }
            Query::Nodes | Query::Subscriptions => {
                match (query, result) {
                    (Query::Nodes, Ok(Reply::Data(data @ Data::Nodes(_))))
                    | (Query::Subscriptions, Ok(Reply::Data(data @ Data::Subscriptions(_)))) => {
                        let active = match &data {
                            Data::Subscriptions(list) if !list.active.is_empty() => {
                                Some(clean_line(&list.active))
                            }
                            _ => None,
                        };
                        self.load_list(data);
                        if query == Query::Subscriptions {
                            self.show_readback(format!(
                                "实际订阅 {}",
                                active.as_deref().unwrap_or("未知")
                            ));
                        }
                    }
                    (_, Err(Failure { text, .. })) => self.failed_load(text),
                    _ => self.failed_load("后端未返回页面数据。".into()),
                }
                if query == Query::Nodes {
                    return Effect::Submit(Request::Read(Query::ProxySelection));
                }
            }
            Query::NodeGroups => return self.load_group_catalog(result),
            Query::NodeScores => return self.node_scores_completed(result),
        }
        Effect::Redraw
    }

    fn show_readback(&mut self, value: String) {
        if let Some(feedback) = &mut self.feedback
            && matches!(feedback.outcome, Outcome::Applied | Outcome::RolledBack)
        {
            feedback.text = format!("{value}\n{}", feedback.text);
        }
    }

    fn node_scores_completed(&mut self, result: Result<Reply, Failure>) -> Effect {
        self.nodes.scoring = false;
        let Body::Ready {
            data: Data::Nodes(list),
            cursor,
            ..
        } = &mut self.body
        else {
            return Effect::None;
        };
        self.feedback = Some(match result {
            Ok(Reply::NodeScores(scores))
                if scores.snapshot == list.snapshot
                    && scores.rows.len() == list.nodes.len()
                    && scores.checked <= scores.rows.len() =>
            {
                let known = scores.rows.iter().filter(|row| row.score.is_some()).count();
                let text = format!(
                    "有评分 {known}/{} · 本轮查 {}{}",
                    scores.rows.len(),
                    scores.checked,
                    if scores.rate_limited {
                        " · IPinfo.CV 限流"
                    } else if scores.blocked {
                        " · IPinfo.CV 拒绝访问"
                    } else {
                        ""
                    }
                );
                self.nodes.attach_scores(list, scores, cursor);
                Feedback {
                    text,
                    outcome: Outcome::Applied,
                }
            }
            Err(Failure { text, .. }) => Feedback {
                text,
                outcome: Outcome::Failed,
            },
            _ => Feedback {
                text: "节点列表已变更，请刷新后重试。".into(),
                outcome: Outcome::Failed,
            },
        });
        Effect::Redraw
    }

    pub(crate) fn completed(&mut self, kind: Kind, result: Result<Reply, Failure>) -> Effect {
        match kind {
            Kind::Read(query) => self.read_completed(query, result),
            Kind::RetryNodeScores => self.read_completed(Query::NodeScores, result),
            Kind::RouteMatch | Kind::RouteWatch | Kind::RuleSource => match &mut self.body {
                Body::RouteMatch(panel) => panel.complete(kind, result),
                _ => Effect::None,
            },
            Kind::RouteGroup => self.route_group_completed(result),
            Kind::GroupWorkspace => self.group_workspace_completed(result),
            Kind::ProbeGroupMember => self.group_probe_completed(result),
            Kind::GroupMembers => self.group_members_completed(result),
            Kind::ProbeNode => self.node_probe_completed(result),
            Kind::SubscriptionDetails => self.subscription_details_completed(result),
            Kind::Write | Kind::Run => self.command_completed(result),
        }
    }

    fn node_probe_completed(&mut self, result: Result<Reply, Failure>) -> Effect {
        let Some(details) = &mut self.details else {
            return Effect::None;
        };
        if !matches!(details.latency, Latency::Testing) {
            return Effect::None;
        }
        details.latency = match result {
            Ok(Reply::NodeDelay(delay)) if delay > 0 => {
                if let Body::Ready {
                    data: Data::Nodes(list),
                    cursor,
                    ..
                } = &mut self.body
                    && let Some(node) = list.nodes.get_mut(details.index)
                {
                    node.delay_ms = Some(delay);
                    node.delay_at = crate::exit_score::measurement_time();
                    self.nodes.update(list);
                    *cursor = self.nodes.position(Row::Node(details.index)).unwrap_or(0);
                }
                Latency::Measured(delay)
            }
            Err(Failure { text, .. }) => Latency::Failed(text),
            _ => Latency::Failed("后端未返回有效的节点延迟。".into()),
        };
        Effect::Redraw
    }

    fn subscription_details_completed(&mut self, result: Result<Reply, Failure>) -> Effect {
        let Some(panel) = &mut self.subscription_details else {
            return Effect::None;
        };
        if !matches!(panel.state, DetailsState::Loading) {
            return Effect::None;
        }
        panel.state = match result {
            Ok(Reply::SubscriptionDetails(details)) => DetailsState::Ready(details),
            Err(Failure { text, .. }) => DetailsState::Failed(text),
            _ => DetailsState::Failed("后端未返回订阅详情。".into()),
        };
        Effect::Redraw
    }

    /// The result of a write or a menu command: what the body is waiting on decides how it shows.
    fn command_completed(&mut self, result: Result<Reply, Failure>) -> Effect {
        match self.body {
            Body::Ready {
                activity: ListActivity::Writing { leave: true },
                ..
            }
            | Body::RunningCommand { leave: true, .. } => Effect::Exit,
            Body::RunningCommand {
                action,
                leave: false,
            } => {
                let (text, success) = match result {
                    Ok(Reply::Command { text, success }) => (text, success),
                    Err(Failure { text, .. }) => (text, false),
                    Ok(_) => ("后端未返回操作结果。".into(), false),
                };
                if self.page == Page::Vpn {
                    self.return_from_command(action);
                    self.feedback = Some(Feedback {
                        text,
                        outcome: if success {
                            Outcome::Applied
                        } else {
                            Outcome::Failed
                        },
                    });
                    return self.refresh();
                }
                if self.page == Page::Subscriptions {
                    self.return_from_command(action);
                    self.feedback = Some(Feedback {
                        text,
                        outcome: if success {
                            Outcome::Applied
                        } else {
                            Outcome::Failed
                        },
                    });
                    return self.refresh();
                }
                let result = CommandResult::new(action, text, success);
                self.body = if is_diagnostic(action) {
                    self.diagnostic = Some(DiagnosticResult::new(result));
                    Body::DiagnosticResult
                } else {
                    Body::CommandResult(result)
                };
                Effect::Redraw
            }
            Body::Ready {
                activity: ListActivity::Writing { leave: false },
                ..
            } => {
                if self.group_write_recovery(&result) {
                    return Effect::Redraw;
                }
                self.feedback = Some(match result {
                    Ok(Reply::Changed(text)) => Feedback {
                        text,
                        outcome: Outcome::Applied,
                    },
                    Err(Failure { text, recoverable }) => {
                        let restored = self.page == Page::Subscriptions
                            && recoverable == Some(Recoverable::SubscriptionRolledBack);
                        Feedback {
                            text,
                            outcome: if restored {
                                Outcome::RolledBack
                            } else {
                                Outcome::Failed
                            },
                        }
                    }
                    Ok(_) => Feedback {
                        text: "后端未返回操作结果。".into(),
                        outcome: Outcome::Failed,
                    },
                });
                self.refresh()
            }
            _ => Effect::None,
        }
    }

    fn load_list(&mut self, data: Data) {
        let cursor = match &data {
            Data::Nodes(list) => {
                let previous = match &self.body {
                    Body::Ready {
                        data: Data::Nodes(old),
                        cursor,
                        ..
                    } if old.snapshot == list.snapshot => self.nodes.row(*cursor),
                    _ => self.nodes.restore(list),
                };
                self.nodes.update(list);
                self.nodes.mark_current(list, &self.dashboard.proxy);
                previous
                    .and_then(|row| self.nodes.position(row))
                    .unwrap_or(0)
            }
            Data::Subscriptions(list) => match &self.body {
                Body::Ready {
                    data: Data::Subscriptions(old),
                    cursor,
                    ..
                } => old
                    .profiles
                    .get(*cursor)
                    .and_then(|name| list.profiles.iter().position(|profile| name == profile))
                    .unwrap_or(0),
                _ => 0,
            },
            _ => 0,
        };
        self.body = Body::Ready {
            data,
            cursor,
            activity: ListActivity::Browsing,
        };
    }

    fn mark_list_stale(&mut self) {
        if let Body::Ready { activity, .. } = &mut self.body {
            *activity = ListActivity::Stale;
        } else {
            self.body = Body::Unavailable;
        }
    }

    fn failed_load(&mut self, text: String) {
        self.mark_list_stale();
        self.feedback = Some(match self.feedback.take() {
            Some(previous) => Feedback {
                text: format!("{}\n刷新失败：{text}", previous.text),
                outcome: previous.outcome,
            },
            None => Feedback {
                text,
                outcome: Outcome::Failed,
            },
        });
    }

    fn start_list_read(&mut self) {
        if let Body::Ready { activity, .. } = &mut self.body {
            *activity = ListActivity::Reloading;
        } else {
            self.body = Body::Loading;
        }
    }

    pub(crate) fn refresh(&mut self) -> Effect {
        let query = match self.page {
            Page::Overview => {
                self.body = Body::Overview;
                self.dashboard.local.start();
                self.dashboard.vpn.start();
                self.dashboard.proxy.start();
                return Effect::LoadOverview;
            }
            Page::Nodes => {
                if let Some(effect) = self.groups_refresh() {
                    return effect;
                }
                self.start_list_read();
                self.nodes.search.editing = false;
                self.nodes.current = None;
                self.dashboard.proxy.start();
                Query::Nodes
            }
            Page::Subscriptions => {
                self.start_list_read();
                Query::Subscriptions
            }
            Page::Diagnostics => {
                if !matches!(self.body, Body::Diagnostics { .. }) {
                    self.body = Body::Diagnostics { cursor: 0 };
                }
                self.dashboard.local.start();
                Query::Dashboard
            }
            Page::More => {
                self.show_commands(0);
                return Effect::CancelRead;
            }
            Page::Vpn => {
                if !matches!(self.body, Body::Vpn { .. }) {
                    self.body = Body::Vpn { cursor: 0 };
                }
                self.dashboard.vpn.start();
                Query::VpnStatus
            }
        };
        Effect::Submit(Request::Read(query))
    }

    fn visit(&mut self, page: Page) -> Effect {
        self.nodes.search.editing = false;
        if page != self.page {
            self.route_return = None;
            if self.page == Page::Nodes {
                let list = match &self.body {
                    Body::Ready {
                        data: Data::Nodes(list),
                        cursor,
                        ..
                    } => Some((list, *cursor)),
                    _ => None,
                };
                self.nodes.remember(list);
                self.groups.enter();
            }
            if page == Page::Nodes {
                self.groups.enter();
            }
            self.page = page;
            self.body = Body::Loading;
        }
        self.feedback = None;
        self.refresh()
    }

    pub(crate) fn is_editing(&self) -> bool {
        self.page == Page::Nodes && (self.nodes.search.editing || self.groups.search.editing)
            || matches!(&self.body, Body::CommandForm(form) if form.field().is_some())
            || matches!(&self.body, Body::RouteMatch(panel) if matches!(panel.phase, route_match::Phase::Editing(_)))
    }

    fn show_commands(&mut self, cursor: usize) -> Effect {
        self.feedback = None;
        self.body = Body::Ready {
            data: Data::Commands,
            cursor,
            activity: ListActivity::Browsing,
        };
        Effect::Redraw
    }

    fn prepare_command(&mut self, action: usize) -> Effect {
        let spec = &ACTIONS[action];
        if spec.fields.is_empty() && !spec.confirm {
            return self.run_command(CommandRequest {
                action,
                values: Vec::new(),
            });
        }
        self.body = Body::CommandForm(CommandForm::new(action));
        Effect::Redraw
    }

    fn edit_command(&mut self, input: Input) -> Effect {
        let Body::CommandForm(form) = &mut self.body else {
            unreachable!("form state required");
        };
        match input {
            Input::Cancel => {
                let action = form.action;
                self.return_from_command(action)
            }
            Input::Enter if form.field().is_none() => {
                let request = CommandRequest {
                    action: form.action,
                    values: std::mem::take(&mut form.values),
                };
                self.run_command(request)
            }
            other => form.edit(other),
        }
    }

    fn return_from_command(&mut self, action: usize) -> Effect {
        match self.page {
            Page::Diagnostics => self.body = Body::Diagnostics { cursor: 0 },
            Page::Subscriptions => {
                self.body =
                    self.subscription_list
                        .take()
                        .map_or(Body::Loading, |(list, cursor)| Body::Ready {
                            data: Data::Subscriptions(list),
                            cursor,
                            activity: ListActivity::Browsing,
                        });
            }
            Page::Vpn => {
                self.body = Body::Vpn {
                    cursor: usize::from(action == action_index(&["vpn", "disconnect"])),
                }
            }
            _ => return self.show_commands(action),
        }
        self.feedback = None;
        Effect::Redraw
    }

    fn run_command(&mut self, request: CommandRequest) -> Effect {
        self.feedback = None;
        self.body = Body::RunningCommand {
            action: request.action,
            leave: false,
        };
        Effect::Submit(Request::Run(request))
    }

    fn confirm(&mut self, input: Input) -> Effect {
        let Body::Ready { activity, .. } = &mut self.body else {
            unreachable!("confirmation only exists in Ready");
        };
        match input {
            Input::Enter => {
                let next = ListActivity::Writing { leave: false };
                let ListActivity::Confirm(confirmation) = std::mem::replace(activity, next) else {
                    unreachable!("pending confirmation");
                };
                self.groups.probing = None;
                self.nodes.scoring = false;
                self.groups.start_change(&confirmation.change);
                self.feedback = None;
                Effect::Submit(Request::Write(confirmation.change))
            }
            Input::Cancel => {
                *activity = ListActivity::Browsing;
                Effect::Redraw
            }
            _ => Effect::None,
        }
    }

    fn detail_input(&mut self, input: Input) -> Effect {
        let details = self.details.as_mut().expect("open node details");
        match input {
            Input::Visit(page) => {
                self.details = None;
                self.visit(page)
            }
            Input::Cancel => {
                let testing = matches!(details.latency, Latency::Testing);
                self.details = None;
                if testing {
                    self.nodes.scoring = false;
                    Effect::CancelProbe
                } else {
                    Effect::Redraw
                }
            }
            other => {
                let Body::Ready {
                    data: Data::Nodes(list),
                    activity: ListActivity::Browsing,
                    ..
                } = &self.body
                else {
                    return Effect::None;
                };
                if matches!(other, Input::Probe) && !matches!(details.latency, Latency::Testing) {
                    details.latency = Latency::Testing;
                    return Effect::EnqueueProbe(Request::ProbeNode {
                        snapshot: list.snapshot.clone(),
                        index: details.index,
                    });
                }
                if move_row(&mut details.top, usize::MAX, other) {
                    Effect::Redraw
                } else {
                    Effect::None
                }
            }
        }
    }

    fn subscription_details_input(&mut self, input: Input) -> Effect {
        match input {
            Input::Cancel => {
                self.subscription_details = None;
                Effect::CancelRead
            }
            Input::Visit(page) => {
                self.subscription_details = None;
                self.visit(page)
            }
            other => {
                let panel = self
                    .subscription_details
                    .as_mut()
                    .expect("subscription details are open");
                if matches!(other, Input::Refresh) {
                    panel.state = DetailsState::Loading;
                    Effect::Submit(Request::SubscriptionDetails {
                        name: panel.name.clone(),
                        active: panel.active,
                    })
                } else if move_row(&mut panel.top, usize::MAX, other) {
                    Effect::Redraw
                } else {
                    Effect::None
                }
            }
        }
    }

    fn add_subscription(&mut self) -> Effect {
        let previous = std::mem::replace(&mut self.body, Body::Loading);
        let Body::Ready {
            data: Data::Subscriptions(list),
            cursor,
            ..
        } = previous
        else {
            unreachable!("adding from the subscription list");
        };
        self.subscription_list = Some((list, cursor));
        self.prepare_command(action_index(&["tui-api", "v1", "add-subscription"]))
    }

    fn navigate(&mut self, input: Input) -> Effect {
        match &mut self.body {
            Body::Diagnostics { cursor } => {
                let actions = DiagnosticAction::items(self.diagnostic.is_some());
                return if matches!(input, Input::Enter) {
                    match actions[*cursor] {
                        DiagnosticAction::Diagnose => {
                            self.prepare_command(action_index(&["diagnose"]))
                        }
                        DiagnosticAction::History => {
                            if let Some(result) = &mut self.diagnostic {
                                result.report.top = 0;
                                result.report.left = 0;
                            }
                            self.body = Body::DiagnosticResult;
                            Effect::Redraw
                        }
                        DiagnosticAction::RouteMatch => {
                            self.body = Body::RouteMatch(route_match::Panel::new());
                            Effect::Redraw
                        }
                    }
                } else if move_row(cursor, actions.len() - 1, input) {
                    Effect::Redraw
                } else {
                    Effect::None
                };
            }
            Body::Vpn { .. }
                if matches!(self.dashboard.vpn, Reading::Fresh(VpnPhase::NotInstalled)) =>
            {
                return Effect::None;
            }
            Body::Vpn { cursor } => {
                let selected = *cursor;
                return if matches!(input, Input::Enter) {
                    let operation = ["connect", "disconnect"][selected];
                    self.prepare_command(action_index(&["vpn", operation]))
                } else if move_row(cursor, 1, input) {
                    Effect::Redraw
                } else {
                    Effect::None
                };
            }
            _ => {}
        }
        let Body::Ready {
            data,
            cursor,
            activity,
        } = &mut self.body
        else {
            return Effect::None;
        };
        if matches!(activity, ListActivity::Reloading) {
            return Effect::None;
        }
        let last = match data {
            Data::Nodes(list) => {
                if matches!(activity, ListActivity::Browsing) {
                    if let Some(effect) = self.nodes.input(&input, list, cursor) {
                        return effect;
                    }
                    if matches!(input, Input::ScoreNodes) && !self.nodes.scoring {
                        self.nodes.scoring = true;
                        self.feedback = None;
                        return Effect::EnqueueProbe(Request::Read(Query::NodeScores));
                    }
                    if matches!(input, Input::RetryNodeScores) && !self.nodes.scoring {
                        return match self.nodes.retry_request() {
                            Ok(request) => {
                                self.nodes.scoring = true;
                                self.feedback = None;
                                Effect::EnqueueProbe(request)
                            }
                            Err(text) => {
                                self.feedback = Some(Feedback {
                                    text: text.into(),
                                    outcome: Outcome::Failed,
                                });
                                Effect::Redraw
                            }
                        };
                    }
                    if matches!(input, Input::Cancel) && self.nodes.scoring {
                        self.nodes.scoring = false;
                        return Effect::CancelProbe;
                    }
                    if matches!(input, Input::LocateNode) {
                        if let Some(position) = self.nodes.locate(list) {
                            *cursor = position;
                            self.feedback = None;
                        } else {
                            self.feedback = Some(Feedback {
                                text: "当前节点暂无法在列表中定位。".into(),
                                outcome: Outcome::Failed,
                            });
                        }
                        return Effect::Redraw;
                    }
                    if matches!(input, Input::Details)
                        && let Some(Row::Node(index)) = self.nodes.row(*cursor)
                    {
                        self.details = Some(NodeDetails {
                            index,
                            top: 0,
                            latency: Latency::Idle,
                        });
                        return Effect::Redraw;
                    }
                }
                self.nodes.len().saturating_sub(1)
            }
            Data::Subscriptions(subs) => {
                if matches!(activity, ListActivity::Browsing) {
                    match input {
                        Input::AddSubscription => return self.add_subscription(),
                        Input::Details => {
                            if let Some(name) = subs.profiles.get(*cursor).cloned() {
                                let active = name == subs.active;
                                self.subscription_details = Some(DetailsPanel {
                                    name: name.clone(),
                                    active,
                                    top: 0,
                                    state: DetailsState::Loading,
                                });
                                return Effect::Submit(Request::SubscriptionDetails {
                                    name,
                                    active,
                                });
                            }
                        }
                        Input::UpdateSubscription => {
                            *activity = ListActivity::Confirm(Confirmation {
                                from: clean_line(&subs.active),
                                label: "更新当前订阅？".into(),
                                change: Change::UpdateSubscription(subs.active.clone()),
                            });
                            return Effect::Redraw;
                        }
                        Input::RemoveSubscription => {
                            if let Some(name) = subs.profiles.get(*cursor) {
                                if name == &subs.active {
                                    self.feedback = Some(Feedback {
                                        text: "当前订阅不能删除，请先切换。".into(),
                                        outcome: Outcome::Failed,
                                    });
                                } else {
                                    *activity = ListActivity::Confirm(Confirmation {
                                        from: clean_line(&subs.active),
                                        label: "删除备用订阅？".into(),
                                        change: Change::RemoveSubscription(name.clone()),
                                    });
                                }
                                return Effect::Redraw;
                            }
                        }
                        _ => {}
                    }
                }
                subs.profiles.len().saturating_sub(1)
            }
            Data::Commands => ACTIONS.len().saturating_sub(1),
            _ => return Effect::None,
        };
        if matches!(input, Input::Enter) {
            if !matches!(activity, ListActivity::Browsing) {
                return Effect::None;
            }
            if matches!(data, Data::Commands) {
                let action = *cursor;
                return self.prepare_command(action);
            }
            if let Some(confirmation) =
                selected_change(data, *cursor, &self.nodes, &self.dashboard.proxy)
            {
                *activity = ListActivity::Confirm(confirmation);
                return Effect::Redraw;
            }
            return Effect::None;
        }
        if move_row(cursor, last, input) {
            Effect::Redraw
        } else {
            Effect::None
        }
    }
}

fn move_row(cursor: &mut usize, last: usize, input: Input) -> bool {
    let next = match input {
        Input::PreviousRow => cursor.saturating_sub(1),
        Input::NextRow => cursor.saturating_add(1),
        Input::PreviousBlock => cursor.saturating_sub(10),
        Input::NextBlock => cursor.saturating_add(10),
        Input::FirstRow => 0,
        Input::LastRow => last,
        _ => return false,
    }
    .min(last);
    let moved = next != *cursor;
    *cursor = next;
    moved
}

fn selected_change(
    data: &Data,
    cursor: usize,
    browser: &NodeBrowser,
    proxy: &Reading<ProxySelection>,
) -> Option<Confirmation> {
    let (change, label) = match data {
        Data::Nodes(nodes) => match browser.row(cursor)? {
            Row::Automatic => (Change::AutoNode, "恢复自动选节点？".into()),
            Row::Exit(_, _) => return None,
            Row::Node(index) => {
                let label = format!(
                    "切换至节点「{}」？",
                    clean_line(&nodes.nodes.get(index)?.label)
                );
                (
                    Change::SelectNode {
                        snapshot: nodes.snapshot.clone(),
                        index,
                    },
                    label,
                )
            }
        },
        Data::Subscriptions(subs) => {
            let name = subs.profiles.get(cursor)?;
            if name == &subs.active {
                return None;
            }
            (
                Change::UseSubscription(name.clone()),
                format!("切换至订阅「{}」？", clean_line(name)),
            )
        }
        _ => return None,
    };
    let from = match data {
        Data::Subscriptions(list) if !list.active.is_empty() => clean_line(&list.active),
        Data::Nodes(_) => {
            let label = |selection: &ProxySelection| {
                selection
                    .node
                    .as_deref()
                    .filter(|node| !node.is_empty())
                    .map_or_else(|| "未知".into(), clean_line)
            };
            match proxy {
                Reading::Fresh(selection) => label(selection),
                Reading::Loading(Some(selection)) | Reading::Stale(selection) => {
                    format!("上次读取 {}", label(selection))
                }
                _ => "未知".into(),
            }
        }
        _ => "未知".into(),
    };
    Some(Confirmation {
        label,
        from,
        change,
    })
}

#[cfg(test)]
mod tests;
