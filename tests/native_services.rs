use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Router(PathBuf);

impl Router {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "wrt-proxy-services-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        for path in ["bin", "etc/init.d", "var/run"] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        Self(root)
    }

    fn executable(&self, path: &str, script: &str) {
        let file = self.0.join(path);
        fs::write(&file, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let system_path = std::env::var_os("PATH").unwrap_or_default();
        let paths = std::env::join_paths(
            std::iter::once(self.0.join("bin")).chain(std::env::split_paths(&system_path)),
        )
        .unwrap();
        Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
            .arg("--router-root")
            .arg(&self.0)
            .args(args)
            .env("PATH", paths)
            .env("SERVICE_FIXTURE", &self.0)
            .output()
            .unwrap()
    }
}

impl Drop for Router {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn failure(output: Output, message: &str) {
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_eq!(String::from_utf8(output.stderr).unwrap().trim(), message);
}

#[test]
fn vpn_never_dials_during_another_operation_or_on_an_unreadable_status() {
    let router = Router::new();
    router.executable(
        "bin/ubus",
        r#"
printf '%s\n' "$3" >> "$SERVICE_FIXTURE/rpc"
printf '%s' 'private-backend-value'
"#,
    );
    failure(
        router.run(&["vpn", "connect"]),
        "未安装内网 VPN 客户端 l2tp-ipsec-client。",
    );
    assert!(!router.0.join("rpc").exists());
    router.executable("etc/init.d/l2tp-ipsec-client", "exit 1");
    let lock_file = router.0.join("var/run/wrt-proxy-vpn.lock");
    let lock = File::create(lock_file).unwrap();
    // SAFETY: the file remains open across the subprocess while holding this lock.
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    failure(
        router.run(&["vpn", "connect"]),
        "已有内网 VPN 操作正在执行。",
    );
    let rpc = router.0.join("rpc");
    assert!(!rpc.exists());
    drop(lock);

    failure(router.run(&["vpn", "connect"]), "无法读取内网 VPN 状态。");
    assert_eq!(fs::read_to_string(&rpc).unwrap(), "status\n");
    failure(
        router.run(&["vpn", "disconnect"]),
        "内网 VPN 操作未完成，请查看管理页的连接日志。",
    );
    assert_eq!(fs::read_to_string(rpc).unwrap(), "status\nstop\n");
}

#[test]
fn autostart_checks_that_the_boot_flag_matches_the_request() {
    let router = Router::new();
    failure(
        router.run(&["autostart", "status"]),
        "找不到 wrt-proxy 开机服务。",
    );
    router.executable(
        "etc/init.d/wrt-proxy",
        r#"
case "$1" in
    enable) exit 0 ;;
    disable) printf '%s\n' 'private-backend-value' >&2; exit 1 ;;
    enabled) exit 1 ;;
    *) exit 9 ;;
esac
"#,
    );
    failure(router.run(&["autostart", "enable"]), "开机自启未成功启用。");
    failure(
        router.run(&["autostart", "disable"]),
        "无法更新开机自启设置。",
    );
    router.executable("etc/init.d/wrt-proxy", "exit 0");
    failure(
        router.run(&["autostart", "disable"]),
        "开机自启仍处于启用状态。",
    );
}

/// A boot script that reads the autostart-off flag, with its rc.d link as a plain file.
const FLAG_AWARE_SCRIPT: &str = r#"
# Reads /etc/wrt-proxy-autostart-off at boot, as the released script does.
case "$1" in
    enable) : > "$SERVICE_FIXTURE/rc-enabled" ;;
    disable) rm -f "$SERVICE_FIXTURE/rc-enabled" ;;
    enabled) test -f "$SERVICE_FIXTURE/rc-enabled" ;;
    *) exit 9 ;;
esac
"#;

fn success(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap().trim().into()
}

#[test]
fn autostart_off_is_a_flag_while_the_boot_script_stays_enabled() {
    let router = Router::new();
    router.executable("etc/init.d/wrt-proxy", FLAG_AWARE_SCRIPT);
    let flag = router.0.join("etc/wrt-proxy-autostart-off");
    let boot_enabled = router.0.join("rc-enabled");

    assert_eq!(
        success(router.run(&["autostart", "enable"])),
        "AUTOSTART=enabled"
    );
    assert!(boot_enabled.exists() && !flag.exists());

    assert_eq!(
        success(router.run(&["autostart", "disable"])),
        "AUTOSTART=disabled"
    );
    assert!(boot_enabled.exists() && flag.exists());
    assert_eq!(
        success(router.run(&["autostart", "status"])),
        "AUTOSTART=disabled"
    );

    assert_eq!(
        success(router.run(&["autostart", "enable"])),
        "AUTOSTART=enabled"
    );
    assert!(boot_enabled.exists() && !flag.exists());
}

#[test]
fn autostart_disabled_by_an_older_release_stays_off_with_the_boot_script_enabled() {
    let router = Router::new();
    router.executable("etc/init.d/wrt-proxy", FLAG_AWARE_SCRIPT);
    let flag = router.0.join("etc/wrt-proxy-autostart-off");

    assert_eq!(
        success(router.run(&["autostart", "status"])),
        "AUTOSTART=disabled"
    );
    assert_eq!(
        success(router.run(&["autostart", "disable"])),
        "AUTOSTART=disabled"
    );
    assert!(router.0.join("rc-enabled").exists() && flag.exists());
    assert_eq!(
        fs::metadata(&flag).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn autostart_disable_turns_off_a_boot_script_that_ignores_the_flag() {
    let router = Router::new();
    router.executable(
        "etc/init.d/wrt-proxy",
        &FLAG_AWARE_SCRIPT.replace("/etc/wrt-proxy-autostart-off", "nothing"),
    );
    router.executable("rc-enabled", "");

    assert_eq!(
        success(router.run(&["autostart", "disable"])),
        "AUTOSTART=disabled"
    );
    assert!(!router.0.join("rc-enabled").exists());
    assert_eq!(
        success(router.run(&["autostart", "enable"])),
        "AUTOSTART=enabled"
    );
}

#[test]
fn autostart_changes_update_the_first_boot_script_and_nothing_else() {
    const CURRENT: &[u8] = include_bytes!("../src/core/wrt-proxy.init");
    const FIRST: &[u8] = include_bytes!("../src/core/wrt-proxy.v1.init");
    let router = Router::new();
    let script = router.0.join("etc/init.d/wrt-proxy");
    let install = |content: &[u8]| {
        fs::write(&script, content).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    };

    install(FIRST);
    router.run(&["autostart", "status"]);
    assert_eq!(fs::read(&script).unwrap(), FIRST);
    router.run(&["autostart", "disable"]);
    assert_eq!(fs::read(&script).unwrap(), CURRENT);
    assert_eq!(
        fs::metadata(&script).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert!(
        String::from_utf8_lossy(CURRENT).contains("[ -e /etc/wrt-proxy-autostart-off ]"),
        "the boot script must read the flag"
    );

    let hand_edited = [FIRST, b"# local edit\n"].concat();
    install(&hand_edited);
    router.run(&["autostart", "enable"]);
    assert_eq!(fs::read(&script).unwrap(), hand_edited);
}
