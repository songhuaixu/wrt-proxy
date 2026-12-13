use super::{App, Body, Effect, Input, move_row};
use crate::app::diagnostic::Action;
use crate::backend::{Failure, Kind, Reply, Request};
use crate::route_match::{
    INVALID_TARGET, MAX_TARGET_BYTES, Route, RouteReport, RuleSource, Target,
};

pub(crate) struct Panel {
    pub target: String,
    pub phase: Phase,
    pub inspection: Option<Inspection>,
    pub notice: Option<String>,
    pub comparison: Option<String>,
    previous: Option<RouteReport>,
}

pub(crate) enum Inspection {
    Group,
    Watch,
    Rule { state: RuleState, left: u16 },
}

pub(crate) enum RuleState {
    Loading,
    Local,
    Ready(Result<RuleSource, String>),
}

#[derive(Default)]
pub(crate) struct History {
    pub targets: Vec<String>,
}

impl History {
    fn remember(&mut self, target: &Target) {
        let text = target.to_string();
        if self.targets.first() == Some(&text) {
            return;
        }
        self.targets.retain(|entry| *entry != text);
        self.targets.truncate(4);
        self.targets.insert(0, text);
    }
}

pub(crate) enum Phase {
    Editing(Option<&'static str>),
    Loading,
    Result {
        report: Result<RouteReport, String>,
        cursor: usize,
        left: u16,
    },
}

impl Panel {
    pub(super) fn new() -> Self {
        Self {
            target: String::new(),
            phase: Phase::Editing(None),
            inspection: None,
            notice: None,
            comparison: None,
            previous: None,
        }
    }

    fn submit(&mut self) -> Effect {
        match Target::parse(&self.target) {
            Ok(target) => {
                self.target = target.to_string();
                self.notice = None;
                self.comparison = None;
                self.start_read();
                Effect::Submit(Request::RouteMatch(target))
            }
            Err(message) => {
                self.phase = Phase::Editing(Some(message));
                Effect::Redraw
            }
        }
    }

    fn start_read(&mut self) {
        if let Phase::Result {
            report: Ok(report), ..
        } = std::mem::replace(&mut self.phase, Phase::Loading)
        {
            self.previous = Some(report);
        }
    }

    /// Takes a route-match, route-watch or rule-source result; any other kind is not the panel's.
    pub(super) fn complete(&mut self, kind: Kind, result: Result<Reply, Failure>) -> Effect {
        let result = result.map_err(|failure| failure.text);
        match kind {
            Kind::RuleSource => {
                let Some(Inspection::Rule {
                    state: state @ RuleState::Loading,
                    ..
                }) = &mut self.inspection
                else {
                    return Effect::None;
                };
                *state = RuleState::Ready(result.and_then(|reply| match reply {
                    Reply::RuleSource(source) => Ok(source),
                    _ => Err("后端未返回规则来源。".into()),
                }));
                return Effect::Redraw;
            }
            Kind::RouteWatch => {
                if !matches!(self.inspection, Some(Inspection::Watch)) {
                    return Effect::None;
                }
                self.inspection = None;
                match result {
                    Ok(Reply::RouteMatch(ref report)) => {
                        self.notice = Some(
                            if report.total == 0 {
                                "本轮观察未命中"
                            } else {
                                "已捕获匹配连接"
                            }
                            .into(),
                        );
                        // The watch's own report becomes the panel's fresh result below.
                        self.start_read();
                    }
                    Err(error) => {
                        self.notice = Some(format!("观察失败 · {error}"));
                        return Effect::Redraw;
                    }
                    _ => return Effect::None,
                }
            }
            Kind::RouteMatch => {}
            _ => return Effect::None,
        }
        if !matches!(self.phase, Phase::Loading) {
            return Effect::None;
        }
        let report = result.and_then(|reply| match reply {
            Reply::RouteMatch(report) => Ok(report),
            _ => Err("后端返回了无效的分流命中结果。".into()),
        });
        if let Ok(current) = &report {
            self.comparison = self
                .previous
                .take()
                .map(|previous| comparison(&previous, current));
        }
        self.phase = Phase::Result {
            report,
            cursor: 0,
            left: 0,
        };
        Effect::Redraw
    }

    fn append(&mut self, text: &str) {
        let Phase::Editing(hint) = &mut self.phase else {
            return;
        };
        if self.target.len() + text.len() > MAX_TARGET_BYTES {
            *hint = Some("目标太长。");
        } else if text.chars().any(char::is_control) {
            *hint = Some(INVALID_TARGET);
        } else {
            self.target.push_str(text);
            *hint = None;
        }
    }

    pub(crate) fn selected_route(&self) -> Option<&Route> {
        let Phase::Result {
            report: Ok(report),
            cursor,
            ..
        } = &self.phase
        else {
            return None;
        };
        report.routes.get(*cursor)
    }

    pub(crate) fn selected_group_ids(&self) -> &[String] {
        self.selected_route().map_or(&[], |route| &route.group_ids)
    }

    fn inspect_rule(&mut self) -> Effect {
        let Some(route) = self.selected_route() else {
            return Effect::None;
        };
        let request = route.rule_key.clone().map(Request::RuleSource);
        let state = if request.is_some() {
            RuleState::Loading
        } else {
            RuleState::Local
        };
        self.inspection = Some(Inspection::Rule { state, left: 0 });
        request.map_or(Effect::Redraw, Effect::Submit)
    }

    fn watch(&mut self) -> Effect {
        let Ok(target) = Target::parse(&self.target) else {
            return Effect::None;
        };
        self.notice = None;
        self.inspection = Some(Inspection::Watch);
        Effect::Submit(Request::RouteWatch(target))
    }
}

fn exits(report: &RouteReport) -> std::collections::BTreeSet<&str> {
    report
        .routes
        .iter()
        .filter_map(|route| route.exit_id.as_deref().or_else(|| route.exit()))
        .collect()
}

fn comparison(previous: &RouteReport, current: &RouteReport) -> String {
    let mut labels = Vec::new();
    for label in previous.routes.iter().filter_map(|route| route.exit()) {
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    let before = if labels.is_empty() {
        if previous.total == 0 {
            "未观察到连接".into()
        } else {
            "未报告出口".into()
        }
    } else {
        labels.join("、")
    };
    let current_exits = exits(current);
    let title = if previous.omitted > 0 || current.omitted > 0 {
        "部分路径 · 上次"
    } else if current_exits.is_empty() {
        "本次无出口 · 上次"
    } else if exits(previous) != current_exits {
        "出口变化 · 上次"
    } else {
        "出口一致 · 上次"
    };
    format!("{title} {before}")
}

impl App {
    pub(super) fn show_route_history(&mut self) -> Effect {
        let return_to = match std::mem::replace(&mut self.body, Body::Loading) {
            Body::RouteMatch(panel) => Some(Box::new(panel)),
            _ => None,
        };
        self.body = Body::RouteHistory {
            cursor: 0,
            return_to,
        };
        Effect::Redraw
    }

    pub(super) fn route_history_input(&mut self, input: Input) -> Effect {
        let Body::RouteHistory { cursor, return_to } = &mut self.body else {
            unreachable!("route history input requires the history view");
        };
        match input {
            Input::Enter => {
                let Some(target) = self.route_history.targets.get(*cursor) else {
                    return Effect::None;
                };
                let mut panel = Panel::new();
                panel.target = target.clone();
                let effect = panel.submit();
                self.body = Body::RouteMatch(panel);
                self.remember_route_target(&effect);
                effect
            }
            Input::Cancel | Input::RouteHistory => {
                self.body = return_to.take().map_or_else(
                    || Body::Diagnostics {
                        cursor: Action::items(self.diagnostic.is_some()).len() - 1,
                    },
                    |panel| Body::RouteMatch(*panel),
                );
                Effect::Redraw
            }
            Input::Visit(page) => self.visit(page),
            other => {
                if move_row(
                    cursor,
                    self.route_history.targets.len().saturating_sub(1),
                    other,
                ) {
                    Effect::Redraw
                } else {
                    Effect::None
                }
            }
        }
    }

    fn remember_route_target(&mut self, effect: &Effect) {
        if let Effect::Submit(Request::RouteMatch(target)) = effect {
            self.route_history.remember(target);
        }
    }

    pub(super) fn route_group_completed(&mut self, result: Result<Reply, Failure>) -> Effect {
        let Body::RouteMatch(panel) = &mut self.body else {
            return Effect::None;
        };
        if !matches!(panel.inspection, Some(Inspection::Group)) {
            return Effect::None;
        }
        panel.inspection = None;
        let workspace = match result {
            Ok(Reply::GroupWorkspace(workspace))
                if workspace
                    .opened
                    .as_ref()
                    .is_some_and(|opened| opened.index < workspace.catalog.groups.len()) =>
            {
                workspace
            }
            other => {
                panel.notice = Some(match other {
                    Ok(Reply::GroupWorkspace(workspace)) => workspace
                        .error
                        .unwrap_or_else(|| "命中链路中的分组已不可见。".into()),
                    Err(error) => error.text,
                    _ => "后端未返回命中的分组。".into(),
                });
                return Effect::Redraw;
            }
        };
        let Body::RouteMatch(panel) = std::mem::replace(&mut self.body, Body::Loading) else {
            unreachable!();
        };
        self.route_return = Some(Box::new(panel));
        self.page = super::Page::Nodes;
        self.groups.enter();
        self.open_route_workspace(workspace)
    }

    pub(super) fn return_to_route_match(&mut self) -> Effect {
        let panel = self
            .route_return
            .take()
            .expect("route panel stored while visiting its group");
        self.groups.enter();
        self.feedback = None;
        self.page = super::Page::Diagnostics;
        self.body = Body::RouteMatch(*panel);
        Effect::CancelRead
    }

    pub(super) fn route_match_input(&mut self, input: Input) -> Effect {
        let Body::RouteMatch(panel) = &mut self.body else {
            return Effect::None;
        };
        match input {
            Input::Cancel => {
                if let Some(inspection) = panel.inspection.take() {
                    return match inspection {
                        Inspection::Rule {
                            state: RuleState::Local | RuleState::Ready(_),
                            ..
                        } => Effect::Redraw,
                        _ => Effect::CancelRead,
                    };
                }
                let loading = matches!(panel.phase, Phase::Loading);
                self.body = Body::Diagnostics {
                    cursor: Action::items(self.diagnostic.is_some()).len() - 1,
                };
                return if loading {
                    Effect::CancelRead
                } else {
                    Effect::Redraw
                };
            }
            Input::Visit(page) => return self.visit(page),
            Input::RouteHistory
                if matches!(panel.phase, Phase::Result { .. }) && panel.inspection.is_none() =>
            {
                return self.show_route_history();
            }
            _ => {}
        }
        if let Some(inspection) = &mut panel.inspection {
            return match (inspection, input) {
                (Inspection::Rule { left, .. }, Input::ColumnLeft) => {
                    *left = left.saturating_sub(12);
                    Effect::Redraw
                }
                (Inspection::Rule { left, .. }, Input::ColumnRight) => {
                    *left = left.saturating_add(12);
                    Effect::Redraw
                }
                _ => Effect::None,
            };
        }
        let effect = match &mut panel.phase {
            Phase::Editing(hint) => match input {
                Input::Character(ch) => {
                    panel.append(ch.encode_utf8(&mut [0; 4]));
                    Effect::Redraw
                }
                Input::Paste(text) => {
                    panel.append(&text);
                    Effect::Redraw
                }
                Input::PasteTooLong => {
                    *hint = Some("目标太长。");
                    Effect::Redraw
                }
                Input::DeletePrevious => {
                    panel.target.pop();
                    *hint = None;
                    Effect::Redraw
                }
                Input::Enter if hint.is_none() => panel.submit(),
                _ => Effect::None,
            },
            Phase::Loading => Effect::None,
            Phase::Result {
                report,
                cursor,
                left,
            } => match input {
                Input::Refresh => panel.submit(),
                Input::WatchRoute => panel.watch(),
                Input::Details => panel.inspect_rule(),
                Input::Enter => {
                    panel.phase = Phase::Editing(None);
                    panel.previous = None;
                    panel.notice = None;
                    Effect::Redraw
                }
                Input::LocateNode => {
                    let ids = panel.selected_group_ids().to_vec();
                    if ids.is_empty() {
                        panel.notice = Some("该路径未记录可定位的分组。".into());
                        Effect::Redraw
                    } else {
                        panel.notice = None;
                        panel.inspection = Some(Inspection::Group);
                        Effect::Submit(Request::RouteGroup(ids))
                    }
                }
                Input::ColumnLeft if *left > 0 => {
                    *left = left.saturating_sub(12);
                    Effect::Redraw
                }
                Input::ColumnRight
                    if report
                        .as_ref()
                        .is_ok_and(|result| !result.routes.is_empty()) =>
                {
                    *left = left.saturating_add(12);
                    Effect::Redraw
                }
                other => {
                    if report.as_ref().is_ok_and(|result| {
                        move_row(cursor, result.routes.len().saturating_sub(1), other)
                    }) {
                        *left = 0;
                        Effect::Redraw
                    } else {
                        Effect::None
                    }
                }
            },
        };
        self.remember_route_target(&effect);
        effect
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_keeps_five_distinct_normalized_targets_in_recency_order() {
        let mut history = History::default();
        for host in ["a", "b", "c", "d", "e", "f", "C."] {
            history.remember(&Target::parse(host).unwrap());
        }
        assert_eq!(history.targets, ["c", "f", "e", "d", "b"]);
    }
}
