//! Loopback stand-in for Mihomo's external controller, shared by the integration tests.
#![allow(dead_code)]

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// One request as it reached the controller.
#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    /// Path and query exactly as sent on the request line.
    pub target: String,
    pub authorization: Option<String>,
    pub content_type: Option<String>,
    pub body: String,
}

impl Request {
    pub fn line(&self) -> String {
        format!("{} {}", self.method, self.target)
    }
}

pub enum Reply {
    /// A status and a Content-Length framed body.
    Body(u16, Vec<u8>),
    /// A 200 with a chunked body, as Go's net/http frames longer responses.
    Chunked(Vec<u8>),
    /// Close the connection without answering.
    Close,
    /// Hold the connection without answering, then close it.
    Stall(Duration),
}

impl Reply {
    pub fn ok(body: impl Into<Vec<u8>>) -> Self {
        Self::Body(200, body.into())
    }

    pub fn status(code: u16) -> Self {
        Self::Body(code, Vec::new())
    }
}

type Handler = dyn Fn(&Request) -> Reply + Send + Sync;

/// Records every request. With a non-empty secret, a request without
/// `Authorization: Bearer <secret>` gets 401 and never reaches the handler.
pub struct Controller {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<Request>>>,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl Controller {
    pub fn start(
        secret: &str,
        handler: impl Fn(&Request) -> Reply + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let bearer = (!secret.is_empty()).then(|| format!("Bearer {secret}"));
        let handler: Arc<Handler> = Arc::new(handler);
        let accept = {
            let (requests, stop) = (requests.clone(), stop.clone());
            thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    let (requests, handler, bearer) =
                        (requests.clone(), handler.clone(), bearer.clone());
                    thread::spawn(move || {
                        let Some(request) = read_request(&stream) else {
                            return;
                        };
                        requests.lock().unwrap().push(request.clone());
                        let reply = if bearer.is_none_or(|bearer| {
                            request.authorization.as_deref() == Some(bearer.as_str())
                        }) {
                            handler(&request)
                        } else {
                            Reply::status(401)
                        };
                        // The client may hang up first, for example after an error status.
                        let _ = send(&stream, reply);
                    });
                }
            })
        };
        Self {
            address,
            requests,
            stop,
            accept: Some(accept),
        }
    }

    /// The `external-controller` value that points clients here.
    pub fn address(&self) -> String {
        self.address.to_string()
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address);
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

fn read_request(stream: &TcpStream) -> Option<Request> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let mut reader = BufReader::new(stream);
    let mut lines = (&mut reader).lines();
    let request_line = lines.next()?.ok()?;
    let mut words = request_line.split(' ');
    let (method, target) = (words.next()?.to_owned(), words.next()?.to_owned());
    let headers: Vec<(String, String)> = lines
        .map_while(Result::ok)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect();
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    if header("expect").is_some_and(|value| value.eq_ignore_ascii_case("100-continue")) {
        (&mut &*stream)
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .ok()?;
    }
    let length = header("content-length").map_or(Some(0), |value| value.parse().ok())?;
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some(Request {
        method,
        target,
        authorization: header("authorization"),
        content_type: header("content-type"),
        body: String::from_utf8(body).ok()?,
    })
}

fn send(mut stream: &TcpStream, reply: Reply) -> io::Result<()> {
    match reply {
        Reply::Body(code, body) => {
            write!(
                stream,
                "HTTP/1.1 {code} Mock\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )?;
            stream.write_all(&body)
        }
        Reply::Chunked(body) => {
            stream.write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )?;
            if !body.is_empty() {
                write!(stream, "{:x}\r\n", body.len())?;
                stream.write_all(&body)?;
                stream.write_all(b"\r\n")?;
            }
            stream.write_all(b"0\r\n\r\n")
        }
        Reply::Close => Ok(()),
        Reply::Stall(duration) => {
            thread::sleep(duration);
            Ok(())
        }
    }
}

/// The curl on the test runner's PATH, for stubs that hand controller requests to it.
pub fn system_curl() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|directory| directory.join("curl"))
        .find(|path| path.is_file())
        .expect("curl on PATH")
}
