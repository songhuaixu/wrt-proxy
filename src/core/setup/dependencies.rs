use std::fs::{self, DirBuilder};
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::{SAVE_ERROR, draft_for, install_script, missing, publish, refresh_script};
use crate::core::router::TempFile;

const FETCH_ERROR: &str = "无法获取初始化依赖，请检查网络或 --offline 目录。";
const HASH_ERROR: &str = "初始化依赖 SHA-256 校验失败。";
const RULE_ERROR: &str = "无法生成国内 IPv4 规则。";
const ENGINE_ERROR: &str = "无法解压 Mihomo，请检查 gzip 和剩余空间。";
const REFRESH_ERROR: &str = "无法更新 Mihomo 服务脚本，设备流量统计暂不可用。";
const SERVICE: &[u8] = include_bytes!("mihomo-lite.init");
/// The service script releases before the usage sampler installed.
const FIRST_SERVICE: &[u8] = include_bytes!("mihomo-lite.v1.init");
const MANAGED: &[u8] = b"#!/bin/sh /etc/rc.common\n# wrt-proxy mihomo-lite managed\n";
const ENGINE: Asset = Asset {
    url: "https://github.com/MetaCubeX/mihomo/releases/download/v1.19.34/mihomo-linux-armv7-v1.19.34.gz",
    sha256: b"aa5e51572e29ce22ace7b6e28e611e1f1f635210d76420d161ce12a5431bf93e",
    bytes: 21_048_350,
};
const CHINA: Asset = Asset {
    url: "https://raw.githubusercontent.com/gaoyifan/china-operator-ip/6814ee872bf9a2ef2a84ce4065595e5a60d65dcf/china.txt",
    sha256: b"f874a5dc5a0197802053bd563c08dde8bafacb95f206731ace5c55a45cc5f80d",
    bytes: 64_574,
};

struct Asset {
    url: &'static str,
    sha256: &'static [u8],
    bytes: u64,
}

pub(super) struct Paths {
    engine: PathBuf,
    service: PathBuf,
    rules: PathBuf,
}

impl Paths {
    pub(super) fn new(root: &Path) -> Self {
        Self {
            engine: root.join("usr/bin/mihomo"),
            service: root.join("etc/init.d/mihomo-lite"),
            rules: root.join("etc/mihomo/china4.nft"),
        }
    }

    pub(super) fn missing(&self) -> Result<[bool; 3], String> {
        Ok([
            missing(&self.engine, true)?,
            missing(&self.service, true)?,
            missing(&self.rules, false)?,
        ])
    }

    pub(super) fn prepare(&self, root: &Path, offline: Option<&Path>) -> Result<(), String> {
        let [engine, service, rules] = self.missing()?;
        if engine && root == Path::new("/") && !cfg!(all(target_os = "linux", target_arch = "arm"))
        {
            return Err("自动安装内核仅支持 OpenWrt ARMv7。".into());
        }
        if rules {
            let dir = self.rules.parent().ok_or(SAVE_ERROR)?;
            DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(dir)
                .map_err(|_| SAVE_ERROR)?;
            println!("正在准备国内 IPv4 规则。");
            let input = CHINA.fetch(root, offline)?;
            let cidrs = fs::read_to_string(input.path()).map_err(|_| RULE_ERROR)?;
            let mut draft = draft_for(&self.rules)?;
            writeln!(
                draft.file(),
                "define CHINA4 = {{ {} }}",
                cidrs.trim_end().replace('\n', ", ")
            )
            .map_err(|_| RULE_ERROR)?;
            publish(&mut draft, &self.rules, 0o600)?;
        }
        if engine {
            println!("正在准备 Mihomo ARMv7 v1.19.34。");
            let input = ENGINE.fetch(root, offline)?;
            let mut draft = draft_for(&self.engine)?;
            let output = draft.file().try_clone().map_err(|_| SAVE_ERROR)?;
            if !Command::new("gzip")
                .arg("-dc")
                .arg(input.path())
                .stdout(output)
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
                || draft.file().metadata().map_err(|_| ENGINE_ERROR)?.len() != 56_098_942
            {
                return Err(ENGINE_ERROR.into());
            }
            publish(&mut draft, &self.engine, 0o755)?;
        }
        if service {
            install_script(&self.service, SERVICE)?;
        }
        Ok(())
    }

    /// Brings a service script this tool installed up to date. A missing, current or
    /// hand-written script stays as it is.
    pub(super) fn refresh_service(&self) -> Result<(), String> {
        refresh_script(
            &self.service,
            SERVICE,
            written_by_older_release,
            REFRESH_ERROR,
        )
    }
}

/// A script with the marker, or the first script as released or as the installer left it
/// after pointing it at the runtime config of the new name.
fn written_by_older_release(installed: &[u8]) -> bool {
    installed.starts_with(MANAGED)
        || installed == FIRST_SERVICE
        || std::str::from_utf8(FIRST_SERVICE).is_ok_and(|first| {
            installed
                == first
                    .replace(
                        "/var/run/asus-proxy/config.json",
                        "/var/run/wrt-proxy/config.json",
                    )
                    .as_bytes()
        })
}

impl Asset {
    fn fetch(&self, root: &Path, offline: Option<&Path>) -> Result<TempFile, String> {
        let mut draft =
            TempFile::new(&root.join("tmp"), ".wrt-proxy-download").map_err(|_| SAVE_ERROR)?;
        let mut command = if let Some(dir) = offline {
            let name = self.url.rsplit('/').next().ok_or(FETCH_ERROR)?;
            let mut cmd = Command::new("head");
            cmd.arg("-c")
                .arg((self.bytes + 1).to_string())
                .arg(dir.join(name));
            cmd
        } else {
            let mut cmd = Command::new("curl");
            cmd.args([
                "-q",
                "-fLsS",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--max-redirs",
                "4",
                "--connect-timeout",
                "10",
                "--max-time",
                "240",
                "--max-filesize",
            ])
            .arg(self.bytes.to_string())
            .arg(self.url);
            cmd
        };
        let output = draft.file().try_clone().map_err(|_| SAVE_ERROR)?;
        if !command
            .stdin(Stdio::null())
            .stdout(output)
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
        {
            return Err(FETCH_ERROR.into());
        }
        if draft.file().metadata().map_err(|_| HASH_ERROR)?.len() != self.bytes
            || !Command::new("sha256sum")
                .arg(draft.path())
                .stderr(Stdio::null())
                .output()
                .is_ok_and(|output| {
                    output.status.success()
                        && output.stdout.split(|byte| *byte == b' ').next() == Some(self.sha256)
                })
        {
            return Err(HASH_ERROR.into());
        }
        Ok(draft)
    }
}
