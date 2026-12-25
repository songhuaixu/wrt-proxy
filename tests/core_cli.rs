mod common;

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{Controller, Reply, Request};
use serde_json::{Value, json};

fn core(args: &[&str], input: Option<&str>) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
        .arg("--core")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Some(input) = input {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    }
    child.wait_with_output().unwrap()
}

fn stdout(result: Output) -> String {
    assert!(result.status.success(), "{result:?}");
    String::from_utf8(result.stdout).unwrap()
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let directory = std::env::temp_dir().join(format!(
            "wrt-proxy-native-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory).unwrap();
        Self(directory)
    }

    fn write(&self, name: &str, value: &str) -> String {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, value).unwrap();
        path.into_os_string().into_string().unwrap()
    }

    fn executable(&self, name: &str, body: &str) {
        let path = self.write(name, &format!("#!/bin/sh\n{body}\n"));
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn lifecycle_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write("etc/config/dhcp", "saved dhcp config\n");
    fixture.write(
        "etc/mihomo/china4.nft",
        "define CHINA4 = { 192.0.2.0/24 }\n",
    );
    fixture.write(
        "etc/mihomo/config.json",
        r#"{"listeners":[{"listen":"127.0.0.1"}]}"#,
    );
    fixture.write("var/run/.test", "");
    fixture.write("tmp/.test", "");
    fixture.write("dns", "192.0.2.53\n");
    fixture.executable("bin/ubus", r#"
      case "$*" in
        'call network.interface.lan status') echo '{"l3_device":"br-lan","ipv4-address":[{"address":"192.168.1.1","mask":24}]}' ;;
        'call network.interface.wan status') echo '{"l3_device":"eth0","ipv4-address":[{"address":"192.168.0.19","mask":24}]}' ;;
        *) exit 9 ;;
      esac
    "#);
    fixture.executable(
        "bin/nft",
        r#"
      case "$*" in
        'list table inet wrt_proxy') test -f "$QA_ROOT/nft" ;;
        'list tables')
          test "$QA_CASE" != stop-nft-unverified || exit 3
          if [ -f "$QA_ROOT/nft" ]; then echo 'table inet wrt_proxy'; fi ;;
        '-c -f -') /bin/cat > "$QA_ROOT/checked-rules" ;;
        '-c -f '*) test -s "$3" ;;
        '-f '*)
          test -s "$2" && : > "$QA_ROOT/nft"
          test "$QA_CASE" != partial-nft ;;
        'delete table inet wrt_proxy')
          case "$QA_CASE" in stop-nft|stop-nft-unverified) exit 3;; esac
          test -f "$QA_ROOT/nft" && /bin/rm "$QA_ROOT/nft" ;;
        *) exit 9 ;;
      esac
    "#,
    );
    fixture.executable("bin/ip", r#"
      case "$*" in
        '-4 rule show') if [ -f "$QA_ROOT/rule" ]; then echo '10090: custom'; fi ;;
        '-4 route show table 19651')
          if [ -f "$QA_ROOT/route" ]; then echo 'local default dev lo'; else
            echo 'Error: ipv4: FIB table does not exist.' >&2
            exit 2
          fi ;;
        '-4 rule add priority 10090 fwmark 0x40000000/0x40000000 lookup 19651') : > "$QA_ROOT/rule" ;;
        '-4 rule del priority 10090 fwmark 0x40000000/0x40000000 lookup 19651')
          test "$QA_CASE" != stop-rule || exit 3
          test -f "$QA_ROOT/rule" && /bin/rm "$QA_ROOT/rule" ;;
        '-4 route add local default dev lo table 19651') : > "$QA_ROOT/route" ;;
        '-4 route del local default dev lo table 19651')
          test "$QA_CASE" != stop-route || exit 3
          test -f "$QA_ROOT/route" && /bin/rm "$QA_ROOT/route" ;;
        *) exit 9 ;;
      esac
    "#);
    fixture.executable(
        "bin/uci",
        r#"
      case "$*" in
        'changes dhcp') if [ "$QA_CASE" = pending-dhcp ]; then echo edit; fi ;;
        '-q get dhcp.@dnsmasq[0].server') /bin/cat "$QA_ROOT/dns" ;;
        '-q delete dhcp.@dnsmasq[0].server') /bin/rm -f "$QA_ROOT/dns" ;;
        '-c '*'-q get dhcp.@dnsmasq[0].server')
          case "$(/bin/cat "$2/dhcp")" in
            *'127.0.0.1#1054'*) echo '127.0.0.1#1054' ;;
            *) echo 192.0.2.53 ;;
          esac ;;
        '-c '*'-q get dhcp.@dnsmasq[0].noresolv')
          case "$(/bin/cat "$2/dhcp")" in
            *'noresolv 1'*) echo 1 ;;
            *) echo 0 ;;
          esac ;;
        '-q delete dhcp.@dnsmasq[0].noresolv') /bin/rm -f "$QA_ROOT/noresolv" ;;
        'add_list dhcp.@dnsmasq[0].server='*) printf '%s\n' "${2#*=}" >> "$QA_ROOT/dns" ;;
        'set dhcp.@dnsmasq[0].noresolv='*)
          if [ "$QA_CASE" = dns-pending ]; then exit 3; fi
          printf '%s\n' "${2#*=}" > "$QA_ROOT/noresolv" ;;
        '-q revert dhcp.@dnsmasq[0].server') echo 192.0.2.53 > "$QA_ROOT/dns" ;;
        '-q revert dhcp.@dnsmasq[0].noresolv'|'commit dhcp') ;;
        *) exit 9 ;;
      esac
    "#,
    );
    fixture.executable(
        "bin/netstat",
        r#"echo 'tcp 0 0 127.0.0.1:7890 0.0.0.0:* LISTEN'"#,
    );
    fixture.executable(
        "bin/curl",
        r#"
      if [ "$QA_CASE" = health ]; then echo 503
      elif [ "$QA_CASE" = warmup ] && [ ! -e "$QA_ROOT/warm" ]; then
        : > "$QA_ROOT/warm"; echo 000; exit 28
      else echo 204; fi
    "#,
    );
    fixture.executable(
        "etc/init.d/mihomo-lite",
        r#"
      case "$1" in
        restart) echo restart >> "$QA_ROOT/service-calls"; : > "$QA_ROOT/running" ;;
        stop)
          test "$QA_CASE" != stop-failure || exit 3
          echo stop >> "$QA_ROOT/service-calls"; /bin/rm -f "$QA_ROOT/running" ;;
        *) exit 9 ;;
      esac
    "#,
    );
    fixture.executable(
        "etc/init.d/dnsmasq",
        r#"
      test "$1" = restart || exit 9
      if [ "$QA_CASE" = stop-dns ] ||
         { [ "$QA_CASE" = dns-restart ] && [ ! -e "$QA_ROOT/dns-failed" ]; }; then
        : > "$QA_ROOT/dns-failed"
        exit 3
      fi
    "#,
    );
    fixture
}

#[test]
fn native_check_and_render_check_only_inspect_configuration() {
    let fixture = lifecycle_fixture();
    let call = |action| {
        Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
            .arg("--router-root")
            .arg(&fixture.0)
            .arg(action)
            .env("PATH", fixture.0.join("bin"))
            .env("QA_ROOT", &fixture.0)
            .output()
            .unwrap()
    };
    assert!(stdout(call("check")).contains("LAN=br-lan/192.168.1.1"));
    stdout(call("render-check"));
    let rules = fs::read_to_string(fixture.0.join("checked-rules")).unwrap();
    assert!(rules.contains("table inet wrt_proxy") && rules.contains("192.0.2.0/24"));
    assert!(!fixture.0.join("var/run/wrt-proxy").exists());
    assert!(!fixture.0.join("running").exists());
    fs::remove_file(fixture.0.join("etc/mihomo/china4.nft")).unwrap();
    assert!(!call("render-check").status.success());
}

fn network_cli(fixture: &Fixture, action: &str, case: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
        .args(["--core", "router-network"])
        .arg(&fixture.0)
        .arg(action)
        .env("PATH", fixture.0.join("bin"))
        .env("QA_ROOT", &fixture.0)
        .env("QA_CASE", case)
        .output()
        .unwrap()
}

#[test]
fn router_start_and_stop_preserve_ownership_and_restore_dns() {
    let fixture = lifecycle_fixture();
    let read = |name| fs::read_to_string(fixture.0.join(name)).unwrap();
    let exists = |name| fixture.0.join(name).exists();
    assert!(stdout(network_cli(&fixture, "start", "ok")).contains("分流已启用"));
    assert!(exists("var/run/wrt-proxy/active"));
    assert!(read("var/run/wrt-proxy/config.json").contains("192.168.1.1"));
    assert!(read("var/run/wrt-proxy/rules.nft").contains("br-lan"));
    assert_eq!(read("dns"), "127.0.0.1#1054\n");
    assert_eq!(read("noresolv"), "1\n");
    assert!(exists("route") && exists("rule") && exists("nft"));
    assert_eq!(read(DURABLE_DNS), "saved dhcp config\n");
    assert_eq!(mode(&fixture.0.join(DURABLE_DNS)), 0o600);
    assert!(stdout(network_cli(&fixture, "start", "ok")).contains("分流已启用"));
    assert_eq!(read("service-calls"), "restart\n");
    stdout(network_cli(&fixture, "stop", "ok"));
    assert_eq!(read("dns"), "192.0.2.53\n");
    assert_eq!(read("noresolv"), "0\n");
    assert!(!exists("route") && !exists("rule") && !exists("nft"));
    assert!(!exists(DURABLE_DNS));
    assert!(!exists("var/run/wrt-proxy") && !exists("running"));
    assert_eq!(read("etc/config/dhcp"), "saved dhcp config\n");
    stdout(network_cli(&fixture, "stop", "ok"));
}

/// The copy of /etc/config/dhcp that outlives a reboot.
const DURABLE_DNS: &str = "etc/wrt-proxy-dns.before";

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// Clears what a reboot clears: the tmpfs state and everything the kernel held.
fn reboot(fixture: &Fixture) {
    fs::remove_dir_all(fixture.0.join("var/run/wrt-proxy")).unwrap();
    for name in ["nft", "rule", "route", "running", "service-calls"] {
        let _ = fs::remove_file(fixture.0.join(name));
    }
}

#[test]
fn router_stop_after_a_reboot_restores_dns_from_the_durable_backup() {
    let fixture = lifecycle_fixture();
    let read = |name| fs::read_to_string(fixture.0.join(name)).unwrap();
    stdout(network_cli(&fixture, "start", "ok"));
    reboot(&fixture);

    stdout(network_cli(&fixture, "stop", "ok"));

    assert_eq!(read("dns"), "192.0.2.53\n");
    assert_eq!(read("noresolv"), "0\n");
    assert_eq!(read("service-calls"), "stop\n");
    assert!(!fixture.0.join(DURABLE_DNS).exists());
    assert!(!fixture.0.join("var/run/wrt-proxy").exists());
    assert!(!fixture.0.join("var/run/wrt-proxy-recovery").exists());
    stdout(network_cli(&fixture, "stop", "ok"));
    assert_eq!(read("dns"), "192.0.2.53\n");
}

#[test]
fn router_stop_never_restores_mihomo_as_the_original_upstream() {
    let fixture = lifecycle_fixture();
    stdout(network_cli(&fixture, "start", "ok"));
    reboot(&fixture);
    // An older release, started again after a reboot, backed up dnsmasq already pointed at
    // Mihomo.
    fixture.write(DURABLE_DNS, "server 127.0.0.1#1054\nnoresolv 1\n");

    stdout(network_cli(&fixture, "stop", "ok"));

    assert!(!fixture.0.join("dns").exists());
    assert!(!fixture.0.join("noresolv").exists());
    assert!(!fixture.0.join(DURABLE_DNS).exists());
}

#[test]
fn router_stop_after_a_reboot_keeps_dns_someone_else_changed() {
    let fixture = lifecycle_fixture();
    stdout(network_cli(&fixture, "start", "ok"));
    reboot(&fixture);
    fixture.write("dns", "198.51.100.53\n");

    let result = network_cli(&fixture, "stop", "ok");

    let warning = String::from_utf8_lossy(&result.stderr).into_owned();
    assert!(
        warning.contains("DNS 上游已被其他操作改动，保留其设置。"),
        "{warning}"
    );
    stdout(result);
    assert_eq!(
        fs::read_to_string(fixture.0.join("dns")).unwrap(),
        "198.51.100.53\n"
    );
    assert!(!fixture.0.join(DURABLE_DNS).exists());
}

#[test]
fn router_stop_after_a_reboot_retries_a_dnsmasq_restart_that_failed() {
    let fixture = lifecycle_fixture();
    stdout(network_cli(&fixture, "start", "ok"));
    reboot(&fixture);

    assert!(!network_cli(&fixture, "stop", "stop-dns").status.success());
    assert!(fixture.0.join(DURABLE_DNS).exists());
    stdout(network_cli(&fixture, "stop", "ok"));

    assert_eq!(
        fs::read_to_string(fixture.0.join("dns")).unwrap(),
        "192.0.2.53\n"
    );
    assert!(!fixture.0.join(DURABLE_DNS).exists());
    assert!(!fixture.0.join("var/run/wrt-proxy-recovery").exists());
}

#[test]
fn router_start_after_a_power_cut_keeps_the_backup_from_before_the_cut() {
    let fixture = lifecycle_fixture();
    stdout(network_cli(&fixture, "start", "ok"));
    reboot(&fixture);
    // uci commit wrote Mihomo's address into flash before the power cut.
    fixture.write("etc/config/dhcp", "server 127.0.0.1#1054\n");

    stdout(network_cli(&fixture, "start", "ok"));

    assert_eq!(
        fs::read_to_string(fixture.0.join(DURABLE_DNS)).unwrap(),
        "saved dhcp config\n"
    );
    stdout(network_cli(&fixture, "stop", "ok"));
    assert_eq!(
        fs::read_to_string(fixture.0.join("dns")).unwrap(),
        "192.0.2.53\n"
    );
    assert!(!fixture.0.join(DURABLE_DNS).exists());
}

#[test]
fn router_start_keeps_a_boot_script_disabled_before_the_upgrade_off() {
    let fixture = lifecycle_fixture();
    let boot_script = |enabled: bool| {
        fixture.executable(
            "etc/init.d/wrt-proxy",
            r#"
      # Reads /etc/wrt-proxy-autostart-off at boot, as the released script does.
      case "$1" in
        enable) : > "$QA_ROOT/rc-enabled" ;;
        enabled) test -f "$QA_ROOT/rc-enabled" ;;
        *) exit 9 ;;
      esac
    "#,
        );
        if enabled {
            fixture.write("rc-enabled", "");
        }
    };
    let flag = fixture.0.join("etc/wrt-proxy-autostart-off");

    boot_script(false);
    stdout(network_cli(&fixture, "start", "ok"));
    assert!(flag.exists() && fixture.0.join("rc-enabled").exists());
    stdout(network_cli(&fixture, "stop", "ok"));

    fs::remove_file(&flag).unwrap();
    boot_script(true);
    stdout(network_cli(&fixture, "start", "ok"));
    assert!(!flag.exists());
}

#[test]
fn router_start_updates_the_first_boot_script_and_nothing_else() {
    const CURRENT: &str = include_str!("../src/core/wrt-proxy.init");
    const FIRST: &str = include_str!("../src/core/wrt-proxy.v1.init");
    let fixture = lifecycle_fixture();
    let script = fixture.0.join("etc/init.d/wrt-proxy");
    let install = |text: &str| {
        fs::write(&script, text).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    };
    let start = || {
        assert!(
            !network_cli(&fixture, "start", "pending-dhcp")
                .status
                .success()
        )
    };
    assert_ne!(CURRENT, FIRST);

    install(FIRST);
    start();
    assert_eq!(fs::read_to_string(&script).unwrap(), CURRENT);
    assert_eq!(mode(&script), 0o755);

    let hand_edited = FIRST.replace("seq 1 12", "seq 1 20");
    install(&hand_edited);
    start();
    assert_eq!(fs::read_to_string(&script).unwrap(), hand_edited);
}

#[test]
fn router_start_updates_a_service_script_this_tool_installed_and_nothing_else() {
    use std::os::unix::fs::MetadataExt;

    const CURRENT: &str = include_str!("../src/core/setup/mihomo-lite.init");
    const FIRST: &str = include_str!("../src/core/setup/mihomo-lite.v1.init");
    let fixture = lifecycle_fixture();
    let service = fixture.0.join("etc/init.d/mihomo-lite");
    let install = |text: &str| {
        fs::write(&service, text).unwrap();
        fs::set_permissions(&service, fs::Permissions::from_mode(0o700)).unwrap();
    };
    let start = || {
        assert!(
            !network_cli(&fixture, "start", "pending-dhcp")
                .status
                .success()
        )
    };

    install(FIRST);
    start();
    let written = fs::read_to_string(&service).unwrap();
    assert_eq!(written, CURRENT);
    assert!(CURRENT.contains("/usr/sbin/wrt-proxy usage run"));
    // procd gives up after <retry> quick crashes unless retry is 0. Mihomo keeps its cap, the
    // usage sampler is restarted however often it exits.
    assert_eq!(instance_respawn(&written, "/usr/bin/mihomo"), "3600 5 3");
    assert_eq!(
        instance_respawn(&written, "wrt-proxy usage run"),
        "3600 5 0"
    );
    assert_eq!(fs::metadata(&service).unwrap().mode() & 0o777, 0o755);
    let written = fs::metadata(&service).unwrap().ino();
    start();
    assert_eq!(fs::metadata(&service).unwrap().ino(), written);

    let older_managed = CURRENT.replace("usage run", "usage run --old");
    install(&older_managed);
    start();
    assert_eq!(fs::read_to_string(&service).unwrap(), CURRENT);

    // The last asus-proxy release's script once the installer has swapped in the new name.
    let renamed_by_installer = CURRENT.replace(
        "usage run\n procd_set_param respawn 3600 5 0",
        "usage run\n procd_set_param respawn 3600 5 3",
    );
    assert_ne!(renamed_by_installer, CURRENT);
    install(&renamed_by_installer);
    start();
    assert_eq!(fs::read_to_string(&service).unwrap(), CURRENT);

    // Before the installer renames it, the old-name script counts as hand-written.
    let old_name = renamed_by_installer.replace("wrt-proxy", "asus-proxy");
    install(&old_name);
    start();
    assert_eq!(fs::read_to_string(&service).unwrap(), old_name);

    // The installer points a script without the marker at the new runtime config.
    let renamed = |text: &str| {
        text.replace(
            "/var/run/asus-proxy/config.json",
            "/var/run/wrt-proxy/config.json",
        )
    };
    install(&renamed(FIRST));
    start();
    assert_eq!(fs::read_to_string(&service).unwrap(), CURRENT);

    let hand_written = FIRST.replace("GOGC=50", "GOGC=80");
    for script in [hand_written.clone(), renamed(&hand_written)] {
        install(&script);
        start();
        assert_eq!(fs::read_to_string(&service).unwrap(), script);
    }

    fs::remove_file(&service).unwrap();
    fs::create_dir(&service).unwrap();
    let result = network_cli(&fixture, "start", "pending-dhcp");
    let error = String::from_utf8(result.stderr).unwrap();
    assert!(error.contains("无法更新 Mihomo 服务脚本"), "{error}");
    assert!(error.contains("DHCP 存在未提交设置"), "{error}");
}

/// The `respawn` parameters of the procd instance whose command contains `command`.
fn instance_respawn<'a>(script: &'a str, command: &str) -> &'a str {
    let instance = script
        .split("procd_open_instance")
        .find(|instance| instance.contains(command))
        .unwrap();
    instance
        .lines()
        .find_map(|line| line.trim().strip_prefix("procd_set_param respawn "))
        .unwrap()
}

#[test]
fn router_start_rolls_back_failures_and_preserves_external_state() {
    for case in [
        "pending-dhcp",
        "health",
        "partial-nft",
        "dns-pending",
        "dns-restart",
    ] {
        let fixture = lifecycle_fixture();
        let result = network_cli(&fixture, "start", case);
        assert!(!result.status.success(), "{case}: {result:?}");
        for path in [
            "var/run/wrt-proxy",
            "running",
            "route",
            "rule",
            "nft",
            DURABLE_DNS,
        ] {
            assert!(!fixture.0.join(path).exists(), "{case}: {path}");
        }
        assert_eq!(
            fs::read_to_string(fixture.0.join("dns")).unwrap(),
            "192.0.2.53\n"
        );
    }
    let fixture = lifecycle_fixture();
    fixture.write("nft", "external\n");
    assert!(!network_cli(&fixture, "start", "ok").status.success());
    assert_eq!(
        fs::read_to_string(fixture.0.join("nft")).unwrap(),
        "external\n"
    );
    fs::remove_file(fixture.0.join("nft")).unwrap();
    stdout(network_cli(&fixture, "start", "ok"));
    fixture.write("dns", "198.51.100.53\n");
    stdout(network_cli(&fixture, "stop", "ok"));
    assert_eq!(
        fs::read_to_string(fixture.0.join("dns")).unwrap(),
        "198.51.100.53\n"
    );
}

#[test]
fn router_start_waits_while_an_auto_group_is_still_on_its_untested_first_node() {
    let fixture = lifecycle_fixture();

    let started = stdout(network_cli(&fixture, "start", "warmup"));

    assert!(started.contains("IPv4 LAN 分流已启用"), "{started}");
    assert!(fixture.0.join("route").exists() && fixture.0.join("rule").exists());
}

#[test]
fn router_stop_retries_incomplete_cleanup_without_marking_proxy_active() {
    for case in [
        "stop-nft",
        "stop-nft-unverified",
        "stop-rule",
        "stop-route",
        "stop-failure",
        "stop-dns",
    ] {
        let fixture = lifecycle_fixture();
        stdout(network_cli(&fixture, "start", "ok"));
        let result = network_cli(&fixture, "stop", case);
        assert!(!result.status.success(), "{case}: {result:?}");
        assert!(!fixture.0.join("var/run/wrt-proxy/active").exists());
        assert!(fixture.0.join("var/run/wrt-proxy/owned").exists());
        assert!(fixture.0.join("running").exists());
        assert!(!network_cli(&fixture, "start", "ok").status.success());
        stdout(network_cli(&fixture, "stop", "ok"));
        for path in ["nft", "rule", "route", "running"] {
            assert!(!fixture.0.join(path).exists(), "{case}: {path}");
        }
        assert!(!fixture.0.join("var/run/wrt-proxy").exists());
        assert_eq!(
            fs::read_to_string(fixture.0.join("dns")).unwrap(),
            "192.0.2.53\n"
        );
    }
}

#[test]
fn failed_preflight_does_not_publish_runtime_files_and_stop_clears_old_residue() {
    let fixture = lifecycle_fixture();
    fixture.write("etc/mihomo/config.json", r#"{"listeners":[]}"#);
    let result = network_cli(&fixture, "start", "ok");
    assert!(!result.status.success());
    for name in ["config.json", "rules.nft", "owned", "active"] {
        assert!(
            !fixture.0.join("var/run/wrt-proxy").join(name).exists(),
            "{name}"
        );
    }
    assert!(!fixture.0.join("service-calls").exists());

    fixture.write("var/run/wrt-proxy/config.json", "");
    stdout(network_cli(&fixture, "stop", "ok"));
    assert!(!fixture.0.join("var/run/wrt-proxy/config.json").exists());
    fixture.write(
        "etc/mihomo/config.json",
        r#"{"listeners":[{"listen":"127.0.0.1"}]}"#,
    );
    stdout(network_cli(&fixture, "start", "ok"));
    assert!(fixture.0.join("var/run/wrt-proxy/active").exists());
}

#[test]
fn runtime_uses_only_groups_from_the_ready_subscription_cache() {
    let fixture = lifecycle_fixture();
    let source = fixture.write(
        "etc/mihomo/config.json",
        r#"{"listeners":[{"listen":"127.0.0.1"}],"rules":["MATCH,PROXY"],
            "proxy-groups":[{"name":"PROXY","type":"fallback","use":["primary"]}]}"#,
    );
    fixture.write(
        "etc/mihomo/providers/primary.yaml",
        "proxy-groups: [{name: '香港 [01]', type: select, proxies: [Hong Kong]}]\nrules: [MATCH,DIRECT]\n",
    );
    let render = || {
        serde_json::from_str::<serde_json::Value>(&stdout(core(
            &["network-runtime", &source, "192.168.1.1"],
            None,
        )))
        .unwrap()
    };
    let ready = render();
    assert_eq!(ready["rules"], serde_json::json!(["MATCH,PROXY"]));
    assert_eq!(ready["proxy-groups"][1]["name"], "香港 [01]");
    assert_eq!(
        ready["proxy-groups"][1]["use"],
        serde_json::json!(["primary"])
    );
    fixture.write("etc/mihomo/subscriptions/active", "alternate pending\n");
    assert_eq!(render()["proxy-groups"].as_array().unwrap().len(), 1);
}

#[test]
fn network_core_validates_and_renders_without_a_pty() {
    let fixture = Fixture::new();
    let china = fixture.write("china4.nft", "define CHINA4 = { 192.0.2.0/24 }\n");
    let rules = stdout(core(&["network-rules", &china, "br-lan", "eth0"], None));
    assert!(rules.starts_with("define CHINA4 = { 192.0.2.0/24 }\n"));
    assert!(rules.contains("iifname != \"br-lan\" return"));
    assert!(rules.contains("iifname \"br-lan\" oifname \"eth0\""));

    let config = fixture.write(
        "listeners.json",
        r#"{"listeners":[{"listen":"127.0.0.1"}]}"#,
    );
    let json = stdout(core(&["network-runtime", &config, "192.168.1.1"], None));
    assert!(json.contains("192.168.1.1"));

    let result = core(
        &[
            "network-check",
            "br-lan",
            "eth0",
            "192.168.1.1",
            "24",
            "192.168.7.1",
            "16",
        ],
        None,
    );
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("网段重叠"));
}

#[test]
fn subscription_core_preserves_config_and_accepts_the_address_on_stdin() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "provider.json",
        r#"{
        "proxy-providers":{"primary":{"type":"http","path":"providers/primary.yaml",
        "url":"https://old.example/sub","filter":"HK","header":{"Other":["preserved"]}}}
    }"#,
    );
    assert!(stdout(core(&["subscription-check", &config], None)).is_empty());
    let filters = stdout(core(&["subscription-filters", &config], None));
    assert!(filters.contains("HK"));
    let rendered = stdout(core(
        &["subscription-render", &config, "", "Clash"],
        Some("https://new.example/sub"),
    ));
    let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
    let provider = &value["proxy-providers"]["primary"];
    assert_eq!(provider["url"], "https://new.example/sub");
    assert_eq!(provider["header"]["Other"][0], "preserved");
    assert_eq!(provider["header"]["User-Agent"][0], "Clash");
    assert_eq!(
        stdout(core(&["subscription-plan", "use", "1", "0", "1"], None)).trim(),
        "rewrite ready 1 1 1 reuse 0"
    );
}

#[test]
fn overview_reports_independent_services_and_validates_saved_state() {
    let fixture = Fixture::new();
    let active = fixture.write("active", "");
    let profile = fixture.write("profile", "备用_2 pending\n");
    let meminfo = fixture.write("meminfo", "MemTotal: 256000 kB\nMemAvailable: 16384 kB\n");
    fixture.executable("pidof", r#"[ "$1" = mihomo ] && [ "$MOCK_MIHOMO" = up ]"#);
    fixture.executable(
        "ubus",
        r#"
        [ "$*" = 'call l2tp-ipsec-client status {}' ] || exit 2
        [ "$MOCK_VPN" != unavailable ] || exit 1
        printf '%s\n' "$MOCK_VPN"
        "#,
    );
    let query = |mihomo: &str, vpn: &str| {
        Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
            .args(["--core", "overview", &active, &profile, &meminfo])
            .env("PATH", &fixture.0)
            .env("MOCK_MIHOMO", mihomo)
            .env("MOCK_VPN", vpn)
            .output()
            .unwrap()
    };
    for (process, status, mihomo, vpn) in [
        ("up", r#"{"running":true}"#, true, Some(true)),
        ("up", r#"{"running":false}"#, true, Some(false)),
        ("down", r#"{"running":true}"#, false, Some(true)),
        ("up", "unavailable", true, None),
        ("up", "invalid JSON", true, None),
    ] {
        let result: serde_json::Value =
            serde_json::from_str(&stdout(query(process, status))).unwrap();
        assert_eq!(
            result,
            serde_json::json!({"active": true, "mihomo": mihomo, "vpn": vpn,
                "subscription": "备用_2", "available_kib": 16384})
        );
    }
    for invalid in [
        "malformed ready\"\n",
        "\"secret\" ready\n",
        "primary ready",
        "",
    ] {
        fs::write(&profile, invalid).unwrap();
        let result = query("up", "unavailable");
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&result.stderr).contains("secret"));
    }
    fs::remove_file(&active).unwrap();
    fs::remove_file(&profile).unwrap();
    fs::write(&meminfo, "MemAvailable: +42 kB\n").unwrap();
    let result: serde_json::Value = serde_json::from_str(&stdout(query("down", "{}"))).unwrap();
    assert_eq!(
        result,
        serde_json::json!({"active": false, "mihomo": false, "vpn": null,
            "subscription": "primary", "available_kib": null})
    );
}

#[test]
fn dashboard_reads_local_status_and_live_selection_independently() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    fixture.executable("bin/pidof", r#"[ "$1" = mihomo ]"#);
    fixture.executable("bin/ubus", r#": > "$QA_ROOT/unexpected-ubus"; exit 1"#);
    fixture.write("var/run/wrt-proxy/active", "");
    fixture.write("proc/meminfo", "MemAvailable: 32768 kB\n");
    fixture.write("etc/mihomo/subscriptions/active", "invalid status record\n");
    let query = |request: &str| {
        Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
            .arg("--router-root")
            .arg(root)
            .args(["tui-api", "v1", request])
            .env("PATH", root.join("bin"))
            .env("QA_ROOT", root)
            .output()
            .unwrap()
    };
    let json =
        |request| serde_json::from_str::<serde_json::Value>(&stdout(query(request))).unwrap();

    assert_eq!(
        json("dashboard"),
        serde_json::json!({"active": true, "mihomo": true, "available_kib": 32768,
            "vpn": null, "subscription": ""})
    );
    assert_eq!(json("vpn-status")["phase"], "not_installed");

    fixture.executable("etc/init.d/l2tp-ipsec-client", "exit 2");
    assert!(!query("vpn-status").status.success());
    fixture.executable("etc/init.d/l2tp-ipsec-client", r#"[ "$1" = running ]"#);
    assert_eq!(json("vpn-status")["phase"], "connecting");
    let pid_record = "var/run/l2tp-ipsec-client/worker.pid";
    fixture.write(pid_record, "0\n");
    assert!(!query("vpn-status").status.success());
    let pid = std::process::id();
    fixture.write(pid_record, &format!("{pid}\n"));
    assert_eq!(json("vpn-status")["phase"], "connecting");
    let phase_record = "var/run/l2tp-ipsec-client/status.json";
    fixture.write(phase_record, r#"{"phase":"ppp"}"#);
    assert_eq!(json("vpn-status")["phase"], "connecting");
    fixture.write(phase_record, r#"{"phase":"disconnecting"}"#);
    assert_eq!(json("vpn-status")["phase"], "disconnecting");
    fixture.write(phase_record, r#"{"phase":"conflict"}"#);
    assert_eq!(json("vpn-status")["phase"], "unknown");
    fixture.write(phase_record, &"x".repeat(8193));
    assert!(!query("vpn-status").status.success());
    fixture.write(phase_record, "{}");
    assert!(!query("vpn-status").status.success());
    fixture.write(phase_record, r#"{"phase":"connected"}"#);
    assert_eq!(json("vpn-status")["phase"], "unknown");
    fixture.write("var/run/l2tp-ipsec-client/ppp.up", "");
    fs::create_dir_all(root.join("sys/class/net/l2tp-vpn")).unwrap();
    assert_eq!(json("vpn-status")["phase"], "unknown");
    fixture.write("var/run/l2tp-ipsec-client/charon.pid", &format!("{pid}\n"));
    assert_eq!(json("vpn-status")["phase"], "connected");
    fixture.executable("etc/init.d/l2tp-ipsec-client", "exit 1");
    let proc_stat = fixture.write(&format!("proc/{pid}/stat"), &format!("{pid} (test) Z 42\n"));
    assert_eq!(json("vpn-status")["phase"], "disconnected");
    fs::remove_file(proc_stat).unwrap();
    fs::remove_file(root.join(pid_record)).unwrap();
    assert_eq!(json("vpn-status")["phase"], "disconnected");
    fs::remove_file(root.join("etc/init.d/l2tp-ipsec-client")).unwrap();
    assert_eq!(json("vpn-status")["phase"], "not_installed");
    assert!(!root.join("unexpected-ubus").exists());

    let controller = Controller::start("private-token", |request| match request.line().as_str() {
        "GET /proxies/PROXY" => Reply::ok(r#"{"now":"node private-token","fixed":""}"#),
        _ => Reply::status(404),
    });
    fixture.write(
        "etc/mihomo/config.json",
        &json!({"external-controller": controller.address(), "secret": "private-token"})
            .to_string(),
    );
    std::os::unix::fs::symlink(common::system_curl(), root.join("bin/curl")).unwrap();
    assert_eq!(
        json("proxy-selection"),
        serde_json::json!({"node": "[已隐藏]", "mode": "auto"})
    );
    let requests = controller.requests();
    let lines: Vec<_> = requests.iter().map(Request::line).collect();
    assert_eq!(lines, ["GET /proxies/PROXY"]);
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer private-token")
    );
}

#[test]
fn help_lists_vpn_commands_only_with_the_vpn_client() {
    let fixture = Fixture::new();
    let help = || {
        stdout(
            Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
                .arg("--router-root")
                .arg(&fixture.0)
                .arg("--help")
                .output()
                .unwrap(),
        )
    };
    let without = help();
    assert!(without.contains("快速上手") && without.contains("monitor log"));
    assert!(without.contains("未安装内网 VPN 客户端 l2tp-ipsec-client"));
    assert!(!without.contains("vpn connect") && !without.contains("vpn socks"));
    fixture.executable("etc/init.d/l2tp-ipsec-client", "exit 1");
    let with = help();
    assert!(with.contains("vpn connect") && with.contains("vpn socks show"));
    assert!(!with.contains("未安装内网 VPN 客户端"));
}

#[test]
fn wecom_name_sets_the_device_name_alerts_use() {
    let fixture = Fixture::new();
    fixture.write("etc/.keep", "");
    let wecom = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
            .arg("--router-root")
            .arg(&fixture.0)
            .arg("wecom")
            .arg("name")
            .args(args)
            .output()
            .unwrap()
    };
    assert_eq!(stdout(wecom(&[])), "路由器\n");
    assert!(stdout(wecom(&["书房"])).contains("「书房」"));
    assert_eq!(stdout(wecom(&[])), "书房\n");
    for invalid in ["有 空格", "", "一二三四五六七八九十一二三四五六七"] {
        let result = wecom(&[invalid]);
        assert!(!result.status.success(), "{invalid}");
    }
    assert_eq!(
        fs::read_to_string(fixture.0.join("etc/wrt-proxy-device-name")).unwrap(),
        "书房\n"
    );
}

#[test]
fn wecom_enable_installs_a_service_procd_restarts_however_often_it_exits() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "etc/wrt-proxy-wecom.json",
        r#"{"webhook":"https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=test"}"#,
    );
    fs::set_permissions(config, fs::Permissions::from_mode(0o600)).unwrap();
    fixture.write("etc/ssl/certs/ca-certificates.crt", "fixture");
    fixture.write("etc/init.d/.keep", "");
    fixture.write("var/run/.keep", "");
    fixture.executable("bin/curl", "echo 'Protocols: http https'");
    fixture.executable(
        "etc/rc.common",
        r#"state="${1%/init.d/*}/wecom-enabled"
case "$2" in
  enabled) test -f "$state" ;;
  enable) : > "$state" ;;
  start) exit 0 ;;
  *) exit 1 ;;
esac"#,
    );
    let path = std::env::join_paths(
        std::iter::once(fixture.0.join("bin"))
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    let result = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
        .arg("--router-root")
        .arg(&fixture.0)
        .args(["wecom", "enable"])
        .env("PATH", path)
        .output()
        .unwrap();

    assert!(stdout(result).contains("企微服务已启动"));
    let script = fs::read_to_string(fixture.0.join("etc/init.d/wrt-proxy-wecom")).unwrap();
    assert!(script.starts_with("#!/bin/sh /etc/rc.common\n# wrt-proxy-wecom managed\n"));
    assert!(script.contains("procd_set_param command /usr/sbin/wrt-proxy wecom run\n"));
    assert_eq!(instance_respawn(&script, "wecom run"), "3600 15 0");
}

#[test]
fn core_errors_do_not_echo_unrecognized_inputs() {
    let result = core(&["secret-mode-value"], None);
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&result.stderr).contains("secret-mode-value"));
}

#[test]
fn scores_each_verified_exit_and_looks_up_shared_ip_once() {
    let fixture = Fixture::new();
    fixture.write("var/run/.test", "");
    let controller = {
        let root = fixture.0.clone();
        Controller::start("", move |request| score_controller(&root, request))
    };
    fixture.write(
        "etc/mihomo/config.json",
        &json!({ "external-controller": controller.address() }).to_string(),
    );
    fixture.write(
        "var/run/wrt-proxy/config.json",
        r#"{"listeners":[{"name":"wrt-proxy-ip-score","type":"http","listen":"127.0.0.1","port":17989,"proxy":"__wrt_proxy_ip_score"}],
            "proxy-groups":[{"name":"__wrt_proxy_ip_score","type":"select","hidden":true,"use":["primary"],"proxies":["REJECT"]}]}"#,
    );
    fixture.write("active-score-node", "REJECT");
    fixture.executable("bin/pidof", "test \"$1\" = mihomo");
    fixture.executable(
        "bin/curl",
        &r#"
case "$*" in
  *'http://@controller@/'*) exec '@curl@' "$@" ;;
  *'--proxy http://127.0.0.1:17989'*'https://ipinfo.cv/ip')
    node=$(/bin/cat "$QA_ROOT/active-score-node")
    printf 'egress %s\n' "$node" >> "$QA_ROOT/requests"
    case "$node" in
      Alpha) printf '8.8.8.8\n200' ;;
      Beta|Mirror) printf '9.9.9.9\n200' ;;
      Unsure) printf '1.1.1.1\n200' ;;
      *) exit 92 ;;
    esac
    ;;
  *'--proxy http://127.0.0.1:17989'*'https://ipinfo.cv/api/seo/pages/ip/'*)
    printf 'score\n' >> "$QA_ROOT/requests"
    case "$*" in
      *'8.8.8.8') printf '{"target_value":"8.8.8.8","payload":{"risk_score":20}}\n200' ;;
      *'9.9.9.9')
        if [ -n "$QA_BLOCK" ]; then printf '{}\n%s' "$QA_BLOCK"; else
          printf '{"target_value":"9.9.9.9","payload":{"risk_score":92}}\n200'
        fi ;;
      *'1.1.1.1')
        case "$QA_RETRY" in
          yes) printf '{"target_value":"1.1.1.1","payload":{"risk_score":0}}\n200' ;;
          timeout) printf '\n000'; exit 28 ;;
          *) printf '{"error":"missing"}\n404' ;;
        esac ;;
      *) exit 92 ;;
    esac
    ;;
  *) exit 93 ;;
esac
"#
        .replace("@controller@", &controller.address())
        .replace("@curl@", common::system_curl().to_str().unwrap()),
    );
    let score = |block: &str| {
        stdout(
            Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
                .arg("--router-root")
                .arg(&fixture.0)
                .args(["nodes", "score"])
                .env("PATH", fixture.0.join("bin"))
                .env("QA_ROOT", &fixture.0)
                .env("QA_BLOCK", block)
                .output()
                .unwrap(),
        )
    };
    let text = score("");
    assert!(
        text.contains(
            "92\t9.9.9.9\tBeta\n92\t9.9.9.9\tMirror\n20\t8.8.8.8\tAlpha\n无评分\t1.1.1.1\tUnsure"
        ),
        "{text}"
    );
    assert_eq!(
        fs::read_to_string(fixture.0.join("active-score-node")).unwrap(),
        "REJECT"
    );
    let requests = fs::read_to_string(fixture.0.join("requests")).unwrap();
    assert_eq!(requests.lines().filter(|line| *line == "score").count(), 3);
    assert_eq!(
        requests
            .lines()
            .filter(|line| line.starts_with("egress"))
            .count(),
        4
    );
    let scores_json = |option: &str, retry: &str, previous: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
            .args([
                "--router-root",
                fixture.0.to_str().unwrap(),
                "nodes",
                "score",
                option,
            ])
            .env("PATH", fixture.0.join("bin"))
            .env("QA_ROOT", &fixture.0)
            .env("QA_RETRY", retry)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(previous.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let original = stdout(scores_json("--json", "", ""));
    let original_batch: serde_json::Value = serde_json::from_str(&original).unwrap();
    let old = original_batch["rows"].as_array().unwrap();
    assert_eq!(old[3]["status"], "snapshot_missing");
    assert!(old[3]["ip_at"].is_u64() && old[3]["score_at"].is_u64());
    fs::write(fixture.0.join("requests"), "").unwrap();
    let timed_out = stdout(scores_json("--retry", "timeout", &original));
    let timeout_batch: serde_json::Value = serde_json::from_str(&timed_out).unwrap();
    assert_eq!(timeout_batch["rows"][3]["status"], "score_timeout");
    let updated = stdout(scores_json("--retry", "yes", &timed_out));
    let updated_batch: serde_json::Value = serde_json::from_str(&updated).unwrap();
    let new = updated_batch["rows"].as_array().unwrap();
    assert_eq!(updated_batch["checked"], 1);
    assert_eq!(&old[..3], &new[..3]);
    assert_eq!(new[3]["ip_at"], old[3]["ip_at"]);
    assert_eq!(new[3]["score"], 0);
    assert_eq!(new[3]["status"], "scored");
    assert_eq!(
        fs::read_to_string(fixture.0.join("requests")).unwrap(),
        "score\nscore\n"
    );
    assert!(!scores_json("--retry", "yes", "{}").status.success());
    assert!(
        !scores_json("--retry", "yes", &original.replace("1.1.1.1", "127.0.0.1"))
            .status
            .success()
    );

    for (status, reason) in [("429", "IPinfo.CV 已限流"), ("403", "IPinfo.CV 拒绝了访问")] {
        fs::write(fixture.0.join("requests"), "").unwrap();
        let limited = score(status);
        assert!(limited.contains(reason), "{limited}");
        let requests = fs::read_to_string(fixture.0.join("requests")).unwrap();
        assert_eq!(requests, "egress Alpha\nscore\negress Beta\nscore\n");
    }
    let requests = controller.requests();
    assert!(
        requests.iter().all(|request| {
            request.authorization.is_none()
                && matches!(
                    request.line().as_str(),
                    "GET /providers/proxies/primary"
                        | "GET /proxies/__wrt_proxy_ip_score"
                        | "PUT /proxies/__wrt_proxy_ip_score"
                )
        }),
        "{requests:?}"
    );
}

/// Serves the provider inventory and the hidden scoring group, whose selection
/// the IPinfo stub reads back from `active-score-node`.
fn score_controller(root: &Path, request: &Request) -> Reply {
    let active = root.join("active-score-node");
    match request.line().as_str() {
        "GET /providers/proxies/primary" => Reply::ok(
            r#"{"proxies":[{"name":"Alpha","alive":true},{"name":"Beta","alive":true},{"name":"Mirror","alive":true},{"name":"Unsure","alive":true}]}"#,
        ),
        "GET /proxies/__wrt_proxy_ip_score" => {
            let node = fs::read_to_string(&active).unwrap_or_default();
            Reply::ok(json!({ "now": node }).to_string())
        }
        "PUT /proxies/__wrt_proxy_ip_score" => {
            let body = serde_json::from_str::<Value>(&request.body).unwrap_or_default();
            match body["name"].as_str() {
                Some(node @ ("Alpha" | "Beta" | "Mirror" | "Unsure" | "REJECT")) => {
                    let _ = fs::write(&active, node);
                    Reply::status(204)
                }
                _ => Reply::status(400),
            }
        }
        _ => Reply::status(404),
    }
}

const VPN_SOCKS_BASE: &str = r#"{"listeners":[{"name":"lan-tproxy","listen":"192.168.1.1"}],"rules":["DOMAIN-SUFFIX,intranet.example.test,DIRECT","MATCH,PROXY"]}"#;

/// A router root with stub Mihomo and init scripts that log their arguments.
fn vpn_socks_fixture(running: bool, mihomo_exit: u8) -> Fixture {
    let fixture = Fixture::new();
    fixture.write("var/run/.keep", "");
    fixture.write("etc/mihomo/config.json", VPN_SOCKS_BASE);
    if running {
        fixture.write("var/run/wrt-proxy/config.json", VPN_SOCKS_BASE);
    }
    let root = fixture.0.display();
    fixture.executable(
        "usr/bin/mihomo",
        &format!("echo \"$*\" >> {root}/mihomo.log\nexit {mihomo_exit}"),
    );
    fixture.executable(
        "etc/init.d/mihomo-lite",
        &format!("echo \"$*\" >> {root}/init.log"),
    );
    fixture.executable(
        "bin/netstat",
        &format!(
            "echo \"$*\" >> {root}/netstat.log\necho 'tcp 0 0 127.0.0.1:7890 0.0.0.0:* LISTEN'"
        ),
    );
    fixture.executable(
        "bin/ubus",
        r#"echo '{"l3_device":"eth0","ipv4-address":[{"address":"192.168.0.19","mask":24}]}'"#,
    );
    fixture
}

fn vpn_socks(fixture: &Fixture, action: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
        .args(["--core", "router-vpn-socks"])
        .arg(&fixture.0)
        .arg(action)
        .env("PATH", fixture.0.join("bin"))
        .output()
        .unwrap()
}

fn vpn_socks_saved(fixture: &Fixture) -> Value {
    let saved = fs::read_to_string(fixture.0.join("etc/wrt-proxy-vpn-socks")).unwrap();
    serde_json::from_str(&saved).unwrap()
}

fn vpn_socks_password(fixture: &Fixture) -> String {
    let saved = vpn_socks_saved(fixture);
    let password = saved["password"].as_str().unwrap();
    assert_eq!(password.len(), 48);
    password.into()
}

fn vpn_socks_configure(fixture: &Fixture, settings: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
        .args(["--core", "router-vpn-socks"])
        .arg(&fixture.0)
        .arg("configure")
        .env("PATH", fixture.0.join("bin"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(settings.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn runtime_listeners(fixture: &Fixture) -> Vec<String> {
    let runtime = fs::read_to_string(fixture.0.join("var/run/wrt-proxy/config.json")).unwrap();
    let runtime: Value = serde_json::from_str(&runtime).unwrap();
    runtime["listeners"]
        .as_array()
        .unwrap()
        .iter()
        .map(|listener| listener["name"].as_str().unwrap().into())
        .collect()
}

#[test]
fn vpn_socks_enable_keeps_one_password_and_reloads_a_running_proxy() {
    let fixture = vpn_socks_fixture(true, 0);
    let first = stdout(vpn_socks(&fixture, "enable"));
    let password = vpn_socks_password(&fixture);
    let second = stdout(vpn_socks(&fixture, "enable"));
    assert_eq!(vpn_socks_password(&fixture), password);
    let mode = fs::metadata(fixture.0.join("etc/wrt-proxy-vpn-socks"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(runtime_listeners(&fixture), ["lan-tproxy", "vpn-socks"]);
    let init = fs::read_to_string(fixture.0.join("init.log")).unwrap();
    assert_eq!(init, "restart\nrestart\n");
    assert!(
        fs::read_to_string(fixture.0.join("mihomo.log"))
            .unwrap()
            .contains("-t")
    );
    assert!(
        fs::read_to_string(fixture.0.join("netstat.log"))
            .unwrap()
            .contains("-lnt")
    );
    for output in [&first, &second] {
        assert!(
            output.contains("内网 VPN SOCKS 入口已开启：端口 7895"),
            "{output}"
        );
        assert!(!output.contains(&password));
    }
    assert!(
        !fixture
            .0
            .join("var/run/wrt-proxy/config.json.vpn-socks-backup")
            .exists()
    );
}

#[test]
fn vpn_socks_enable_without_a_running_proxy_only_saves_credentials() {
    let fixture = vpn_socks_fixture(false, 0);
    let output = stdout(vpn_socks(&fixture, "enable"));
    assert!(output.contains("下次启动分流时生效"), "{output}");
    vpn_socks_password(&fixture);
    assert!(!fixture.0.join("init.log").exists());
}

#[test]
fn vpn_socks_rejected_config_is_not_applied() {
    let fixture = vpn_socks_fixture(true, 1);
    let result = vpn_socks(&fixture, "enable");
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("Mihomo 配置校验失败"));
    assert_eq!(
        fs::read_to_string(fixture.0.join("var/run/wrt-proxy/config.json")).unwrap(),
        VPN_SOCKS_BASE
    );
    assert!(!fixture.0.join("init.log").exists());
    assert!(!fixture.0.join("etc/wrt-proxy-vpn-socks").exists());
}

fn runtime_text(fixture: &Fixture) -> String {
    fs::read_to_string(fixture.0.join("var/run/wrt-proxy/config.json")).unwrap()
}

fn stderr(result: &Output) -> String {
    assert!(!result.status.success(), "{result:?}");
    String::from_utf8_lossy(&result.stderr).into()
}

#[test]
fn vpn_socks_failed_enable_keeps_existing_credentials() {
    let fixture = vpn_socks_fixture(true, 0);
    stdout(vpn_socks(&fixture, "enable"));
    let password = vpn_socks_password(&fixture);
    let root = fixture.0.display();
    fixture.executable(
        "usr/bin/mihomo",
        &format!("echo \"$*\" >> {root}/mihomo.log\nexit 1"),
    );
    let error = stderr(&vpn_socks(&fixture, "enable"));
    assert!(error.contains("Mihomo 配置校验失败"), "{error}");
    assert_eq!(vpn_socks_password(&fixture), password);
}

#[test]
fn vpn_socks_enable_without_a_running_proxy_checks_the_base_rules() {
    let fixture = vpn_socks_fixture(false, 0);
    fixture.write(
        "etc/mihomo/config.json",
        r#"{"listeners":[],"rules":["MATCH,PROXY"]}"#,
    );
    let error = stderr(&vpn_socks(&fixture, "enable"));
    assert!(error.contains("基础配置没有直连域名规则"), "{error}");
    assert!(!fixture.0.join("etc/wrt-proxy-vpn-socks").exists());
}

#[test]
fn vpn_socks_enable_without_a_base_config_saves_nothing() {
    let fixture = vpn_socks_fixture(false, 0);
    fs::remove_file(fixture.0.join("etc/mihomo/config.json")).unwrap();
    let error = stderr(&vpn_socks(&fixture, "enable"));
    assert!(error.contains("基础配置"), "{error}");
    assert!(!fixture.0.join("etc/wrt-proxy-vpn-socks").exists());
}

#[test]
fn vpn_socks_replaces_corrupt_credentials_and_says_so() {
    let fixture = vpn_socks_fixture(false, 0);
    fixture.write("etc/wrt-proxy-vpn-socks", "garbage\n");
    let output = stdout(vpn_socks(&fixture, "enable"));
    assert!(output.contains("原凭据无效"), "{output}");
    vpn_socks_password(&fixture);
}

#[test]
fn vpn_socks_disable_keeps_credentials_while_the_inbound_still_runs() {
    let fixture = vpn_socks_fixture(true, 0);
    stdout(vpn_socks(&fixture, "enable"));
    let password = vpn_socks_password(&fixture);
    let running = runtime_text(&fixture);
    let root = fixture.0.display();
    fixture.executable(
        "usr/bin/mihomo",
        &format!("echo \"$*\" >> {root}/mihomo.log\nexit 1"),
    );
    let error = stderr(&vpn_socks(&fixture, "disable"));
    assert!(error.contains("未关闭内网 VPN SOCKS 入口"), "{error}");
    assert_eq!(vpn_socks_password(&fixture), password);
    assert_eq!(runtime_text(&fixture), running);
    assert_eq!(
        stdout(vpn_socks(&fixture, "status")).trim(),
        "VPN_SOCKS=on PORT=7895"
    );
}

#[test]
fn vpn_socks_restart_failure_restores_the_original_config() {
    let fixture = vpn_socks_fixture(true, 0);
    let root = fixture.0.display();
    fixture.executable(
        "etc/init.d/mihomo-lite",
        &format!(
            "/usr/bin/grep -q vpn-socks {root}/var/run/wrt-proxy/config.json && exit 1\necho \"$*\" >> {root}/init.log"
        ),
    );
    let error = stderr(&vpn_socks(&fixture, "enable"));
    assert!(error.contains("已恢复原配置"), "{error}");
    assert_eq!(runtime_text(&fixture), VPN_SOCKS_BASE);
    assert_eq!(
        fs::read_to_string(fixture.0.join("init.log")).unwrap(),
        "restart\n"
    );
    assert!(!fixture.0.join("etc/wrt-proxy-vpn-socks").exists());
    assert!(
        !fixture
            .0
            .join("var/run/wrt-proxy/config.json.vpn-socks-backup")
            .exists()
    );
}

#[test]
fn vpn_socks_reports_a_proxy_that_stays_down_after_recovery() {
    let fixture = vpn_socks_fixture(true, 0);
    fixture.executable("etc/init.d/mihomo-lite", "exit 1");
    let error = stderr(&vpn_socks(&fixture, "enable"));
    assert!(error.contains("wrt-proxy stop"), "{error}");
    assert_eq!(runtime_text(&fixture), VPN_SOCKS_BASE);
}

#[test]
fn vpn_socks_configure_keeps_the_password_and_shapes_the_snippet() {
    let fixture = vpn_socks_fixture(true, 0);
    let settings = r#"{"proxy_name": "home-vpn", "group_name": "intranet", "vpn_node": "office-direct", "health_url": "https://intranet.example.test/health"}"#;
    let error = stderr(&vpn_socks_configure(&fixture, settings));
    assert!(
        error.contains("先运行 wrt-proxy vpn socks enable"),
        "{error}"
    );
    assert!(!fixture.0.join("etc/wrt-proxy-vpn-socks").exists());

    stdout(vpn_socks(&fixture, "enable"));
    let password = vpn_socks_password(&fixture);
    for invalid in ["", "[]", r#"{"password": "x"}"#, r#"{"vpn_node": "a,b"}"#] {
        let error = stderr(&vpn_socks_configure(&fixture, invalid));
        assert!(
            error.contains("内网 VPN SOCKS 入口设置无效"),
            "{invalid}: {error}"
        );
    }
    let output = stdout(vpn_socks_configure(&fixture, settings));
    assert!(output.contains("设置已保存"), "{output}");
    assert_eq!(
        vpn_socks_saved(&fixture),
        json!({"username": "vpn", "password": password, "proxy_name": "home-vpn",
            "group_name": "intranet", "vpn_node": "office-direct",
            "health_url": "https://intranet.example.test/health"})
    );
    let mode = fs::metadata(fixture.0.join("etc/wrt-proxy-vpn-socks"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(
        fs::read_to_string(fixture.0.join("init.log")).unwrap(),
        "restart\n"
    );
    let show = stdout(vpn_socks(&fixture, "show"));
    assert!(
        show.contains("  - {name: \"intranet\", type: fallback, proxies: [\"office-direct\", \"home-vpn\"], url: \"https://intranet.example.test/health\", interval: 60}"),
        "{show}"
    );
    assert!(
        show.ends_with("  - \"DOMAIN-SUFFIX,intranet.example.test,intranet\"\n"),
        "{show}"
    );

    stdout(vpn_socks_configure(&fixture, r#"{"username": "alice"}"#));
    assert_eq!(vpn_socks_password(&fixture), password);
    assert_eq!(vpn_socks_saved(&fixture)["proxy_name"], "router-vpn");
    assert_eq!(
        fs::read_to_string(fixture.0.join("init.log")).unwrap(),
        "restart\nrestart\n"
    );
    assert!(runtime_text(&fixture).contains(r#""username":"alice""#));
}

#[test]
fn vpn_socks_show_needs_a_readable_base_config() {
    let fixture = vpn_socks_fixture(false, 0);
    stdout(vpn_socks(&fixture, "enable"));
    fs::remove_file(fixture.0.join("etc/mihomo/config.json")).unwrap();
    let error = stderr(&vpn_socks(&fixture, "show"));
    assert!(error.contains("基础配置"), "{error}");
}

#[test]
fn vpn_socks_status_show_and_disable() {
    let fixture = vpn_socks_fixture(true, 0);
    assert_eq!(
        stdout(vpn_socks(&fixture, "status")).trim(),
        "VPN_SOCKS=off"
    );
    assert!(!vpn_socks(&fixture, "show").status.success());
    stdout(vpn_socks(&fixture, "enable"));
    let password = vpn_socks_password(&fixture);

    let status = stdout(vpn_socks(&fixture, "status"));
    assert_eq!(status.trim(), "VPN_SOCKS=on PORT=7895");
    let show = stdout(vpn_socks(&fixture, "show"));
    assert!(show.contains("name: \"router-vpn\""), "{show}");
    assert!(show.contains("server: 192.168.0.19"), "{show}");
    assert!(
        show.contains(&format!("username: \"vpn\", password: \"{password}\"")),
        "{show}"
    );
    assert!(!show.contains("proxy-groups"), "{show}");
    assert!(
        show.contains("  - \"DOMAIN-SUFFIX,intranet.example.test,router-vpn\""),
        "{show}"
    );
    assert!(show.contains("wrt-proxy vpn socks configure"), "{show}");

    let disabled = stdout(vpn_socks(&fixture, "disable"));
    assert!(disabled.contains("内网 VPN SOCKS 入口已关闭"), "{disabled}");
    assert_eq!(runtime_listeners(&fixture), ["lan-tproxy"]);
    assert_eq!(
        stdout(vpn_socks(&fixture, "status")).trim(),
        "VPN_SOCKS=off"
    );
    assert!(!vpn_socks(&fixture, "bogus").status.success());
}

fn routing_fixture(controller: &Controller) -> Fixture {
    let fixture = Fixture::new();
    let config = json!({
        "external-controller": controller.address(), "secret": "private-token",
        "listeners": [{"listen": "192.168.1.1"}],
        "proxy-providers": {"primary": {"type":"http", "url":"https://example.test/provider",
            "path":"./providers/primary.yaml"}},
        "proxy-groups": [{"name":"PROXY","type":"url-test","use":["primary"],
            "url":"https://www.gstatic.com/generate_204","interval":1800}],
        "rules":["MATCH,PROXY"]
    });
    fixture.write("etc/mihomo/config.json", &config.to_string());
    fixture.write("var/run/wrt-proxy/config.json", &config.to_string());
    fixture.write("var/run/wrt-proxy/active", "");
    fixture.write("tmp/.test", "");
    fixture.executable("usr/bin/mihomo", "exit 0");
    fixture.executable("bin/mihomo", "exit 0");
    fixture.executable("bin/grep", "exec /usr/bin/grep \"$@\"");
    fixture.executable(
        "bin/netstat",
        "echo 'tcp 0 0 127.0.0.1:7890 0.0.0.0:* LISTEN'",
    );
    fixture.executable("bin/curl", "printf 204");
    fixture.executable("bin/pidof", "echo 123");
    fixture
}

fn routing_cli(fixture: &Fixture, action: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
        .arg("--router-root")
        .arg(&fixture.0)
        .args(["nodes", "routing", action])
        .env("PATH", fixture.0.join("bin"))
        .env("QA_ROOT", &fixture.0)
        .output()
        .unwrap()
}

#[test]
fn routing_enable_and_disable_keep_a_manual_choice_and_base_configuration() {
    use std::sync::{Arc, Mutex};
    let selected = Arc::new(Mutex::new("node-one".to_owned()));
    let api_selected = Arc::clone(&selected);
    let controller = Controller::start("private-token", move |request| {
        match request.line().as_str() {
            "GET /proxies/PROXY" => {
                let current = api_selected.lock().unwrap();
                Reply::ok(format!(
                    r#"{{"type":"Selector","now":"{current}","fixed":"{current}"}}"#
                ))
            }
            "GET /providers/proxies/primary" => Reply::ok(r#"{"proxies":[{"name":"node-one"}]}"#),
            "PUT /proxies/PROXY" => {
                let value: Value = serde_json::from_str(&request.body).unwrap();
                *api_selected.lock().unwrap() = value["name"].as_str().unwrap().to_owned();
                Reply::status(204)
            }
            _ => Reply::status(404),
        }
    });
    let fixture = routing_fixture(&controller);
    let base = fs::read(fixture.0.join("etc/mihomo/config.json")).unwrap();
    fixture.executable(
        "etc/init.d/mihomo-lite",
        "echo \"$1\" >> \"$QA_ROOT/restarts\"",
    );
    stdout(routing_cli(&fixture, "enable"));
    let runtime: Value = serde_json::from_str(&runtime_text(&fixture)).unwrap();
    assert_eq!(runtime["proxy-groups"][0]["type"], "select");
    assert_eq!(runtime["proxy-groups"][0]["proxies"][0], "WRT-AUTO");
    assert_eq!(&*selected.lock().unwrap(), "node-one");
    assert!(fixture.0.join("etc/wrt-proxy-routing").is_file());

    stdout(routing_cli(&fixture, "disable"));
    let runtime: Value = serde_json::from_str(&runtime_text(&fixture)).unwrap();
    assert_eq!(runtime["proxy-groups"][0]["type"], "url-test");
    assert_eq!(&*selected.lock().unwrap(), "node-one");
    assert_eq!(
        fs::read(fixture.0.join("etc/mihomo/config.json")).unwrap(),
        base
    );
    assert!(!fixture.0.join("etc/wrt-proxy-routing").exists());
}

#[test]
fn routing_enable_migrates_the_working_automatic_leaf() {
    use std::sync::{Arc, Mutex};
    let state = Arc::new(Mutex::new((
        false,
        "node-good".to_owned(),
        "node-bad".to_owned(),
    )));
    let api_state = Arc::clone(&state);
    let controller = Controller::start("private-token", move |request| {
        let mut state = api_state.lock().unwrap();
        match request.line().as_str() {
            "GET /proxies/PROXY" => Reply::ok(
                json!({
                    "type": if state.0 { "Selector" } else { "URLTest" },
                    "now": state.1, "fixed":""
                })
                .to_string(),
            ),
            "GET /proxies/WRT-AUTO" => {
                Reply::ok(json!({"type":"Selector", "now":state.2}).to_string())
            }
            "GET /providers/proxies/primary" => {
                Reply::ok(r#"{"proxies":[{"name":"node-good"},{"name":"node-bad"}]}"#)
            }
            "PUT /proxies/PROXY" => {
                state.0 = true;
                state.1 = serde_json::from_str::<Value>(&request.body).unwrap()["name"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                Reply::status(204)
            }
            "PUT /proxies/WRT-AUTO" => {
                state.2 = serde_json::from_str::<Value>(&request.body).unwrap()["name"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                Reply::status(204)
            }
            _ => Reply::status(404),
        }
    });
    let fixture = routing_fixture(&controller);
    fixture.executable("etc/init.d/mihomo-lite", "exit 0");
    stdout(routing_cli(&fixture, "enable"));
    let state = state.lock().unwrap();
    assert_eq!(state.1, "WRT-AUTO");
    assert_eq!(state.2, "node-good");
}

#[test]
fn routing_failed_disable_restores_enabled_layout_and_marker() {
    let controller = Controller::start("private-token", |request| match request.line().as_str() {
        "GET /proxies/PROXY" => Reply::ok(r#"{"type":"Selector","now":"node-one"}"#),
        "GET /providers/proxies/primary" => Reply::ok(r#"{"proxies":[{"name":"node-one"}]}"#),
        _ => Reply::status(404),
    });
    let fixture = routing_fixture(&controller);
    fixture.executable("etc/init.d/mihomo-lite", "exit 0");
    stdout(routing_cli(&fixture, "enable"));
    let previous = runtime_text(&fixture);
    fixture.executable(
        "etc/init.d/mihomo-lite",
        "grep -q WRT-AUTO \"$QA_ROOT/var/run/wrt-proxy/config.json\"",
    );
    let error = stderr(&routing_cli(&fixture, "disable"));
    assert!(error.contains("恢复"), "{error}");
    assert_eq!(runtime_text(&fixture), previous);
    assert!(fixture.0.join("etc/wrt-proxy-routing").is_file());
}

#[test]
fn routing_start_applies_enabled_layout_without_touching_base_config() {
    let controller = Controller::start("private-token", |request| match request.line().as_str() {
        "GET /proxies/PROXY" => Reply::ok(r#"{"type":"Selector","now":"WRT-AUTO","fixed":""}"#),
        "GET /proxies/WRT-AUTO" => Reply::ok(r#"{"type":"Selector","now":"node-one","fixed":""}"#),
        "GET /providers/proxies/primary" => Reply::ok(r#"{"proxies":[{"name":"node-one"}]}"#),
        _ => Reply::status(404),
    });
    let fixture = lifecycle_fixture();
    let original = json!({
        "external-controller": controller.address(), "secret": "private-token",
        "listeners":[{"listen":"127.0.0.1"}],
        "proxy-providers":{"primary":{"type":"http","url":"https://example.test/sub",
            "path":"./providers/primary.yaml"}},
        "proxy-groups":[{"name":"PROXY","type":"url-test","use":["primary"],
            "url":"https://www.gstatic.com/generate_204","interval":1800}],
        "rules":["MATCH,PROXY"]
    })
    .to_string();
    fixture.write("etc/mihomo/config.json", &original);
    fixture.write("etc/wrt-proxy-routing", "on\n");
    stdout(network_cli(&fixture, "start", "ok"));
    let runtime: Value = serde_json::from_str(&runtime_text(&fixture)).unwrap();
    assert_eq!(runtime["proxy-groups"][0]["type"], "select");
    assert!(
        runtime["proxy-groups"]
            .as_array()
            .unwrap()
            .iter()
            .any(|group| group["name"] == "WRT-AUTO" && group["type"] == "select")
    );
    assert_eq!(
        fs::read_to_string(fixture.0.join("etc/mihomo/config.json")).unwrap(),
        original
    );
}

#[test]
fn routing_subscription_update_rebuilds_groups_and_keeps_manual_selection() {
    let controller = Controller::start("private-token", |request| match request.line().as_str() {
        "GET /proxies/PROXY" => {
            Reply::ok(r#"{"type":"Selector","now":"node-one","all":["WRT-AUTO","node-one"]}"#)
        }
        "GET /providers/proxies/primary" => Reply::ok(r#"{"proxies":[{"name":"node-one"}]}"#),
        "PUT /providers/proxies/primary" | "PUT /proxies/PROXY" => Reply::status(204),
        _ => Reply::status(404),
    });
    let fixture = routing_fixture(&controller);
    fixture.executable("etc/init.d/mihomo-lite", "exit 0");
    stdout(routing_cli(&fixture, "enable"));
    fixture.write(
        "etc/mihomo/providers/primary.yaml",
        "proxy-groups: [{name: added-group, type: select, proxies: [node-one]}]\n",
    );
    let updated = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
        .args(["--core", "router-subscription"])
        .arg(&fixture.0)
        .arg("update")
        .env("PATH", fixture.0.join("bin"))
        .env("QA_ROOT", &fixture.0)
        .output()
        .unwrap();
    stdout(updated);
    let runtime: Value = serde_json::from_str(&runtime_text(&fixture)).unwrap();
    let groups = runtime["proxy-groups"].as_array().unwrap();
    assert_eq!(groups[0]["type"], "select");
    assert!(groups.iter().any(|group| group["name"] == "WRT-AUTO"));
    assert!(groups.iter().any(|group| group["name"] == "added-group"));
    assert!(controller.requests().iter().any(|request| {
        request.line() == "PUT /proxies/PROXY"
            && serde_json::from_str::<Value>(&request.body)
                .is_ok_and(|body| body["name"] == "node-one")
    }));
    assert!(
        !controller
            .requests()
            .iter()
            .any(|request| request.target.contains("healthcheck")
                || request.target.contains("delay"))
    );
}

#[test]
fn routing_restart_failure_restores_previous_runtime_and_marker() {
    let controller = Controller::start("private-token", |request| match request.line().as_str() {
        "GET /proxies/PROXY" => Reply::ok(r#"{"type":"URLTest","now":"node-one","fixed":""}"#),
        "GET /providers/proxies/primary" => Reply::ok(r#"{"proxies":[{"name":"node-one"}]}"#),
        _ => Reply::status(404),
    });
    let fixture = routing_fixture(&controller);
    let previous = runtime_text(&fixture);
    fixture.executable(
        "etc/init.d/mihomo-lite",
        "grep -q WRT-AUTO \"$QA_ROOT/var/run/wrt-proxy/config.json\" && exit 1\n\
         echo \"$1\" >> \"$QA_ROOT/restarts\"",
    );
    let error = stderr(&routing_cli(&fixture, "enable"));
    assert!(error.contains("恢复"), "{error}");
    assert_eq!(runtime_text(&fixture), previous);
    assert!(!fixture.0.join("etc/wrt-proxy-routing").exists());
    assert_eq!(
        fs::read_to_string(fixture.0.join("restarts")).unwrap(),
        "restart\n"
    );
}
