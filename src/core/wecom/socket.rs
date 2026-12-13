use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use sha1::{Digest, Sha1};

use crate::core::tls_pipe::{TlsPipe, Trust};

const HOST: &str = "openws.work.weixin.qq.com";
const MAX_FRAME: usize = 32 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const PROTOCOL: &str = "企微 WebSocket 协议响应无效。";

pub(super) struct Socket<'a> {
    tls: TlsPipe<'a>,
    random: File,
    fragment: Option<Vec<u8>>,
}

impl<'a> Socket<'a> {
    pub(super) fn connect(certs: &Path, stop: &'a AtomicBool) -> io::Result<Self> {
        let random = File::open("/dev/urandom")?;
        let mut socket = Self {
            tls: TlsPipe::connect(
                &Trust::system(certs),
                HOST,
                "openws.work.weixin.qq.com:443",
                None,
                stop,
            )?,
            random,
            fragment: None,
        };
        socket.upgrade()?;
        Ok(socket)
    }

    fn upgrade(&mut self) -> io::Result<()> {
        let mut nonce = [0; 16];
        self.random.read_exact(&mut nonce)?;
        let key = STANDARD.encode(nonce);
        let mut digest = Sha1::new();
        digest.update(key.as_bytes());
        digest.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        let accepted = STANDARD.encode(digest.finalize());
        let deadline = Instant::now() + Duration::from_secs(10);
        self.write_all(format!(
            "GET / HTTP/1.1\r\nHost: {HOST}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        ).as_bytes(), deadline)?;
        let mut header = Vec::new();
        while !header.ends_with(b"\r\n\r\n") {
            if header.len() == 8192 {
                return Err(protocol());
            }
            let mut byte = [0];
            self.read_exact(&mut byte, deadline)?;
            header.push(byte[0]);
        }
        let header = std::str::from_utf8(&header).map_err(|_| protocol())?;
        let mut lines = header.lines();
        if !lines.next().is_some_and(|line| {
            let mut fields = line.split_ascii_whitespace();
            fields.next() == Some("HTTP/1.1") && fields.next() == Some("101")
        }) {
            return Err(protocol());
        }
        let mut accept = None;
        let mut upgrade = false;
        let mut connection = false;
        for line in lines.take_while(|line| !line.is_empty()) {
            let (name, value) = line.split_once(':').ok_or_else(protocol)?;
            let value = value.trim();
            if name.eq_ignore_ascii_case("Sec-WebSocket-Accept") {
                if accept.replace(value).is_some() {
                    return Err(protocol());
                }
            } else if name.eq_ignore_ascii_case("Upgrade") {
                upgrade |= value.eq_ignore_ascii_case("websocket");
            } else if name.eq_ignore_ascii_case("Connection") {
                connection |= value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
            } else if name.eq_ignore_ascii_case("Sec-WebSocket-Extensions")
                || name.eq_ignore_ascii_case("Sec-WebSocket-Protocol")
            {
                return Err(protocol());
            }
        }
        if accept == Some(accepted.as_str()) && upgrade && connection {
            Ok(())
        } else {
            Err(protocol())
        }
    }

    pub(super) fn send(&mut self, text: &[u8]) -> io::Result<()> {
        self.frame(1, text)
    }

    fn frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        if payload.len() > MAX_FRAME {
            return Err(protocol());
        }
        let mut mask = [0; 4];
        self.random.read_exact(&mut mask)?;
        let mut bytes = Vec::with_capacity(payload.len() + 8);
        bytes.push(0x80 | opcode);
        if payload.len() < 126 {
            bytes.push(0x80 | payload.len() as u8);
        } else {
            bytes.push(0xfe);
            bytes.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        bytes.extend_from_slice(&mask);
        bytes.extend(
            payload
                .iter()
                .zip(mask.into_iter().cycle())
                .map(|(byte, mask)| byte ^ mask),
        );
        self.write_all(&bytes, Instant::now() + IO_TIMEOUT)
    }

    pub(super) fn receive(&mut self, deadline: Instant) -> io::Result<Option<Vec<u8>>> {
        while Instant::now() < deadline {
            let mut first = [0];
            match self.read_exact(&mut first, deadline) {
                Err(error) if error.kind() == io::ErrorKind::TimedOut => return Ok(None),
                result => result?,
            }
            let frame_deadline = Instant::now() + IO_TIMEOUT;
            let mut second = [0];
            self.read_exact(&mut second, frame_deadline)?;
            let finished = first[0] & 0x80 != 0;
            let opcode = first[0] & 0x0f;
            let length = second[0] & 0x7f;
            if first[0] & 0x70 != 0
                || second[0] & 0x80 != 0
                || opcode >= 8 && (!finished || length > 125)
            {
                return Err(protocol());
            }
            let length = match length {
                126 => {
                    let mut bytes = [0; 2];
                    self.read_exact(&mut bytes, frame_deadline)?;
                    let size = u16::from_be_bytes(bytes) as usize;
                    if !(126..=MAX_FRAME).contains(&size) {
                        return Err(protocol());
                    }
                    size
                }
                127 => return Err(protocol()),
                _ => length.into(),
            };
            let mut payload = vec![0; length];
            self.read_exact(&mut payload, frame_deadline)?;
            match opcode {
                0 => {
                    let partial = self.fragment.as_mut().ok_or_else(protocol)?;
                    if partial.len() + payload.len() > MAX_FRAME {
                        return Err(protocol());
                    }
                    partial.append(&mut payload);
                    if finished {
                        return Ok(self.fragment.take());
                    }
                }
                1 if self.fragment.is_none() && finished => return Ok(Some(payload)),
                1 if self.fragment.is_none() => self.fragment = Some(payload),
                8 => {
                    let _ = self.frame(8, &payload);
                    return Err(io::Error::from(io::ErrorKind::ConnectionAborted));
                }
                9 => self.frame(10, &payload)?,
                10 => {}
                _ => return Err(protocol()),
            }
        }
        Ok(None)
    }

    fn read_exact(&mut self, out: &mut [u8], deadline: Instant) -> io::Result<()> {
        self.tls.reader(deadline).read_exact(out)
    }

    fn write_all(&mut self, bytes: &[u8], deadline: Instant) -> io::Result<()> {
        self.tls.write_all(bytes, deadline)
    }
}

fn protocol() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, PROTOCOL)
}
