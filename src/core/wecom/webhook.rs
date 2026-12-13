use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::session::Stop;
use super::status::Monitor;
use super::{CERTS, format_time, private_file, replace};

const SEND_ERROR: &str = "企微 Webhook 发送未获确认，请检查机器人配置和 WAN。";
const ACCEPTED: &str = "var/run/wrt-proxy-wecom.webhook-ok";
const FAILED: &str = "var/run/wrt-proxy-wecom.webhook-failed";
const RETRY: Duration = Duration::from_secs(15);

pub(super) fn ready(root: &Path) -> Result<(), &'static str> {
    let supported = Command::new("curl")
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .is_some_and(|output| {
            String::from_utf8_lossy(&output.stdout).lines().any(|line| {
                line.strip_prefix("Protocols:")
                    .is_some_and(|protocols| protocols.split_whitespace().any(|p| p == "https"))
            })
        });
    if supported && root.join(CERTS).is_file() {
        Ok(())
    } else {
        Err("企微 Webhook 需要支持 HTTPS 的 curl 和系统 CA 证书（ca-bundle）。")
    }
}

pub(super) fn send(root: &Path, url: &str, content: &str) -> Result<(), &'static str> {
    let result = deliver(root, url, content);
    let path = root.join(if result.is_ok() { ACCEPTED } else { FAILED });
    let _ = replace(&path, &Sha256::digest(url.as_bytes()), 0o600);
    result
}

pub(super) fn print_receipts(root: &Path, url: &str) {
    let key = Sha256::digest(url.as_bytes());
    let accepted = receipt(&root.join(ACCEPTED), &key);
    let failed = receipt(&root.join(FAILED), &key);
    println!("Webhook 最近投递：{}", receipt_status(accepted, failed));
    for (label, time) in [("最近成功", accepted), ("最近失败", failed)] {
        let time = time.and_then(|time| time.duration_since(UNIX_EPOCH).ok());
        println!(
            "Webhook {label}：{}",
            time.map_or_else(
                || "暂无记录".into(),
                |time| format_time(root, time.as_secs())
            )
        );
    }
}

pub(super) fn delivery_status(root: &Path, url: &str) -> &'static str {
    let key = Sha256::digest(url.as_bytes());
    receipt_status(
        receipt(&root.join(ACCEPTED), &key),
        receipt(&root.join(FAILED), &key),
    )
}

fn receipt_status(accepted: Option<SystemTime>, failed: Option<SystemTime>) -> &'static str {
    match (accepted, failed) {
        (None, None) => "暂无记录",
        (Some(success), Some(failure)) if success < failure => "失败",
        (Some(_), _) => "成功",
        (None, Some(_)) => "失败",
    }
}

fn receipt(path: &Path, expected: &[u8]) -> Option<SystemTime> {
    let mut file = private_file(path).ok()?;
    let metadata = file.metadata().ok()?;
    let mut key = [0; 32];
    if metadata.len() == 32 && file.read_exact(&mut key).is_ok() && key == expected {
        metadata.modified().ok()
    } else {
        None
    }
}

fn deliver(root: &Path, url: &str, content: &str) -> Result<(), &'static str> {
    let body = json!({"msgtype":"text", "text":{"content":content}}).to_string();
    let _slot = crate::core::tls_pipe::short_request_slot();
    let mut curl = Command::new("curl")
        .args([
            "-q",
            "--fail",
            "--silent",
            "--max-time",
            "5",
            "--noproxy",
            "*",
            "--proto",
            "=https",
            "--header",
            "Content-Type: application/json",
            "--cacert",
        ])
        .arg(root.join(CERTS))
        .args(["--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| SEND_ERROR)?;
    // curl config quoted values use the same escapes these JSON strings need.
    // Keep both the URL key and the payload out of the child argument list.
    let input = writeln!(
        curl.stdin.take().expect("piped curl config"),
        "url = {url}\ndata-binary = {body}",
        url = json!(url),
        body = json!(body)
    );
    let mut bytes = Vec::new();
    let output = curl
        .stdout
        .take()
        .expect("piped curl output")
        .take(4097)
        .read_to_end(&mut bytes);
    let status = curl.wait();
    if input.is_ok()
        && output.is_ok()
        && bytes.len() <= 4096
        && status.is_ok_and(|exit| exit.success())
        && serde_json::from_slice::<Value>(&bytes)
            .is_ok_and(|value| value["errcode"].as_i64() == Some(0))
    {
        Ok(())
    } else {
        Err(SEND_ERROR)
    }
}

pub(super) fn watch(root: &Path, url: &str, stop: &Stop, mut monitor: Monitor<'_>) {
    let mut retry_at = Instant::now();
    let mut delay = RETRY;
    while !stop.requested() {
        monitor.sample();
        if Instant::now() >= retry_at
            && let Some(notice) = monitor.next_delivery()
        {
            if send(root, url, &notice.text).is_ok() {
                monitor.delivered(&notice);
                delay = RETRY;
                continue;
            }
            eprintln!("{SEND_ERROR}");
            retry_at = Instant::now() + delay;
            delay = (delay * 2).min(Duration::from_secs(60));
        }
        std::thread::sleep(
            monitor
                .deadline()
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(1)),
        );
    }
}
