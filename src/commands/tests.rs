use super::*;

type Example = (
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
    Option<&'static str>,
);

#[test]
fn the_catalog_matches_the_public_cli_and_only_the_input_adapters() {
    let examples: &[Example] = &[
        ("查看状态", &[], &["status"], None),
        ("启动分流", &[], &["start"], None),
        ("停止分流", &[], &["stop"], None),
        ("查看开机自启", &[], &["autostart", "status"], None),
        ("启用开机自启", &[], &["autostart", "enable"], None),
        ("关闭开机自启", &[], &["autostart", "disable"], None),
        ("订阅和代理组摘要", &[], &["subscription"], None),
        ("订阅详情和流量", &[], &["subscription", "list"], None),
        (
            "订阅名称列表",
            &[],
            &["subscription", "list", "--names"],
            None,
        ),
        (
            "显示订阅 URL（包含凭据）",
            &[],
            &["subscription", "url"],
            None,
        ),
        (
            "新增备用订阅",
            &["备用", "https://example.invalid/?token=a"],
            &["tui-api", "v1", "add-subscription", "备用"],
            Some("https://example.invalid/?token=a"),
        ),
        (
            "替换当前订阅地址",
            &["https://example.invalid/?token=b"],
            &["tui-api", "v1", "set-subscription"],
            Some("https://example.invalid/?token=b"),
        ),
        ("刷新当前订阅", &[], &["subscription", "update"], None),
        (
            "切换已保存订阅",
            &["备用"],
            &["subscription", "use", "备用"],
            None,
        ),
        (
            "重命名当前订阅",
            &["主订阅"],
            &["subscription", "rename", "主订阅"],
            None,
        ),
        (
            "导入订阅统计",
            &["备用", "key 1 0 0 1 2"],
            &["subscription", "import-info", "备用"],
            Some("key 1 0 0 1 2"),
        ),
        (
            "按设备查看代理流量（7 天）",
            &[],
            &["usage", "show", "--days", "7"],
            None,
        ),
        ("查看内存详情", &[], &["memory"], None),
        ("记录一次内存样本", &[], &["memory-log"], None),
        ("查看监控状态", &[], &["monitor", "status"], None),
        ("启动定时内存监控", &[], &["monitor", "start"], None),
        ("停止定时内存监控", &[], &["monitor", "stop"], None),
        ("查看内存监控日志", &[], &["monitor", "log"], None),
        ("连接内网 VPN", &[], &["vpn", "connect"], None),
        ("断开内网 VPN", &[], &["vpn", "disconnect"], None),
        (
            "查看内网 VPN SOCKS 入口",
            &[],
            &["vpn", "socks", "status"],
            None,
        ),
        (
            "开启内网 VPN SOCKS 入口",
            &[],
            &["vpn", "socks", "enable"],
            None,
        ),
        (
            "关闭内网 VPN SOCKS 入口",
            &[],
            &["vpn", "socks", "disable"],
            None,
        ),
        (
            "显示 Clash 客户端配置（含密码）",
            &[],
            &["vpn", "socks", "show"],
            None,
        ),
        ("检查 LAN / WAN 网段", &[], &["check"], None),
        ("网络诊断", &[], &["diagnose"], None),
        ("检查防火墙规则语法", &[], &["render-check"], None),
        ("查看企微机器人动作", &[], &["wecom", "actions"], None),
        (
            "设置企微机器人动作",
            &["vpn.connect", "admin"],
            &["wecom", "actions", "set", "vpn.connect", "admin"],
            None,
        ),
        ("企微自检", &[], &["wecom", "doctor"], None),
        (
            "按完整名称选节点",
            &["备选组 01"],
            &["tui-api", "v1", "select-node-name"],
            Some("备选组 01"),
        ),
        ("查看 CLI 帮助", &[], &["--help"], None),
    ];
    assert_eq!(ACTIONS.len(), examples.len());
    for &(title, values, argv, stdin_line) in examples {
        let request = request(title, values);
        let invocation = request.invocation(Duration::from_secs(8)).unwrap();
        assert_eq!(invocation.argv, argv, "{title}");
        assert_eq!(invocation.stdin_line, stdin_line, "{title}");
    }
}

#[test]
fn writes_and_url_reveal_require_confirmation_and_diagnostics_have_more_time() {
    let normal = Duration::from_secs(8);
    for action in ACTIONS {
        let should_confirm = matches!(
            action.title,
            "启动分流"
                | "停止分流"
                | "启用开机自启"
                | "关闭开机自启"
                | "显示订阅 URL（包含凭据）"
                | "新增备用订阅"
                | "替换当前订阅地址"
                | "刷新当前订阅"
                | "切换已保存订阅"
                | "重命名当前订阅"
                | "导入订阅统计"
                | "记录一次内存样本"
                | "启动定时内存监控"
                | "停止定时内存监控"
                | "连接内网 VPN"
                | "断开内网 VPN"
                | "开启内网 VPN SOCKS 入口"
                | "关闭内网 VPN SOCKS 入口"
                | "显示 Clash 客户端配置（含密码）"
                | "按完整名称选节点"
                | "设置企微机器人动作"
        );
        assert_eq!(action.confirm, should_confirm, "{}", action.title);
        assert_eq!(
            action.is_read(),
            !should_confirm
                || matches!(
                    action.title,
                    "显示订阅 URL（包含凭据）" | "显示 Clash 客户端配置（含密码）"
                ),
            "{}",
            action.title
        );
    }
    let status = request("查看状态", &[]);
    assert_eq!(status.invocation(normal).unwrap().deadline, Some(normal));
    for title in ["订阅详情和流量", "网络诊断"] {
        let command = request(title, &[]);
        assert!(command.invocation(normal).unwrap().deadline.unwrap() > normal);
    }
    let start = request("启动分流", &[]);
    assert_eq!(start.invocation(normal).unwrap().deadline, None);
}

#[test]
fn single_line_input_uses_a_byte_bound_and_keeps_allowed_stats_separators() {
    let read = Duration::from_secs(8);
    let max = "汉".repeat(1365) + "a";
    let maximum = request("替换当前订阅地址", &[&max]);
    assert_eq!(
        maximum.invocation(read).unwrap().stdin_line,
        Some(max.as_str())
    );
    for invalid in [max + "a", "a\0b".into(), "a\rb".into(), "a\nb".into()] {
        let command = request("替换当前订阅地址", &[&invalid]);
        assert!(command.invocation(read).is_err());
    }
    let stats = request("导入订阅统计", &["备用", "key\t1 0 0 1 2"]);
    assert_eq!(
        stats.invocation(read).unwrap().stdin_line,
        Some("key\t1 0 0 1 2")
    );
}

fn request(title: &str, values: &[&str]) -> CommandRequest {
    let action = ACTIONS
        .iter()
        .position(|action| action.title == title)
        .unwrap();
    CommandRequest {
        action,
        values: values.iter().map(|value| (*value).to_owned()).collect(),
    }
}

#[test]
fn vpn_socks_actions_are_listed_and_showing_the_password_needs_confirmation() {
    let action = |verb| &ACTIONS[action_index(&["vpn", "socks", verb])];
    assert!(action("status").is_read() && !action("status").confirm);
    assert!(!action("enable").is_read() && action("enable").confirm);
    assert!(!action("disable").is_read() && action("disable").confirm);
    let show = action("show");
    assert!(show.is_read() && show.confirm);
    assert!(show.title.contains("含密码"));
    for verb in ["status", "enable", "disable", "show"] {
        assert_eq!(action(verb).group, "内网 VPN");
    }
}
