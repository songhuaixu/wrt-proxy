use std::io::{self, IsTerminal, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use signal_hook::{SigId, consts::signal, flag, low_level};

use super::URL_MAX_BYTES;

pub(in crate::core) fn hidden_url() -> Result<Vec<u8>, String> {
    hidden_line("订阅 HTTP(S) URL：", "订阅地址")
}

pub(in crate::core) fn hidden_line(prompt: &str, field: &str) -> Result<Vec<u8>, String> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return Err(format!("请在交互式终端中输入{field}。"));
    }
    let cancelled = Cancellation::new()?;
    let mut echo = Echo::disable(stdin.as_raw_fd()).map_err(|_| "无法关闭终端回显。")?;
    eprint!("{prompt}");
    let _ = io::stderr().flush();
    let result = read_line(echo.fd, &cancelled.requested, field);
    echo.restore().map_err(|_| "无法恢复终端回显。")?;
    eprintln!();
    result
}

fn read_line(fd: RawFd, cancelled: &AtomicBool, field: &str) -> Result<Vec<u8>, String> {
    let error = || format!("未读取到{field}。");
    let mut source = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 256];
    while !cancelled.load(Ordering::Relaxed) {
        // SAFETY: source points to one writable pollfd with a live terminal descriptor.
        let available = unsafe { libc::poll(&mut source, 1, 100) };
        if available == 0 {
            continue;
        }
        if available < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error());
        }
        if source.revents & libc::POLLIN == 0 {
            return Err(error());
        }
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        // SAFETY: the terminal is readable and buffer has room for the requested bytes.
        let count = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if count < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if count <= 0 {
            return Err(error());
        }
        for &byte in &buffer[..count as usize] {
            if byte == b'\n' {
                bytes.push(byte);
                return Ok(bytes);
            }
            if bytes.len() == URL_MAX_BYTES {
                return Err(format!("{field}过长。"));
            }
            bytes.push(byte);
        }
    }
    Err(format!("已取消输入{field}。"))
}

struct Echo {
    fd: RawFd,
    mode: Option<libc::termios>,
}

impl Echo {
    fn disable(fd: RawFd) -> io::Result<Self> {
        let mut mode = MaybeUninit::uninit();
        // SAFETY: tcgetattr initializes termios on success and fd refers to stdin.
        if unsafe { libc::tcgetattr(fd, mode.as_mut_ptr()) } == -1 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: tcgetattr succeeded above.
        let mode = unsafe { mode.assume_init() };
        let mut hidden = mode;
        hidden.c_lflag &= !libc::ECHO;
        set_mode(fd, libc::TCSANOW, &hidden)?;
        Ok(Self {
            fd,
            mode: Some(mode),
        })
    }

    fn restore(&mut self) -> io::Result<()> {
        if let Some(mode) = self.mode {
            set_mode(self.fd, libc::TCSAFLUSH, &mode)?;
            self.mode = None;
        }
        Ok(())
    }
}

impl Drop for Echo {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

fn set_mode(fd: RawFd, action: libc::c_int, mode: &libc::termios) -> io::Result<()> {
    // SAFETY: mode holds initialized terminal attributes from this file descriptor.
    if unsafe { libc::tcsetattr(fd, action, mode) } == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

struct Cancellation {
    requested: Arc<AtomicBool>,
    hooks: Vec<SigId>,
}

impl Cancellation {
    fn new() -> Result<Self, String> {
        let mut guard = Self {
            requested: Arc::new(AtomicBool::new(false)),
            hooks: Vec::new(),
        };
        for signal in [signal::SIGHUP, signal::SIGINT, signal::SIGTERM] {
            guard.hooks.push(
                flag::register(signal, Arc::clone(&guard.requested))
                    .map_err(|_| "无法设置终端退出保护。")?,
            );
        }
        Ok(guard)
    }
}

impl Drop for Cancellation {
    fn drop(&mut self) {
        for hook in self.hooks.drain(..) {
            low_level::unregister(hook);
        }
    }
}
