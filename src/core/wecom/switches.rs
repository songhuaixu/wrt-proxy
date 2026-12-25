use std::collections::VecDeque;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::thread::{self, JoinHandle};
use std::time::SystemTime;

use super::history::{self, Incident, Phase};
use super::status::Delivery;
use super::{format_time, now};
use crate::core::nodes::group_health::{Groups, MAX_GROUPS, Selection};
use crate::core::nodes::score_history::Ratings;

pub(super) const SERVICE: usize = 3;
const MAX_PROBES: usize = 3;
const MAX_PENDING: usize = 12;

#[derive(Default)]
pub(super) struct Watch {
    groups: Tracked,
    worker: Option<JoinHandle<(Tracked, Vec<Delivery>)>>,
    pub(super) pending: VecDeque<Delivery>,
}

impl Watch {
    pub(super) fn finish(&mut self) {
        if self.worker.as_ref().is_some_and(JoinHandle::is_finished)
            && let Ok((groups, notices)) =
                self.worker.take().expect("finished switch worker").join()
        {
            self.groups = groups;
            for notice in notices {
                if self.pending.len() == MAX_PENDING {
                    self.pending.pop_front();
                }
                self.pending.push_back(notice);
            }
        }
    }

    pub(super) fn sample(&mut self, root: &Path, active: bool) {
        if self.worker.is_some() {
            return;
        }
        if !active {
            self.groups = Tracked::default();
            return;
        }
        let root = root.to_path_buf();
        let mut tracked = std::mem::take(&mut self.groups);
        self.worker = thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                let notices = tracked.scan(&root);
                (tracked, notices)
            })
            .ok();
    }
}

#[derive(Default)]
struct Tracked {
    groups: Vec<Entry>,
    next: usize,
    generation: Option<Generation>,
    initialized: bool,
}

struct Entry {
    selected: Selection,
    present: bool,
    needs_check: bool,
    outage: Option<Incident>,
    last_good: Option<u64>,
}

struct Node {
    key: u64,
    label: String,
}

impl Node {
    fn from_selection(selected: &Selection) -> Self {
        Self {
            key: selected.exit_key(),
            label: selected.label.clone(),
        }
    }

    fn describe(&self, delays: &[(u64, u64)], ratings: &Ratings) -> String {
        let score = ratings.describe(self.key);
        let delay = match delays
            .iter()
            .find(|(key, _)| *key == self.key)
            .map(|(_, delay)| *delay)
        {
            Some(0) => "探测失败".into(),
            Some(ms) => format!("{ms} ms"),
            None => "未测".into(),
        };
        format!("{} · 评分 {score} · 延迟 {delay}", self.label)
    }
}

struct Change {
    key: u64,
    group: String,
    reason: &'static str,
    old: Node,
    new: Node,
}

impl Change {
    fn notice(
        self,
        name: &str,
        at: &str,
        reference: u64,
        delays: &[(u64, u64)],
        ratings: &Ratings,
    ) -> Delivery {
        Delivery {
            service: SERVICE,
            reference: format!("switch-{}-{reference}", self.key),
            text: format!(
                "{name} · 节点已切换\n分组 · {}\n原因 · {}\n旧节点 · {}\n新节点 · {}\n切换时间 {at}",
                self.group,
                self.reason,
                self.old.describe(delays, ratings),
                self.new.describe(delays, ratings),
            ),
            outage: None,
        }
    }
}

impl Tracked {
    fn scan(&mut self, root: &Path) -> Vec<Delivery> {
        let Some(groups) = Groups::read(root) else {
            return Vec::new();
        };
        let generation = runtime_generation(root);
        let Some(selections) = groups.selections() else {
            return Vec::new();
        };
        if runtime_generation(root) != generation {
            return Vec::new();
        }
        let stable = self.generation == Some(generation);
        self.generation = Some(generation);
        let at = now();
        let changes = self.observe(root, selections, at, stable);
        if !self.initialized {
            self.initialized = true;
            for (incident, last_good) in history::open_switch_outages(root) {
                if let Some(group) = self.groups.iter_mut().find(|group| {
                    Some(group.selected.key) == incident.group && group.outage.is_none()
                }) {
                    group.outage = Some(incident);
                    group.last_good = last_good;
                    group.needs_check = true;
                }
            }
        }
        let alerts = self.probes(&groups, root, generation);
        if changes.is_empty() {
            return alerts;
        }
        let keys: Vec<_> = changes
            .iter()
            .flat_map(|change| [change.old.key, change.new.key])
            .collect();
        let delays = groups.delays(&keys);
        let ratings = Ratings::read(root);
        let time = format_time(root, at);
        let name = super::device_name(root);
        let mut notices: Vec<_> = changes
            .into_iter()
            .map(|change| change.notice(&name, &time, at, &delays, &ratings))
            .collect();
        notices.extend(alerts);
        notices
    }

    fn probes(&mut self, groups: &Groups, root: &Path, generation: Generation) -> Vec<Delivery> {
        let len = self.groups.len();
        let mut tested = Vec::new();
        let mut candidates = Vec::new();
        for offset in 0..len {
            let i = (self.next + offset) % len;
            let entry = &self.groups[i];
            let Some(exit) = entry.selected.exit.as_deref().filter(|_| {
                entry.present
                    && entry.needs_check
                    && !(entry.selected.managed && entry.selected.automatic)
            }) else {
                continue;
            };
            let result = if let Some((_, result)) = tested.iter().find(|(node, _)| *node == exit) {
                *result
            } else {
                if tested.len() == MAX_PROBES {
                    break;
                }
                let result = groups.exit(exit);
                tested.push((exit, result));
                result
            };
            candidates.push((i, result));
        }
        if let Some(&(last, _)) = candidates.last() {
            self.next = (last + 1) % len;
        }
        if candidates.is_empty() {
            return Vec::new();
        }
        let wan = candidates.iter().any(|(_, result)| *result == Some(false)) && groups.wan();
        let Some(readback) = groups.selections() else {
            return Vec::new();
        };
        if runtime_generation(root) != generation {
            return Vec::new();
        }
        let at = now();
        candidates
            .into_iter()
            .filter_map(|(i, result)| {
                let entry = &mut self.groups[i];
                // A probe only describes the node that was selected when it started.
                let current = readback
                    .iter()
                    .find(|group| group.key == entry.selected.key)?;
                if current.member != entry.selected.member || current.exit != entry.selected.exit {
                    return None;
                }
                entry.apply(root, health(result, wan)?, at)
            })
            .collect()
    }

    fn observe(
        &mut self,
        root: &Path,
        selections: Vec<Selection>,
        at: u64,
        stable: bool,
    ) -> Vec<Change> {
        let mut changes = Vec::new();
        let mut prior = std::mem::take(&mut self.groups);
        self.groups = selections
            .into_iter()
            .map(|selected| {
                let Some(i) = prior
                    .iter()
                    .position(|entry| entry.selected.key == selected.key)
                else {
                    return Entry {
                        selected,
                        present: true,
                        needs_check: false,
                        outage: None,
                        last_good: None,
                    };
                };
                let mut entry = prior.swap_remove(i);
                let before = &entry.selected;
                let switched = stable
                    && entry.present
                    && (before.automatic != selected.automatic
                        || (before.member != selected.member
                            && (before.exit.is_none() || before.exit != selected.exit)));
                if switched {
                    // Mihomo moving an automatic group is routine and comes in bursts; only
                    // the probe of its new outlet below can tell the owner something.
                    let reason = match (before.automatic, selected.automatic) {
                        (true, true) => None,
                        (false, true) => Some("解除固定，恢复自动选择"),
                        _ => Some("手动切换"),
                    };
                    if let Some(reason) = reason {
                        history::node_switch(
                            root,
                            at,
                            reason,
                            &selected.group,
                            &before.label,
                            &selected.label,
                        );
                        changes.push(Change {
                            key: selected.key,
                            group: selected.group.clone(),
                            reason,
                            old: Node::from_selection(before),
                            new: Node::from_selection(&selected),
                        });
                    }
                    entry.needs_check = !(selected.managed && selected.automatic);
                } else if entry.outage.is_none() && (!stable || before.member != selected.member) {
                    entry.needs_check = false;
                }
                entry.selected = selected;
                entry.present = true;
                entry
            })
            .collect();
        // A temporarily absent group cannot prove recovery. Preserve its open
        // incident until it has a new observable outlet.
        for mut entry in prior.into_iter().filter(|entry| entry.outage.is_some()) {
            if self.groups.len() == MAX_GROUPS {
                break;
            }
            entry.present = false;
            self.groups.push(entry);
        }
        changes
    }
}

/// One Mihomo run: its config and its process. Restarting Mihomo, as a subscription update
/// does, keeps the config yet resets every automatic group to an untested default.
type Generation = (Option<(u64, u64, SystemTime)>, Option<u32>);

fn runtime_generation(root: &Path) -> Generation {
    let config = root
        .join("var/run/wrt-proxy/config.json")
        .metadata()
        .ok()
        .and_then(|config| Some((config.dev(), config.ino(), config.modified().ok()?)));
    let pid = super::status::mihomo_pid(&root.join("proc")).flatten();
    (config, pid)
}

impl Entry {
    fn apply(&mut self, root: &Path, up: bool, at: u64) -> Option<Delivery> {
        self.needs_check = !up;
        let last_good = self.last_good;
        let (incident, phase, result) = if up {
            self.last_good = Some(at);
            let incident = self.outage.take()?;
            let result = format!("中断 {} 秒", at.saturating_sub(incident.started));
            (incident, Phase::Recovered, result)
        } else {
            if self.outage.is_some() {
                return None;
            }
            let incident = Incident {
                service: SERVICE,
                started: at,
                group: Some(self.selected.key),
            };
            self.outage = Some(incident);
            (
                incident,
                Phase::Open,
                "所选节点的 HTTPS 探测失败，WAN 直连可用".into(),
            )
        };
        Some(self.report(root, (incident, phase, result), at, last_good))
    }

    fn report(
        &self,
        root: &Path,
        (incident, phase, result): (Incident, Phase, String),
        at: u64,
        last_good: Option<u64>,
    ) -> Delivery {
        let down = phase == Phase::Open;
        let text = format!(
            "{} · 分组出口{}\n分组 · {}\n当前节点 · {}\n{}\n{}时间 {}",
            super::device_name(root),
            if down { "中断" } else { "已恢复" },
            self.selected.group,
            self.selected.label,
            result,
            if down { "掉线" } else { "恢复" },
            format_time(root, at),
        );
        history::fault(root, incident, "分流出口", at, phase, last_good, &text);
        Delivery {
            service: SERVICE,
            reference: format!("{}-{}", incident.id(), if down { "down" } else { "up" }),
            text,
            outage: Some((incident, down)),
        }
    }
}

fn health(result: Option<bool>, wan: bool) -> Option<bool> {
    match result {
        Some(true) => Some(true),
        Some(false) if wan => Some(false),
        _ => None,
    }
}

pub(super) fn recheck(root: &Path, key: u64) -> &'static str {
    let result = (|| {
        let groups = Groups::read(root)?;
        let current = groups
            .selections()?
            .into_iter()
            .find(|group| group.key == key)?;
        let result = groups.exit(current.exit.as_deref()?);
        let wan = result == Some(false) && groups.wan();
        let still_current = groups.selections()?.into_iter().any(|group| {
            group.key == key && group.member == current.member && group.exit == current.exit
        });
        if !still_current {
            return None;
        }
        health(result, wan)
    })();
    match result {
        Some(true) => "当前选中的节点出口连通",
        Some(false) => "当前节点出口不可达，WAN 直连可用",
        None => "暂时无法确认该分组的出口状态",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn selection(name: &str, member: u64, automatic: bool) -> Selection {
        Selection {
            key: 1,
            automatic,
            managed: false,
            group: "自动组".into(),
            member,
            exit: Some(name.into()),
            label: name.into(),
        }
    }

    #[test]
    fn controller_gaps_and_config_reloads_do_not_invent_switches_or_recoveries() {
        let root = std::env::temp_dir().join(format!("wrt-switch-state-{}", std::process::id()));
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(root.join("var/run")).unwrap();
        let mut watch = Tracked::default();
        let at = now();
        watch.observe(&root, vec![selection("旧", 1, true)], at, true);
        assert!(!watch.groups[0].needs_check);
        watch.observe(&root, vec![selection("换配置", 2, true)], at, false);
        assert!(!watch.groups[0].needs_check);
        watch.observe(&root, vec![selection("失败", 3, false)], at, true);
        assert!(watch.groups[0].needs_check);
        assert_eq!(health(Some(false), false), None);
        assert_eq!(health(None, true), None);
        let notice = watch.groups[0].apply(&root, false, at).unwrap();
        let (incident, true) = notice.outage.unwrap() else {
            panic!("expected a new incident")
        };
        assert_eq!(incident.group, Some(1));
        assert!(watch.groups[0].apply(&root, false, at + 1).is_none());

        watch.observe(&root, Vec::new(), at + 2, true);
        assert!(!watch.groups[0].present);
        watch.observe(&root, vec![selection("恢复", 4, false)], at + 3, true);
        let notice = watch.groups[0].apply(&root, true, at + 3).unwrap();
        assert_eq!(notice.outage.unwrap().0.id(), incident.id());
        assert!(notice.text.contains("已恢复"));
        assert!(watch.groups[0].apply(&root, true, at + 4).is_none());
        let history = history::read(&root, history::Filter::operations(), 0, false).unwrap();
        assert_eq!(history.rows.len(), 1);
        let item = history::detail(&root, &history.rows[0].id, false).unwrap();
        assert!(item.text.contains("旧节点 · 换配置"));
        assert!(item.text.contains("新节点 · 失败"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn managed_automatic_moves_leave_outlet_checks_to_the_routing_monitor() {
        let root = std::env::temp_dir().join(format!("wrt-managed-quiet-{}", std::process::id()));
        let mut watch = Tracked::default();
        let mut before = selection("甲", 1, true);
        before.managed = true;
        watch.observe(&root, vec![before], 1, true);
        let mut after = selection("乙", 2, true);
        after.managed = true;
        assert!(watch.observe(&root, vec![after], 2, true).is_empty());
        assert!(!watch.groups[0].needs_check);
    }

    #[test]
    fn restoring_auto_without_changing_leaf_is_still_reported_as_a_mode_change() {
        let root = std::env::temp_dir().join(format!("wrt-mode-{}", std::process::id()));
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(root.join("var/run")).unwrap();
        let mut watch = Tracked::default();
        let at = now();
        watch.observe(&root, vec![selection("甲", 1, false)], at, true);
        let changes = watch.observe(&root, vec![selection("甲", 1, true)], at + 1, true);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].reason, "解除固定，恢复自动选择");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_automatic_switch_is_probed_but_neither_recorded_nor_announced() {
        let root = std::env::temp_dir().join(format!("wrt-switch-quiet-{}", std::process::id()));
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(root.join("var/run")).unwrap();
        let mut watch = Tracked::default();
        let at = now();
        watch.observe(&root, vec![selection("甲", 1, true)], at, true);

        let changes = watch.observe(&root, vec![selection("乙", 2, true)], at + 1, true);
        assert!(changes.is_empty());
        assert!(
            watch.groups[0].needs_check,
            "the new outlet must still be probed"
        );
        let history = history::read(&root, history::Filter::operations(), 0, false).unwrap();
        assert!(history.rows.is_empty());

        watch.observe(&root, vec![selection("丙", 3, false)], at + 2, true);
        let changes = watch.observe(&root, vec![selection("丁", 4, true)], at + 3, true);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].reason, "解除固定，恢复自动选择");
        let history = history::read(&root, history::Filter::operations(), 0, false).unwrap();
        assert_eq!(history.rows.len(), 2);
        fs::remove_dir_all(root).unwrap();
    }
}
