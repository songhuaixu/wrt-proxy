use std::collections::{HashMap, HashSet};
use std::net::IpAddr;

use super::{
    Effect, Input, Reading,
    search::{Edit, Search},
};
use crate::backend::{NodeList, ProxySelection, Request};
use crate::exit_score::{ScoreBatch, ScoreRow, billing_multiplier};

#[derive(Clone, Copy, Default)]
enum Order {
    #[default]
    Original,
    Available,
    Latency,
    Score,
    Multiplier,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Row {
    Automatic,
    Node(usize),
    Exit(usize, usize),
}

#[derive(Default)]
pub(crate) struct NodeBrowser {
    pub search: Search,
    pub current: Option<usize>,
    pub scoring: bool,
    order: Order,
    indices: Vec<usize>,
    grouped: Vec<Row>,
    expanded: HashSet<IpAddr>,
    remembered: Option<(String, Row)>,
    scores: Option<ScoreBatch>,
}

impl NodeBrowser {
    pub fn order_label(&self) -> &'static str {
        match self.order {
            Order::Original => "默认顺序",
            Order::Available => "可用优先",
            Order::Latency => "延迟优先",
            Order::Score => "评分降序",
            Order::Multiplier => "倍率升序",
        }
    }

    fn score_order(&self) -> bool {
        matches!(self.order, Order::Score)
    }

    pub fn multiplier_order(&self) -> bool {
        matches!(self.order, Order::Multiplier)
    }

    pub fn has_scores(&self) -> bool {
        self.scores.is_some()
    }

    pub fn score(&self, index: usize) -> Option<ScoreRow> {
        self.scores.as_ref()?.rows.get(index).copied()
    }

    pub fn expanded(&self, ip: IpAddr) -> bool {
        self.expanded.contains(&ip)
    }

    pub(super) fn retry_request(&self) -> Result<Request, &'static str> {
        let scores = self.scores.as_ref().ok_or("请先按 X 查询出口评分。")?;
        if scores.rows.iter().all(|row| row.score.is_some()) {
            return Err("全部节点已有评分。");
        }
        serde_json::to_string(scores)
            .map(Request::RetryNodeScores)
            .map_err(|_| "无法读取上次评分记录。")
    }

    pub(super) fn attach_scores(
        &mut self,
        list: &NodeList,
        scores: ScoreBatch,
        cursor: &mut usize,
    ) {
        let selected = self.row(*cursor);
        if self.scores.is_none() {
            self.order = Order::Score;
        }
        self.scores = Some(scores);
        self.update(list);
        *cursor = selected.and_then(|row| self.position(row)).unwrap_or(0);
    }

    fn shows_automatic(&self) -> bool {
        self.search.query.trim().is_empty()
    }

    pub fn len(&self) -> usize {
        let count = if self.score_order() {
            self.grouped.len()
        } else {
            self.indices.len()
        };
        count + usize::from(self.shows_automatic())
    }

    pub fn row(&self, cursor: usize) -> Option<Row> {
        if cursor == 0 && self.shows_automatic() {
            return Some(Row::Automatic);
        }
        let offset = cursor - usize::from(self.shows_automatic());
        if self.score_order() {
            self.grouped.get(offset).copied()
        } else {
            self.indices.get(offset).copied().map(Row::Node)
        }
    }

    pub(super) fn position(&self, row: Row) -> Option<usize> {
        match row {
            Row::Automatic => self.shows_automatic().then_some(0),
            Row::Node(index) | Row::Exit(index, _) => {
                let offset = if self.score_order() {
                    let exact = self.grouped.iter().position(|&candidate| candidate == row);
                    exact.or_else(|| {
                        let ip = self.score(index)?.ip?;
                        self.grouped.iter().position(|candidate| {
                            matches!(candidate, Row::Exit(head, _) if self.score(*head).and_then(|score| score.ip) == Some(ip))
                        })
                    })
                } else {
                    self.indices
                        .iter()
                        .position(|&candidate| candidate == index)
                };
                offset.map(|offset| offset + usize::from(self.shows_automatic()))
            }
        }
    }

    pub(super) fn remember(&mut self, list: Option<(&NodeList, usize)>) {
        if let Some((list, cursor)) = list {
            self.remembered = self.row(cursor).map(|row| (list.snapshot.clone(), row));
        }
        self.search.editing = false;
        self.scoring = false;
        self.current = None;
        self.indices = Vec::new();
        self.grouped = Vec::new();
    }

    pub(super) fn restore(&mut self, list: &NodeList) -> Option<Row> {
        let (snapshot, row) = self.remembered.take()?;
        (snapshot == list.snapshot).then_some(row)
    }

    pub(super) fn locate(&mut self, list: &NodeList) -> Option<usize> {
        let row = Row::Node(self.current?);
        if let Some(position) = self.position(row)
            && self.row(position) == Some(row)
        {
            return Some(position);
        }
        self.search.clear();
        if self.score_order()
            && let Some(ip) = self.score(self.current?).and_then(|row| row.ip)
        {
            self.expanded.insert(ip);
        }
        self.update(list);
        self.position(row)
    }

    pub(super) fn update(&mut self, list: &NodeList) {
        if self.scores.as_ref().is_some_and(|scores| {
            scores.snapshot != list.snapshot || scores.rows.len() != list.nodes.len()
        }) {
            self.scores = None;
            self.expanded.clear();
            if self.score_order() {
                self.order = Order::Original;
            }
        }
        let query = self.search.term();
        self.indices.clear();
        self.indices.extend(
            list.nodes
                .iter()
                .enumerate()
                .filter(|(_, node)| query.is_empty() || node.label.to_lowercase().contains(&query))
                .map(|(index, _)| index),
        );
        self.grouped.clear();
        match self.order {
            Order::Original => {}
            Order::Available => self
                .indices
                .sort_unstable_by_key(|&index| (!list.nodes[index].alive, index)),
            Order::Latency => self.indices.sort_unstable_by_key(|&index| {
                let delay = list.nodes[index].delay_ms;
                (delay.is_none(), delay, index)
            }),
            Order::Multiplier => self.indices.sort_by(|&left, &right| {
                let left = billing_multiplier(&list.nodes[left].label);
                let right = billing_multiplier(&list.nodes[right].label);
                left.is_none().cmp(&right.is_none()).then_with(|| {
                    left.unwrap_or_default()
                        .total_cmp(&right.unwrap_or_default())
                })
            }),
            Order::Score => {
                if let Some(scores) = &self.scores {
                    self.indices.sort_unstable_by_key(|&index| {
                        (
                            scores.rows.get(index).copied().unwrap_or_default().order(),
                            index,
                        )
                    });
                    let mut groups: HashMap<IpAddr, Vec<usize>> = HashMap::new();
                    for &index in &self.indices {
                        if let Some(ip) = scores.rows[index].ip {
                            groups.entry(ip).or_default().push(index);
                        }
                    }
                    for &index in &self.indices {
                        let Some(ip) = scores.rows[index].ip else {
                            self.grouped.push(Row::Node(index));
                            continue;
                        };
                        if let Some(members) = groups.remove(&ip) {
                            if members.len() > 1 {
                                self.grouped.push(Row::Exit(index, members.len()));
                                if !self.expanded(ip) {
                                    continue;
                                }
                            }
                            self.grouped.extend(members.into_iter().map(Row::Node));
                        }
                    }
                }
            }
        }
    }

    pub(super) fn mark_current(&mut self, list: &NodeList, proxy: &Reading<ProxySelection>) {
        self.current = None;
        let Reading::Fresh(proxy) = proxy else {
            return;
        };
        // Empty, redacted, normalized and duplicate labels cannot identify a list row.
        let Some(label) = proxy.node.as_deref().filter(|label| {
            !label.is_empty() && *label != "[已隐藏]" && !label.contains(['?', '�'])
        }) else {
            return;
        };
        let mut matches = list
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.label == label);
        if let Some((index, _)) = matches.next()
            && matches.next().is_none()
        {
            self.current = Some(index);
        }
    }

    pub(super) fn input(
        &mut self,
        input: &Input,
        list: &NodeList,
        cursor: &mut usize,
    ) -> Option<Effect> {
        if let Some(edit) = self.search.update(input) {
            if matches!(edit, Edit::Changed) {
                self.update(list);
                *cursor = 0;
            }
        } else if matches!(input, Input::SortNodes) && !self.search.editing {
            let row = self.row(*cursor);
            self.order = match self.order {
                Order::Original => Order::Available,
                Order::Available => Order::Latency,
                Order::Latency if self.has_scores() => Order::Score,
                Order::Latency | Order::Score
                    if list
                        .nodes
                        .iter()
                        .any(|node| billing_multiplier(&node.label).is_some()) =>
                {
                    Order::Multiplier
                }
                _ => Order::Original,
            };
            self.update(list);
            *cursor = row.and_then(|row| self.position(row)).unwrap_or(0);
        } else if matches!(input, Input::Enter)
            && let Some(Row::Exit(index, _)) = self.row(*cursor)
            && let Some(ip) = self.score(index).and_then(|score| score.ip)
        {
            if !self.expanded.remove(&ip) {
                self.expanded.insert(ip);
            }
            self.update(list);
        } else {
            return None;
        }
        Some(Effect::Redraw)
    }
}

#[cfg(test)]
mod tests;
