use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

use crate::app::groups::{Groups, Row};
use crate::backend::{ExitChain, ExitState, GroupMembers, NodeGroups, ProxyGroup, clean_line};

use super::theme::{ACCENT, MUTED, TEXT, WARNING, selected, strong};
use super::{panels, row_style, shorten, visible_rows};

pub(super) fn workspace(
    frame: &mut Frame<'_>,
    area: Rect,
    browser: &Groups,
    catalog: &NodeGroups,
    open: Option<(&GroupMembers, usize, bool)>,
    compact: bool,
) {
    let focus_groups = browser.catalog_focused();
    if compact {
        if let Some((list, cursor, fresh)) = open.filter(|_| !focus_groups) {
            members(frame, area, browser, list, cursor, true, fresh);
        } else {
            catalog_rows(frame, area, catalog, browser.cursor);
        }
        return;
    }
    let [sidebar, main] = Layout::horizontal([Constraint::Percentage(33), Constraint::Min(0)])
        .spacing(1)
        .areas(area);
    let border = Block::default()
        .borders(Borders::RIGHT)
        .border_style(strong(MUTED));
    let left = border.inner(sidebar);
    frame.render_widget(border, sidebar);
    sidebar_rows(frame, left, catalog, browser.cursor, focus_groups);
    if let Some((list, cursor, fresh)) = open {
        members(frame, main, browser, list, cursor, !focus_groups, fresh);
    } else {
        frame.render_widget(Paragraph::new("Enter 打开分组"), main);
    }
}

fn sidebar_rows(
    frame: &mut Frame<'_>,
    area: Rect,
    catalog: &NodeGroups,
    cursor: usize,
    focused: bool,
) {
    let [title, items] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
    frame.render_widget(Paragraph::new("代理分组").style(strong(ACCENT)), title);
    if catalog.groups.is_empty() {
        frame.render_widget(Paragraph::new("没有可显示的分组"), items);
        return;
    }
    let mut lines = Vec::new();
    for index in visible_rows(cursor, catalog.groups.len(), items.height / 2) {
        let group = &catalog.groups[index];
        let (prefix, style) = row_style(focused && index == cursor);
        let label = shorten(&group.label, items.width.saturating_sub(2));
        lines.push(Line::styled(format!("{prefix}{label}"), style));
        let active = shorten(current(group), items.width.saturating_sub(2));
        lines.push(Line::styled(format!("  {active}"), strong(MUTED)));
    }
    frame.render_widget(Paragraph::new(lines), items);
}

fn catalog_rows(frame: &mut Frame<'_>, area: Rect, catalog: &NodeGroups, cursor: usize) {
    let [heading, items] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
    frame.render_widget(
        Paragraph::new(format!("代理分组 · {}", catalog.groups.len())).style(strong(ACCENT)),
        heading,
    );
    if catalog.groups.is_empty() {
        frame.render_widget(Paragraph::new("Mihomo 没有可显示的分组"), items);
        return;
    }

    let columns = Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)]);
    let [names, states] = columns.areas(items);
    let mut name_lines = Vec::new();
    let mut state_lines = Vec::new();
    for index in visible_rows(cursor, catalog.groups.len(), items.height) {
        let group = &catalog.groups[index];
        let (prefix, style) = row_style(index == cursor);
        let name = shorten(&group.label, names.width.saturating_sub(3));
        name_lines.push(Line::styled(format!("{prefix}{name}"), style));
        let state = format!("当前 {}", current(group));
        state_lines.push(Line::styled(shorten(&state, states.width), style));
    }
    frame.render_widget(Paragraph::new(name_lines), names);
    frame.render_widget(Paragraph::new(state_lines), states);
}

fn members(
    frame: &mut Frame<'_>,
    area: Rect,
    browser: &Groups,
    list: &GroupMembers,
    cursor: usize,
    focused: bool,
    fresh: bool,
) {
    let group = &list.group;
    let pin_differs = group
        .fixed
        .as_ref()
        .is_some_and(|fixed| list.fixed != list.current || group.current.as_ref() != Some(fixed));
    let exit = list.exit.as_ref().filter(|route| {
        route.hops.len() > 2 || (route.hops.len() > 1 && route.state != ExitState::Resolved)
    });
    let show_search = browser.search.editing || !browser.search.query.is_empty();
    let [heading, summary, filter, items] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1 + u16::from(pin_differs) + u16::from(exit.is_some())),
        Constraint::Length(u16::from(show_search)),
        Constraint::Min(0),
    ])
    .areas(area);
    let mode = match group.kind.as_str() {
        "Selector" => "手动选择",
        "Fallback" => "自动回退",
        "URLTest" => "延迟优选",
        "LoadBalance" => "负载均衡",
        "Relay" => "链式代理",
        _ => "自动策略",
    };
    let label = shorten(&group.label, heading.width.saturating_sub(16));
    frame.render_widget(
        Paragraph::new(format!("分组 {label} · {mode}")).style(strong(ACCENT)),
        heading,
    );
    let mut status = vec![Line::from_iter([
        Span::styled(
            if fresh {
                "当前生效 "
            } else {
                "上次生效 "
            },
            strong(MUTED),
        ),
        Span::styled(
            shorten(current(group), summary.width.saturating_sub(9)),
            strong(TEXT),
        ),
    ])];
    if let Some(fixed) = group.fixed.as_deref().filter(|_| pin_differs) {
        let label = if fresh { "已固定" } else { "上次固定" };
        status.push(Line::styled(
            format!(
                "{label} {}",
                shorten(
                    fixed,
                    summary
                        .width
                        .saturating_sub((Line::raw(label).width() + 1) as u16)
                )
            ),
            strong(WARNING),
        ));
    }
    if let Some(exit) = exit {
        let label = if fresh { "出口" } else { "上次出口" };
        let route = route_caption(
            exit,
            summary
                .width
                .saturating_sub((Line::raw(label).width() + 1) as u16),
        );
        status.push(Line::styled(format!("{label} {route}"), strong(ACCENT)));
    }
    frame.render_widget(Paragraph::new(status), summary);
    if show_search {
        let style = if browser.search.editing {
            selected()
        } else {
            strong(MUTED)
        };
        let label = shorten(browser.search.label(), filter.width.saturating_sub(2));
        frame.render_widget(Paragraph::new(format!("/ {label}")).style(style), filter);
    }

    let count = browser.count(list);
    if count == 0 {
        let text = if browser.search.query.trim().is_empty() {
            "此分组没有可选成员"
        } else {
            "没有匹配的成员"
        };
        frame.render_widget(Paragraph::new(text), items);
        return;
    }
    let lines = visible_rows(cursor, count, items.height)
        .filter_map(|offset| {
            let (prefix, style) = row_style(focused && offset == cursor);
            let index = match browser.row(list, offset)? {
                Row::Automatic => {
                    let label = if group.fixed.is_none() {
                        "自动选择（当前模式）"
                    } else {
                        "恢复自动选择"
                    };
                    return Some(Line::styled(format!("{prefix}{label}"), style));
                }
                Row::Node(index) => index,
            };
            let member = &list.members[index];
            let marker = if list.current == Some(index) {
                "✓ "
            } else if list.fixed == Some(index) {
                "◆ "
            } else {
                ""
            };
            let extra = measurement_badge(browser, index).unwrap_or_else(|| {
                if member.group {
                    "子分组".into()
                } else {
                    String::new()
                }
            });
            let extra = if extra.is_empty() {
                extra
            } else {
                format!("  {extra}")
            };
            let avail = items.width.saturating_sub(
                (Line::raw(extra.as_str()).width() + Line::raw(marker).width() + 2) as u16,
            );
            Some(Line::styled(
                format!("{prefix}{marker}{}{extra}", shorten(&member.label, avail)),
                style,
            ))
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), items);
}

fn measurement_badge(browser: &Groups, index: usize) -> Option<String> {
    if browser.probing == Some(index) {
        return Some("测速中…".into());
    }
    if browser
        .probe_error
        .as_ref()
        .is_some_and(|(row, _)| *row == index)
    {
        return Some("测速未完成".into());
    }
    let delay = browser.measurements.get(index)?;
    let time = delay.measured_at.as_deref().and_then(|time| time.get(11..));
    Some(time.map_or_else(
        || format!("{} ms", delay.delay_ms),
        |time| format!("{} ms · {time}", delay.delay_ms),
    ))
}

fn route_end(state: ExitState) -> Option<&'static str> {
    match state {
        ExitState::Resolved => None,
        ExitState::Policy => Some("按策略分配"),
        ExitState::Unavailable => Some("出口未知"),
        ExitState::Cycle => Some("循环引用"),
        ExitState::Limit => Some("链路过长"),
    }
}

fn route_parts(exit: &ExitChain) -> impl Iterator<Item = &str> {
    exit.hops
        .iter()
        .map(String::as_str)
        .chain(route_end(exit.state))
}

fn route_caption(exit: &ExitChain, width: u16) -> String {
    let route = route_parts(exit).collect::<Vec<_>>().join(" → ");
    if Line::raw(route.as_str()).width() <= usize::from(width) {
        return route;
    }
    let tail = route_end(exit.state)
        .or_else(|| exit.hops.last().map(String::as_str))
        .unwrap_or("出口未知");
    let head = exit.hops.first().map_or("", String::as_str);
    let available = width.saturating_sub(6);
    let lead = (available / 3).min(Line::raw(head).width() as u16);
    format!(
        "{} → … {}",
        shorten(head, lead),
        shorten(tail, available - lead)
    )
}

pub(super) fn detail(
    frame: &mut Frame<'_>,
    area: Rect,
    browser: &Groups,
    list: &GroupMembers,
    member: usize,
    top: usize,
) -> usize {
    let [heading, scroll] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
    frame.render_widget(
        Paragraph::new("成员完整名称").style(strong(ACCENT)),
        heading,
    );
    let mut content = clean_line(&list.members[member].label);
    if browser.probing == Some(member) {
        content.push_str("\n\n正在测试节点延迟…");
    }
    if let Some(delay) = browser.measurements.get(member) {
        content.push_str(&format!(
            "\n\n上次测速 {} ms · {}",
            delay.delay_ms,
            delay.measured_at.as_deref().unwrap_or("时间未知"),
        ));
    }
    if let Some((_, error)) = browser
        .probe_error
        .as_ref()
        .filter(|(row, _)| *row == member)
    {
        content.push('\n');
        content.push_str(error);
    }
    if let Some(exit) = &list.exit {
        content.push_str("\n\n当前出口链路\n");
        content.push_str(&route_parts(exit).collect::<Vec<_>>().join(" → "));
    }
    panels::scroll_text(frame, scroll, &content, top)
}

fn current(group: &ProxyGroup) -> &str {
    group
        .current
        .as_deref()
        .unwrap_or(match group.kind.as_str() {
            "LoadBalance" | "Relay" => "按策略分配",
            _ => "未知",
        })
}

pub(super) fn confirm(frame: &mut Frame<'_>, area: Rect, title: &str, group: &str, member: &str) {
    let width = area.width.saturating_sub(5);
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(title, strong(WARNING)),
            Line::raw(format!("分组 {}", shorten(group, width))),
            Line::styled(format!("成员 {}", shorten(member, width)), strong(TEXT)),
        ]),
        area,
    );
}
