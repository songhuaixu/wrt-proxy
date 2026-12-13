use std::ffi::CStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::process::Command;
use std::sync::OnceLock;

use sha2::{Digest, Sha256};

use super::Trust;

const MODE_FILE: &str = "/etc/wrt-proxy-tls";
const WORKER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/wrt-tls-mbed"));
// OpenWrt 24.10.5 ipq40xx image, Mbed TLS 3.6.7-1. Its build options
// affect the opaque structure sizes used by the worker.
const LIBRARIES: [(&str, &str); 3] = [
    (
        "/usr/lib/libmbedtls.so.21",
        "426fed9762a4d3e0a9b72a2002ee4e3995f708a0cf12019dd2cf5e713df0d469",
    ),
    (
        "/usr/lib/libmbedx509.so.7",
        "e175ed47026e3ad645cca1779dd52e13781926884728ebee338c6e08c01f302b",
    ),
    (
        "/usr/lib/libmbedcrypto.so.16",
        "41545e96eacbddca2af444853a8d7284a379bbbfcac8ab09e4cfae907d6dffa2",
    ),
];

pub(super) fn command(
    trust: &Trust<'_>,
    origin: (&str, &str),
    proxy: Option<&str>,
) -> Option<Command> {
    let route = match (origin, proxy) {
        (("ipinfo.cv", "ipinfo.cv:443"), Some("127.0.0.1:17989")) => "score",
        (("openws.work.weixin.qq.com", "openws.work.weixin.qq.com:443"), None) => "wecom",
        _ => return None,
    };
    let mut mode = String::new();
    File::open(MODE_FILE)
        .ok()?
        .take(16)
        .read_to_string(&mut mode)
        .ok()?;
    match (mode.trim(), route) {
        ("score" | "all", "score") | ("all", "wecom") => {}
        _ => return None,
    }
    static EXECUTABLE: OnceLock<Option<File>> = OnceLock::new();
    let file = EXECUTABLE
        .get_or_init(|| {
            if LIBRARIES
                .iter()
                .all(|(path, hash)| matches_library(path, hash).unwrap_or(false))
            {
                executable().ok()
            } else {
                None
            }
        })
        .as_ref()?;
    let mut command = Command::new(format!("/proc/self/fd/{}", file.as_raw_fd()));
    command
        .arg(route)
        .arg(trust.bundle())
        .env_remove("LD_PRELOAD")
        .env_remove("LD_LIBRARY_PATH")
        .env_remove("LD_AUDIT");
    Some(command)
}

fn matches_library(path: &str, expected: &str) -> io::Result<bool> {
    let target = fs::canonicalize(path)?;
    if target.parent() != Some(std::path::Path::new("/usr/lib")) {
        return Ok(false);
    }
    let mut file = File::open(target)?;
    let info = file.metadata()?;
    if !info.is_file() || info.len() > 512 * 1024 {
        return Ok(false);
    }
    let mut digest = Sha256::new();
    let mut buffer = [0; 4096];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let hash = digest.finalize();
    let (pairs, remainder) = expected.as_bytes().as_chunks::<2>();
    Ok(remainder.is_empty()
        && pairs.len() == hash.len()
        && hash
            .iter()
            .zip(pairs)
            .all(|(byte, hex)| *hex == [HEX[usize::from(byte >> 4)], HEX[usize::from(byte & 15)]]))
}

fn executable() -> io::Result<File> {
    let name: &CStr = c"wrt-tls-mbed";
    // SAFETY: the pointer refers to a live NUL-terminated name.
    let fd =
        unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: memfd_create returned a new owned descriptor.
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(WORKER)?;
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
    // SAFETY: File owns the initialized fd throughout both calls.
    if unsafe { libc::fchmod(fd, 0o700) } < 0
        || unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, seals) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}
