use serde_json::json;

use super::*;

#[test]
fn accepts_only_loopback_and_no_header_control_characters() {
    for controller in [
        "192.168.1.1:9090",
        "127.0.0.1:65536",
        "[::1]:0",
        "127.0.0.1:9090/@host",
        "127.0.0.1:-1",
        "127.0.0.1:",
    ] {
        assert!(Controller::from_value(&json!({"external-controller": controller})).is_err());
    }
    for secret in [json!("key\r\nHeader: value"), json!("key\0"), json!(123)] {
        assert!(
            Controller::from_value(
                &json!({"external-controller": "127.0.0.1:9090", "secret": secret})
            )
            .is_err()
        );
    }
    let controller =
        Controller::from_value(&json!({"external-controller": "[::1]:9090", "secret": "key"}))
            .unwrap();
    assert_eq!(controller.address, "[::1]:9090");
}

#[test]
fn masks_labels_containing_any_provider_secrets_and_connection_details() {
    let config = json!({"secret": "secret-key", "proxy-providers": {"a": {"url":"hidden-url"}},
        "proxies": [{"server": "hidden-local-host"}]});
    let nodes = [
        json!({"server": "hidden-provider-host", "port": 12345, "password": "hidden-password", "uuid": "hidden-uuid", "url": "hidden-provider-url"}),
    ];
    let values = labels::PrivateLabels::new(&config, &nodes);
    for name in [
        "some secret-key",
        "hidden-url",
        "hidden-local-host",
        "hidden-provider-host",
        "some hidden-password",
        "hidden-uuid",
        "hidden-provider-url",
        "12345",
        "test https://random.example/",
        "unknown.example:1111",
        "node 192.0.2.7",
        "node 2001:db8::7",
        "node 2001:db8:0:0:0:0:0:7",
        "[::1]:80",
        "node 624ff1f8-c0cf-413f-9e5a-497ef394e199",
    ] {
        assert_eq!(values.label(name), "[已隐藏]", "{name}");
    }
    for name in [
        "常用节点",
        "Example",
        "port 12345",
        "slow.2",
        "x9999.9.8.7",
        "香港 [01]",
        "[DE] 普通节点",
        "日本 [A:B]",
    ] {
        assert_eq!(values.label(name), name);
    }
    assert_eq!(values.line_label("ok\nline\r"), "ok?line?");
    assert_eq!(values.line_label("ok\0suffix"), "[已隐藏]");
}

#[test]
fn dashboard_reports_the_live_node_independently_from_the_fixed_preference() {
    let config = json!({"secret": "private-token"});
    for (group, expected_node, expected_mode) in [
        (json!({"now": "Tokyo", "fixed": ""}), "Tokyo", "auto"),
        (json!({"now": "Tokyo", "fixed": "Osaka"}), "Tokyo", "fixed"),
        (
            json!({"now": "private-token Tokyo", "type": "Selector"}),
            "[已隐藏]",
            "fixed",
        ),
        (json!({"now": "Osaka"}), "Osaka", "unknown"),
    ] {
        let group: GroupSelection = serde_json::from_value(group).unwrap();
        let encoded = serde_json::to_value(group.selection(&config, None)).unwrap();
        assert_eq!(
            encoded,
            json!({"node": expected_node, "mode": expected_mode})
        );
    }
    let long: GroupSelection =
        serde_json::from_value(json!({"now": "x".repeat(MAX_NODE_NAME_BYTES + 1), "fixed": ""}))
            .unwrap();
    assert_eq!(
        serde_json::to_value(long.selection(&config, None)).unwrap(),
        json!({"node": null, "mode": "auto"})
    );
}

#[test]
fn routing_arguments_accept_only_complete_explicit_actions() {
    for action in ["status", "enable", "disable"] {
        let arguments = ["routing", action].map(OsString::from);
        assert!(matches!(parse(&arguments), Ok(Operation::Routing(parsed)) if parsed == action));
    }
    for arguments in [
        vec!["routing"],
        vec!["routing", "start"],
        vec!["routing", "enable", "extra"],
    ] {
        let arguments: Vec<_> = arguments.into_iter().map(OsString::from).collect();
        assert!(parse(&arguments).is_err());
    }
}

#[test]
fn pipes_enforce_one_bounded_unicode_name_and_index_validation() {
    assert_eq!(
        read_stdin_name("东京地区 A\n".as_bytes()).unwrap(),
        "东京地区 A"
    );
    for invalid in ["missing newline", "blank\nline\n", "invalid\0\n", "\n"] {
        assert!(read_stdin_name(invalid.as_bytes()).is_err());
    }
    assert!(read_stdin_name(format!("{}\n", "a".repeat(4097)).as_bytes()).is_err());
    assert!(valid_snapshot(&"a".repeat(64)));
    assert!(!valid_snapshot(&"A".repeat(64)));
    assert!(!valid_selection("normal\0suffix"));
    let arguments = |values: [&str; 3]| values.map(OsString::from);
    assert!(NodeCommand::parse(&arguments(["select-index", &"a".repeat(64), "12345678"])).is_err());
    assert!(NodeCommand::parse(&arguments(["select-index", "token", "1"])).is_err());
    let error = run(&arguments(["router-nodes", "relative", "list"])).unwrap_err();
    assert_eq!(error, "路由器根目录必须是绝对路径。");
}
