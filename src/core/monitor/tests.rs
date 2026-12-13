use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

const SAMPLE: &str =
    "2026-12-04T10:00:00+0900 pid=242 rss_kib=51 hwm_kib=62 mem_available_kib=2048\n";

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "wrt-monitor-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        let fixture = Self(path);
        for directory in ["tmp", "var/run", "etc/crontabs"] {
            fs::create_dir_all(fixture.0.join(directory)).unwrap();
        }
        fixture.write("proc/242/status", "VmRSS: 51 kB\nVmHWM: 62 kB\n");
        fixture.write("proc/meminfo", "MemTotal: 4096 kB\nMemAvailable: 2048 kB\n");
        fixture.write("pid", "242 909\n");
        fixture.script(
            "bin/pidof",
            r#"case "$1" in
                mihomo) /bin/cat "$WRT_PROXY_MONITOR_FIXTURE/pid" ;;
                crond) [ -f "$WRT_PROXY_MONITOR_FIXTURE/cron-started" ] ;;
                *) exit 1 ;;
            esac"#,
        );
        fixture.script("bin/date", "printf '2026-12-04T10:00:00+0900\\n'");
        fixture.script(
            "bin/crontab",
            r#"[ "$1" = -c ] && [ "$3" = -u ] && [ "$4" = root ] || exit 1
            /bin/cp "$5" "$2/root" || exit 1
            printf '%s\n' install >> "$WRT_PROXY_MONITOR_FIXTURE/cron-calls""#,
        );
        fixture.script(
            "etc/init.d/cron",
            r#"[ "$1" = start ] && : > "$WRT_PROXY_MONITOR_FIXTURE/cron-started""#,
        );
        fixture
    }

    fn write(&self, path: &str, content: impl AsRef<[u8]>) -> PathBuf {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    fn script(&self, path: &str, content: &str) {
        let executable = self.write(path, format!("#!/bin/sh\n{content}\n"));
        fs::set_permissions(executable, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.0.join(path)).unwrap()
    }

    fn run(&self, args: &str) -> Result<String, String> {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "core::monitor::tests::fixture_process"])
            .env("WRT_PROXY_MONITOR_FIXTURE", &self.0)
            .env("WRT_PROXY_MONITOR_ARGS", args)
            .env("PATH", self.0.join("bin"))
            .output()
            .unwrap();
        assert!(child.status.success(), "{child:?}");
        match self.read("error") {
            error if error.is_empty() => Ok(self.read("output")),
            error => Err(error),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn fixture_process() {
    let Some(root) = std::env::var_os("WRT_PROXY_MONITOR_FIXTURE") else {
        return;
    };
    let root = PathBuf::from(root);
    let command = std::env::var("WRT_PROXY_MONITOR_ARGS").unwrap();
    let args = [
        OsString::from("router-monitor"),
        root.clone().into_os_string(),
    ]
    .into_iter()
    .chain(command.split_ascii_whitespace().map(OsString::from))
    .collect::<Vec<_>>();
    let mut output = Vec::new();
    let error = execute(&args, &mut output).err().unwrap_or_default();
    fs::write(root.join("output"), output).unwrap();
    fs::write(root.join("error"), error).unwrap();
}

#[test]
fn memory_rotates_and_reads_both_generations() {
    let fixture = Fixture::new();
    assert_eq!(fixture.run("memory").unwrap(), SAMPLE);
    let old = "x".repeat(MAX_LOG_SIZE as usize);
    let log = fixture.write("tmp/mihomo-memory.log", &old);
    fixture.write("tmp/mihomo-memory.log.1", "old generation\n");
    assert_eq!(fixture.run("memory-log").unwrap(), "");
    assert_eq!(log.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(fixture.read("tmp/mihomo-memory.log"), SAMPLE);
    assert_eq!(fixture.run("memory-log").unwrap(), "");
    assert_eq!(fixture.read("tmp/mihomo-memory.log.1"), old);
    assert_eq!(
        fixture.run("monitor log").unwrap(),
        format!("{old}{SAMPLE}{SAMPLE}")
    );
}

#[test]
fn invalid_process_and_log_paths_do_not_write_samples() {
    let fixture = Fixture::new();
    fixture.write("pid", "../242\n");
    assert_eq!(fixture.run("memory").unwrap_err(), PROCESS_STOPPED);
    fixture.write("pid", "242\n");
    fixture.write("proc/242/status", "VmRSS: 51 kB\nVmHWM: -62 kB\n");
    assert_eq!(fixture.run("memory-log").unwrap_err(), MEMORY_READ_ERROR);
    let log = fixture.0.join("tmp/mihomo-memory.log");
    assert!(!log.exists());
    let target = fixture.write("sentinel", "keep\n");
    symlink(target, &log).unwrap();
    assert_eq!(fixture.run("memory-log").unwrap_err(), INVALID_LOG);
    assert_eq!(fixture.run("monitor log").unwrap_err(), INVALID_LOG);
    assert_eq!(fixture.read("sentinel"), "keep\n");
}

#[test]
fn monitor_changes_only_owned_jobs_and_is_idempotent() {
    let fixture = Fixture::new();
    let other = "# 1 * * * * /usr/sbin/wrt-proxy memory-log\n15 4 * * * /usr/sbin/backup\n";
    let job = std::str::from_utf8(MEMORY_JOB).unwrap();
    assert_eq!(fixture.run("monitor stop").unwrap(), "");
    fixture.write(
        "etc/crontabs/root",
        format!("{other}{job}@reboot wrt-proxy memory-log\n"),
    );
    assert_eq!(
        fixture.run("monitor status").unwrap(),
        "MEMORY_MONITOR=enabled\n"
    );
    assert_eq!(
        fixture.run("monitor start").unwrap(),
        "MEMORY_MONITOR=enabled\n"
    );
    assert_eq!(
        fixture.run("monitor start").unwrap(),
        "MEMORY_MONITOR=enabled\n"
    );
    assert_eq!(fixture.read("etc/crontabs/root"), format!("{other}{job}"));
    assert_eq!(fixture.read("cron-calls"), "install\n");
    assert!(fixture.0.join("cron-started").exists());
    assert_eq!(
        fixture.run("monitor stop").unwrap(),
        "MEMORY_MONITOR=disabled\n"
    );
    assert_eq!(
        fixture.run("monitor status").unwrap(),
        "MEMORY_MONITOR=disabled\n"
    );
    assert_eq!(fixture.read("etc/crontabs/root"), other);
    assert_eq!(fixture.read("cron-calls"), "install\ninstall\n");
}

#[test]
fn monitor_reports_install_and_service_failures() {
    let fixture = Fixture::new();
    fixture.script("bin/crontab", "exit 0");
    assert_eq!(fixture.run("monitor start").unwrap_err(), CRON_WRITE_ERROR);
    assert!(!fixture.0.join("etc/crontabs/root").exists());

    let fixture = Fixture::new();
    fixture.script("etc/init.d/cron", "exit 1");
    let error = fixture.run("monitor start").unwrap_err();
    assert!(error.contains("监控计划已写入"));
    assert_eq!(fixture.read("etc/crontabs/root").as_bytes(), MEMORY_JOB);
    assert_eq!(fixture.run("monitor invalid").unwrap_err(), MONITOR_USAGE);
}
