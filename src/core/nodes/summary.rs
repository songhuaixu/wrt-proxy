use std::ffi::OsString;
use std::io::Write;
use std::path::Path;

use serde_json::{Map, Value};

use super::labels::PrivateLabels;
use super::{Controller, OUTPUT_ERROR, REQUEST_ERROR, USAGE, managed_config, read_config};

pub(in crate::core) enum Query<'a> {
    Config { dns: bool },
    Selections(Option<&'a str>),
}

impl<'a> Query<'a> {
    pub(super) fn parse(args: &'a [OsString]) -> Result<Self, &'static str> {
        match args {
            [command] if command == "subscription-config" => Ok(Self::Config { dns: false }),
            [command, mode] if command == "subscription-config" && mode == "dns" => {
                Ok(Self::Config { dns: true })
            }
            [command] if command == "group-selections" => Ok(Self::Selections(None)),
            [command, name] if command == "group-selections" => {
                Ok(Self::Selections(Some(name.to_str().ok_or(USAGE)?)))
            }
            _ => Err(USAGE),
        }
    }
}

pub(in crate::core) fn run(
    path: &Path,
    query: Query<'_>,
    output: &mut impl Write,
) -> Result<(), String> {
    match query {
        Query::Config { dns } => config_summary(&read_config(path)?, dns, output),
        Query::Selections(None) => group_selections(&read_config(path)?, output),
        Query::Selections(Some(name)) => {
            let current = group_current(path, name)?;
            writeln!(output, "{current}").map_err(|_| OUTPUT_ERROR.into())
        }
    }
}

fn config_summary(config: &Value, dns: bool, output: &mut impl Write) -> Result<(), String> {
    let labels = PrivateLabels::new(config, []);
    for (name, provider) in config["proxy-providers"].as_object().into_iter().flatten() {
        writeln!(
            output,
            "SUBSCRIPTION={} TYPE={}",
            labels.line_label(name),
            labels.value_label(&provider["type"])
        )
        .map_err(|_| OUTPUT_ERROR)?;
    }
    for group in config["proxy-groups"].as_array().into_iter().flatten() {
        if managed_config(config) && group["name"] == crate::core::routing::AUTO {
            continue;
        }
        writeln!(
            output,
            "GROUP={} TYPE={}",
            labels.value_label(&group["name"]),
            labels.value_label(&group["type"])
        )
        .map_err(|_| OUTPUT_ERROR)?;
    }
    if dns {
        writeln!(
            output,
            "DNS_MODE={}",
            labels.value_label(&config["dns"]["enhanced-mode"])
        )
        .map_err(|_| OUTPUT_ERROR)?;
    }
    Ok(())
}

fn group_selections(config: &Value, output: &mut impl Write) -> Result<(), String> {
    let groups = read_groups(config)?;
    let labels = PrivateLabels::new(config, groups.values());
    for (name, group) in &groups {
        if managed_config(config) && name == crate::core::routing::AUTO {
            continue;
        }
        if matches!(
            group["type"].as_str(),
            Some("Selector" | "Fallback" | "URLTest" | "LoadBalance")
        ) {
            writeln!(
                output,
                "GROUP={} CURRENT_NODE={}",
                labels.line_label(name),
                labels.value_label(
                    effective_current(config, &groups, name, group).unwrap_or(&Value::Null)
                )
            )
            .map_err(|_| OUTPUT_ERROR)?;
        }
    }
    Ok(())
}

pub(in crate::core) fn group_current(path: &Path, group: &str) -> Result<String, String> {
    let config = read_config(path)?;
    let groups = read_groups(&config)?;
    let labels = PrivateLabels::new(&config, groups.values());
    let current = groups
        .get(group)
        .and_then(|selected| effective_current(&config, &groups, group, selected))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or(REQUEST_ERROR)?;
    Ok(labels.line_label(current).into_owned())
}

fn effective_current<'a>(
    config: &Value,
    groups: &'a Map<String, Value>,
    name: &str,
    selected: &'a Value,
) -> Option<&'a Value> {
    let current = &selected["now"];
    if name == "PROXY" && managed_config(config) && current == crate::core::routing::AUTO {
        return (selected["type"] == "Selector")
            .then(|| groups.get(crate::core::routing::AUTO))
            .flatten()
            .filter(|inner| inner["type"] == "Selector")
            .map(|inner| &inner["now"])
            .filter(|now| {
                now.as_str().is_some_and(|name| {
                    name != "COMPATIBLE"
                        && !groups
                            .get(name)
                            .is_some_and(|proxy| proxy["all"].is_array())
                })
            });
    }
    Some(current)
}

fn read_groups(config: &Value) -> Result<Map<String, Value>, String> {
    #[derive(serde::Deserialize)]
    struct Groups {
        proxies: Map<String, Value>,
    }
    let controller = Controller::from_value(config)?;
    controller
        .get_json::<Groups>("/proxies", 2, REQUEST_ERROR)
        .map(|groups| groups.proxies)
}
