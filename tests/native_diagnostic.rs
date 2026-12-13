mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{Controller, Reply};
use serde_json::json;

struct Router(PathBuf, Controller);

impl Router {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "wrt-proxy-diagnose-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        let controller = {
            let root = path.clone();
            Controller::start("private-label", move |request| {
                if root.join("bad-api").exists() {
                    Reply::Body(500, b"private-label".to_vec())
                } else if request.line() == "GET /proxies" {
                    Reply::ok(r#"{"proxies":{"PROXY":{"type":"Fallback","now":"private-label"}}}"#)
                } else {
                    Reply::status(404)
                }
            })
        };
        for dir in [
            "bin",
            "etc/init.d",
            "etc/mihomo",
            "proc",
            "tmp/resolv.conf.d",
            "var/run/wrt-proxy",
        ] {
            fs::create_dir_all(path.join(dir)).unwrap();
        }
        let router = Self(path, controller);
        router.write("etc/openwrt_release", "DISTRIB_RELEASE='fixture'\n");
        router.write(
            "proc/meminfo",
            "MemTotal: 100000 kB\nMemAvailable: 48000 kB\n",
        );
        router.write("tmp/resolv.conf", "nameserver 127.0.0.1\n");
        router.write(
            "tmp/resolv.conf.d/resolv.conf.auto",
            "nameserver 192.0.2.53\n",
        );
        router.write("tmp/resolv.conf.auto", "nameserver 198.51.100.53\n");
        router.write(
            "etc/mihomo/config.json",
            &json!({
                "external-controller": router.1.address(),
                "secret":"private-label",
                "proxy-providers":{"primary":{"type":"http","url":"https://fixture.invalid/private"}},
                "proxy-groups":[{"name":"PROXY","type":"fallback"}],
                "dns":{"enhanced-mode":"fake-ip"}
            })
            .to_string(),
        );
        router.stub("date", "echo fixture-date");
        router.stub("uptime", "echo fixture-uptime");
        router.stub(
            "pidof",
            r#"
            case "$1" in
                dnsmasq) echo 321;;
                mihomo) test ! -e "$DIAG_ROOT/stopped" && echo 123;;
                *) exit 21;;
            esac
        "#,
        );
        router.stub(
            "ip",
            r#"
            case "$*" in
                '-4 address show') echo 'interface report';;
                '-4 route show') echo 'routing report';;
                '-4 route show default')
                    test ! -e "$DIAG_ROOT/no-gateway" && echo 'default via 192.0.2.1 dev eth0';;
                '-4 rule show') echo 'policy report';;
                '-4 route show table 19651') exit 2;;
                *) exit 22;;
            esac
        "#,
        );
        router.stub(
            "nft",
            "[ \"$*\" = 'list tables' ] && echo 'table inet wrt_proxy'",
        );
        router.stub(
            "uci",
            r#"
            [ "$1" = -q ] && [ "$2" = get ]
            case "$3" in
                'dhcp.@dnsmasq[0].server') echo 127.0.0.1#1054;;
                'dhcp.@dnsmasq[0].noresolv') echo 1;;
                network.wan.proto) echo dhcp;;
                *) exit 1;;
            esac
        "#,
        );
        router.stub(
            "ubus",
            r#"
            [ "$*" = 'call l2tp-ipsec-client status {}' ]
            [ ! -e "$DIAG_ROOT/vpn-unavailable" ]
            printf '\n{ "running": false, "phase": "disconnected" }\n'
        "#,
        );
        router.stub(
            "ping",
            r#"
            [ "$1 $2 $3 $4" = '-c 2 -W 2' ]
            case "$5" in 192.0.2.1|223.5.5.5) ;; *) exit 23;; esac
        "#,
        );
        router.stub(
            "nslookup",
            r#"
            [ "$1" = www.baidu.com ]
            case "$2" in
                127.0.0.1) [ ! -e "$DIAG_ROOT/bad-dns" ];;
                223.5.5.5) ;; *) exit 24;;
            esac
        "#,
        );
        router.stub(
            "curl",
            &r#"
            case "$*" in
                *'https://www.baidu.com/')
                    [ "$1 $2 $3 $4 $5" = '-q -4 -sS -m 12' ]
                    if [ -e "$DIAG_ROOT/bad-https" ]; then
                        echo HTTP=000
                        exit 6
                    fi
                    echo HTTP=200;;
                *'http://@controller@/'*) exec '@curl@' "$@";;
                *) exit 25;;
            esac
        "#
            .replace("@controller@", &router.1.address())
            .replace("@curl@", common::system_curl().to_str().unwrap()),
        );
        router
    }

    fn write(&self, path: &str, text: &str) {
        fs::write(self.0.join(path), text).unwrap();
    }

    fn stub(&self, tool: &str, body: &str) {
        let path = self.0.join("bin").join(tool);
        fs::write(
            &path,
            format!("#!/bin/sh\nset -eu\nprintf '%s %s\\n' '{tool}' \"$*\" >> \"$DIAG_ROOT/calls\"\n{body}\n"),
        )
        .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
            .arg("--router-root")
            .arg(&self.0)
            .args(args)
            .env("DIAG_ROOT", &self.0)
            .env("PATH", self.0.join("bin"))
            .output()
            .unwrap()
    }

    fn success(&self, args: &[&str]) -> String {
        let result = self.run(args);
        assert!(result.status.success(), "{result:?}");
        assert!(result.stderr.is_empty(), "{result:?}");
        let report = String::from_utf8(result.stdout).unwrap();
        assert!(!report.contains("private-label"));
        assert!(!report.contains("https://fixture.invalid/private"));
        report
    }

    /// Asserts that every controller request was an authorized read of the groups.
    fn assert_controller_reads(&self) {
        let requests = self.1.requests();
        assert!(!requests.is_empty());
        assert!(
            requests
                .iter()
                .all(|request| request.line() == "GET /proxies"
                    && request.authorization.as_deref() == Some("Bearer private-label")),
            "{requests:?}"
        );
    }
}

impl Drop for Router {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn status_preserves_fields_and_redacts_proxy_identity() {
    let router = Router::new();
    let missing = router.success(&["status"]);
    assert!(missing.contains("MemAvailable: 48000 kB\nVPN=not_installed\n"));
    assert!(!missing.contains("\"phase\""));
    router.write("etc/init.d/l2tp-ipsec-client", "");
    let disabled = router.success(&["status"]);
    assert!(
        disabled
            .starts_with("TRANSPARENT_PROXY=disabled\nMIHOMO_PID=123\nMemAvailable: 48000 kB\n")
    );
    assert!(disabled.contains("{ \"running\": false, \"phase\": \"disconnected\" }"));
    assert!(disabled.contains("SUBSCRIPTION=primary TYPE=http"));
    assert!(disabled.contains("GROUP=PROXY CURRENT_NODE=[已隐藏]"));
    assert_eq!(router.success(&[]), disabled);
    router.write("var/run/wrt-proxy/active", "");
    router.write("stopped", "");
    assert!(
        router
            .success(&["status"])
            .contains("CURRENT_NODE=代理未运行")
    );
    fs::remove_file(router.0.join("stopped")).unwrap();
    router.write("bad-api", "");
    let active = router.success(&["status"]);
    assert!(active.starts_with("TRANSPARENT_PROXY=active\n"));
    assert!(active.contains("CURRENT_NODE=控制 API 读取失败"));
    router.write("etc/mihomo/config.json", "{}");
    assert!(
        router
            .success(&["status"])
            .contains("CURRENT_NODE=未配置控制 API")
    );
    router.write("etc/mihomo/config.json", "malformed private-label");
    assert!(
        router
            .success(&["status"])
            .contains("VPN_CONFIG=无法读取脱敏配置")
    );
    router.write("vpn-unavailable", "");
    assert!(!router.run(&["status"]).status.success());
    router.write("proc/meminfo", "MemTotal: 100000 kB\n");
    assert!(!router.run(&["status"]).status.success());
    fs::remove_file(router.0.join("proc/meminfo")).unwrap();
    assert!(!router.run(&["status"]).status.success());
    assert!(!router.run(&["unknown"]).status.success());
    router.assert_controller_reads();
}

#[test]
fn diagnose_reports_interfaces_resolvers_and_specific_fault_boundaries() {
    let router = Router::new();
    let report = router.success(&["diagnose"]);
    for expected in [
        "DISTRIB_RELEASE='fixture'",
        "interface report",
        "routing report",
        "policy report",
        "table inet wrt_proxy",
        "network.wan.proto=dhcp",
        "dhcp.@dnsmasq[0].server=127.0.0.1#1054",
        "-- /tmp/resolv.conf --\nnameserver 127.0.0.1",
        "/tmp/resolv.conf.d/resolv.conf.auto\nnameserver 192.0.2.53",
        "/tmp/resolv.conf.auto\nnameserver 198.51.100.53",
        "MIHOMO_PID=123",
        "DNS_STALE=NO",
        "PROXY_CORE=DISABLED",
        "WAN_DEFAULT_GATEWAY=192.0.2.1",
        "HTTP=200\nROUTER_HTTPS=PASS",
        "DIAGNOSIS=ROUTER_OK",
    ] {
        assert!(report.contains(expected), "{expected}\n{report}");
    }
    assert!(!report.contains("FIRST_FAILED="));
    router.write("var/run/wrt-proxy/active", "");
    let ready = router.success(&["diagnose"]);
    assert!(ready.contains("PROXY_CORE=READY"));
    router.write("bad-api", "");
    let unavailable = router.success(&["diagnose"]);
    assert!(unavailable.contains("PROXY_CORE=UNREACHABLE"));
    assert!(unavailable.contains("FIRST_FAILED=代理控制接口"));
    fs::remove_file(router.0.join("bad-api")).unwrap();

    router.write("stopped", "");
    let stopped = router.success(&["diagnose"]);
    assert!(stopped.contains("PROXY_CORE=STOPPED"));
    assert!(stopped.contains("FIRST_FAILED=Mihomo 进程"));
    fs::remove_file(router.0.join("var/run/wrt-proxy/active")).unwrap();
    router.write("bad-dns", "");
    let stale = router.success(&["diagnose"]);
    assert!(stale.contains("DNS_STALE=YES"));
    assert!(stale.contains("DIAGNOSIS=LOCAL_DNS"));
    assert!(stale.contains("FIRST_FAILED=本机 DNS 转发"));

    fs::remove_file(router.0.join("bad-dns")).unwrap();
    fs::remove_file(router.0.join("stopped")).unwrap();
    router.write("no-gateway", "");
    router.write("bad-https", "");
    let no_route = router.success(&["diagnose"]);
    assert!(no_route.contains("FAIL: 没有 IPv4 默认路由"));
    assert!(no_route.contains("HTTP=000\nROUTER_HTTPS=FAIL"));
    assert!(no_route.contains("DIAGNOSIS=NO_DEFAULT_ROUTE"));
    assert!(no_route.contains("FIRST_FAILED=IPv4 默认路由"));

    let calls = fs::read_to_string(router.0.join("calls")).unwrap();
    assert!(calls.contains("ping -c 2 -W 2 192.0.2.1\n"));
    assert!(calls.contains("nslookup www.baidu.com 223.5.5.5\n"));
    assert!(calls.contains("curl -q -4 -sS -m 12"));
    assert!(!calls.contains("ubus "));
    assert!(!calls.contains("private-label"));
    router.assert_controller_reads();
}
