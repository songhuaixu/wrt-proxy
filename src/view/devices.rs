use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::backend::{DeviceUsage, UsageRanking, UsageSource, clean_line};

use super::shorten;
use super::theme::{ACCENT, ERROR, MUTED, TEXT, strong};

const SHOWN: usize = 5;

/// The device ranking block under a subscription's details.
pub(super) fn lines(devices: &Result<Box<DeviceUsage>, String>, width: u16) -> Vec<Line<'static>> {
    let mut lines = vec![Line::styled("按设备（经订阅节点）", strong(ACCENT))];
    let usage = match devices {
        Ok(usage) => usage,
        Err(text) => {
            let text = format!("  暂不可用：{}", clean_line(text));
            lines.push(Line::styled(shorten(&text, width), strong(ERROR)));
            return lines;
        }
    };
    let Some(started) = &usage.week.started else {
        lines.push(Line::styled(
            "  暂无记录，Mihomo 重启后开始统计",
            strong(MUTED),
        ));
        return lines;
    };
    lines.push(Line::from_iter([
        Span::styled("统计起点 ", strong(MUTED)),
        Span::styled(clean_line(started), strong(TEXT)),
    ]));
    for (title, ranking) in [("今天", &usage.today), ("近 7 天", &usage.week)] {
        lines.push(Line::styled(title, strong(TEXT)));
        ranked(&mut lines, ranking, width);
    }
    lines
}

fn ranked(lines: &mut Vec<Line<'static>>, ranking: &UsageRanking, width: u16) {
    if ranking.sources.is_empty() {
        lines.push(Line::styled("  暂无经订阅节点的流量", strong(MUTED)));
    }
    for source in ranking.sources.iter().take(SHOWN) {
        let name = match &source.mac {
            Some(mac) => format!("{} {mac}", source.label),
            None => source.label.clone(),
        };
        lines.push(row(&name, source.total(), width, strong(TEXT)));
    }
    let rest = ranking.sources.get(SHOWN..).unwrap_or_default();
    if !rest.is_empty() {
        let total = rest
            .iter()
            .map(UsageSource::total)
            .fold(0, u64::saturating_add);
        let label = format!("其余 {} 个来源", rest.len());
        lines.push(row(&label, total, width, strong(MUTED)));
    }
    lines.push(row(
        "未采到（含直连）",
        ranking.missed.total(),
        width,
        strong(MUTED),
    ));
}

fn row(label: &str, bytes: u64, width: u16, style: Style) -> Line<'static> {
    let amount = size(bytes);
    let room = width.saturating_sub(3 + amount.len() as u16);
    let label = shorten(label, room);
    let gap = usize::from(room).saturating_sub(Line::raw(label.as_str()).width()) + 1;
    Line::styled(format!("  {label}{}{amount}", " ".repeat(gap)), style)
}

fn size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    for unit in ["KiB", "MiB", "GiB", "TiB"] {
        if value < 1024.0 {
            return format!("{value:.2} {unit}");
        }
        value /= 1024.0;
    }
    format!("{value:.2} PiB")
}
