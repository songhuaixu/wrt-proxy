use crate::commands::{ACTIONS, Field, MAX_FIELD_BYTES};

use super::{Effect, Input, move_row};

pub(crate) struct CommandForm {
    pub(crate) action: usize,
    pub(super) values: Vec<String>,
    pub(crate) value: String,
    pub(crate) issue: Option<&'static str>,
}

impl CommandForm {
    pub(super) fn new(action: usize) -> Self {
        Self {
            action,
            values: Vec::new(),
            value: String::new(),
            issue: None,
        }
    }

    pub(crate) fn field(&self) -> Option<&'static Field> {
        ACTIONS[self.action].fields.get(self.values.len())
    }

    pub(super) fn edit(&mut self, input: Input) -> Effect {
        if self.field().is_none() {
            return Effect::None;
        }
        match input {
            Input::Enter if self.value.trim().is_empty() => self.issue = Some("请输入这一项。"),
            Input::Enter if self.issue.is_some() => (),
            Input::Enter => {
                self.values.push(std::mem::take(&mut self.value));
                self.issue = None;
            }
            Input::DeletePrevious => {
                self.value.pop();
                self.issue = None;
            }
            Input::Character(character) => self.append(character.encode_utf8(&mut [0; 4])),
            Input::Paste(paste) => self.append(paste.trim_end_matches(['\r', '\n'])),
            Input::PasteTooLong => self.issue = Some("内容超过 4096 字节。"),
            _ => return Effect::None,
        }
        Effect::Redraw
    }

    fn append(&mut self, text: &str) {
        self.issue = if text.chars().any(char::is_control) {
            Some("请输入单行文本。")
        } else if self.value.len().saturating_add(text.len()) > MAX_FIELD_BYTES {
            Some("内容超过 4096 字节。")
        } else {
            self.value.push_str(text);
            None
        };
    }
}

pub(crate) struct CommandResult {
    pub(crate) action: usize,
    pub(crate) text: String,
    pub(crate) success: bool,
    pub(crate) top: usize,
    pub(crate) left: u16,
    lines: usize,
    columns: u16,
}

impl CommandResult {
    pub(super) fn new(action: usize, text: String, success: bool) -> Self {
        let lines = text.lines().count();
        let columns = text
            .lines()
            .map(str::len)
            .max()
            .unwrap_or(0)
            .min(u16::MAX as usize) as u16;
        Self {
            action,
            text,
            success,
            top: 0,
            left: 0,
            lines,
            columns,
        }
    }

    pub(crate) fn can_refresh(&self) -> bool {
        let action = &ACTIONS[self.action];
        action.is_read() && !action.confirm
    }

    pub(super) fn scroll(&mut self, input: Input) -> Effect {
        let horizontal = match input {
            Input::ColumnLeft => self.left.saturating_sub(4),
            Input::ColumnRight => self
                .left
                .saturating_add(4)
                .min(self.columns.saturating_sub(1)),
            other => {
                return if move_row(&mut self.top, self.lines.saturating_sub(1), other) {
                    Effect::Redraw
                } else {
                    Effect::None
                };
            }
        };
        if horizontal == self.left {
            return Effect::None;
        }
        self.left = horizontal;
        Effect::Redraw
    }
}
