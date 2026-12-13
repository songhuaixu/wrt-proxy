use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

use crate::app::subscriptions::{DetailsPanel, DetailsState};
use crate::backend::{SubscriptionSummary, Subscriptions, clean_line};

use super::theme::{ACCENT, ERROR, MUTED, TEXT, WARNING, strong};
use super::{row_style, rows, shorten, visible_rows};

pub(super) fn list(
    frame: &mut Frame<'_>,
    area: Rect,
    data: &Subscriptions,
    cursor: usize,
    compact: bool,
) {
    if data.profiles.is_empty() {
        frame.render_widget(Paragraph::new("没有已保存的订阅"), area);
        return;
    }
    if data.summaries.is_empty() {
        rows(frame, area, cursor, data.profiles.len(), |index| {
            format!(
                "{}  统计未知",
                shorten(&title(data, index), area.width.saturating_sub(12))
            )
        });
        return;
    }
    if compact {
        let two_rows = area.height >= 2;
        let height = if two_rows {
            area.height / 2
        } else {
            area.height
        };
        let mut lines = Vec::new();
        for index in visible_rows(cursor, data.profiles.len(), height) {
            let (prefix, style) = row_style(index == cursor);
            let summary = summary(data, index);
            let badges = [traffic_badge(summary), expiry_badge(summary)]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("  ");
            lines.push(annotated(
                &format!("{prefix}{}", title(data, index)),
                (!badges.is_empty()).then_some(badges.as_str()),
                area.width,
                style,
            ));
            if two_rows {
                let usage = shorten(&traffic(summary), area.width.saturating_sub(19));
                lines.push(Line::styled(
                    format!("  {usage} · 到期 {}", expiry(summary)),
                    strong(MUTED),
                ));
            }
        }
        frame.render_widget(Paragraph::new(lines), area);
    } else {
        let [heading, items] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
        let columns = Layout::horizontal([
            Constraint::Min(12),
            Constraint::Length(25),
            Constraint::Length(18),
        ])
        .spacing(2);
        let headings: [Rect; 3] = columns.areas(heading);
        for (label, column) in ["订阅", "已用 / 总量", "到期"].into_iter().zip(headings) {
            frame.render_widget(Paragraph::new(label).style(strong(MUTED)), column);
        }
        let [names, usage, expires] = columns.areas(items);
        let [mut left, mut middle, mut right] = [Vec::new(), Vec::new(), Vec::new()];
        for index in visible_rows(cursor, data.profiles.len(), items.height) {
            let (prefix, style) = row_style(index == cursor);
            left.push(Line::styled(
                format!(
                    "{prefix}{}",
                    shorten(&title(data, index), names.width.saturating_sub(2))
                ),
                style,
            ));
            let summary = summary(data, index);
            let amounts = summary.map_or(String::new(), |summary| traffic(Some(summary)));
            middle.push(annotated(
                &amounts,
                traffic_badge(summary),
                usage.width,
                style,
            ));
            right.push(annotated(
                expiry(summary),
                expiry_badge(summary),
                expires.width,
                style,
            ));
        }
        for (lines, column) in [(left, names), (middle, usage), (right, expires)] {
            frame.render_widget(Paragraph::new(lines), column);
        }
    }
}

fn annotated(text: &str, badge: Option<&str>, width: u16, style: Style) -> Line<'static> {
    let Some(badge) = badge else {
        return Line::styled(shorten(text, width), style);
    };
    let gap = if text.is_empty() { "" } else { " " };
    let badge = format!("{gap}{badge}");
    let available = width.saturating_sub(Line::raw(badge.as_str()).width() as u16);
    Line::from_iter([
        Span::styled(shorten(text, available), style),
        Span::styled(shorten(&badge, width), strong(WARNING)),
    ])
}

fn traffic_badge(summary: Option<&SubscriptionSummary>) -> Option<&'static str> {
    match summary {
        Some(summary) if summary.exhausted => Some("流量已用完"),
        Some(summary) if summary.used != "未知" && summary.total != "未知" => None,
        _ => Some("统计未知"),
    }
}

fn expiry_badge(summary: Option<&SubscriptionSummary>) -> Option<&'static str> {
    summary.filter(|summary| summary.expired).map(|_| "已到期")
}

fn title(data: &Subscriptions, index: usize) -> String {
    let name = &data.profiles[index];
    if name == &data.active {
        format!("当前 {name}")
    } else {
        name.clone()
    }
}

fn summary(data: &Subscriptions, index: usize) -> Option<&SubscriptionSummary> {
    data.summaries
        .iter()
        .find(|summary| summary.name == data.profiles[index])
}

fn expiry(summary: Option<&SubscriptionSummary>) -> &str {
    summary
        .and_then(|summary| summary.expires.as_deref())
        .unwrap_or("未知")
}

fn traffic(summary: Option<&SubscriptionSummary>) -> String {
    let Some(summary) = summary else {
        return "流量未知".into();
    };
    let (used, used_unit) = amount(&summary.used);
    let (total, total_unit) = amount(&summary.total);
    if used_unit == total_unit && !total_unit.is_empty() {
        format!("{used}/{total} {total_unit}")
    } else {
        format!("{} / {}", summary.used, summary.total)
    }
}

fn amount(value: &str) -> (&str, &str) {
    let Some((number, unit)) = value.split_once(' ') else {
        return (value, "");
    };
    let number = if number.contains('.') {
        number.trim_end_matches('0').trim_end_matches('.')
    } else {
        number
    };
    (number, unit)
}

pub(super) fn confirm(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    name: &str,
    note: Option<&str>,
) {
    let mut lines = vec![
        Line::styled(title, strong(WARNING)),
        Line::styled(clean_line(name), strong(TEXT)),
    ];
    if let Some(note) = note {
        lines.push(Line::styled(note, strong(MUTED)));
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), area);
}

/// Draws the details scrolled to `panel.top`, kept within the lines, and returns that row.
pub(super) fn detail(frame: &mut Frame<'_>, area: Rect, panel: &DetailsPanel) -> usize {
    let title = Line::styled(
        format!("订阅详情 {}", clean_line(&panel.name)),
        strong(ACCENT),
    );
    let mut lines = vec![title];
    match &panel.state {
        DetailsState::Loading => lines.push(Line::raw("正在读取订阅详情…")),
        DetailsState::Failed(text) => {
            lines.push(Line::styled(text.as_str(), strong(ERROR)));
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), area);
            return 0;
        }
        DetailsState::Ready(details) => {
            for (label, value) in [
                ("节点更新 ", details.updated.as_str()),
                ("流量总量 ", details.total.as_str()),
                ("已用流量 ", details.used.as_str()),
                ("剩余流量 ", details.remaining.as_str()),
                ("到期时间 ", details.expires.as_str()),
                ("流量统计 ", details.sampled.as_deref().unwrap_or("未知")),
            ] {
                lines.push(Line::from_iter([
                    Span::styled(label, strong(MUTED)),
                    Span::styled(clean_line(value), strong(TEXT)),
                ]));
            }
            if let Some(devices) = &details.devices {
                lines.extend(super::devices::lines(devices, area.width));
            }
        }
    }
    let top = panel
        .top
        .min(lines.len().saturating_sub(usize::from(area.height)));
    let offset = u16::try_from(top).unwrap_or(u16::MAX);
    frame.render_widget(Paragraph::new(lines).scroll((offset, 0)), area);
    top
}
