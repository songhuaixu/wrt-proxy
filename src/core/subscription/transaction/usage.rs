use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{
    Controller, Environment, PROVIDER, active_profile, config_url, read_config, write_private,
};

pub(super) use crate::core::time::EPOCH_MAX;
use crate::core::time::parse_timestamp;

pub(super) fn remember(env: &Environment<'_>, controller: &Controller) {
    let result = (|| {
        if !active_profile(&env.current).ok()?.ready {
            return None;
        }
        let key = url_key(&config_url(&env.base)?);
        let updated = provider_updated_at(controller)?;
        write_private(
            &env.store.join(format!(".updated-{key}")),
            format!("{updated}\n").as_bytes(),
        )
        .ok()
    })();
    let _ = result;
}

pub(super) fn provider_updated_at(controller: &Controller) -> Option<u64> {
    #[derive(serde::Deserialize)]
    struct Provider {
        #[serde(rename = "updatedAt")]
        updated_at: String,
    }
    let provider: Provider = controller
        .get_json(PROVIDER, 2, "控制接口响应无效。")
        .ok()?;
    parse_timestamp(&provider.updated_at)
}

pub(super) fn refresh(env: &Environment<'_>) {
    let result = (|| {
        let config = read_config(&env.base).ok()?;
        let provider = config.get("proxy-providers")?.get("primary")?;
        let url = provider.get("url")?.as_str()?;
        if !super::valid_url(url) {
            return None;
        }
        let header = provider
            .get("header")
            .and_then(Value::as_object)
            .and_then(|headers| {
                headers.iter().find_map(|(name, value)| {
                    name.eq_ignore_ascii_case("User-Agent")
                        .then(|| value.as_array()?.first())
                        .flatten()
                })
            });
        let agent = match header {
            Some(value) => value
                .as_str()
                .filter(|v| !v.chars().any(char::is_control))?,
            None => "clash.meta",
        };
        let key = url_key(url);
        let payload = format!(
            "url = {}\nuser-agent = {}\n",
            serde_json::to_string(url).ok()?,
            serde_json::to_string(agent).ok()?
        );
        let headers = pipe_output(
            Command::new("curl").args([
                "-q",
                "--head",
                "--fail",
                "--silent",
                "--max-time",
                "6",
                "--noproxy",
                "*",
                "--proto",
                "=http,https",
                "--config",
                "-",
            ]),
            payload.as_bytes(),
        )?;
        let (up, down, total, expire) = parse_usage(&headers)?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        write_private(
            &env.store.join(format!(".info-{key}")),
            format!("router {now} {up} {down} {total} {expire}\n").as_bytes(),
        )
        .ok()
    })();
    let _ = result;
}

fn parse_usage(headers: &str) -> Option<(u64, u64, u64, u64)> {
    let (mut up, mut down, mut total, mut expire) = (None, None, None, None);
    for line in headers.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        if !key.eq_ignore_ascii_case("Subscription-Userinfo") {
            continue;
        }
        for field in rest.split(';') {
            let Some((key, value)) = field.split_once('=') else {
                continue;
            };
            let value: String = value
                .chars()
                .filter(|ch| !ch.is_ascii_whitespace())
                .collect();
            if value.len() > 18 || !value.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(value) = value.parse::<u64>() else {
                continue;
            };
            match key.trim().to_ascii_lowercase().as_str() {
                "upload" => up = Some(value),
                "download" => down = Some(value),
                "total" => total = Some(value),
                "expire" => expire = Some(value),
                _ => {}
            }
        }
    }
    let expire = expire.unwrap_or(0);
    (expire <= EPOCH_MAX).then_some((up?, down?, total?, expire))
}

pub(super) fn url_key(url: &str) -> String {
    crate::core::lower_hex(&Sha256::digest(url.as_bytes()))
}

fn pipe_output(command: &mut Command, payload: &[u8]) -> Option<String> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let wrote = child
        .stdin
        .take()
        .and_then(|mut stdin| stdin.write_all(payload).ok());
    let output = child.wait_with_output().ok()?;
    if output.status.success() && wrote.is_some() {
        String::from_utf8(output.stdout).ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_usage_records_are_validated_without_disclosing_headers() {
        assert_eq!(
            parse_usage("Subscription-Userinfo: upload=13 ; download=8; total=30\r\n"),
            Some((13, 8, 30, 0))
        );
        assert_eq!(
            parse_usage("subscription-userinfo: upload=13; download=-8; total=30"),
            None
        );
        assert_eq!(
            parse_usage(
                "subscription-userinfo: upload=13; download=8; total=30; expire=253402300800"
            ),
            None
        );
    }

    #[test]
    fn provider_timestamp_accepts_fractional_seconds_and_local_offsets() {
        assert_eq!(parse_timestamp("1970-01-01T01:00:01.3+01:00"), Some(1));
        assert_eq!(parse_timestamp("1970-01-01T00:00:01Z"), Some(1));
        assert_eq!(parse_timestamp("2025-10-09T08:53:20Z"), Some(1760000000));
        assert_eq!(parse_timestamp("2024-02-29T00:00:00Z"), Some(1709164800));
        assert_eq!(parse_timestamp("2023-02-29T00:00:00Z"), None);
        assert_eq!(parse_timestamp("1970-01-01T00:00:00+23:00"), None);
    }
}
