use std::borrow::Cow;
use std::net::Ipv6Addr;

use serde_json::Value;

const HIDDEN: &str = "[已隐藏]";
const MAX_RULE_LABEL_BYTES: usize = 192;

pub(super) struct PrivateLabels<'a> {
    text: Vec<&'a str>,
    integers: Vec<String>,
}

impl<'a> PrivateLabels<'a> {
    pub(super) fn new(config: &'a Value, nodes: impl IntoIterator<Item = &'a Value>) -> Self {
        let mut values = Self {
            text: Vec::new(),
            integers: Vec::new(),
        };
        values.add(&config["secret"]);
        if let Some(providers) = config["proxy-providers"].as_object() {
            for provider in providers.values() {
                values.add(&provider["url"]);
            }
        }
        let configured = config["proxies"].as_array().into_iter().flatten();
        for node in configured.chain(nodes) {
            for key in ["server", "port", "password", "uuid", "url"] {
                values.add(&node[key]);
            }
        }
        values
    }

    pub(super) fn add(&mut self, value: &'a Value) {
        match value {
            Value::String(text) if !text.is_empty() => self.text.push(text),
            Value::Number(number) if number.is_i64() || number.is_u64() => {
                self.integers.push(number.to_string());
            }
            _ => (),
        }
    }

    pub(super) fn label<'name>(&self, name: &'name str) -> &'name str {
        if self.contains_configured_value(name)
            || has_scheme(name)
            || has_dotted_endpoint(name)
            || has_ipv4(name.as_bytes())
            || has_ipv6(name)
            || has_uuid(name.as_bytes())
        {
            HIDDEN
        } else {
            name
        }
    }

    pub(super) fn contains_configured_value(&self, name: &str) -> bool {
        self.text.iter().any(|secret| name.contains(secret))
            || self.integers.iter().any(|integer| name == integer)
    }

    pub(super) fn line_label<'name>(&self, name: &'name str) -> Cow<'name, str> {
        let label = self.label(name);
        if label.contains('\0') {
            return HIDDEN.into();
        }
        if label.chars().any(char::is_control) {
            return label
                .chars()
                .map(|ch| if ch.is_control() { '?' } else { ch })
                .collect::<String>()
                .into();
        }
        label.into()
    }

    pub(super) fn rule_label(&self, raw: &str) -> String {
        let label = self.line_label(raw);
        if label.len() <= MAX_RULE_LABEL_BYTES {
            label.into_owned()
        } else {
            let mut end = MAX_RULE_LABEL_BYTES - '…'.len_utf8();
            while !label.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}…", &label[..end])
        }
    }

    pub(super) fn value_label<'name>(&self, value: &'name Value) -> Cow<'name, str> {
        value
            .as_str()
            .map_or(Cow::Borrowed(HIDDEN), |name| self.line_label(name))
    }
}

fn has_scheme(name: &str) -> bool {
    name.match_indices("://").any(|(index, _)| {
        name.as_bytes()[..index]
            .iter()
            .rev()
            .take_while(|byte| byte.is_ascii_alphanumeric() || b"+.-".contains(byte))
            .any(u8::is_ascii_alphabetic)
    })
}

fn has_dotted_endpoint(name: &str) -> bool {
    name.as_bytes().windows(2).enumerate().any(|(index, pair)| {
        if pair[0] != b':' || !pair[1].is_ascii_digit() {
            return false;
        }
        let host_start = name.as_bytes()[..index]
            .iter()
            .rposition(|byte| !byte.is_ascii_alphanumeric() && !b"_.-".contains(byte))
            .map_or(0, |start| start + 1);
        let mut labels = name.as_bytes()[host_start..index].rsplit(|&byte| byte == b'.');
        labels.next().is_some_and(|label| !label.is_empty())
            && labels.next().is_some_and(|label| !label.is_empty())
    })
}

fn has_ipv4(bytes: &[u8]) -> bool {
    bytes.iter().enumerate().any(|(index, byte)| {
        if !byte.is_ascii_digit() || index > 0 && bytes[index - 1].is_ascii_digit() {
            return false;
        }
        let mut rest = &bytes[index..];
        for part in 0..4 {
            let width = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
            if !(1..=3).contains(&width) {
                return false;
            }
            rest = &rest[width..];
            if part != 3 {
                let Some(suffix) = rest.strip_prefix(b".") else {
                    return false;
                };
                rest = suffix;
            }
        }
        true
    })
}

fn has_ipv6(name: &str) -> bool {
    name.split('[')
        .skip(1)
        .filter_map(|tail| tail.split_once(']'))
        .any(|(inner, _)| inner.parse::<Ipv6Addr>().is_ok())
        || name
            .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != ':')
            .any(|candidate| candidate.contains(':') && candidate.parse::<Ipv6Addr>().is_ok())
}

fn has_uuid(bytes: &[u8]) -> bool {
    bytes.windows(36).any(|word| {
        word.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
    })
}
