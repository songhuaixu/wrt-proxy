use crate::backend::SubscriptionDetails;

pub(crate) struct DetailsPanel {
    pub name: String,
    pub active: bool,
    pub top: usize,
    pub state: DetailsState,
}

pub(crate) enum DetailsState {
    Loading,
    Ready(SubscriptionDetails),
    Failed(String),
}
