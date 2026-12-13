use std::io::{self, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use super::{Controller, MAX_RESPONSE_BYTES, ResponseError};
use crate::core::http;

impl Controller {
    /// Sends one request to the loopback controller and decodes a 2xx response body.
    pub(in crate::core) fn call<T>(
        &self,
        method: &str,
        path: &str,
        timeout: Duration,
        payload: Option<&[u8]>,
        decode: impl FnOnce(&mut dyn Read) -> Result<T, ResponseError>,
    ) -> Result<T, ResponseError> {
        self.exchange(method, path, timeout, payload, |code, body| {
            if (200..300).contains(&code) {
                decode(body)
            } else {
                Err(ResponseError::Http(code))
            }
        })
    }

    /// Sends one request and hands the status code and body of any response to `decode`.
    pub(in crate::core) fn exchange<T>(
        &self,
        method: &str,
        path: &str,
        timeout: Duration,
        payload: Option<&[u8]>,
        decode: impl FnOnce(u16, &mut dyn Read) -> Result<T, ResponseError>,
    ) -> Result<T, ResponseError> {
        let address: SocketAddr = self.address.parse().map_err(|_| ResponseError::Invalid)?;
        let deadline = Instant::now() + timeout;
        let socket = TcpStream::connect_timeout(&address, timeout).map_err(map_io)?;
        let mut stream = Connection { socket, deadline };
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
            self.address,
        );
        if !self.secret.is_empty() {
            use std::fmt::Write as _;
            write!(&mut request, "Authorization: Bearer {}\r\n", self.secret).expect("String");
        }
        if let Some(payload) = payload {
            use std::fmt::Write as _;
            write!(
                &mut request,
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            )
            .expect("String");
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).map_err(map_io)?;
        if let Some(payload) = payload {
            stream.write_all(payload).map_err(map_io)?;
        }
        let mut reader = BufReader::with_capacity(4096, stream);
        let code = http::status(&mut reader).map_err(map_io)?;
        let mut body =
            http::body(&mut reader, code, MAX_RESPONSE_BYTES as usize).map_err(map_io)?;
        let result = decode(code, &mut body);
        io::copy(&mut body, &mut io::sink()).map_err(map_io)?;
        result
    }
}

fn map_io(error: io::Error) -> ResponseError {
    if error.kind() == io::ErrorKind::FileTooLarge {
        ResponseError::TooLarge
    } else {
        ResponseError::Transport
    }
}

struct Connection {
    socket: TcpStream,
    deadline: Instant,
}

impl Connection {
    fn time_left(&self) -> io::Result<Option<Duration>> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            Err(io::ErrorKind::TimedOut.into())
        } else {
            Ok(Some(remaining))
        }
    }
}

impl Read for Connection {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.socket.set_read_timeout(self.time_left()?)?;
        self.socket.read(output)
    }
}

impl Write for Connection {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        self.socket.set_write_timeout(self.time_left()?)?;
        self.socket.write(input)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
