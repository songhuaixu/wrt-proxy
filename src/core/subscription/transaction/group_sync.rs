use std::fs;

use super::{
    Backup, Cancellation, Controller, Environment, TempFile, active_profile, read_config,
    read_fixed, replace, verify_proxy, write_json,
};
use crate::core::subscription::groups;

const RUNTIME: &str = "无法更新订阅分组的运行配置。";

pub(super) struct Staged {
    file: Option<TempFile>,
    count: usize,
}

impl Staged {
    pub(super) fn publish(self, env: &Environment<'_>) -> Result<bool, String> {
        if let Some(file) = self.file {
            fs::rename(file.path(), &env.runtime).map_err(|_| RUNTIME)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

pub(super) fn stage(env: &Environment<'_>) -> Result<Staged, String> {
    if !env.runtime.is_file() {
        return Ok(Staged {
            file: None,
            count: 0,
        });
    }
    let mut runtime = read_config(&env.runtime)?;
    let base = read_config(&env.base)?;
    let listeners = runtime.get("listeners").cloned();
    let previous = runtime
        .as_object_mut()
        .ok_or(RUNTIME)?
        .remove("proxy-groups");
    let count = groups::apply(&mut runtime, base.get("proxy-groups"), Some(&env.cache))?;
    crate::core::nodes::scores::configure(&mut runtime);
    if previous.as_ref() == runtime.get("proxy-groups")
        && listeners.as_ref() == runtime.get("listeners")
    {
        return Ok(Staged { file: None, count });
    }

    let mut candidate = temp(env)?;
    write_json(candidate.file(), &runtime)?;
    if !env.validate(candidate.path()) {
        return Err("Mihomo 分组运行配置校验失败。".into());
    }
    Ok(Staged {
        file: Some(candidate),
        count,
    })
}

pub(super) fn sync(env: &Environment<'_>) -> Result<usize, String> {
    if !env.runtime.is_file() || !super::running() {
        return Err("请先启用分流再同步订阅分组。".into());
    }
    if !active_profile(&env.current)?.ready {
        return Err("当前订阅等待刷新，请先更新订阅。".into());
    }
    let cancel = Cancellation::new()?;
    let staged = stage(env)?;
    let count = staged.count;
    if staged.file.is_none() {
        return Ok(count);
    }

    let controller =
        Controller::from_config(&env.base).map_err(|_| "无法读取 Mihomo 控制 API 配置。")?;
    let current_pin = read_fixed(&controller).map_err(|_| "无法读取 PROXY 节点选择。")?;
    let mut backup = Backup::create(env)?;
    cancel.check()?;
    staged.publish(env)?;
    let restart = || {
        env.restart(&controller)
            && (current_pin.is_empty()
                || read_fixed(&controller).is_ok_and(|pin| pin == current_pin)
                || controller.put_node(&current_pin).is_ok()
                    && read_fixed(&controller).is_ok_and(|pin| pin == current_pin))
            && verify_proxy()
    };
    if cancel.check().is_ok() && restart() && cancel.check().is_ok() {
        return Ok(count);
    }
    if replace(&backup.path("runtime.json"), &env.runtime).is_ok() && restart() {
        Err("订阅分组未能应用，已恢复原分流配置。".into())
    } else {
        backup.keep = true;
        Err(format!(
            "订阅分组未能应用，恢复失败，备份位于 {}。",
            backup.dir.display()
        ))
    }
}

fn temp(env: &Environment<'_>) -> Result<TempFile, String> {
    TempFile::new(env.runtime.parent().ok_or(RUNTIME)?, ".groups").map_err(|_| RUNTIME.into())
}
