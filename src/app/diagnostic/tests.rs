use super::*;

fn report(first: &str, code: &str, proxy: &str) -> String {
    format!(
        "PROXY_CORE={proxy}\n===== 路由器自身连通性 =====\nROUTER_HTTPS=FAIL\n===== 诊断结论 =====\nFIRST_FAILED={first}\nDIAGNOSIS={code}\n"
    )
}

#[test]
fn dns_summary_uses_the_backend_conclusion_and_preserves_the_first_failed_item() {
    let summary = Summary::read(&report("本机 DNS", "DNS_UPSTREAM", "READY"), true);
    assert_eq!(summary.title, "本机和上游 DNS 均失败");
    assert_eq!(summary.first_failed.as_deref(), Some("本机 DNS"));
    assert_eq!(summary.severity, Severity::Failed);
    assert!(summary.hint.contains("上游 DNS"));
}

#[test]
fn stopped_proxy_and_unreadable_controller_have_different_findings() {
    for (state, first, severity) in [
        ("STOPPED", "Mihomo 进程", Severity::Failed),
        ("UNREACHABLE", "代理控制接口", Severity::Warning),
    ] {
        let summary = Summary::read(&report(first, "ROUTER_OK", state), true);
        assert_eq!(summary.severity, severity);
        assert_eq!(summary.first_failed.as_deref(), Some(first));
    }
    let report = format!(
        "DNS_STALE=YES\n{}",
        report("本机 DNS 转发", "ROUTER_OK", "DISABLED")
    );
    assert_eq!(
        Summary::read(&report, true).title,
        "本机 DNS 转发目标未运行"
    );
}

#[test]
fn a_failed_ipv4_probe_does_not_hide_a_successful_https_check() {
    let summary = Summary::read(&report("公网 IPv4", "ROUTER_OK", "DISABLED"), true);
    assert_eq!(summary.title, "HTTPS 通过，探测有异常");
    assert_eq!(summary.first_failed.as_deref(), Some("公网 IPv4"));
    assert_eq!(summary.severity, Severity::Warning);
}

#[test]
fn failed_item_is_read_from_the_summary_section() {
    let text = format!(
        "FIRST_FAILED=IPv4 默认路由\n{}",
        report("路由器 HTTPS", "ROUTER_HTTPS", "READY")
    );
    let summary = Summary::read(&text, true);
    assert_eq!(summary.title, "路由器 HTTPS 未通过");
    assert_eq!(summary.first_failed.as_deref(), Some("路由器 HTTPS"));
}

#[test]
fn incomplete_and_unknown_reports_do_not_claim_network_success() {
    let passed = Summary::read(&report("", "ROUTER_OK", "DISABLED"), true);
    assert_eq!(passed.severity, Severity::Passed);
    assert_eq!(Summary::read("system command failed", false).title, "失败");
    assert_eq!(
        Summary::read("legacy output without a diagnosis code", true).severity,
        Severity::Warning
    );
}

#[test]
fn routing_failures_identify_the_relevant_network_boundary() {
    for (code, first, title, hint) in [
        (
            "NO_DEFAULT_ROUTE",
            "IPv4 默认路由",
            "缺少 IPv4 默认路由",
            "默认网关",
        ),
        ("WAN_GATEWAY", "WAN 网关", "WAN 网关不可达", "上级路由"),
        ("WAN_UPSTREAM", "公网 IPv4", "公网 IPv4 探测未通过", "HTTPS"),
    ] {
        let summary = Summary::read(&report(first, code, "READY"), true);
        assert_eq!(summary.title, title);
        assert_eq!(summary.first_failed.as_deref(), Some(first));
        assert!(summary.hint.contains(hint));
    }
}
