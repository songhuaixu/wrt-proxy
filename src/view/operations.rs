use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use crate::app::command::{CommandForm, CommandResult};
use crate::commands::ACTIONS;

use super::theme::{ACCENT, ERROR, WARNING, strong};

pub(super) fn menu(frame: &mut Frame<'_>, area: Rect, cursor: usize) {
    super::rows(frame, area, cursor, ACTIONS.len(), |index| {
        let action = &ACTIONS[index];
        format!("{} · {}", action.group, action.title)
    });
}

pub(super) fn form(frame: &mut Frame<'_>, area: Rect, form: &CommandForm) {
    let mut lines = vec![Line::styled(ACTIONS[form.action].title, strong(ACCENT))];
    if let Some(field) = form.field() {
        lines.push(Line::raw(field.label));
        let shown = if field.masked {
            if form.value.is_empty() {
                "（输入隐藏）"
            } else {
                "••••••••（输入隐藏）"
            }
        } else {
            form.value.as_str()
        };
        lines.push(Line::raw(shown));
    } else {
        lines.push(Line::styled("确认执行此操作？", strong(WARNING)));
    }
    if let Some(issue) = form.issue {
        lines.push(Line::styled(issue, strong(ERROR)));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

pub(super) fn running(frame: &mut Frame<'_>, area: Rect, action: usize) {
    frame.render_widget(
        Paragraph::new(format!("正在执行 {}…", ACTIONS[action].title)),
        area,
    );
}

pub(super) fn result(frame: &mut Frame<'_>, area: Rect, result: &CommandResult) {
    let color = if result.success { ACCENT } else { ERROR };
    let status = if result.success { "成功" } else { "失败" };
    let title = format!("{} · {status}", ACTIONS[result.action].title);
    let heading = Rect { height: 1, ..area };
    frame.render_widget(Paragraph::new(title).style(strong(color)), heading);

    let text_area = Rect {
        y: area.y + 1,
        height: area.height.saturating_sub(1),
        ..area
    };
    report_text(frame, text_area, result);
}

pub(super) fn report_text(frame: &mut Frame<'_>, area: Rect, result: &CommandResult) {
    let lines = result
        .text
        .lines()
        .skip(result.top)
        .take(usize::from(area.height))
        .map(Line::raw)
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines).scroll((0, result.left)), area);
}
