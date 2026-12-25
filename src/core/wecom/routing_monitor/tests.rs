use super::*;
use serde_json::json;
use std::io;

fn failed_probes() -> Value {
    json!({
        "gstatic": {"status":null,"phase":"proxy_connect","curl_exit":28,"tunnel_status":null},
        "cloudflare": {"status":null,"phase":"tls","curl_exit":28,"tunnel_status":null},
        "github": {"status":null,"phase":"proxy_connect","curl_exit":7,"tunnel_status":null},
        "baidu_direct": {"status":200,"phase":"http","curl_exit":0}
    })
}

fn timed_out() -> Check {
    Check::new(Err(io::ErrorKind::TimedOut.into()), 4000)
}

#[test]
fn switches_only_when_wan_works_and_every_proxy_target_has_network_failure() {
    let proxy = timed_out();
    let direct = Check::new(Ok(200), 30);
    assert!(eligible(&proxy, Some(&direct), &failed_probes()));
    assert!(!eligible(
        &Check::new(Ok(204), 20),
        Some(&direct),
        &failed_probes()
    ));
    assert!(!eligible(
        &proxy,
        Some(&Check::new(Ok(503), 20)),
        &failed_probes()
    ));
    assert!(!eligible(&proxy, None, &failed_probes()));
    let mut single_site = failed_probes();
    single_site["github"]["status"] = json!(204);
    assert!(!eligible(&proxy, Some(&direct), &single_site));
    let mut wan_down = failed_probes();
    wan_down["baidu_direct"]["status"] = Value::Null;
    assert!(!eligible(&proxy, Some(&direct), &wan_down));
}

#[test]
fn three_observed_timeouts_with_healthy_direct_are_actionable_but_tls_errors_are_not() {
    let mut checks = failed_probes();
    for target in ["gstatic", "cloudflare", "github"] {
        checks[target] = json!({"status":null, "phase":"timeout", "curl_exit":28});
    }
    let direct = Check::new(Ok(200), 724);
    assert!(eligible(&timed_out(), Some(&direct), &checks));
    checks["gstatic"] = json!({"status":null, "phase":"tls", "curl_exit":35});
    assert!(!eligible(&timed_out(), Some(&direct), &checks));
}

#[test]
fn http_403_rejected_tunnel_and_unknown_failure_never_authorize_switch() {
    let proxy = timed_out();
    let direct = Check::new(Ok(200), 20);
    for (field, key, value) in [
        ("cloudflare", "status", json!(403)),
        ("github", "phase", json!("unknown")),
        ("gstatic", "tunnel_status", json!(407)),
    ] {
        let mut checks = failed_probes();
        checks[field][key] = value;
        assert!(!eligible(&proxy, Some(&direct), &checks), "{field}: {key}");
    }
    assert!(!eligible(
        &Check::new(Ok(403), 30),
        Some(&direct),
        &failed_probes()
    ));
    assert!(!eligible(
        &Check::new(Err(io::ErrorKind::NotFound.into()), 0),
        Some(&direct),
        &failed_probes()
    ));
}

#[test]
fn round_lock_and_timestamp_survive_handoff_between_monitor_and_usage() {
    let root = std::env::temp_dir().join(format!("wrt-routing-round-{}", std::process::id()));
    std::fs::create_dir_all(root.join("var/run")).unwrap();
    let first = reserve(&root, 200).expect("first observer owns the round");
    assert!(
        reserve(&root, 300).is_none(),
        "concurrent process must not enter"
    );
    drop(first);
    assert!(
        reserve(&root, 289).is_none(),
        "new process must obey remaining cooldown"
    );
    assert!(
        reserve(&root, 290).is_some(),
        "new process may enter after ninety seconds"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn usage_relinquishes_probes_while_wecom_owns_its_process_lock() {
    let root = std::env::temp_dir().join(format!("wrt-routing-handoff-{}", std::process::id()));
    std::fs::create_dir_all(root.join("var/run")).unwrap();
    assert!(wecom_idle(&root));
    let wecom = Lock::exclusive(&root.join("var/run/wrt-proxy-wecom.lock"), true).unwrap();
    assert!(!wecom_idle(&root));
    drop(wecom);
    assert!(wecom_idle(&root));
    std::fs::remove_dir_all(root).unwrap();
}
