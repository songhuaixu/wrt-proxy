use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub(super) struct Lock {
    _file: File,
}

impl Lock {
    pub(super) fn exclusive(path: &Path, nonblocking: bool) -> io::Result<Self> {
        let file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let mode = libc::LOCK_EX | if nonblocking { libc::LOCK_NB } else { 0 };
        // SAFETY: file owns a valid descriptor for the duration of the lock.
        if unsafe { libc::flock(file.as_raw_fd(), mode) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { _file: file })
    }
}

pub(super) struct TempFile {
    path: PathBuf,
    file: File,
}

impl TempFile {
    pub(super) fn new(parent: &Path, prefix: &str) -> io::Result<Self> {
        let path = parent.join(format!("{prefix}.XXXXXX"));
        let mut bytes = CString::new(path.as_os_str().as_bytes())?.into_bytes_with_nul();
        // SAFETY: mkstemp writes the generated name into the valid mutable C string.
        let fd = unsafe { libc::mkstemp(bytes.as_mut_ptr().cast()) };
        if fd == -1 {
            return Err(io::Error::last_os_error());
        }
        bytes.pop();
        // SAFETY: mkstemp returned a new owned descriptor.
        let file = unsafe { File::from_raw_fd(fd) };
        let temp = Self {
            path: PathBuf::from(std::ffi::OsString::from_vec(bytes)),
            file,
        };
        // SAFETY: file remains open, and F_SETFD only changes its descriptor flags.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(temp)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn file(&mut self) -> &mut File {
        &mut self.file
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
