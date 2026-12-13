use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::BotConfig;
use super::actions::Access;

mod actions;
pub(super) use actions::{Action, Input};

const VIEW_LIFETIME: Duration = Duration::from_secs(300);
const CONFIRM_LIFETIME: Duration = Duration::from_secs(60);
const MAX_CARDS: usize = 64;
const MAX_INPUTS: usize = 16;
const CARD_TEXT_LIMIT: usize = 112;
const ACTION_LABEL_LIMIT: usize = 14;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Visitor {
    pub(super) user: String,
    group: Option<String>,
}

impl Visitor {
    pub(super) fn private(user: String) -> Self {
        Self { user, group: None }
    }

    pub(super) fn authorized(config: &BotConfig, body: &Value) -> Option<Self> {
        if body["aibotid"].as_str()? != config.bot_id {
            return None;
        }
        let user = body["from"]["userid"].as_str()?;
        let chat = &body["chatid"];
        let chat_type = match &body["chattype"] {
            Value::Null if body["msgtype"] == "event" && chat.is_null() => "single",
            Value::Null if body["msgtype"] == "event" => "group",
            kind => kind.as_str()?,
        };
        let group = match chat_type {
            "single" if user == config.user_id && (chat.is_null() || chat == user) => None,
            "group" => {
                let group = config.group.as_ref()?;
                if chat.as_str()? != group.chat_id
                    || !group.member_ids.iter().any(|member| member == user)
                {
                    return None;
                }
                Some(group.chat_id.clone())
            }
            _ => return None,
        };
        Some(Self {
            user: user.into(),
            group,
        })
    }

    pub(super) fn destination(&self) -> &str {
        self.group.as_deref().unwrap_or(&self.user)
    }

    pub(super) fn still_allowed(&self, config: &BotConfig) -> bool {
        match &self.group {
            None => self.user == config.user_id,
            Some(id) => config
                .group
                .as_ref()
                .is_some_and(|group| group.chat_id == *id && group.member_ids.contains(&self.user)),
        }
    }

    pub(super) fn in_group(&self) -> bool {
        self.group.is_some()
    }
}

#[derive(Clone)]
pub(super) enum Audience {
    Person(Visitor),
    Group(String),
}

impl Audience {
    fn allows(&self, visitor: &Visitor) -> bool {
        match self {
            Self::Person(owner) => owner == visitor,
            Self::Group(group) => visitor.group.as_ref() == Some(group),
        }
    }
}

pub(super) struct View {
    title: String,
    text: String,
    fields: Vec<Field>,
    buttons: Vec<(String, Action)>,
    confirmation: bool,
}

struct Field {
    key: String,
    value: String,
    limit: usize,
}

impl View {
    pub(super) fn new(title: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            text: text.into(),
            fields: Vec::new(),
            buttons: Vec::new(),
            confirmation: false,
        }
    }

    pub(super) fn button(mut self, title: impl Into<String>, action: Action) -> Self {
        self.buttons.push((title.into(), action));
        self
    }

    pub(super) fn field(self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.field_limit(key, value, 30)
    }

    pub(super) fn field_limit(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
        limit: usize,
    ) -> Self {
        self.fields.push(Field {
            key: key.into(),
            value: value.into(),
            limit,
        });
        self
    }

    fn log_times(mut self) -> Self {
        let text = std::mem::take(&mut self.text);
        let mut description = Vec::new();
        for line in text.lines() {
            match line.split_once(' ') {
                Some((
                    key @ ("掉线时间" | "恢复时间" | "告警时间" | "连接时间" | "统计时间"),
                    value,
                )) => {
                    self = self.field(key, value);
                }
                _ => description.push(line),
            }
        }
        self.text = description.join("\n");
        self
    }

    fn confirm(title: impl Into<String>, text: impl Into<String>, action: Action) -> Self {
        let mut view = Self::new(title, text)
            .button("确认", action)
            .button("取消", Action::Cancel);
        view.confirmation = true;
        view
    }

    pub(super) fn menu(self) -> Self {
        self.button("返回菜单", Action::Menu)
    }

    pub(super) fn permit(mut self, access: &Access) -> Self {
        self.buttons.retain(|(_, action)| action.allowed(access));
        self
    }
}

struct Card {
    id: String,
    audience: Audience,
    actions: Vec<Action>,
    confirmation: bool,
    expires: Instant,
}

pub(super) struct Cards {
    prefix: String,
    serial: u64,
    entries: VecDeque<Card>,
    inputs: VecDeque<(Visitor, Input, Instant)>,
}

pub(super) enum Click {
    Run(Action),
    Notice(&'static str),
    Busy,
    Ignore,
}

impl Cards {
    pub(super) fn new() -> io::Result<Self> {
        let mut seed = [0; 12];
        File::open("/dev/urandom")?.read_exact(&mut seed)?;
        Ok(Self {
            prefix: crate::core::lower_hex(&seed),
            serial: 0,
            entries: VecDeque::new(),
            inputs: VecDeque::new(),
        })
    }

    pub(super) fn issue(&mut self, view: View, audience: Audience) -> Value {
        self.serial += 1;
        let id = format!("wrt-{}-{}", self.prefix, self.serial);
        let mut body = notice(&id, &view.title, &view.text);
        if !view.fields.is_empty() {
            body["horizontal_content_list"] = json!(
                view.fields
                    .iter()
                    .take(6)
                    .map(|field| {
                        json!({"keyname": clipped(&field.key, 12), "value": clipped(&field.value, field.limit)})
                    })
                    .collect::<Vec<_>>()
            );
        }
        if !view.buttons.is_empty() {
            assert!(view.buttons.len() <= 6, "企微卡片最多支持六个按钮");
            let mut buttons = Vec::with_capacity(view.buttons.len());
            let mut choices = Vec::with_capacity(view.buttons.len());
            for (index, (label, _)) in view.buttons.iter().enumerate() {
                let number = index + 1;
                let label = clipped(&label.replace('\n', " "), ACTION_LABEL_LIMIT);
                choices.push(format!("{number}. {label}"));
                buttons.push(
                    json!({"text": number.to_string(), "style": 1, "key": index.to_string()}),
                );
            }
            let choices = choices.join("\n");
            let description = clipped(
                view.text.trim(),
                CARD_TEXT_LIMIT - choices.chars().count() - 2,
            );
            body["card_type"] = json!("button_interaction");
            body["button_list"] = json!(buttons);
            body["sub_title_text"] = json!(if description.is_empty() {
                choices
            } else {
                format!("{description}\n\n{choices}")
            });
            let now = Instant::now();
            self.entries.retain(|entry| entry.expires > now);
            if self.entries.len() >= MAX_CARDS {
                self.entries.pop_front();
            }
            self.entries.push_back(Card {
                id,
                audience,
                actions: view.buttons.into_iter().map(|(_, action)| action).collect(),
                confirmation: view.confirmation,
                expires: now
                    + if view.confirmation {
                        CONFIRM_LIFETIME
                    } else {
                        VIEW_LIFETIME
                    },
            });
        }
        body
    }

    pub(super) fn click(&self, visitor: &Visitor, id: &str, key: &str, busy: bool) -> Click {
        let Some(card) = self.entries.iter().find(|entry| entry.id == id) else {
            return if id.starts_with("wrt-") {
                Click::Notice("卡片已过期，请重新发送「菜单」。")
            } else {
                Click::Ignore
            };
        };
        if !card.audience.allows(visitor) {
            return Click::Ignore;
        }
        if card.expires <= Instant::now() {
            return Click::Notice("卡片已过期，请重新发送「菜单」。");
        }
        if card.confirmation && card.actions.is_empty() {
            return Click::Notice("确认已处理，请查看操作结果。");
        }
        let Some(action) = (key.len() == 1)
            .then(|| key.parse::<usize>().ok())
            .flatten()
            .and_then(|index| card.actions.get(index))
            .cloned()
        else {
            return Click::Ignore;
        };
        if busy && action.needs_worker() {
            return Click::Busy;
        }
        Click::Run(action)
    }

    pub(super) fn consume_confirmation(&mut self, id: &str) {
        if let Some(card) = self
            .entries
            .iter_mut()
            .find(|entry| entry.id == id && entry.confirmation)
        {
            card.actions.clear();
        }
    }

    pub(super) fn start_input(&mut self, visitor: &Visitor, input: Input) {
        self.clear_input(visitor);
        if self.inputs.len() >= MAX_INPUTS {
            self.inputs.pop_front();
        }
        self.inputs
            .push_back((visitor.clone(), input, Instant::now() + VIEW_LIFETIME));
    }

    pub(super) fn take_input(&mut self, visitor: &Visitor) -> Option<Input> {
        self.inputs.retain(|entry| entry.2 > Instant::now());
        let index = self.inputs.iter().position(|entry| &entry.0 == visitor)?;
        self.inputs.remove(index).map(|entry| entry.1)
    }

    pub(super) fn has_input(&self, visitor: &Visitor) -> bool {
        self.inputs
            .iter()
            .any(|(owner, _, expires)| owner == visitor && *expires > Instant::now())
    }

    pub(super) fn clear_input(&mut self, visitor: &Visitor) {
        self.inputs.retain(|entry| &entry.0 != visitor);
    }
}

pub(super) fn notice(id: &str, title: &str, text: &str) -> Value {
    json!({
        "card_type": "text_notice",
        "task_id": id,
        "main_title": {"title": clipped(title, 35)},
        "sub_title_text": clipped(text, CARD_TEXT_LIMIT),
    })
}

fn clipped(text: &str, max: usize) -> String {
    let mut chars = text.chars().filter(|c| *c == '\n' || !c.is_control());
    let mut result: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        result.pop();
        result.push('…');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_card_keeps_both_scores_and_delays_visible_with_long_names() {
        let long = "很长的节点名称".repeat(20);
        let message = format!(
            "路由器 · 节点已切换\n分组 · PROXY\n原因 · 手动切换\n旧节点 · {long} · 评分 87 分 · 延迟 41 ms\n新节点 · {long} · 评分 62 分 · 延迟 55 ms\n切换时间 2026-12-06 12:00:00 +0800"
        );
        let mut cards = Cards::new().unwrap();
        let wire = cards.issue(
            Action::switch_notice(&message),
            Audience::Group("testgroup".into()),
        );
        let fields = wire["horizontal_content_list"].as_array().unwrap();
        assert_eq!(fields.len(), 6);
        assert_eq!(fields[1]["value"], "手动切换");
        assert_eq!(fields[3]["value"], "评分 87 分 · 延迟 41 ms");
        assert_eq!(fields[5]["value"], "评分 62 分 · 延迟 55 ms");
        assert!(
            wire["sub_title_text"]
                .as_str()
                .unwrap()
                .contains("2026-12-06")
        );
    }

    fn visitor(user: &str, group: Option<&str>) -> Visitor {
        Visitor {
            user: user.into(),
            group: group.map(str::to_owned),
        }
    }

    #[test]
    fn confirmation_is_one_use_and_bound_to_visitor() {
        let mut cards = Cards::new().unwrap();
        let owner = visitor("owner", Some("group"));
        let view = View::confirm("确认变更", "", Action::Menu);
        let wire = cards.issue(view, Audience::Person(owner.clone()));
        let id = wire["task_id"].as_str().unwrap();
        assert!(matches!(
            cards.click(&visitor("other", Some("group")), id, "0", false),
            Click::Ignore
        ));
        assert!(matches!(
            cards.click(&visitor("owner", None), id, "0", false),
            Click::Ignore
        ));
        assert!(matches!(cards.click(&owner, id, "2", false), Click::Ignore));
        assert!(matches!(
            cards.click(&owner, id, "0", false),
            Click::Run(Action::Menu)
        ));
        cards.consume_confirmation(id);
        assert!(matches!(
            cards.click(&owner, id, "0", false),
            Click::Notice(_)
        ));
        assert!(matches!(
            Cards::new().unwrap().click(&owner, id, "0", false),
            Click::Notice(_)
        ));
    }

    #[test]
    fn public_alerts_are_usable_by_the_bound_group_and_prompts_are_personal() {
        let mut cards = Cards::new().unwrap();
        let owner = visitor("owner", Some("group"));
        let teammate = visitor("teammate", Some("group"));
        let other = visitor("teammate", Some("other"));
        let wire = cards.issue(
            Action::alert_view("路由器", 3, "代理异常", "fixture-incident"),
            Audience::Group("group".into()),
        );
        let id = wire["task_id"].as_str().unwrap();
        assert_eq!(
            wire["horizontal_content_list"][0]["value"],
            "fixture-incident"
        );
        assert!(matches!(cards.click(&teammate, id, "0", true), Click::Busy));
        assert!(matches!(
            cards.click(&teammate, id, "0", false),
            Click::Run(_)
        ));
        assert!(matches!(cards.click(&other, id, "0", false), Click::Ignore));
        cards.start_input(&owner, Input::Route);
        assert!(cards.take_input(&teammate).is_none());
        assert!(cards.has_input(&owner));
        let input = cards.take_input(&owner).unwrap();
        assert!(input.submit("https://example.com/secret").is_err());
        assert!(input.submit("example.com").is_ok());
        assert!(input.submit("2001:db8::1").is_ok());
        assert!(!cards.has_input(&owner));
    }
}
