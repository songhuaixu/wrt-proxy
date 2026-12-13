use super::*;
use crate::app::Page;
use crate::backend::Kind;
use crate::backend::{Failure, GroupDelay, ProxyGroup};
use crate::core::outcome::Recoverable;
use serde_json::json;

fn catalog(snapshot: &str, names: &[&str]) -> NodeGroups {
    NodeGroups {
        snapshot: snapshot.into(),
        groups: names
            .iter()
            .map(|name| {
                serde_json::from_value::<ProxyGroup>(json!({
                    "label":name, "kind":"Selector", "current":"A1",
                    "fixed":null, "can_select":true, "can_auto":false
                }))
                .unwrap()
            })
            .collect(),
    }
}

fn groups_reply(catalog: NodeGroups) -> Result<Reply, Failure> {
    Ok(Reply::Data(Data::NodeGroups(catalog)))
}

fn open_group(snapshot: &str, index: usize) -> Effect {
    Effect::Submit(Request::GroupMembers(GroupRef {
        catalog: snapshot.into(),
        index,
    }))
}

#[test]
fn remembers_the_group_when_the_catalog_order_changes_and_closes_details_on_tab_switch() {
    let mut app = App::new(Page::Nodes);
    let initial = catalog("first", &["Alpha", "Beta"]);
    assert_eq!(
        app.completed(Kind::Read(Query::NodeGroups), groups_reply(initial)),
        Effect::Redraw
    );
    app.input(Input::NextRow);
    assert_eq!(app.input(Input::Enter), open_group("first", 1));
    let list: Box<GroupMembers> = serde_json::from_value(json!({
        "group":{"label":"Beta","kind":"Selector","current":"B1","fixed":null,"can_select":true,"can_auto":false},
        "snapshot":"members",
        "members":[{"label":"B1","group":false}],
        "current":0, "fixed":null,
        "catalog":{"snapshot":"first","groups":[
            {"label":"Alpha","kind":"Selector","current":"A2","fixed":null,"can_select":true,"can_auto":false},
            {"label":"Beta","kind":"Selector","current":"B1","fixed":null,"can_select":true,"can_auto":false}
        ]}
    })).unwrap();
    app.completed(
        Kind::GroupMembers,
        Ok(Reply::Data(Data::GroupMembers(list))),
    );
    assert_eq!(
        app.groups.catalog.as_ref().unwrap().groups[0]
            .current
            .as_deref(),
        Some("A2")
    );
    assert_eq!(app.input(Input::Details), Effect::Redraw);
    assert_eq!(app.input(Input::NextRow), Effect::Redraw);
    assert_eq!(app.input(Input::PreviousRow), Effect::Redraw);
    assert_eq!(app.input(Input::Enter), Effect::None);
    assert_eq!(
        app.input(Input::Visit(Page::Overview)),
        Effect::LoadOverview
    );
    assert!(app.groups.detail_top.is_none());
    assert_eq!(
        app.input(Input::Visit(Page::Nodes)),
        Effect::Submit(Request::Read(Query::NodeGroups))
    );
    let reordered = catalog("second", &["Beta", "Alpha"]);
    assert_eq!(
        app.completed(Kind::Read(Query::NodeGroups), groups_reply(reordered)),
        open_group("second", 0)
    );
}

#[test]
fn recovery_returns_to_the_catalog_after_a_member_read_fails_or_changes() {
    let mut app = App::new(Page::Nodes);
    let initial = || groups_reply(catalog("first", &["Alpha"]));
    app.completed(Kind::Read(Query::NodeGroups), initial());
    assert_eq!(app.input(Input::Enter), open_group("first", 0));
    assert_eq!(app.input(Input::Details), Effect::None);
    assert_eq!(
        app.completed(Kind::GroupMembers, Ok(Reply::Changed("unexpected".into()))),
        Effect::Redraw
    );
    assert!(matches!(app.body, Body::Unavailable));
    assert_eq!(app.input(Input::Refresh), open_group("first", 0));
    assert_eq!(
        app.completed(Kind::GroupMembers, Err("分组列表已变更".into())),
        Effect::Redraw
    );
    assert_eq!(app.feedback.as_ref().unwrap().text, "分组列表已变更");
    assert_eq!(
        app.input(Input::Cancel),
        Effect::Submit(Request::Read(Query::NodeGroups))
    );
    assert_eq!(
        app.completed(
            Kind::Read(Query::NodeGroups),
            Ok(Reply::Changed("unexpected".into()))
        ),
        Effect::Redraw
    );
    app.completed(Kind::Read(Query::NodeGroups), initial());
    assert_eq!(app.input(Input::BrowseGroups), Effect::None);
    assert_eq!(app.input(Input::Enter), open_group("first", 0));
}

#[test]
fn remapping_a_group_requires_an_unambiguous_display_name() {
    let mut browser = Groups {
        remembered: Some((
            GroupRef {
                catalog: "old".into(),
                index: 1,
            },
            "[已隐藏]".into(),
        )),
        ..Groups::default()
    };
    assert_eq!(browser.resume_index(&catalog("new", &["[已隐藏]"])), None);
    browser.remembered.as_mut().unwrap().1 = "同名分组".into();
    assert_eq!(
        browser.resume_index(&catalog("new", &["同名分组", "同名分组"])),
        None
    );
}

#[test]
fn outstanding_probe_updates_the_selected_snapshot_and_survives_matching_refresh() {
    let mut app = App::new(Page::Nodes);
    app.completed(
        Kind::Read(Query::NodeGroups),
        groups_reply(catalog("first", &["Alpha"])),
    );
    app.input(Input::Enter);
    let members = |snapshot: &str| {
        let list = serde_json::from_value(json!({
            "group":{"label":"Alpha","kind":"Selector","current":"A1","fixed":null,"can_select":true,"can_auto":false},
            "snapshot": snapshot, "current":0, "fixed":null,
            "members":[{"label":"A1","group":false,"can_probe":true}]
        })).unwrap();
        Ok(Reply::Data(Data::GroupMembers(list)))
    };
    app.completed(Kind::GroupMembers, members("members"));
    assert!(matches!(
        app.input(Input::Probe),
        Effect::EnqueueProbe(Request::ProbeGroupMember { index: 0, .. })
    ));
    assert_eq!(app.input(Input::Probe), Effect::None);
    app.completed(
        Kind::ProbeGroupMember,
        Ok(Reply::GroupDelay(GroupDelay {
            delay_ms: 48,
            measured_at: Some("2026-12-04 15:12:34".into()),
        })),
    );
    assert_eq!(app.groups.measurements.get(0).unwrap().delay_ms, 48);
    app.input(Input::Refresh);
    app.completed(Kind::GroupMembers, members("members"));
    assert_eq!(app.groups.measurements.get(0).unwrap().delay_ms, 48);
    app.input(Input::Details);
    app.input(Input::Probe);
    app.completed(Kind::ProbeGroupMember, Err("测速超时".into()));
    assert_eq!(app.groups.probe_error.as_ref().unwrap().1, "测速超时");
    assert_eq!(app.groups.measurements.get(0).unwrap().delay_ms, 48);
    app.input(Input::Cancel);
    app.input(Input::Refresh);
    app.completed(Kind::GroupMembers, members("new-members"));
    assert!(app.groups.measurements.get(0).is_none());
    assert!(app.groups.probe_error.is_none());
}

#[test]
fn wide_workspace_keeps_the_catalog_when_members_cannot_be_loaded() {
    let mut app = App::new(Page::Nodes);
    app.groups.wide = true;
    assert_eq!(app.refresh(), Effect::Submit(Request::GroupWorkspace(None)));
    let data = GroupWorkspace {
        catalog: catalog("first", &["Alpha"]),
        opened: None,
        error: Some("Mihomo 控制 API 请求失败。".into()),
    };
    assert_eq!(
        app.completed(
            Kind::GroupWorkspace,
            Ok(Reply::GroupWorkspace(Box::new(data)))
        ),
        Effect::Redraw
    );
    assert!(matches!(
        app.body,
        Body::Ready {
            data: Data::NodeGroups(_),
            ..
        }
    ));
    assert_eq!(app.input(Input::Enter), open_group("first", 0));

    app.input(Input::Visit(Page::Overview));
    assert_eq!(
        app.input(Input::Visit(Page::Nodes)),
        Effect::Submit(Request::GroupWorkspace(None))
    );
    assert_eq!(
        app.completed(Kind::GroupWorkspace, Err("兼容后端没有合并接口".into())),
        Effect::Submit(Request::Read(Query::NodeGroups))
    );
}

fn cached_list(label: &str, identity: &str, snapshot: &str) -> Box<GroupMembers> {
    serde_json::from_value(json!({
        "group":{"label":label,"kind":"Selector","current":"node","fixed":null,"can_select":true,"can_auto":false},
        "identity":identity,
        "snapshot":snapshot,
        "members":[{"label":"node","group":false,"can_probe":true}],
        "current":0,"fixed":null
    })).unwrap()
}

#[test]
fn cache_is_scoped_to_membership_across_group_and_catalog_changes() {
    let mut app = App::new(Page::Nodes);
    app.completed(
        Kind::Read(Query::NodeGroups),
        groups_reply(catalog("first", &["Alpha", "Beta"])),
    );
    app.input(Input::Enter);
    app.completed(
        Kind::GroupMembers,
        Ok(Reply::Data(Data::GroupMembers(cached_list(
            "Alpha", "a", "a1",
        )))),
    );
    app.input(Input::Probe);
    app.completed(
        Kind::ProbeGroupMember,
        Ok(Reply::GroupDelay(GroupDelay {
            delay_ms: 47,
            measured_at: None,
        })),
    );

    app.input(Input::BrowseGroups);
    app.input(Input::NextRow);
    app.input(Input::Enter);
    app.completed(
        Kind::GroupMembers,
        Ok(Reply::Data(Data::GroupMembers(cached_list(
            "Beta", "b", "b1",
        )))),
    );
    assert!(app.groups.measurements.get(0).is_none());
    app.input(Input::Probe);
    app.completed(
        Kind::ProbeGroupMember,
        Ok(Reply::GroupDelay(GroupDelay {
            delay_ms: 72,
            measured_at: None,
        })),
    );

    app.input(Input::BrowseGroups);
    app.input(Input::PreviousRow);
    app.input(Input::Enter);
    app.completed(
        Kind::GroupMembers,
        Ok(Reply::Data(Data::GroupMembers(cached_list(
            "Alpha", "a", "a1",
        )))),
    );
    assert_eq!(app.groups.measurements.get(0).unwrap().delay_ms, 47);

    app.input(Input::Visit(Page::Overview));
    app.input(Input::Visit(Page::Nodes));
    assert_eq!(
        app.completed(
            Kind::Read(Query::NodeGroups),
            groups_reply(catalog("second", &["Beta", "Alpha"]))
        ),
        open_group("second", 1)
    );
    app.completed(
        Kind::GroupMembers,
        Ok(Reply::Data(Data::GroupMembers(cached_list(
            "Alpha", "a", "a1",
        )))),
    );
    assert_eq!(app.groups.measurements.get(0).unwrap().delay_ms, 47);
    for snapshot in ["a2", "a1"] {
        app.input(Input::Refresh);
        app.completed(
            Kind::GroupMembers,
            Ok(Reply::Data(Data::GroupMembers(cached_list(
                "Alpha", "a", snapshot,
            )))),
        );
        assert!(app.groups.measurements.get(0).is_none());
    }
    app.input(Input::BrowseGroups);
    app.input(Input::PreviousRow);
    app.input(Input::Enter);
    app.completed(
        Kind::GroupMembers,
        Ok(Reply::Data(Data::GroupMembers(cached_list(
            "Beta", "b", "b1",
        )))),
    );
    assert_eq!(app.groups.measurements.get(0).unwrap().delay_ms, 72);
}

#[test]
fn newest_measurements_replace_old_entries_and_keep_the_cache_bounded() {
    let mut measurements = Measurements::default();
    let group = GroupRef {
        catalog: "current".into(),
        index: 0,
    };
    let list = cached_list("Alpha", "a", "a1");
    measurements.open(&group, &list);
    for index in 0..65 {
        measurements.store(
            index,
            GroupDelay {
                delay_ms: 1 + index as u32,
                measured_at: None,
            },
        );
    }
    assert!(measurements.get(0).is_none());
    assert_eq!(measurements.get(1).unwrap().delay_ms, 2);
    measurements.store(
        1,
        GroupDelay {
            delay_ms: 20,
            measured_at: None,
        },
    );
    measurements.store(
        65,
        GroupDelay {
            delay_ms: 111,
            measured_at: None,
        },
    );
    assert!(measurements.get(2).is_none());
    assert_eq!(measurements.get(1).unwrap().delay_ms, 20);
    assert_eq!(measurements.get(65).unwrap().delay_ms, 111);
    measurements.store(
        65,
        GroupDelay {
            delay_ms: 50,
            measured_at: Some("x".repeat(50)),
        },
    );
    assert!(measurements.get(65).unwrap().measured_at.is_none());
    measurements.open(
        &group,
        &cached_list("Alpha", "a", &"bad-snapshot".repeat(12)),
    );
    measurements.store(
        0,
        GroupDelay {
            delay_ms: 1,
            measured_at: None,
        },
    );
    assert!(measurements.get(0).is_none());
}

#[test]
fn stale_member_and_catalog_errors_use_the_refresh_key_without_repeating_a_write() {
    let mut app = App::new(Page::Nodes);
    app.completed(
        Kind::Read(Query::NodeGroups),
        groups_reply(catalog("first", &["Alpha"])),
    );
    app.input(Input::Enter);
    app.completed(
        Kind::GroupMembers,
        Ok(Reply::Data(Data::GroupMembers(cached_list(
            "Alpha", "a", "a1",
        )))),
    );
    app.input(Input::Enter);
    assert!(matches!(
        app.input(Input::Enter),
        Effect::Submit(Request::Write(_))
    ));
    assert_eq!(
        app.completed(Kind::Write, Err(recoverable(Recoverable::MembersChanged))),
        Effect::Redraw
    );
    assert_eq!(app.feedback.as_ref().unwrap().text, MEMBERS_RECOVERY);
    assert_eq!(app.input(Input::Enter), Effect::None);
    assert_eq!(app.input(Input::Refresh), open_group("first", 0));
    assert_eq!(
        app.completed(
            Kind::GroupMembers,
            Err(recoverable(Recoverable::CatalogChanged))
        ),
        Effect::Redraw
    );
    assert_eq!(app.feedback.as_ref().unwrap().text, CATALOG_RECOVERY);
    assert_eq!(
        app.input(Input::Refresh),
        Effect::Submit(Request::Read(Query::NodeGroups))
    );
}

fn recoverable(kind: Recoverable) -> Failure {
    Failure {
        text: "任意文本".into(),
        recoverable: Some(kind),
    }
}

#[test]
fn an_error_that_only_reads_like_a_stale_member_is_shown_as_it_is() {
    let mut app = App::new(Page::Nodes);
    app.completed(
        Kind::Read(Query::NodeGroups),
        groups_reply(catalog("first", &["Alpha"])),
    );
    app.input(Input::Enter);
    app.completed(
        Kind::GroupMembers,
        Ok(Reply::Data(Data::GroupMembers(cached_list(
            "Alpha", "a", "a1",
        )))),
    );
    app.input(Input::Enter);
    app.input(Input::Enter);
    let text = Recoverable::MembersChanged.message();

    app.completed(Kind::Write, Err(text.into()));

    let feedback = app.feedback.as_ref().unwrap();
    assert_eq!(feedback.text, text);
    assert_eq!(feedback.outcome, Outcome::Failed);
}

#[test]
fn verifying_a_fixed_choice_compares_the_pin_and_uses_only_the_same_snapshot() {
    let mut list = cached_list("Alpha", "a", "a1");
    let group = || GroupRef {
        catalog: "first".into(),
        index: 0,
    };
    let select = Choice::from_change(&Change::SelectGroupMember {
        group: group(),
        snapshot: "a1".into(),
        index: 0,
    })
    .unwrap();
    let auto = Choice::from_change(&Change::AutoGroup {
        group: group(),
        snapshot: "a1".into(),
    })
    .unwrap();

    assert!(matches!(select.verify(&list), Readback::Applied));
    list.current = None;
    assert!(matches!(select.verify(&list), Readback::Different));
    list.group.current = None;
    assert!(matches!(select.verify(&list), Readback::Unknown));

    list.group.can_auto = true;
    list.fixed = Some(0);
    assert!(matches!(select.verify(&list), Readback::Unknown));
    assert!(matches!(auto.verify(&list), Readback::Unknown));
    list.group.automatic = Some(false);
    assert!(matches!(select.verify(&list), Readback::Applied));
    assert!(matches!(auto.verify(&list), Readback::Different));
    list.group.automatic = Some(true);
    assert!(matches!(select.verify(&list), Readback::Different));
    assert!(matches!(auto.verify(&list), Readback::Applied));
    list.snapshot = "a2".into();
    assert!(matches!(select.verify(&list), Readback::Changed));
    assert!(matches!(auto.verify(&list), Readback::Changed));
}
