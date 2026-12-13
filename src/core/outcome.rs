//! Failures the panel recovers from, and the exit code each leaves a CLI command with.
//!
//! Errors travel as `String` through every CLI layer, so the kind is recorded where the
//! error is raised and read back when the command exits. It is never derived from text.
use std::cell::Cell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Recoverable {
    CatalogChanged,
    MembersChanged,
    WriteUnverified,
    SubscriptionRolledBack,
}

const ALL: [Recoverable; 4] = [
    Recoverable::CatalogChanged,
    Recoverable::MembersChanged,
    Recoverable::WriteUnverified,
    Recoverable::SubscriptionRolledBack,
];

thread_local! {
    static RAISED: Cell<Option<Recoverable>> = const { Cell::new(None) };
}

impl Recoverable {
    pub(crate) const fn message(self) -> &'static str {
        match self {
            Self::CatalogChanged => "分组列表已变更，请重新打开分组列表。",
            Self::MembersChanged => "可选成员已变更，请刷新后重新选择。",
            Self::WriteUnverified => "请求已提交，暂时无法确认实际选择。",
            Self::SubscriptionRolledBack => "已恢复更新前的订阅文件。",
        }
    }

    /// Codes 0–2 are success, failure and usage; 126 and above belong to the shell.
    pub(crate) const fn exit_code(self) -> u8 {
        match self {
            Self::CatalogChanged => 3,
            Self::MembersChanged => 4,
            Self::WriteUnverified => 5,
            Self::SubscriptionRolledBack => 6,
        }
    }

    pub(crate) fn from_exit_code(code: i32) -> Option<Self> {
        ALL.into_iter()
            .find(|kind| i32::from(kind.exit_code()) == code)
    }

    /// Records this failure on the current thread and returns its message.
    pub(crate) fn raise(self) -> String {
        RAISED.set(Some(self));
        self.message().into()
    }
}

/// Takes the failure raised on this thread if `error`, the text the command fails with,
/// still ends with its message; a failure that a caller replaced or swallowed is dropped.
pub(crate) fn take(error: &str) -> Option<Recoverable> {
    RAISED.take().filter(|kind| error.ends_with(kind.message()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_raised_failure_is_taken_once() {
        let error = Recoverable::MembersChanged.raise();

        assert_eq!(take(&error), Some(Recoverable::MembersChanged));
        assert_eq!(take(&error), None);
    }

    #[test]
    fn a_failure_replaced_by_another_error_is_not_taken() {
        let _swallowed = Recoverable::CatalogChanged.raise();

        assert_eq!(take("订阅操作失败。"), None);
        assert_eq!(take(Recoverable::CatalogChanged.message()), None);
    }

    #[test]
    fn exit_codes_round_trip_and_leave_plain_failure_alone() {
        for kind in ALL {
            assert_eq!(
                Recoverable::from_exit_code(kind.exit_code().into()),
                Some(kind)
            );
        }
        assert_eq!(Recoverable::from_exit_code(1), None);
        assert_eq!(Recoverable::from_exit_code(0), None);
    }

    #[test]
    fn a_failure_raised_on_another_thread_is_not_taken_here() {
        let error = std::thread::spawn(|| Recoverable::WriteUnverified.raise())
            .join()
            .unwrap();

        assert_eq!(take(&error), None);
    }
}
