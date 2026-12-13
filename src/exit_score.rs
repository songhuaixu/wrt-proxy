use std::net::IpAddr;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ScoreBatch {
    pub snapshot: String,
    pub rows: Vec<ScoreRow>,
    pub checked: usize,
    pub rate_limited: bool,
    #[serde(default)]
    pub blocked: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub(crate) struct ScoreRow {
    pub ip: Option<IpAddr>,
    pub score: Option<u8>,
    #[serde(default)]
    pub status: ScoreStatus,
    #[serde(default)]
    pub ip_at: Option<u64>,
    #[serde(default)]
    pub score_at: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ScoreStatus {
    #[default]
    Pending,
    Scored,
    SelectorUnavailable,
    ExitUnavailable,
    ExitTimeout,
    SnapshotMissing,
    ScoreTimeout,
    ScoreUnavailable,
    RateLimited,
    Blocked,
}

impl ScoreStatus {
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Pending => "未查询",
            Self::Scored => "无评分",
            Self::SelectorUnavailable => "不可选",
            Self::ExitUnavailable => "IP失败",
            Self::ExitTimeout => "IP超时",
            Self::SnapshotMissing => "无记录",
            Self::ScoreTimeout => "分超时",
            Self::ScoreUnavailable => "分失败",
            Self::RateLimited => "限流",
            Self::Blocked => "已拒绝",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "未查询",
            Self::Scored => "有评分",
            Self::SelectorUnavailable => "节点无法选择",
            Self::ExitUnavailable => "出口连接失败",
            Self::ExitTimeout => "出口查询超时",
            Self::SnapshotMissing => "公开快照无记录",
            Self::ScoreTimeout => "评分查询超时",
            Self::ScoreUnavailable => "评分查询失败",
            Self::RateLimited => "IPinfo.CV 限流",
            Self::Blocked => "IPinfo.CV 拒绝访问",
        }
    }
}

pub(crate) fn measurement_time() -> Option<u64> {
    Some(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs())
}

impl ScoreRow {
    pub fn order(self) -> (bool, std::cmp::Reverse<u8>) {
        match self.score {
            Some(score) => (false, std::cmp::Reverse(score)),
            None => (true, std::cmp::Reverse(0)),
        }
    }
}

pub(crate) fn billing_multiplier(label: &str) -> Option<f64> {
    label
        .rsplit(|ch: char| ch.is_whitespace() || ch == '|')
        .find_map(|part| {
            let value = part.strip_suffix(['x', 'X', '×'])?;
            if value.len() > 8
                || !value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b'.')
            {
                return None;
            }
            value.parse::<f64>().ok()
        })
}
