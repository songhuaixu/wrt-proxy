use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{Environment, PROFILE_FILES, TempFile};

const PROFILES: &str = "profiles";

pub(super) struct Backup {
    pub(super) dir: PathBuf,
    pub(super) keep: bool,
    inactive_profile: Option<String>,
}

impl Backup {
    pub(super) fn create(env: &Environment<'_>) -> Result<Self, String> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = env.root.join("tmp");
        let error = "无法创建订阅备份。";
        for _ in 0..32 {
            let path = root.join(format!(
                "wrt-proxy-subscription.{}.{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {
                    let backup = Self {
                        dir: path,
                        keep: false,
                        inactive_profile: None,
                    };
                    for (original, name) in targets(env) {
                        if name == "config.json" || original.is_file() {
                            fs::copy(original, backup.path(name)).map_err(|_| error)?;
                        }
                    }
                    return Ok(backup);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err(error.into()),
            }
        }
        Err(error.into())
    }

    pub(super) fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    pub(super) fn snapshot_profile(&mut self, env: &Environment<'_>, name: &str) -> io::Result<()> {
        fs::create_dir(self.path(PROFILES))?;
        for (original, old) in self.profile_paths(env, name) {
            match original.symlink_metadata() {
                Ok(metadata) if metadata.is_file() => {
                    // Profile writes replace whole files, so the hard link keeps the old contents.
                    if fs::hard_link(&original, &old).is_err() {
                        fs::copy(original, old)?;
                    }
                }
                Ok(_) => return Err(io::ErrorKind::InvalidInput.into()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        self.inactive_profile = Some(name.into());
        Ok(())
    }

    pub(super) fn restore_profile(&self, env: &Environment<'_>) -> bool {
        let Some(name) = &self.inactive_profile else {
            return true;
        };
        let mut restored = true;
        for (target, old) in self.profile_paths(env, name) {
            let result = if old.is_file() {
                match fs::rename(&old, &target) {
                    Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
                        replace(&old, &target)
                    }
                    result => result,
                }
            } else {
                remove_if_exists(&target)
            };
            restored &= result.is_ok();
        }
        restored
    }

    fn profile_paths(&self, env: &Environment<'_>, name: &str) -> [(PathBuf, PathBuf); 3] {
        let directory = self.path(PROFILES);
        PROFILE_FILES.map(|extension| {
            (
                env.profile_file(name, extension),
                directory.join(format!("{name}.{extension}")),
            )
        })
    }

    pub(super) fn restore(&self, env: &Environment<'_>) -> bool {
        let mut restored = true;
        for (target, name) in targets(env) {
            let old = self.path(name);
            let result = if old.is_file() {
                if name != "primary.yaml" && files_equal(&old, target).unwrap_or(false) {
                    Ok(())
                } else {
                    replace(&old, target)
                }
            } else if name != "config.json" {
                remove_if_exists(target)
            } else {
                Err(io::Error::from(io::ErrorKind::NotFound))
            };
            restored &= result.is_ok();
        }
        restored
    }
}

fn targets<'a>(env: &'a Environment<'_>) -> [(&'a Path, &'static str); 4] {
    [
        (&env.base, "config.json"),
        (&env.runtime, "runtime.json"),
        (&env.cache, "primary.yaml"),
        (&env.current, "active"),
    ]
}

impl Drop for Backup {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

pub(super) fn replace(from: &Path, to: &Path) -> io::Result<()> {
    let mut input = File::open(from)?;
    let mut stage = private_stage(to)?;
    io::copy(&mut input, stage.file())?;
    stage
        .file()
        .set_permissions(input.metadata()?.permissions())?;
    fs::rename(stage.path(), to)
}

pub(super) fn write_private(to: &Path, content: &[u8]) -> io::Result<()> {
    let mut stage = private_stage(to)?;
    stage.file().write_all(content)?;
    fs::rename(stage.path(), to)
}

fn private_stage(to: &Path) -> io::Result<TempFile> {
    let parent = to.parent().ok_or(io::ErrorKind::InvalidInput)?;
    TempFile::new(parent, ".subscription.")
}

pub(super) fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn files_equal(first: &Path, second: &Path) -> io::Result<bool> {
    let (mut first, mut second) = (File::open(first)?, File::open(second)?);
    let mut remaining = first.metadata()?.len();
    if second.metadata()?.len() != remaining {
        return Ok(false);
    }
    let (mut a, mut b) = ([0; 8192], [0; 8192]);
    while remaining > 0 {
        let size = remaining.min(a.len() as u64) as usize;
        first.read_exact(&mut a[..size])?;
        second.read_exact(&mut b[..size])?;
        if a[..size] != b[..size] {
            return Ok(false);
        }
        remaining -= size as u64;
    }
    Ok(true)
}
