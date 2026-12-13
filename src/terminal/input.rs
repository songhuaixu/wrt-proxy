use super::UiEvent;
use crate::commands::MAX_FIELD_BYTES;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::io;
use std::os::{fd::AsRawFd, unix::net::UnixStream};
use std::sync::mpsc::SyncSender;
use std::thread::{self, JoinHandle};

const ESC: u8 = 0x1b;
// Only a lone Escape is ambiguous. A recognized sequence can span reads.
const ESC_WAIT_MS: libc::c_int = 30;
const PASTE_END: &[u8] = b"\x1b[201~";
// As before, the app may strip a trailing CRLF before checking the field length.
const PASTE_LIMIT: usize = MAX_FIELD_BYTES + 2;

pub(super) struct InputTask {
    wake: UnixStream,
    thread: JoinHandle<()>,
}

impl InputTask {
    pub(super) fn start(sender: SyncSender<UiEvent>) -> io::Result<Self> {
        let (wake, stop) = UnixStream::pair()?;
        let thread = thread::Builder::new()
            .name("terminal-input".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                if let Err(error) = read_input(stop, &sender) {
                    let _ = sender.send(UiEvent::TerminalFailed(error));
                }
            })?;
        Ok(Self { wake, thread })
    }

    pub(super) fn stop(self) {
        drop(self.wake);
        let _ = self.thread.join();
    }
}

fn read_input(stop: UnixStream, sender: &SyncSender<UiEvent>) -> io::Result<()> {
    let mut fds = [
        libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: stop.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let mut bytes = [0u8; 1024];
    let mut decoder = Decoder::default();
    loop {
        let timeout = if matches!(decoder.keys, KeyBytes::Escape) {
            ESC_WAIT_MS
        } else {
            -1
        };
        // SAFETY: fds contains two initialized descriptors valid for the call.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready == 0 {
            decoder.keys = KeyBytes::Ground;
            if sender.send(UiEvent::Key(KeyCode::Esc.into())).is_err() {
                return Ok(());
            }
            continue;
        }
        if fds[1].revents != 0 {
            return Ok(());
        }
        // SAFETY: only this thread reads stdin and bytes is writable for bytes.len() bytes.
        let count = unsafe { libc::read(fds[0].fd, bytes.as_mut_ptr().cast(), bytes.len()) };
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "终端输入已关闭。",
            ));
        }
        if count < 0 {
            let error = io::Error::last_os_error();
            if matches!(
                error.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
            ) {
                continue;
            }
            return Err(error);
        }
        for &byte in &bytes[..count as usize] {
            if let Some(event) = decoder.push(byte)
                && sender.send(event).is_err()
            {
                return Ok(());
            }
        }
    }
}

#[derive(Default)]
struct Decoder {
    keys: KeyBytes,
    paste: Option<Paste>,
}

impl Decoder {
    fn push(&mut self, byte: u8) -> Option<UiEvent> {
        if let Some(paste) = &mut self.paste {
            return if paste.push(byte) {
                self.paste.take().map(Paste::finish)
            } else {
                None
            };
        }

        match &mut self.keys {
            KeyBytes::Ground => self.start_key(byte),
            KeyBytes::Escape => match byte {
                b'[' | b'O' => {
                    self.keys = KeyBytes::Sequence(Sequence::new(byte));
                    None
                }
                ESC => Some(UiEvent::Key(KeyCode::Esc.into())),
                _ => {
                    self.keys = KeyBytes::Ground;
                    self.start_key(byte)
                }
            },
            KeyBytes::Sequence(sequence) => {
                // The Linux console sends CSI [ A for F1. X10 mouse reports
                // follow CSI M with three data bytes. Neither maps to a TUI key.
                if sequence.prefix() == b"[" && matches!(byte, b'[' | b'M') {
                    self.keys = KeyBytes::Ignore(if byte == b'[' { 1 } else { 3 });
                    return None;
                }
                match byte {
                    ESC => self.keys = KeyBytes::Escape,
                    0x20..=0x3f => sequence.parameter(byte),
                    0x40..=0x7e => {
                        let prefix = sequence.prefix();
                        let key = decode_sequence(prefix, byte);
                        if prefix == b"[200" && byte == b'~' {
                            self.paste = Some(Paste::new());
                        }
                        self.keys = KeyBytes::Ground;
                        return key.map(UiEvent::Key);
                    }
                    _ => self.keys = KeyBytes::Ground,
                }
                None
            }
            KeyBytes::Ignore(left) => {
                *left -= 1;
                if *left == 0 {
                    self.keys = KeyBytes::Ground;
                }
                None
            }
            KeyBytes::Utf8 { bytes, len } => {
                bytes[*len] = byte;
                *len += 1;
                match std::str::from_utf8(&bytes[..*len]) {
                    Ok(text) => {
                        let character = text.chars().next()?;
                        self.keys = KeyBytes::Ground;
                        Some(UiEvent::Key(KeyCode::Char(character).into()))
                    }
                    Err(error) if error.error_len().is_none() => None,
                    Err(_) => {
                        self.keys = KeyBytes::Ground;
                        self.start_key(byte)
                    }
                }
            }
        }
    }

    fn start_key(&mut self, byte: u8) -> Option<UiEvent> {
        let key = match byte {
            ESC => {
                self.keys = KeyBytes::Escape;
                return None;
            }
            b'\x03' => KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            b'\r' => KeyCode::Enter.into(),
            b'\t' => KeyCode::Tab.into(),
            0x7f => KeyCode::Backspace.into(),
            b' '..=b'~' => KeyCode::Char(char::from(byte)).into(),
            0xc2..=0xf4 => {
                self.keys = KeyBytes::Utf8 {
                    bytes: [byte, 0, 0, 0],
                    len: 1,
                };
                return None;
            }
            _ => return None,
        };
        Some(UiEvent::Key(key))
    }
}

#[derive(Default)]
enum KeyBytes {
    #[default]
    Ground,
    Escape,
    Sequence(Sequence),
    Ignore(usize),
    Utf8 {
        bytes: [u8; 4],
        len: usize,
    },
}

struct Sequence {
    bytes: [u8; 32],
    len: usize,
}

impl Sequence {
    fn new(introducer: u8) -> Self {
        let mut bytes = [0; 32];
        bytes[0] = introducer;
        Self { bytes, len: 1 }
    }

    fn parameter(&mut self, byte: u8) {
        if let Some(slot) = self.bytes.get_mut(self.len) {
            *slot = byte;
            self.len += 1;
        }
    }

    fn prefix(&self) -> &[u8] {
        // Discard a long sequence through its final byte, which could be a shortcut.
        if self.len == self.bytes.len() {
            &[]
        } else {
            &self.bytes[..self.len]
        }
    }
}

fn decode_sequence(prefix: &[u8], last: u8) -> Option<KeyEvent> {
    let (&introducer, parameters) = prefix.split_first()?;
    let mut parameters = std::str::from_utf8(parameters).ok()?.split(';');
    let first = parameters.next()?;
    let mut modifiers_and_kind = parameters.next().unwrap_or("1").split(':');
    let mask = modifiers_and_kind
        .next()?
        .parse::<u8>()
        .ok()?
        .saturating_sub(1);
    let mut modifiers = KeyModifiers::empty();
    for (index, modifier) in [
        KeyModifiers::SHIFT,
        KeyModifiers::ALT,
        KeyModifiers::CONTROL,
        KeyModifiers::SUPER,
        KeyModifiers::HYPER,
        KeyModifiers::META,
    ]
    .into_iter()
    .enumerate()
    {
        modifiers.set(modifier, mask & (1 << index) != 0);
    }
    let kind = match modifiers_and_kind.next() {
        Some("2") => KeyEventKind::Repeat,
        Some("3") => KeyEventKind::Release,
        _ => KeyEventKind::Press,
    };
    let key = match (introducer, last) {
        (_, b'A') => KeyCode::Up,
        (_, b'B') => KeyCode::Down,
        (_, b'C') => KeyCode::Right,
        (_, b'D') => KeyCode::Left,
        (_, b'H') => KeyCode::Home,
        (_, b'F') => KeyCode::End,
        (b'[', b'Z') => {
            modifiers.insert(KeyModifiers::SHIFT);
            KeyCode::BackTab
        }
        (b'[', b'~') => match first {
            "1" | "7" => KeyCode::Home,
            "4" | "8" => KeyCode::End,
            "5" => KeyCode::PageUp,
            "6" => KeyCode::PageDown,
            _ => return None,
        },
        (b'[', b'u') => {
            let mut codepoints = first.split(':');
            let codepoint = codepoints.next()?.parse::<u32>().ok()?;
            if modifiers.contains(KeyModifiers::SHIFT)
                && let Some(shifted) = codepoints.next().and_then(|value| value.parse().ok())
            {
                KeyCode::Char(char::from_u32(shifted)?)
            } else {
                encoded_key(codepoint, modifiers)?
            }
        }
        _ => return None,
    };
    // A private CSI report can have the same final byte as an arrow.
    if last != b'u' && !first.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(KeyEvent::new_with_kind(key, modifiers, kind))
}

fn encoded_key(codepoint: u32, modifiers: KeyModifiers) -> Option<KeyCode> {
    Some(match codepoint {
        27 => KeyCode::Esc,
        13 | 57414 => KeyCode::Enter,
        9 if modifiers.contains(KeyModifiers::SHIFT) => KeyCode::BackTab,
        9 => KeyCode::Tab,
        127 => KeyCode::Backspace,
        57399..=57408 => KeyCode::Char(char::from(b'0' + (codepoint - 57399) as u8)),
        57409..=57413 => KeyCode::Char(char::from(b"./*-+"[(codepoint - 57409) as usize])),
        57415 => KeyCode::Char('='),
        57416 => KeyCode::Char(','),
        57417 => KeyCode::Left,
        57418 => KeyCode::Right,
        57419 => KeyCode::Up,
        57420 => KeyCode::Down,
        57421 => KeyCode::PageUp,
        57422 => KeyCode::PageDown,
        57423 => KeyCode::Home,
        57424 => KeyCode::End,
        57358..=57454 => return None,
        codepoint => KeyCode::Char(char::from_u32(codepoint)?),
    })
}

struct Paste {
    body: Option<Vec<u8>>,
    end_len: usize,
}

impl Paste {
    fn new() -> Self {
        Self {
            body: Some(Vec::with_capacity(PASTE_LIMIT)),
            end_len: 0,
        }
    }

    fn push(&mut self, byte: u8) -> bool {
        if byte == PASTE_END[self.end_len] {
            self.end_len += 1;
            return self.end_len == PASTE_END.len();
        }
        // A partial end marker belongs to the payload if it does not match.
        self.append(&PASTE_END[..self.end_len]);
        self.end_len = usize::from(byte == ESC);
        if self.end_len == 0 {
            self.append(&[byte]);
        }
        false
    }

    fn append(&mut self, bytes: &[u8]) {
        if let Some(body) = &mut self.body {
            if body.len() + bytes.len() > PASTE_LIMIT {
                // Keep recognizing the delimiter even after dropping all payload bytes.
                self.body = None;
            } else {
                body.extend_from_slice(bytes);
            }
        }
    }

    fn finish(self) -> UiEvent {
        let Some(body) = self.body else {
            return UiEvent::PasteTooLong;
        };
        let invalid = match String::from_utf8(body) {
            Ok(text) => return UiEvent::Paste(text),
            Err(invalid) => invalid,
        };
        let mut text = String::with_capacity(PASTE_LIMIT);
        for chunk in invalid.as_bytes().utf8_chunks() {
            let replacement = if chunk.invalid().is_empty() {
                ""
            } else {
                "�"
            };
            if text.len() + chunk.valid().len() + replacement.len() > PASTE_LIMIT {
                return UiEvent::PasteTooLong;
            }
            text.push_str(chunk.valid());
            text.push_str(replacement);
        }
        UiEvent::Paste(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(decoder: &mut Decoder, bytes: &[u8]) -> Vec<UiEvent> {
        bytes
            .iter()
            .filter_map(|&byte| decoder.push(byte))
            .collect()
    }

    #[test]
    fn paste_retains_only_the_field_limit_and_optional_crlf() {
        let mut decoder = Decoder::default();
        assert!(feed(&mut decoder, b"\x1b[20").is_empty());
        assert!(feed(&mut decoder, b"0~").is_empty());
        let text = format!("{}a\r\n", "密".repeat(MAX_FIELD_BYTES / 3));
        assert_eq!(text.len(), PASTE_LIMIT);
        assert!(feed(&mut decoder, text.as_bytes()).is_empty());
        assert!(feed(&mut decoder, b"\x1b[201").is_empty());
        assert!(matches!(
            feed(&mut decoder, b"~q").as_slice(),
            [UiEvent::Paste(paste), UiEvent::Key(key)]
                if paste == &text && key.code == KeyCode::Char('q')
        ));
    }

    #[test]
    fn overflow_drops_storage_and_consumes_payload_until_the_end_marker() {
        let mut decoder = Decoder::default();
        assert!(feed(&mut decoder, b"\x1b[200~").is_empty());
        assert!(feed(&mut decoder, &[b'x'; PASTE_LIMIT]).is_empty());
        assert!(feed(&mut decoder, b"\x1b[20x\r\x03q").is_empty());
        assert!(decoder.paste.as_ref().unwrap().body.is_none());
        assert!(feed(&mut decoder, &[b'x'; PASTE_LIMIT]).is_empty());
        assert!(matches!(
            feed(&mut decoder, b"\x1b[201~\r").as_slice(),
            [UiEvent::PasteTooLong, UiEvent::Key(key)] if key.code == KeyCode::Enter
        ));
    }

    #[test]
    fn false_end_marker_and_invalid_utf8_stay_in_the_paste() {
        let mut decoder = Decoder::default();
        assert!(matches!(
            feed(&mut decoder, b"\x1b[200~\x1b[20\xff\x1b[201~").as_slice(),
            [UiEvent::Paste(text)] if text == "\x1b[20�"
        ));
        assert!(feed(&mut decoder, b"\x1b[200~").is_empty());
        assert!(feed(&mut decoder, &[0xff; PASTE_LIMIT / 2]).is_empty());
        assert!(matches!(
            feed(&mut decoder, PASTE_END).as_slice(),
            [UiEvent::PasteTooLong]
        ));
    }

    #[test]
    fn decodes_split_unicode_and_common_terminal_keys() {
        let mut decoder = Decoder::default();
        let unicode = "密".as_bytes();
        assert!(feed(&mut decoder, &unicode[..1]).is_empty());
        let mut keys = feed(&mut decoder, &unicode[1..]);
        keys.extend(feed(
            &mut decoder,
            b"\t\x1b[Z\r\x7f\x1bOA\x1b[B\x1b[1;5D\x1b[1~\x1b[8~\x1b[5~\x1b[6~\x03",
        ));
        let codes: Vec<_> = keys
            .into_iter()
            .map(|event| match event {
                UiEvent::Key(key) => (key.code, key.modifiers.contains(KeyModifiers::CONTROL)),
                _ => panic!("expected a key"),
            })
            .collect();
        assert_eq!(
            codes,
            [
                (KeyCode::Char('密'), false),
                (KeyCode::Tab, false),
                (KeyCode::BackTab, false),
                (KeyCode::Enter, false),
                (KeyCode::Backspace, false),
                (KeyCode::Up, false),
                (KeyCode::Down, false),
                (KeyCode::Left, true),
                (KeyCode::Home, false),
                (KeyCode::End, false),
                (KeyCode::PageUp, false),
                (KeyCode::PageDown, false),
                (KeyCode::Char('c'), true),
            ]
        );
    }

    #[test]
    fn encoded_enter_release_and_repeat_keep_their_event_kind() {
        let mut decoder = Decoder::default();
        assert!(matches!(
            feed(&mut decoder, b"\x1b[13;1:2u\x1b[13;1:3u\x1b[99;5u").as_slice(),
            [UiEvent::Key(repeat), UiEvent::Key(release), UiEvent::Key(control)]
                if repeat.code == KeyCode::Enter && repeat.kind == KeyEventKind::Repeat
                && release.code == KeyCode::Enter && release.kind == KeyEventKind::Release
                && control.code == KeyCode::Char('c') && control.modifiers == KeyModifiers::CONTROL
        ));
    }

    #[test]
    fn unsupported_terminal_reports_and_long_sequences_do_not_leak_shortcuts() {
        let mut decoder = Decoder::default();
        assert!(feed(&mut decoder, b"\x1b[[A\x1b[Mqr5\x1b[?1;6c\x1b[").is_empty());
        assert!(feed(&mut decoder, &[b'2'; 256]).is_empty());
        assert!(matches!(
            feed(&mut decoder, b"rq").as_slice(),
            [UiEvent::Key(key)] if key.code == KeyCode::Char('q')
        ));
    }
}
