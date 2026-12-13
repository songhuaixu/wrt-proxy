use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;

use super::{Bytes, Source};

/// Identifies one flow for as long as its source keeps reporting it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct FlowKey(pub(super) u128);

/// What the first hop of a flow's chain is, when its source knows the chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Exit {
    Builtin,
    Node,
}

/// One flow as its source reports it, with bytes counted since the flow opened.
pub(super) struct Flow {
    pub(super) key: FlowKey,
    pub(super) client: Option<IpAddr>,
    pub(super) bytes: Bytes,
    pub(super) exit: Option<Exit>,
}

/// Every flow open at one moment, and the source's running totals when it keeps them.
pub(super) struct Snapshot {
    pub(super) totals: Option<Bytes>,
    pub(super) flows: Vec<Flow>,
}

/// The flows seen in the previous round, each with the source it was attributed to.
pub(super) struct Open {
    flows: HashMap<FlowKey, (Source, Bytes)>,
    totals: Option<Bytes>,
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct Delta {
    pub(super) proxied: BTreeMap<Source, Bytes>,
    pub(super) missed: Bytes,
}

impl Delta {
    pub(super) fn is_empty(&self) -> bool {
        self.proxied.is_empty() && self.missed == Bytes::default()
    }
}

/// Remembers every flow in `snapshot` without counting any of its bytes.
pub(super) fn baseline(
    snapshot: &Snapshot,
    mut resolve: impl FnMut(Option<IpAddr>) -> Source,
) -> Open {
    Open {
        flows: snapshot
            .flows
            .iter()
            .map(|flow| (flow.key, (resolve(flow.client), flow.bytes)))
            .collect(),
        totals: snapshot.totals,
    }
}

/// The bytes that moved since `prev`, and the flows to compare the next snapshot with.
///
/// A new flow counts in full and a known flow counts its growth. A counter that went
/// backwards means the source restarted, so that round only takes a new baseline.
pub(super) fn advance(
    prev: &Open,
    snapshot: &Snapshot,
    mut resolve: impl FnMut(Option<IpAddr>) -> Source,
) -> (Open, Delta) {
    let grown = match prev.totals.zip(snapshot.totals) {
        Some((before, now)) => match now.since(before) {
            Some(grown) => Some(grown),
            None => return (baseline(snapshot, resolve), Delta::default()),
        },
        None => None,
    };
    let mut open = Open {
        flows: HashMap::with_capacity(snapshot.flows.len()),
        totals: snapshot.totals,
    };
    let mut delta = Delta::default();
    let mut counted = Bytes::default();
    for flow in &snapshot.flows {
        let (source, growth) = match prev.flows.get(&flow.key) {
            Some(&(source, before)) => match flow.bytes.since(before) {
                Some(growth) => (source, growth),
                None => return (baseline(snapshot, resolve), Delta::default()),
            },
            None => (resolve(flow.client), flow.bytes),
        };
        counted = counted.plus(growth);
        if flow.exit == Some(Exit::Node) && growth != Bytes::default() {
            let total = delta.proxied.entry(source).or_default();
            *total = total.plus(growth);
        }
        open.flows.insert(flow.key, (source, flow.bytes));
    }
    delta.missed = grown.map_or_else(Bytes::default, |grown| grown.beyond(counted));
    (open, delta)
}
