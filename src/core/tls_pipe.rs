use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

#[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
mod mbed;
mod trust;
pub(super) use trust::Trust;

pub(super) fn get<T>(
    trust: &Trust<'_>,
    origin: (&str, &str),
    path: &str,
    proxy: Option<&str>,
    stop: &AtomicBool,
    timeout: Duration,
    receive: impl FnOnce(&mut dyn BufRead) -> io::Result<T>,
) -> io::Result<T> {
    let (host, endpoint) = origin;
    let _slot = short_request_slot();
    let deadline = Instant::now() + timeout;
    let mut tls = TlsPipe::connect(trust, host, endpoint, proxy, stop)?;
    tls.send_get(host, path, false, deadline)?;
    receive(&mut tls.reader(deadline))
}

// Bound the daemon to one short request process while keeping WebSocket TLS
// available for chat, heartbeats and alert delivery.
pub(super) fn short_request_slot() -> MutexGuard<'static, ()> {
    static SLOT: Mutex<()> = Mutex::new(());
    SLOT.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) struct TlsPipe<'a> {
    child: Child,
    input: BufReader<ChildStdout>,
    output: ChildStdin,
    diagnostics: Option<BufReader<ChildStderr>>,
    stop: &'a AtomicBool,
}

impl<'a> TlsPipe<'a> {
    pub(super) fn connect(
        trust: &Trust<'_>,
        host: &str,
        endpoint: &str,
        proxy: Option<&str>,
        stop: &'a AtomicBool,
    ) -> io::Result<Self> {
        Self::spawn(trust, (host, endpoint), proxy, stop, false)
    }

    pub(super) fn spawn(
        trust: &Trust<'_>,
        origin: (&str, &str),
        proxy: Option<&str>,
        stop: &'a AtomicBool,
        observe_handshake: bool,
    ) -> io::Result<Self> {
        #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
        if let Some(command) = mbed::command(trust, origin, proxy) {
            let setup = Self::launch(command, stop, true).and_then(|mut tls| {
                let deadline = Instant::now() + Duration::from_millis(800);
                tls.await_marker(b"Setup: OK", deadline)?;
                tls.write_all(b"G", deadline)?;
                Ok(tls)
            });
            match setup {
                Ok(tls) => return Ok(tls),
                Err(error) => {
                    if stop.load(Ordering::Relaxed) {
                        return Err(error);
                    }
                }
            }
            // The worker cannot open a connection until the one-byte gate.
        }
        let (host, endpoint) = origin;
        let mut command = Command::new("openssl");
        command.args([
            "s_client",
            "-quiet",
            "-verify_return_error",
            "-verify_hostname",
            host,
            "-servername",
            host,
            "-connect",
            endpoint,
        ]);
        trust.configure(&mut command);
        if let Some(proxy) = proxy {
            command.args(["-proxy", proxy, "-ign_eof"]);
        } else {
            command.arg("-no_ign_eof");
        }
        if observe_handshake {
            command.arg("-brief");
        }
        Self::launch(command, stop, observe_handshake)
    }

    fn launch(mut command: Command, stop: &'a AtomicBool, diagnostics: bool) -> io::Result<Self> {
        let stderr = if diagnostics {
            Stdio::piped()
        } else {
            Stdio::null()
        };
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()?;
        let input = BufReader::with_capacity(4096, child.stdout.take().expect("piped TLS output"));
        let output = child.stdin.take().expect("piped TLS input");
        let diagnostics = child
            .stderr
            .take()
            .map(|pipe| BufReader::with_capacity(512, pipe));
        let tls = Self {
            child,
            input,
            output,
            diagnostics,
            stop,
        };
        nonblocking(tls.input.get_ref().as_raw_fd())?;
        nonblocking(tls.output.as_raw_fd())?;
        if let Some(pipe) = &tls.diagnostics {
            nonblocking(pipe.get_ref().as_raw_fd())?;
        }
        Ok(tls)
    }

    pub(super) fn reader(&mut self, deadline: Instant) -> impl BufRead + '_ {
        Reader {
            input: &mut self.input,
            stop: self.stop,
            deadline,
        }
    }

    pub(super) fn await_verification(&mut self, deadline: Instant) -> io::Result<()> {
        self.await_marker(b"Verification: OK", deadline)
    }

    fn await_marker(&mut self, expected: &[u8], deadline: Instant) -> io::Result<()> {
        let input = self.diagnostics.as_mut().expect("observed TLS stderr");
        marker(
            &mut Reader {
                input,
                stop: self.stop,
                deadline,
            },
            expected,
        )
    }

    pub(super) fn send_get(
        &mut self,
        host: &str,
        path: &str,
        keep_alive: bool,
        deadline: Instant,
    ) -> io::Result<()> {
        let connection = if keep_alive { "keep-alive" } else { "close" };
        self.write_all(
            format!(
                "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: wrt-proxy\r\nAccept-Encoding: identity\r\nConnection: {connection}\r\n\r\n"
            )
            .as_bytes(),
            deadline,
        )
    }

    pub(super) fn write_all(&mut self, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
        while !bytes.is_empty() {
            check_deadline(self.stop, deadline)?;
            match self.output.write(bytes) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(count) => bytes = &bytes[count..],
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    wait(self.output.as_raw_fd(), libc::POLLOUT, self.stop, deadline)?;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

impl Drop for TlsPipe<'_> {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn marker(input: &mut impl BufRead, expected: &[u8]) -> io::Result<()> {
    let mut input = input.take(8192);
    let mut line = Vec::new();
    while input.read_until(b'\n', &mut line)? != 0 {
        if line.trim_ascii() == expected {
            return Ok(());
        }
        line.clear();
    }
    Err(io::ErrorKind::ConnectionAborted.into())
}

#[cfg(test)]
#[test]
fn retains_prefetched_tls_diagnostics_after_the_setup_gate() {
    let mut diagnostics = BufReader::new(&b"Setup: OK\nVerification: OK\n"[..]);
    marker(&mut diagnostics, b"Setup: OK").unwrap();
    marker(&mut diagnostics, b"Verification: OK").unwrap();
}

struct Reader<'a, R> {
    input: &'a mut BufReader<R>,
    stop: &'a AtomicBool,
    deadline: Instant,
}

impl<R: Read + AsRawFd> Read for Reader<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            check_deadline(self.stop, self.deadline)?;
            match self.input.read(out) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    wait(
                        self.input.get_ref().as_raw_fd(),
                        libc::POLLIN,
                        self.stop,
                        self.deadline,
                    )?;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }
}

impl<R: Read + AsRawFd> BufRead for Reader<'_, R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        check_deadline(self.stop, self.deadline)?;
        if self.input.buffer().is_empty() {
            wait(
                self.input.get_ref().as_raw_fd(),
                libc::POLLIN,
                self.stop,
                self.deadline,
            )?;
        }
        self.input.fill_buf()
    }

    fn consume(&mut self, n: usize) {
        self.input.consume(n);
    }
}

fn nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: fd belongs to the child pipe and is live for both calls.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn check_deadline(stop: &AtomicBool, deadline: Instant) -> io::Result<()> {
    if stop.load(Ordering::Relaxed) {
        // Read helpers retry Interrupted. Shutdown must end the operation.
        Err(io::Error::from(io::ErrorKind::ConnectionAborted))
    } else if Instant::now() >= deadline {
        Err(io::Error::from(io::ErrorKind::TimedOut))
    } else {
        Ok(())
    }
}

fn wait(fd: RawFd, events: libc::c_short, stop: &AtomicBool, deadline: Instant) -> io::Result<()> {
    let mut pollfd = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    loop {
        check_deadline(stop, deadline)?;
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .clamp(1, 1000) as i32;
        // SAFETY: pollfd is initialized and writable for this call.
        let ready = unsafe { libc::poll(&mut pollfd, 1, timeout) };
        if ready > 0 {
            return Ok(());
        }
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}
