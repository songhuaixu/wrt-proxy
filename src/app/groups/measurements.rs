use std::collections::VecDeque;

use crate::backend::{GroupDelay, GroupMembers, GroupRef};

const MAX_MEASUREMENTS: usize = 64;

#[derive(Clone, PartialEq, Eq)]
struct ListKey {
    group: String,
    snapshot: String,
}

struct Entry {
    list: ListKey,
    index: usize,
    delay: GroupDelay,
}

#[derive(Default)]
pub(crate) struct Measurements {
    list: Option<ListKey>,
    recent: VecDeque<Entry>,
}

impl Measurements {
    pub(super) fn leave(&mut self) {
        self.list = None;
    }

    pub(super) fn open(&mut self, group: &GroupRef, members: &GroupMembers) {
        if group.catalog.len() > 64 || members.snapshot.len() > 64 {
            self.leave();
            return;
        }
        let group = members
            .identity
            .as_ref()
            .filter(|id| !id.is_empty() && id.len() <= 64)
            .cloned()
            .unwrap_or_else(|| format!("{}:{}", group.catalog, group.index));
        let snapshot = members.snapshot.clone();
        self.recent
            .retain(|entry| entry.list.group != group || entry.list.snapshot == snapshot);
        self.list = Some(ListKey { group, snapshot });
    }

    pub(super) fn invalidate(&mut self) {
        if let Some(list) = self.list.take() {
            self.recent.retain(|entry| entry.list.group != list.group);
        }
    }

    pub(super) fn store(&mut self, index: usize, mut delay: GroupDelay) {
        let Some(list) = &self.list else {
            return;
        };
        if delay
            .measured_at
            .as_ref()
            .is_some_and(|time| time.len() > 48)
        {
            delay.measured_at = None;
        }
        self.recent
            .retain(|entry| &entry.list != list || entry.index != index);
        if self.recent.len() == MAX_MEASUREMENTS {
            self.recent.pop_front();
        }
        self.recent.push_back(Entry {
            list: list.clone(),
            index,
            delay,
        });
    }

    pub(crate) fn get(&self, index: usize) -> Option<&GroupDelay> {
        let list = self.list.as_ref()?;
        self.recent
            .iter()
            .find(|entry| &entry.list == list && entry.index == index)
            .map(|entry| &entry.delay)
    }
}
