use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use super::groups::Catalog;
use super::labels::PrivateLabels;
use super::{Controller, ResponseError, encode_segment, node_key, read_config};

pub(in crate::core) const MAX_GROUPS: usize = 64;
const NODE_CHECK: &str = "expected=204&url=https%3A%2F%2Fwww.gstatic.com%2Fgenerate_204";
const WAN_CHECK: &str = "expected=200-399&url=https%3A%2F%2Fwww.baidu.com%2F";

pub(in crate::core) struct Selection {
    pub key: u64,
    pub automatic: bool,
    pub(in crate::core) managed: bool,
    pub group: String,
    pub member: u64,
    pub exit: Option<String>,
    pub label: String,
}

impl Selection {
    pub(in crate::core) fn exit_key(&self) -> u64 {
        self.exit.as_deref().map_or(self.member, node_key)
    }
}

pub(in crate::core) struct Groups {
    controller: Controller,
    config: Value,
}

impl Groups {
    pub(in crate::core) fn read(root: &Path) -> Option<Self> {
        let config = read_config(&root.join("etc/mihomo/config.json")).ok()?;
        let controller = Controller::from_value(&config).ok()?;
        Some(Self { controller, config })
    }

    pub(in crate::core) fn selections(&self) -> Option<Vec<Selection>> {
        let catalog = Catalog::load(&self.controller, &self.config).ok()?;
        let labels = PrivateLabels::new(&self.config, []);
        Some(
            catalog
                .groups
                .iter()
                .filter(|group| {
                    group.can_select()
                        && group.name != super::scores::GROUP
                        && !(catalog.managed() && group.name == crate::core::routing::AUTO)
                })
                .filter_map(|group| {
                    let managed_leaf = catalog.managed_leaf(group);
                    let automatic = managed_leaf.is_some()
                        && group.current() == Some(crate::core::routing::AUTO);
                    let member = if automatic {
                        managed_leaf.flatten()?
                    } else {
                        group.current()?
                    };
                    let exit = catalog.exit_node(group);
                    // Mihomo fills a group with this placeholder until its provider loads, as
                    // after every restart. It is no outlet: treat the group as briefly absent.
                    if exit.unwrap_or(member) == "COMPATIBLE" {
                        return None;
                    }
                    Some(Selection {
                        key: node_key(&group.name),
                        managed: managed_leaf.is_some(),
                        automatic: automatic
                            || (managed_leaf.is_none()
                                && group.can_auto()
                                && group.fixed.as_deref() == Some("")),
                        group: labels.rule_label(&group.name),
                        member: node_key(member),
                        exit: exit.map(str::to_owned),
                        label: labels.rule_label(exit.unwrap_or(member)),
                    })
                })
                .take(MAX_GROUPS)
                .collect(),
        )
    }

    pub(in crate::core) fn exit(&self, node: &str) -> Option<bool> {
        if node == "DIRECT" {
            return self.wan().then_some(true);
        }
        let name = encode_segment(node);
        let result = self.probe(&format!("/proxies/{name}/delay"), NODE_CHECK);
        let result = match result {
            Err(ResponseError::Http(404)) => self.probe(
                &format!("/providers/proxies/primary/{name}/healthcheck"),
                NODE_CHECK,
            ),
            result => result,
        };
        match result {
            Ok(()) => Some(true),
            Err(ResponseError::Http(503 | 504)) => Some(false),
            Err(_) => None,
        }
    }

    pub(in crate::core) fn wan(&self) -> bool {
        self.probe("/proxies/DIRECT/delay", WAN_CHECK).is_ok()
    }

    pub(in crate::core) fn delays(&self, wanted: &[u64]) -> Vec<(u64, u64)> {
        let mut result = super::inventory::cached_delays(&self.controller);
        // An explicitly configured proxy need not belong to the subscription.
        if wanted
            .iter()
            .any(|key| !result.iter().any(|(seen, _)| seen == key))
            && let Ok(response) = self.controller.get_json::<Value>("/proxies", 2, "")
            && let Some(proxies) = response["proxies"].as_object()
        {
            for (name, proxy) in proxies {
                let key = node_key(name);
                if wanted.contains(&key)
                    && !result.iter().any(|(seen, _)| *seen == key)
                    && let Some(delay) = proxy["history"]
                        .as_array()
                        .and_then(|history| history.last())
                        .and_then(|sample| sample["delay"].as_u64())
                {
                    result.push((key, delay));
                }
            }
        }
        result
    }

    fn probe(&self, path: &str, target: &str) -> Result<(), ResponseError> {
        #[derive(Deserialize)]
        struct Latency {
            delay: u32,
        }
        self.controller.call(
            "GET",
            &format!("{path}?timeout=3000&{target}"),
            Duration::from_secs(4),
            None,
            |body| {
                let result: Latency =
                    serde_json::from_reader(body).map_err(|_| ResponseError::Invalid)?;
                if result.delay > 0 {
                    Ok(())
                } else {
                    Err(ResponseError::Invalid)
                }
            },
        )
    }
}

#[cfg(test)]
#[test]
fn direct_outlet_uses_the_wan_probe() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let mock = std::thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(&client);
        let mut request = String::new();
        reader.read_line(&mut request).unwrap();
        assert!(request.starts_with("GET /proxies/DIRECT/delay?"));
        assert!(request.contains("www.baidu.com"));
        assert!(request.contains("expected=200-399"));
        while {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap() != 0 && header != "\r\n"
        } {}
        client
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\n{\"delay\":23}")
            .unwrap();
    });
    let config = serde_json::json!({"external-controller":address});
    let controller = Controller::from_value(&config).unwrap();
    assert_eq!(Groups { controller, config }.exit("DIRECT"), Some(true));
    mock.join().unwrap();
}
