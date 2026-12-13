use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use super::node_key;
use crate::core::router::TempFile;
use crate::exit_score::{ScoreRow, ScoreStatus};

const NAME: &str = "wrt-proxy-last-scores.v1";
const LIMIT: usize = 9 * 1024;
const MISSING: u8 = 254;
const UNKNOWN: u8 = 255;

pub(super) fn save(root: &Path, names: &[String], rows: &[ScoreRow]) {
    let parent = root.join("var/run");
    let Ok(mut file) = TempFile::new(&parent, NAME) else {
        return;
    };
    let mut data = Vec::with_capacity(9 * rows.len());
    for (name, row) in names.iter().zip(rows) {
        data.extend_from_slice(&node_key(name).to_be_bytes());
        data.push(row.score.unwrap_or(match row.status {
            ScoreStatus::SnapshotMissing => MISSING,
            _ => UNKNOWN,
        }));
    }
    if file.file().write_all(&data).is_ok() {
        let _ = fs::rename(file.path(), parent.join(NAME));
    }
}

#[derive(Default)]
pub(in crate::core) struct Ratings(Vec<u8>);

impl Ratings {
    pub(in crate::core) fn read(root: &Path) -> Self {
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(root.join("var/run").join(NAME))
        else {
            return Self::default();
        };
        let mut bytes = Vec::new();
        if !file
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() <= LIMIT as u64)
            || file.take(LIMIT as u64 + 1).read_to_end(&mut bytes).is_err()
            || bytes.len() > LIMIT
            || !bytes.len().is_multiple_of(9)
        {
            return Self::default();
        }
        Self(bytes)
    }

    pub(in crate::core) fn describe(&self, key: u64) -> String {
        let key = key.to_be_bytes();
        match self
            .0
            .as_chunks::<9>()
            .0
            .iter()
            .find(|entry| entry[..8] == key)
            .map(|entry| entry[8])
        {
            Some(score @ 0..=100) => format!("{score} 分"),
            Some(MISSING) => "无公开快照".into(),
            _ => "暂无评分".into(),
        }
    }
}
