use std::fs::{self, DirBuilder, File, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};

use super::router::{Lock, TempFile};
use super::subscription::{primary_provider, read_config, read_submitted_url, valid_url};

mod dependencies;

const USAGE: &str = "用法：wrt-proxy setup [--check | --offline <资源目录>]";
const SAVE_ERROR: &str = "无法保存初始化文件，请检查权限和剩余空间。";
const INIT: &[u8] = include_bytes!("wrt-proxy.init");
/// The boot script before autostart off became a flag file: it cannot restore DNS at boot.
const FIRST_INIT: &[u8] = include_bytes!("wrt-proxy.v1.init");
const INIT_REFRESH_ERROR: &str = "无法更新 wrt-proxy 开机服务脚本。";

pub(super) fn run(root: &Path, args: &[&str]) -> Result<(), String> {
    let (check, offline) = match args {
        [] => (false, None),
        ["--check"] => (true, None),
        ["--offline", dir] => (false, Some(Path::new(dir))),
        ["-h" | "--help"] => {
            println!("{USAGE}");
            return Ok(());
        }
        _ => return Err(USAGE.into()),
    };
    let dir = root.join("etc/mihomo");
    let config = dir.join("config.json");
    let init = root.join("etc/init.d/wrt-proxy");
    let engine = root.join("usr/bin/mihomo");
    let dependencies = dependencies::Paths::new(root);
    let ready = || -> Result<(bool, bool), String> {
        let configured = !missing(&config, false)?;
        if configured {
            let mut existing = read_config(&config)?;
            if !primary_provider(&mut existing)?
                .get("url")
                .and_then(serde_json::Value::as_str)
                .is_some_and(valid_url)
            {
                return Err("现有配置缺少订阅地址。请使用 wrt-proxy subscription set。".into());
            }
        }
        Ok((configured, !missing(&init, true)?))
    };
    if ready()? != (true, true) || dependencies.missing()?.contains(&true) {
        if check {
            return Err("初始化尚未完成，请运行 wrt-proxy setup。".into());
        }
        let _lock = Lock::exclusive(&root.join("var/run/wrt-proxy-lifecycle.lock"), true)
            .map_err(|_| "已有分流或订阅操作正在运行。")?;
        let (configured, installed) = ready()?;
        if !configured {
            for path in [
                "var/run/wrt-proxy/active",
                "var/run/wrt-proxy/owned",
                "etc/mihomo/providers/primary.yaml",
                "etc/mihomo/subscriptions/active",
            ] {
                if !matches!(fs::symlink_metadata(root.join(path)), Err(error) if error.kind() == io::ErrorKind::NotFound)
                {
                    return Err("检测到已有分流或订阅数据，请先恢复原 Mihomo 配置。".into());
                }
            }
        }
        dependencies.prepare(root, offline)?;
        if !configured {
            initialize(&dir, &config, &engine)?;
        }
        if !installed {
            install_script(&init, INIT)?;
        }
    }
    println!("初始化就绪。启用分流前请运行 wrt-proxy check，检查通过后运行 wrt-proxy start。");
    Ok(())
}

/// Rewrites `/etc/init.d/mihomo-lite` when an older release of this tool installed it.
pub(super) fn refresh_service(root: &Path) -> Result<(), String> {
    dependencies::Paths::new(root).refresh_service()
}

/// Rewrites `/etc/init.d/wrt-proxy` when it is the first release's script, so a boot with
/// autostart off restores DNS. A missing, current or hand-edited script stays.
pub(super) fn refresh_boot_script(root: &Path) -> Result<(), String> {
    refresh_script(
        &root.join("etc/init.d/wrt-proxy"),
        INIT,
        |installed| installed == FIRST_INIT,
        INIT_REFRESH_ERROR,
    )
}

/// Replaces the script at `path` with `current` when `older` recognises it as one a previous
/// release wrote. A missing or current script stays as it is.
fn refresh_script(
    path: &Path,
    current: &[u8],
    older: impl FnOnce(&[u8]) -> bool,
    error: &str,
) -> Result<(), String> {
    let installed = match fs::read(path) {
        Ok(installed) => installed,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(error.into()),
    };
    if installed == current || !older(&installed) {
        return Ok(());
    }
    let mut draft = draft_for(path).map_err(|_| error)?;
    draft.file().write_all(current).map_err(|_| error)?;
    replace(&mut draft, path, 0o755).map_err(|_| error.into())
}

fn install_script(path: &Path, content: &[u8]) -> Result<(), String> {
    let mut draft = draft_for(path)?;
    draft.file().write_all(content).map_err(|_| SAVE_ERROR)?;
    publish(&mut draft, path, 0o755)
}

fn draft_for(path: &Path) -> Result<TempFile, String> {
    TempFile::new(path.parent().ok_or(SAVE_ERROR)?, ".wrt-proxy").map_err(|_| SAVE_ERROR.into())
}

fn missing(path: &Path, executable: bool) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Ok(_)
            if path.metadata().is_ok_and(|meta| {
                meta.is_file()
                    && meta.len() > 0
                    && (!executable || meta.permissions().mode() & 0o111 != 0)
            }) =>
        {
            Ok(false)
        }
        _ => Err(format!("无法使用现有文件 {}。", path.display())),
    }
}

fn initialize(dir: &Path, destination: &Path, engine: &Path) -> Result<(), String> {
    let input = super::cli::input::hidden_url()?;
    let url = read_submitted_url(input.as_slice())?;
    let mut secret = [0u8; 24];
    File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut secret))
        .map_err(|_| "无法生成控制器密钥。")?;
    let mut config: serde_json::Value =
        serde_json::from_str(include_str!("setup.json")).map_err(|_| "无法读取初始化模板。")?;
    config["secret"] = super::lower_hex(&secret).into();
    primary_provider(&mut config)?.insert("url".into(), url.into());
    let providers = dir.join("providers");
    match fs::symlink_metadata(&providers) {
        Ok(meta) if meta.is_dir() => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => DirBuilder::new()
            .mode(0o700)
            .create(&providers)
            .map_err(|_| SAVE_ERROR)?,
        _ => return Err(SAVE_ERROR.into()),
    }
    let mut draft = TempFile::new(dir, ".setup").map_err(|_| SAVE_ERROR)?;
    serde_json::to_writer(draft.file(), &config).map_err(|_| SAVE_ERROR)?;
    if !Command::new(engine)
        .arg("-t")
        .arg("-d")
        .arg(dir)
        .arg("-f")
        .arg(draft.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
    {
        return Err("Mihomo 配置校验失败，初始化配置未写入。".into());
    }
    publish(&mut draft, destination, 0o600)
}

fn publish(draft: &mut TempFile, destination: &Path, mode: u32) -> Result<(), String> {
    draft
        .file()
        .set_permissions(Permissions::from_mode(mode))
        .and_then(|()| draft.file().sync_all())
        .and_then(|()| fs::hard_link(draft.path(), destination))
        .map_err(|_| SAVE_ERROR.into())
}

fn replace(draft: &mut TempFile, destination: &Path, mode: u32) -> Result<(), String> {
    draft
        .file()
        .set_permissions(Permissions::from_mode(mode))
        .and_then(|()| draft.file().sync_all())
        .and_then(|()| fs::rename(draft.path(), destination))
        .map_err(|_| SAVE_ERROR.into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn default_exit_group_prefers_the_fastest_node_over_the_first_listed() {
        let template: serde_json::Value = serde_json::from_str(include_str!("setup.json")).unwrap();
        let groups = template["proxy-groups"].as_array().unwrap();
        let exit = groups
            .iter()
            .find(|group| group["name"] == "PROXY")
            .unwrap();
        assert_eq!(
            exit["type"], "url-test",
            "a fallback group takes the first listed node that passes a health check, however slow"
        );
        assert!(exit["tolerance"].as_u64().is_some_and(|ms| ms > 0));
    }
}
