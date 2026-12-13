//! Reads open flows from Mihomo's `/connections`, streaming the body without building a tree.

use std::fmt;
use std::io::Read;
use std::time::Duration;

use serde::Deserialize;
use serde::de::{Deserializer, IgnoredAny, SeqAccess, Visitor};

use super::Bytes;
use super::tally::{Exit, Flow, FlowKey, Snapshot};
use crate::core::nodes::{Controller, ResponseError};
use crate::core::subscription::groups::BUILTIN;

pub(super) fn read(controller: &Controller, timeout: Duration) -> Result<Snapshot, ResponseError> {
    controller.call("GET", "/connections", timeout, None, decode)
}

pub(super) fn decode(reader: &mut dyn Read) -> Result<Snapshot, ResponseError> {
    let mut parser = serde_json::Deserializer::from_reader(reader);
    let body = Body::deserialize(&mut parser).map_err(|_| ResponseError::Invalid)?;
    parser.end().map_err(|_| ResponseError::Invalid)?;
    Ok(Snapshot {
        totals: body
            .upload_total
            .zip(body.download_total)
            .map(|(up, down)| Bytes { up, down }),
        flows: body.connections,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Body {
    upload_total: Option<u64>,
    download_total: Option<u64>,
    #[serde(default, deserialize_with = "flows")]
    connections: Vec<Flow>,
}

#[derive(Deserialize)]
struct Connection {
    #[serde(default)]
    id: String,
    #[serde(default)]
    metadata: Metadata,
    #[serde(default)]
    upload: u64,
    #[serde(default)]
    download: u64,
    #[serde(default, deserialize_with = "leaf")]
    chains: Option<Exit>,
}

#[derive(Default, Deserialize)]
struct Metadata {
    #[serde(default, rename = "sourceIP")]
    source_ip: String,
}

impl Connection {
    fn flow(self) -> Option<Flow> {
        Some(Flow {
            key: FlowKey(uuid(&self.id)?),
            client: self.metadata.source_ip.parse().ok(),
            bytes: Bytes {
                up: self.upload,
                down: self.download,
            },
            exit: self.chains,
        })
    }
}

fn uuid(text: &str) -> Option<u128> {
    if text.len() != 36 {
        return None;
    }
    text.bytes()
        .enumerate()
        .try_fold(0_u128, |value, (index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                (byte == b'-').then_some(value)
            } else {
                char::from(byte)
                    .to_digit(16)
                    .map(|digit| value << 4 | u128::from(digit))
            }
        })
}

fn flows<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Flow>, D::Error> {
    struct Flows;

    impl<'de> Visitor<'de> for Flows {
        type Value = Vec<Flow>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a connections array or null")
        }

        fn visit_none<E>(self) -> Result<Vec<Flow>, E> {
            Ok(Vec::new())
        }

        fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Vec<Flow>, D::Error> {
            deserializer.deserialize_seq(self)
        }

        fn visit_seq<S: SeqAccess<'de>>(self, mut sequence: S) -> Result<Vec<Flow>, S::Error> {
            let mut flows = Vec::new();
            while let Some(connection) = sequence.next_element::<Connection>()? {
                flows.extend(connection.flow());
            }
            Ok(flows)
        }
    }

    deserializer.deserialize_option(Flows)
}

/// Classifies a chain by its first entry, the leaf Mihomo sent the flow out through.
fn leaf<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Exit>, D::Error> {
    struct Leaf;

    impl<'de> Visitor<'de> for Leaf {
        type Value = Option<Exit>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a proxy chain or null")
        }

        fn visit_none<E>(self) -> Result<Option<Exit>, E> {
            Ok(None)
        }

        fn visit_some<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            deserializer.deserialize_seq(self)
        }

        fn visit_seq<S: SeqAccess<'de>>(self, mut chain: S) -> Result<Option<Exit>, S::Error> {
            let leaf = chain.next_element::<String>()?;
            while chain.next_element::<IgnoredAny>()?.is_some() {}
            Ok(leaf.map(|name| {
                if BUILTIN.contains(&name.as_str()) {
                    Exit::Builtin
                } else {
                    Exit::Node
                }
            }))
        }
    }

    deserializer.deserialize_option(Leaf)
}
