use ratatui::Terminal;
use ratatui::backend::TestBackend;

use super::*;
use crate::app::Input;
use crate::backend::Kind;
use crate::backend::{
    DashboardLocal, DeviceUsage, Failure, Node, Query, Reply, SubscriptionDetails, Subscriptions,
    Traffic, UsageRanking, UsageSource, VpnPhase,
};

fn screen(size: (u16, u16), app: &App) -> String {
    let mut terminal = Terminal::new(TestBackend::new(size.0, size.1)).unwrap();
    terminal
        .draw(|frame| {
            render(frame, app);
        })
        .unwrap();
    terminal.backend().to_string()
}

fn local_summary() -> Result<Reply, Failure> {
    Ok(Reply::Data(Data::Dashboard(DashboardLocal {
        active: true,
        mihomo: true,
        available_kib: Some(20_480),
        subscription: "primary".into(),
    })))
}

#[test]
fn overview_shows_available_fields_and_preserves_the_vpn_entry() {
    let mut app = App::new(page(0));
    app.refresh();
    app.completed(Kind::Read(Query::Dashboard), local_summary());
    let partial = screen((36, 10), &app);
    assert!(partial.contains("当前订阅 primary"), "{partial}");
    assert!(partial.contains("节点 读取中"), "{partial}");
    app.completed(
        Kind::Read(Query::VpnStatus),
        Ok(Reply::Data(Data::VpnStatus(VpnPhase::Connected))),
    );
    app.completed(
        Kind::Read(Query::ProxySelection),
        Ok(Reply::Data(Data::ProxySelection(ProxySelection {
            node: Some("node-one".into()),
            mode: SelectionMode::Auto,
        }))),
    );
    let compact = screen((36, 10), &app);
    let desktop = screen((80, 24), &app);
    for summary in [&compact, &desktop] {
        for expected in ["内网 VPN 已连接", "V 管理", "当前订阅", "primary", "Q 退出"]
        {
            assert!(summary.contains(expected), "{summary}");
        }
    }
    assert!(
        compact.contains("1 概览 2 节点 3 订阅 4 诊断 5 更多"),
        "{compact}"
    );
    assert!(compact.contains("分流 已启用  Mihomo 运行中"), "{compact}");
    assert!(compact.contains("节点 自动 node-one"), "{compact}");
    assert!(
        desktop
            .lines()
            .any(|row| row.contains("node-one") && row.contains("自动")),
        "{desktop}"
    );

    assert!(
        desktop.lines().any(|row| row.contains("已启用")
            && row.contains("运行中")
            && row.matches("━▶").count() == 2
            && row.contains("node-one")),
        "{desktop}"
    );
    app.input(Input::Refresh);
    app.completed(Kind::Read(Query::Dashboard), local_summary());
    app.completed(Kind::Read(Query::VpnStatus), Err("offline".into()));
    app.completed(Kind::Read(Query::ProxySelection), Err("offline".into()));
    let cached = screen((36, 10), &app);
    assert!(
        cached.contains("内网 VPN 上次读取 已连接  V 管理"),
        "{cached}"
    );
    assert!(cached.contains("节点 上次读取 自动 node-one"), "{cached}");
}

#[test]
fn node_status_and_delay_remain_visible_beside_a_long_name() {
    let mut app = App::new(page(1));
    app.input(Input::ProviderNodes);
    app.refresh();
    app.completed(
        Kind::Read(Query::Nodes),
        Ok(Reply::Data(Data::Nodes(NodeList {
            snapshot: "ordered".into(),
            nodes: (0..30)
                .map(|index| Node {
                    label: format!("node-{index}{}", "长".repeat(64)),
                    alive: true,
                    delay_ms: Some(200),
                    delay_at: None,
                })
                .collect(),
        }))),
    );
    app.completed(
        Kind::Read(Query::ProxySelection),
        Ok(Reply::Data(Data::ProxySelection(ProxySelection {
            node: Some("node-zero".into()),
            mode: SelectionMode::Fixed,
        }))),
    );
    let initial = screen((36, 10), &app);
    assert!(initial.contains("当前节点 固定 node-zero"), "{initial}");
    assert!(
        initial
            .lines()
            .any(|row| row.contains("node-0") && row.contains("可用") && row.contains("200 ms")),
        "{initial}"
    );
    app.input(Input::LastRow);
    assert!(screen((36, 10), &app).contains("node-29"));
    app.input(Input::Enter);
    let confirmation = screen((36, 10), &app);
    assert!(confirmation.contains("Enter 确认"), "{confirmation}");
    assert!(confirmation.contains("node-29"), "{confirmation}");
}

#[test]
fn subscriptions_and_small_terminal_have_readable_screens() {
    let mut app = App::new(page(2));
    let backup = format!("backup{}末尾", "长".repeat(24));
    app.refresh();
    app.completed(
        Kind::Read(Query::Subscriptions),
        Ok(Reply::Data(Data::Subscriptions(Subscriptions {
            active: "primary".into(),
            profiles: vec!["primary".into(), backup],
            summaries: vec![],
        }))),
    );
    let summary = screen((36, 10), &app);
    assert!(summary.contains("当前 primary"), "{summary}");
    assert!(summary.contains("backup"), "{summary}");
    app.input(Input::NextRow);
    app.input(Input::RemoveSubscription);
    let confirmation = screen((36, 10), &app);
    for expected in ["删除备用订阅？", "backup", "末尾", "Enter 确认"] {
        assert!(confirmation.contains(expected), "{confirmation}");
    }
    assert!(screen((25, 5), &app).contains('Q'));
}

#[test]
fn the_nodes_tab_starts_with_groups_and_can_open_the_provider_list() {
    let mut app = App::new(Page::Nodes);
    assert_eq!(
        app.refresh(),
        crate::app::Effect::Submit(crate::backend::Request::Read(Query::NodeGroups))
    );
    app.completed(Kind::Read(Query::NodeGroups), Err("无法读取分组".into()));
    let unavailable = screen((36, 10), &app);
    assert!(unavailable.contains("L 订阅节点"), "{unavailable}");
    assert_eq!(
        app.input(Input::ProviderNodes),
        crate::app::Effect::Submit(crate::backend::Request::Read(Query::Nodes))
    );
    app.completed(Kind::Read(Query::Nodes), Err("主订阅暂无节点".into()));
    let unavailable = screen((36, 10), &app);
    assert!(unavailable.contains("B 分组"), "{unavailable}");
}

#[test]
fn diagnostics_show_memory_and_session_history() {
    let mut app = App::new(page(3));
    app.refresh();
    app.completed(Kind::Read(Query::Dashboard), local_summary());
    let before = screen((36, 10), &app);
    assert!(before.contains("路由器可用内存 20.0 MiB"), "{before}");
    assert!(before.contains("尚未运行"), "{before}");
    app.input(Input::Enter);
    app.completed(
        Kind::Run,
        Ok(Reply::Command {
            text: "sample diagnostic output".into(),
            success: false,
        }),
    );
    assert!(screen((36, 10), &app).contains("sample diagnostic output"));
    app.input(Input::Cancel);
    let after = screen((36, 10), &app);
    assert!(after.contains("上次诊断 失败"), "{after}");
    assert!(after.contains("查看上次诊断结果"), "{after}");
}

#[test]
fn narrow_vpn_menu_displays_both_actions_and_the_confirmation() {
    let mut app = App::new(Page::Vpn);
    app.refresh();
    app.completed(
        Kind::Read(Query::VpnStatus),
        Ok(Reply::Data(Data::VpnStatus(VpnPhase::Connecting))),
    );
    let menu = screen((36, 10), &app);
    for expected in [
        "内网 VPN 连接中",
        "如需二次验证",
        "连接内网 VPN",
        "断开内网 VPN",
        "Esc 返回",
        "Q 退出",
    ] {
        assert!(menu.contains(expected), "{menu}");
    }
    app.input(Input::NextRow);
    app.input(Input::Enter);
    let confirmation = screen((36, 10), &app);
    assert!(confirmation.contains("断开内网 VPN"), "{confirmation}");
    assert!(confirmation.contains("Enter 确认"), "{confirmation}");
}

#[test]
fn vpn_page_without_a_client_offers_no_actions() {
    let mut app = App::new(Page::Vpn);
    app.refresh();
    app.completed(
        Kind::Read(Query::VpnStatus),
        Ok(Reply::Data(Data::VpnStatus(VpnPhase::NotInstalled))),
    );
    for size in [(80, 24), (36, 10)] {
        let page = screen(size, &app);
        for expected in [
            "内网 VPN 未安装",
            "未安装内网 VPN 客户端",
            "l2tp-ipsec-client",
            "Esc 返回",
        ] {
            assert!(page.contains(expected), "{page}");
        }
        assert!(!page.contains("连接内网 VPN"), "{page}");
    }
    app.input(Input::Enter);
    assert!(!screen((80, 24), &app).contains("Enter 确认"));
}

#[test]
fn command_result_can_reach_rows_and_columns_beyond_the_viewport() {
    let mut app = App::new(page(4));
    app.refresh();
    app.input(Input::Enter);
    let long_result = format!("{}end-of-result", "padding".repeat(18));
    let text = (0..24)
        .map(|line| format!("line-{line}\n"))
        .collect::<String>()
        + &long_result;
    app.completed(
        Kind::Run,
        Ok(Reply::Command {
            text,
            success: false,
        }),
    );
    let initial = screen((38, 12), &app);
    assert!(initial.contains("line-0"));
    assert!(!initial.contains("end-of-result"));
    app.input(Input::LastRow);
    for _ in 0..31 {
        app.input(Input::ColumnRight);
    }
    assert!(screen((38, 12), &app).contains("end-of-result"));
    app.input(Input::ColumnLeft);
    assert!(screen((38, 12), &app).contains("end-of-result"));
    app.input(Input::Cancel);
    assert!(screen((38, 12), &app).contains("Tab"));
}

#[test]
fn subscription_usage_and_expiry_are_visible_on_both_terminal_sizes() {
    let mut app = App::new(Page::Subscriptions);
    let data = Subscriptions {
        active: "primary".into(),
        profiles: vec!["primary".into(), "backup".into()],
        summaries: vec![crate::backend::SubscriptionSummary {
            name: "primary".into(),
            used: "200.00 GiB".into(),
            total: "200.00 GiB".into(),
            expires: Some("2023-11-14".into()),
            exhausted: true,
            expired: true,
        }],
    };
    app.completed(
        Kind::Read(Query::Subscriptions),
        Ok(Reply::Data(Data::Subscriptions(data))),
    );
    for size in [(36, 10), (80, 24)] {
        let actual = screen(size, &app);
        for text in [
            "当前 primary",
            "200/200 GiB",
            "2023-11-14",
            "流量已用完",
            "已到期",
            "backup",
            "统计未知",
            "I 详情",
        ] {
            assert!(actual.contains(text), "{actual}");
        }
    }
}

fn ranking(started: Option<&str>, sources: &[(&str, Option<&str>, u64)]) -> UsageRanking {
    UsageRanking {
        started: started.map(str::to_owned),
        sources: sources
            .iter()
            .map(|&(label, mac, down)| UsageSource {
                label: label.into(),
                mac: mac.map(str::to_owned),
                up: 0,
                down,
            })
            .collect(),
        missed: Traffic { up: 512, down: 512 },
    }
}

fn details_with(devices: Option<Result<Box<DeviceUsage>, String>>) -> App {
    let mut app = App::new(Page::Subscriptions);
    app.completed(
        Kind::Read(Query::Subscriptions),
        Ok(Reply::Data(Data::Subscriptions(Subscriptions {
            active: "primary".into(),
            profiles: vec!["primary".into()],
            summaries: vec![],
        }))),
    );
    app.input(Input::Details);
    let details = SubscriptionDetails {
        updated: "2026-12-09 09:00:00 +0800".into(),
        total: "200 GiB".into(),
        used: "42 GiB".into(),
        remaining: "158 GiB".into(),
        expires: "2027-01-01".into(),
        sampled: None,
        devices,
    };
    app.completed(
        Kind::SubscriptionDetails,
        Ok(Reply::SubscriptionDetails(details)),
    );
    app
}

fn scrolled(app: &mut App, top: usize) -> &mut App {
    app.subscription_details.as_mut().unwrap().top = top;
    app
}

#[test]
fn the_device_ranking_scrolls_into_view_on_both_terminal_sizes() {
    const GIB: u64 = 1 << 30;
    let week = [
        (
            "MacBook-Pro-of-a-very-long-name",
            Some("a1:b2"),
            3 * GIB / 2,
        ),
        ("iPhone", Some("c3:d4"), 300 << 20),
        ("路由器自身", None, 2048),
        ("198.51.100.99", None, 900),
        ("其他来源", None, 10),
        ("Kindle", Some("e5:f6"), 5),
    ];
    let mut app = details_with(Some(Ok(Box::new(DeviceUsage {
        today: ranking(Some("2026-12-08 10:00:00 +0800"), &week[..1]),
        week: ranking(Some("2026-12-08 10:00:00 +0800"), &week),
    }))));
    let top = screen((80, 24), &app);
    for text in [
        "订阅详情 primary",
        "流量统计 未知",
        "按设备（经订阅节点）",
        "统计起点 2026-12-08 10:00:00 +0800",
        "今天",
        "MacBook-Pro-of-a-very-long-name a1:b2",
        "1.50 GiB",
        "J/K 滚动",
    ] {
        assert!(top.contains(text), "{text}\n{top}");
    }
    let bottom = screen((80, 24), scrolled(&mut app, usize::MAX));
    for text in [
        "近 7 天",
        "300.00 MiB",
        "路由器自身",
        "2.00 KiB",
        "其余 1 个来源",
        "5 B",
        "未采到（含直连）",
        "1.00 KiB",
    ] {
        assert!(bottom.contains(text), "{text}\n{bottom}");
    }
    let phone = screen((36, 10), scrolled(&mut app, 0));
    assert!(
        phone.contains("流量统计 未知") && !phone.contains("按设备"),
        "{phone}"
    );
    let phone = screen((36, 10), scrolled(&mut app, 7));
    for text in [
        "按设备（经订阅节点）",
        "今天",
        "  MacBook-Pro-of-a-very-lo… 1.50 GiB",
    ] {
        assert!(phone.contains(text), "{text}\n{phone}");
    }
    let end = screen((36, 10), scrolled(&mut app, usize::MAX));
    assert!(
        end.contains("未采到（含直连）") && end.contains("1.00 KiB"),
        "{end}"
    );
}

#[test]
fn the_device_block_explains_a_missing_ledger_a_failure_and_an_idle_day() {
    let empty = DeviceUsage {
        today: ranking(None, &[]),
        week: ranking(None, &[]),
    };
    let mut app = details_with(Some(Ok(Box::new(empty))));
    let text = screen((80, 24), scrolled(&mut app, usize::MAX));
    assert!(text.contains("暂无记录，Mihomo 重启后开始统计"), "{text}");

    let mut app = details_with(Some(Err("无效的终端面板接口命令。".into())));
    let text = screen((36, 10), scrolled(&mut app, usize::MAX));
    assert!(text.contains("暂不可用：无效的终端面板"), "{text}");

    let idle = DeviceUsage {
        today: ranking(Some("s"), &[]),
        week: ranking(Some("s"), &[("iPhone", None, 1)]),
    };
    let mut app = details_with(Some(Ok(Box::new(idle))));
    let text = screen((80, 24), scrolled(&mut app, usize::MAX));
    assert!(text.contains("暂无经订阅节点的流量"), "{text}");

    let app = details_with(None);
    assert!(!screen((80, 24), &app).contains("按设备"));
}
