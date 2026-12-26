use std::collections::VecDeque;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use super::history::{self, Incident, Phase};
use super::status::Delivery;
use super::{format_time, now};
use crate::core::nodes::group_health::{Groups, MAX_GROUPS, Selection};
use crate::core::nodes::score_history::Ratings;

pub(super) const SERVICE: usize = 3;
const MAX_PROBES: usize = 3;
const MAX_PENDING: usize = 12;
const CONFIRM_AFTER: Duration = Duration::from_secs(30);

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
    batches: Vec<Batch>,
    next: usize,
    generation: Option<Generation>,
    initialized: bool,
}

struct Entry {
    selected: Selection,
    present: bool,
    needs_check: bool,
    candidate: Option<Candidate>,
    outage: Option<Incident>,
    last_good: Option<u64>,
}

struct Candidate {
    since: Instant,
    at: u64,
}

// A successful probe closes the node episode to new failures. The affected
// groups can still be down on other outlets, so recovery is a separate event.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Episode {
    pub(super) primary: Incident,
    node: Option<u64>,
    label: String,
    groups: Vec<(u64, String)>,
    open: Vec<(Incident, Option<u64>)>,
    waiting: Vec<u64>,
}

struct Batch {
    episode: Episode,
    announced: bool,
    dirty: bool,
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
        self.restore(root);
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

    fn restore(&mut self, root: &Path) {
        if !self.initialized {
            self.initialized = true;
            let state = history::switch_history(root);
            for mut episode in state.episodes {
                // The per-group journal is authoritative if a restart interrupted
                // the write between a group transition and its checkpoint.
                episode
                    .open
                    .retain(|(incident, _)| state.open.iter().any(|r| r.0 == *incident));
                if !episode.open.is_empty() || !episode.waiting.is_empty() {
                    self.batches.push(Batch {
                        episode,
                        announced: true,
                        dirty: false,
                    });
                }
            }
            for (incident, last_good, node) in state.open {
                if !self
                    .batches
                    .iter()
                    .any(|batch| batch.episode.open.iter().any(|r| r.0 == incident))
                {
                    Batch::join(&mut self.batches, incident, last_good, node, None);
                }
            }
        }
        // During startup the provider can still be loading. An absent group
        // must not let the other members announce recovery on its behalf.
        for batch in &mut self.batches {
            let episode = &mut batch.episode;
            for &(incident, last_good) in &episode.open {
                if let Some(group) = self.groups.iter_mut().find(|group| {
                    Some(group.selected.key) == incident.group && group.outage.is_none()
                }) {
                    group.outage = Some(incident);
                    group.last_good = last_good;
                    group.needs_check = true;
                    Episode::remember(&mut episode.groups, &group.selected);
                }
            }
            for key in &episode.waiting {
                if let Some(group) = self.groups.iter_mut().find(|g| g.selected.key == *key) {
                    group.needs_check = true;
                }
            }
        }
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
        let results = candidates.into_iter().filter_map(|(i, result)| {
            let selected = &self.groups[i].selected;
            // Only attribute the result if the original selection still holds.
            let current = readback.iter().find(|group| group.key == selected.key)?;
            if current.member != selected.member || current.exit != selected.exit {
                return None;
            }
            Some((i, health(result, wan)?))
        });
        let results = results.collect::<Vec<_>>();
        self.results(root, results, now(), Instant::now())
    }

    fn results(
        &mut self,
        root: &Path,
        results: impl IntoIterator<Item = (usize, bool)>,
        at: u64,
        sampled: Instant,
    ) -> Vec<Delivery> {
        for (i, up) in results {
            let entry = &mut self.groups[i];
            let event = entry.apply(root, up, at, sampled);
            if up {
                if !self.batches.is_empty() {
                    let node = entry.selected.exit_key();
                    for batch in &mut self.batches {
                        batch.healthy(node, entry.selected.key, event);
                    }
                }
            } else if let Some(incident) = event {
                Batch::join(
                    &mut self.batches,
                    incident,
                    entry.last_good,
                    Some(entry.selected.exit_key()),
                    Some(&entry.selected),
                );
            }
        }
        let mut notices = Vec::new();
        self.batches.retain_mut(|batch| {
            // Reconcile after the entire scan: groups sharing a probe must
            // behave identically regardless of the round-robin start index.
            batch.track_candidates(&self.groups);
            let episode = &batch.episode;
            let active = !episode.open.is_empty() || !episode.waiting.is_empty();
            if batch.dirty {
                history::checkpoint(root, episode, active);
                batch.dirty = false;
            }
            if !batch.announced || !active {
                notices.push(episode.notice(root, active, at));
                batch.announced = true;
            }
            active
        });
        notices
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
                        candidate: None,
                        outage: None,
                        last_good: None,
                    };
                };
                let mut entry = prior.swap_remove(i);
                if !stable || entry.selected.exit != selected.exit {
                    entry.interrupt(root, at);
                }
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
        for mut entry in prior {
            entry.interrupt(root, at);
            if entry.outage.is_some() && self.groups.len() < MAX_GROUPS {
                entry.present = false;
                self.groups.push(entry);
            }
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
    fn interrupt(&mut self, root: &Path, at: u64) {
        let Some(first) = self.candidate.take() else {
            return;
        };
        let event = Incident {
            service: SERVICE,
            started: first.at,
            group: Some(self.selected.key),
        };
        let text = format!(
            "分组 · {}\n原节点 · {}\n首次失败 {}\n选路已变化，未确认原节点是否恢复",
            self.selected.group,
            self.selected.label,
            format_time(root, first.at),
        );
        history::interrupted(root, event, at, &text);
    }

    fn apply(&mut self, root: &Path, up: bool, at: u64, sampled: Instant) -> Option<Incident> {
        self.needs_check = !up;
        let last_good = self.last_good;
        let incident = |started| Incident {
            service: SERVICE,
            started,
            group: Some(self.selected.key),
        };
        if up {
            self.last_good = Some(at);
            let confirmed = self.outage.take();
            let event = confirmed.or_else(|| self.candidate.take().map(|c| incident(c.at)))?;
            let text = format!(
                "分组 · {}\n当前节点 · {}\n中断 {} 秒\n恢复时间 {}",
                self.selected.group,
                self.selected.label,
                at.saturating_sub(event.started),
                format_time(root, at),
            );
            history::fault(
                root,
                event,
                "分流出口",
                at,
                Phase::Recovered,
                last_good,
                &text,
            );
            return confirmed;
        }
        if self.outage.is_some() {
            return None;
        }
        let first = self
            .candidate
            .get_or_insert(Candidate { since: sampled, at });
        if sampled.duration_since(first.since) < CONFIRM_AFTER {
            return None;
        }
        let event = incident(first.at);
        self.candidate = None;
        self.outage = Some(event);
        let text = format!(
            "分组 · {}\n当前节点 · {}\n所选节点的 HTTPS 探测失败，WAN 直连可用\n掉线时间 {}",
            self.selected.group,
            self.selected.label,
            format_time(root, event.started),
        );
        history::switch_open(root, event, last_good, &text, self.selected.exit_key());
        Some(event)
    }
}

impl Batch {
    fn join(
        batches: &mut Vec<Self>,
        incident: Incident,
        last_good: Option<u64>,
        node: Option<u64>,
        selected: Option<&Selection>,
    ) {
        // Older records lack the original node; keep those independent.
        let batch = match batches
            .iter_mut()
            .find(|b| node.is_some() && b.episode.node == node)
        {
            Some(batch) => batch,
            None => {
                batches.push(Self {
                    episode: Episode {
                        node,
                        primary: incident,
                        label: selected.map(|s| s.label.clone()).unwrap_or_default(),
                        groups: Vec::new(),
                        open: Vec::new(),
                        waiting: Vec::new(),
                    },
                    announced: selected.is_none(),
                    dirty: false,
                });
                batches.last_mut().unwrap()
            }
        };
        let episode = &mut batch.episode;
        episode.open.push((incident, last_good));
        if let Some(selected) = selected {
            episode.waiting.retain(|key| *key != selected.key);
            Episode::remember(&mut episode.groups, selected);
            batch.dirty = true;
        }
    }

    fn healthy(&mut self, node: u64, group: u64, event: Option<Incident>) {
        let episode = &mut self.episode;
        if episode.node == Some(node) {
            episode.node = None;
            self.dirty = true;
        }
        if let Some(event) = event
            && let Some(i) = episode.open.iter().position(|r| r.0 == event)
        {
            episode.open.swap_remove(i);
            self.dirty = true;
        }
        if let Some(i) = episode.waiting.iter().position(|key| *key == group) {
            episode.waiting.swap_remove(i);
            self.dirty = true;
        }
    }

    fn track_candidates(&mut self, groups: &[Entry]) {
        let episode = &mut self.episode;
        let Some(node) = episode.node else {
            return;
        };
        for entry in groups {
            let selected = &entry.selected;
            if entry.candidate.is_some()
                && selected.exit_key() == node
                && !episode.waiting.contains(&selected.key)
                && episode.waiting.len() < MAX_GROUPS
            {
                episode.waiting.push(selected.key);
                Episode::remember(&mut episode.groups, selected);
                self.dirty = true;
            }
        }
    }
}

impl Episode {
    fn remember(groups: &mut Vec<(u64, String)>, selected: &Selection) {
        if groups.len() < MAX_GROUPS && !groups.iter().any(|g| g.0 == selected.key) {
            groups.push((selected.key, selected.group.clone()));
        }
    }

    fn notice(&self, root: &Path, down: bool, at: u64) -> Delivery {
        let incident = self.primary;
        let mut groups = String::new();
        for (_, label) in &self.groups {
            if groups.len() + label.len() > 1024 {
                groups.push_str(&format!("…共 {} 组", self.groups.len()));
                break;
            }
            if !groups.is_empty() {
                groups.push('、');
            }
            groups.push_str(label);
        }
        if !self.label.is_empty() {
            groups.push_str("\n故障节点 · ");
            groups.push_str(&self.label);
        }
        let result = if down {
            "所选节点的 HTTPS 探测失败，WAN 直连可用".into()
        } else {
            format!("中断 {} 秒", at.saturating_sub(incident.started))
        };
        let text = format!(
            "{} · 分组出口{}\n分组 · {}\n{}\n{}时间 {}",
            super::device_name(root),
            if down { "中断" } else { "已恢复" },
            groups,
            result,
            if down { "掉线" } else { "恢复" },
            format_time(root, if down { incident.started } else { at }),
        );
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

    struct Scenario {
        root: std::path::PathBuf,
        watch: Tracked,
        at: u64,
        start: Instant,
    }

    impl Scenario {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("wrt-{name}-{}", std::process::id()));
            fs::create_dir_all(root.join("etc")).unwrap();
            fs::create_dir_all(root.join("var/run")).unwrap();
            Self {
                root,
                watch: Tracked::default(),
                at: now() - 180,
                start: Instant::now(),
            }
        }

        fn step(
            &mut self,
            seconds: u64,
            outlets: &[&str],
            samples: &[(usize, bool)],
        ) -> Vec<Delivery> {
            let selections = outlets
                .iter()
                .enumerate()
                .map(|(i, name)| Selection {
                    key: i as u64,
                    group: format!("组{i}"),
                    ..selection(name, crate::core::nodes::node_key(name), true)
                })
                .collect();
            let at = self.at + seconds;
            self.watch.observe(&self.root, selections, at, true);
            self.watch.restore(&self.root);
            self.watch.results(
                &self.root,
                samples.iter().copied(),
                at,
                self.start + Duration::from_secs(seconds),
            )
        }
    }

    impl Drop for Scenario {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.root).unwrap();
        }
    }

    #[test]
    fn pending_peer_holds_recovery_until_it_has_a_good_sample() {
        let mut s = Scenario::new("pending-peer");
        assert!(s.step(0, &["X", "Z"], &[(0, false)]).is_empty());
        let down = s.step(30, &["X", "X"], &[(1, false), (0, false)]);
        assert_eq!(down.len(), 1);
        assert!(s.step(45, &["Y", "X"], &[(0, true), (1, false)]).is_empty());
        assert!(s.step(60, &["Y", "X"], &[(1, false)]).is_empty());
        let up = s.step(75, &["Y", "X"], &[(1, true)]);
        assert_eq!(up.len(), 1);
        assert_eq!(up[0].event_number(), down[0].event_number());
        assert!(up[0].text.contains("组0") && up[0].text.contains("组1"));
    }

    #[test]
    fn pending_only_episode_survives_restart_and_unknown_results() {
        let mut s = Scenario::new("pending-restart");
        s.step(0, &["X", "Z"], &[(0, false)]);
        let first = s.step(30, &["X", "X"], &[(0, false), (1, false)]);
        assert!(s.step(45, &["Y", "X"], &[(0, true)]).is_empty());
        s.watch = Tracked::default();
        assert!(s.step(60, &["Y", "X"], &[]).is_empty());
        assert!(s.watch.groups[1].needs_check);
        let up = s.step(75, &["Y", "X"], &[(1, true)]);
        assert_eq!(up.len(), 1);
        assert_eq!(up[0].event_number(), first[0].event_number());
        assert!(up[0].text.contains("已恢复"));
        assert!(history::switch_history(&s.root).episodes.is_empty());
    }

    #[test]
    fn healthy_node_can_fail_again_while_an_old_group_stays_down() {
        let mut s = Scenario::new("node-relapse");
        let failed = [(0, false), (1, false)];
        s.step(0, &["X", "X", "Z"], &failed);
        let first = s.step(30, &["X", "X", "Z"], &failed);
        assert_eq!(first.len(), 1);
        assert!(
            s.step(45, &["X", "Y", "Z"], &[(0, true), (1, false)])
                .is_empty()
        );
        s.watch = Tracked::default();
        assert!(s.step(60, &["X", "Y", "X"], &[(2, false)]).is_empty());
        let second = s.step(90, &["X", "Y", "X"], &[(2, false)]);
        assert_eq!(second.len(), 1);
        assert_ne!(second[0].event_number(), first[0].event_number());
        assert!(second[0].text.contains("组2") && !second[0].text.contains("组1"));
        let up = s.step(105, &["X", "Y", "X"], &[(1, true)]);
        assert_eq!(up[0].event_number(), first[0].event_number());
        let up = s.step(120, &["X", "Y", "X"], &[(2, true)]);
        assert_eq!(up[0].event_number(), second[0].event_number());
    }

    #[test]
    fn restart_after_partial_recovery_preserves_original_notice() {
        let mut s = Scenario::new("partial-restart");
        s.step(0, &["X", "Z"], &[(0, false)]);
        let first = s.step(30, &["X", "X"], &[(0, false), (1, false)]);
        assert!(s.step(60, &["X", "X"], &[(1, false)]).is_empty());
        assert!(s.step(75, &["Y", "X"], &[(0, true)]).is_empty());
        s.watch = Tracked::default();
        let last = s.step(90, &["Y", "Z"], &[(1, true)]);
        assert_eq!(last.len(), 1);
        assert_eq!(last[0].event_number(), first[0].event_number());
        for field in ["组0", "组1", "故障节点 · X", "中断 90 秒"] {
            assert!(last[0].text.contains(field), "{}", last[0].text);
        }
        s.watch = Tracked::default();
        assert!(s.step(105, &["Y", "Z"], &[(1, true)]).is_empty());
    }

    #[test]
    fn switching_before_confirmation_retains_failure_without_claiming_recovery() {
        let mut s = Scenario::new("short-switch");
        s.step(0, &["X"], &[(0, false)]);
        assert!(s.step(15, &["Y"], &[(0, false)]).is_empty());
        let report = history::read(&s.root, history::Filter::fault(SERVICE), 0, false).unwrap();
        assert_eq!(report.rows.len(), 1);
        let detail = history::detail(&s.root, &report.rows[0].id, false).unwrap();
        assert!(detail.text.contains("X") && detail.text.contains("未确认"));
        assert!(!detail.text.contains("已恢复"));
        assert!(history::switch_history(&s.root).open.is_empty());
        assert_eq!(history::weekly(&s.root, &[SERVICE]).unwrap().0[0].count, 0);
        assert!(s.step(30, &["Y"], &[(0, false)]).is_empty());
        let down = s.step(45, &["Y"], &[(0, false)]);
        assert_eq!(down[0].outage.unwrap().0.started, s.at + 15);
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
        let start = Instant::now();
        let sample = |watch: &mut Tracked, up, seconds| {
            watch.results(
                &root,
                [(0, up)],
                at + seconds,
                start + Duration::from_secs(seconds),
            )
        };
        assert!(sample(&mut watch, false, 0).is_empty());
        assert!(sample(&mut watch, false, 29).is_empty());
        let notice = sample(&mut watch, false, 30).pop().unwrap();
        let (incident, true) = notice.outage.unwrap() else {
            panic!("expected a new incident")
        };
        assert_eq!(incident.group, Some(1));
        assert_eq!(incident.started, at);
        assert!(sample(&mut watch, false, 31).is_empty());

        watch.observe(&root, Vec::new(), at + 32, true);
        assert!(!watch.groups[0].present);
        watch.observe(&root, vec![selection("恢复", 4, false)], at + 33, true);
        let notice = sample(&mut watch, true, 33).pop().unwrap();
        assert_eq!(notice.outage.unwrap().0.id(), incident.id());
        assert!(notice.text.contains("已恢复"));
        assert!(sample(&mut watch, true, 34).is_empty());
        let history = history::read(&root, history::Filter::operations(), 0, false).unwrap();
        assert_eq!(history.rows.len(), 1);
        let item = history::detail(&root, &history.rows[0].id, false).unwrap();
        assert!(item.text.contains("旧节点 · 换配置"));
        assert!(item.text.contains("新节点 · 失败"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn brief_failures_and_new_outlets_do_not_inherit_the_debounce_timer() {
        let root = std::env::temp_dir().join(format!("wrt-brief-{}", std::process::id()));
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(root.join("var/run")).unwrap();
        let mut watch = Tracked::default();
        let at = now() - 100;
        let start = Instant::now();
        let sample = |watch: &mut Tracked, up, seconds| {
            watch.results(
                &root,
                [(0, up)],
                at + seconds,
                start + Duration::from_secs(seconds),
            )
        };
        watch.observe(&root, vec![selection("甲", 1, true)], at, true);
        assert!(sample(&mut watch, false, 0).is_empty());
        assert!(sample(&mut watch, true, 15).is_empty());
        assert!(history::switch_history(&root).open.is_empty());
        assert_eq!(history::weekly(&root, &[SERVICE]).unwrap().0[0].count, 1);
        watch.observe(&root, vec![selection("乙", 2, true)], at + 20, true);
        assert!(sample(&mut watch, false, 20).is_empty());
        watch.observe(&root, vec![selection("丙", 3, true)], at + 50, true);
        assert!(sample(&mut watch, false, 50).is_empty());
        let notice = sample(&mut watch, false, 80).pop().unwrap();
        assert_eq!(notice.outage.unwrap().0.started, at + 50);
        assert!(notice.text.contains("丙"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shared_outlet_recovers_only_after_both_groups_even_after_restart() {
        let root = std::env::temp_dir().join(format!("wrt-shared-{}", std::process::id()));
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(root.join("var/run")).unwrap();
        let mut watch = Tracked::default();
        let at = now();
        let start = Instant::now();
        let groups = |names: [&str; 3]| {
            names
                .into_iter()
                .enumerate()
                .map(|(i, name)| Selection {
                    key: i as u64,
                    group: format!("组{i}"),
                    ..selection(name, i as u64, true)
                })
                .collect()
        };
        watch.observe(&root, groups(["甲", "甲", "乙"]), at, true);
        let down = [(0, false), (1, false), (2, false)];
        assert!(watch.results(&root, down, at, start).is_empty());
        let later = start + Duration::from_secs(30);
        let notices = watch.results(&root, down, at + 30, later);
        assert_eq!(notices.len(), 2);
        assert!(notices[0].text.contains("组0") && notices[0].text.contains("组1"));
        assert!(notices[0].text.contains("\n故障节点 · 甲"));
        assert!(!notices[0].text.contains("组2"));
        assert_eq!(history::switch_history(&root).open.len(), 3);

        let mut watch = Tracked::default();
        let mut visible = groups(["丙", "丁", "丙"]);
        visible.remove(1);
        watch.observe(&root, visible, at + 31, false);
        watch.restore(&root);
        let partial = watch.results(&root, [(0, true), (1, true)], at + 32, later);
        assert_eq!(partial.len(), 1);
        assert!(partial[0].text.contains("组2"));
        assert_eq!(history::switch_history(&root).open.len(), 1);
        watch.observe(&root, groups(["丙", "丁", "丙"]), at + 33, true);
        watch.restore(&root);
        let last = watch.results(&root, [(1, true)], at + 33, later);
        assert_eq!(last.len(), 1);
        assert!(last[0].text.contains("组0") && last[0].text.contains("组1"));
        assert!(history::switch_history(&root).open.is_empty());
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
