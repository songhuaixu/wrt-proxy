use std::fs::File;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;

use super::{Mac, Source};

pub(super) const ARP: &str = "proc/net/arp";
const MAX_TABLE_BYTES: u64 = 256 * 1024;

/// The router's own IPv4 addresses and the MAC behind each neighbor it has seen.
pub(super) struct Neighbors {
    pub(super) own: Vec<Ipv4Addr>,
    pub(super) arp: Vec<(Ipv4Addr, Mac)>,
}

impl Neighbors {
    pub(super) fn read(root: &Path) -> Self {
        Self {
            own: own_addresses(),
            arp: parse_arp(&read_table(&root.join(ARP))),
        }
    }

    pub(super) fn source(&self, client: Option<IpAddr>) -> Source {
        let address = match client.map(|ip| ip.to_canonical()) {
            Some(IpAddr::V4(address)) => address,
            Some(ip) if ip.is_loopback() => return Source::Router,
            _ => return Source::Other,
        };
        if address.is_loopback() || self.own.contains(&address) {
            return Source::Router;
        }
        self.arp
            .iter()
            .find(|(ip, _)| *ip == address)
            .map_or(Source::Unresolved(address), |&(_, mac)| Source::Device(mac))
    }
}

/// A kernel or dnsmasq table, or nothing when it cannot be read.
pub(super) fn read_table(path: &Path) -> String {
    let mut text = String::new();
    if File::open(path)
        .and_then(|file| file.take(MAX_TABLE_BYTES).read_to_string(&mut text))
        .is_err()
    {
        text.clear();
    }
    text
}

/// Complete entries of `/proc/net/arp`: `IP  HW-type  Flags  HW-address  Mask  Device`.
pub(super) fn parse_arp(text: &str) -> Vec<(Ipv4Addr, Mac)> {
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            let ip = fields.next()?.parse().ok()?;
            let mac = fields.nth(2)?.parse().ok()?;
            Some((ip, mac))
        })
        .collect()
}

/// dnsmasq leases: `expiry  MAC  IP  hostname  client-id`, with `*` for an unknown name.
pub(super) fn parse_leases(text: &str) -> Vec<(Mac, Ipv4Addr, Option<String>)> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace().skip(1);
            let mac = fields.next()?.parse().ok()?;
            let ip = fields.next()?.parse().ok()?;
            let name = fields.next().filter(|name| *name != "*").map(str::to_owned);
            Some((mac, ip, name))
        })
        .collect()
}

fn own_addresses() -> Vec<Ipv4Addr> {
    let mut list = std::ptr::null_mut();
    // SAFETY: getifaddrs stores a list it owns in `list`, released by freeifaddrs below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Vec::new();
    }
    let mut addresses = Vec::new();
    let mut entry = list;
    while !entry.is_null() {
        // SAFETY: entry points into the list, which stays valid until freeifaddrs.
        let interface = unsafe { &*entry };
        let address = interface.ifa_addr;
        // SAFETY: a non-null ifa_addr points to a sockaddr whose family says its real type.
        if !address.is_null() && i32::from(unsafe { (*address).sa_family }) == libc::AF_INET {
            // SAFETY: an AF_INET address is a sockaddr_in.
            let ipv4 = unsafe { &*address.cast::<libc::sockaddr_in>() };
            addresses.push(Ipv4Addr::from(u32::from_be(ipv4.sin_addr.s_addr)));
        }
        entry = interface.ifa_next;
    }
    // SAFETY: list came from getifaddrs and is not used after this.
    unsafe { libc::freeifaddrs(list) };
    addresses
}
