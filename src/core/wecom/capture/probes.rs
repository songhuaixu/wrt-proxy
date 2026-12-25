use std::process::{Command, Stdio};
use std::time::Instant;

use serde_json::{Value, json};

const METRICS: &str = "%{http_code} %{time_namelookup} %{time_connect} %{time_appconnect} %{time_pretransfer} %{time_starttransfer} %{http_connect}";

/// Called from the capture worker, never from the request or UI thread.
pub(in crate::core) fn collect() -> Value {
    json!({
        "gstatic": probe("https://www.gstatic.com/generate_204", true, false),
        "cloudflare": probe("https://www.cloudflare.com/", true, true),
        "github": probe("https://github.com/", true, true),
        "baidu_direct": probe("https://www.baidu.com/", false, true),
    })
}

fn probe(url: &str, proxied: bool, head: bool) -> Value {
    let started = Instant::now();
    let result = curl_command(url, proxied, head).output();
    let elapsed_ms = started.elapsed().as_millis() as u64;
    match result {
        Ok(output) => record(&output.stdout, output.status.code(), proxied, elapsed_ms),
        Err(_) => json!({"status":null,"ms":elapsed_ms,"phase":"unknown","curl_exit":null}),
    }
}

fn curl_command(url: &str, proxied: bool, head: bool) -> Command {
    let mut curl = Command::new("curl");
    curl.args([
        "-q",
        "--silent",
        "--max-time",
        "4",
        "--proto",
        "=https",
        "--output",
        "/dev/null",
        "--write-out",
        METRICS,
    ]);
    if head {
        curl.arg("--head");
    } else {
        curl.args(["--request", "GET"]);
    }
    if proxied {
        curl.args(["--proxy", "http://127.0.0.1:7890", "--noproxy", ""]);
    } else {
        curl.args(["--proxy", "", "--noproxy", "*"]);
    }
    // Explicit proxy settings already override these, but removing both cases
    // prevents future curl option changes from inheriting ambient proxy policy.
    for name in [
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
    ] {
        curl.env_remove(name);
    }
    curl.arg(url)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
    curl
}

struct Metrics {
    status: Option<u16>,
    dns: bool,
    tcp: bool,
    tls: bool,
    ready: bool,
    first_byte: bool,
    tunnel: Option<u16>,
}

fn status(field: &str) -> Option<Option<u16>> {
    if field.len() != 3 || !field.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let code = field.parse::<u16>().ok()?;
    match code {
        0 => Some(None),
        100..=599 => Some(Some(code)),
        _ => None,
    }
}

fn milestone(field: &str) -> Option<bool> {
    let (seconds, fraction) = field.split_once('.')?;
    if seconds.is_empty()
        || fraction.is_empty()
        || field.len() > 20
        || !seconds
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(field.bytes().any(|b| (b'1'..=b'9').contains(&b)))
}

fn parse(bytes: &[u8]) -> Option<Metrics> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut fields = text.split_ascii_whitespace();
    let metrics = Metrics {
        status: status(fields.next()?)?,
        dns: milestone(fields.next()?)?,
        tcp: milestone(fields.next()?)?,
        tls: milestone(fields.next()?)?,
        ready: milestone(fields.next()?)?,
        first_byte: milestone(fields.next()?)?,
        tunnel: status(fields.next()?)?,
    };
    fields.next().is_none().then_some(metrics)
}

fn record(bytes: &[u8], exit_code: Option<i32>, proxied: bool, elapsed_ms: u64) -> Value {
    let Some(metrics) = parse(bytes) else {
        return json!({
            "status": null,
            "ms": elapsed_ms,
            "phase": "unknown",
            "curl_exit": exit_code,
        });
    };
    let tunnel_failed = proxied
        && metrics
            .tunnel
            .is_some_and(|code| !(200..300).contains(&code));
    let phase = if tunnel_failed {
        "proxy_connect"
    } else if metrics.status.is_some() || metrics.ready || metrics.first_byte || metrics.tls {
        "http"
    } else if proxied && metrics.tcp && metrics.tunnel.is_none() {
        "proxy_connect"
    } else if metrics.tcp && (!proxied || metrics.tunnel.is_some()) {
        "tls"
    } else if metrics.dns && !proxied {
        "tcp"
    } else if exit_code == Some(6) && !proxied {
        "dns"
    } else if exit_code == Some(7) {
        "tcp"
    } else if exit_code == Some(28) {
        "timeout"
    } else {
        "unknown"
    };
    json!({
        "status": if tunnel_failed { None } else { metrics.status },
        "tunnel_status": metrics.tunnel,
        "ms": elapsed_ms,
        "phase": phase,
        "curl_exit": exit_code,
    })
}
#[cfg(test)]
mod tests {
    use super::{curl_command, record};

    #[test]
    fn lightweight_targets_request_headers_only() {
        for (url, proxied) in [
            ("https://www.cloudflare.com/", true),
            ("https://github.com/", true),
            ("https://www.baidu.com/", false),
        ] {
            let command = curl_command(url, proxied, true);
            let args: Vec<_> = command.get_args().filter_map(|arg| arg.to_str()).collect();
            assert!(args.contains(&"--head"), "{url}");
            assert!(!args.contains(&"GET"), "{url}");
            assert!(!args.contains(&"--location"), "{url}");
        }
        let command = curl_command("https://www.gstatic.com/generate_204", true, false);
        let args: Vec<_> = command.get_args().filter_map(|arg| arg.to_str()).collect();
        assert!(args.contains(&"GET"));
        assert!(!args.contains(&"--head"));
    }

    #[test]
    fn timed_out_proxy_tunnel_reports_last_observed_phase() {
        let result = record(
            b"000 0.000000 0.002113 0.000000 0.000000 0.000000 000",
            Some(28),
            true,
            4001,
        );
        assert_eq!(result["status"], serde_json::Value::Null);
        assert_eq!(result["ms"], 4001);
        assert_eq!(result["phase"], "proxy_connect");
        assert_eq!(result["curl_exit"], 28);
    }

    #[test]
    fn timeout_without_a_completed_milestone_stays_unknown() {
        let result = record(
            b"000 0.000000 0.000000 0.000000 0.000000 0.000000 000",
            Some(28),
            false,
            4000,
        );
        assert_eq!(result["status"], serde_json::Value::Null);
        assert_eq!(result["phase"], "timeout");
        assert_eq!(result["curl_exit"], 28);
    }

    #[test]
    fn rejected_proxy_tunnel_is_not_the_target_http_status() {
        let result = record(
            b"000 0.000000 0.001000 0.000000 0.000000 0.000000 407",
            Some(56),
            true,
            16,
        );
        assert_eq!(result["status"], serde_json::Value::Null);
        assert_eq!(result["phase"], "proxy_connect");
        assert_eq!(result["curl_exit"], 56);
    }

    #[test]
    fn malformed_diagnostics_cannot_leak_urls_or_error_text() {
        let result = record(
            b"secret.example.test token=PRIVATE url=https://secret.example.test",
            Some(60),
            false,
            3,
        );
        assert_eq!(
            result,
            serde_json::json!({"status":null,"ms":3,"phase":"unknown","curl_exit":60})
        );
        let serialized = result.to_string();
        assert!(!serialized.contains("secret"));
        assert!(!serialized.contains("PRIVATE"));
    }

    #[test]
    fn direct_dns_failure_and_http_redirect_are_distinguished() {
        let dns = record(
            b"000 0.000000 0.000000 0.000000 0.000000 0.000000 000",
            Some(6),
            false,
            8,
        );
        assert_eq!(dns["phase"], "dns");
        assert_eq!(dns["curl_exit"], 6);
        let redirect = record(
            b"302 0.001000 0.003000 0.027000 0.027100 0.030000 000",
            Some(0),
            false,
            31,
        );
        assert_eq!(redirect["status"], 302);
        assert_eq!(redirect["phase"], "http");
        assert_eq!(redirect["curl_exit"], 0);
    }

    #[test]
    fn completed_connect_before_tls_failure_reports_tls() {
        let result = record(
            b"000 0.000000 0.001000 0.000000 0.000000 0.000000 200",
            Some(60),
            true,
            13,
        );
        assert_eq!(result["phase"], "tls");
        assert_eq!(result["status"], serde_json::Value::Null);
        assert_eq!(result["curl_exit"], 60);
    }
}
