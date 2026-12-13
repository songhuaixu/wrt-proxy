use crate::backend::{
    Change, Data, Failure, GroupMembers, GroupRef, GroupWorkspace, NodeGroups, Query, Reply,
    Request, clean_line,
};

use super::{
    App, Body, Confirmation, Effect, Feedback, Input, ListActivity, Outcome, move_row,
    search::{Edit, Search},
};

mod measurements;
mod recovery;
use measurements::Measurements;
use recovery::{Choice, Readback, Recovery};

use crate::core::outcome::Recoverable;

const CATALOG_RECOVERY: &str = "分组列表已变更 · 按 R 重读分组";
const MEMBERS_RECOVERY: &str = "可选成员已变更 · 按 R 重读成员";
const PENDING_RECOVERY: &str = "待确认 · 按 R 重读当前选择";

#[derive(Default)]
pub(crate) enum GroupScreen {
    Provider,
    #[default]
    Catalog,
    Members(GroupRef),
}

#[derive(Clone, Copy)]
pub(crate) enum Row {
    Automatic,
    Node(usize),
}

#[derive(Default)]
pub(crate) struct Groups {
    pub screen: GroupScreen,
    pub catalog: Option<NodeGroups>,
    pub cursor: usize,
    pub select_group: bool,
    pub wide: bool,
    pub search: Search,
    pub detail_top: Option<usize>,
    filtered: Option<Vec<usize>>,
    remembered: Option<(GroupRef, String)>,
    resume: bool,
    pub(super) workspace_pending: bool,
    pub probing: Option<usize>,
    pub measurements: Measurements,
    pub probe_error: Option<(usize, String)>,
    recovery: Recovery,
}

impl Groups {
    pub(super) fn enter(&mut self) {
        self.screen = GroupScreen::Catalog;
        self.catalog = None;
        self.select_group = true;
        self.search.editing = false;
        self.detail_top = None;
        self.filtered = None;
        self.resume = true;
        self.workspace_pending = false;
        self.recovery = Recovery::None;
        self.leave_measurements();
    }

    fn request(&mut self) -> Option<Request> {
        match &self.screen {
            GroupScreen::Provider => None,
            GroupScreen::Catalog if self.wide && self.resume => {
                self.workspace_pending = true;
                Some(Request::GroupWorkspace(
                    self.remembered.as_ref().map(|(group, _)| group.clone()),
                ))
            }
            GroupScreen::Catalog => Some(Request::Read(Query::NodeGroups)),
            GroupScreen::Members(group) => Some(Request::GroupMembers(group.clone())),
        }
    }

    fn leave_measurements(&mut self) {
        self.probing = None;
        self.measurements.leave();
        self.probe_error = None;
    }

    pub(super) fn start_change(&mut self, change: &Change) {
        self.recovery = Choice::from_change(change).map_or(Recovery::None, Recovery::Writing);
    }

    pub(super) fn awaiting_readback(&self) -> bool {
        matches!(self.recovery, Recovery::Pending(_))
    }

    pub(crate) fn catalog_focused(&self) -> bool {
        matches!(self.screen, GroupScreen::Catalog) || self.select_group
    }

    fn filter(&mut self, list: &GroupMembers) {
        let term = self.search.term();
        self.filtered = (!term.is_empty()).then(|| {
            list.members
                .iter()
                .enumerate()
                .filter(|(_, member)| member.label.to_lowercase().contains(&term))
                .map(|(index, _)| index)
                .collect()
        });
    }

    fn automatic(&self, list: &GroupMembers) -> usize {
        usize::from(self.filtered.is_none() && list.group.can_auto)
    }

    pub(crate) fn count(&self, list: &GroupMembers) -> usize {
        self.filtered.as_ref().map_or(list.members.len(), Vec::len) + self.automatic(list)
    }

    pub(crate) fn row(&self, list: &GroupMembers, cursor: usize) -> Option<Row> {
        let Some(offset) = cursor.checked_sub(self.automatic(list)) else {
            return Some(Row::Automatic);
        };
        match &self.filtered {
            Some(indices) => indices.get(offset).copied().map(Row::Node),
            None => (offset < list.members.len()).then_some(Row::Node(offset)),
        }
    }

    fn position(&self, list: &GroupMembers, row: Row) -> Option<usize> {
        match row {
            Row::Automatic => (self.automatic(list) == 1).then_some(0),
            Row::Node(index) => match &self.filtered {
                Some(indices) => indices.iter().position(|&candidate| candidate == index),
                None => (index < list.members.len()).then_some(index + self.automatic(list)),
            },
        }
    }

    fn set_target(&mut self, group: GroupRef, focus_members: bool) {
        if self
            .remembered
            .as_ref()
            .is_none_or(|(saved, _)| saved != &group)
        {
            self.search.clear();
        }
        self.leave_measurements();
        self.cursor = group.index;
        self.screen = GroupScreen::Members(group);
        self.select_group = !focus_members;
    }

    fn resume_index(&self, catalog: &NodeGroups) -> Option<usize> {
        let (group, label) = self.remembered.as_ref()?;
        if group.catalog == catalog.snapshot && group.index < catalog.groups.len() {
            return Some(group.index);
        }
        if label == "[已隐藏]" {
            return None;
        }
        let mut matches = catalog
            .groups
            .iter()
            .enumerate()
            .filter(|(_, group)| &group.label == label);
        let first = matches.next()?.0;
        matches.next().is_none().then_some(first)
    }
}

impl App {
    pub(super) fn open_route_workspace(&mut self, workspace: Box<GroupWorkspace>) -> Effect {
        let effect = self.load_group_workspace(Ok(Reply::GroupWorkspace(workspace)));
        self.groups.select_group = false;
        effect
    }

    pub(super) fn group_workspace_completed(&mut self, result: Result<Reply, Failure>) -> Effect {
        if !self.groups.workspace_pending {
            return Effect::None;
        }
        self.load_group_workspace(result)
    }

    pub(super) fn group_members_completed(&mut self, result: Result<Reply, Failure>) -> Effect {
        let waiting = self.page == super::Page::Nodes
            && matches!(self.groups.screen, GroupScreen::Members(_))
            && matches!(
                self.body,
                Body::Loading
                    | Body::Ready {
                        activity: ListActivity::Reloading,
                        ..
                    }
            );
        if !waiting {
            return Effect::None;
        }
        self.load_group_members(result)
    }

    pub(super) fn load_group_workspace(&mut self, result: Result<Reply, Failure>) -> Effect {
        self.groups.workspace_pending = false;
        let Ok(Reply::GroupWorkspace(workspace)) = result else {
            return Effect::Submit(Request::Read(Query::NodeGroups));
        };
        let GroupWorkspace {
            catalog,
            opened,
            error,
        } = *workspace;
        if let Some(opened) = opened.filter(|opened| opened.index < catalog.groups.len()) {
            let group = GroupRef {
                catalog: catalog.snapshot.clone(),
                index: opened.index,
            };
            self.groups.catalog = Some(catalog);
            self.groups.resume = false;
            self.groups.set_target(group, !self.groups.wide);
            return self.load_group_members(Ok(Reply::Data(Data::GroupMembers(opened.members))));
        }
        if let Some(error) = error {
            self.groups.resume = false;
            self.feedback = Some(Feedback {
                text: error,
                outcome: Outcome::Failed,
            });
        }
        self.load_group_catalog(Ok(Reply::Data(Data::NodeGroups(catalog))))
    }

    pub(super) fn load_group_catalog(&mut self, result: Result<Reply, Failure>) -> Effect {
        let catalog = match result {
            Ok(Reply::Data(Data::NodeGroups(catalog))) => catalog,
            Err(error) => {
                self.failed_load(error.text);
                return Effect::Redraw;
            }
            _ => {
                self.failed_load("后端未返回分组数据。".into());
                return Effect::Redraw;
            }
        };
        let requested = self.groups.resume;
        self.groups.resume = false;
        let current = self.groups.resume_index(&catalog);
        let cursor = current
            .unwrap_or(self.groups.cursor)
            .min(catalog.groups.len().saturating_sub(1));
        self.groups.cursor = cursor;
        let open =
            requested && !catalog.groups.is_empty() && (self.groups.wide || current.is_some());
        self.body = Body::Ready {
            data: Data::NodeGroups(catalog),
            cursor,
            activity: ListActivity::Browsing,
        };
        if open {
            self.open_group(cursor, !self.groups.wide)
        } else {
            Effect::Redraw
        }
    }

    pub(super) fn load_group_members(&mut self, result: Result<Reply, Failure>) -> Effect {
        let mut list = match result {
            Ok(Reply::Data(Data::GroupMembers(list))) => list,
            Err(error) => {
                if !self.group_error(&error) {
                    self.failed_load(error.text);
                }
                return Effect::Redraw;
            }
            _ => {
                let error = Failure::from("后端未返回分组数据。");
                if !self.group_error(&error) {
                    self.failed_load(error.text);
                }
                return Effect::Redraw;
            }
        };
        let GroupScreen::Members(group) = &self.groups.screen else {
            return Effect::None;
        };
        self.groups.remembered = Some((group.clone(), list.group.label.clone()));
        if let Some(catalog) = list
            .catalog
            .take()
            .filter(|catalog| catalog.snapshot == group.catalog)
        {
            self.groups.catalog = Some(catalog);
        }
        if let Some(summary) = self
            .groups
            .catalog
            .as_mut()
            .and_then(|catalog| catalog.groups.get_mut(group.index))
        {
            *summary = list.group.clone();
        }
        let previous = match &self.body {
            Body::Ready {
                data: Data::GroupMembers(old),
                cursor,
                ..
            } if old.snapshot == list.snapshot => self.groups.row(old, *cursor),
            _ => None,
        };
        if let Body::Ready {
            data: Data::GroupMembers(old),
            ..
        } = &self.body
            && old.snapshot != list.snapshot
        {
            self.groups.probe_error = None;
        }
        self.groups.measurements.open(group, &list);
        self.groups.filter(&list);
        let cursor = previous
            .or(list.current.map(Row::Node))
            .and_then(|row| self.groups.position(&list, row))
            .unwrap_or(0);
        let pending = self.verify_group_change(&list);
        self.body = Body::Ready {
            data: Data::GroupMembers(list),
            cursor,
            activity: if pending {
                ListActivity::Stale
            } else {
                ListActivity::Browsing
            },
        };
        Effect::Redraw
    }

    pub(super) fn group_write_recovery(&mut self, result: &Result<Reply, Failure>) -> bool {
        let Recovery::Writing(choice) = std::mem::take(&mut self.groups.recovery) else {
            return false;
        };
        let Err(error) = result else {
            return false;
        };
        if error.recoverable == Some(Recoverable::WriteUnverified) {
            self.groups.recovery = Recovery::Pending(choice);
        }
        self.group_error(error)
    }

    fn group_error(&mut self, error: &Failure) -> bool {
        let (text, outcome) = match error.recoverable {
            Some(Recoverable::CatalogChanged) => {
                self.groups.recovery = Recovery::CatalogChanged;
                (CATALOG_RECOVERY, Outcome::Failed)
            }
            Some(Recoverable::MembersChanged) => {
                self.groups.measurements.invalidate();
                (MEMBERS_RECOVERY, Outcome::Failed)
            }
            _ if self.groups.awaiting_readback() => (PENDING_RECOVERY, Outcome::Pending),
            _ => return false,
        };
        self.mark_list_stale();
        self.feedback = Some(Feedback {
            text: text.into(),
            outcome,
        });
        true
    }

    fn verify_group_change(&mut self, list: &GroupMembers) -> bool {
        let Recovery::Pending(choice) = std::mem::take(&mut self.groups.recovery) else {
            return false;
        };
        let (text, outcome) = match choice.verify(list) {
            Readback::Applied => ("已确认选择", Outcome::Applied),
            Readback::Different => ("当前选择与提交目标不同", Outcome::Failed),
            Readback::Changed => ("成员名单已变更 · 请核对当前选择", Outcome::Failed),
            Readback::Unknown => {
                self.groups.recovery = Recovery::Pending(choice);
                (PENDING_RECOVERY, Outcome::Pending)
            }
        };
        self.feedback = Some(Feedback {
            text: text.into(),
            outcome,
        });
        outcome == Outcome::Pending
    }

    pub(super) fn groups_refresh(&mut self) -> Option<Effect> {
        if matches!(self.groups.recovery, Recovery::CatalogChanged) {
            return Some(self.show_catalog());
        }
        let request = self.groups.request()?;
        self.groups.probing = None;
        self.start_list_read();
        Some(Effect::Submit(request))
    }

    fn probe_group_member(&mut self) -> Effect {
        let (
            GroupScreen::Members(group),
            Body::Ready {
                data: Data::GroupMembers(list),
                cursor,
                activity: ListActivity::Browsing,
            },
        ) = (&self.groups.screen, &self.body)
        else {
            return Effect::None;
        };
        if self.groups.probing.is_some() {
            return Effect::None;
        }
        let Some(Row::Node(index)) = self.groups.row(list, *cursor) else {
            return Effect::None;
        };
        if !list.members[index].can_probe {
            self.groups.probe_error = Some((index, "请选择可测速的具体代理节点。".into()));
            return Effect::Redraw;
        }
        self.groups.probe_error = None;
        self.groups.probing = Some(index);
        Effect::EnqueueProbe(Request::ProbeGroupMember {
            group: group.clone(),
            snapshot: list.snapshot.clone(),
            index,
        })
    }

    pub(super) fn group_probe_completed(&mut self, result: Result<Reply, Failure>) -> Effect {
        let Some(index) = self.groups.probing.take() else {
            return Effect::None;
        };
        match result {
            Ok(Reply::GroupDelay(delay)) if delay.delay_ms > 0 => {
                self.groups.measurements.store(index, delay);
            }
            Err(error) => self.groups.probe_error = Some((index, error.text)),
            _ => self.groups.probe_error = Some((index, "节点测速未得到有效结果。".into())),
        }
        Effect::Redraw
    }

    pub(super) fn group_detail_input(&mut self, input: Input) -> Effect {
        match input {
            Input::Probe => self.probe_group_member(),
            Input::Visit(page) => {
                self.groups.detail_top = None;
                self.visit(page)
            }
            Input::Cancel => {
                self.groups.detail_top = None;
                Effect::Redraw
            }
            other => {
                let top = self
                    .groups
                    .detail_top
                    .as_mut()
                    .expect("group details are open");
                if move_row(top, crate::backend::MAX_GROUP_DETAIL_ROWS, other) {
                    Effect::Redraw
                } else {
                    Effect::None
                }
            }
        }
    }

    fn show_catalog(&mut self) -> Effect {
        if let Body::Ready {
            data: Data::Nodes(list),
            cursor,
            ..
        } = &self.body
        {
            self.nodes.remember(Some((list, *cursor)));
        }
        self.groups.enter();
        self.groups.resume = false;
        self.body = Body::Loading;
        self.feedback = None;
        self.refresh()
    }

    fn open_group(&mut self, index: usize, focus_members: bool) -> Effect {
        let old = std::mem::replace(&mut self.body, Body::Loading);
        if let Body::Ready {
            data: Data::NodeGroups(catalog),
            ..
        } = old
        {
            self.groups.catalog = Some(catalog);
        }
        let catalog = self
            .groups
            .catalog
            .as_ref()
            .expect("opening a group from the catalog");
        let group = GroupRef {
            catalog: catalog.snapshot.clone(),
            index,
        };
        self.groups.set_target(group, focus_members);
        self.feedback = None;
        self.refresh()
    }

    pub(super) fn group_input(&mut self, input: Input) -> Effect {
        if matches!(input, Input::ProviderNodes) {
            if matches!(self.groups.screen, GroupScreen::Provider) {
                return Effect::None;
            }
            self.groups.enter();
            self.groups.screen = GroupScreen::Provider;
            self.body = Body::Loading;
            self.feedback = None;
            return self.refresh();
        }
        if matches!(self.groups.screen, GroupScreen::Provider) {
            return self.show_catalog();
        }
        if matches!(input, Input::BrowseGroups) {
            return self.focus_group_catalog();
        }
        if matches!(input, Input::Probe) && !self.groups.catalog_focused() {
            return self.probe_group_member();
        }
        let Body::Ready {
            data,
            cursor,
            activity: activity @ ListActivity::Browsing,
        } = &mut self.body
        else {
            return if matches!(input, Input::Cancel) {
                self.focus_group_catalog()
            } else {
                Effect::None
            };
        };
        if let Data::GroupMembers(list) = data
            && !self.groups.catalog_focused()
        {
            if let Some(edit) = self.groups.search.update(&input) {
                if matches!(edit, Edit::Changed) {
                    self.groups.filter(list);
                    *cursor = 0;
                }
                return Effect::Redraw;
            }
            if matches!(input, Input::ColumnLeft | Input::Cancel) {
                return self.focus_group_catalog();
            }
            if matches!(input, Input::LocateNode) {
                if let Some(index) = list.current {
                    let row = Row::Node(index);
                    if self.groups.position(list, row).is_none() {
                        self.groups.search.clear();
                        self.groups.filter(list);
                    }
                    *cursor = self.groups.position(list, row).unwrap_or(*cursor);
                    return Effect::Redraw;
                }
                return Effect::None;
            }
            let row = self.groups.row(list, *cursor);
            if matches!(input, Input::Details) && matches!(row, Some(Row::Node(_))) {
                self.groups.detail_top = Some(0);
                return Effect::Redraw;
            }
            if matches!(input, Input::Enter)
                && let GroupScreen::Members(group) = &self.groups.screen
                && let Some(confirmation) = row.and_then(|row| confirm_member(group, list, row))
            {
                *activity = ListActivity::Confirm(confirmation);
                return Effect::Redraw;
            }
            return move_if(cursor, self.groups.count(list), input);
        }
        let catalog = match data {
            Data::NodeGroups(catalog) => Some(&*catalog),
            Data::GroupMembers(_) => self.groups.catalog.as_ref(),
            _ => None,
        };
        let Some(catalog) = catalog else {
            return Effect::None;
        };
        if matches!(input, Input::Enter | Input::ColumnRight)
            && self.groups.cursor < catalog.groups.len()
        {
            if let GroupScreen::Members(group) = &self.groups.screen
                && group.index == self.groups.cursor
            {
                self.groups.select_group = false;
                return Effect::Redraw;
            }
            return self.open_group(self.groups.cursor, true);
        }
        move_if(&mut self.groups.cursor, catalog.groups.len(), input)
    }

    fn focus_group_catalog(&mut self) -> Effect {
        match self.groups.screen {
            GroupScreen::Provider => self.show_catalog(),
            GroupScreen::Catalog => Effect::None,
            GroupScreen::Members(_) => {
                if !matches!(
                    self.body,
                    Body::Ready {
                        activity: ListActivity::Browsing,
                        ..
                    }
                ) {
                    return self.show_catalog();
                }
                self.groups.select_group = true;
                self.groups.search.editing = false;
                self.feedback = None;
                Effect::Redraw
            }
        }
    }
}

fn move_if(cursor: &mut usize, count: usize, input: Input) -> Effect {
    if move_row(cursor, count.saturating_sub(1), input) {
        Effect::Redraw
    } else {
        Effect::None
    }
}

fn confirm_member(group: &GroupRef, list: &GroupMembers, row: Row) -> Option<Confirmation> {
    if !list.group.can_select {
        return None;
    }
    let (change, label) = if let Row::Node(index) = row {
        let member = list.members.get(index)?;
        (
            Change::SelectGroupMember {
                group: group.clone(),
                snapshot: list.snapshot.clone(),
                index,
            },
            clean_line(&member.label),
        )
    } else {
        (
            Change::AutoGroup {
                group: group.clone(),
                snapshot: list.snapshot.clone(),
            },
            "取消固定，交给 Mihomo 选择".into(),
        )
    };
    Some(Confirmation {
        label,
        from: clean_line(&list.group.label),
        change,
    })
}

#[cfg(test)]
mod tests;
