use super::*;
use crate::core::outcome::Recoverable;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture {
    directory: PathBuf,
    backend: Backend,
}

impl Fixture {
    fn new(script: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let directory = std::env::temp_dir().join(format!(
            "wrt-proxy-backend-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("backend");
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let backend = Backend::new(path).unwrap();
        Self { directory, backend }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

#[test]
fn parses_read_results_without_invoking_human_output() {
    let fixture = Fixture::new(
        r#"
        case "$*" in
          "tui-api v1 dashboard") echo '{"active":true,"mihomo":true,"available_kib":1234,"vpn":null,"subscription":"备用"}';;
          "tui-api v1 vpn-status") echo '{"phase":"connecting"}';;
          "tui-api v1 proxy-selection") echo '{"node":"日本","mode":"auto"}';;
          "tui-api v1 nodes") echo '{"snapshot":"abc","nodes":[{"label":"日本","alive":false,"delay_ms":null}]}';;
          "tui-api v1 subscriptions") echo '{"active":"备用","profiles":["primary","备用"]}';;
          *) exit 11;;
        esac
    "#,
    );
    let result = fixture
        .backend
        .request(Request::Read(Query::Dashboard))
        .unwrap();
    let Reply::Data(Data::Dashboard(overview)) = result else {
        panic!("overview expected")
    };
    assert!(overview.active && overview.mihomo);
    assert_eq!(overview.available_kib, Some(1234));
    assert_eq!(overview.subscription, "备用");

    let result = fixture
        .backend
        .request(Request::Read(Query::VpnStatus))
        .unwrap();
    assert!(matches!(
        result,
        Reply::Data(Data::VpnStatus(VpnPhase::Connecting))
    ));
    let result = fixture
        .backend
        .request(Request::Read(Query::ProxySelection))
        .unwrap();
    assert!(
        matches!(result, Reply::Data(Data::ProxySelection(ProxySelection {
        node: Some(node), mode: SelectionMode::Auto,
    })) if node == "日本")
    );

    let result = fixture
        .backend
        .request(Request::Read(Query::Nodes))
        .unwrap();
    let Reply::Data(Data::Nodes(nodes)) = result else {
        panic!("nodes expected")
    };
    assert_eq!(nodes.snapshot, "abc");
    assert_eq!(nodes.nodes[0].label, "日本");
    assert!(!nodes.nodes[0].alive);
    assert_eq!(nodes.nodes[0].delay_ms, None);

    let result = fixture
        .backend
        .request(Request::Read(Query::Subscriptions))
        .unwrap();
    let Reply::Data(Data::Subscriptions(subscriptions)) = result else {
        panic!("subscriptions expected")
    };
    assert_eq!(subscriptions.active, "备用");
    assert_eq!(subscriptions.profiles, ["primary", "备用"]);
}

#[test]
fn mutations_send_discrete_arguments_and_surface_a_completed_rollback() {
    let fixture = Fixture::new(
        r#"
        case "$3" in
          select-node) test "$#" -eq 5 && test "$4" = snapshot && test "$5" = 2 || exit 33
             echo '{"message":"已选择"}';;
          auto-node) test "$#" -eq 3 || exit 33
             echo '{"message":"自动"}';;
          use-subscription) test "$#" -eq 4 && test "$4" = '订阅 甲' || exit 33
             printf '\033[31m连接失败\n已恢复旧订阅\n' >&2; exit 1;;
          *) exit 33;;
        esac
    "#,
    );
    for (change, expected) in [
        (
            Change::SelectNode {
                snapshot: "snapshot".into(),
                index: 2,
            },
            "已选择",
        ),
        (Change::AutoNode, "自动"),
    ] {
        let Reply::Changed(message) = fixture.backend.request(Request::Write(change)).unwrap()
        else {
            panic!("completed change expected")
        };
        assert_eq!(message, expected);
    }
    let error = fixture
        .backend
        .request(Request::Write(Change::UseSubscription("订阅 甲".into())))
        .unwrap_err()
        .text;
    assert!(!error.contains('\x1b'));
    assert!(error.contains("连接失败\n已恢复旧订阅"));
}

#[test]
fn read_timeout_terminates_descendants_that_hold_pipes_open() {
    for script in ["sleep 30 & wait", "sleep 1 & exit 0"] {
        let mut fixture = Fixture::new(script);
        fixture.backend.read_timeout = Duration::from_millis(80);
        let now = Instant::now();
        let error = fixture
            .backend
            .request(Request::Read(Query::Dashboard))
            .unwrap_err()
            .text;
        assert!(error.contains("超时"), "{error}");
        assert!(now.elapsed() < Duration::from_secs(3));
    }
}

#[test]
fn read_timeout_does_not_interrupt_a_write() {
    let mut fixture = Fixture::new("sleep 1; echo '{\"message\":\"完成\"}'");
    fixture.backend.read_timeout = Duration::from_millis(1);
    assert!(matches!(
        fixture.backend.request(Request::Write(Change::AutoNode)),
        Ok(Reply::Changed(message)) if message == "完成"
    ));
}

#[test]
fn distinguishes_invalid_output_missing_executable_and_failed_status() {
    let mut fixture = Fixture::new("echo '{}' ");
    assert!(
        fixture
            .backend
            .request(Request::Read(Query::Dashboard))
            .unwrap_err()
            .text
            .contains("JSON")
    );
    fs::write(&fixture.backend.path, "#!/bin/sh\nexit 24\n").unwrap();
    assert!(
        fixture
            .backend
            .request(Request::Read(Query::Dashboard))
            .unwrap_err()
            .text
            .contains("24")
    );
    fixture.backend.path = fixture.directory.join("nonexistent");
    assert!(
        fixture
            .backend
            .request(Request::Read(Query::Dashboard))
            .unwrap_err()
            .text
            .contains("无法启动")
    );
    assert!(Backend::new("relative".into()).is_err());
}

#[test]
fn excessive_output_fails_without_blocking_the_backend() {
    let fixture = Fixture::new("head -c 300000 /dev/zero");
    assert!(
        fixture
            .backend
            .request(Request::Read(Query::Dashboard))
            .unwrap_err()
            .text
            .contains("大小限制")
    );
}

fn menu_request(title: &str, values: &[&str]) -> Request {
    let action = crate::commands::ACTIONS
        .iter()
        .position(|action| action.title == title)
        .unwrap_or_else(|| panic!("missing action {title}"));
    Request::Run(crate::commands::CommandRequest {
        action,
        values: values.iter().map(|value| (*value).to_owned()).collect(),
    })
}

#[test]
fn the_exit_code_marks_a_recoverable_failure_and_keeps_its_rollback_notice() {
    let fixture = Fixture::new(
        r#"
        case "$4" in
          rolled) code=6 ;;
          members) code=4 ;;
          plain) code=1 ;;
          *) exit 33 ;;
        esac
        printf '更新失败\n二\n三\n四\n五\n已恢复更新前的订阅文件。\n' >&2
        exit $code
    "#,
    );
    let failure = |name: &str| {
        fixture
            .backend
            .request(Request::Write(Change::UseSubscription(name.into())))
            .unwrap_err()
    };

    let rolled = failure("rolled");
    assert_eq!(
        rolled.recoverable,
        Some(Recoverable::SubscriptionRolledBack)
    );
    assert_eq!(rolled.text, "更新失败\n二\n三\n已恢复更新前的订阅文件。");
    assert_eq!(
        failure("members").recoverable,
        Some(Recoverable::MembersChanged)
    );
    let plain = failure("plain");
    assert_eq!(plain.recoverable, None);
    assert_eq!(plain.text, "更新失败\n二\n三\n四");
}

#[test]
fn failed_diagnostics_retain_stdout_and_strip_terminal_controls_from_both_streams() {
    let fixture = Fixture::new(
        r#"test "$#:$1" = '1:diagnose' || exit 99
           printf 'LAN OK\n\033[31mWAN FAIL\n'
           printf '\033[0mDNS unavailable\n' >&2
           exit 4"#,
    );
    let reply = fixture
        .backend
        .request(menu_request("网络诊断", &[]))
        .unwrap();
    let Reply::Command { text, success } = reply else {
        panic!("diagnostic report expected")
    };
    assert!(!success);
    assert!(text.contains("LAN OK\n") && text.contains("WAN FAIL"));
    assert!(text.contains("DNS unavailable") && !text.contains('\x1b'));
}

#[test]
fn subscription_urls_use_only_stdin_and_are_redacted_when_a_command_echoes_them() {
    let fixture = Fixture::new(
        r#"test "$#:$1:$2:$3:$4" = '4:tui-api:v1:add-subscription:备用' || exit 93
           IFS= read -r received || exit 94
           test "$received" = 'https://example.invalid/profile?credential=private-value' || exit 95
           printf 'received %s\n' "$received"
           printf 'failure %s\n' "$received" >&2
           exit 5"#,
    );
    let secret = "https://example.invalid/profile?credential=private-value";
    let request = menu_request("新增备用订阅", &["备用", secret]);
    assert!(!format!("{request:?}").contains(secret));
    let Reply::Command { text, success } = fixture.backend.request(request).unwrap() else {
        panic!("subscription report expected")
    };
    assert!(!success);
    assert!(text.contains("received") && text.contains("failure"));
    assert!(!text.contains("private-value"));
}

#[test]
fn explicit_url_reveal_returns_the_complete_value_without_debug_logging_it() {
    let url = format!("https://example.invalid/?credential={}", "a".repeat(240));
    let fixture = Fixture::new(&format!(
        "test \"$*\" = 'subscription url' || exit 99\nprintf '%s\\n' '{url}'"
    ));
    let reply = fixture
        .backend
        .request(menu_request("显示订阅 URL（包含凭据）", &[]))
        .unwrap();
    assert!(!format!("{reply:?}").contains("credential"));
    assert!(matches!(reply, Reply::Command { text, success: true } if text == url));
}

#[test]
fn malformed_menu_inputs_are_rejected_before_launching_any_command() {
    let mut fixture = Fixture::new("exit 99");
    fixture.backend.path = fixture.directory.join("nonexistent");
    let fake = crate::commands::CommandRequest {
        action: usize::MAX,
        values: vec![],
    };
    assert!(
        fixture
            .backend
            .request(Request::Run(fake))
            .unwrap_err()
            .text
            .contains("操作")
    );
    for values in [
        &["备用"][..],
        &["备用", ""],
        &["备用", "https://example.invalid\nsecond-line"],
    ] {
        assert!(
            fixture
                .backend
                .request(menu_request("新增备用订阅", values))
                .unwrap_err()
                .text
                .contains("输入")
        );
    }
}

#[test]
fn the_menu_times_out_reads_and_lets_writes_finish() {
    let mut fixture = Fixture::new("sleep 1; echo done");
    fixture.backend.read_timeout = Duration::from_millis(10);
    assert!(
        fixture
            .backend
            .request(menu_request("查看状态", &[]))
            .unwrap_err()
            .text
            .contains("超时")
    );
    assert!(matches!(
        fixture.backend.request(menu_request("启动分流", &[])),
        Ok(Reply::Command { text, success: true }) if text == "done"
    ));
}

#[test]
fn explicit_read_cancellation_reaps_diagnostics_but_does_not_interrupt_writes() {
    let fixture = Fixture::new(
        r#"case "$1" in diagnose) sleep 30 & wait;; start) sleep 1; echo done;; esac"#,
    );
    let cancelled = Cancel::default();
    let started = Instant::now();
    let signalled = thread::scope(|scope| {
        let signal = scope.spawn(|| {
            thread::sleep(Duration::from_millis(150));
            cancelled.cancel();
            Instant::now()
        });
        let result = fixture
            .backend
            .request_cancelable(menu_request("网络诊断", &[]), &cancelled);
        assert!(result.unwrap_err().text.contains("取消"));
        signal.join().unwrap()
    });
    // Page changes wait for cancelled readers, so cancellation must land promptly.
    assert!(signalled.elapsed() < Duration::from_millis(500));
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(
        fixture
            .backend
            .request_cancelable(menu_request("网络诊断", &[]), &cancelled)
            .unwrap_err()
            .text
            .contains("取消")
    );
    assert!(matches!(
        fixture.backend.request_cancelable(menu_request("启动分流", &[]), &cancelled),
        Ok(Reply::Command { text, success: true }) if text == "done"
    ));
}

#[test]
fn a_monitor_log_report_can_fit_both_rotated_files() {
    let fixture = Fixture::new(
        r#"test "$*" = 'monitor log' || exit 99
        head -c 390000 /dev/zero | tr '\000' x"#,
    );
    let reply = fixture
        .backend
        .request(menu_request("查看内存监控日志", &[]))
        .unwrap();
    assert!(matches!(reply, Reply::Command { text, success: true } if text.len() == 390000));
}

#[test]
fn active_profile_details_carry_the_device_ranking_and_survive_its_failure() {
    let fixture = Fixture::new(
        r#"
        root=${0%/*}
        echo "$*" >> "$root/calls"
        details='{"updated":"u","total":"t","used":"x","remaining":"r","expires":"e","sampled":null}'
        case "$*" in
          "tui-api v1 subscription-details 默认"|"tui-api v1 subscription-details 备用") echo "$details";;
          "tui-api v1 device-usage 1")
            [ ! -e "$root/broken" ] || { echo '设备流量暂不可读。' >&2; exit 3; }
            echo '{"days":1,"started":"s","sources":[{"label":"MacBook","ip":"192.0.2.2","mac":"a1:b2","up":1,"down":2}],"missed":{"up":3,"down":4}}';;
          "tui-api v1 device-usage 7") echo '{"days":7,"started":"s","sources":[],"missed":{"up":5,"down":6}}';;
          *) exit 11;;
        esac
    "#,
    );
    let details = |name: &str, active| {
        let reply = fixture.backend.request(Request::SubscriptionDetails {
            name: name.into(),
            active,
        });
        let Ok(Reply::SubscriptionDetails(details)) = reply else {
            panic!("details expected: {reply:?}")
        };
        details
    };
    let calls = || fs::read_to_string(fixture.directory.join("calls")).unwrap();

    assert!(details("备用", false).devices.is_none());
    assert_eq!(calls(), "tui-api v1 subscription-details 备用\n");

    let Some(Ok(usage)) = details("默认", true).devices else {
        panic!("device ranking expected")
    };
    assert_eq!(usage.today.sources[0].label, "MacBook");
    assert_eq!(usage.today.sources[0].mac.as_deref(), Some("a1:b2"));
    assert_eq!(usage.today.sources[0].total(), 3);
    assert_eq!(usage.today.missed.total(), 7);
    assert!(usage.week.sources.is_empty());
    assert_eq!(usage.week.missed.total(), 11);

    fs::write(fixture.directory.join("broken"), "").unwrap();
    let failed = details("默认", true).devices;
    assert!(matches!(failed, Some(Err(text)) if text.contains("设备流量暂不可读")));
}
