use crate::backend::{Change, GroupMembers};

#[derive(Default)]
pub(super) enum Recovery {
    #[default]
    None,
    Writing(Choice),
    Pending(Choice),
    CatalogChanged,
}

pub(super) struct Choice {
    index: Option<usize>,
    snapshot: String,
}

pub(super) enum Readback {
    Applied,
    Different,
    Changed,
    Unknown,
}

impl Choice {
    pub(super) fn from_change(change: &Change) -> Option<Self> {
        let (index, snapshot) = match change {
            Change::SelectGroupMember {
                snapshot, index, ..
            } => (Some(*index), snapshot),
            Change::AutoGroup { snapshot, .. } => (None, snapshot),
            _ => return None,
        };
        Some(Self {
            index,
            snapshot: snapshot.clone(),
        })
    }

    pub(super) fn verify(&self, list: &GroupMembers) -> Readback {
        if self.snapshot != list.snapshot {
            return Readback::Changed;
        }
        let matches = match self.index {
            None => list.group.automatic,
            Some(index) if list.group.can_auto => list
                .group
                .automatic
                .map(|auto| !auto && list.fixed == Some(index)),
            Some(index) => list
                .group
                .current
                .as_ref()
                .map(|_| list.current == Some(index)),
        };
        match matches {
            Some(true) => Readback::Applied,
            Some(false) => Readback::Different,
            None => Readback::Unknown,
        }
    }
}
