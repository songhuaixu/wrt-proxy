use std::collections::VecDeque;
use std::time::{Duration, Instant};

const MAX_QUEUED: usize = 12;
const MAX_IN_FLIGHT: usize = 4;
const RETRY: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub(super) struct Route<Target> {
    pub(super) recipient: Target,
    pub(super) backup: Option<Target>,
}

struct Publication<Message, Target> {
    notification: Message,
    paths: Vec<Path<Target>>,
    expires: Option<Instant>,
}

struct Path<Target> {
    destination: Target,
    backup: Option<Target>,
    using_backup: bool,
    state: State,
}

#[derive(Clone, Copy)]
enum State {
    Waiting(Instant),
    Sending(u64),
    Done,
}

#[derive(Clone, Copy)]
pub(super) enum Outcome {
    Accepted,
    Rejected,
    Unknown,
}

pub(super) struct Attempt<Message, Target> {
    pub(super) token: u64,
    pub(super) notification: Message,
    pub(super) destination: Target,
    pub(super) using_backup: bool,
}

pub(super) struct Outbox<Message, Target> {
    publications: VecDeque<Publication<Message, Target>>,
    next_token: u64,
}

impl<Message: Clone, Target: Clone + Eq> Outbox<Message, Target> {
    pub(super) fn new() -> Self {
        Self {
            publications: VecDeque::new(),
            next_token: 0,
        }
    }

    pub(super) fn has_room(&self) -> bool {
        self.publications.len() < MAX_QUEUED
    }

    pub(super) fn discard_waiting(&mut self, discard: impl Fn(&Message) -> bool) {
        self.publications.retain_mut(|item| {
            if item
                .paths
                .iter()
                .any(|path| matches!(path.state, State::Waiting(_)))
                && discard(&item.notification)
            {
                for path in &mut item.paths {
                    if matches!(path.state, State::Waiting(_)) {
                        path.state = State::Done;
                    }
                }
            }
            item.paths
                .iter()
                .any(|path| !matches!(path.state, State::Done))
        });
    }

    pub(super) fn enqueue(
        &mut self,
        notification: Message,
        routes: &[Route<Target>],
        expires: Option<Instant>,
        at: Instant,
    ) {
        if !self.has_room() || routes.is_empty() {
            return;
        }
        let publication = Publication {
            notification,
            paths: routes
                .iter()
                .map(|route| Path {
                    destination: route.recipient.clone(),
                    backup: route.backup.clone(),
                    using_backup: false,
                    state: State::Waiting(at),
                })
                .collect(),
            expires,
        };
        self.publications.push_back(publication);
    }

    pub(super) fn next(
        &mut self,
        ready: impl Fn(&Target) -> bool,
        at: Instant,
    ) -> Option<Attempt<Message, Target>> {
        self.publications.retain(|item| {
            item.paths
                .iter()
                .any(|path| !matches!(path.state, State::Done))
        });
        let mut busy = Vec::new();
        for item in &mut self.publications {
            for path in &mut item.paths {
                if matches!(path.state, State::Sending(_)) {
                    busy.push(path.destination.clone());
                } else if item.expires.is_some_and(|until| until <= at) {
                    path.state = State::Done;
                }
            }
        }
        if busy.len() >= MAX_IN_FLIGHT {
            return None;
        }
        for item in &mut self.publications {
            for path in &mut item.paths {
                if !matches!(path.state, State::Waiting(due) if due <= at) {
                    continue;
                }
                if !ready(&path.destination) {
                    let Some(backup) = path.backup.take_if(|backup| ready(backup)) else {
                        continue;
                    };
                    path.destination = backup;
                    path.using_backup = true;
                }
                if busy.contains(&path.destination) {
                    continue;
                }
                self.next_token += 1;
                path.state = State::Sending(self.next_token);
                return Some(Attempt {
                    token: self.next_token,
                    notification: item.notification.clone(),
                    destination: path.destination.clone(),
                    using_backup: path.using_backup,
                });
            }
        }
        None
    }

    pub(super) fn settle(&mut self, token: u64, outcome: Outcome, at: Instant) {
        let Some(path) = self
            .publications
            .iter_mut()
            .flat_map(|item| &mut item.paths)
            .find(|path| matches!(path.state, State::Sending(current) if current == token))
        else {
            return;
        };
        path.state = match outcome {
            Outcome::Accepted => State::Done,
            Outcome::Rejected if let Some(backup) = path.backup.take() => {
                path.destination = backup;
                path.using_backup = true;
                State::Waiting(at)
            }
            _ => State::Waiting(at + RETRY),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_messages_progress_independently_for_different_channels() {
        let at = Instant::now();
        let mut queue = Outbox::new();
        let routes = [
            Route {
                recipient: "企微",
                backup: None,
            },
            Route {
                recipient: "自定义入口",
                backup: None,
            },
        ];
        queue.enqueue("first", &routes, None, at);
        queue.enqueue("second", &routes, None, at);
        let first_bot = queue.next(|_| true, at).unwrap();
        let first_custom = queue.next(|_| true, at).unwrap();
        assert_eq!(
            (first_bot.destination, first_bot.notification),
            ("企微", "first")
        );
        assert_eq!(
            (first_custom.destination, first_custom.notification),
            ("自定义入口", "first")
        );
        assert!(queue.next(|_| true, at).is_none());
        queue.settle(first_custom.token, Outcome::Accepted, at);
        let second_custom = queue.next(|_| true, at).unwrap();
        assert_eq!(
            (second_custom.destination, second_custom.notification),
            ("自定义入口", "second")
        );
        queue.settle(second_custom.token, Outcome::Accepted, at);
        queue.settle(first_bot.token, Outcome::Rejected, at);
        let second_bot = queue.next(|_| true, at).unwrap();
        assert_eq!(
            (second_bot.destination, second_bot.notification),
            ("企微", "second")
        );
        queue.settle(second_bot.token, Outcome::Accepted, at);
        assert!(queue.next(|_| true, at).is_none());
        let retry = queue.next(|_| true, at + RETRY).unwrap();
        assert_eq!((retry.destination, retry.notification), ("企微", "first"));
    }

    #[test]
    fn fallback_replaces_only_its_route_and_samples_expire() {
        let at = Instant::now();
        let mut queue = Outbox::new();
        let routes = [
            Route {
                recipient: "primary",
                backup: Some("fallback"),
            },
            Route {
                recipient: "another",
                backup: None,
            },
        ];
        queue.enqueue("event", &routes, None, at);
        let first = queue.next(|_| true, at).unwrap();
        queue.settle(first.token, Outcome::Rejected, at);
        let backup = queue.next(|_| true, at).unwrap();
        let other = queue.next(|_| true, at).unwrap();
        assert_eq!(backup.destination, "fallback");
        assert!(backup.using_backup);
        assert_eq!(other.destination, "another");
        queue.settle(backup.token, Outcome::Accepted, at);
        queue.settle(other.token, Outcome::Accepted, at);
        queue.enqueue("sample", &routes, Some(at + RETRY), at);
        assert!(queue.next(|_| false, at).is_none());
        assert!(queue.next(|_| true, at + RETRY).is_none());
    }
}
