use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use super::router::{Lock, TempFile};

const MAX_LOG_SIZE: u64 = 200_000;
const MEMORY_JOB: &[u8] = b"*/5 * * * * /usr/sbin/wrt-proxy memory-log >/dev/null 2>&1\n";
const MONITOR_USAGE: &str = "用法：wrt-proxy monitor start|stop|status|log";
const PROCESS_STOPPED: &str = "Mihomo 未运行。";
const MEMORY_READ_ERROR: &str = "无法读取 Mihomo 内存数据。";
const INVALID_LOG: &str = "内存日志路径无效。";
const CRON_WRITE_ERROR: &str = "无法写入监控计划。";
const OUTPUT_ERROR: &str = "无法输出监控结果。";

pub(super) fn run(args: &[OsString]) -> Result<(), String> {
    execute(args, &mut io::stdout().lock())
}

pub(in crate::core) enum Operation {
    Memory,
    MemoryLog,
    Start,
    Stop,
    Status,
    Log,
}

/// Parses the arguments after the router root.
pub(in crate::core) fn parse(args: &[OsString]) -> Result<Operation, &'static str> {
    let [command, extra @ ..] = args else {
        return Err(MONITOR_USAGE);
    };
    match command.to_str() {
        Some("memory") => Ok(Operation::Memory),
        Some("memory-log") => Ok(Operation::MemoryLog),
        Some("monitor") => match extra.first().and_then(|arg| arg.to_str()) {
            Some("start") => Ok(Operation::Start),
            Some("stop") => Ok(Operation::Stop),
            Some("status") => Ok(Operation::Status),
            Some("log") => Ok(Operation::Log),
            _ => Err(MONITOR_USAGE),
        },
        _ => Err(MONITOR_USAGE),
    }
}

fn execute(args: &[OsString], output: &mut impl Write) -> Result<(), String> {
    let [_, root, rest @ ..] = args else {
        return Err(MONITOR_USAGE.into());
    };
    let root = Path::new(root);
    if !root.is_absolute() {
        return Err("监控根目录必须是绝对路径。".into());
    }
    match parse(rest)? {
        Operation::Memory => output
            .write_all(memory_sample(root)?.as_bytes())
            .map_err(|_| OUTPUT_ERROR.into()),
        Operation::MemoryLog => memory_log(root, true, output),
        Operation::Start => change_monitor(root, true, output),
        Operation::Stop => change_monitor(root, false, output),
        Operation::Status => {
            let jobs = read_crontab(&root.join("etc/crontabs/root"))?.unwrap_or_default();
            report_monitor(output, jobs.split(|&byte| byte == b'\n').any(is_memory_job))
        }
        Operation::Log => memory_log(root, false, output),
    }
}

fn captured(command: &mut Command) -> Option<String> {
    let result = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    result.status.success().then_some(())?;
    String::from_utf8(result.stdout).ok()
}

fn quiet(command: &mut Command) -> bool {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

pub(super) fn memory_sample(root: &Path) -> Result<String, String> {
    let pids = captured(Command::new("pidof").arg("mihomo")).ok_or(PROCESS_STOPPED)?;
    let pid = pids
        .split_ascii_whitespace()
        .next()
        .filter(|pid| digits(pid));
    let pid = pid.ok_or(PROCESS_STOPPED)?;
    let process = fs::read_to_string(root.join("proc").join(pid).join("status"))
        .map_err(|_| MEMORY_READ_ERROR)?;
    let system = fs::read_to_string(root.join("proc/meminfo")).map_err(|_| MEMORY_READ_ERROR)?;
    let rss = numeric_field(&process, "VmRSS:").ok_or(MEMORY_READ_ERROR)?;
    let peak = numeric_field(&process, "VmHWM:").ok_or(MEMORY_READ_ERROR)?;
    let available = numeric_field(&system, "MemAvailable:").ok_or(MEMORY_READ_ERROR)?;
    let stamp = captured(Command::new("date").arg("+%Y-%m-%dT%H:%M:%S%z"))
        .ok_or("无法生成内存采样时间。")?;
    let stamp = stamp.trim_end_matches('\n');
    Ok(format!(
        "{stamp} pid={pid} rss_kib={rss} hwm_kib={peak} mem_available_kib={available}\n"
    ))
}

pub(super) fn numeric_field<'a>(source: &'a str, name: &str) -> Option<&'a str> {
    source.lines().rev().find_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        if fields.next() == Some(name) {
            fields.next().filter(|value| digits(value))
        } else {
            None
        }
    })
}

fn digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn regular_log(path: &Path) -> Result<Option<Metadata>, String> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        _ => Err(INVALID_LOG.into()),
    }
}

fn open_log(path: &Path, append: bool) -> Result<File, String> {
    let file = OpenOptions::new()
        .read(!append)
        .append(append)
        .create(append)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| INVALID_LOG)?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(INVALID_LOG.into());
    }
    Ok(file)
}

pub(super) fn memory_log(root: &Path, append: bool, output: &mut impl Write) -> Result<(), String> {
    let _lock = Lock::exclusive(&root.join("var/run/wrt-proxy-memory.lock"), false)
        .map_err(|_| "无法锁定内存日志。")?;
    let log = root.join("tmp/mihomo-memory.log");
    let rotated = root.join("tmp/mihomo-memory.log.1");
    let current = regular_log(&log)?;
    let previous = regular_log(&rotated)?;
    if !append {
        for (path, metadata) in [(&rotated, previous), (&log, current)] {
            if metadata.is_some() {
                io::copy(&mut open_log(path, false)?, output).map_err(|_| "无法读取内存日志。")?;
            }
        }
        return Ok(());
    }

    let sample = memory_sample(root)?;
    if current
        .is_some_and(|metadata| metadata.len().saturating_add(sample.len() as u64) > MAX_LOG_SIZE)
    {
        fs::rename(&log, &rotated).map_err(|_| "无法轮换内存日志。")?;
    }
    open_log(&log, true)?
        .write_all(sample.as_bytes())
        .map_err(|_| "无法写入内存日志。".into())
}

fn is_memory_job(line: &[u8]) -> bool {
    let mut fields = line
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty());
    let Some(first) = fields.next() else {
        return false;
    };
    if first.starts_with(b"#") {
        return false;
    }
    let command = if first.starts_with(b"@") { 0 } else { 4 };
    matches!(
        fields.nth(command),
        Some(b"/usr/sbin/wrt-proxy" | b"wrt-proxy")
    ) && fields.next() == Some(b"memory-log")
}

fn read_crontab(path: &Path) -> Result<Option<Vec<u8>>, String> {
    if !path.is_file() {
        return Ok(None);
    }
    fs::read(path)
        .map(Some)
        .map_err(|_| "无法读取监控计划。".into())
}

fn report_monitor(output: &mut impl Write, enabled: bool) -> Result<(), String> {
    let mode = if enabled { "enabled" } else { "disabled" };
    writeln!(output, "MEMORY_MONITOR={mode}").map_err(|_| OUTPUT_ERROR.into())
}

fn change_monitor(root: &Path, enable: bool, output: &mut impl Write) -> Result<(), String> {
    let _lock = Lock::exclusive(&root.join("var/run/wrt-proxy-monitor.lock"), false)
        .map_err(|_| "无法锁定监控计划。")?;
    let cron_dir = root.join("etc/crontabs");
    let installed = cron_dir.join("root");
    let previous = read_crontab(&installed)?;
    if !enable && previous.is_none() {
        return Ok(());
    }
    let mut updated = Vec::new();
    for line in previous
        .as_deref()
        .unwrap_or_default()
        .split_inclusive(|&byte| byte == b'\n')
    {
        if !is_memory_job(line) {
            updated.extend_from_slice(line);
            if !line.ends_with(b"\n") {
                updated.push(b'\n');
            }
        }
    }
    if enable {
        updated.extend_from_slice(MEMORY_JOB);
    }

    if previous.as_deref() != Some(&updated) {
        let mut draft =
            TempFile::new(&root.join("tmp"), "wrt-proxy-cron").map_err(|_| CRON_WRITE_ERROR)?;
        draft
            .file()
            .write_all(&updated)
            .map_err(|_| CRON_WRITE_ERROR)?;
        let installed_correctly = quiet(
            Command::new("crontab")
                .arg("-c")
                .arg(&cron_dir)
                .args(["-u", "root"])
                .arg(draft.path()),
        ) && fs::read(&installed).is_ok_and(|actual| actual == updated);
        if !installed_correctly {
            return Err(CRON_WRITE_ERROR.into());
        }
    }
    if enable
        && !quiet(Command::new("pidof").arg("crond"))
        && !quiet(Command::new(root.join("etc/init.d/cron")).arg("start"))
    {
        return Err("监控计划已写入，但无法启动 cron。".into());
    }
    report_monitor(output, enable)
}

#[cfg(test)]
mod tests;
