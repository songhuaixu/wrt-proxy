use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use super::cards::{Action, View, Visitor};
use crate::core::nodes::scores::{Report, ScoreCache, provider};
use crate::core::time::local_time;

const PAGE_SIZE: usize = 2;

#[derive(Clone, Copy, Default)]
enum Order {
    #[default]
    Score,
    Latency,
    Multiplier,
}

impl Order {
    fn label(self) -> &'static str {
        match self {
            Self::Score => "评分降序",
            Self::Latency => "延迟升序",
            Self::Multiplier => "倍率升序",
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(in crate::core::wecom) struct List {
    generation: u64,
    order: Order,
    page: usize,
    exit: Option<IpAddr>,
}

#[derive(Clone, Copy)]
pub(in crate::core::wecom) enum Command {
    Open,
    Query,
    Force,
    Retry(u64),
    List(List),
    Details(List, usize),
    Options(List),
    Rescan(List),
}

struct Worker {
    visitor: Visitor,
    task: JoinHandle<Result<Report, String>>,
}

#[derive(Default)]
pub(super) struct Scores {
    generation: u64,
    report: Option<(String, Report)>,
    worker: Option<Worker>,
    cache: Arc<Mutex<ScoreCache>>,
}

impl Scores {
    fn report(&self, visitor: &Visitor) -> Option<&Report> {
        let (group, report) = self.report.as_ref()?;
        (group == visitor.destination()).then_some(report)
    }

    pub(super) fn perform(
        &mut self,
        root: &Path,
        visitor: &Visitor,
        command: Command,
        stopping: &Arc<AtomicBool>,
    ) -> View {
        let current = List {
            generation: self.generation,
            ..List::default()
        };
        let report = self.report(visitor);
        let list = match command {
            Command::Query | Command::Force | Command::Retry(_) => {
                let previous = if let Command::Retry(generation) = command {
                    let Some(report) = report.filter(|_| self.generation == generation) else {
                        return stale();
                    };
                    if report.batch.rows.iter().all(|row| row.score.is_some()) {
                        return list_view(report, current);
                    }
                    Some(report.batch.clone())
                } else {
                    None
                };
                if self.worker.is_some() {
                    return notice("评分查询中", "已有一轮查询正在执行。");
                }
                let root = root.to_path_buf();
                let stopping = Arc::clone(stopping);
                let cache = Arc::clone(&self.cache);
                let force = matches!(command, Command::Force);
                let task = thread::Builder::new()
                    .stack_size(256 * 1024)
                    .spawn(move || {
                        let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
                        provider(&root, previous, &stopping, &mut cache, force)
                    });
                return match task {
                    Ok(task) => {
                        self.worker = Some(Worker {
                            visitor: visitor.clone(),
                            task,
                        });
                        notice("评分查询中", "查询完成后，机器人会在本群发送结果。")
                    }
                    Err(_) => notice("出口评分", "无法启动查询，请重试。"),
                };
            }
            Command::Open => current,
            Command::List(list)
            | Command::Details(list, _)
            | Command::Options(list)
            | Command::Rescan(list) => list,
        };
        let Some(report) = report else {
            return if matches!(command, Command::Open) {
                if self.worker.is_some() {
                    notice("评分查询中", "查询完成后，机器人会在本群发送结果。")
                } else {
                    View::new("出口评分", "按需查询出口 IP 与 IPinfo.CV 公开快照。")
                        .button("开始全量查询", Action::Scores(Command::Query))
                        .menu()
                }
            } else {
                stale()
            };
        };
        if list.generation != self.generation {
            return stale();
        }
        match command {
            Command::Details(_, index) => details(report, list, index),
            Command::Options(_) => options(report, list),
            Command::Rescan(_) => View::new(
                "重新全量查询",
                "两种方式都重新核对每个节点的当前出口 IP。普通查询可复用该 IP 最近 15 分钟的公开评分。",
            )
            .button("查出口并复用评分", Action::Scores(Command::Query))
            .button("强制刷新评分", Action::Scores(Command::Force))
            .button("返回结果", Action::Scores(Command::List(list))),
            _ => list_view(report, list),
        }
    }

    pub(super) fn finish(&mut self) -> Option<(Visitor, View)> {
        if !self.worker.as_ref()?.task.is_finished() {
            return None;
        }
        let worker = self.worker.take()?;
        let view = match worker.task.join() {
            Ok(Ok(report)) => {
                self.generation = self.generation.wrapping_add(1);
                let view = list_view(
                    &report,
                    List {
                        generation: self.generation,
                        ..List::default()
                    },
                );
                self.report = Some((worker.visitor.destination().into(), report));
                view
            }
            Ok(Err(error)) => notice("出口评分", &error),
            Err(_) => notice("出口评分", "未能取得查询结果，请重试。"),
        };
        Some((worker.visitor, view))
    }

    pub(super) fn join(self) {
        if let Some(worker) = self.worker {
            let _ = worker.task.join();
        }
    }
}

fn notice(title: &str, text: &str) -> View {
    View::new(title, text)
        .button("返回出口评分", Action::Scores(Command::Open))
        .menu()
}

fn stale() -> View {
    notice("出口评分", "这张卡片的结果已更新，请打开最新评分。")
}

fn options(report: &Report, list: List) -> View {
    let mut view = View::new("评分排序与补查", "延迟取核心最近记录，倍率取节点名称标注。");
    for order in [Order::Score, Order::Latency, Order::Multiplier] {
        view = view.button(
            order.label(),
            Action::Scores(Command::List(List {
                order,
                page: 0,
                ..list
            })),
        );
    }
    if report.batch.rows.iter().any(|row| row.score.is_none()) {
        view = view.button(
            "只补查缺分",
            Action::Scores(Command::Retry(list.generation)),
        );
    }
    view.button("重新全量查询", Action::Scores(Command::Rescan(list)))
        .button("返回结果", Action::Scores(Command::List(list)))
}

fn ranked(report: &Report, list: List) -> Vec<usize> {
    let mut indices: Vec<_> = (0..report.nodes.len())
        .filter(|&index| {
            list.exit
                .is_none_or(|ip| report.batch.rows[index].ip == Some(ip))
        })
        .collect();
    match list.order {
        Order::Score => {
            indices.sort_unstable_by_key(|&index| (report.batch.rows[index].order(), index))
        }
        Order::Latency => indices.sort_unstable_by_key(|&index| {
            (report.nodes[index].delay_ms.unwrap_or(u64::MAX), index)
        }),
        Order::Multiplier => indices.sort_unstable_by(|&a, &b| {
            report.nodes[a]
                .multiplier
                .unwrap_or(f64::INFINITY)
                .total_cmp(&report.nodes[b].multiplier.unwrap_or(f64::INFINITY))
                .then(a.cmp(&b))
        }),
    }
    indices
}

fn list_view(report: &Report, mut list: List) -> View {
    let mut indices = ranked(report, list);
    let mut counts = HashMap::<IpAddr, usize>::new();
    if list.exit.is_none() && matches!(list.order, Order::Score) {
        for ip in report.batch.rows.iter().filter_map(|row| row.ip) {
            *counts.entry(ip).or_default() += 1;
        }
        let mut seen = HashSet::new();
        indices.retain(|&index| report.batch.rows[index].ip.is_none_or(|ip| seen.insert(ip)));
    }
    let total = report.batch.rows.len();
    let scored = report
        .batch
        .rows
        .iter()
        .filter(|row| row.score.is_some())
        .count();
    let pages = indices.len().div_ceil(PAGE_SIZE).max(1);
    list.page = list.page.min(pages - 1);
    let hint = if report.batch.rate_limited {
        " · 限流停止"
    } else if report.batch.blocked {
        " · 拒绝访问"
    } else {
        ""
    };
    let cached = if report.cached_exits == 0 {
        String::new()
    } else {
        format!(" · 复用 {} 个出口评分", report.cached_exits)
    };
    let heading = if list.exit.is_some() {
        "同出口节点"
    } else {
        "全量节点评分"
    };
    let mut view = View::new(
        heading,
        format!(
            "{}/{}页 · 有评分 {scored}/{total} · 本轮查 {}{cached}{hint}",
            list.page + 1,
            pages,
            report.batch.checked,
        ),
    )
    .field("排序", list.order.label());
    if let Some(ip) = list.exit {
        view = view.field_limit("出口 IP", ip.to_string(), 39);
    }
    for (position, index) in indices
        .into_iter()
        .skip(list.page * PAGE_SIZE)
        .take(PAGE_SIZE)
        .enumerate()
    {
        let number = list.page * PAGE_SIZE + position + 1;
        let node = &report.nodes[index];
        let row = report.batch.rows[index];
        let count = row.ip.and_then(|ip| counts.get(&ip)).copied().unwrap_or(1);
        if let Some(ip) = row.ip.filter(|_| count > 1) {
            let rank = row.score.map_or_else(
                || row.status.short_label().into(),
                |score| format!("{score}分"),
            );
            view = view
                .field(
                    format!("{number} · {count}个同出口"),
                    format!("{rank} · {ip}"),
                )
                .button(
                    format!("展开 {number}"),
                    Action::Scores(Command::List(List {
                        exit: Some(ip),
                        page: 0,
                        ..list
                    })),
                );
        } else {
            let score = row.score.map_or_else(
                || row.status.short_label().into(),
                |score| format!("{score}分"),
            );
            view = view
                .field(
                    format!("{number} {}", node.label),
                    format!(
                        "{score} · {} · {}",
                        latency(node.delay_ms),
                        multiplier(node.multiplier)
                    ),
                )
                .button(
                    format!("详情 {number}"),
                    Action::Scores(Command::Details(list, index)),
                );
        }
    }
    if list.page > 0 {
        view = view.button(
            "上一页",
            Action::Scores(Command::List(List {
                page: list.page - 1,
                ..list
            })),
        );
    }
    if list.page + 1 < pages {
        view = view.button(
            "下一页",
            Action::Scores(Command::List(List {
                page: list.page + 1,
                ..list
            })),
        );
    }
    view = view.button("排序与补查", Action::Scores(Command::Options(list)));
    if list.exit.is_some() {
        view.button(
            "返回全部",
            Action::Scores(Command::List(List {
                exit: None,
                page: 0,
                ..list
            })),
        )
    } else {
        view.menu()
    }
}

fn details(report: &Report, list: List, index: usize) -> View {
    let node = &report.nodes[index];
    let row = report.batch.rows[index];
    let mut view = View::new("出口评分详情", &node.label)
        .field_limit(
            "出口 IP",
            row.ip.map_or_else(|| "未知".into(), |ip| ip.to_string()),
            39,
        )
        .field(
            "IPinfo.CV",
            row.score
                .map_or_else(|| row.status.label().into(), |score| format!("{score}/100")),
        )
        .field(
            "延迟 · 倍率",
            format!(
                "{} · {}",
                latency(node.delay_ms),
                multiplier(node.multiplier)
            ),
        );
    for (title, time) in [
        ("查 IP 时间", row.ip_at),
        ("评分时间", row.score_at),
        ("延迟时间", node.delay_at),
    ] {
        if let Some(time) = time.and_then(|at| local_time(at, c"%Y-%m-%d %H:%M:%S %z")) {
            view = view.field(title, time);
        }
    }
    view.button("返回结果", Action::Scores(Command::List(list)))
        .menu()
}

fn latency(value: Option<u64>) -> String {
    value.map_or_else(|| "—".into(), |value| format!("{value}ms"))
}

fn multiplier(value: Option<f64>) -> String {
    value.map_or_else(|| "—".into(), |value| format!("{value}×"))
}
