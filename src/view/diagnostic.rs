use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};

use crate::app::App;
use crate::app::diagnostic::{Action, DiagnosticResult, Severity, Summary};
use crate::app::route_match::{History, Inspection, Panel, Phase, RuleState};
use crate::backend::clean_line;

use super::theme::{ACCENT, ERROR, MUTED, WARNING, strong};
use super::{field, operations, rows, shorten};

pub(super) fn page(frame: &mut Frame<'_>, area: Rect, app: &App, cursor: usize) {
    let memory = field(&app.dashboard.local, |local| {
        local.available_kib.map_or_else(
            || "未知".to_owned(),
            |kib| format!("{:.1} MiB", kib as f64 / 1024.0),
        )
    });
    let mut status = vec![Line::raw(format!("路由器可用内存 {memory}"))];
    if let Some(result) = &app.diagnostic {
        status.extend(summary_lines(&result.summary, "上次诊断"));
    } else {
        status.push(Line::styled("上次诊断 尚未运行", strong(MUTED)));
    }
    let actions = Action::items(app.diagnostic.is_some());
    let count = actions.len();
    let status_height = (status.len() as u16).min(area.height.saturating_sub(count as u16));
    let [summary, items] =
        Layout::vertical([Constraint::Length(status_height), Constraint::Min(0)]).areas(area);
    frame.render_widget(Paragraph::new(status), summary);
    rows(frame, items, cursor, count, |index| {
        actions[index].label().into()
    });
}

pub(super) fn route_keys(panel: &Panel) -> &'static str {
    match &panel.inspection {
        Some(Inspection::Group) => return "Esc 取消定位  Q 退出",
        Some(Inspection::Watch) => return "Esc 停止观察  Q 退出",
        Some(Inspection::Rule { .. }) => return "←→ 查看完整值  Esc 返回",
        None => {}
    }
    match panel.phase {
        Phase::Editing(_) => "Enter 查询  Esc 返回",
        Phase::Loading => "Esc 取消  Q 退出",
        Phase::Result { .. } if !panel.selected_group_ids().is_empty() => {
            "W 观察  I 规则  G 定位组  R 重查\nH 历史  Enter 改目标  ↑↓ ←→"
        }
        Phase::Result { .. } if panel.selected_route().is_some() => {
            "W 观察  I 规则  R 重查  H 历史\nEnter 改目标  ↑↓ ←→  Esc 返回"
        }
        Phase::Result { .. } => "W 观察  R 重查  H 历史\nEnter 改目标  Esc 返回",
    }
}

pub(super) fn route_history(frame: &mut Frame<'_>, area: Rect, history: &History, cursor: usize) {
    let [title, list] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
    frame.render_widget(Paragraph::new("最近分流查询").style(strong(ACCENT)), title);
    if history.targets.is_empty() {
        frame.render_widget(Paragraph::new("本次会话还没有查询记录"), list);
    } else {
        rows(frame, list, cursor, history.targets.len(), |index| {
            shorten(&history.targets[index], list.width.saturating_sub(2))
        });
    }
}

pub(super) fn route_match(frame: &mut Frame<'_>, area: Rect, panel: &Panel) {
    if let Some(Inspection::Rule { state, left }) = &panel.inspection {
        rule_source(frame, area, panel, state, *left);
        return;
    }
    let [title, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
    frame.render_widget(Paragraph::new("分流命中查询").style(strong(ACCENT)), title);

    if matches!(panel.inspection, Some(Inspection::Watch)) {
        frame.render_widget(
            Paragraph::new(vec![
                Line::raw(shorten(&panel.target, body.width)),
                Line::styled("正在观察连接 · 最多 5 秒", strong(ACCENT)),
                Line::raw("现在可在客户端访问目标"),
            ]),
            body,
        );
        return;
    }

    let lines = match &panel.phase {
        Phase::Editing(hint) => {
            let [target, instruction] =
                Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(body);
            route_field(
                frame,
                target,
                "目标",
                format!("{}▏", clean_line(&panel.target)),
                u16::MAX,
            );
            frame.render_widget(
                Paragraph::new(hint.unwrap_or("域名、IPv4 或 IPv6"))
                    .style(strong(if hint.is_some() { WARNING } else { MUTED })),
                instruction,
            );
            return;
        }
        Phase::Loading => vec![Line::raw("正在读取当前连接…")],
        Phase::Result {
            report: Err(error), ..
        } => vec![
            Line::styled("查询失败", strong(ERROR)),
            Line::raw(clean_line(error)),
            Line::raw(panel.notice.as_deref().map(clean_line).unwrap_or_default()),
        ],
        Phase::Result {
            report: Ok(report), ..
        } if report.total == 0 => {
            let mut lines = vec![
                Line::raw(shorten(&panel.target, body.width)),
                Line::styled("未观察到匹配连接", strong(WARNING)),
                Line::raw("目标有流量时按 R 再查"),
            ];
            if let Some(detail) = panel.notice.as_ref().or(panel.comparison.as_ref()) {
                lines.push(Line::raw(clean_line(detail)));
            }
            lines
        }
        Phase::Result {
            report: Ok(report),
            cursor,
            left,
        } => {
            let Some(route) = report.routes.get(*cursor) else {
                return;
            };
            let [summary, rule, chain, exit, notes] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .areas(body);
            frame.render_widget(
                Paragraph::new(format!(
                    "命中 {} 条 · 路径 {}/{}（{} 条）",
                    report.total,
                    cursor + 1,
                    report.routes.len(),
                    route.count,
                ))
                .style(strong(ACCENT)),
                summary,
            );
            let rule_text = match (route.rule.as_str(), route.payload.as_str()) {
                ("", _) => "未报告".into(),
                (rule, "") => clean_line(rule),
                (rule, payload) => format!("{} {}", clean_line(rule), clean_line(payload)),
            };
            route_field(frame, rule, "规则", rule_text, *left);
            let path = if route.chain.is_empty() {
                "未报告".into()
            } else {
                clean_line(&route.chain.join(" → "))
            };
            route_field(frame, chain, "链路", path, *left);
            route_field(
                frame,
                exit,
                "出口",
                clean_line(route.exit().unwrap_or("未报告")),
                *left,
            );
            if matches!(panel.inspection, Some(Inspection::Group)) {
                frame.render_widget(
                    Paragraph::new("正在定位命中分组…").style(strong(ACCENT)),
                    notes,
                );
            } else if let Some(notice) = &panel.notice {
                frame.render_widget(
                    Paragraph::new(clean_line(notice)).style(strong(WARNING)),
                    notes,
                );
            } else if let Some(comparison) = &panel.comparison {
                frame.render_widget(
                    Paragraph::new(shorten(comparison, notes.width)).style(strong(MUTED)),
                    notes,
                );
            } else if report.omitted > 0 {
                frame.render_widget(
                    Paragraph::new(format!("另有 {} 条命中未展开", report.omitted))
                        .style(strong(WARNING)),
                    notes,
                );
            } else {
                frame.render_widget(
                    Paragraph::new(shorten(&panel.target, notes.width)).style(strong(MUTED)),
                    notes,
                );
            }
            return;
        }
    };
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);
}

fn rule_source(frame: &mut Frame<'_>, area: Rect, panel: &Panel, state: &RuleState, left: u16) {
    let Some(route) = panel.selected_route() else {
        return;
    };
    let [title, kind, value, policy, location, more] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(area);
    frame.render_widget(Paragraph::new("规则来源").style(strong(ACCENT)), title);
    route_field(frame, kind, "类型", clean_line(&route.rule), left);
    let label = if route.rule == "RuleSet" {
        "规则集"
    } else {
        "匹配值"
    };
    let payload = if route.payload.is_empty() {
        "—"
    } else {
        &route.payload
    };
    route_field(frame, value, label, clean_line(payload), left);

    let source = match state {
        RuleState::Ready(Ok(source)) => Some(source),
        _ => None,
    };
    let verified = source.and_then(|source| source.policy.as_deref());
    let (label, entry) = match verified {
        Some(policy) => ("策略", policy),
        None => (
            "链路入口",
            route.chain.first().map_or("未报告", String::as_str),
        ),
    };
    route_field(frame, policy, label, clean_line(entry), left);
    let detail = match state {
        RuleState::Loading => "正在读取 Mihomo 规则表…".into(),
        RuleState::Local => "规则表位置不可用".into(),
        RuleState::Ready(Err(error)) => {
            frame.render_widget(
                Paragraph::new(clean_line(error)).wrap(Wrap { trim: false }),
                more,
            );
            "规则表读取失败".into()
        }
        RuleState::Ready(Ok(source)) => match (source.index, source.matches) {
            (Some(index), 1) => format!(
                "规则表第 {} 条{}",
                u64::from(index) + 1,
                if source.disabled {
                    " · 当前已停用"
                } else {
                    ""
                }
            ),
            (_, 0) => "当前规则表未找到对应项".into(),
            (_, count) => format!("规则表有 {count} 条候选规则"),
        },
    };
    frame.render_widget(Paragraph::new(detail).style(strong(MUTED)), location);
}

fn route_field(frame: &mut Frame<'_>, area: Rect, prefix: &str, value: String, offset: u16) {
    let [label, content] = Layout::horizontal([
        Constraint::Length(Line::raw(prefix).width() as u16 + 1),
        Constraint::Min(0),
    ])
    .areas(area);
    let line = Line::raw(value);
    let max_left = line.width().saturating_sub(usize::from(content.width));
    frame.render_widget(Paragraph::new(prefix).style(strong(MUTED)), label);
    frame.render_widget(
        Paragraph::new(line).scroll((0, usize::from(offset).min(max_left) as u16)),
        content,
    );
}

pub(super) fn result(frame: &mut Frame<'_>, area: Rect, result: &DiagnosticResult) {
    let lines = summary_lines(&result.summary, "诊断结论");
    let summary_height = (lines.len() as u16).min(area.height.saturating_sub(2));
    let [summary, label, report] = Layout::vertical([
        Constraint::Length(summary_height),
        Constraint::Length(1),
        Constraint::Min(1),
    ])
    .areas(area);
    frame.render_widget(Paragraph::new(lines), summary);
    frame.render_widget(
        Paragraph::new("原始报告  ↑↓ 滚动").style(strong(MUTED)),
        label,
    );
    operations::report_text(frame, report, &result.report);
}

fn summary_lines(summary: &Summary, heading: &str) -> Vec<Line<'static>> {
    let color = match summary.severity {
        Severity::Passed => ACCENT,
        Severity::Warning => WARNING,
        Severity::Failed => ERROR,
    };
    let mut lines = vec![Line::styled(
        format!("{heading} {}", summary.title),
        strong(color),
    )];
    if let Some(first) = &summary.first_failed {
        lines.push(Line::raw(format!("首个失败项 {first}")));
    }
    lines.push(Line::styled(
        format!("建议 {}", summary.hint),
        strong(MUTED),
    ));
    lines
}
