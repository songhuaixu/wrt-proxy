use std::fmt;
use std::io;
use std::path::Path;
use std::time::Duration;

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};

use super::labels::PrivateLabels;
use super::{Controller, ResponseError, read_config, valid_snapshot};
use crate::route_match::RuleSource;

pub(super) fn rule_key(kind: &str, payload: &str, policy: &str) -> String {
    crate::core::lower_hex(&rule_digest(kind, payload, policy))
}

fn rule_digest(kind: &str, payload: &str, policy: &str) -> sha2::digest::Output<Sha256> {
    let mut digest = Sha256::new();
    for field in [kind, payload, policy] {
        digest.update((field.len() as u64).to_le_bytes());
        digest.update(field.as_bytes());
    }
    digest.finalize()
}

pub(in crate::core) fn run(root: &Path, key: &str) -> Result<(), String> {
    super::write_json(&mut io::stdout().lock(), &source(root, key)?)
}

pub(in crate::core) fn source(root: &Path, key: &str) -> Result<RuleSource, String> {
    if !valid_snapshot(key) {
        return Err("无效的规则来源标识。".into());
    }
    let mut digest = [0; 32];
    for (offset, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&key[offset * 2..offset * 2 + 2], 16)
            .map_err(|_| "无效的规则来源标识。")?;
    }
    let config = read_config(&root.join("etc/mihomo/config.json"))?;
    let labels = PrivateLabels::new(&config, []);
    Controller::from_value(&config)?
        .call("GET", "/rules", Duration::from_secs(2), None, |reader| {
            let mut parser = serde_json::Deserializer::from_reader(reader);
            let result = parser
                .deserialize_map(Scan {
                    key: &digest,
                    labels: &labels,
                })
                .map_err(|_| ResponseError::Invalid)?;
            parser.end().map_err(|_| ResponseError::Invalid)?;
            Ok(result)
        })
        .map_err(|error| error.message("Mihomo 返回了无效的规则表。"))
}

#[derive(Deserialize)]
struct Rule {
    index: u32,
    #[serde(rename = "type")]
    kind: String,
    payload: String,
    proxy: String,
    extra: Option<Extra>,
}

#[derive(Deserialize)]
struct Extra {
    #[serde(default)]
    disabled: bool,
}

struct Scan<'a> {
    key: &'a [u8; 32],
    labels: &'a PrivateLabels<'a>,
}

impl<'de> Visitor<'de> for Scan<'_> {
    type Value = RuleSource;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a Mihomo rules response")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<RuleSource, M::Error> {
        let mut result = None;
        while let Some(field) = map.next_key::<String>()? {
            if field == "rules" {
                if result.is_some() {
                    return Err(de::Error::duplicate_field("rules"));
                }
                result = Some(map.next_value_seed(&self)?);
            } else {
                map.next_value::<de::IgnoredAny>()?;
            }
        }
        result.ok_or_else(|| de::Error::missing_field("rules"))
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut array: S) -> Result<RuleSource, S::Error> {
        let mut result = RuleSource::default();
        while let Some(rule) = array.next_element::<Rule>()? {
            if rule_digest(&rule.kind, &rule.payload, &rule.proxy).as_slice() != self.key {
                continue;
            }
            result.matches += 1;
            if result.matches == 1 {
                result.index = Some(rule.index);
                result.policy = Some(self.labels.rule_label(&rule.proxy));
                result.disabled = rule.extra.is_some_and(|extra| extra.disabled);
            } else {
                result.index = None;
                result.disabled = false;
            }
        }
        Ok(result)
    }
}

impl<'de> DeserializeSeed<'de> for &Scan<'_> {
    type Value = RuleSource;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<RuleSource, D::Error> {
        deserializer.deserialize_seq(Scan {
            key: self.key,
            labels: self.labels,
        })
    }
}
