use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::app::panels::{COMMON_KEYS, Help, Latency, NodeDetails};
use crate::backend::{Node, clean_line};
use crate::core::time::local_time;
use crate::exit_score::{ScoreRow, billing_multiplier};

use super::theme::{ACCENT, ERROR, MUTED, TEXT, WARNING, strong};

pub(super) fn help(frame: &mut Frame<'_>, area: Rect, help: &Help) {
    let [title, items] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
    frame.render_widget(Paragraph::new("本页快捷键").style(strong(TEXT)), title);
    let lines = help
        .rows
        .iter()
        .chain(COMMON_KEYS)
        .skip(help.top)
        .take(usize::from(items.height))
        .map(|(key, meaning)| {
            Line::from_iter([
                Span::styled(format!("{key}  "), strong(ACCENT)),
                Span::raw(*meaning),
            ])
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), items);
}

pub(super) fn node(
    frame: &mut Frame<'_>,
    area: Rect,
    details: &NodeDetails,
    node: &Node,
    score: Option<ScoreRow>,
) -> usize {
    let [status, name] = Layout::vertical([Constraint::Length(3), Constraint::Min(0)]).areas(area);
    let health = if node.alive { "可用" } else { "不可用" };
    let latency = node
        .delay_ms
        .map_or_else(|| "未知".into(), |delay| format!("{delay} ms"));
    let lines = vec![
        Line::styled("节点详情", strong(TEXT)),
        Line::raw(format!("列表状态 {health}  最近延迟 {latency}")),
        match &details.latency {
            Latency::Idle => Line::styled("测速目标 www.gstatic.com", strong(MUTED)),
            Latency::Testing => Line::styled("正在测试节点延迟…", strong(WARNING)),
            Latency::Measured(delay) => {
                Line::styled(format!("测速结果 {delay} ms"), strong(ACCENT))
            }
            Latency::Failed(text) => Line::styled(text.as_str(), strong(ERROR)),
        },
    ];
    frame.render_widget(Paragraph::new(lines), status);
    let mut body = clean_line(&node.label);
    if let Some(row) = score {
        let ip = row.ip.map_or_else(|| "未知".into(), |ip| ip.to_string());
        let score = row.score.map_or_else(
            || format!("无评分 · {}", row.status.label()),
            |score| format!("{score}/100"),
        );
        body.push_str(&format!(
            "\n出口 {ip}\nIPinfo.CV {score}\n查 IP 时间 {}\n查评分时间 {}",
            timestamp(row.ip_at),
            timestamp(row.score_at),
        ));
    }
    if let Some(multiplier) = billing_multiplier(&node.label) {
        body.push_str(&format!("\n计费倍率 {multiplier}×（节点名称标注）"));
    }
    if node.delay_at.is_some() || score.is_some() && node.delay_ms.is_some() {
        body.push_str(&format!("\n延迟时间 {}", timestamp(node.delay_at)));
    }
    scroll_text(frame, name, &body, details.top)
}

fn timestamp(epoch: Option<u64>) -> String {
    epoch
        .and_then(|epoch| local_time(epoch, c"%Y-%m-%d %H:%M:%S %z"))
        .unwrap_or_else(|| "未记录".into())
}

pub(super) fn scroll_text(frame: &mut Frame<'_>, name: Rect, label: &str, offset: usize) -> usize {
    let label: Vec<_> = label.lines().map(clean_line).collect();
    let width = usize::from(name.width).max(1);
    let mut rows = Vec::new();
    for line in &label {
        let mut start = 0;
        let mut columns = 0;
        for (offset, character) in line.char_indices() {
            let mut bytes = [0; 4];
            let cell = Span::raw(&*character.encode_utf8(&mut bytes)).width();
            if columns + cell > width && offset > start {
                rows.push(&line[start..offset]);
                start = offset;
                columns = 0;
            }
            columns += cell;
        }
        rows.push(&line[start..]);
    }
    let top = offset.min(rows.len().saturating_sub(usize::from(name.height)));
    frame.render_widget(
        Paragraph::new(
            rows[top..]
                .iter()
                .take(usize::from(name.height))
                .copied()
                .map(Line::raw)
                .collect::<Vec<_>>(),
        ),
        name,
    );
    top
}
