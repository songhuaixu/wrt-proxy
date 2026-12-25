use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Seek};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use signal_hook::{SigId, consts::signal, flag, low_level};

use crate::core::router::{Lock, TempFile};

const PRIORITY: &str = "10090";
const MARK: &str = "0x40000000/0x40000000";
const TABLE: &str = "19651";
const DNS_SERVER: &str = "dhcp.@dnsmasq[0].server";
const DNS_NORESOLV: &str = "dhcp.@dnsmasq[0].noresolv";
const DNS_OWNED: &str = "127.0.0.1#1054";
/// A copy of /etc/config/dhcp from before start, in flash: the tmpfs copy is gone after a
/// reboot, while `uci commit` kept dnsmasq pointed at Mihomo.
const DURABLE_DNS: &str = "etc/wrt-proxy-dns.before";
const STATE_ERROR: &str = "无法写入分流运行状态。";
const DNS_ERROR: &str = "无法更新 DNS 上游。";
const NETWORK_ERROR: &str = "无法应用 IPv4 分流规则。";
const CLEANUP_ERROR: &str = "透明分流规则尚未清理，请重试停止操作。";

const INVALID_COMMAND: &str = "无效的网络核心命令。";

pub(in crate::core) enum Operation {
    Check,
    RenderCheck,
    Start,
    Stop,
}

/// Parses the arguments after the router root.
pub(in crate::core) fn parse(args: &[OsString]) -> Result<Operation, &'static str> {
    let [operation] = args else {
        return Err(INVALID_COMMAND);
    };
    match operation.to_str() {
        Some("check") => Ok(Operation::Check),
        Some("render-check") => Ok(Operation::RenderCheck),
        Some("start") => Ok(Operation::Start),
        Some("stop") => Ok(Operation::Stop),
        _ => Err(INVALID_COMMAND),
    }
}

pub(in crate::core) fn run(args: &[OsString]) -> Result<(), String> {
    let [_, root, rest @ ..] = args else {
        return Err(INVALID_COMMAND.into());
    };
    let root = Path::new(root);
    if !root.is_absolute() {
        return Err("请指定绝对路由器根目录。".into());
    }
    let start = match parse(rest)? {
        Operation::Check => {
            checked_network()?;
            return Ok(());
        }
        Operation::RenderCheck => return render_check(root),
        Operation::Start => true,
        Operation::Stop => false,
    };
    let _lock = Lock::exclusive(&root.join("var/run/wrt-proxy-lifecycle.lock"), false)
        .map_err(|_| "无法锁定分流操作。")?;
    let lifecycle = Lifecycle {
        root,
        state: root.join("var/run/wrt-proxy"),
    };
    if start {
        lifecycle.start()
    } else {
        lifecycle.stop()
    }
}

struct Lifecycle<'a> {
    root: &'a Path,
    state: PathBuf,
}

impl Lifecycle<'_> {
    fn start(&self) -> Result<(), String> {
        if let Err(error) = crate::core::setup::refresh_service(self.root) {
            eprintln!("{error}");
        }
        if let Err(error) = crate::core::setup::refresh_boot_script(self.root) {
            eprintln!("{error}");
        }
        if let Err(error) = crate::core::services::keep_autostart_off(self.root) {
            eprintln!("{error}");
        }
        let (lan_dev, wan_dev, lan_ip) = checked_network()?;
        if self.state.join("active").is_file() {
            println!("分流已启用。");
            return Ok(());
        }
        if self.state.join("owned").is_file() {
            return Err("上一次分流操作尚未清理，请先运行 wrt-proxy stop。".into());
        }
        if !text(&mut command("uci", &["changes", "dhcp"]))
            .map_err(|_| DNS_ERROR)?
            .is_empty()
        {
            return Err("DHCP 存在未提交设置，请先处理。".into());
        }
        if quietly(&mut command("nft", &["list", "table", "inet", "wrt_proxy"]))
            .map_err(|_| NETWORK_ERROR)?
        {
            return Err("同名 nft 表已存在，未覆盖。".into());
        }
        let rules = text(&mut command("ip", &["-4", "rule", "show"])).map_err(|_| NETWORK_ERROR)?;
        if rules.lines().any(|rule| rule.starts_with("10090:")) {
            return Err("策略路由优先级已被占用，未覆盖。".into());
        }
        let route_table = capture(&mut route("show")).map_err(|_| NETWORK_ERROR)?;
        if route_table.status.success() && !route_table.stdout.is_empty() {
            return Err("策略路由表已被占用，未覆盖。".into());
        }

        let signals = Signals::new()?;
        let config = self.root.join("etc/mihomo");
        let backup = self.state.join("before");
        let rules = self.state.join("rules.nft");
        let runtime = self.state.join("config.json");
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.state)
            .map_err(|_| STATE_ERROR)?;
        let mut rules_draft = TempFile::new(&self.state, ".rules").map_err(|_| STATE_ERROR)?;
        super::render_rules(
            config.join("china4.nft").as_os_str(),
            &lan_dev,
            &wan_dev,
            rules_draft.file(),
        )?;
        require(
            command("nft", &["-c", "-f"]).arg(rules_draft.path()),
            "nftables 规则检查失败。",
        )?;
        let mut runtime_draft = TempFile::new(&self.state, ".config").map_err(|_| STATE_ERROR)?;
        super::render_runtime(
            config.join("config.json").as_os_str(),
            OsStr::new(&lan_ip.to_string()),
            runtime_draft.file(),
        )?;
        signals.check()?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&backup)
            .map_err(|_| STATE_ERROR)?;
        fs::copy(self.dns_before(), backup.join("dhcp")).map_err(|_| STATE_ERROR)?;
        private_file(&self.state.join("owned")).map_err(|_| STATE_ERROR)?;

        let mut applied = Applied::default();
        let result = fs::rename(rules_draft.path(), &rules)
            .and_then(|()| fs::rename(runtime_draft.path(), &runtime))
            .and_then(|()| self.save_durable_dns(&backup.join("dhcp")))
            .map_err(|_| STATE_ERROR.into())
            .and_then(|()| self.apply(&rules, &signals, &mut applied));
        if let Err(error) = result {
            if self.cleanup(applied).is_err() {
                return Err(format!(
                    "{error}\n部分设置未恢复，请运行 wrt-proxy stop 重试。"
                ));
            }
            return Err(error);
        }
        println!("IPv4 LAN 分流已启用；国内地址直连、其他地址走代理。");
        Ok(())
    }

    fn apply(&self, rules: &Path, signals: &Signals, applied: &mut Applied) -> Result<(), String> {
        applied.service = true;
        require(
            self.service("mihomo-lite").arg("restart"),
            "无法启动 Mihomo。",
        )?;
        for attempt in 0..30 {
            signals.check()?;
            if proxy_listening() {
                break;
            }
            if attempt == 29 {
                return Err("代理没有就绪，已撤销本次启动。".into());
            }
            thread::sleep(Duration::from_secs(1));
        }
        let routing = crate::core::routing::enabled(self.root)
            .then(|| {
                crate::core::nodes::Controller::from_config(
                    &self.root.join("etc/mihomo/config.json"),
                )
            })
            .transpose()?;
        if !proxy_reaches_internet(signals, routing.as_ref())? {
            return Err("代理连通性检查失败，已撤销本次启动。".into());
        }
        signals.check()?;
        applied.route = true;
        require(&mut route("add"), NETWORK_ERROR)?;
        signals.check()?;
        applied.rule = true;
        require(&mut rule("add"), NETWORK_ERROR)?;
        signals.check()?;
        applied.nft = true;
        require(command("nft", &["-f"]).arg(rules), NETWORK_ERROR)?;
        signals.check()?;
        applied.dns = DnsChanges::Pending;
        let _ = quietly(&mut command("uci", &["-q", "delete", DNS_SERVER]));
        require(
            &mut command("uci", &["add_list", &format!("{DNS_SERVER}={DNS_OWNED}")]),
            DNS_ERROR,
        )?;
        require(
            &mut command("uci", &["set", &format!("{DNS_NORESOLV}=1")]),
            DNS_ERROR,
        )?;
        applied.dns = DnsChanges::CommitStarted;
        require(&mut command("uci", &["commit", "dhcp"]), DNS_ERROR)?;
        require(self.service("dnsmasq").arg("restart"), DNS_ERROR)?;
        signals.check()?;
        private_file(&self.state.join("active")).map_err(|_| STATE_ERROR)?;
        Ok(())
    }

    fn stop(&self) -> Result<(), String> {
        let _signals = Signals::new()?;
        if self.state.join("owned").is_file() {
            self.cleanup(Applied {
                service: true,
                nft: true,
                rule: true,
                route: true,
                dns: DnsChanges::CommitStarted,
            })?;
        } else {
            self.restore_durable_dns()?;
            require(self.service("mihomo-lite").arg("stop"), "无法停止 Mihomo。")?;
            // An older build could leave this runtime file after a failed preflight.
            remove_state_file(&self.state.join("config.json"))
                .map_err(|_| "无法清理分流运行配置。")?;
        }
        println!("本工具的分流已停止；LAN/WAN、网口和 DHCP 发地址开关未修改。");
        Ok(())
    }

    fn cleanup(&self, applied: Applied) -> Result<(), String> {
        remove_state_file(&self.state.join("active"))
            .map_err(|_| "无法更新分流状态，请重试停止操作。")?;
        if applied.nft {
            remove_network_entry(
                &mut command("nft", &["delete", "table", "inet", "wrt_proxy"]),
                || {
                    text(&mut command("nft", &["list", "tables"])).is_ok_and(|tables| {
                        !tables
                            .lines()
                            .any(|line| line.trim() == "table inet wrt_proxy")
                    })
                },
            )?;
        }
        if applied.rule {
            remove_network_entry(&mut rule("del"), || {
                text(&mut command("ip", &["-4", "rule", "show"])).is_ok_and(|rules| {
                    !rules
                        .lines()
                        .any(|line| line.trim_start().starts_with("10090:"))
                })
            })?;
        }
        if applied.route {
            remove_network_entry(&mut route("del"), route_table_empty)?;
        }
        let dns = match applied.dns {
            DnsChanges::None => Ok(()),
            DnsChanges::Pending => {
                revert_dns_edits();
                Ok(())
            }
            DnsChanges::CommitStarted => self.restore_dns(&self.state),
        };
        dns?;
        self.forget_durable_dns()?;
        if applied.service {
            require(self.service("mihomo-lite").arg("stop"), "无法停止 Mihomo。")?;
        }
        fs::remove_dir_all(&self.state).map_err(|_| "无法清理分流运行状态。".into())
    }

    /// Restores the DNS upstream from the backup in `dir`/before, unless someone else has
    /// changed it since.
    fn restore_dns(&self, dir: &Path) -> Result<(), String> {
        let reload = dir.join("dns-reload");
        if reload.is_file() {
            return self.reload_dns(&reload);
        }
        let backup = dir.join("before");
        if !backup.join("dhcp").is_file() {
            return Ok(());
        }
        if !dns_points_at_mihomo() {
            eprintln!("DNS 上游已被其他操作改动，保留其设置。");
            return Ok(());
        }
        let read_backup = |key| {
            text(
                command("uci", &["-c"])
                    .arg(&backup)
                    .args(["-q", "get", key]),
            )
            .unwrap_or_default()
        };
        let (servers, noresolv) =
            original_upstream(&read_backup(DNS_SERVER), &read_backup(DNS_NORESOLV));
        if let Err(error) = restore_dns_edits(&servers, &noresolv, &reload) {
            revert_dns_edits();
            let _ = fs::remove_file(&reload);
            return Err(error);
        }
        self.reload_dns(&reload)
    }

    /// After a reboot no tmpfs state is left, only the durable backup. It is staged outside
    /// the state directory, so a retry after a failed dnsmasq restart never meets a later
    /// start's state.
    fn restore_durable_dns(&self) -> Result<(), String> {
        let durable = self.root.join(DURABLE_DNS);
        if !durable.is_file() {
            return Ok(());
        }
        let recovery = self.root.join("var/run/wrt-proxy-recovery");
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(recovery.join("before"))
            .map_err(|_| STATE_ERROR)?;
        fs::copy(&durable, recovery.join("before/dhcp")).map_err(|_| STATE_ERROR)?;
        self.restore_dns(&recovery)?;
        self.forget_durable_dns()?;
        fs::remove_dir_all(&recovery).map_err(|_| STATE_ERROR.into())
    }

    /// Where start backs up the DNS upstream from. After a power cut flash still points
    /// dnsmasq at Mihomo and only the durable backup holds the upstream from before.
    fn dns_before(&self) -> PathBuf {
        let durable = self.root.join(DURABLE_DNS);
        if durable.is_file() && dns_points_at_mihomo() {
            durable
        } else {
            self.root.join("etc/config/dhcp")
        }
    }

    fn save_durable_dns(&self, backup: &Path) -> io::Result<()> {
        let destination = self.root.join(DURABLE_DNS);
        let mut draft = TempFile::new(
            destination.parent().ok_or(io::ErrorKind::InvalidInput)?,
            ".wrt-proxy-dns",
        )?;
        io::copy(&mut File::open(backup)?, draft.file())?;
        draft.file().sync_all()?;
        fs::rename(draft.path(), destination)
    }

    /// Drops the durable backup once dnsmasq no longer forwards to Mihomo: restored, or
    /// changed by someone else. While it still does, the backup is the only way back.
    fn forget_durable_dns(&self) -> Result<(), String> {
        if dns_points_at_mihomo() {
            return Ok(());
        }
        remove_state_file(&self.root.join(DURABLE_DNS)).map_err(|_| DNS_ERROR.into())
    }

    fn reload_dns(&self, pending: &Path) -> Result<(), String> {
        require(self.service("dnsmasq").arg("restart"), DNS_ERROR)?;
        fs::remove_file(pending).map_err(|_| DNS_ERROR.into())
    }

    fn service(&self, name: &str) -> Command {
        Command::new(self.root.join("etc/init.d").join(name))
    }
}

fn checked_network() -> Result<(String, String, std::net::Ipv4Addr), String> {
    let lan = interface("network.interface.lan");
    let wan = interface("network.interface.wan");
    let (lan_dev, wan_dev, lan_ip, wan_ip) = super::verified_network(
        OsStr::new(&lan.0),
        OsStr::new(&wan.0),
        OsStr::new(&lan.1),
        OsStr::new(&lan.2),
        OsStr::new(&wan.1),
        OsStr::new(&wan.2),
    )?;
    println!("独立网段检查通过：LAN={lan_dev}/{lan_ip} WAN={wan_dev}/{wan_ip}");
    Ok((lan.0, wan.0, lan_ip))
}

fn render_check(root: &Path) -> Result<(), String> {
    let error = "nftables 规则检查失败。";
    let mut rules = TempFile::new(&root.join("tmp"), "wrt-proxy-nft").map_err(|_| error)?;
    super::render_rules(
        root.join("etc/mihomo/china4.nft").as_os_str(),
        "br-lan",
        "eth0",
        rules.file(),
    )?;
    rules.file().rewind().map_err(|_| error)?;
    let input = rules.file().try_clone().map_err(|_| error)?;
    if command("nft", &["-c", "-f", "-"])
        .stdin(input)
        .status()
        .is_ok_and(|status| status.success())
    {
        Ok(())
    } else {
        Err(error.into())
    }
}

fn restore_dns_edits(servers: &str, noresolv: &str, reload: &Path) -> Result<(), String> {
    let _ = quietly(&mut command("uci", &["-q", "delete", DNS_SERVER]));
    for value in servers.split_ascii_whitespace() {
        require(
            &mut command("uci", &["add_list", &format!("{DNS_SERVER}={value}")]),
            DNS_ERROR,
        )?;
    }
    if noresolv.is_empty() {
        let _ = quietly(&mut command("uci", &["-q", "delete", DNS_NORESOLV]));
    } else {
        require(
            &mut command("uci", &["set", &format!("{DNS_NORESOLV}={noresolv}")]),
            DNS_ERROR,
        )?;
    }
    private_file(reload).map_err(|_| STATE_ERROR)?;
    require(&mut command("uci", &["commit", "dhcp"]), DNS_ERROR)
}

/// The upstream from before split routing. An older release, started again after a reboot
/// while dnsmasq still forwarded to Mihomo, backed up Mihomo itself; restoring that would
/// leave nothing to answer once Mihomo stops. Mihomo is dropped, and with no server left,
/// `noresolv` goes too, back to the resolv file.
fn original_upstream(servers: &str, noresolv: &str) -> (String, String) {
    let kept: Vec<&str> = servers
        .split_ascii_whitespace()
        .filter(|server| *server != DNS_OWNED)
        .collect();
    let dropped = kept.len() != servers.split_ascii_whitespace().count();
    let noresolv = if dropped && kept.is_empty() {
        ""
    } else {
        noresolv
    };
    (kept.join(" "), noresolv.to_owned())
}

fn dns_points_at_mihomo() -> bool {
    matches!(
        text(&mut command("uci", &["-q", "get", DNS_SERVER])).as_deref(),
        Ok(DNS_OWNED)
    )
}

fn revert_dns_edits() {
    for key in [DNS_SERVER, DNS_NORESOLV] {
        let _ = quietly(&mut command("uci", &["-q", "revert", key]));
    }
}

#[derive(Default)]
struct Applied {
    service: bool,
    route: bool,
    rule: bool,
    nft: bool,
    dns: DnsChanges,
}

#[derive(Default)]
enum DnsChanges {
    #[default]
    None,
    Pending,
    CommitStarted,
}

/// Whether Mihomo's local proxy port is accepting connections.
pub(in crate::core) fn proxy_listening() -> bool {
    text(&mut command("netstat", &["-lnt"])).is_ok_and(|output| output.contains("127.0.0.1:7890 "))
}

/// How long a fresh Mihomo may take to reach the internet. An auto (url-test) group starts on
/// its first member, untested and possibly dead, and moves to a working one after its first
/// round of tests: about 13 s on the RT-ACRH17.
const PROXY_CHECK_WINDOW: Duration = Duration::from_secs(30);
const PROXY_CHECK_PAUSE: Duration = Duration::from_secs(2);

/// Whether a request through Mihomo succeeds within `PROXY_CHECK_WINDOW`.
fn proxy_reaches_internet(
    signals: &Signals,
    routing: Option<&crate::core::nodes::Controller>,
) -> Result<bool, String> {
    let deadline = Instant::now() + PROXY_CHECK_WINDOW;
    loop {
        signals.check()?;
        let code = text(&mut command(
            "curl",
            &[
                "-m",
                if routing.is_some() { "3" } else { "10" },
                "-sS",
                "--proxy",
                "http://127.0.0.1:7890",
                "-o",
                "/dev/null",
                "-w",
                "%{http_code}",
                "https://www.gstatic.com/generate_204",
            ],
        ));
        if matches!(code.as_deref(), Ok("204")) {
            return Ok(true);
        }
        if Instant::now() + PROXY_CHECK_PAUSE >= deadline {
            return Ok(false);
        }
        if let Some(api) = routing {
            crate::core::routing::seed(api)?;
        }
        thread::sleep(PROXY_CHECK_PAUSE);
    }
}

fn command(tool: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new(tool);
    cmd.args(args);
    cmd
}

fn route(action: &str) -> Command {
    if action == "show" {
        command("ip", &["-4", "route", "show", "table", TABLE])
    } else {
        command(
            "ip",
            &[
                "-4", "route", action, "local", "default", "dev", "lo", "table", TABLE,
            ],
        )
    }
}

fn rule(action: &str) -> Command {
    command(
        "ip",
        &[
            "-4", "rule", action, "priority", PRIORITY, "fwmark", MARK, "lookup", TABLE,
        ],
    )
}

fn remove_network_entry(cmd: &mut Command, absent: impl FnOnce() -> bool) -> Result<(), String> {
    if quietly(cmd).unwrap_or(false) || absent() {
        Ok(())
    } else {
        Err(CLEANUP_ERROR.into())
    }
}

fn route_table_empty() -> bool {
    capture(route("show").env("LC_ALL", "C")).is_ok_and(|output| {
        output.stdout.is_empty()
            && (output.status.success()
                || String::from_utf8_lossy(&output.stderr).lines().any(|line| {
                    matches!(
                        line.trim_end_matches('.'),
                        "Error: ipv4: FIB table does not exist"
                            | "RTNETLINK answers: No such file or directory"
                    )
                }))
    })
}

fn remove_state_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn capture(cmd: &mut Command) -> io::Result<Output> {
    cmd.stdin(Stdio::null()).output()
}

fn text(cmd: &mut Command) -> io::Result<String> {
    let out = capture(cmd)?;
    if !out.status.success() {
        return Err(io::Error::other("command failed"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().into())
}

fn quietly(cmd: &mut Command) -> io::Result<bool> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
}

fn require(cmd: &mut Command, message: &str) -> Result<(), String> {
    if quietly(cmd).unwrap_or(false) {
        Ok(())
    } else {
        Err(message.into())
    }
}

pub(in crate::core) fn interface(ubus_object: &str) -> (String, String, String) {
    let status = capture(&mut command("ubus", &["call", ubus_object, "status"]))
        .ok()
        .filter(|reply| reply.status.success())
        .and_then(|reply| serde_json::from_slice::<Value>(&reply.stdout).ok())
        .unwrap_or(Value::Null);
    let address = &status["ipv4-address"][0];
    let mask = &address["mask"];
    (
        status["l3_device"].as_str().unwrap_or_default().into(),
        address["address"].as_str().unwrap_or_default().into(),
        mask.as_u64()
            .map(|bits| bits.to_string())
            .unwrap_or_else(|| mask.as_str().unwrap_or_default().into()),
    )
}

fn private_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

struct Signals {
    interrupted: Arc<AtomicBool>,
    registrations: Vec<SigId>,
}

impl Signals {
    fn new() -> Result<Self, String> {
        let mut signals = Self {
            interrupted: Arc::new(AtomicBool::new(false)),
            registrations: Vec::new(),
        };
        for number in [signal::SIGHUP, signal::SIGINT, signal::SIGTERM] {
            signals.registrations.push(
                flag::register(number, Arc::clone(&signals.interrupted))
                    .map_err(|_| "无法设置分流退出保护。")?,
            );
        }
        Ok(signals)
    }

    fn check(&self) -> Result<(), String> {
        if self.interrupted.load(Ordering::Relaxed) {
            Err("分流启动已取消。".into())
        } else {
            Ok(())
        }
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        for registration in self.registrations.drain(..) {
            low_level::unregister(registration);
        }
    }
}
