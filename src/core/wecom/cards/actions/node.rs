use std::path::Path;
use std::sync::Arc;

use super::{Action, CHANGED, Input, Read, Write};
use crate::core::nodes::{
    GroupPrecondition, guarded_group_command, provider_healthy_labels, score_members,
};
use crate::core::wecom::cards::View;
use crate::core::wecom::commands::{
    Catalog, Delay, GroupMembers, Message, current_profile, node_data, short,
};
use crate::core::wecom::{format_time, health, now};

const PAGE_SIZE: usize = 3;
const NO_GROUP: &str = "当前没有可查看的分流分组。";
const NAME_PAGE: usize = 64;

fn mode(automatic: Option<bool>) -> &'static str {
    match automatic {
        Some(true) => "自动选择",
        Some(false) => "手动固定",
        None => "由分组策略决定",
    }
}

pub(in crate::core::wecom) struct Comparison {
    group: GroupKey,
    note: &'static str,
    measured_at: String,
    scored_at: Option<String>,
    candidates: Vec<Candidate>,
    restore: Option<Change>,
}

struct Candidate {
    member: Member,
    delay: Option<u64>,
    score: Option<u8>,
}

impl Candidate {
    fn delay_label(&self) -> String {
        self.delay
            .map_or_else(|| "测速失败".into(), |ms| format!("{ms} ms"))
    }

    fn score_label(&self) -> String {
        self.score
            .map_or_else(|| "无评分".into(), |score| format!("风险 {score}"))
    }
}

#[derive(Clone)]
pub(in crate::core::wecom) struct GroupKey {
    catalog: String,
    index: usize,
    profile: String,
    label: String,
}

#[derive(Clone)]
pub(in crate::core::wecom) struct Window {
    group: GroupKey,
    pub(super) page: usize,
    pub(super) search: String,
}

#[derive(Clone)]
pub(in crate::core::wecom) struct Member {
    group: GroupKey,
    snapshot: String,
    index: usize,
    label: String,
}

#[derive(Clone)]
pub(in crate::core::wecom) struct Change {
    group: GroupKey,
    snapshot: String,
    index: Option<usize>,
    label: String,
    retest: bool,
}

impl GroupKey {
    fn members(&self, root: &Path) -> Result<GroupMembers, String> {
        if current_profile(root)? != self.profile {
            return Err(CHANGED.into());
        }
        node_data(
            root,
            &["group-members", &self.catalog, &self.index.to_string()],
        )
    }

    fn window(self) -> Window {
        Window {
            group: self,
            page: 0,
            search: String::new(),
        }
    }
}

impl Member {
    fn change(&self, retest: bool) -> Change {
        Change {
            group: self.group.clone(),
            snapshot: self.snapshot.clone(),
            index: Some(self.index),
            label: short(&self.label),
            retest,
        }
    }

    fn delay(&self, root: &Path) -> Result<u64, String> {
        if current_profile(root)? != self.group.profile {
            return Err(CHANGED.into());
        }
        let value: Delay = node_data(
            root,
            &[
                "probe-group-member",
                &self.group.catalog,
                &self.group.index.to_string(),
                &self.snapshot,
                &self.index.to_string(),
            ],
        )?;
        Ok(value.delay_ms)
    }
}

impl Change {
    pub(super) fn title(&self) -> &'static str {
        if self.index.is_some() {
            "切换节点"
        } else {
            "恢复自动选择"
        }
    }

    pub(super) fn target(&self) -> String {
        format!("{} → {}", self.group.label, self.label)
    }

    pub(super) fn current(&self, root: &Path) -> Result<(String, String), String> {
        let members = self.group.members(root)?;
        self.state(&members)
    }

    fn state(&self, members: &GroupMembers) -> Result<(String, String), String> {
        if members.snapshot != self.snapshot
            || self
                .index
                .is_some_and(|index| index >= members.members.len())
        {
            return Err(CHANGED.into());
        }
        if (self.index.is_some() && !members.group.can_select)
            || (self.index.is_none() && !members.group.can_auto)
        {
            return Err("该分组不支持此切换操作。".into());
        }
        let current = members
            .group
            .current
            .as_deref()
            .map_or_else(|| "未知".into(), short);
        let stamp = format!(
            "{}:{:?}:{:?}",
            members.snapshot, members.fixed, members.current
        );
        Ok((
            stamp,
            format!("{current} · {}", mode(members.group.automatic)),
        ))
    }

    pub(super) fn execute(self, root: &Path, stamp: &str) -> Result<View, String> {
        let before = self.group.members(root)?;
        if self.state(&before)?.0 != stamp {
            return Err(CHANGED.into());
        }
        let group_index = self.group.index.to_string();
        let index = self.index.map(|index| index.to_string());
        let args = if let Some(index) = &index {
            vec![
                "select-group-member",
                &self.group.catalog,
                &group_index,
                &self.snapshot,
                index,
            ]
        } else {
            vec![
                "auto-group",
                &self.group.catalog,
                &group_index,
                &self.snapshot,
            ]
        };
        let expected = GroupPrecondition {
            profile: &self.group.profile,
            current: before.current,
            fixed: before.fixed,
        };
        let mut output = Vec::new();
        guarded_group_command(root, &args, expected, &mut output)?;
        let result: Message =
            serde_json::from_slice(&output).map_err(|_| "结果待核对，请重新读取节点状态。")?;
        let readback = self.group.members(root).ok();
        let current = readback
            .as_ref()
            .and_then(|details| details.group.current.as_deref());
        let mut view = View::new(self.title(), result.message)
            .field("实际生效成员", current.unwrap_or("待核对"));
        if self.retest {
            let checked = health::https(root, true);
            view = view.field("当前代理出口复测", super::probe_label(checked));
            if checked != Some(true) {
                if let Some(index) = before.fixed {
                    if let Some(row) = before.members.get(index) {
                        let restore = Self {
                            index: Some(index),
                            label: short(&row.label),
                            retest: false,
                            ..self.clone()
                        };
                        view = view.button("恢复原选择", Action::Preview(Write::Node(restore)));
                    }
                } else if before.group.can_auto {
                    let restore = Self {
                        index: None,
                        label: "自动选择".into(),
                        retest: false,
                        ..self.clone()
                    };
                    view = view.button("恢复原自动选择", Action::Preview(Write::Node(restore)));
                }
            }
        }
        Ok(view
            .button("查看分组", Action::Read(Read::Members(self.group.window())))
            .menu())
    }
}

pub(super) fn groups(root: &Path, page: usize) -> Result<View, String> {
    let profile = current_profile(root)?;
    let catalog: Catalog = node_data(root, &["node-groups"])?;
    if catalog.groups.is_empty() {
        return Err(NO_GROUP.into());
    }
    let mut view = View::new("策略分组", format!("订阅 · {profile}"));
    for (index, group) in catalog
        .groups
        .iter()
        .enumerate()
        .skip(page * PAGE_SIZE)
        .take(PAGE_SIZE)
    {
        let key = GroupKey {
            catalog: catalog.snapshot.clone(),
            index,
            profile: profile.clone(),
            label: short(&group.label),
        };
        view = view
            .field(
                &key.label,
                format!(
                    "{} · {}",
                    group.current.as_deref().unwrap_or("未知"),
                    mode(group.automatic)
                ),
            )
            .button(key.label.clone(), Action::Read(Read::Members(key.window())));
    }
    if (page + 1) * PAGE_SIZE < catalog.groups.len() {
        view = view.button("下一页", Action::Read(Read::Groups(page + 1)));
    }
    if page > 0 {
        view = view.button("上一页", Action::Read(Read::Groups(page - 1)));
    }
    Ok(view.menu())
}

pub(super) fn members(root: &Path, window: Window) -> Result<View, String> {
    let details = window.group.members(root)?;
    let query = window.search.to_lowercase();
    let found = details
        .members
        .iter()
        .enumerate()
        .filter(|(_, row)| query.is_empty() || row.label.to_lowercase().contains(&query))
        .collect::<Vec<_>>();
    let mut view = View::new(
        &window.group.label,
        format!(
            "当前 · {}\n{} · {} 个节点或子组",
            details.group.current.as_deref().unwrap_or("未知"),
            mode(details.group.automatic),
            found.len()
        ),
    );
    for &(index, row) in found.iter().skip(window.page * 2).take(2) {
        let member = Member {
            group: window.group.clone(),
            snapshot: details.snapshot.clone(),
            index,
            label: short(&row.label),
        };
        let button = format!("{} {}", index + 1, member.label);
        view = view
            .field(format!("成员 {}", index + 1), &member.label)
            .button(button, Action::Read(Read::Member(member)));
    }
    if (window.page + 1) * 2 < found.len() {
        view = view.button(
            "下一页",
            Action::Read(Read::Members(Window {
                page: window.page + 1,
                ..window.clone()
            })),
        );
    }
    if window.page > 0 {
        view = view.button(
            "上一页",
            Action::Read(Read::Members(Window {
                page: window.page - 1,
                ..window.clone()
            })),
        );
    } else {
        view = view.button(
            "分组详情与操作",
            Action::Read(Read::GroupActions(window.group.clone())),
        );
    }
    Ok(view
        .button("搜索", Action::Input(Input::FindNode(window)))
        .button("返回分组", Action::Read(Read::Groups(0))))
}

pub(super) fn actions(root: &Path, group: GroupKey) -> Result<View, String> {
    let details = group.members(root)?;
    let chain = details
        .exit
        .as_ref()
        .map(|exit| exit.hops.join(" → "))
        .unwrap_or_else(|| "未知".into());
    let mut view = View::new(&group.label, chain).field("选择模式", mode(details.group.automatic));
    if details.group.can_select {
        view = view.button("推荐备用节点", Action::Read(Read::Recommend(group.clone())));
    }
    if details.group.can_auto {
        let restore = Change {
            group: group.clone(),
            snapshot: details.snapshot,
            index: None,
            label: "自动选择".into(),
            retest: false,
        };
        view = view.button("恢复自动选择", Action::Preview(Write::Node(restore)));
    }
    Ok(view
        .button("返回节点列表", Action::Read(Read::Members(group.window())))
        .menu())
}

pub(super) fn recommend_main(root: &Path) -> Result<View, String> {
    let profile = current_profile(root)?;
    let catalog: Catalog = node_data(root, &["node-groups"])?;
    if let Some((index, group)) = catalog
        .groups
        .iter()
        .enumerate()
        .find(|(_, group)| group.label == "PROXY" && group.can_select)
    {
        return recommend(
            root,
            GroupKey {
                catalog: catalog.snapshot,
                index,
                profile,
                label: short(&group.label),
            },
        );
    }
    groups(root, 0)
}

pub(super) fn member(root: &Path, member: Member) -> Result<View, String> {
    let details = member.group.members(root)?;
    let row = details
        .members
        .get(member.index)
        .filter(|_| details.snapshot == member.snapshot)
        .ok_or(CHANGED)?;
    let mut view = View::new(
        &member.label,
        format!(
            "{} · {}",
            member.group.label,
            if details.current == Some(member.index) {
                "当前生效"
            } else {
                "可查看"
            }
        ),
    );
    if row.can_probe {
        view = view.button("测速", Action::Read(Read::Probe(member.clone())));
    }
    if details.group.can_select {
        view = view.button(
            "切换到此成员",
            Action::Preview(Write::Node(member.change(false))),
        );
    }
    Ok(view
        .button(
            "返回节点列表",
            Action::Read(Read::Members(member.group.window())),
        )
        .menu())
}

pub(super) fn probe(root: &Path, member: Member) -> Result<View, String> {
    let delay = member.delay(root)?;
    Ok(View::new("节点测速", &member.label)
        .field("延迟", format!("{delay} ms"))
        .field("测速时间", format_time(root, now()))
        .button("节点操作", Action::Read(Read::Member(member)))
        .menu())
}

pub(super) fn recommend(root: &Path, group: GroupKey) -> Result<View, String> {
    let details = group.members(root)?;
    if !details.group.can_select {
        return Err("该分组由 Mihomo 自动选择，请选择可手动切换的分组。".into());
    }
    let healthy = provider_healthy_labels(root).unwrap_or_default();
    let mut candidates = details
        .members
        .iter()
        .enumerate()
        .filter(|(index, row)| row.can_probe && details.current != Some(*index))
        .collect::<Vec<_>>();
    candidates.sort_by_key(|(_, row)| !healthy.contains(&row.label));
    let mut measurements = candidates
        .into_iter()
        .take(3)
        .map(|(index, row)| {
            let member = Member {
                group: group.clone(),
                snapshot: details.snapshot.clone(),
                index,
                label: row.label.clone(),
            };
            let delay = member.delay(root).ok();
            (member, delay)
        })
        .collect::<Vec<_>>();
    measurements.sort_by_key(|(_, delay)| delay.unwrap_or(u64::MAX));
    let measured_at = format_time(root, now());
    let indices = measurements
        .iter()
        .map(|(member, _)| member.index)
        .collect::<Vec<_>>();
    let scores = (!indices.is_empty()).then(|| {
        score_members(
            root,
            &group.catalog,
            group.index,
            &details.snapshot,
            &indices,
        )
    });
    let score_status = match &scores {
        Some(Ok(batch)) if batch.rate_limited => "评分服务限流，已展示取得的结果。",
        Some(Ok(batch)) if batch.blocked => "评分服务拒绝访问，已展示取得的结果。",
        Some(Ok(batch)) if batch.checked < indices.len() => "评分超过查询时限，已展示取得的结果。",
        Some(Ok(_)) => "出口风险分来自 IPinfo.CV。",
        Some(Err(_)) => "出口评分暂不可用，可参考延迟。",
        None => "当前没有可测的备用成员。",
    };
    if !indices.is_empty() && group.members(root)?.snapshot != details.snapshot {
        return Err(CHANGED.into());
    }
    let batch = scores.as_ref().and_then(|result| result.as_ref().ok());
    let scored_at = batch.map(|_| format_time(root, now()));
    let candidates = measurements
        .into_iter()
        .enumerate()
        .map(|(index, (member, delay))| {
            let score = batch
                .and_then(|batch| batch.rows.get(index))
                .and_then(|row| row.score);
            Candidate {
                member,
                delay,
                score,
            }
        })
        .collect();
    let restore = details.group.can_auto.then(|| Change {
        group: group.clone(),
        snapshot: details.snapshot,
        index: None,
        label: "自动选择".into(),
        retest: false,
    });
    Ok(comparison_view(Arc::new(Comparison {
        group,
        note: score_status,
        measured_at,
        scored_at,
        candidates,
        restore,
    })))
}

pub(super) fn comparison_view(comparison: Arc<Comparison>) -> View {
    let mut view =
        View::new("备用节点建议", comparison.note).field("测速时间", &comparison.measured_at);
    if let Some(at) = &comparison.scored_at {
        view = view.field("评分时间", at);
    }
    for (index, candidate) in comparison.candidates.iter().enumerate() {
        let number = candidate.member.index + 1;
        let name = &candidate.member.label;
        let preview = if name.chars().count() > 40 {
            format!("{}（看详情）", name.chars().take(32).collect::<String>())
        } else {
            name.clone()
        };
        view = view
            .field_limit(
                format!("候选 {number}"),
                format!(
                    "{preview}\n{} · {}",
                    candidate.delay_label(),
                    candidate.score_label()
                ),
                76,
            )
            .button(
                format!("查看候选 {number}"),
                Action::Read(Read::Candidate(comparison.clone(), index, 0)),
            );
    }
    if let Some(restore) = &comparison.restore {
        view = view.button(
            "恢复自动选择",
            Action::Preview(Write::Node(restore.clone())),
        );
    }
    view.button(
        "返回节点列表",
        Action::Read(Read::Members(comparison.group.clone().window())),
    )
    .menu()
}

pub(super) fn candidate_view(
    comparison: Arc<Comparison>,
    index: usize,
    page: usize,
) -> Result<View, String> {
    let candidate = comparison
        .candidates
        .get(index)
        .ok_or("请重新打开备用节点对比。")?;
    let name = &candidate.member.label;
    let prefix = page.saturating_mul(NAME_PAGE);
    let text = name
        .chars()
        .skip(prefix)
        .take(NAME_PAGE)
        .collect::<String>();
    let mut view = View::new(format!("候选节点 {}", candidate.member.index + 1), text)
        .field("延迟", candidate.delay_label())
        .field("出口评分", candidate.score_label());
    if page > 0 {
        view = view.button(
            "名称上一段",
            Action::Read(Read::Candidate(comparison.clone(), index, page - 1)),
        );
    }
    if name.chars().count() > prefix.saturating_add(NAME_PAGE) {
        view = view.button(
            "名称下一段",
            Action::Read(Read::Candidate(comparison.clone(), index, page + 1)),
        );
    }
    if candidate.delay.is_some() {
        view = view.button(
            "选择此节点",
            Action::Preview(Write::Node(candidate.member.change(true))),
        );
    }
    Ok(view
        .button("返回对比", Action::Read(Read::Comparison(comparison)))
        .menu())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::wecom::cards::{Audience, Cards, Visitor};

    #[test]
    fn node_confirmation_distinguishes_pinning_the_same_automatic_leaf() {
        let change = Change {
            group: GroupKey {
                catalog: "catalog".into(),
                index: 0,
                profile: "primary".into(),
                label: "PROXY".into(),
            },
            snapshot: "members".into(),
            index: Some(0),
            label: "node-a".into(),
            retest: false,
        };
        let mut members: serde_json::Value = serde_json::json!({
            "group":{"label":"PROXY","current":"node-a","can_select":true,"can_auto":true,"automatic":true},
            "snapshot":"members","members":[{"label":"node-a","group":false,"can_probe":true}],
            "current":0,"fixed":null,"exit":null
        });
        let automatic = change
            .state(&serde_json::from_value(members.clone()).unwrap())
            .unwrap();
        assert!(automatic.1.contains("自动"));
        members["group"]["automatic"] = serde_json::json!(false);
        members["fixed"] = serde_json::json!(0);
        let manual = change
            .state(&serde_json::from_value(members).unwrap())
            .unwrap();
        assert!(manual.1.contains("手动"));
        assert_ne!(automatic.0, manual.0);
    }

    #[test]
    fn comparison_wraps_metrics_and_details_preserve_every_part_of_a_long_name() {
        let group = GroupKey {
            catalog: "catalog".into(),
            index: 0,
            profile: "primary".into(),
            label: "PROXY".into(),
        };
        let label = format!("{}结束", "香港线路专用节点".repeat(15));
        let candidate = Candidate {
            member: Member {
                group: group.clone(),
                snapshot: "members".into(),
                index: 4,
                label: label.clone(),
            },
            delay: Some(813),
            score: Some(56),
        };
        let comparison = Arc::new(Comparison {
            group,
            note: "出口风险分来自 IPinfo.CV。",
            measured_at: "2026-12-05 13:27:49 +0800".into(),
            scored_at: None,
            candidates: vec![candidate],
            restore: None,
        });
        let mut cards = Cards::new().unwrap();
        let audience = Audience::Person(Visitor::private("tester".into()));
        let wire = cards.issue(comparison_view(comparison.clone()), audience.clone());
        assert_eq!(wire["horizontal_content_list"][1]["keyname"], "候选 5");
        assert!(
            wire["horizontal_content_list"][1]["value"]
                .as_str()
                .unwrap()
                .ends_with("\n813 ms · 风险 56")
        );
        assert_eq!(wire["button_list"][0]["text"], "1");

        let mut viewed = String::new();
        for page in 0..label.chars().count().div_ceil(NAME_PAGE) {
            let wire = cards.issue(
                candidate_view(comparison.clone(), 0, page).unwrap(),
                audience.clone(),
            );
            let text = wire["sub_title_text"].as_str().unwrap();
            viewed.push_str(text.split_once("\n\n").unwrap().0);
        }
        assert_eq!(viewed, label);
    }
}
