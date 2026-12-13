//! Proxied traffic per device and per day: a resident sampler and the ledger it keeps.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::net::Ipv4Addr;
use std::path::Path;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

mod flows;
mod ledger;
mod neighbors;
mod sampler;
mod show;
mod tally;
#[cfg(test)]
mod tests;

const USAGE: &str = "用法：wrt-proxy usage run|show [--days <1–8>]";

pub(super) enum Operation {
    Run,
    Show(u8),
}

/// Parses the arguments after the router root.
pub(super) fn parse(args: &[OsString]) -> Result<Operation, &'static str> {
    let args: Option<Vec<_>> = args.iter().map(|arg| arg.to_str()).collect();
    match args.ok_or(USAGE)?.as_slice() {
        ["run"] => Ok(Operation::Run),
        ["show"] => Ok(Operation::Show(1)),
        ["show", "--days", days] => days
            .parse()
            .ok()
            .filter(|days| (1..=ledger::MAX_DAYS).contains(days))
            .map(Operation::Show)
            .ok_or(USAGE),
        _ => Err(USAGE),
    }
}

pub(super) fn run(args: &[OsString]) -> Result<(), String> {
    let [_, root, rest @ ..] = args else {
        return Err(USAGE.into());
    };
    let root = Path::new(root);
    if !root.is_absolute() {
        return Err("请指定绝对路由器根目录。".into());
    }
    match parse(rest)? {
        Operation::Run => sampler::run(root),
        Operation::Show(days) => show::run(root, days, io::stdout().lock()),
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Days since 1970-01-01 in a zone `offset` seconds east of UTC.
fn local_date(epoch: u64, offset: i64) -> u32 {
    let seconds = i64::try_from(epoch)
        .unwrap_or(i64::MAX)
        .saturating_add(offset);
    u32::try_from(seconds.div_euclid(86_400)).unwrap_or(0)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Bytes {
    up: u64,
    down: u64,
}

impl Bytes {
    fn plus(self, other: Self) -> Self {
        Self {
            up: self.up.saturating_add(other.up),
            down: self.down.saturating_add(other.down),
        }
    }

    /// The growth since `earlier`, or None when either counter went backwards.
    fn since(self, earlier: Self) -> Option<Self> {
        Some(Self {
            up: self.up.checked_sub(earlier.up)?,
            down: self.down.checked_sub(earlier.down)?,
        })
    }

    fn beyond(self, counted: Self) -> Self {
        Self {
            up: self.up.saturating_sub(counted.up),
            down: self.down.saturating_sub(counted.down),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Mac([u8; 6]);

impl Mac {
    fn tail(self) -> String {
        format!("{:02x}:{:02x}", self.0[4], self.0[5])
    }
}

impl FromStr for Mac {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        let mut bytes = [0; 6];
        let mut parts = text.split(':');
        for byte in &mut bytes {
            let part = parts.next().filter(|part| part.len() == 2).ok_or(())?;
            *byte = u8::from_str_radix(part, 16).map_err(|_| ())?;
        }
        if parts.next().is_some() || bytes == [0; 6] {
            return Err(());
        }
        Ok(Self(bytes))
    }
}

impl fmt::Display for Mac {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, f] = self.0;
        write!(formatter, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{f:02x}")
    }
}

/// Where proxied bytes came from. `Other` holds sources past a day's limit and non-IPv4 clients.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Source {
    Router,
    Device(Mac),
    Unresolved(Ipv4Addr),
    Other,
}

impl fmt::Display for Source {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Router => formatter.write_str("router"),
            Self::Device(mac) => write!(formatter, "mac:{mac}"),
            Self::Unresolved(ip) => write!(formatter, "ip:{ip}"),
            Self::Other => formatter.write_str("other"),
        }
    }
}

impl FromStr for Source {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        match text {
            "router" => Ok(Self::Router),
            "other" => Ok(Self::Other),
            _ => match text.split_once(':') {
                Some(("mac", mac)) => mac.parse().map(Self::Device),
                Some(("ip", ip)) => ip.parse().map(Self::Unresolved).map_err(|_| ()),
                _ => Err(()),
            },
        }
    }
}

impl Serialize for Source {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Source {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(|()| de::Error::custom("invalid traffic source"))
    }
}
