use super::*;
use crate::backend::{Failure, Node, NodeList, Subscriptions};
use crate::commands::MAX_FIELD_BYTES;
use crate::core::outcome::Recoverable;

fn dashboard() -> Reply {
    Reply::Data(Data::Dashboard(DashboardLocal {
        active: true,
        mihomo: true,
        available_kib: Some(12),
        subscription: "默认".into(),
    }))
}

fn provider_nodes() -> App {
    let mut app = App::new(Page::Nodes);
    app.input(Input::ProviderNodes);
    app
}

fn nodes() -> Reply {
    Reply::Data(Data::Nodes(NodeList {
        snapshot: "snapshot".into(),
        nodes: vec![
            Node {
                label: "节点 01".into(),
                alive: true,
                delay_ms: Some(12),
                delay_at: None,
            },
            Node {
                label: "节点 02".into(),
                alive: false,
                delay_ms: None,
                delay_at: None,
            },
        ],
    }))
}

fn subscriptions() -> Reply {
    Reply::Data(Data::Subscriptions(Subscriptions {
        active: "默认".into(),
        profiles: vec!["默认".into(), "备用".into()],
        summaries: vec![],
    }))
}

#[test]
fn dashboard_keeps_successful_fields_and_marks_prior_reads_on_failure() {
    let mut app = App::new(Page::Overview);
    assert_eq!(app.refresh(), Effect::LoadOverview);
    assert_eq!(
        app.completed(Kind::Read(Query::Dashboard), Ok(dashboard())),
        Effect::Redraw
    );
    assert!(matches!(app.dashboard.local, Reading::Fresh(ref local) if local.active));
    assert_eq!(
        app.completed(
            Kind::Read(Query::VpnStatus),
            Ok(Reply::Data(Data::VpnStatus(VpnPhase::Connected)))
        ),
        Effect::Redraw
    );
    app.completed(
        Kind::Read(Query::ProxySelection),
        Err("controller unreachable".into()),
    );
    assert!(matches!(app.dashboard.proxy, Reading::Unknown));

    assert_eq!(app.input(Input::Refresh), Effect::LoadOverview);
    app.completed(Kind::Read(Query::Dashboard), Ok(dashboard()));
    assert!(matches!(
        app.dashboard.vpn,
        Reading::Loading(Some(VpnPhase::Connected))
    ));
    app.completed(
        Kind::Read(Query::VpnStatus),
        Err("status unavailable".into()),
    );
    assert!(matches!(
        app.dashboard.vpn,
        Reading::Stale(VpnPhase::Connected)
    ));
    assert!(matches!(app.dashboard.local, Reading::Fresh(ref local) if local.active));
    assert_eq!(app.input(Input::Visit(Page::More)), Effect::CancelRead);
    assert_eq!(app.input(Input::Refresh), Effect::None);
}

#[test]
fn vpn_actions_reuse_confirmed_commands_and_refresh_the_actual_phase() {
    let mut app = App::new(Page::Overview);
    app.refresh();
    assert_eq!(
        app.input(Input::OpenVpn),
        Effect::Submit(Request::Read(Query::VpnStatus))
    );
    assert_eq!(app.input(Input::PreviousBlock), Effect::None);
    assert_eq!(app.input(Input::Enter), Effect::Redraw);
    assert!(matches!(app.body, Body::CommandForm(_)));
    app.input(Input::Cancel);
    app.input(Input::LastRow);
    app.input(Input::Enter);
    assert_eq!(
        app.input(Input::Enter),
        Effect::Submit(Request::Run(CommandRequest {
            action: action_index(&["vpn", "disconnect"]),
            values: vec![],
        }))
    );
    assert_eq!(
        app.completed(
            Kind::Run,
            Ok(Reply::Command {
                text: "accepted".into(),
                success: true,
            })
        ),
        Effect::Submit(Request::Read(Query::VpnStatus))
    );
    assert!(matches!(app.body, Body::Vpn { cursor: 1 }));
    app.completed(
        Kind::Read(Query::VpnStatus),
        Ok(Reply::Data(Data::VpnStatus(VpnPhase::Disconnecting))),
    );
    assert!(matches!(
        app.dashboard.vpn,
        Reading::Fresh(VpnPhase::Disconnecting)
    ));
    assert_eq!(app.input(Input::Cancel), Effect::LoadOverview);
    assert_eq!(app.page, Page::Overview);
}

#[test]
fn diagnostics_cache_the_result_in_memory_and_refresh_without_running_it() {
    let mut app = App::new(Page::Overview);
    assert_eq!(
        app.input(Input::Visit(Page::Diagnostics)),
        Effect::Submit(Request::Read(Query::Dashboard))
    );
    assert_eq!(
        app.completed(Kind::Read(Query::Dashboard), Ok(dashboard())),
        Effect::Redraw
    );
    assert!(app.diagnostic.is_none());
    assert_eq!(app.input(Input::LastRow), Effect::Redraw);
    assert_eq!(app.input(Input::Enter), Effect::Redraw);
    assert!(app.is_editing());
    assert_eq!(
        app.input(Input::Paste("example.com".into())),
        Effect::Redraw
    );
    assert!(matches!(
        app.input(Input::Enter),
        Effect::Submit(Request::RouteMatch(_))
    ));
    assert_eq!(app.input(Input::Cancel), Effect::CancelRead);
    assert!(matches!(app.body, Body::Diagnostics { cursor: 1 }));
    assert_eq!(app.input(Input::FirstRow), Effect::Redraw);
    assert!(matches!(
        app.input(Input::Enter),
        Effect::Submit(Request::Run(_))
    ));
    app.completed(
        Kind::Run,
        Ok(Reply::Command {
            text: "check complete".into(),
            success: true,
        }),
    );
    assert!(matches!(app.body, Body::DiagnosticResult));
    assert_eq!(app.input(Input::Refresh), Effect::None);
    app.input(Input::Cancel);
    assert_eq!(
        app.input(Input::Refresh),
        Effect::Submit(Request::Read(Query::Dashboard))
    );
    assert_eq!(app.input(Input::NextRow), Effect::Redraw);
    assert_eq!(app.input(Input::Enter), Effect::Redraw);
    assert!(matches!(app.body, Body::DiagnosticResult));
    assert_eq!(
        app.diagnostic.as_ref().unwrap().report.text,
        "check complete"
    );
}

#[test]
fn node_selection_needs_confirmation_and_uses_the_snapshot_and_index() {
    let mut app = provider_nodes();
    app.completed(Kind::Read(Query::Nodes), Ok(nodes()));
    assert_eq!(app.input(Input::NextRow), Effect::Redraw);
    assert_eq!(app.input(Input::Enter), Effect::Redraw);
    assert_eq!(app.input(Input::Refresh), Effect::None);
    assert_eq!(app.input(Input::Cancel), Effect::Redraw);
    assert_eq!(app.input(Input::NextRow), Effect::Redraw);
    assert_eq!(app.input(Input::Enter), Effect::Redraw);
    let Body::Ready {
        activity: ListActivity::Confirm(confirmation),
        ..
    } = &app.body
    else {
        panic!("confirmation expected");
    };
    assert!(confirmation.label.contains("节点 02"));
    assert_eq!(
        app.input(Input::Enter),
        Effect::Submit(Request::Write(Change::SelectNode {
            snapshot: "snapshot".into(),
            index: 1
        }))
    );
    assert_eq!(app.input(Input::Enter), Effect::None);
    assert_eq!(
        app.completed(Kind::Write, Ok(Reply::Changed("已切换".into()))),
        Effect::Submit(Request::Read(Query::Nodes))
    );
    app.completed(Kind::Read(Query::Nodes), Ok(nodes()));
    assert_eq!(app.feedback.as_ref().unwrap().text, "已切换");
    assert_eq!(app.feedback.as_ref().unwrap().outcome, Outcome::Applied);
}

#[test]
fn auto_node_respects_a_quit_requested_during_the_write() {
    let mut app = provider_nodes();
    app.completed(Kind::Read(Query::Nodes), Ok(nodes()));
    app.input(Input::FirstRow);
    assert_eq!(app.input(Input::Enter), Effect::Redraw);
    assert_eq!(
        app.input(Input::Enter),
        Effect::Submit(Request::Write(Change::AutoNode))
    );
    assert_eq!(app.input(Input::Quit), Effect::Redraw);
    assert_eq!(
        app.completed(Kind::Write, Ok(Reply::Changed("已恢复".into()))),
        Effect::Exit
    );
}

#[test]
fn a_failure_that_only_mentions_the_rollback_is_not_reported_as_rolled_back() {
    let mut app = App::new(Page::Subscriptions);
    app.completed(Kind::Read(Query::Subscriptions), Ok(subscriptions()));
    app.input(Input::LastRow);
    app.input(Input::Enter);
    app.input(Input::Enter);

    app.completed(
        Kind::Write,
        Err("切换失败\n已恢复更新前的订阅文件。".into()),
    );

    assert_eq!(app.feedback.as_ref().unwrap().outcome, Outcome::Failed);
}

#[test]
fn subscription_failure_keeps_rollback_visible_when_refresh_also_fails() {
    let mut app = App::new(Page::Subscriptions);
    app.completed(Kind::Read(Query::Subscriptions), Ok(subscriptions()));
    assert_eq!(app.input(Input::Enter), Effect::None);
    assert_eq!(app.input(Input::LastRow), Effect::Redraw);
    app.input(Input::Enter);
    assert_eq!(
        app.input(Input::Enter),
        Effect::Submit(Request::Write(Change::UseSubscription("备用".into())))
    );
    assert_eq!(
        app.completed(
            Kind::Write,
            Err(Failure {
                text: "切换失败\n已恢复更新前的订阅文件。".into(),
                recoverable: Some(Recoverable::SubscriptionRolledBack),
            })
        ),
        Effect::Submit(Request::Read(Query::Subscriptions))
    );
    assert_eq!(app.feedback.as_ref().unwrap().outcome, Outcome::RolledBack);
    app.completed(Kind::Read(Query::Subscriptions), Err("接口不可用".into()));
    let feedback = app.feedback.as_ref().unwrap();
    assert!(feedback.text.contains("已恢复"));
    assert!(feedback.text.contains("接口不可用"));
    assert_eq!(feedback.outcome, Outcome::RolledBack);
    assert_eq!(app.input(Input::Enter), Effect::None);
    assert_eq!(
        app.input(Input::Refresh),
        Effect::Submit(Request::Read(Query::Subscriptions))
    );
}

#[test]
fn subscription_details_retry_the_selected_profile_and_cancel_on_navigation() {
    let mut app = App::new(Page::Subscriptions);
    app.completed(Kind::Read(Query::Subscriptions), Ok(subscriptions()));
    app.input(Input::NextRow);

    let read = Effect::Submit(Request::SubscriptionDetails {
        name: "备用".into(),
        active: false,
    });
    assert_eq!(app.input(Input::Details), read);
    app.completed(Kind::SubscriptionDetails, Err("读取暂时失败".into()));
    let panel = app.subscription_details.as_ref().unwrap();
    assert!(matches!(&panel.state, DetailsState::Failed(text) if text == "读取暂时失败"));
    assert_eq!(app.input(Input::Refresh), read);
    assert!(matches!(
        app.subscription_details.as_ref().unwrap().state,
        DetailsState::Loading
    ));
    app.completed(Kind::SubscriptionDetails, Ok(subscriptions()));
    let panel = app.subscription_details.as_ref().unwrap();
    assert!(matches!(&panel.state, DetailsState::Failed(text) if text == "后端未返回订阅详情。"));

    assert_eq!(app.input(Input::Refresh), read);
    assert_eq!(app.input(Input::Cancel), Effect::CancelRead);
    assert!(matches!(app.body, Body::Ready { cursor: 1, .. }));
    assert_eq!(app.input(Input::Details), read);
    assert_eq!(
        app.input(Input::Visit(Page::Overview)),
        Effect::LoadOverview
    );
    assert!(app.subscription_details.is_none());
}

#[test]
fn invalid_replies_cannot_silently_discard_errors() {
    let mut app = provider_nodes();
    app.completed(
        Kind::Read(Query::Nodes),
        Ok(Reply::Changed("unexpected".into())),
    );
    assert!(matches!(app.body, Body::Unavailable));
    assert_eq!(app.feedback.as_ref().unwrap().outcome, Outcome::Failed);
    app.completed(Kind::Read(Query::Nodes), Ok(nodes()));
    app.input(Input::Enter);
    app.input(Input::Enter);
    app.completed(Kind::Write, Ok(nodes()));
    assert!(
        app.feedback
            .as_ref()
            .unwrap()
            .text
            .contains("未返回操作结果")
    );
}

#[test]
fn movement_clamps_to_the_list_and_ready_quit_exits() {
    let mut app = provider_nodes();
    app.completed(Kind::Read(Query::Nodes), Ok(nodes()));
    assert_eq!(app.input(Input::PreviousRow), Effect::None);
    assert_eq!(app.input(Input::NextBlock), Effect::Redraw);
    assert_eq!(app.input(Input::NextRow), Effect::None);
    assert_eq!(app.input(Input::PreviousRow), Effect::Redraw);
    assert_eq!(app.input(Input::PreviousBlock), Effect::Redraw);
    assert_eq!(app.input(Input::NextRow), Effect::Redraw);
    assert_eq!(app.input(Input::FirstRow), Effect::Redraw);
    assert_eq!(app.input(Input::Cancel), Effect::None);
    assert_eq!(app.input(Input::Quit), Effect::Exit);
}

fn operation(title: &str) -> (App, usize) {
    let index = ACTIONS
        .iter()
        .position(|action| action.title == title)
        .unwrap();
    let mut app = App::new(Page::More);
    app.refresh();
    for _ in 0..index {
        app.input(Input::NextRow);
    }
    (app, index)
}

#[test]
fn subscription_form_rejects_multiline_input_and_waits_for_confirmation() {
    let (mut app, action) = operation("新增备用订阅");
    assert_eq!(app.input(Input::Enter), Effect::Redraw);
    app.input(Input::Paste("备用\r\n".into()));
    app.input(Input::Enter);
    assert!(app.is_editing());
    assert_eq!(app.input(Input::Paste("a\nb".into())), Effect::Redraw);
    app.input(Input::Paste("https://example.invalid/?token=hidden".into()));
    app.input(Input::Enter);
    assert!(!app.is_editing());
    assert_eq!(app.input(Input::Refresh), Effect::None);
    assert_eq!(
        app.input(Input::Enter),
        Effect::Submit(Request::Run(CommandRequest {
            action,
            values: vec![
                "备用".into(),
                "https://example.invalid/?token=hidden".into()
            ]
        }))
    );
}

#[test]
fn releasing_the_url_requires_confirmation_and_can_be_cancelled() {
    let (mut app, action) = operation("显示订阅 URL（包含凭据）");
    assert_eq!(app.input(Input::Enter), Effect::Redraw);
    assert_eq!(app.input(Input::Cancel), Effect::Redraw);
    assert_eq!(app.input(Input::Enter), Effect::Redraw);
    assert_eq!(
        app.input(Input::Enter),
        Effect::Submit(Request::Run(CommandRequest {
            action,
            values: vec![]
        }))
    );
    app.completed(
        Kind::Run,
        Ok(Reply::Command {
            text: "url-example".into(),
            success: true,
        }),
    );
    assert_eq!(app.input(Input::Refresh), Effect::None);
}

#[test]
fn ordinary_read_results_can_be_refreshed_explicitly() {
    let (mut app, action) = operation("查看状态");
    app.input(Input::Enter);
    app.completed(
        Kind::Run,
        Ok(Reply::Command {
            text: "running".into(),
            success: true,
        }),
    );
    assert_eq!(
        app.input(Input::Refresh),
        Effect::Submit(Request::Run(CommandRequest {
            action,
            values: vec![],
        }))
    );
}

#[test]
fn successful_or_failed_command_results_never_repeat_the_action_when_refreshed() {
    for success in [false, true] {
        let (mut app, cursor) = operation("启动分流");
        app.input(Input::Enter);
        app.input(Input::Enter);
        assert_eq!(
            app.completed(
                Kind::Run,
                Ok(Reply::Command {
                    text: "return\nsecond line".into(),
                    success
                })
            ),
            Effect::Redraw
        );
        assert_eq!(app.input(Input::NextRow), Effect::Redraw);
        assert_eq!(app.input(Input::Refresh), Effect::None);
        assert_eq!(app.input(Input::Cancel), Effect::Redraw);
        assert!(matches!(app.body, Body::Ready { cursor: actual, .. } if actual == cursor));
    }
}

#[test]
fn a_large_clipboard_does_not_submit_a_partial_url() {
    let (mut app, action) = operation("替换当前订阅地址");
    app.input(Input::Enter);
    app.input(Input::Paste("a".repeat(MAX_FIELD_BYTES + 1)));
    assert_eq!(app.input(Input::Enter), Effect::Redraw);
    assert!(app.is_editing());
    app.input(Input::Paste("https://example.invalid/".into()));
    app.input(Input::Enter);
    assert_eq!(
        app.input(Input::Enter),
        Effect::Submit(Request::Run(CommandRequest {
            action,
            values: vec!["https://example.invalid/".into()]
        }))
    );
}

#[test]
fn rejected_clipboard_cannot_submit_a_partial_url_and_can_be_corrected() {
    let (mut app, action) = operation("替换当前订阅地址");
    app.input(Input::Enter);
    app.input(Input::Paste("https://example.invalid/".into()));
    app.input(Input::Character('x'));
    app.input(Input::PasteTooLong);
    assert_eq!(app.input(Input::Enter), Effect::Redraw);
    assert!(app.is_editing());
    app.input(Input::DeletePrevious);
    app.input(Input::Character('q'));
    app.input(Input::Enter);
    assert_eq!(
        app.input(Input::Enter),
        Effect::Submit(Request::Run(CommandRequest {
            action,
            values: vec!["https://example.invalid/q".into()],
        }))
    );
}

#[test]
fn quitting_waits_for_menu_writes_but_can_exit_during_reads() {
    let (mut app, _) = operation("启动分流");
    app.input(Input::Enter);
    assert!(matches!(
        app.input(Input::Enter),
        Effect::Submit(Request::Run(_))
    ));
    assert_eq!(app.input(Input::Quit), Effect::Redraw);
    assert_eq!(
        app.completed(
            Kind::Run,
            Ok(Reply::Command {
                text: "done".into(),
                success: true
            })
        ),
        Effect::Exit
    );
    let (mut app, _) = operation("网络诊断");
    assert!(matches!(
        app.input(Input::Enter),
        Effect::Submit(Request::Run(_))
    ));
    assert_eq!(app.input(Input::Quit), Effect::Exit);
}

#[test]
fn a_probe_failure_keeps_the_previous_delay_and_allows_retry() {
    let mut app = provider_nodes();
    app.completed(Kind::Read(Query::Nodes), Ok(nodes()));
    assert_eq!(app.input(Input::Details), Effect::None);
    app.input(Input::NextRow);
    assert_eq!(app.input(Input::Details), Effect::Redraw);
    let probe = Effect::EnqueueProbe(Request::ProbeNode {
        snapshot: "snapshot".into(),
        index: 0,
    });
    assert_eq!(app.input(Input::Probe), probe);
    assert_eq!(app.input(Input::Probe), Effect::None);

    assert_eq!(
        app.completed(Kind::ProbeNode, Err("测试失败".into())),
        Effect::Redraw
    );
    assert!(matches!(
        &app.details.as_ref().unwrap().latency,
        Latency::Failed(text) if text == "测试失败"
    ));
    assert!(matches!(
        &app.body,
        Body::Ready { data: Data::Nodes(list), .. } if list.nodes[0].delay_ms == Some(12)
    ));
    assert_eq!(app.input(Input::Probe), probe);
    assert_eq!(
        app.completed(Kind::ProbeNode, Ok(Reply::NodeDelay(0))),
        Effect::Redraw
    );
    assert!(matches!(
        &app.details.as_ref().unwrap().latency,
        Latency::Failed(_)
    ));
    assert_eq!(app.input(Input::Probe), probe);
    assert_eq!(
        app.input(Input::Visit(Page::Overview)),
        Effect::LoadOverview
    );
    assert!(app.details.is_none());
}

#[test]
fn a_changed_node_inventory_does_not_restore_the_old_row_index() {
    let mut app = provider_nodes();
    app.completed(Kind::Read(Query::Nodes), Ok(nodes()));
    app.input(Input::NextRow);
    app.input(Input::Visit(Page::Overview));
    app.input(Input::Visit(Page::Nodes));
    app.input(Input::ProviderNodes);
    let Reply::Data(Data::Nodes(mut changed)) = nodes() else {
        unreachable!();
    };
    changed.snapshot = "changed".into();
    changed.nodes.reverse();
    app.completed(
        Kind::Read(Query::Nodes),
        Ok(Reply::Data(Data::Nodes(changed))),
    );
    assert!(matches!(app.body, Body::Ready { cursor: 0, .. }));
}

#[test]
fn help_is_scrollable_and_cannot_accept_an_underlying_confirmation() {
    let mut app = App::new(Page::Subscriptions);
    app.completed(Kind::Read(Query::Subscriptions), Ok(subscriptions()));
    app.input(Input::NextRow);
    assert_eq!(app.input(Input::Enter), Effect::Redraw);
    assert_eq!(app.input(Input::Help), Effect::Redraw);
    assert_eq!(app.input(Input::NextRow), Effect::Redraw);
    assert_eq!(app.help.as_ref().unwrap().top, 1);
    assert_eq!(app.input(Input::Enter), Effect::None);
    assert_eq!(app.input(Input::Cancel), Effect::Redraw);
    assert_eq!(
        app.input(Input::Enter),
        Effect::Submit(Request::Write(Change::UseSubscription("备用".into())))
    );
}

#[test]
fn a_readback_failure_is_visible_and_locate_requires_a_current_match() {
    let mut app = provider_nodes();
    app.completed(Kind::Read(Query::Nodes), Ok(nodes()));
    assert_eq!(app.input(Input::LocateNode), Effect::Redraw);
    assert_eq!(
        app.feedback.as_ref().unwrap().text,
        "当前节点暂无法在列表中定位。"
    );
    app.input(Input::NextRow);
    app.input(Input::Enter);
    app.input(Input::Enter);
    app.completed(Kind::Write, Ok(Reply::Changed("切换已提交".into())));
    app.completed(Kind::Read(Query::Nodes), Ok(nodes()));
    app.completed(Kind::Read(Query::ProxySelection), Err("读取超时".into()));
    assert_eq!(
        app.feedback.as_ref().unwrap().text,
        "实际节点 读取失败\n切换已提交"
    );
    assert_eq!(app.feedback.as_ref().unwrap().outcome, Outcome::Applied);
}

#[test]
fn score_retry_needs_a_report_and_keeps_successful_rows_when_it_fails() {
    use crate::exit_score::{ScoreBatch, ScoreRow, ScoreStatus};

    let mut app = provider_nodes();
    app.completed(Kind::Read(Query::Nodes), Ok(nodes()));
    assert_eq!(app.input(Input::RetryNodeScores), Effect::Redraw);
    assert!(app.feedback.as_ref().unwrap().text.contains("先按 X"));

    assert_eq!(
        app.input(Input::ScoreNodes),
        Effect::EnqueueProbe(Request::Read(Query::NodeScores))
    );
    app.completed(
        Kind::Read(Query::NodeScores),
        Ok(Reply::NodeScores(ScoreBatch {
            snapshot: "snapshot".into(),
            rows: vec![
                ScoreRow {
                    ip: Some("8.8.8.8".parse().unwrap()),
                    score: Some(0),
                    status: ScoreStatus::Scored,
                    ..ScoreRow::default()
                },
                ScoreRow {
                    status: ScoreStatus::RateLimited,
                    ..ScoreRow::default()
                },
            ],
            checked: 2,
            rate_limited: true,
            blocked: false,
        })),
    );
    assert!(app.feedback.as_ref().unwrap().text.contains("限流"));
    assert!(matches!(
        app.input(Input::RetryNodeScores),
        Effect::EnqueueProbe(Request::RetryNodeScores(_))
    ));
    assert_eq!(app.input(Input::Cancel), Effect::CancelProbe);
    assert_eq!(app.nodes.score(0).unwrap().score, Some(0));

    assert!(matches!(
        app.input(Input::RetryNodeScores),
        Effect::EnqueueProbe(Request::RetryNodeScores(_))
    ));
    assert_eq!(
        app.completed(Kind::Read(Query::NodeScores), Err("评分接口不可用".into())),
        Effect::Redraw
    );
    assert_eq!(app.feedback.as_ref().unwrap().text, "评分接口不可用");
    assert_eq!(app.nodes.score(0).unwrap().score, Some(0));
    assert!(!app.nodes.scoring);
}

#[test]
fn only_the_active_profile_asks_for_the_device_ranking_and_details_scroll() {
    let mut app = App::new(Page::Subscriptions);
    app.completed(Kind::Read(Query::Subscriptions), Ok(subscriptions()));
    let read = Effect::Submit(Request::SubscriptionDetails {
        name: "默认".into(),
        active: true,
    });
    assert_eq!(app.input(Input::Details), read);
    assert_eq!(app.input(Input::NextRow), Effect::Redraw);
    assert_eq!(app.input(Input::NextBlock), Effect::Redraw);
    assert_eq!(app.subscription_details.as_ref().unwrap().top, 11);
    assert_eq!(app.input(Input::FirstRow), Effect::Redraw);
    assert_eq!(app.input(Input::FirstRow), Effect::None);
    assert_eq!(app.input(Input::Probe), Effect::None);
    assert_eq!(app.input(Input::Refresh), read);
}

/// On the subscription page with its details loading, as `subscription_details_..._navigation`.
fn subscription_details_loading() -> App {
    let mut app = App::new(Page::Subscriptions);
    app.completed(Kind::Read(Query::Subscriptions), Ok(subscriptions()));
    app.input(Input::NextRow);
    assert_eq!(
        app.input(Input::Details),
        Effect::Submit(Request::SubscriptionDetails {
            name: "备用".into(),
            active: false,
        })
    );
    app
}

fn details_still_loading(app: &App) -> bool {
    matches!(
        app.subscription_details.as_ref().map(|panel| &panel.state),
        Some(DetailsState::Loading)
    ) && app.feedback.is_none()
        && matches!(
            &app.body,
            Body::Ready {
                data: Data::Subscriptions(_),
                cursor: 1,
                ..
            }
        )
}

#[test]
fn a_probe_result_after_leaving_the_page_changes_nothing_else() {
    let mut app = provider_nodes();
    app.completed(Kind::Read(Query::Nodes), Ok(nodes()));
    app.input(Input::NextRow);
    app.input(Input::Details);
    assert!(matches!(app.input(Input::Probe), Effect::EnqueueProbe(_)));
    app.input(Input::Visit(Page::Subscriptions));
    app.completed(Kind::Read(Query::Subscriptions), Ok(subscriptions()));
    app.input(Input::NextRow);
    app.input(Input::Details);

    assert_eq!(
        app.completed(Kind::ProbeNode, Ok(Reply::NodeDelay(120))),
        Effect::None
    );
    assert!(details_still_loading(&app));

    app.input(Input::Visit(Page::Nodes));
    app.input(Input::ProviderNodes);
    app.completed(Kind::Read(Query::Nodes), Ok(nodes()));
    assert!(matches!(
        &app.body,
        Body::Ready { data: Data::Nodes(list), .. }
            if list.nodes.iter().all(|node| node.delay_ms != Some(120))
    ));
}

#[test]
fn each_kind_reaches_its_own_handler() {
    let mut app = subscription_details_loading();

    let command = Ok(Reply::Command {
        text: "完成".into(),
        success: true,
    });
    assert_eq!(app.completed(Kind::Run, command), Effect::None);
    assert!(details_still_loading(&app));
    assert_eq!(
        app.completed(Kind::GroupWorkspace, Err("分组不可用".into())),
        Effect::None
    );
    assert!(details_still_loading(&app));
    assert_eq!(
        app.completed(Kind::GroupMembers, Err("成员不可用".into())),
        Effect::None
    );
    assert!(details_still_loading(&app));

    assert_eq!(
        app.completed(Kind::SubscriptionDetails, Err("读取暂时失败".into())),
        Effect::Redraw
    );
    assert!(matches!(
        &app.subscription_details.as_ref().unwrap().state,
        DetailsState::Failed(text) if text == "读取暂时失败"
    ));
    assert!(app.feedback.is_none());
}
