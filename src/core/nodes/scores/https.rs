use std::io::{self, BufRead, Read};
use std::path::Path;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use super::Fetch;
use crate::core::http;
use crate::core::tls_pipe::{self, TlsPipe, Trust};

const MAX_BODY: usize = 65_536;
const HOST: &str = "ipinfo.cv";
const ENDPOINT: &str = "ipinfo.cv:443";
const PROXY: &str = "127.0.0.1:17989";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const QUICK_HANDSHAKE: Duration = Duration::from_millis(4250);
const REQUEST_GAP: Duration = Duration::from_millis(150);

pub(super) struct Client<'a> {
    trust: Trust<'a>,
    stop: &'a AtomicBool,
    trace: bool,
    short_handshake: bool,
}

impl<'a> Client<'a> {
    pub(super) fn new(
        certs: &'a Path,
        stop: &'a AtomicBool,
        trace: bool,
        short_handshake: bool,
    ) -> Self {
        Self {
            trust: Trust::system(certs),
            stop,
            trace,
            short_handshake,
        }
    }

    pub(super) fn node(&self) -> Node<'_, 'a> {
        Node {
            client: self,
            session: None,
        }
    }
}

pub(super) struct Node<'client, 'stop> {
    client: &'client Client<'stop>,
    session: Option<Session<'stop>>,
}

struct Session<'a> {
    tls: TlsPipe<'a>,
    _slot: MutexGuard<'static, ()>,
}

impl Node<'_, '_> {
    pub(super) fn fetch(&mut self, path: &str) -> Fetch {
        let earliest_http = Instant::now() + REQUEST_GAP;
        let kind = if path == "/ip" { "exit" } else { "snapshot" };
        // The node-scoped session carries the lock across both short GETs.
        let reused = self.session.is_some();
        let mut deadline = reused.then(|| earliest_http + REQUEST_TIMEOUT);
        let mut result = self.request(path, kind, earliest_http, &mut deadline);
        if reused && result.as_ref().is_err_and(closed_before_response) {
            self.session = None;
            result = self.request(path, kind, earliest_http, &mut deadline);
        }
        match result {
            Ok(response) => {
                if !response.reusable || kind == "snapshot" {
                    self.session = None;
                }
                response.fetch
            }
            Err(error) => {
                self.session = None;
                if error.kind() == io::ErrorKind::TimedOut {
                    Fetch::Timeout
                } else {
                    Fetch::Unavailable
                }
            }
        }
    }

    fn request(
        &mut self,
        path: &str,
        kind: &str,
        earliest_http: Instant,
        deadline: &mut Option<Instant>,
    ) -> io::Result<Response> {
        let reused = self.session.is_some();
        if self.session.is_none() {
            let slot = tls_pipe::short_request_slot();
            let start = Instant::now();
            let deadline = *deadline.get_or_insert(start.max(earliest_http) + REQUEST_TIMEOUT);
            if start >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let observe = self.client.trace || self.client.short_handshake;
            let handshake_deadline = if self.client.short_handshake {
                deadline.min(start + QUICK_HANDSHAKE)
            } else {
                deadline
            };
            let session = TlsPipe::spawn(
                &self.client.trust,
                (HOST, ENDPOINT),
                Some(PROXY),
                self.client.stop,
                observe,
            )
            .and_then(|mut tls| {
                if observe {
                    tls.await_verification(handshake_deadline)?;
                }
                Ok(Session { tls, _slot: slot })
            });
            self.timing(kind, "connect", false, start, &session);
            self.session = Some(session?);
        }
        let deadline = deadline.expect("request deadline");
        // The TLS worker can establish the connection during the existing HTTP
        // pacing window. The GET still waits for the same minimum gap.
        std::thread::sleep(earliest_http.saturating_duration_since(Instant::now()));
        let start = Instant::now();
        let session = self.session.as_mut().expect("opened score session");
        let result = session
            .tls
            .send_get(HOST, path, kind == "exit", deadline)
            .and_then(|()| {
                let mut reader = session.tls.reader(deadline);
                if reader.fill_buf()?.is_empty() {
                    return Err(io::ErrorKind::NotConnected.into());
                }
                decode(&mut reader)
            });
        self.timing(kind, "response", reused, start, &result);
        result
    }

    fn timing<T>(
        &self,
        kind: &str,
        stage: &str,
        reused: bool,
        start: Instant,
        result: &io::Result<T>,
    ) {
        if !self.client.trace {
            return;
        }
        let outcome = match result {
            Ok(_) => "ok",
            Err(error) if error.kind() == io::ErrorKind::TimedOut => "timeout",
            Err(error) if closed_before_response(error) => "closed",
            Err(_) => "error",
        };
        eprintln!(
            "wrt-score-timing {kind} {stage} {} {outcome} {}",
            u8::from(reused),
            start.elapsed().as_millis(),
        );
    }
}

fn closed_before_response(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::NotConnected
    )
}

struct Response {
    fetch: Fetch,
    reusable: bool,
}

fn decode(reader: &mut dyn BufRead) -> io::Result<Response> {
    let (status, http11) = http::status_line(reader)?;
    let fetch = match status {
        200 => {
            let mut content = String::new();
            let (mut body, reusable) = http::framed_body(reader, status, MAX_BODY, http11)?;
            body.read_to_string(&mut content)?;
            return Ok(Response {
                fetch: Fetch::Content(content),
                reusable,
            });
        }
        401 | 403 => Fetch::Blocked,
        404 => Fetch::Missing,
        429 => Fetch::Limited,
        _ => Fetch::Unavailable,
    };
    Ok(Response {
        fetch,
        reusable: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_complete_http_delimited_responses() {
        for body in [
            "Content-Length: 7\r\n\r\n8.8.8.8",
            "Transfer-Encoding: chunked\r\n\r\n4;q=1\r\n8.8.\r\n3\r\n8.8\r\n0\r\n\r\n",
            "Connection: close\r\n\r\n8.8.8.8",
        ] {
            let wire = format!("HTTP/1.1 200 OK\r\n{body}");
            assert!(
                matches!(decode(&mut wire.as_bytes()), Ok(Response { fetch: Fetch::Content(ip), .. }) if ip == "8.8.8.8")
            );
        }

        for invalid in [
            "Content-Length: 8\r\n\r\n8.8.8.8",
            "Content-Length: 65537\r\n\r\n",
            "Content-Length: 7\r\nTransfer-Encoding: chunked\r\n\r\n",
            "Transfer-Encoding: chunked\r\n\r\n4\r\nbad",
            "Content-Encoding: gzip\r\n\r\ncompressed",
        ] {
            let wire = format!("HTTP/1.1 200 OK\r\n{invalid}");
            assert!(decode(&mut wire.as_bytes()).is_err());
        }
    }

    #[test]
    fn stops_on_denials_or_rate_limits_before_reading_any_response_body() {
        assert!(matches!(
            decode(&mut b"HTTP/1.1 401 Unauthorized\r\n".as_slice()).map(|value| value.fetch),
            Ok(Fetch::Blocked)
        ));
        assert!(matches!(
            decode(&mut b"HTTP/1.1 403 Forbidden\r\n".as_slice()).map(|value| value.fetch),
            Ok(Fetch::Blocked)
        ));
        assert!(matches!(
            decode(&mut b"HTTP/1.1 429 Too Many Requests\r\n".as_slice()).map(|value| value.fetch),
            Ok(Fetch::Limited)
        ));
        assert!(matches!(
            decode(&mut b"HTTP/1.1 404 Missing\r\n".as_slice()).map(|value| value.fetch),
            Ok(Fetch::Missing)
        ));
    }

    #[test]
    fn keeps_only_complete_self_delimiting_http11_responses_open() {
        let mut responses = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n7\r\n8.8.8.8\r\n0\r\nX-Trailer: value\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: Keep-Alive, close\r\n\r\n{}".as_slice();
        let first = decode(&mut responses).unwrap();
        assert!(first.reusable && matches!(first.fetch, Fetch::Content(ip) if ip == "8.8.8.8"));
        let second = decode(&mut responses).unwrap();
        assert!(!second.reusable && matches!(second.fetch, Fetch::Content(json) if json == "{}"));
        for mut response in [
            b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\n{}".as_slice(),
            b"HTTP/1.1 200 OK\r\n\r\n{}".as_slice(),
        ] {
            assert!(!decode(&mut response).unwrap().reusable);
        }
    }
}
