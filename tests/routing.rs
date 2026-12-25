mod common;

use common::{Controller, Reply};
use std::fs;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn status_distinguishes_activation_from_manual_override_without_writing_or_leaking_names() {
    let root = std::env::temp_dir().join(format!("wrt-routing-status-{}", std::process::id()));
    fs::create_dir_all(root.join("etc/mihomo")).unwrap();
    let mode = Arc::new(AtomicUsize::new(0));
    let controller = Controller::start("", {
        let mode = mode.clone();
        move |request| match request.target.as_str() {
            "/proxies/PROXY" => Reply::ok(match mode.load(Ordering::SeqCst) {
                0 => r#"{"type":"URLTest","now":"private-label","fixed":""}"#,
                1 => {
                    r#"{"type":"Selector","now":"private-label","all":["WRT-AUTO","private-label"]}"#
                }
                _ => r#"{"type":"Selector","now":"WRT-AUTO","all":["WRT-AUTO","private-label"]}"#,
            }),
            "/proxies/WRT-AUTO" => {
                Reply::ok(r#"{"type":"Selector","now":"private-label","all":["private-label"]}"#)
            }
            _ => Reply::status(404),
        }
    });
    fs::write(
        root.join("etc/mihomo/config.json"),
        format!(r#"{{"external-controller":"{}"}}"#, controller.address()),
    )
    .unwrap();
    let status = || {
        let output = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
            .arg("--router-root")
            .arg(&root)
            .args(["nodes", "routing", "status"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains("private-label"));
        text
    };
    assert!(status().contains("未启用"));
    assert!(controller.requests().is_empty());
    std::os::unix::fs::symlink("mihomo/config.json", root.join("etc/wrt-proxy-routing")).unwrap();
    assert!(status().contains("未启用"));
    fs::remove_file(root.join("etc/wrt-proxy-routing")).unwrap();
    fs::write(root.join("etc/wrt-proxy-routing"), b"1\n").unwrap();
    assert!(status().contains("未就绪"));
    mode.store(1, Ordering::SeqCst);
    assert!(status().contains("手动固定"));
    mode.store(2, Ordering::SeqCst);
    assert!(status().contains("自动选择"));
    assert!(controller.requests().iter().all(|r| r.method == "GET"));
    fs::remove_dir_all(root).unwrap();
}
