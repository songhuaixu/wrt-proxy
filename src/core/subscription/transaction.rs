use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

use crate::core::nodes::{Controller, ResponseError};
use crate::core::router::{Lock, TempFile};

use super::{
    CacheAction, INVALID_INPUT, Mode, Plan, capture_filters, plan, primary_provider, read_config,
    read_submitted_url, render_config, valid_url, valid_user_agent, write_json,
};

mod files;
mod group_sync;
mod records;
mod usage;

pub(in crate::core) use records::UsageAlert;

pub(in crate::core) fn alert_usage(root: &Path) -> Option<UsageAlert> {
    records::alert_usage(&Environment::new(root))
}

pub(in crate::core) fn subscription_sample(root: &Path, name: &str) -> Option<u64> {
    records::sample_time(&Environment::new(root), name)
}

use files::{Backup, remove_if_exists, replace, write_private};

const PROVIDER: &str = "/providers/proxies/primary";
const PROXY: &str = "/proxies/PROXY";
const PROVIDER_ERROR: &str = "无法读取 Mihomo 配置，或 primary 订阅配置无效。";

/// Called with the lifecycle lock already held by the explicit routing toggle.
pub(in crate::core) fn sync_routing(root: &Path) -> Result<(), String> {
    let env = Environment::new(root);
    if !env.validate(&env.base) || !env.validate(&env.runtime) {
        return Err("Mihomo 旧配置校验失败，选路设置未生效。".into());
    }
    group_sync::sync(&env).map(|_| ())
}

pub(in crate::core) struct ActiveProfile {
    pub(in crate::core) name: String,
    pub(in crate::core) ready: bool,
}

pub(in crate::core) fn active_profile(path: &Path) -> Result<ActiveProfile, String> {
    if !path.is_file() {
        return Ok(ActiveProfile {
            name: "primary".into(),
            ready: true,
        });
    }
    let error = "无法读取当前订阅名称。";
    let line = first_line(path).map_err(|_| error)?;
    let mut fields = line.split([' ', '\t']).filter(|field| !field.is_empty());
    let name = fields.next().filter(|name| valid_name(name)).ok_or(error)?;
    let ready = match (fields.next(), fields.next()) {
        (Some("ready"), None) => true,
        (Some("pending"), None) => false,
        _ => return Err("订阅缓存状态无效。".into()),
    };
    Ok(ActiveProfile {
        name: name.into(),
        ready,
    })
}

pub(in crate::core) fn valid_name(name: &str) -> bool {
    let alphanumeric =
        |ch: char| ch.is_ascii_alphanumeric() || ('\u{4e00}'..='\u{9fff}').contains(&ch);
    let mut chars = name.chars();
    chars.next().is_some_and(alphanumeric)
        && chars.clone().count() < 32
        && chars.all(|ch| alphanumeric(ch) || matches!(ch, '_' | '-'))
}

fn first_line(path: &Path) -> io::Result<String> {
    let mut line = String::new();
    BufReader::new(File::open(path)?).read_line(&mut line)?;
    if line.pop() == Some('\n') {
        Ok(line)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unterminated line",
        ))
    }
}

struct Environment<'a> {
    root: &'a Path,
    config_dir: PathBuf,
    store: PathBuf,
    base: PathBuf,
    runtime: PathBuf,
    cache: PathBuf,
    current: PathBuf,
}

impl<'a> Environment<'a> {
    fn new(root: &'a Path) -> Self {
        let config_dir = root.join("etc/mihomo");
        let store = config_dir.join("subscriptions");
        Self {
            root,
            base: config_dir.join("config.json"),
            runtime: root.join("var/run/wrt-proxy/config.json"),
            cache: config_dir.join("providers/primary.yaml"),
            current: store.join("active"),
            config_dir,
            store,
        }
    }

    fn profile_file(&self, name: &str, extension: &str) -> PathBuf {
        self.store.join(format!("{name}.{extension}"))
    }

    fn prepare_store(&self) -> Result<(), String> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let error = "无法准备订阅存储目录。";
        match fs::symlink_metadata(&self.store) {
            Ok(metadata) if !metadata.is_dir() => return Err(error.into()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::DirBuilder::new()
                    .mode(0o700)
                    .recursive(true)
                    .create(&self.store)
                    .map_err(|_| "无法准备订阅存储目录。")?;
            }
            Err(_) => return Err(error.into()),
        }
        fs::set_permissions(&self.store, fs::Permissions::from_mode(0o700))
            .map_err(|_| error.into())
    }

    fn save_state(&self, name: &str, ready: bool) -> io::Result<()> {
        let status = if ready { "ready" } else { "pending" };
        let content = format!("{name} {status}\n");
        if fs::read(&self.current).is_ok_and(|old| old == content.as_bytes()) {
            return Ok(());
        }
        write_private(&self.current, content.as_bytes())
    }

    fn service(&self, action: &str) -> bool {
        quiet_status(Command::new(self.root.join("etc/init.d/mihomo-lite")).arg(action))
    }

    fn stop(&self) -> bool {
        if !self.service("stop") && running() {
            return false;
        }
        for _ in 0..15 {
            if !running() {
                return true;
            }
            wait_second();
        }
        !running()
    }

    fn restart(&self, controller: &Controller) -> bool {
        if !self.service("restart") {
            return false;
        }
        for _ in 0..15 {
            if running()
                && Command::new("netstat")
                    .arg("-lnt")
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output()
                    .is_ok_and(|result| {
                        result.status.success()
                            && String::from_utf8_lossy(&result.stdout).contains("127.0.0.1:7890 ")
                    })
                && controller.check_get(PROVIDER, 2)
            {
                return true;
            }
            wait_second();
        }
        false
    }

    fn validate(&self, path: &Path) -> bool {
        nonempty(path)
            && quiet_status(
                Command::new("mihomo")
                    .arg("-t")
                    .arg("-d")
                    .arg(&self.config_dir)
                    .arg("-f")
                    .arg(path),
            )
    }
}

enum Operation<'a> {
    Set(String),
    Use(&'a str, bool),
    Update(Option<(&'a str, &'a str)>),
    UpdateNamedJson(&'a str),
    Add(&'a str, String),
    RemoveJson(&'a str),
    Rename(&'a str),
    ImportInfo(&'a str, String),
}

/// A router-subscription request as named on the command line; inputs are read when it runs.
pub(in crate::core) enum Request<'a> {
    Url,
    ListNames,
    ListJson,
    ListSummaries,
    List,
    SyncGroups,
    DetailJson(&'a str),
    Set,
    Use(&'a str, bool),
    Update(Option<(&'a str, &'a str)>),
    UpdateNamedJson(&'a str),
    Add(&'a str),
    RemoveJson(&'a str),
    Rename(&'a str),
    ImportInfo(&'a str),
}

pub(in crate::core) fn parse<'a>(args: &[&'a str]) -> Result<Request<'a>, String> {
    Ok(match *args {
        ["url"] => Request::Url,
        ["list-names"] => Request::ListNames,
        ["list-json"] => Request::ListJson,
        ["list-summaries"] => Request::ListSummaries,
        ["list"] => Request::List,
        ["sync-groups"] => Request::SyncGroups,
        ["detail-json", name] if valid_name(name) => Request::DetailJson(name),
        ["set"] => Request::Set,
        ["use", name] if valid_name(name) => Request::Use(name, false),
        ["use-json", name] if valid_name(name) => Request::Use(name, true),
        ["update"] => Request::Update(None),
        ["update", name, "--user-agent", agent] if valid_name(name) && valid_user_agent(agent) => {
            Request::Update(Some((name, agent)))
        }
        ["update-json", name] if valid_name(name) => Request::UpdateNamedJson(name),
        ["remove-json", name] if valid_name(name) => Request::RemoveJson(name),
        ["add", name] if valid_name(name) => Request::Add(name),
        ["rename", name] if valid_name(name) => Request::Rename(name),
        ["import-info", name] if valid_name(name) => Request::ImportInfo(name),
        _ => return Err(INVALID_INPUT.into()),
    })
}

pub(super) fn run(
    root: &Path,
    args: &[OsString],
    input: impl Read,
    output: impl Write,
) -> Result<(), String> {
    run_guarded(root, args, input, output, None)
}

pub(super) fn run_guarded(
    root: &Path,
    args: &[OsString],
    input: impl Read,
    mut output: impl Write,
    expected_active: Option<&str>,
) -> Result<(), String> {
    if !root.is_absolute() {
        return Err(INVALID_INPUT.into());
    }
    let args: Vec<&str> = args
        .iter()
        .map(|arg| arg.to_str().ok_or(INVALID_INPUT))
        .collect::<Result<_, _>>()?;
    let request = parse(&args)?;
    let env = Environment::new(root);
    let operation = match request {
        Request::Url => {
            let url = config_url(&env.base).ok_or("无法读取当前订阅地址。")?;
            return writeln!(output, "{url}").map_err(|_| super::OUTPUT_ERROR.into());
        }
        Request::ListNames => return records::list(&env, &mut output, records::List::Names),
        Request::ListJson => return records::list(&env, &mut output, records::List::Json),
        Request::ListSummaries => {
            let _lock = acquire(root)?;
            return records::list(&env, &mut output, records::List::Summaries);
        }
        Request::List => {
            let _lock = acquire(root)?;
            return records::list(&env, &mut output, records::List::Details);
        }
        Request::SyncGroups => {
            let _lock = acquire(root)?;
            verify_active(&env, expected_active)?;
            let count = group_sync::sync(&env)?;
            return writeln!(output, "已同步 {count} 个订阅分组。")
                .map_err(|_| super::OUTPUT_ERROR.into());
        }
        Request::DetailJson(name) => {
            let _lock = acquire(root)?;
            return records::detail(&env, name, &mut output);
        }
        Request::Set => Operation::Set(read_submitted_url(input)?),
        Request::Use(name, json) => Operation::Use(name, json),
        Request::Update(target) => Operation::Update(target),
        Request::UpdateNamedJson(name) => Operation::UpdateNamedJson(name),
        Request::Add(name) => Operation::Add(name, read_submitted_url(input)?),
        Request::RemoveJson(name) => Operation::RemoveJson(name),
        Request::Rename(name) => Operation::Rename(name),
        Request::ImportInfo(name) => Operation::ImportInfo(name, records::read_import(input)?),
    };
    let _lock = acquire(root)?;
    verify_active(&env, expected_active)?;
    let json = matches!(
        operation,
        Operation::Use(_, true) | Operation::UpdateNamedJson(_) | Operation::RemoveJson(_)
    );
    let message = match operation {
        Operation::Add(name, url) => add(&env, name, &url),
        Operation::RemoveJson(name) => remove(&env, name),
        Operation::Rename(name) => rename(&env, name),
        Operation::ImportInfo(name, line) => records::import(&env, name, &line),
        operation => change(&env, operation),
    }?;
    if json {
        write_json(&mut output, &serde_json::json!({ "message": message }))
    } else {
        writeln!(output, "{message}").map_err(|_| super::OUTPUT_ERROR.into())
    }
}

fn verify_active(env: &Environment<'_>, expected: Option<&str>) -> Result<(), String> {
    if let Some(expected) = expected
        && active_profile(&env.current)?.name != expected
    {
        return Err("当前订阅已变更，请刷新列表后重试。".into());
    }
    Ok(())
}

fn acquire(root: &Path) -> Result<Lock, String> {
    Lock::exclusive(&root.join("var/run/wrt-proxy-lifecycle.lock"), true)
        .map_err(|_| "已有分流或订阅操作正在运行。".into())
}

fn add(env: &Environment<'_>, name: &str, url: &str) -> Result<String, String> {
    let active = active_profile(&env.current)?;
    let path = env.profile_file(name, "url");
    if name == active.name || profile_files_exist(env, name) {
        return Err("订阅名称已存在或仍有旧缓存。当前订阅可用 subscription set 修改。".into());
    }
    env.prepare_store()?;
    write_private(&path, format!("{url}\n").as_bytes()).map_err(|_| "无法保存订阅。")?;
    Ok(format!("已保存备用订阅 {name}。"))
}

const PROFILE_FILES: [&str; 3] = ["url", "yaml", "filters.json"];

fn profile_files_exist(env: &Environment<'_>, name: &str) -> bool {
    PROFILE_FILES.iter().any(|extension| {
        !matches!(
            env.profile_file(name, extension).symlink_metadata(),
            Err(error) if error.kind() == io::ErrorKind::NotFound
        )
    })
}

fn remove(env: &Environment<'_>, name: &str) -> Result<String, String> {
    if active_profile(&env.current)?.name == name {
        return Err("当前订阅不能删除，请先切换到其他订阅。".into());
    }
    match env.store.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err("找不到此订阅，请刷新列表。".into());
        }
        _ => return Err("订阅目录状态异常，未删除。".into()),
    }
    let [url, cache, filters] = PROFILE_FILES.map(|extension| env.profile_file(name, extension));
    for path in [&url, &cache, &filters] {
        match path.symlink_metadata() {
            Ok(metadata) if metadata.is_file() => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound && path != &url => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err("找不到此订阅，请刷新列表。".into());
            }
            _ => return Err("订阅档案状态异常，未删除。".into()),
        }
    }
    // The URL file is the entry in the saved profile list. Cached traffic data is shared by URL.
    fs::remove_file(url).map_err(|_| "无法删除订阅。")?;
    let mut cleaned = true;
    for path in [cache, filters] {
        cleaned &= remove_if_exists(&path).is_ok();
    }
    if cleaned {
        Ok(format!("已删除备用订阅 {name}。"))
    } else {
        Ok(format!("已删除备用订阅 {name}，部分旧缓存未能清理。"))
    }
}

fn rename(env: &Environment<'_>, name: &str) -> Result<String, String> {
    let active = active_profile(&env.current)?;
    if name == active.name {
        return Ok(format!("当前订阅已命名为 {name}。"));
    }
    if profile_files_exist(env, name) {
        return Err("订阅名称已存在。".into());
    }
    env.prepare_store()?;
    env.save_state(name, active.ready)
        .map_err(|_| "无法保存订阅名称。")?;
    Ok(format!("已将当前订阅重命名为 {name}。"))
}

fn change(env: &Environment<'_>, operation: Operation<'_>) -> Result<String, String> {
    let running = running();
    if matches!(
        operation,
        Operation::Update(_) | Operation::UpdateNamedJson(_)
    ) && !running
    {
        return Err("Mihomo 未运行，无法更新订阅。".into());
    }
    let active = active_profile(&env.current)?;
    let (mode, target, url, agent) = match operation {
        Operation::Set(url) => (Mode::Set, active.name.as_str(), Some(url), None),
        Operation::Use(name, _) if name == active.name => return Ok("该订阅已在使用。".into()),
        Operation::Use(name, _) => {
            let url = first_line(&env.profile_file(name, "url"))
                .map_err(|_| "找不到此订阅。请用 wrt-proxy subscription list 查看。")?;
            (Mode::Use, name, Some(url), None)
        }
        Operation::Update(Some((name, agent))) => {
            if name != active.name {
                return Err("指定订阅尚未启用。".into());
            }
            let url = config_url(&env.base).ok_or("无法读取当前订阅地址。")?;
            (Mode::Update, name, Some(url), Some(agent))
        }
        Operation::Update(None) => (Mode::Update, active.name.as_str(), None, None),
        Operation::UpdateNamedJson(name) if name == active.name => (Mode::Update, name, None, None),
        Operation::UpdateNamedJson(_) => return Err("当前订阅已变更，请刷新列表后重试。".into()),
        _ => return Err(INVALID_INPUT.into()),
    };
    let plan = plan(
        mode,
        running,
        agent.is_some(),
        mode == Mode::Use && nonempty(&env.profile_file(target, "yaml")),
    )?;
    check_primary(&env.base)?;
    if env.runtime.is_file() {
        check_primary(&env.runtime).map_err(|_| "Mihomo 运行配置中的 primary 订阅无效。")?;
    }
    let controller = running
        .then(|| Controller::from_config(&env.base).map_err(|_| "无法读取 Mihomo 控制 API 配置。"))
        .transpose()?;
    let old_pin = if let Some(controller) = controller
        .as_ref()
        .filter(|_| plan.read_pin || crate::core::routing::enabled(env.root))
    {
        read_fixed(controller).map_err(|_| "无法读取 PROXY 节点选择。")?
    } else {
        String::new()
    };
    let old_inner =
        if crate::core::routing::enabled(env.root) && old_pin == crate::core::routing::AUTO {
            let selected: Value = controller.as_ref().ok_or(INVALID_INPUT)?.get_json(
                "/proxies/WRT-AUTO",
                3,
                "无法读取自动出口。",
            )?;
            selected["now"]
                .as_str()
                .ok_or("无法读取自动出口。")?
                .to_owned()
        } else {
            String::new()
        };
    let cancel = Cancellation::new()?;
    let backup = Backup::create(env)?;
    env.prepare_store()?;
    let mut transaction = Transaction {
        env,
        plan,
        controller,
        backup,
        old_pin,
        old_inner,
        needs_rollback: false,
    };
    let updated = transaction
        .apply(&cancel, mode, target, url.as_deref(), agent)
        .and_then(|()| transaction.commit(&cancel, mode, &active, target));
    if let Err(error) = updated {
        return Err(transaction.finish_error(error));
    }
    if let Some(controller) = &transaction.controller {
        usage::remember(env, controller);
        if transaction.plan.refresh_provider {
            usage::refresh(env);
        }
    }
    if mode == Mode::Use {
        let mut cleaned = true;
        for extension in PROFILE_FILES {
            cleaned &= remove_if_exists(&env.profile_file(target, extension)).is_ok();
        }
        if !cleaned {
            eprintln!("当前订阅已切换，未能清理其旧缓存副本。");
        }
        Ok(format!("已切换到订阅 {target}。"))
    } else {
        Ok(format!("{target} 订阅已更新。"))
    }
}

struct Transaction<'a> {
    env: &'a Environment<'a>,
    plan: Plan,
    controller: Option<Controller>,
    backup: Backup,
    old_pin: String,
    old_inner: String,
    needs_rollback: bool,
}

impl Transaction<'_> {
    fn apply(
        &mut self,
        cancel: &Cancellation,
        mode: Mode,
        target: &str,
        url: Option<&str>,
        agent: Option<&str>,
    ) -> Result<(), String> {
        if let Some(controller) = self.controller.as_ref().filter(|_| self.plan.remember) {
            usage::remember(self.env, controller);
        }
        cancel.check()?;
        if self.plan.rewrite {
            self.rewrite(cancel, mode, target, url.ok_or(INVALID_INPUT)?, agent)?;
        } else {
            self.validate_snapshot()?;
            self.needs_rollback = true;
            let controller = self.controller.as_ref().ok_or(INVALID_INPUT)?;
            refresh(controller)?;
            cancel.check()?;
            group_sync::stage(self.env)?.publish(self.env)?;
            self.restart(controller)?;
            if crate::core::routing::enabled(self.env.root) {
                restore_routing_choice(controller, &self.old_pin)?;
            }
        }
        cancel.check()?;
        if let Some(controller) = &self.controller
            && !verify_selected_proxy(controller, crate::core::routing::enabled(self.env.root))
        {
            return Err("Mihomo 代理未通过 HTTP 204 验证。".into());
        }
        Ok(())
    }

    fn commit(
        &mut self,
        cancel: &Cancellation,
        mode: Mode,
        active: &ActiveProfile,
        target: &str,
    ) -> Result<(), String> {
        cancel.check()?;
        if mode == Mode::Use {
            self.backup
                .snapshot_profile(self.env, &active.name)
                .map_err(|_| "无法备份当前订阅档案。")?;
            cancel.check()?;
            self.save_inactive(active)?;
            cancel.check()?;
        }
        self.env
            .save_state(target, !self.plan.pending)
            .map_err(|_| "无法保存订阅状态。")?;
        cancel.check()
    }

    fn validate_snapshot(&self) -> Result<(), String> {
        if !self.env.validate(&self.backup.path("config.json")) {
            return Err("Mihomo 配置校验失败。".into());
        }
        let runtime = self.backup.path("runtime.json");
        if runtime.is_file() && !self.env.validate(&runtime) {
            return Err("Mihomo 运行配置校验失败。".into());
        }
        Ok(())
    }

    fn rewrite(
        &mut self,
        cancel: &Cancellation,
        mode: Mode,
        target: &str,
        url: &str,
        agent: Option<&str>,
    ) -> Result<(), String> {
        const INVALID_URL: &str = "请输入有效的 HTTP(S) 订阅 URL，或检查已保存的节点筛选。";
        if !valid_url(url) {
            return Err(INVALID_URL.into());
        }
        let filter_path = self.env.profile_file(target, "filters.json");
        let filters = (mode == Mode::Use).then_some(filter_path.as_path());
        let candidate = self.backup.path("new-config.json");
        let base_config = render_config(&self.backup.path("config.json"), filters, agent, url)
            .map_err(|_| INVALID_URL)?;
        write_candidate(&candidate, &base_config)?;
        if !self.env.validate(&candidate) {
            return Err("Mihomo 配置校验失败。".into());
        }
        let candidate_runtime = self.backup.path("new-runtime.json");
        if self.backup.path("runtime.json").is_file() {
            let mut runtime = render_config(&self.backup.path("runtime.json"), filters, agent, url)
                .map_err(|_| "Mihomo 运行配置校验失败。")?;
            let profile_cache;
            let source = match self.plan.cache {
                CacheAction::Reuse => {
                    profile_cache = self.env.profile_file(target, "yaml");
                    Some(profile_cache.as_path())
                }
                CacheAction::Keep if mode == Mode::Update => Some(self.env.cache.as_path()),
                _ => None,
            };
            super::groups::apply(&mut runtime, base_config.get("proxy-groups"), source)?;
            crate::core::nodes::scores::configure(&mut runtime);
            if crate::core::routing::enabled(self.env.root) {
                crate::core::routing::configure(&mut runtime)?;
            }
            write_candidate(&candidate_runtime, &runtime)?;
            if !self.env.validate(&candidate_runtime) {
                return Err("Mihomo 运行配置校验失败。".into());
            }
        }
        cancel.check()?;
        self.needs_rollback = true;
        if self.plan.stop_before_cache && !self.env.stop() {
            return Err("无法停止 Mihomo 以切换订阅缓存。".into());
        }
        match self.plan.cache {
            CacheAction::Keep => {}
            CacheAction::Reuse => replace(&self.env.profile_file(target, "yaml"), &self.env.cache)
                .map_err(|_| "无法载入订阅缓存。")?,
            CacheAction::Clear => {
                remove_if_exists(&self.env.cache).map_err(|_| "无法清理上一份订阅缓存。")?
            }
        }
        replace(&candidate, &self.env.base).map_err(|_| "无法替换 Mihomo 配置。")?;
        if candidate_runtime.is_file() {
            replace(&candidate_runtime, &self.env.runtime)
                .map_err(|_| "无法替换 Mihomo 运行配置。")?;
        }
        cancel.check()?;
        if let Some(controller) = &self.controller {
            self.restart(controller)?;
            if self.plan.refresh_provider {
                refresh(controller)?;
                cancel.check()?;
                if group_sync::stage(self.env)?.publish(self.env)? {
                    self.restart(controller)?;
                }
            }
            cancel.check()?;
            if agent.is_some() && !provider_has_nodes(controller) {
                return Err("订阅刷新后未取得有效节点。".into());
            }
            if crate::core::routing::enabled(self.env.root) {
                restore_routing_choice(controller, &self.old_pin)?;
            } else if agent.is_some() {
                if !self.old_pin.is_empty()
                    && (controller.put_node(&self.old_pin).is_err()
                        || !read_fixed(controller).is_ok_and(|fixed| fixed == self.old_pin))
                {
                    return Err("无法恢复原先选中的节点。".into());
                }
            } else if !self.old_pin.is_empty() {
                controller
                    .request("DELETE", PROXY, 3, None)
                    .map_err(|_| "无法清除上一份订阅的固定节点。")?;
            }
        }
        Ok(())
    }

    fn restart(&self, controller: &Controller) -> Result<(), String> {
        if self.env.restart(controller) {
            Ok(())
        } else {
            Err("Mihomo 重启后控制 API 未就绪。".into())
        }
    }

    fn save_inactive(&self, active: &ActiveProfile) -> Result<(), String> {
        let mut saved = read_config(&self.backup.path("config.json"))?;
        let provider = primary_provider(&mut saved)?;
        let url = provider
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .ok_or("无法保存当前订阅。")?;
        let filters = serde_json::to_vec(&capture_filters(provider))
            .map_err(|_| "无法保存当前订阅的节点筛选和请求标识。")?;
        write_private(
            &self.env.profile_file(&active.name, "filters.json"),
            &filters,
        )
        .map_err(|_| "无法保存当前订阅的节点筛选和请求标识。")?;
        write_private(
            &self.env.profile_file(&active.name, "url"),
            format!("{url}\n").as_bytes(),
        )
        .map_err(|_| "无法保存当前订阅。")?;
        let old_cache = self.backup.path("primary.yaml");
        let saved_cache = self.env.profile_file(&active.name, "yaml");
        if active.ready && nonempty(&old_cache) {
            replace(&old_cache, &saved_cache).map_err(|_| "无法保存当前订阅缓存。")?;
        } else {
            remove_if_exists(&saved_cache).map_err(|_| "无法清理过期订阅缓存。")?;
        }
        Ok(())
    }

    fn finish_error(mut self, error: String) -> String {
        if !self.needs_rollback {
            return error;
        }
        if self.restore() {
            format!(
                "{error}\n{}",
                crate::core::outcome::Recoverable::SubscriptionRolledBack.raise()
            )
        } else {
            self.backup.keep = true;
            format!(
                "{error}\n未能完成订阅回退。备份保留在 {}。",
                self.backup.dir.display()
            )
        }
    }

    fn restore(&self) -> bool {
        let profile_restored = self.backup.restore_profile(self.env);
        if self.controller.is_some() && !self.env.stop() {
            return false;
        }
        if !self.backup.restore(self.env) {
            return false;
        }
        let Some(controller) = &self.controller else {
            return profile_restored;
        };
        if !self.env.restart(controller) {
            eprintln!("订阅文件已恢复，但旧代理重启失败。");
            return false;
        }
        let pin_ok = if !self.old_pin.is_empty() {
            if controller.put_node(&self.old_pin).is_err()
                || !read_fixed(controller).is_ok_and(|fixed| fixed == self.old_pin)
                || !self.old_inner.is_empty() && put_inner(controller, &self.old_inner).is_err()
            {
                eprintln!("订阅文件已恢复，但无法恢复原先手动选中的节点。");
                false
            } else {
                true
            }
        } else {
            true
        };
        if !verify_selected_proxy(controller, crate::core::routing::enabled(self.env.root)) {
            eprintln!("订阅文件已恢复，但旧代理未通过连通性验证。");
            return false;
        }
        pin_ok && profile_restored
    }
}

fn nonempty(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|metadata| metadata.len() != 0 && metadata.is_file())
}

fn check_primary(path: &Path) -> Result<(), String> {
    primary_provider(&mut read_config(path)?)
        .map(|_| ())
        .map_err(|_| PROVIDER_ERROR.into())
}

fn config_url(path: &Path) -> Option<String> {
    let config = read_config(path).ok()?;
    config
        .get("proxy-providers")?
        .get("primary")?
        .get("url")?
        .as_str()
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
}

fn write_candidate(to: &Path, config: &Value) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;

    let output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)
        .map_err(|_| super::OUTPUT_ERROR)?;
    write_json(output, config)
}

fn running() -> bool {
    quiet_status(Command::new("pidof").arg("mihomo"))
}

fn quiet_status(command: &mut Command) -> bool {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn wait_second() {
    if !quiet_status(Command::new("sleep").arg("1")) {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

fn read_fixed(controller: &Controller) -> Result<String, String> {
    let response = controller.request("GET", PROXY, 3, None)?;
    let json: Value = serde_json::from_str(&response).map_err(|_| "控制接口响应无效。")?;
    let object = json.as_object().ok_or("控制接口响应无效。")?;
    let fixed = object
        .get("fixed")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let selected =
        if fixed.is_empty() && object.get("type").and_then(Value::as_str) == Some("Selector") {
            object
                .get("now")
                .and_then(Value::as_str)
                .unwrap_or_default()
        } else {
            fixed
        };
    Ok(selected.into())
}

fn put_inner(controller: &Controller, name: &str) -> Result<(), String> {
    let body =
        serde_json::to_vec(&serde_json::json!({"name": name})).map_err(|_| "无法恢复自动出口。")?;
    controller.request("PUT", "/proxies/WRT-AUTO", 3, Some(&body))?;
    let selected: Value = controller.get_json("/proxies/WRT-AUTO", 3, "无法确认自动出口。")?;
    if selected["now"].as_str() == Some(name) {
        Ok(())
    } else {
        Err("无法确认自动出口。".into())
    }
}

/// Rebind a still-valid manual name to the newly built provider object; otherwise select auto.
fn restore_routing_choice(controller: &Controller, previous: &str) -> Result<(), String> {
    let selected: Value = controller.get_json(PROXY, 3, "无法读取当前候选。")?;
    let members = selected["all"].as_array().ok_or("无法读取当前候选。")?;
    let chosen = if !previous.is_empty() && members.iter().any(|member| member == previous) {
        previous
    } else {
        crate::core::routing::AUTO
    };
    controller
        .put_node(chosen)
        .map_err(|_| "无法恢复原选路模式。")?;
    if !read_fixed(controller).is_ok_and(|current| current == chosen) {
        return Err("无法确认原选路模式。".into());
    }
    Ok(())
}

fn provider_has_nodes(controller: &Controller) -> bool {
    #[derive(serde::Deserialize)]
    struct Provider {
        proxies: Vec<serde::de::IgnoredAny>,
    }
    controller
        .get_json::<Provider>(PROVIDER, 2, "控制接口响应无效。")
        .is_ok_and(|provider| !provider.proxies.is_empty())
}

fn refresh(controller: &Controller) -> Result<(), String> {
    let (status, body) = controller
        .exchange(
            "PUT",
            PROVIDER,
            std::time::Duration::from_secs(45),
            None,
            |code, reader| {
                let mut body = Vec::new();
                reader
                    .read_to_end(&mut body)
                    .map_err(|_| ResponseError::Transport)?;
                Ok((code, String::from_utf8_lossy(&body).into_owned()))
            },
        )
        .map_err(|error| match error {
            ResponseError::Transport => {
                "primary 订阅刷新失败（Mihomo 控制请求未完成）。".to_owned()
            }
            error => error.message("primary 订阅刷新失败（控制接口响应无效）。"),
        })?;
    if !(100..600).contains(&status) {
        return Err("primary 订阅刷新失败（Mihomo 控制接口未返回有效 HTTP 状态）。".into());
    }
    if (200..300).contains(&status) {
        return Ok(());
    }
    let detail = refresh_detail(&body)
        .map(|value| format!("，{value}"))
        .unwrap_or_default();
    Err(format!(
        "primary 订阅刷新失败（Mihomo HTTP {status}{detail}）。"
    ))
}

fn refresh_detail(body: &str) -> Option<String> {
    let json = serde_json::from_str::<Value>(body).ok()?;
    let message = json.get("message")?.as_str()?;
    if let Some(code) = message.split(' ').next().filter(|code| {
        code.len() == 3
            && matches!(code.as_bytes()[0], b'4' | b'5')
            && code.bytes().all(|byte| byte.is_ascii_digit())
    }) {
        return Some(format!("订阅服务器 HTTP {code}"));
    }
    [
        (
            &["x509:", "certificate verify failed"][..],
            "TLS 证书验证失败",
        ),
        (&["tls:", "TLS handshake"][..], "TLS 握手失败"),
        (
            &["no such host", "temporary failure in name resolution"][..],
            "订阅域名解析失败",
        ),
        (&["i/o timeout", "deadline exceeded"][..], "订阅请求超时"),
        (
            &["connection refused", "connection reset by peer"][..],
            "订阅服务器连接被拒绝或重置",
        ),
        (&["yaml:", "no proxies found"][..], "订阅内容解析失败"),
    ]
    .iter()
    .find(|(terms, _)| terms.iter().any(|term| message.contains(term)))
    .map(|(_, description)| (*description).into())
}

fn verify_selected_proxy(controller: &Controller, routing: bool) -> bool {
    if !routing {
        return verify_proxy();
    }
    match read_fixed(controller) {
        Ok(pin) if pin == crate::core::routing::AUTO => {}
        Ok(_) => return verify_proxy(),
        Err(_) => return false,
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if probe_proxy("3") == Some(true) {
            return true;
        }
        if std::time::Instant::now() >= deadline
            || !read_fixed(controller).is_ok_and(|pin| pin == crate::core::routing::AUTO)
            || crate::core::routing::seed(controller).is_err()
        {
            return false;
        }
        wait_second();
    }
}

fn verify_proxy() -> bool {
    for attempt in 0..3 {
        if let Some(success) = probe_proxy("20") {
            return success;
        }
        if attempt < 2 {
            wait_second();
        }
    }
    false
}

fn probe_proxy(timeout: &str) -> Option<bool> {
    let result = Command::new("curl")
        .args([
            "-q",
            "--silent",
            "--max-time",
            timeout,
            "--noproxy",
            "",
            "--proxy",
            "http://127.0.0.1:7890",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "https://www.gstatic.com/generate_204",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    result.status.success().then(|| result.stdout == b"204")
}

struct Cancellation {
    interrupted: Arc<AtomicBool>,
    hooks: Vec<signal_hook::SigId>,
}

impl Cancellation {
    fn new() -> Result<Self, String> {
        let interrupted = Arc::new(AtomicBool::new(false));
        let mut cancel = Self {
            interrupted,
            hooks: Vec::with_capacity(3),
        };
        for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
            let id = signal_hook::flag::register(signal, Arc::clone(&cancel.interrupted))
                .map_err(|_| "无法准备订阅中断恢复。")?;
            cancel.hooks.push(id);
        }
        Ok(cancel)
    }

    fn check(&self) -> Result<(), String> {
        if self.interrupted.load(Ordering::Relaxed) {
            Err("订阅操作已中断。".into())
        } else {
            Ok(())
        }
    }
}

impl Drop for Cancellation {
    fn drop(&mut self) {
        for hook in self.hooks.drain(..) {
            signal_hook::low_level::unregister(hook);
        }
    }
}
