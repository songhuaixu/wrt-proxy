use std::io::{self, BufRead, Read};

const HEADER_LIMIT: u64 = 8192;

pub(super) fn status(reader: &mut dyn BufRead) -> io::Result<u16> {
    status_line(reader).map(|(code, _)| code)
}

pub(super) fn status_line(reader: &mut dyn BufRead) -> io::Result<(u16, bool)> {
    let mut line = Vec::new();
    let mut words = read_line(reader, &mut line)?.split(|&byte| byte == b' ');
    let http11 = match words.next() {
        Some(b"HTTP/1.1") => true,
        Some(b"HTTP/1.0") => false,
        _ => return Err(invalid()),
    };
    let code = words.next().ok_or_else(invalid)?;
    if code.len() != 3 || !code.iter().all(u8::is_ascii_digit) {
        return Err(invalid());
    }
    Ok((number(code, 10)? as u16, http11))
}

pub(super) fn body(
    reader: &mut dyn BufRead,
    code: u16,
    limit: usize,
) -> io::Result<impl Read + '_> {
    framed_body(reader, code, limit, false).map(|(body, _)| body)
}

pub(super) fn framed_body(
    reader: &mut dyn BufRead,
    code: u16,
    limit: usize,
    mut reusable: bool,
) -> io::Result<(impl Read + '_, bool)> {
    let mut line = Vec::new();
    let mut length = None;
    let mut chunked = false;
    let mut headers = (&mut *reader).take(HEADER_LIMIT);
    loop {
        let line = read_line(&mut headers, &mut line)?;
        if line.is_empty() {
            break;
        }
        let colon = line
            .iter()
            .position(|&byte| byte == b':')
            .ok_or_else(invalid)?;
        let (key, raw) = line.split_at(colon);
        let value = raw[1..].trim_ascii();
        if key.eq_ignore_ascii_case(b"content-length") {
            if length.is_some() {
                return Err(invalid());
            }
            length = Some(number(value, 10)?);
        } else if key.eq_ignore_ascii_case(b"transfer-encoding") {
            if chunked || !value.eq_ignore_ascii_case(b"chunked") {
                return Err(invalid());
            }
            chunked = true;
        } else if key.eq_ignore_ascii_case(b"content-encoding")
            && !value.eq_ignore_ascii_case(b"identity")
        {
            return Err(invalid());
        } else if key.eq_ignore_ascii_case(b"connection") {
            reusable &= !value
                .split(|&byte| byte == b',')
                .any(|part| part.trim_ascii().eq_ignore_ascii_case(b"close"));
        }
    }
    if code == 204 {
        return Ok((Body::Length(reader.take(0)), false));
    }
    reusable &= chunked || length.is_some();
    match (chunked, length) {
        (true, None) => Ok(Body::Chunks(Chunks {
            reader: reader.take((limit as u64) * 2 + HEADER_LIMIT),
            remaining: 0,
            budget: limit,
            line,
            after_payload: false,
            done: false,
        })),
        (false, Some(n)) if n <= limit => Ok(Body::Length(reader.take(n as u64))),
        (false, None) => Ok(Body::Eof(reader.take(limit as u64 + 1))),
        (false, Some(_)) => Err(oversized()),
        _ => Err(invalid()),
    }
    .map(|body| (body, reusable))
}

enum Body<'a> {
    Length(io::Take<&'a mut dyn BufRead>),
    Eof(io::Take<&'a mut dyn BufRead>),
    Chunks(Chunks<'a>),
}

impl Read for Body<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        match self {
            Self::Length(reader) => {
                let n = reader.read(output)?;
                if n == 0 && reader.limit() != 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                Ok(n)
            }
            Self::Eof(reader) => {
                let n = reader.read(output)?;
                if reader.limit() == 0 {
                    return Err(oversized());
                }
                Ok(n)
            }
            Self::Chunks(reader) => reader.read(output),
        }
    }
}

struct Chunks<'a> {
    reader: io::Take<&'a mut dyn BufRead>,
    remaining: usize,
    budget: usize,
    line: Vec<u8>,
    after_payload: bool,
    done: bool,
}

impl Chunks<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.done {
            return Ok(0);
        }
        if self.remaining == 0 {
            if self.after_payload && !read_line(&mut self.reader, &mut self.line)?.is_empty() {
                return Err(invalid());
            }
            let size = read_line(&mut self.reader, &mut self.line)?;
            let size = number(
                size.split(|&byte| byte == b';')
                    .next()
                    .ok_or_else(invalid)?,
                16,
            )?;
            if size > self.budget {
                return Err(oversized());
            }
            if size == 0 {
                while !read_line(&mut self.reader, &mut self.line)?.is_empty() {}
                self.done = true;
                return Ok(0);
            }
            self.budget -= size;
            self.remaining = size;
            self.after_payload = true;
        }
        let count = self.remaining.min(output.len());
        let n = self.reader.read(&mut output[..count])?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.remaining -= n;
        Ok(n)
    }
}

fn read_line<'a>(input: &mut dyn BufRead, line: &'a mut Vec<u8>) -> io::Result<&'a [u8]> {
    line.clear();
    (&mut *input).take(HEADER_LIMIT).read_until(b'\n', line)?;
    line.strip_suffix(b"\r\n").ok_or_else(invalid)
}

fn number(bytes: &[u8], radix: u32) -> io::Result<usize> {
    let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
    usize::from_str_radix(text, radix).map_err(|_| invalid())
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn oversized() -> io::Error {
    io::ErrorKind::FileTooLarge.into()
}
