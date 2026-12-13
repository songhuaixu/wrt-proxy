use std::borrow::Cow;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Padding, Paragraph, Wrap};

use crate::app::groups::{GroupScreen, Row as GroupRow};
use crate::app::nodes::{NodeBrowser, Row};
use crate::app::{App, Body, ListActivity, Outcome, Page, Reading};
use crate::backend::{Data, NodeList, ProxySelection, SelectionMode, clean_line};
use crate::commands::action_index;
use crate::exit_score::billing_multiplier;

mod dashboard;
mod devices;
mod diagnostic;
mod groups;
mod operations;
mod panels;
mod subscriptions;
mod theme;

use theme::{ACCENT, BACKGROUND, ERROR, MUTED, SURFACE, TEXT, WARNING, selected, strong};

const PAGES: [(Page, &str); 5] = [
    (Page::Overview, "概览"),
    (Page::Nodes, "节点"),
    (Page::Subscriptions, "订阅"),
    (Page::Diagnostics, "诊断"),
    (Page::More, "更多"),
];

pub(crate) fn page(index: usize) -> Page {
    PAGES[index].0
}

pub(crate) fn next_page(current: Page, backward: bool) -> Page {
    let index = PAGES
        .iter()
        .position(|(page, _)| *page == current)
        .unwrap_or(0);
    let step = if backward { PAGES.len() - 1 } else { 1 };
    page((index + step) % PAGES.len())
}

pub(crate) fn wide(width: u16, height: u16) -> bool {
    width >= 64 && height >= 16
}

pub(crate) fn render(frame: &mut Frame<'_>, app: &App) -> Option<usize> {
    let area = frame.area();
    if area.height < 8 || area.width < 32 {
        frame.render_widget(Paragraph::new("请放大终端 · Q 退出"), area);
        return None;
    }

    let compact = !wide(area.width, area.height);
    frame
        .buffer_mut()
        .set_style(area, Style::new().bg(BACKGROUND).fg(TEXT));
    let area = area.inner(Margin::new(if compact { 0 } else { 2 }, 0));
    let keys = keys(app, compact);
    let help_rows = keys.lines().count() as u16;
    let subscription_action = match &app.body {
        Body::Ready {
            activity: ListActivity::Confirm(confirmation),
            ..
        } => confirmation.subscription_action(),
        _ => None,
    };
    let group_action = match &app.body {
        Body::Ready {
            activity: ListActivity::Confirm(confirmation),
            ..
        } => confirmation.group_action(),
        _ => None,
    };
    let feedback = if app.help.is_none()
        && app.details.is_none()
        && app.subscription_details.is_none()
        && app.groups.detail_top.is_none()
        && subscription_action.is_none()
        && group_action.is_none()
    {
        feedback(app)
    } else {
        None
    };
    let max_feedback = if compact {
        area.height.saturating_sub(6 + help_rows).min(2)
    } else {
        area.height - 12
    };
    let feedback_height = feedback.as_ref().map_or(0, |(text, _)| {
        text.lines()
            .map(|line| {
                Line::raw(line)
                    .width()
                    .div_ceil(usize::from(area.width))
                    .max(1)
            })
            .take(usize::from(max_feedback))
            .sum::<usize>()
            .min(usize::from(max_feedback)) as u16
    });
    let [title, tabs, body, status, help] = Layout::vertical([
        Constraint::Length(if compact { 1 } else { 2 }),
        Constraint::Length(if compact { 1 } else { 2 }),
        Constraint::Min(2),
        Constraint::Length(feedback_height),
        Constraint::Length(help_rows),
    ])
    .areas(area);
    let heading = if app.page == Page::Vpn {
        "wrt-proxy / 内网 VPN"
    } else {
        "wrt-proxy"
    };
    let [brand, help_key] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(8)]).areas(title);
    frame.render_widget(
        Paragraph::new(Line::from_iter([
            Span::styled("▌ ", strong(ACCENT)),
            Span::styled(heading, strong(TEXT)),
        ])),
        brand,
    );
    if !app.is_editing() {
        let label = if app.help.is_some() {
            "? 关闭"
        } else {
            "? 帮助"
        };
        frame.render_widget(
            Paragraph::new(label).style(strong(MUTED)).right_aligned(),
            help_key,
        );
    }

    let wide_tabs = !compact;
    let mut entries = Vec::with_capacity(PAGES.len() * 2 - 1);
    for (index, (page, name)) in PAGES.iter().enumerate() {
        if index != 0 {
            entries.push(Span::raw(" "));
        }
        let space = if area.width >= 34 { " " } else { "" };
        let caption = format!("{}{space}{name}", index + 1);
        let label = if wide_tabs {
            format!(" {caption} ")
        } else {
            caption
        };
        let style = if *page == app.page {
            selected()
        } else {
            Style::new().fg(MUTED).bg(SURFACE)
        };
        entries.push(Span::styled(label, style));
    }
    frame.render_widget(Paragraph::new(Line::from(entries)), tabs);

    let content = if compact || matches!(app.body, Body::Overview) {
        body
    } else {
        let panel = Block::default()
            .borders(Borders::TOP)
            .border_style(Style::new().fg(MUTED))
            .padding(Padding::horizontal(1));
        let content = panel.inner(body);
        frame.render_widget(panel, body);
        content
    };

    let mut detail_top = None;
    if let Some(help) = &app.help {
        panels::help(frame, content, help);
    } else if let Some((title, group, member)) = group_action {
        groups::confirm(frame, content, title, group, member);
    } else if let Some((title, name, note)) = subscription_action {
        subscriptions::confirm(frame, content, title, name, note);
    } else if let Some(panel) = &app.subscription_details {
        detail_top = Some(subscriptions::detail(frame, content, panel));
    } else if let (
        Some(details),
        Body::Ready {
            data: Data::Nodes(list),
            ..
        },
    ) = (&app.details, &app.body)
    {
        detail_top = Some(panels::node(
            frame,
            content,
            details,
            &list.nodes[details.index],
            app.nodes.score(details.index),
        ));
    } else {
        match &app.body {
            Body::Overview => dashboard::overview(frame, content, &app.dashboard, compact),
            Body::Diagnostics { cursor } => diagnostic::page(frame, content, app, *cursor),
            Body::RouteMatch(panel) => diagnostic::route_match(frame, content, panel),
            Body::RouteHistory { cursor, .. } => {
                diagnostic::route_history(frame, content, &app.route_history, *cursor)
            }
            Body::Vpn { cursor } => dashboard::vpn(frame, content, &app.dashboard.vpn, *cursor),
            Body::Ready {
                data,
                cursor,
                activity,
                ..
            } => match data {
                Data::Nodes(data) => nodes(
                    frame,
                    content,
                    data,
                    &app.dashboard.proxy,
                    &app.nodes,
                    *cursor,
                ),
                Data::Subscriptions(data) => {
                    subscriptions::list(frame, content, data, *cursor, compact)
                }
                Data::NodeGroups(data) => {
                    groups::workspace(frame, content, &app.groups, data, None, compact);
                }
                Data::GroupMembers(data) => {
                    if let Some(top) = app.groups.detail_top
                        && let Some(GroupRow::Node(index)) = app.groups.row(data, *cursor)
                    {
                        detail_top = Some(groups::detail(
                            frame,
                            content,
                            &app.groups,
                            data,
                            index,
                            top,
                        ));
                    } else if let Some(catalog) = &app.groups.catalog {
                        groups::workspace(
                            frame,
                            content,
                            &app.groups,
                            catalog,
                            Some((data, *cursor, matches!(activity, ListActivity::Browsing))),
                            compact,
                        );
                    }
                }
                Data::Commands => operations::menu(frame, content, *cursor),
                _ => {}
            },
            Body::Loading => frame.render_widget(Paragraph::new("正在读取…"), content),
            Body::CommandForm(form) => operations::form(frame, content, form),
            Body::RunningCommand { action, .. } if app.page == Page::Vpn => dashboard::vpn(
                frame,
                content,
                &app.dashboard.vpn,
                usize::from(*action == action_index(&["vpn", "disconnect"])),
            ),
            Body::RunningCommand { action, .. } => operations::running(frame, content, *action),
            Body::CommandResult(result) => operations::result(frame, content, result),
            Body::DiagnosticResult => {
                if let Some(result) = &app.diagnostic {
                    diagnostic::result(frame, content, result);
                }
            }
            Body::Unavailable => frame.render_widget(Paragraph::new("页面暂不可用"), content),
        }
    }
    if let Some((text, color)) = feedback {
        if let Body::Ready {
            activity: ListActivity::Confirm(confirmation),
            ..
        } = &app.body
        {
            let text = if status.height < 2 {
                confirmation.label.as_str().into()
            } else {
                text
            };
            frame.render_widget(Paragraph::new(text).style(Style::new().fg(color)), status);
        } else {
            frame.render_widget(
                Paragraph::new(text)
                    .style(Style::new().fg(color))
                    .wrap(Wrap { trim: true }),
                status,
            );
        }
    }
    let shortcuts = keys
        .lines()
        .map(|line| {
            let mut spans = Vec::new();
            for shortcut in line.split("  ") {
                if !spans.is_empty() {
                    spans.push(Span::raw("  "));
                }
                let (key, explanation) = shortcut.split_once(' ').unwrap_or((shortcut, ""));
                spans.push(Span::styled(key, strong(ACCENT)));
                if !explanation.is_empty() {
                    spans.push(Span::styled(
                        format!(" {explanation}"),
                        Style::new().fg(TEXT),
                    ));
                }
            }
            Line::from(spans)
        })
        .collect::<Vec<_>>();
    frame.render_widget(
        Paragraph::new(shortcuts).style(Style::new().bg(SURFACE)),
        help,
    );
    detail_top
}

fn feedback(app: &App) -> Option<(Cow<'_, str>, Color)> {
    let feedback = match &app.body {
        Body::Ready {
            activity: ListActivity::Confirm(confirm),
            ..
        } => {
            return Some((
                Cow::Owned(format!("当前 {}\n→ {}", confirm.from, confirm.label)),
                WARNING,
            ));
        }
        Body::Ready {
            activity: ListActivity::Writing { leave: true },
            ..
        }
        | Body::RunningCommand { leave: true, .. } => ("正在等待当前操作结束后退出。", WARNING),
        Body::Ready {
            activity: ListActivity::Writing { leave: false },
            ..
        } => ("正在应用更改并验证结果…", WARNING),
        Body::RunningCommand { .. } if app.page == Page::Vpn => {
            ("正在提交并验证内网 VPN 操作…", WARNING)
        }
        _ => {
            if let Some(message) = &app.feedback {
                return Some(match message.outcome {
                    Outcome::Applied => (Cow::Borrowed(&message.text), ACCENT),
                    Outcome::Failed => (Cow::Borrowed(&message.text), ERROR),
                    Outcome::Pending => (Cow::Borrowed(&message.text), WARNING),
                    Outcome::RolledBack => {
                        (Cow::Owned(format!("已回退  {}", message.text)), WARNING)
                    }
                });
            }
            return match app.body {
                Body::Ready {
                    activity: ListActivity::Reloading,
                    ..
                } => Some((Cow::Borrowed("正在刷新列表…"), ACCENT)),
                _ => None,
            };
        }
    };
    Some((Cow::Borrowed(feedback.0), feedback.1))
}

fn keys(app: &App, compact: bool) -> &'static str {
    if app.help.is_some() {
        return "Q 退出  Esc 返回  J/K 滚动";
    }
    if app.details.is_some() {
        return "Q 退出  Esc 返回  T 测速";
    }
    if app.subscription_details.is_some() {
        return "Q 退出  Esc 返回  J/K 滚动  R 刷新";
    }
    if app.groups.detail_top.is_some() {
        return "T 测速  Esc 返回  J/K 滚动  Q 退出";
    }
    match &app.body {
        Body::Ready {
            activity: ListActivity::Confirm(_),
            ..
        } => "Enter 确认  Esc 取消  Q 退出",
        Body::CommandForm(form) if form.field().is_some() => "Ctrl+C 退出  Enter 下一步\nEsc 取消",
        Body::CommandForm(_) => "Enter 确认  Esc 取消  Q 退出",
        Body::CommandResult(result) if result.can_refresh() => "Q 退出  Esc 返回  ↑↓ ←→  R 刷新",
        Body::CommandResult(_) | Body::DiagnosticResult => "Q 退出  Esc 返回  ↑↓ ←→",
        Body::RouteMatch(panel) => diagnostic::route_keys(panel),
        Body::RouteHistory { .. } => "↑↓ 选目标  Enter 重查  Esc 返回",
        Body::RunningCommand { action, .. } if crate::commands::ACTIONS[*action].is_read() => {
            "Q 取消查询并退出"
        }
        Body::RunningCommand { .. }
        | Body::Ready {
            activity: ListActivity::Writing { .. },
            ..
        } => "Q 完成后退出",
        _ if app.route_return.is_some() && !app.groups.search.editing => {
            "Esc 回查询  B 分组  / 搜索\n↑↓ 选成员  Enter 切换  R 刷新"
        }
        Body::Ready {
            data: Data::NodeGroups(_) | Data::GroupMembers(_),
            activity: ListActivity::Browsing,
            ..
        } if app.groups.catalog_focused() && !compact => {
            "→ 成员  J/K 选组  Enter 打开  L 订阅节点  R 刷新  Q 退出"
        }
        Body::Ready {
            data: Data::NodeGroups(_) | Data::GroupMembers(_),
            activity: ListActivity::Browsing,
            ..
        } if app.groups.catalog_focused() => "L 订阅节点  R 刷新  Q 退出\nJ/K 选组  Enter 打开",
        Body::Ready {
            data: Data::GroupMembers(_),
            activity: ListActivity::Browsing,
            ..
        } if app.groups.search.editing => "Enter 应用  Esc 清除  Ctrl+C 退出",
        Body::Ready {
            data: Data::GroupMembers(list),
            activity: ListActivity::Browsing,
            ..
        } if list.group.can_select && !compact => {
            "← 分组  / 搜索  G 定位  I 详情  T 测速  Enter 切换  R 刷新  Q 退出"
        }
        Body::Ready {
            data: Data::GroupMembers(list),
            activity: ListActivity::Browsing,
            ..
        } if list.group.can_select => {
            "B 分组  / 搜索  G 定位  I 详情\nT 测速  Enter 切换  R 刷新  Q 退出"
        }
        Body::Ready {
            data: Data::GroupMembers(_),
            activity: ListActivity::Browsing,
            ..
        } => "B 分组  / 搜索  G 定位  I 详情\nT 测速  J/K 浏览  R 刷新  Q 退出",
        _ if app.page == Page::Nodes && !matches!(app.groups.screen, GroupScreen::Provider) => {
            "B 分组  L 订阅节点  R 刷新"
        }
        Body::Loading
        | Body::Unavailable
        | Body::Ready {
            activity: ListActivity::Stale | ListActivity::Reloading,
            ..
        } if app.page == Page::Nodes => "B 分组  R 刷新  Q 退出",
        Body::Ready {
            activity: ListActivity::Stale,
            ..
        } => "Q 退出  R 重新读取列表",
        Body::Ready {
            activity: ListActivity::Reloading,
            ..
        } => "Q 退出  Tab 页面",
        Body::Ready {
            data: Data::Nodes(_),
            ..
        } if app.nodes.search.editing => "Ctrl+C 退出  Enter 应用\nEsc 清除",
        Body::Ready {
            data: Data::Nodes(_),
            ..
        } if app.nodes.scoring => "查询出口 IP 和评分…  Esc 取消",
        Body::Ready {
            data: Data::Nodes(_),
            ..
        } if compact => "B 分组  X 出口评分  S 排序  E 补查\n/ 搜索  N/P 跳页  R 刷新  Q 退出",
        Body::Ready {
            data: Data::Nodes(_),
            ..
        } => "B 分组  X 出口评分  E 补查  S 排序  / 搜索  Q 退出  Enter 展开/选择  I 详情",
        Body::Ready {
            data: Data::Commands,
            ..
        } if compact => "Q 退出  Tab 页面  Enter 操作\nJ/K 移动  N/P 跳页",
        Body::Ready {
            data: Data::Commands,
            ..
        } => "Q 退出  Tab 页面  ↑↓  Enter 操作",
        Body::Overview => "Q 退出  R 刷新  Tab 页面",
        Body::Vpn { .. } => "Q 退出  Esc 返回  R 刷新\nJ/K 选择  Enter 操作",
        Body::Ready {
            data: Data::Subscriptions(_),
            ..
        } => "Q 退出  Enter 切换  I 详情  J/K\nA 添加  D 删除备用  U 更新当前",
        Body::Diagnostics { .. } => "Q 退出  Enter 打开  H 查询历史",
        Body::Ready { .. } => "Q 退出  R 刷新  ↑↓  Enter 操作",
        _ => "Q 退出  R 刷新  Tab 页面",
    }
}

fn nodes(
    frame: &mut Frame<'_>,
    area: Rect,
    data: &NodeList,
    proxy: &Reading<ProxySelection>,
    browser: &NodeBrowser,
    cursor: usize,
) {
    let [summary, filter, headings, items] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(area);
    frame.render_widget(
        Paragraph::new(format!("当前节点 {}", selection(proxy, summary.width))),
        summary,
    );
    let [order, query] =
        Layout::horizontal([Constraint::Length(11), Constraint::Min(0)]).areas(filter);
    frame.render_widget(
        Paragraph::new(browser.order_label()).style(Style::new().fg(MUTED)),
        order,
    );
    let query_style = if browser.search.editing {
        selected()
    } else {
        Style::new().fg(MUTED)
    };
    frame.render_widget(
        Paragraph::new(format!(
            "/ {}",
            visible_name(browser.search.label(), query.width)
        ))
        .style(query_style),
        query,
    );
    if browser.len() == 0 {
        frame.render_widget(Paragraph::new("没有匹配的节点"), headings);
        return;
    }

    let show_scores = browser.has_scores();
    let show_ip = show_scores && items.width >= 64;
    let show_multiplier = show_scores || browser.multiplier_order();
    let mut widths = vec![Constraint::Min(0)];
    let mut labels = vec!["节点"];
    if show_scores {
        widths.push(Constraint::Length(if items.width >= 100 { 16 } else { 6 }));
        labels.push("评分");
    } else {
        widths.push(Constraint::Length(7));
        labels.push("状态");
    }
    widths.push(Constraint::Length(if show_scores && items.width < 48 {
        6
    } else {
        9
    }));
    labels.push(if show_scores && items.width < 48 {
        "延迟ms"
    } else {
        "延迟"
    });
    if show_multiplier {
        widths.push(Constraint::Length(6));
        labels.push("倍率");
    }
    if show_ip {
        widths.push(Constraint::Length(if items.width >= 126 { 39 } else { 16 }));
        labels.push("出口 IP");
    }
    let columns = Layout::horizontal(widths).spacing(1);
    let headers = columns.split(headings);
    for (heading, &column) in labels.into_iter().zip(headers.iter()) {
        frame.render_widget(
            Paragraph::new(heading).style(strong(MUTED).bg(SURFACE)),
            column,
        );
    }
    if items.height == 0 {
        return;
    }
    let column_areas = columns.split(items);
    let [
        mut names,
        mut statuses,
        mut delays,
        mut multipliers,
        mut ips,
    ] = [Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    for offset in visible_rows(cursor, browser.len(), items.height) {
        let (prefix, style) = row_style(offset == cursor);
        let row = browser.row(offset).expect("visible node row");
        let mut name = "恢复自动选节点".to_owned();
        let mut status = String::new();
        let mut delay = String::new();
        let mut multiplier = String::new();
        let mut ip_text = String::new();
        let mut color = TEXT;
        if let Row::Node(index) | Row::Exit(index, _) = row {
            let node = &data.nodes[index];
            if show_scores {
                let result = browser.score(index).unwrap_or_default();
                (status, color) = if let Some(score) = result.score {
                    (score.to_string(), ACCENT)
                } else if items.width >= 100 {
                    (result.status.label().into(), MUTED)
                } else {
                    (result.status.short_label().into(), MUTED)
                };
                ip_text = result.ip.map_or_else(|| "—".into(), |ip| ip.to_string());
            } else {
                (status, color) = if node.alive {
                    ("可用".into(), ACCENT)
                } else {
                    ("不可用".into(), WARNING)
                };
            }

            if let Row::Exit(_, count) = row {
                let expanded = browser
                    .score(index)
                    .and_then(|score| score.ip)
                    .is_some_and(|ip| browser.expanded(ip));
                let glyph = if expanded { '▾' } else { '▸' };
                name = if show_ip {
                    format!("{glyph} {count} 个同出口节点")
                } else {
                    format!("{glyph}{count} {ip_text}")
                };
                delay = "—".into();
                multiplier = "—".into();
            } else {
                let label = visible_name(&node.label, column_areas[0].width);
                name = if browser.current == Some(index) {
                    format!("当前 {label}")
                } else {
                    label
                };
                delay = display_delay(node.delay_ms, show_scores && items.width < 48);
                if show_multiplier {
                    multiplier = billing_multiplier(&node.label)
                        .map_or_else(|| "—".into(), |value| format!("{value}×"));
                }
            }
        }
        names.push(Line::styled(format!("{prefix}{name}"), style));
        let status_style = if offset == cursor {
            style
        } else {
            style.fg(color)
        };
        statuses.push(Line::styled(status, status_style));
        delays.push(Line::styled(delay, style));
        if show_multiplier {
            multipliers.push(Line::styled(multiplier, style));
        }
        if show_ip {
            ips.push(Line::styled(ip_text, style));
        }
    }
    for (lines, &column) in [names, statuses, delays, multipliers, ips]
        .into_iter()
        .zip(column_areas.iter())
    {
        frame.render_widget(Paragraph::new(lines), column);
    }
}

fn display_delay(delay: Option<u32>, compact: bool) -> String {
    match delay {
        Some(ms) if ms <= 99_999 && compact => ms.to_string(),
        Some(ms) if ms <= 99_999 => format!("{ms} ms"),
        Some(_) if compact => ">99999".into(),
        Some(_) => ">99999 ms".into(),
        None => "—".into(),
    }
}

fn selection(reading: &Reading<ProxySelection>, width: u16) -> String {
    field(reading, |selection| {
        let mode = selection_mode(selection.mode);
        let node = selection_name(selection, width);
        format!("{mode} {node}")
    })
}

fn selection_mode(mode: SelectionMode) -> &'static str {
    match mode {
        SelectionMode::Auto => "自动",
        SelectionMode::Fixed => "固定",
        SelectionMode::Unknown => "模式未知",
    }
}

fn selection_name(selection: &ProxySelection, width: u16) -> String {
    selection
        .node
        .as_deref()
        .filter(|node| !node.is_empty())
        .map_or_else(|| "未知".into(), |node| visible_name(node, width))
}

fn field<T>(reading: &Reading<T>, show: impl FnOnce(&T) -> String) -> String {
    match reading {
        Reading::Loading(None) => "读取中".into(),
        Reading::Unknown => "未知".into(),
        Reading::Fresh(value) => show(value),
        Reading::Loading(Some(value)) | Reading::Stale(value) => {
            format!("上次读取 {}", show(value))
        }
    }
}

fn visible_name(name: &str, width: u16) -> String {
    let limit = name
        .char_indices()
        .nth(usize::from(width))
        .map_or(name.len(), |(end, _)| end);
    clean_line(&name[..limit])
}

fn shorten(label: &str, width: u16) -> String {
    let label = clean_line(label);
    let width = usize::from(width);
    if width == 0 {
        return String::new();
    }
    if Line::raw(label.as_str()).width() <= width {
        return label;
    }
    let mut used = 0;
    for (offset, ch) in label.char_indices() {
        let mut bytes = [0; 4];
        used += Span::raw(&*ch.encode_utf8(&mut bytes)).width();
        if used >= width {
            let mut short = label[..offset].to_owned();
            short.push('…');
            return short;
        }
    }
    label
}

fn row_style(selected: bool) -> (&'static str, Style) {
    if selected {
        ("› ", theme::selected())
    } else {
        ("  ", Style::default())
    }
}

fn visible_rows(cursor: usize, count: usize, height: u16) -> std::ops::Range<usize> {
    let height = usize::from(height);
    let start = cursor
        .saturating_sub(height / 2)
        .min(count.saturating_sub(height));
    start..count.min(start + height)
}

fn rows(
    frame: &mut Frame<'_>,
    area: Rect,
    cursor: usize,
    count: usize,
    label: impl Fn(usize) -> String,
) {
    let buffer = frame.buffer_mut();
    let left = area.left();
    let right = area.right();
    for (row, index) in visible_rows(cursor, count, area.height).enumerate() {
        let (prefix, style) = row_style(index == cursor);
        let y = area.top() + row as u16;
        let (x, _) = buffer.set_stringn(left, y, prefix, usize::from(area.width), style);
        let room = right.saturating_sub(x);
        if room > 0 {
            buffer.set_stringn(x, y, label(index), usize::from(room), style);
        }
    }
}

#[cfg(test)]
mod tests;
