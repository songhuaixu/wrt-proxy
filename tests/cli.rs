use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

struct BackendFixture(PathBuf);

impl BackendFixture {
    fn new(body: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "wrt-proxy-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let path = root.join("backend");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self(root)
    }

    fn self_check(&self) -> Output {
        Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
            .arg("--self-check")
            .arg(self.0.join("backend"))
            .output()
            .unwrap()
    }
}

impl Drop for BackendFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn self_check_negotiates_the_version_without_entering_the_terminal() {
    let backend =
        BackendFixture::new(r#"test "$*" = 'tui-api v1 version' || exit 33; echo '{"version":1}'"#);
    let result = backend.self_check();
    assert!(result.status.success(), "{result:?}");
    assert!(result.stdout.is_empty());
    assert!(result.stderr.is_empty());
}

#[test]
fn self_check_rejects_an_incompatible_backend_before_activation() {
    let result = BackendFixture::new(r#"echo '{"version":2}'"#).self_check();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("2"));
}

#[test]
fn ordinary_invocation_requires_a_terminal() {
    let backend = BackendFixture::new("exit 99");
    let result = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
        .arg(backend.0.join("backend"))
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("交互终端"));
}

#[test]
fn version_and_usage_are_visible_without_a_router() {
    let binary = env!("CARGO_BIN_EXE_wrt-proxy");
    let version = Command::new(binary).arg("--version").output().unwrap();
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).contains(env!("CARGO_PKG_VERSION")));

    let usage = Command::new(binary)
        .arg("unknown-command")
        .output()
        .unwrap();
    assert!(!usage.status.success());
    assert!(String::from_utf8_lossy(&usage.stderr).contains("用法"));

    let help = Command::new(binary).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("快速上手"));
    let checked = Command::new(binary).arg("--self-check").output().unwrap();
    assert!(checked.status.success(), "{checked:?}");
    assert!(checked.stdout.is_empty());
    assert!(checked.stderr.is_empty());
}

#[test]
fn setup_reports_missing_assets_and_rejects_a_bad_download_without_touching_configuration() {
    let fixture = BackendFixture::new("exit 33");
    let root = &fixture.0;
    for dir in [
        "etc/mihomo",
        "etc/init.d",
        "usr/bin",
        "var/run",
        "tmp",
        "assets",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let config = root.join("etc/mihomo/config.json");
    let original = r#"{"proxy-providers":{"primary":{"type":"http","path":"./providers/primary.yaml","url":"https://example.test/token"}},"custom":true}"#;
    fs::write(&config, original).unwrap();
    let rules = root.join("etc/mihomo/china4.nft");
    let engine = root.join("usr/bin/mihomo");
    let execute = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_wrt-proxy"))
            .arg("--router-root")
            .arg(root)
            .arg("setup")
            .args(args)
            .output()
            .unwrap()
    };
    let checked = execute(&["--check"]);
    assert!(!checked.status.success());
    assert!(!root.join("var/run/wrt-proxy-lifecycle.lock").exists());

    let offline = root.join("assets");
    fs::write(offline.join("china.txt"), vec![b'a'; 64_574]).unwrap();
    let failed = execute(&["--offline", offline.to_str().unwrap()]);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("SHA-256"));
    assert_eq!(fs::read_to_string(&config).unwrap(), original);
    assert!(!rules.exists() && !engine.exists());
    assert!(!root.join("etc/init.d/mihomo-lite").exists());
    assert!(fs::read_dir(root.join("tmp")).unwrap().next().is_none());
}

mod pty {
    use super::*;
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::path::Path;
    use std::process::{Child, ExitStatus, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    const WAIT_LIMIT: Duration = Duration::from_secs(4);

    struct Terminal {
        master: File,
        slave: File,
        starting_flags: libc::tcflag_t,
        process: Child,
        history: Vec<u8>,
        size: (u16, u16),
    }

    impl Terminal {
        fn start(backend: &BackendFixture) -> Self {
            Self::start_at(backend, 80, 24)
        }

        fn start_at(backend: &BackendFixture, columns: u16, rows: u16) -> Self {
            let mut command = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"));
            command.arg(backend.0.join("backend"));
            Self::start_command_at(command, columns, rows)
        }

        fn start_command(command: Command) -> Self {
            Self::start_command_at(command, 80, 24)
        }

        fn start_command_at(mut command: Command, columns: u16, rows: u16) -> Self {
            let mut master = -1;
            let mut slave = -1;
            let mut size = libc::winsize {
                ws_row: rows,
                ws_col: columns,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: openpty initializes two owned descriptors; optional buffers are null.
            let result = unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    // A raw pointer: macOS takes *mut winsize, Linux *const.
                    &raw mut size,
                )
            };
            assert_eq!(result, 0, "openpty: {}", io::Error::last_os_error());
            // SAFETY: openpty succeeded and these descriptors have not been transferred before.
            let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
            let starting_flags = flags(&slave);
            // SAFETY: fcntl accepts an open fd and the integer O_NONBLOCK for this command.
            let result =
                unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
            assert_eq!(result, 0, "fcntl: {}", io::Error::last_os_error());
            let process = command
                .env("TERM", "xterm-256color")
                .stdin(Stdio::from(slave.try_clone().unwrap()))
                .stdout(Stdio::from(slave.try_clone().unwrap()))
                .stderr(Stdio::from(slave.try_clone().unwrap()))
                .spawn()
                .unwrap();
            Self {
                master,
                slave,
                starting_flags,
                process,
                history: Vec::new(),
                size: (columns, rows),
            }
        }

        fn wait_for(&mut self, text: &str) {
            self.wait_visible(&[text]);
        }

        fn wait_visible(&mut self, expected: &[&str]) {
            let started = Instant::now();
            loop {
                self.read_available();
                let screen = displayed_screen(&self.history, self.size);
                if expected
                    .iter()
                    .all(|text| screen.lines().any(|line| line.contains(text)))
                {
                    return;
                }
                assert!(
                    started.elapsed() < WAIT_LIMIT,
                    "terminal did not show {expected:?} together\n{screen}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }

        fn reader_pid(&mut self, path: &Path) -> i32 {
            wait_for_value(|| {
                self.read_available();
                fs::read_to_string(path).ok()?.trim().parse().ok()
            })
        }

        fn read_available(&mut self) {
            let mut buffer = [0u8; 4096];
            loop {
                match self.master.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => self.history.extend_from_slice(&buffer[..read]),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => panic!("reading terminal: {error}"),
                }
            }
        }

        fn keys(&mut self, mut keys: &[u8]) {
            let started = Instant::now();
            while !keys.is_empty() {
                match self.master.write(keys) {
                    Ok(count) if count > 0 => keys = &keys[count..],
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        assert!(
                            started.elapsed() < WAIT_LIMIT,
                            "terminal did not read input"
                        );
                        self.read_available();
                        thread::sleep(Duration::from_millis(1));
                    }
                    result => panic!("writing terminal: {result:?}"),
                }
            }
        }

        fn has_shown(&self, text: &str) -> bool {
            contains_terminal_text(&self.history, text)
        }

        fn resize(&mut self, columns: u16, rows: u16) {
            let size = libc::winsize {
                ws_row: rows,
                ws_col: columns,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: the slave is open and TIOCSWINSZ reads a winsize struct.
            let result = unsafe { libc::ioctl(self.slave.as_raw_fd(), libc::TIOCSWINSZ, &size) };
            assert_eq!(result, 0, "TIOCSWINSZ: {}", io::Error::last_os_error());
            self.size = (columns, rows);
            let id = i32::try_from(self.process.id()).unwrap();
            // SAFETY: this detached PTY child is alive but has no foreground group.
            assert_eq!(unsafe { libc::kill(id, libc::SIGWINCH) }, 0);
        }

        fn confirm_restored(&mut self) {
            let status = self.wait_restored();
            assert!(status.success(), "{status}");
        }

        fn wait_restored(&mut self) -> ExitStatus {
            wait_until(|| {
                self.read_available();
                self.has_shown("\x1b[?1049l")
            });
            let started = Instant::now();
            let status = loop {
                if let Some(status) = self.process.try_wait().unwrap() {
                    break status;
                }
                assert!(started.elapsed() < WAIT_LIMIT, "terminal did not exit");
                thread::sleep(Duration::from_millis(10));
            };
            #[cfg(target_os = "macos")]
            {
                // macOS clears the transient PENDIN bit on the first input readiness
                // check after returning to canonical mode. No input bytes are read.
                let mut fd = libc::pollfd {
                    fd: self.slave.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: fd is initialized and its file remains open.
                assert!(unsafe { libc::poll(&mut fd, 1, 0) } >= 0);
            }
            assert_eq!(flags(&self.slave), self.starting_flags);
            status
        }

        fn last_shown(&self, text: &str) -> Option<usize> {
            self.history
                .windows(text.len())
                .rposition(|part| part == text.as_bytes())
        }
    }

    impl Drop for Terminal {
        fn drop(&mut self) {
            if self.process.try_wait().ok().flatten().is_none() {
                let _ = self.process.kill();
                let _ = self.process.wait();
            }
        }
    }

    fn wait_until(mut predicate: impl FnMut() -> bool) {
        wait_for_value(|| predicate().then_some(()));
    }

    fn wait_for_value<T>(mut read: impl FnMut() -> Option<T>) -> T {
        let started = Instant::now();
        loop {
            if let Some(value) = read() {
                return value;
            }
            assert!(
                started.elapsed() < WAIT_LIMIT,
                "backend event did not occur"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn request_log(backend: &BackendFixture) -> String {
        fs::read_to_string(backend.0.join("requests")).unwrap_or_default()
    }

    fn contains_terminal_text(bytes: &[u8], text: &str) -> bool {
        if text.starts_with('\x1b') {
            return bytes
                .windows(text.len())
                .any(|part| part == text.as_bytes());
        }
        let mut displayed = Vec::with_capacity(bytes.len());
        let mut cursor = 0;
        while let Some(&byte) = bytes.get(cursor) {
            if bytes[cursor..].starts_with(b"\x1b[") {
                cursor += 2;
                while let Some(&control) = bytes.get(cursor) {
                    cursor += 1;
                    if (b'@'..=b'~').contains(&control) {
                        break;
                    }
                }
            } else {
                displayed.push(byte);
                cursor += 1;
            }
        }
        displayed
            .windows(text.len())
            .any(|part| part == text.as_bytes())
    }

    fn displayed_screen(bytes: &[u8], (columns, rows): (u16, u16)) -> String {
        let mut cells = vec![vec![' '; usize::from(columns)]; usize::from(rows)];
        let text = String::from_utf8_lossy(bytes);
        let mut remaining = text.as_ref();
        let (mut row, mut column) = (0, 0);
        while let Some(character) = remaining.chars().next() {
            if let Some(csi) = remaining.strip_prefix("\x1b[") {
                let Some(end) = csi.find(|ch: char| ('@'..='~').contains(&ch)) else {
                    break;
                };
                let params = &csi[..end];
                let mut coordinates = params.split(';');
                let mut position = || {
                    coordinates
                        .next()
                        .and_then(|n| n.parse::<usize>().ok())
                        .unwrap_or(1)
                        .saturating_sub(1)
                };
                match csi.as_bytes()[end] {
                    b'H' | b'f' => (row, column) = (position(), position()),
                    b'J' if params == "2" => cells.iter_mut().for_each(|line| line.fill(' ')),
                    _ => {}
                }
                remaining = &csi[end + 1..];
                continue;
            }
            let (glyph, rest) = remaining.split_at(character.len_utf8());
            remaining = rest;
            if character == '\r' {
                column = 0;
            } else if character == '\n' {
                row += 1;
            } else if !character.is_control() {
                let width = ratatui::text::Line::raw(glyph).width();
                if let Some(line) = cells.get_mut(row)
                    && width > 0
                    && column + width <= line.len()
                {
                    // Replacing either cell of a wide glyph clears its old display.
                    if line[column] == '\0' {
                        line[column - 1] = ' ';
                    }
                    if line.get(column + width) == Some(&'\0') {
                        line[column + width] = ' ';
                    }
                    line[column] = character;
                    line[column + 1..column + width].fill('\0');
                }
                column += width;
            }
        }
        cells
            .into_iter()
            .flat_map(|line| line.into_iter().chain(['\n']))
            .filter(|&character| character != '\0')
            .collect()
    }

    fn flags(file: &File) -> libc::tcflag_t {
        let mut state = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: tcgetattr writes a complete termios on success.
        let result = unsafe { libc::tcgetattr(file.as_raw_fd(), state.as_mut_ptr()) };
        assert_eq!(result, 0, "tcgetattr: {}", io::Error::last_os_error());
        // SAFETY: tcgetattr succeeded just above.
        unsafe { state.assume_init().c_lflag }
    }

    fn sample_backend() -> BackendFixture {
        BackendFixture::new(
            r#"
            printf '%s\n' "$3" >> "${0%/*}/requests"
            case "$3" in
              dashboard) echo '{"active":true,"mihomo":true,"available_kib":4096,"subscription":"primary"}';;
              vpn-status) echo '{"phase":"disconnected"}';;
              proxy-selection) echo '{"node":"node-a","mode":"fixed"}';;
              nodes) echo '{"snapshot":"snapshot","nodes":[{"label":"node-a","alive":true,"delay_ms":45}]}';;
              subscriptions) echo '{"active":"primary","profiles":["primary","backup"]}';;
              select-node)
                test "$4" = snapshot && test "$5" = 0 || exit 33
                printf '%s\n' selected-node >> "${0%/*}/actions"
                echo '{"message":"selected-node"}';;
              use-subscription)
                test "$4" = backup || exit 33
                printf '%s\n' 'switch failed' 'rolled back' '已恢复更新前的订阅文件。' >&2; exit 6;;
              *) exit 33;;
            esac
            "#,
        )
    }

    #[test]
    fn setup_initializes_once_and_preserves_the_existing_configuration() {
        let fixture = BackendFixture::new("exit 33");
        let root = &fixture.0;
        let config = root.join("etc/mihomo/config.json");
        let init = root.join("etc/init.d/wrt-proxy");
        let engine = root.join("usr/bin/mihomo");
        let command = || {
            let mut command = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"));
            command.arg("--router-root").arg(root).arg("setup");
            command
        };
        assert!(!command().arg("--check").output().unwrap().status.success());
        for directory in ["etc/mihomo", "etc/init.d", "usr/bin", "var/run"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        fs::write(
            root.join("etc/mihomo/china4.nft"),
            "define CHINA4 = { 192.0.2.0/24 }",
        )
        .unwrap();
        fs::write(root.join("etc/init.d/mihomo-lite"), "#!/bin/sh\nexit 99\n").unwrap();
        fs::set_permissions(
            root.join("etc/init.d/mihomo-lite"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::write(&engine, "#!/bin/sh\nexit 77\n").unwrap();
        fs::set_permissions(&engine, fs::Permissions::from_mode(0o755)).unwrap();
        let check = command().arg("--check").output().unwrap();
        assert!(!check.status.success());
        assert!(String::from_utf8_lossy(&check.stderr).contains("初始化尚未完成"));
        assert!(!root.join("var/run/wrt-proxy-lifecycle.lock").exists());

        let url = "https://example.test/subscribe?token=fixture-private";
        let mut rejected = Terminal::start_command(command());
        rejected.wait_for("订阅 HTTP(S) URL");
        rejected.keys(format!("{url}\r").as_bytes());
        rejected.wait_for("Mihomo 配置校验失败");
        assert!(!wait_for_value(|| rejected.process.try_wait().unwrap()).success());
        assert!(!rejected.has_shown(url));
        assert!(!config.exists() && !init.exists());

        fs::write(
            &engine,
            "#!/bin/sh\ntest \"$1\" = -t && test \"$4\" = -f && test -s \"$5\"\n",
        )
        .unwrap();
        let mut accepted = Terminal::start_command(command());
        accepted.wait_for("订阅 HTTP(S) URL");
        accepted.keys(format!("{url}\r").as_bytes());
        accepted.wait_for("初始化就绪");
        assert!(wait_for_value(|| accepted.process.try_wait().unwrap()).success());
        assert!(!accepted.has_shown(url));
        let saved = fs::read(&config).unwrap();
        let service = fs::read(&init).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        assert_eq!(value["proxy-providers"]["primary"]["url"], url);
        assert_eq!(value["external-controller"], "127.0.0.1:9090");
        assert_eq!(value["secret"].as_str().unwrap().len(), 48);
        assert_eq!(
            fs::metadata(&config).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(service, include_bytes!("../src/core/wrt-proxy.init"));
        assert!(command().arg("--check").output().unwrap().status.success());
        assert!(command().output().unwrap().status.success());
        assert_eq!(fs::read(config).unwrap(), saved);
        assert_eq!(fs::read(init).unwrap(), service);
    }

    #[test]
    fn native_entry_loads_and_refreshes_its_own_overview() {
        let fixture = BackendFixture::new("exit 33");
        let profile = fixture.0.join("etc/mihomo/subscriptions/active");
        fs::create_dir_all(profile.parent().unwrap()).unwrap();
        fs::write(&profile, "native-primary ready\n").unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"));
        command
            .arg("--router-root")
            .arg(&fixture.0)
            .env("PATH", &fixture.0);
        let mut terminal = Terminal::start_command(command);
        terminal.wait_for("native-primary");
        fs::write(&profile, "native-backup ready\n").unwrap();
        terminal.keys(b"r");
        terminal.wait_for("native-backup");
        terminal.keys(b"q");
        terminal.confirm_restored();
    }

    #[test]
    fn offline_mock_displays_memory_and_service_status_independently() {
        let backend = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock-router");
        for (scenario, mihomo, vpn, memory) in [
            ("normal", "运行中", "内网 VPN 已连接", "41.0 MiB"),
            ("low-memory", "运行中", "内网 VPN 已连接", "16.0 MiB"),
            ("vpn-offline", "运行中", "内网 VPN 未连接", "41.0 MiB"),
            ("proxy-offline", "未运行", "内网 VPN 已连接", "41.0 MiB"),
        ] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"));
            command
                .arg(&backend)
                .env("WRT_PROXY_MOCK_SCENARIO", scenario);
            let mut terminal = Terminal::start_command(command);
            terminal.wait_visible(&["offline-demo", "Mihomo", mihomo, vpn]);

            terminal.keys(b"\x1b[Z\x1b[Z");
            terminal.wait_visible(&[memory, "尚未运行"]);
            terminal.keys(b"q");
            terminal.confirm_restored();
        }
    }

    #[test]
    fn offline_node_scores_display_in_descending_order_and_open_details() {
        let backend = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock-router");
        let mut command = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"));
        command.arg(backend);
        let mut terminal = Terminal::start_command(command);
        terminal.wait_visible(&["offline-demo"]);
        terminal.keys(b"2");
        terminal.wait_visible(&["PROXY"]);
        terminal.keys(b"l");
        terminal.wait_visible(&["X 出口评分", "备用节点"]);
        terminal.keys(b"x");
        terminal.wait_visible(&[
            "评分降序",
            "2 个同出口节点",
            "9.9.9.9",
            "IP超时",
            "有评分 3/4",
        ]);
        let screen = displayed_screen(&terminal.history, terminal.size);
        assert!(!screen.contains("东京 Tokyo"), "{screen}");
        terminal.keys(b"j\r");
        terminal.wait_visible(&["东京 Tokyo", "大阪 Osaka", "0.5×", "32 ms"]);
        let screen = displayed_screen(&terminal.history, terminal.size);
        assert!(
            screen.find("东京 Tokyo") < screen.find("8.8.8.8"),
            "{screen}"
        );
        terminal.keys(b"ji");
        terminal.wait_visible(&[
            "节点详情",
            "出口 9.9.9.9",
            "IPinfo.CV 92/100",
            "查 IP 时间 2026",
            "查评分时间 2026",
            "延迟时间 2026",
        ]);
        terminal.keys(b"\x1b");
        terminal.wait_visible(&["评分降序", "大阪 Osaka"]);
        terminal.keys(b"\x1b[F");
        terminal.keys(b"i");
        terminal.wait_visible(&["IPinfo.CV 无评分", "出口查询超时"]);
        terminal.keys(b"\x1b");
        terminal.wait_visible(&["评分降序", "备用节点"]);
        terminal.keys(b"e");
        terminal.wait_visible(&["有评分 4/4", "本轮查 1", "1.1.1.1"]);
        terminal.keys(b"s");
        terminal.wait_visible(&["倍率升序", "大阪 Osaka", "东京 Tokyo"]);
        let screen = displayed_screen(&terminal.history, terminal.size);
        assert!(
            screen.find("大阪 Osaka") < screen.find("东京 Tokyo"),
            "{screen}"
        );
        terminal.keys(b"q");
        terminal.confirm_restored();
    }

    #[test]
    fn diagnostic_result_keeps_the_failure_and_hint_visible_while_the_report_scrolls() {
        let backend = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock-router");
        for (scenario, title, failure, hint) in [
            ("dns-offline", "本机 DNS 异常", "本机 DNS", "检查 dnsmasq"),
            (
                "proxy-offline",
                "代理核心未运行",
                "Mihomo 进程",
                "检查 Mihomo",
            ),
            (
                "wan-offline",
                "缺少 IPv4 默认路由",
                "IPv4 默认路由",
                "检查 WAN",
            ),
        ] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"));
            command
                .arg(&backend)
                .env("WRT_PROXY_MOCK_SCENARIO", scenario);
            let mut terminal = Terminal::start_command_at(command, 36, 10);
            terminal.wait_visible(&["offline-demo"]);
            terminal.keys(b"4");
            terminal.wait_visible(&["运行网络诊断", "尚未运行"]);
            terminal.keys(b"\r");
            let first = format!("首个失败项 {failure}");
            terminal.wait_visible(&[title, &first, hint, "原始报告"]);
            terminal.keys(b"\x1b[F");
            terminal.wait_visible(&[title, &first, "DIAGNOSIS="]);
            terminal.keys(b"\x1b");
            terminal.wait_visible(&[title, hint, "查看上次诊断结果"]);
            terminal.keys(b"q");
            terminal.confirm_restored();
        }
    }

    #[test]
    fn route_match_only_reads_on_submit_or_refresh_and_works_in_phone_and_desktop_terminals() {
        for (columns, rows) in [(36, 10), (80, 24)] {
            let backend = BackendFixture::new(
                r#"
                root=${0%/*}
                case "$*" in
                  'tui-api v1 dashboard')
                    echo '{"active":true,"mihomo":true,"available_kib":41984,"subscription":"route-fixture"}';;
                  'tui-api v1 route-match')
                    IFS= read -r target
                    if IFS= read -r extra; then exit 33; fi
                    printf '%s\n' "$target" >> "$root/queries"
                    if [ -f "$root/offline" ]; then printf '%s\n' 'Mihomo 未运行。' >&2; exit 2; fi
                    case "$target" in
                      example.com)
                        if [ -f "$root/changed" ]; then
                          echo '{"total":1,"omitted":0,"routes":[{"count":1,"rule":"RuleSet","payload":"更新后的规则","chain":["DIRECT"]}]}'
                        else
                          echo '{"total":3,"omitted":0,"routes":[{"count":2,"rule":"DomainSuffix","payload":"example.com","chain":["PROXY","日本","东京"]},{"count":1,"rule":"Match","payload":"","chain":["DIRECT"]}]}'
                        fi;;
                      192.0.2.10) echo '{"total":0,"omitted":0,"routes":[]}';;
                      *) exit 33;;
                    esac;;
                  *) exit 33;;
                esac
                "#,
            );
            let queries = backend.0.join("queries");
            let mut terminal = Terminal::start_at(&backend, columns, rows);
            terminal.wait_visible(&["route-fixture"]);
            terminal.keys(b"4");
            terminal.wait_visible(&["分流命中查询"]);
            terminal.keys(b"j\r");
            terminal.wait_visible(&["域名、IPv4 或 IPv6", "Enter 查询"]);
            assert!(!queries.exists());
            terminal.keys(b"\r");
            terminal.wait_visible(&["请输入有效的域名"]);
            assert!(!queries.exists());

            terminal.keys(b"Example.COM.\r");
            terminal.wait_visible(&[
                "命中 3 条",
                "DomainSuffix example.com",
                "PROXY → 日本 → 东京",
                "出口",
            ]);
            terminal.keys(b"j");
            terminal.wait_visible(&["路径 2/2", "DIRECT"]);
            terminal.keys(b"k");
            terminal.wait_visible(&["路径 1/2", "DomainSuffix example.com"]);
            assert_eq!(fs::read_to_string(&queries).unwrap(), "example.com\n");
            fs::write(backend.0.join("changed"), "").unwrap();
            terminal.keys(b"r");
            terminal.wait_visible(&["路径 1/1", "RuleSet 更新后的规则", "出口变化 · 上次 东京"]);

            terminal.keys(b"\r");
            terminal.wait_visible(&["域名、IPv4 或 IPv6"]);
            terminal.keys(&[0x7f; "example.com".len()]);
            terminal.keys(b"192.0.2.10\r");
            terminal.wait_visible(&["未观察到匹配连接", "目标有流量时按 R 再查"]);
            fs::write(backend.0.join("offline"), "").unwrap();
            terminal.keys(b"r");
            terminal.wait_visible(&["查询失败", "Mihomo 未运行"]);
            terminal.keys(b"\x1b");
            terminal.wait_visible(&["运行网络诊断", "分流命中查询"]);
            terminal.keys(b"j");
            assert_eq!(
                fs::read_to_string(&queries).unwrap(),
                "example.com\nexample.com\n192.0.2.10\n192.0.2.10\n"
            );
            terminal.keys(b"q");
            terminal.confirm_restored();
        }
    }

    #[test]
    fn route_observation_and_rule_source_only_read_after_their_shortcuts() {
        for (columns, rows) in [(36, 10), (80, 24)] {
            let backend = BackendFixture::new(
                r#"
                root=${0%/*}
                case "$*" in
                  'tui-api v1 dashboard')
                    echo '{"active":true,"mihomo":true,"available_kib":4096,"subscription":"office"}';;
                  'tui-api v1 route-match')
                    IFS= read -r target
                    [ "$target" = example.org ] || exit 32
                    echo '{"total":0,"omitted":0,"routes":[]}';;
                  'tui-api v1 route-watch')
                    IFS= read -r target
                    [ "$target" = example.org ] || exit 32
                    echo watch >> "$root/requests"
                    echo $$ > "$root/watch-pid"
                    [ ! -e "$root/slow" ] || exec sleep 20
                    echo '{"total":1,"omitted":0,"routes":[{"count":1,"rule":"RuleSet","payload":"office-sites","chain":["PROXY","node"],"rule_key":"office-rules"}]}';;
                  'tui-api v1 rule-source office-rules')
                    echo rules >> "$root/requests"
                    echo '{"matches":1,"index":6,"policy":"PROXY","disabled":false}';;
                  *) exit 33;;
                esac
                "#,
            );
            let mut terminal = Terminal::start_at(&backend, columns, rows);
            terminal.wait_for("office");
            terminal.keys(b"4");
            terminal.wait_for("分流命中查询");
            terminal.keys(b"j\rexample.org\r");
            terminal.wait_visible(&["未观察到匹配连接", "W 观察"]);
            assert!(request_log(&backend).is_empty());
            fs::write(backend.0.join("slow"), "").unwrap();
            terminal.keys(b"w");
            terminal.wait_visible(&["正在观察连接", "Esc 停止观察"]);
            let pid = terminal.reader_pid(&backend.0.join("watch-pid"));
            terminal.keys(b"\x1b");
            terminal.wait_for("未观察到匹配连接");
            // SAFETY: the fixture records the process ID of its local watch command.
            wait_until(|| unsafe { libc::kill(pid, 0) == -1 });
            fs::remove_file(backend.0.join("slow")).unwrap();
            terminal.keys(b"w");
            terminal.wait_visible(&["已捕获匹配连接", "RuleSet office-sites", "I 规则"]);
            assert_eq!(request_log(&backend), "watch\nwatch\n");
            terminal.keys(b"i");
            terminal.wait_visible(&[
                "规则来源",
                "规则集",
                "office-sites",
                "策略",
                "PROXY",
                "规则表第 7 条",
            ]);
            assert!(
                displayed_screen(&terminal.history, terminal.size)
                    .lines()
                    .any(|line| line.trim() == "规则来源")
            );
            terminal.keys(b"\x1b");
            terminal.wait_visible(&["RuleSet office-sites", "I 规则"]);
            terminal.keys(b"q");
            terminal.confirm_restored();
            assert_eq!(request_log(&backend), "watch\nwatch\nrules\n");
        }
    }

    #[test]
    fn phone_can_manage_the_vpn_and_read_diagnostic_history() {
        let backend = BackendFixture::new(
            r#"
            root=${0%/*}
            case "$*" in
              'tui-api v1 dashboard')
                echo '{"active":true,"mihomo":true,"available_kib":16384,"subscription":"phone-primary"}';;
              'tui-api v1 vpn-status')
                phase=disconnected
                if [ -f "$root/vpn-phase" ]; then IFS= read -r phase < "$root/vpn-phase"; fi
                printf '{"phase":"%s"}\n' "$phase";;
              'tui-api v1 proxy-selection')
                echo '{"node":"node-a-with-a-long-name-that-will-be-clipped","mode":"auto"}';;
              'tui-api v1 nodes')
                echo '{"snapshot":"demo","nodes":[{"label":"node-a-with-a-long-name-that-will-be-clipped","alive":true,"delay_ms":45}]}';;
              'vpn connect')
                echo 'vpn connect' >> "$root/actions"
                echo connecting > "$root/vpn-phase";;
              'vpn disconnect')
                echo 'vpn disconnect' >> "$root/actions"
                echo disconnected > "$root/vpn-phase";;
              diagnose)
                echo diagnose >> "$root/actions"
                printf '%s\n' 'fixture DNS OK' '===== 诊断结论 =====' 'DIAGNOSIS=ROUTER_OK';;
              *) exit 33;;
            esac
            "#,
        );
        let actions = backend.0.join("actions");
        let mut terminal = Terminal::start_at(&backend, 36, 10);
        terminal.wait_visible(&["phone-primary", "内网 VPN 未连接", "V 管理", "Q 退出"]);

        terminal.keys(b"V");
        terminal.wait_visible(&["连接内网 VPN", "断开内网 VPN", "Q 退出"]);
        terminal.keys(b"\x1b");
        terminal.wait_visible(&["phone-primary", "V 管理"]);
        terminal.keys(b"v");
        terminal.wait_visible(&["断开内网 VPN"]);
        terminal.keys(b"\r");
        terminal.wait_visible(&["连接内网 VPN", "Enter 确认", "Esc 取消"]);
        assert!(!actions.exists());
        terminal.keys(b"\r");
        terminal.wait_visible(&["连接中", "二次验证"]);
        assert_eq!(fs::read_to_string(&actions).unwrap(), "vpn connect\n");

        fs::write(backend.0.join("vpn-phase"), "connected\n").unwrap();
        terminal.keys(b"R");
        terminal.wait_visible(&["已连接", "断开内网 VPN"]);
        terminal.keys(b"\x1b[H\x1b[B\r");
        terminal.wait_visible(&["断开内网 VPN", "Enter 确认"]);
        assert_eq!(fs::read_to_string(&actions).unwrap(), "vpn connect\n");
        terminal.keys(b"\r");
        terminal.wait_visible(&["未连接", "断开内网 VPN"]);
        assert_eq!(
            fs::read_to_string(&actions).unwrap(),
            "vpn connect\nvpn disconnect\n"
        );

        terminal.keys(b"4");
        terminal.wait_visible(&["16.0 MiB", "尚未运行", "运行网络诊断", "Q 退出"]);
        assert_eq!(
            fs::read_to_string(&actions).unwrap(),
            "vpn connect\nvpn disconnect\n"
        );
        terminal.keys(b"\r");
        terminal.wait_visible(&["fixture DNS OK"]);
        terminal.keys(b"\x1b");
        terminal.wait_visible(&["16.0 MiB", "上次诊断", "路由器连通通过"]);
        terminal.keys(b"1");
        terminal.wait_visible(&["phone-primary", "V 管理"]);
        terminal.keys(b"2l");
        terminal.wait_visible(&["当前节点 自动", "恢复自动选节点", "可用", "45 ms", "Q 退出"]);
        terminal.keys(b"4");
        terminal.wait_visible(&["16.0 MiB", "上次诊断", "路由器连通通过"]);
        terminal.keys(b"\x1b[H\x1b[B\r");
        terminal.wait_visible(&["fixture DNS OK"]);
        terminal.keys(b"q");
        terminal.confirm_restored();
        assert_eq!(
            fs::read_to_string(&actions).unwrap(),
            "vpn connect\nvpn disconnect\ndiagnose\n"
        );

        let mut reopened = Terminal::start_at(&backend, 36, 10);
        reopened.wait_visible(&["phone-primary"]);
        reopened.keys(b"4");
        reopened.wait_visible(&["16.0 MiB", "尚未运行"]);
        reopened.keys(b"q");
        reopened.confirm_restored();
    }

    fn slow_dashboard_backend() -> BackendFixture {
        BackendFixture::new(
            r#"
            root=${0%/*}
            wait_for_release() {
                echo "$$" > "$root/$1-started"
                attempts=0
                while [ ! -e "$root/$1-release" ] && [ "$attempts" -lt 160 ]; do
                  sleep 0.05
                  attempts=$((attempts + 1))
                done
            }
            case "$*" in
              'tui-api v1 dashboard')
                echo '{"active":true,"mihomo":true,"available_kib":4096,"subscription":"phone-primary"}';;
              'tui-api v1 vpn-status')
                if [ -e "$root/slow-vpn" ]; then wait_for_release vpn; fi
                echo '{"phase":"connected"}';;
              'tui-api v1 proxy-selection')
                IFS= read -r mode < "$root/selection-mode"
                if [ "$mode" = success ]; then
                  echo '{"node":"current-node","mode":"fixed"}'
                  exit 0
                fi
                wait_for_release proxy
                printf '%s\n' failed > "$root/proxy-failed"
                echo 'selection failed' >&2
                exit 23;;
              'tui-api v1 subscriptions')
                active=phone-primary
                if [ -f "$root/active" ]; then IFS= read -r active < "$root/active"; fi
                printf '{"active":"%s","profiles":["phone-primary","phone-backup"]}\n' "$active";;
              'tui-api v1 use-subscription phone-backup')
                echo phone-backup >> "$root/active"
                echo '{"message":"subscription switched"}';;
              *) exit 33;;
            esac
            "#,
        )
    }

    #[test]
    fn phone_shows_current_node_and_subscription_during_a_slow_vpn_read() {
        let backend = slow_dashboard_backend();
        fs::write(backend.0.join("selection-mode"), "success\n").unwrap();
        fs::write(backend.0.join("slow-vpn"), "").unwrap();
        let mut terminal = Terminal::start_at(&backend, 36, 10);
        terminal.wait_visible(&[
            "分流 已启用",
            "节点 固定 current-node",
            "phone-primary",
            "内网 VPN 读取中",
        ]);
        assert!(backend.0.join("vpn-started").exists());
        fs::write(backend.0.join("vpn-release"), "").unwrap();
        terminal.wait_visible(&["内网 VPN 已连接", "current-node", "phone-primary"]);
        terminal.keys(b"q");
        terminal.confirm_restored();
    }

    #[test]
    fn phone_shows_available_fields_and_can_leave_a_slow_dashboard_read() {
        let backend = slow_dashboard_backend();
        let mode = backend.0.join("selection-mode");
        let started = backend.0.join("proxy-started");
        let failed = backend.0.join("proxy-failed");
        let release = backend.0.join("proxy-release");
        fs::write(&mode, "block\n").unwrap();
        let mut terminal = Terminal::start_at(&backend, 36, 10);
        let other_fields = ["分流 已启用", "phone-primary", "内网 VPN 已连接", "V 管理"];
        terminal.wait_visible(&other_fields);
        let _ = terminal.reader_pid(&started);
        fs::write(&release, "").unwrap();
        terminal.wait_visible(&[
            "节点 未知",
            "分流 已启用",
            "phone-primary",
            "内网 VPN 已连接",
        ]);

        fs::write(&mode, "success\n").unwrap();
        terminal.keys(b"r");
        terminal.wait_visible(&["current-node", "固定", "phone-primary"]);
        fs::write(&mode, "block\n").unwrap();
        fs::remove_file(&failed).unwrap();
        terminal.keys(b"r");
        wait_until(|| {
            terminal.read_available();
            failed.exists()
        });
        terminal.wait_visible(&[
            "节点 上次读取 固定 current-node",
            "phone-primary",
            "内网 VPN 已连接",
        ]);

        fs::remove_file(&release).unwrap();
        fs::remove_file(&started).unwrap();
        terminal.keys(b"r");
        let pid = terminal.reader_pid(&started);
        terminal.keys(b"3");
        terminal.wait_visible(&["phone-backup", "phone-primary", "Q 退出"]);
        // SAFETY: signal zero only checks whether the fixture process still exists.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        terminal.keys(b"\x1b[B\r");
        terminal.wait_visible(&["phone-backup", "Enter 确认"]);
        assert!(!backend.0.join("active").exists());
        terminal.keys(b"\r");
        terminal.wait_visible(&["subscription switched"]);
        assert_eq!(
            fs::read_to_string(backend.0.join("active")).unwrap(),
            "phone-backup\n"
        );
        terminal.keys(b"q");
        terminal.confirm_restored();
    }

    #[test]
    fn phone_filters_and_sorts_nodes_without_changing_the_snapshot_index() {
        let backend = BackendFixture::new(
            r#"
            root=${0%/*}
            printf '%s\n' "$*" >> "$root/requests"
            case "$*" in
              'tui-api v1 dashboard')
                echo '{"active":true,"mihomo":true,"available_kib":4096,"subscription":"primary"}';;
              'tui-api v1 vpn-status') echo '{"phase":"connected"}';;
              'tui-api v1 proxy-selection')
                echo '{"node":"TOKYO 1 East","mode":"fixed"}';;
              'tui-api v1 nodes')
                printf '%s\n' '{"snapshot":"order123","nodes":[{"label":"TOKYO 1 West","alive":false,"delay_ms":40},{"label":"Berlin","alive":true,"delay_ms":8},{"label":"TOKYO 1 East","alive":true,"delay_ms":25},{"label":"TOKYO 1 Relay","alive":true,"delay_ms":12}]}';;
              'tui-api v1 select-node order123 3')
                echo "$$" > "$root/writing"
                attempts=0
                while [ ! -e "$root/release" ] && [ "$attempts" -lt 250 ]; do
                  sleep .02
                  attempts=$((attempts + 1))
                done
                [ -e "$root/release" ] || exit 24
                echo '{"message":"已切换到指定节点。"}';;
              *) exit 33;;
            esac
            "#,
        );
        let mut terminal = Terminal::start_at(&backend, 36, 10);
        terminal.wait_visible(&["primary", "TOKYO 1 East"]);
        terminal.keys(b"2l");
        terminal.wait_visible(&["当前节点 固定", "S 排序", "/ 搜索", "Q 退出"]);
        terminal.keys(b"jj");
        terminal.wait_visible(&["当前 TOKYO"]);
        terminal.keys(b"/tokyo 1");
        terminal.wait_visible(&["/ tokyo 1", "Enter 应用"]);
        terminal.keys(b"\r");
        terminal.wait_visible(&["TOKYO 1 West", "N/P 跳页"]);
        let before = request_log(&backend);
        terminal.keys(b"s");
        terminal.wait_visible(&["可用优先"]);
        terminal.keys(b"skk");
        terminal.wait_visible(&["延迟优先", "TOKYO 1 Relay"]);
        assert_eq!(request_log(&backend), before);
        terminal.keys(b"\r");
        terminal.wait_visible(&["切换至节点「TOKYO 1 Relay」", "Enter 确认"]);
        assert!(!backend.0.join("writing").exists());
        terminal.keys(b"\r");
        terminal.wait_visible(&["/ tokyo 1", "TOKYO 1 Relay", "正在应用更改并验证结果"]);
        let _ = terminal.reader_pid(&backend.0.join("writing"));
        fs::write(backend.0.join("release"), "").unwrap();
        terminal.wait_visible(&["/ tokyo 1", "TOKYO 1 Relay", "已切换到指定节点。"]);
        assert!(
            request_log(&backend)
                .lines()
                .any(|line| line == "tui-api v1 select-node order123 3")
        );
        terminal.keys(b"q");
        terminal.confirm_restored();
    }

    #[test]
    fn mobile_restores_node_focus_and_probes_only_the_open_detail() {
        let backend = BackendFixture::new(
            r#"
            root=${0%/*}
            printf '%s\n' "$*" >> "$root/requests"
            case "$*" in
              'tui-api v1 dashboard')
                echo '{"active":true,"mihomo":true,"available_kib":4096,"subscription":"office"}';;
              'tui-api v1 vpn-status') echo '{"phase":"connected"}';;
              'tui-api v1 proxy-selection')
                if [ -f "$root/selected" ]; then
                  echo '{"node":"Tokyo West","mode":"fixed"}'
                else
                  echo '{"node":"Tokyo East","mode":"fixed"}'
                fi;;
              'tui-api v1 nodes')
                echo '{"snapshot":"demo-mini","nodes":[{"label":"Tokyo West","alive":true,"delay_ms":24},{"label":"Berlin-start........................line-2..............................line-3..............................line-4..............................line-5..............................line-6..............................line-7..............................END-LABEL","alive":true,"delay_ms":18},{"label":"Tokyo East","alive":true,"delay_ms":62}]}';;
              'tui-api v1 probe-node demo-mini 2')
                if [ -f "$root/probed" ]; then
                  echo "$$" > "$root/probe-running"
                  sleep 6
                fi
                touch "$root/probed"
                echo '{"delay_ms":17}';;
              'tui-api v1 select-node demo-mini 0')
                touch "$root/selected"
                echo '{"message":"操作完成"}';;
              'tui-api v1 subscriptions')
                if [ -f "$root/sub" ]; then active=home; else active=office; fi
                printf '{"active":"%s","profiles":["office","home"]}\n' "$active";;
              'tui-api v1 use-subscription home')
                touch "$root/sub"
                echo '{"message":"订阅已切换"}';;
              *) exit 34;;
            esac
            "#,
        );
        let mut terminal = Terminal::start_at(&backend, 36, 10);
        terminal.wait_visible(&["office", "Tokyo East"]);
        terminal.keys(b"2l");
        terminal.wait_visible(&["S 排序", "当前节点 固定 Tokyo East"]);
        terminal.keys(b"/Tokyo\r");
        terminal.wait_visible(&["/ Tokyo", "Tokyo West", "Tokyo East"]);
        let before = request_log(&backend);
        terminal.keys(b"j?");
        terminal.wait_visible(&["本页快捷键", "G  定位当前节点", "I  查看选中节点详情"]);
        assert_eq!(request_log(&backend), before);
        terminal.keys(b"\x1b");
        terminal.wait_visible(&["/ Tokyo", "Tokyo East"]);
        terminal.keys(b"1");
        terminal.wait_visible(&["office", "内网 VPN"]);
        terminal.keys(b"2l");
        terminal.wait_visible(&["/ Tokyo", "当前节点 固定 Tokyo East"]);
        terminal.keys(b"i");
        terminal.wait_visible(&["节点详情", "Tokyo East", "62 ms", "T 测速"]);
        assert!(!backend.0.join("probed").exists());
        terminal.keys(b"t");
        terminal.wait_visible(&["测速结果 17 ms", "Tokyo East"]);
        terminal.keys(b"t");
        let pid = terminal.reader_pid(&backend.0.join("probe-running"));
        terminal.keys(b"\x1b");
        terminal.wait_visible(&["/ Tokyo", "Tokyo East", "17 ms"]);
        wait_until(|| {
            // SAFETY: signal zero only checks a known fixture PID.
            unsafe { libc::kill(pid, 0) == -1 }
        });

        terminal.keys(b"/\x7f\x7f\x7f\x7f\x7fBerlin\r");
        terminal.wait_visible(&["/ Berlin", "Berlin"]);
        terminal.keys(b"i");
        terminal.wait_visible(&["Berlin-start", "18 ms"]);
        terminal.keys(b"\x1b[F");
        terminal.wait_visible(&["END-LABEL", "line-5"]);
        terminal.keys(b"k");
        terminal.wait_visible(&["line-4"]);
        terminal.keys(b"\x1b");
        terminal.wait_visible(&["/ Berlin", "Berlin"]);
        terminal.keys(b"g");
        terminal.wait_visible(&["搜索节点", "当前 Tokyo East"]);
        terminal.keys(b"/West\r");
        terminal.wait_visible(&["/ West", "Tokyo West"]);
        terminal.keys(b"\r");
        terminal.wait_visible(&[
            "当前 Tokyo East",
            "→ 切换至节点「Tokyo West」",
            "Enter 确认",
        ]);
        terminal.keys(b"\r");
        terminal.wait_visible(&["实际节点 Tokyo West", "操作完成"]);
        terminal.keys(b"3");
        terminal.wait_visible(&["当前 office", "home"]);
        terminal.keys(b"j\r");
        terminal.wait_visible(&["当前 office", "→ 切换至订阅「home」"]);
        terminal.keys(b"\r");
        terminal.wait_visible(&["实际订阅 home", "订阅已切换"]);
        terminal.keys(b"q");
        terminal.confirm_restored();
    }

    #[test]
    fn phone_manages_subscriptions_without_leaving_the_subscription_page() {
        let backend = BackendFixture::new(
            r#"
            root=${0%/*}
            case "$*" in
              'tui-api v1 dashboard')
                echo '{"active":true,"mihomo":true,"available_kib":4096,"subscription":"office"}';;
              'tui-api v1 subscriptions')
                if [ -f "$root/created" ] && [ ! -f "$root/removed" ]; then
                  echo '{"active":"office","profiles":["office","backup","travel"]}'
                else
                  echo '{"active":"office","profiles":["office","backup"]}'
                fi;;
              'tui-api v1 subscription-details backup')
                echo '{"updated":"2026-12-04 09:10:11 +0900","total":"200 GiB","used":"42 GiB","remaining":"158 GiB","expires":"2027-01-01 00:00:00 +0900","sampled":"2026-12-04 10:00:00 +0900"}';;
              'tui-api v1 add-subscription travel')
                IFS= read -r url
                [ "$url" = 'https://example.invalid/?token=private-subscription' ] || exit 34
                touch "$root/created"
                echo '已保存备用订阅 travel。';;
              'tui-api v1 update-subscription office')
                touch "$root/updated"
                echo '{"message":"office 订阅已更新。"}';;
              'tui-api v1 remove-subscription travel')
                touch "$root/removed"
                echo '{"message":"已删除备用订阅 travel。"}';;
              *) exit 35;;
            esac
            "#,
        );
        let mut terminal = Terminal::start_at(&backend, 36, 10);
        terminal.wait_visible(&["office"]);
        terminal.keys(b"3");
        terminal.wait_visible(&[
            "当前 office",
            "backup",
            "A 添加",
            "D 删除",
            "U 更新当前",
            "I 详情",
        ]);
        terminal.keys(b"d");
        terminal.wait_visible(&["当前订阅不能删除"]);
        terminal.keys(b"ji");
        terminal.wait_visible(&[
            "订阅详情 backup",
            "2026-12-04 09:10:11",
            "流量总量 200 GiB",
            "已用流量 42 GiB",
            "剩余流量 158 GiB",
            "到期时间 2027-01-01",
            "流量统计 2026-12-04 10:00:00",
        ]);
        terminal.keys(b"\x1b");
        terminal.wait_visible(&["backup", "A 添加"]);
        terminal.keys(b"u");
        terminal.wait_visible(&["更新当前订阅？", "office", "Enter 确认"]);
        assert!(!backend.0.join("updated").exists());
        terminal.keys(b"\r");
        terminal.wait_visible(&["office 订阅已更新", "backup", "A 添加"]);
        assert!(backend.0.join("updated").exists());
        terminal.keys(b"a");
        terminal.wait_visible(&["新增备用订阅", "订阅名称"]);
        terminal.keys(b"\x1b");
        terminal.wait_visible(&["backup", "A 添加"]);
        terminal.keys(b"atravel\rhttps://example.invalid/?token=private-subscription\r");
        terminal.wait_visible(&["确认执行此操作", "新增备用订阅"]);
        assert!(!terminal.has_shown("private-subscription"));
        assert!(!backend.0.join("created").exists());
        terminal.keys(b"\r");
        terminal.wait_visible(&["已保存备用订阅 travel", "当前 office", "A 添加"]);
        terminal.keys(b"jd");
        terminal.wait_visible(&["删除备用订阅？", "travel", "Enter 确认"]);
        assert!(!backend.0.join("removed").exists());
        terminal.keys(b"\r");
        terminal.wait_visible(&["已删除备用订阅 travel", "backup", "A 添加"]);
        assert!(backend.0.join("removed").exists());
        terminal.keys(b"q");
        terminal.confirm_restored();
    }

    #[test]
    fn active_subscription_details_rank_devices_and_scroll_on_both_sizes() {
        for (columns, rows) in [(36, 10), (80, 24)] {
            let backend = BackendFixture::new(
                r#"
                root=${0%/*}
                echo "$*" >> "$root/requests"
                case "$*" in
                  'tui-api v1 dashboard')
                    echo '{"active":true,"mihomo":true,"available_kib":4096,"subscription":"office"}';;
                  'tui-api v1 subscriptions')
                    echo '{"active":"office","profiles":["office","backup"]}';;
                  'tui-api v1 subscription-details office')
                    echo '{"updated":"2026-12-04 09:10:11 +0900","total":"200 GiB","used":"42 GiB","remaining":"158 GiB","expires":"2027-01-01 00:00:00 +0900","sampled":null}';;
                  'tui-api v1 device-usage 1')
                    echo '{"days":1,"started":"2026-12-08 10:00:00 +0900","sources":[{"label":"MacBook-Pro","ip":"192.168.1.23","mac":"a1:b2","up":1048576,"down":1073741824}],"missed":{"up":0,"down":2048}}';;
                  'tui-api v1 device-usage 7')
                    echo '{"days":7,"started":"2026-12-08 10:00:00 +0900","sources":[{"label":"MacBook-Pro","ip":"192.168.1.23","mac":"a1:b2","up":0,"down":3221225472},{"label":"iPhone","ip":"192.168.1.24","mac":"c3:d4","up":0,"down":314572800}],"missed":{"up":0,"down":4096}}';;
                  *) exit 35;;
                esac
                "#,
            );
            let mut terminal = Terminal::start_at(&backend, columns, rows);
            terminal.wait_visible(&["office"]);
            terminal.keys(b"3");
            terminal.wait_visible(&["当前 office", "I 详情"]);
            terminal.keys(b"i");
            terminal.wait_visible(&["订阅详情 office", "已用流量 42 GiB", "J/K 滚动"]);
            terminal.keys(b"\x1b[F");
            terminal.wait_visible(&[
                "近 7 天",
                "iPhone c3:d4",
                "300.00 MiB",
                "未采到（含直连）",
                "4.00 KiB",
            ]);
            terminal.keys(b"\x1b[H");
            terminal.wait_visible(&["订阅详情 office"]);
            if rows == 24 {
                terminal.wait_visible(&["按设备（经订阅节点）", "MacBook-Pro a1:b2", "1.00 GiB"]);
            }
            terminal.keys(b"\x1b");
            terminal.wait_visible(&["backup", "I 详情"]);
            terminal.keys(b"q");
            terminal.confirm_restored();
            let requests = fs::read_to_string(backend.0.join("requests")).unwrap();
            assert!(
                requests.contains("tui-api v1 device-usage 1\ntui-api v1 device-usage 7\n"),
                "{requests}"
            );
        }
    }

    fn grouped_backend() -> BackendFixture {
        BackendFixture::new(
            r#"
            root=${0%/*}
            printf '%s %s\n' "$3" "${5:-}" >> "$root/requests"
            describe() {
                case "$1" in
                  0) echo '{"label":"PROXY","kind":"Fallback","current":"Asia","fixed":"node-a","can_select":true,"can_auto":true}';;
                  1)
                    value=JP
                    [ ! -e "$root/selected" ] || value=DIRECT
                    printf '{"label":"Asia","kind":"Selector","current":"%s","fixed":null,"can_select":true,"can_auto":false}' "$value";;
                  2) echo '{"label":"Balance","kind":"LoadBalance","current":null,"fixed":null,"can_select":false,"can_auto":false}';;
                esac
            }
            catalog_json() {
                printf '{"snapshot":"catalog","groups":[%s,%s,%s]}\n' "$(describe 0)" "$(describe 1)" "$(describe 2)"
            }
            members_json() {
                case "$1" in
                  0) printf '{"group":%s,"snapshot":"proxy","members":[{"label":"node-a","group":false},{"label":"Asia","group":true}],"current":1,"fixed":0,"exit":{"hops":["PROXY","Asia","JP"],"state":"resolved"}}\n' "$(describe 0)";;
                  1)
                    cursor=0
                    [ ! -e "$root/selected" ] || cursor=1
                    printf '{"group":%s,"snapshot":"asia","members":[{"label":"JP","group":false,"can_probe":true},{"label":"DIRECT","group":false},{"label":"LONG 亚洲测试线路 0123456789 ABCDEFGHIJKLMNOPQRSTUVWXYZ 0123456789 末尾标记","group":false}],"current":%s,"fixed":null}\n' "$(describe 1)" "$cursor";;
                  2) printf '{"group":%s,"snapshot":"balance","members":[{"label":"node-a","group":false}],"current":null,"fixed":null}\n' "$(describe 2)";;
                esac
            }
            case "$3" in
              dashboard) echo '{"active":true,"mihomo":true,"available_kib":4096,"subscription":"primary"}';;
              vpn-status) echo '{"phase":"disconnected"}';;
              proxy-selection) echo '{"node":"node-a","mode":"auto"}';;
              nodes) echo '{"snapshot":"base","nodes":[{"label":"node-a","alive":true,"delay_ms":45}]}';;
              route-match)
                IFS= read -r target
                [ "$target" = example.com ] || exit 33
                value=JP
                [ ! -e "$root/selected" ] || value=DIRECT
                printf '{"total":1,"omitted":0,"routes":[{"count":1,"rule":"Match","payload":"","chain":["Asia","%s"],"group_ids":["asia-id"]}]}\n' "$value";;
              route-group)
                [ "$4" = asia-id ] || exit 33
                printf '{"catalog":%s,"opened":{"index":1,"members":%s},"error":null}\n' "$(catalog_json)" "$(members_json 1)";;
              node-groups) catalog_json;;
              group-members)
                [ "$4" = catalog ] || exit 32
                if [ -f "$root/readback-offline" ]; then
                  touch "$root/readback-failed"
                  echo 'Mihomo 控制 API 请求失败。' >&2
                  exit 32
                fi
                members_json "$5";;
              group-workspace)
                index="${5:-0}"
                printf '{"catalog":%s,"opened":{"index":%s,"members":%s},"error":null}\n'                     "$(catalog_json)" "$index" "$(members_json "$index")";;
              probe-group-member)
                [ "$4 $5 $6 $7" = "catalog 1 asia 0" ] || exit 37
                echo '{"delay_ms":37,"measured_at":"2026-12-04 15:12:34"}';;
              select-group-member)
                [ "$4 $5 $6 $7" = "catalog 1 asia 1" ] || exit 33
                touch "$root/selected"
                if [ -f "$root/lost-readback" ]; then
                  echo '请求已提交，暂时无法确认实际选择。' >&2
                  exit 5
                fi
                echo '{"message":"已切换组内成员。"}';;
              auto-group)
                [ "$4 $5 $6" = "catalog 0 proxy" ] || exit 34
                touch "$root/auto"
                echo '{"message":"已恢复分组自动选择。"}';;
              *) exit 35;;
            esac
            "#,
        )
    }

    #[test]
    fn route_result_can_open_its_group_return_and_compare_the_new_exit() {
        for (columns, rows) in [(36, 10), (80, 24)] {
            let backend = grouped_backend();
            let requests = backend.0.join("requests");
            let mut terminal = Terminal::start_at(&backend, columns, rows);
            terminal.wait_visible(&["primary"]);
            terminal.keys(b"4");
            terminal.wait_visible(&["分流命中查询"]);
            terminal.keys(b"h");
            terminal.wait_visible(&["本次会话还没有查询记录"]);
            terminal.keys(b"\x1b");
            terminal.wait_visible(&["运行网络诊断", "H 查询历史"]);
            terminal.keys(b"\r");
            terminal.wait_visible(&["域名、IPv4 或 IPv6"]);
            terminal.keys(b"example.com\r");
            terminal.wait_visible(&["Asia → JP", "G 定位组"]);
            terminal.keys(b"h");
            terminal.wait_visible(&["最近分流查询", "example.com"]);
            assert_eq!(
                fs::read_to_string(&requests)
                    .unwrap()
                    .matches("route-match ")
                    .count(),
                1
            );
            terminal.keys(b"\x1b");
            terminal.wait_visible(&["Asia → JP", "G 定位组"]);
            terminal.keys(b"g");
            terminal.wait_visible(&["分组 Asia", "Esc 回查询", "DIRECT"]);
            terminal.keys(b"j\r");
            terminal.wait_visible(&["切换组内成员？", "DIRECT"]);
            terminal.keys(b"\r");
            terminal.wait_visible(&["当前生效 DIRECT", "Esc 回查询"]);
            terminal.keys(b"\x1b");
            terminal.wait_visible(&["Asia → JP", "G 定位组"]);
            assert_eq!(
                fs::read_to_string(&requests)
                    .unwrap()
                    .matches("route-match ")
                    .count(),
                1
            );
            terminal.keys(b"r");
            terminal.wait_visible(&["Asia → DIRECT", "出口变化 · 上次 JP"]);
            terminal.keys(b"h");
            terminal.wait_visible(&["最近分流查询", "example.com"]);
            terminal.keys(b"\r");
            terminal.wait_visible(&["Asia → DIRECT", "G 定位组"]);
            assert_eq!(
                fs::read_to_string(&requests)
                    .unwrap()
                    .matches("route-match ")
                    .count(),
                3
            );
            terminal.keys(b"q");
            terminal.confirm_restored();
        }
    }

    #[test]
    fn phone_browses_and_switches_members_inside_the_selected_group() {
        let backend = grouped_backend();
        let mut terminal = Terminal::start_at(&backend, 36, 10);
        terminal.wait_visible(&["primary", "node-a"]);
        terminal.keys(b"2");
        let requests = backend.0.join("requests");
        terminal.wait_visible(&[
            "代理分组",
            "PROXY",
            "当前 Asia",
            "Asia",
            "当前 JP",
            "按策略分配",
        ]);
        terminal.keys(b"j\r");
        terminal.wait_visible(&[
            "分组 Asia",
            "手动选择",
            "当前生效 JP",
            "DIRECT",
            "Enter 切换",
        ]);
        let trace = fs::read_to_string(&requests).unwrap();
        terminal.keys(b"/long\r");
        terminal.wait_visible(&["/ long", "LONG", "Enter 切换"]);
        terminal.keys(b"i");
        terminal.wait_visible(&["成员完整名称", "末尾", "标记"]);
        terminal.keys(b"\x1b");
        terminal.wait_visible(&["/ long", "LONG", "Enter 切换"]);
        terminal.keys(b"g");
        terminal.wait_visible(&["当前生效 JP", "✓ JP", "DIRECT"]);
        assert_eq!(fs::read_to_string(&requests).unwrap(), trace);
        terminal.keys(b"t");
        terminal.wait_visible(&["37 ms", "15:12:34"]);
        terminal.keys(b"i");
        terminal.wait_visible(&["上次测速 37 ms", "2026-12-04 15:12:34"]);
        terminal.keys(b"\x1b");
        terminal.wait_visible(&["37 ms", "Enter 切换"]);
        terminal.keys(b"/direct\r");
        terminal.wait_visible(&["/ direct", "DIRECT", "Enter 切换"]);
        terminal.keys(b"\r");
        terminal.wait_visible(&["切换组内成员？", "分组 Asia", "成员 DIRECT", "Enter 确认"]);
        assert!(!backend.0.join("selected").exists());
        terminal.keys(b"\x1b");
        terminal.wait_visible(&["当前生效 JP", "Enter 切换"]);
        terminal.keys(b"\r");
        terminal.wait_visible(&["切换组内成员？", "成员 DIRECT"]);
        terminal.keys(b"\r");
        terminal.wait_visible(&["当前生效 DIRECT", "已切换组内成员", "Enter 切换"]);
        assert!(backend.0.join("selected").exists());
        let before = fs::read_to_string(&requests).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(fs::read_to_string(&requests).unwrap(), before);
        terminal.keys(b"r");
        // The screen already shows the result, so wait for the refresh read itself;
        // the next key would otherwise cancel it before the backend records it.
        wait_until(|| {
            fs::read_to_string(&requests)
                .unwrap()
                .matches("group-members 1")
                .count()
                > before.matches("group-members 1").count()
        });
        terminal.wait_visible(&["当前生效 DIRECT", "Enter 切换"]);
        terminal.keys(b"b");
        terminal.wait_visible(&["代理分组", "当前 DIRECT"]);
        terminal.keys(b"k\r");
        terminal.wait_visible(&["分组 PROXY", "已固定 node-a", "子分组"]);
        terminal.keys(b"\x1b[H");
        terminal.wait_visible(&["恢复自动选择", "出口 PROXY"]);
        terminal.keys(b"\r");
        terminal.wait_visible(&["恢复分组自动选择？", "分组 PROXY"]);
        assert!(!backend.0.join("auto").exists());
        terminal.keys(b"\r");
        terminal.wait_visible(&["已恢复分组自动选择", "Enter 切换"]);
        assert!(backend.0.join("auto").exists());
        terminal.keys(b"b");
        terminal.wait_visible(&["代理分组"]);
        terminal.keys(b"jj\r");
        terminal.wait_visible(&["分组 Balance", "负载均衡", "按策略分配", "J/K 浏览"]);
        terminal.keys(b"\r");
        assert!(!terminal.has_shown("切换组内成员？\n分组 Balance"));
        terminal.keys(b"q");
        terminal.confirm_restored();
        let trace = fs::read_to_string(requests).unwrap();
        assert!(trace.matches("group-members 1").count() >= 3, "{trace}");
        assert_eq!(trace.matches("select-group-member ").count(), 1, "{trace}");
    }

    #[test]
    fn a_lost_readback_waits_for_refresh_and_cannot_repeat_the_write() {
        let backend = grouped_backend();
        fs::write(backend.0.join("lost-readback"), "").unwrap();
        let marker = backend.0.join("readback-offline");
        let request_file = backend.0.join("requests");
        let mut terminal = Terminal::start_at(&backend, 36, 10);
        terminal.wait_visible(&["primary", "node-a"]);
        terminal.keys(b"2");
        terminal.wait_visible(&["代理分组", "Asia"]);
        terminal.keys(b"j\r");
        terminal.wait_visible(&["分组 Asia", "当前生效 JP", "Enter 切换"]);
        terminal.keys(b"j\r");
        terminal.wait_visible(&["成员 DIRECT", "Enter 确认"]);
        terminal.keys(b"\r");
        terminal.wait_visible(&["待确认", "按 R 重读当前选择", "上次生效 JP"]);
        let before = fs::read_to_string(&request_file).unwrap();
        assert!(backend.0.join("selected").exists());
        assert_eq!(before.matches("select-group-member ").count(), 1);
        terminal.keys(b"\r");
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(fs::read_to_string(&request_file).unwrap(), before);

        fs::write(&marker, "").unwrap();
        terminal.keys(b"r");
        wait_until(|| backend.0.join("readback-failed").exists());
        terminal.wait_visible(&["待确认", "上次生效 JP"]);
        fs::remove_file(marker).unwrap();
        terminal.keys(b"r");
        terminal.wait_visible(&["已确认选择", "当前生效 DIRECT", "Enter 切换"]);
        assert_eq!(
            fs::read_to_string(request_file)
                .unwrap()
                .matches("select-group-member ")
                .count(),
            1
        );
        terminal.keys(b"q");
        terminal.confirm_restored();
    }

    #[test]
    fn desktop_shows_both_panes_and_remembers_the_open_group() {
        let backend = grouped_backend();
        let mut terminal = Terminal::start_at(&backend, 80, 24);
        terminal.wait_visible(&["primary"]);
        terminal.keys(b"2");
        terminal.wait_visible(&[
            "代理分组",
            "分组 PROXY",
            "当前生效 Asia",
            "已固定 node-a",
            "PROXY → Asia → JP",
            "Enter 打开",
        ]);
        let log = backend.0.join("requests");
        let previous = fs::read_to_string(&log).unwrap();
        assert_eq!(
            previous.matches("group-workspace ").count(),
            1,
            "{previous}"
        );
        assert!(!previous.contains("node-groups"), "{previous}");
        assert!(!previous.contains("group-members"), "{previous}");

        terminal.keys(b"j\r");
        terminal.wait_visible(&[
            "代理分组",
            "Balance",
            "分组 Asia",
            "手动选择",
            "当前生效 JP",
        ]);
        terminal.keys(b"1");
        terminal.wait_visible(&["primary", "V 管理"]);
        terminal.keys(b"2");
        terminal.wait_visible(&["代理分组", "分组 Asia", "当前生效 JP", "Enter 打开"]);
        terminal.keys(b"\r");
        terminal.wait_visible(&["← 分组", "Enter 切换"]);
        terminal.keys(b"\x1b[D");
        terminal.wait_visible(&["代理分组", "Enter 打开"]);
        let trace = fs::read_to_string(log).unwrap();
        assert_eq!(trace.matches("group-members 1").count(), 1, "{trace}");
        assert_eq!(trace.matches("group-workspace 1").count(), 1, "{trace}");
        assert!(!trace.contains("select-group-member"), "{trace}");
        terminal.keys(b"q");
        terminal.confirm_restored();
    }

    #[test]
    fn complete_node_and_subscription_actions_through_the_terminal() {
        let backend = sample_backend();
        let mut terminal = Terminal::start(&backend);
        terminal.wait_visible(&["primary", "node-a"]);
        assert_ne!(flags(&terminal.slave), terminal.starting_flags);
        terminal.keys(b"r");
        wait_until(|| {
            request_log(&backend)
                .lines()
                .filter(|line| *line == "dashboard")
                .count()
                == 2
        });

        terminal.keys(b"\tl");
        terminal.wait_visible(&["恢复自动选节点", "node-a"]);
        terminal.keys(b"\x1b[B\r");
        terminal.wait_visible(&["Enter 确认", "node-a"]);
        assert!(!backend.0.join("actions").exists());
        terminal.keys(b"\r");
        terminal.wait_for("selected-node");
        assert_eq!(
            fs::read_to_string(backend.0.join("actions")).unwrap(),
            "selected-node\n"
        );

        terminal.keys(b"\t");
        terminal.wait_for("backup");
        terminal.keys(b"\x1b[B\r");
        terminal.wait_visible(&["Enter 确认", "backup"]);
        terminal.keys(b"\r");
        terminal.wait_visible(&["rolled back", "已回退", "backup"]);

        terminal.keys(b"q");
        terminal.confirm_restored();
    }

    #[test]
    fn terminate_while_idle_restores_raw_mode_and_alternate_screen() {
        let backend = sample_backend();
        let mut terminal = Terminal::start(&backend);
        terminal.wait_visible(&["primary", "node-a"]);
        let before = request_log(&backend);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(request_log(&backend), before);
        let id = i32::try_from(terminal.process.id()).unwrap();
        // SAFETY: this PID belongs to the child just spawned and SIGTERM is a valid signal.
        assert_eq!(unsafe { libc::kill(id, libc::SIGTERM) }, 0);
        terminal.confirm_restored();
        assert!(
            terminal.has_shown("\x1b[?2004l"),
            "bracketed paste was left enabled"
        );
    }

    #[test]
    fn backend_thread_panic_restores_the_terminal_before_explaining_the_exit() {
        let backend = sample_backend();
        let mut command = Command::new(env!("CARGO_BIN_EXE_wrt-proxy"));
        command
            .arg(backend.0.join("backend"))
            .env("WRT_PROXY_TEST_PANIC", "1");
        let mut terminal = Terminal::start_command(command);

        let status = terminal.wait_restored();

        assert_eq!(status.code(), Some(101), "{status}");
        let left = terminal.last_shown("\x1b[?1049l").unwrap();
        let notice = terminal.last_shown("面板遇到内部错误，已退出。").unwrap();
        let reason = terminal.last_shown("测试触发的后台线程 panic").unwrap();
        assert!(
            left < notice && notice < reason,
            "panic report drawn before restore"
        );
        assert!(terminal.last_shown("\x1b[?25h") > terminal.last_shown("\x1b[?25l"));
        assert!(
            terminal.has_shown("\x1b[?2004l"),
            "bracketed paste was left enabled"
        );
    }

    #[test]
    fn resizing_and_control_c_wake_an_idle_terminal() {
        let backend = sample_backend();
        let mut terminal = Terminal::start(&backend);
        terminal.wait_visible(&["primary", "node-a"]);
        terminal.resize(28, 6);
        terminal.wait_for("请放大终端");
        terminal.resize(80, 24);
        terminal.wait_visible(&["primary", "node-a"]);
        terminal.keys(b"\x03");
        terminal.confirm_restored();
    }

    #[test]
    fn action_menu_reuses_cli_and_keeps_pasted_subscription_credentials_hidden() {
        let backend = BackendFixture::new(
            r#"
            case "$*" in
              'tui-api v1 dashboard')
                echo '{"active":true,"mihomo":true,"available_kib":4096,"subscription":"primary"}';;
              start)
                echo started >> "${0%/*}/actions"
                printf '%s\n' 'cli-started';;
              'tui-api v1 add-subscription backup')
                IFS= read -r url
                test "$url" = 'https://example.invalid/?token=private-marker12345' || exit 7
                echo added >> "${0%/*}/actions"
                printf '%s\n' 'backend-added';;
              'subscription url')
                echo revealed >> "${0%/*}/actions"
                printf '%s\n' 'https://example.invalid/?token=private-marker';;
              *) exit 33;;
            esac
        "#,
        );
        let mut terminal = Terminal::start(&backend);
        let actions = backend.0.join("actions");
        terminal.wait_for("primary");
        terminal.keys(b"\x1b[Z");
        terminal.wait_for("查看状态");
        terminal.keys(b"\x1b[B\r");
        terminal.wait_for("确认执行此操作");
        assert!(!actions.exists(), "start occurred before confirmation");
        terminal.keys(b"\r");
        terminal.wait_for("cli-started");
        terminal.keys(b"r\x1b");
        terminal.wait_for("查看状态");
        assert_eq!(fs::read_to_string(&actions).unwrap(), "started\n");

        // The endpoint selector is the eleventh row. Home resets the menu to the first row.
        terminal.keys(b"\x1b[H\x1b[6~\r");
        terminal.wait_for("订阅名称");
        terminal.keys(b"backup\r");
        terminal.wait_for("输入隐藏");
        terminal.keys(b"\x1b[20");
        terminal.keys(b"0~https://example.invalid/?token=oversized-marker");
        terminal.keys(&[b'x'; 32 * 1024]);
        terminal.keys(b"\r\rq\x03\x1b[20\x1b[201");
        terminal.keys(b"~");
        terminal.wait_for("内容超过 4096 字节");
        assert_eq!(fs::read_to_string(&actions).unwrap(), "started\n");
        assert!(!terminal.has_shown("oversized-marker"));

        terminal.keys(b"\x1b[200~https://example.invalid/?token=private-marker\x1b[201~12345");
        terminal.wait_for("••••••••");
        assert!(!terminal.has_shown("private-marker"));
        terminal.keys(b"\r");
        terminal.wait_for("确认执行此操作");
        assert_eq!(fs::read_to_string(&actions).unwrap(), "started\n");
        terminal.keys(b"\r");
        terminal.wait_for("backend-added");
        assert!(!terminal.has_shown("private-marker"));

        terminal.keys(b"\x1b");
        terminal.wait_for("新增备用订阅");
        terminal.keys(b"\x1b[A\r");
        terminal.wait_for("确认执行此操作");
        assert_eq!(fs::read_to_string(&actions).unwrap(), "started\nadded\n");
        terminal.keys(b"\r");
        terminal.wait_for("private-marker");
        terminal.keys(b"q");
        terminal.confirm_restored();
        assert_eq!(
            fs::read_to_string(&actions).unwrap(),
            "started\nadded\nrevealed\n"
        );
    }

    #[test]
    fn wecom_doctor_runs_from_more_only_on_open_and_refresh() {
        let backend = BackendFixture::new(
            r#"
            case "$*" in
              'tui-api v1 dashboard')
                echo '{"active":true,"mihomo":true,"available_kib":4096,"subscription":"primary"}';;
              'wecom doctor')
                echo doctor >> "${0%/*}/actions"
                printf '%s\n' '智能机器人：在线' 'Webhook 最近成功：暂无记录';;
              *) exit 33;;
            esac
        "#,
        );
        let actions = backend.0.join("actions");
        let mut terminal = Terminal::start(&backend);
        terminal.wait_for("primary");
        terminal.keys(b"5");
        terminal.wait_for("查看状态");
        terminal.keys(b"\x1b[F\x1b[A\x1b[A");
        terminal.wait_for("企微自检");
        assert!(!actions.exists());
        terminal.keys(b"\r");
        terminal.wait_for("智能机器人：在线");
        assert_eq!(fs::read_to_string(&actions).unwrap(), "doctor\n");
        terminal.keys(b"r");
        wait_until(|| fs::read_to_string(&actions).unwrap() == "doctor\ndoctor\n");
        terminal.wait_for("Webhook 最近成功：暂无记录");
        terminal.keys(b"q");
        terminal.confirm_restored();
    }

    #[test]
    fn quit_during_a_slow_read_reaps_the_backend_and_restores_the_terminal() {
        let backend = BackendFixture::new(
            r#"
            case "$*" in
              'tui-api v1 dashboard')
                echo '{"active":true,"mihomo":true,"available_kib":4096,"subscription":"primary"}';;
              status)
                echo "$$" > "${0%/*}/running"
                sleep 30;;
              *) exit 33;;
            esac
        "#,
        );
        let mut terminal = Terminal::start(&backend);
        terminal.wait_for("primary");
        terminal.keys(b"\x1b[Z");
        terminal.wait_for("查看状态");
        terminal.keys(b"\r");
        terminal.wait_for("取消查询并退出");
        let pid = terminal.reader_pid(&backend.0.join("running"));
        terminal.keys(b"q");
        terminal.confirm_restored();
        // SAFETY: zero only checks whether the PID just read from the fixture still exists.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }
}
