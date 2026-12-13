use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM, SIGWINCH};
use signal_hook::iterator::Signals;
use std::collections::VecDeque;
use std::io::{self, IsTerminal, Stdout};
use std::panic;
use std::process;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, SyncSender},
};
use std::thread::{self, JoinHandle};

use crate::app::{App, Effect, Input, Page};
use crate::backend::{Backend, Cancel, Failure, Kind, Query, Reply, Request};
use crate::view;

mod input;

type Screen = Terminal<CrosstermBackend<Stdout>>;

enum UiEvent {
    Key(KeyEvent),
    Paste(String),
    PasteTooLong,
    Resize,
    TerminalFailed(io::Error),
    Signal,
    Completed(usize, Result<Reply, Failure>),
}

struct Worker {
    kind: Kind,
    probe: bool,
    reader_cancelled: Arc<Cancel>,
    task: JoinHandle<()>,
}

#[derive(Default)]
struct Jobs {
    active: [Option<Worker>; 2],
    pending: VecDeque<Request>,
}

impl Jobs {
    fn cancel_reads(&self) {
        for worker in self.active.iter().flatten() {
            worker.reader_cancelled.cancel();
        }
    }

    fn replace(&mut self, requests: impl IntoIterator<Item = Request>) {
        self.cancel_reads();
        self.pending.clear();
        self.pending.extend(requests);
    }

    fn cancel_probe(&mut self) {
        self.pending.retain(|request| !request.is_probe());
        for worker in self.active.iter().flatten().filter(|worker| worker.probe) {
            worker.reader_cancelled.cancel();
        }
    }

    fn start(&mut self, backend: &Backend, sender: &SyncSender<UiEvent>) -> io::Result<()> {
        // Drain cancelled readers before starting replacements. The two slots
        // allow overview fields and an explicit node probe to advance independently.
        if self.active.iter().flatten().any(Worker::cancelled) {
            return Ok(());
        }
        for (slot, worker) in self.active.iter_mut().enumerate() {
            if worker.is_none()
                && let Some(request) = self.pending.pop_front()
            {
                *worker = Some(submit(backend, sender, slot, request)?);
            }
        }
        Ok(())
    }
}

impl Worker {
    fn cancelled(&self) -> bool {
        self.reader_cancelled.is_cancelled()
    }
}

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);

struct RestoreTerminal;

impl RestoreTerminal {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);
        Ok(Self)
    }
}

impl Drop for RestoreTerminal {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// Undoes the panel's terminal modes once, after a normal exit, an error, or a panic.
fn restore_terminal() {
    if TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            Show,
            LeaveAlternateScreen
        );
    }
}

/// Release builds abort on panic, so no destructor restores the terminal. Exiting here
/// also stops a debug build from drawing on after another thread panicked.
fn exit_on_panic() {
    let report = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        // Holding stdout keeps other threads from drawing after the restore.
        let _stdout = io::stdout().lock();
        restore_terminal();
        eprintln!("面板遇到内部错误，已退出。");
        report(info);
        process::exit(101);
    }));
}

pub(crate) fn run(backend: Backend) -> io::Result<()> {
    if !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "请在交互终端中打开面板。",
        ));
    }
    let signals = Signals::new([SIGHUP, SIGINT, SIGTERM, SIGWINCH])?;
    let signal_handle = signals.handle();
    let (sender, receiver) = mpsc::sync_channel(64);

    exit_on_panic();
    let terminal_modes = RestoreTerminal::enter()?;
    execute!(
        io::stdout(),
        EnterAlternateScreen,
        Hide,
        EnableBracketedPaste
    )?;
    let mut screen = Terminal::new(CrosstermBackend::new(io::stdout()))?;

    let signal_reader = signals_task(signals, sender.clone())?;
    let mut jobs = Jobs::default();
    let result = (|| {
        let input = input::InputTask::start(sender.clone())?;
        let result = event_loop(&mut screen, &backend, &sender, &receiver, &mut jobs);
        drop(receiver);
        input.stop();
        result
    })();
    drop(terminal_modes);
    signal_handle.close();
    let _ = signal_reader.join();
    jobs.cancel_reads();
    for worker in jobs.active.into_iter().flatten() {
        // Keep the child and its output pipes alive if the terminal closed during a write.
        let _ = worker.task.join();
    }
    result
}

fn signals_task(mut signals: Signals, sender: SyncSender<UiEvent>) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("terminal-signals".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            for signal in signals.forever() {
                let event = if signal == SIGWINCH {
                    UiEvent::Resize
                } else {
                    UiEvent::Signal
                };
                if sender.send(event).is_err() {
                    break;
                }
            }
        })
}

fn submit(
    backend: &Backend,
    sender: &SyncSender<UiEvent>,
    slot: usize,
    request: Request,
) -> io::Result<Worker> {
    let kind = request.kind();
    let probe = request.is_probe();
    let backend = backend.clone();
    let sender = sender.clone();
    let reader_cancelled = Arc::new(Cancel::default());
    let cancellation = Arc::clone(&reader_cancelled);
    let task = thread::Builder::new()
        .name("wrt-proxy-backend".into())
        .stack_size(512 * 1024)
        .spawn(move || {
            #[cfg(debug_assertions)]
            if std::env::var_os("WRT_PROXY_TEST_PANIC").is_some() {
                panic!("测试触发的后台线程 panic");
            }
            let result = backend.request_cancelable(request, &cancellation);
            let _ = sender.send(UiEvent::Completed(slot, result));
        })?;
    Ok(Worker {
        kind,
        probe,
        reader_cancelled,
        task,
    })
}

fn event_loop(
    screen: &mut Screen,
    backend: &Backend,
    sender: &SyncSender<UiEvent>,
    receiver: &Receiver<UiEvent>,
    jobs: &mut Jobs,
) -> io::Result<()> {
    let mut app = App::new(Page::Overview);
    let size = screen.size()?;
    app.groups.wide = view::wide(size.width, size.height);
    let mut effect = app.refresh();
    loop {
        match effect {
            Effect::None => {}
            Effect::Exit => return Ok(()),
            effect => {
                let mut detail_top = None;
                screen.draw(|frame| {
                    detail_top = view::render(frame, &app);
                })?;
                if let Some(top) = detail_top {
                    if let Some(details) = &mut app.details {
                        details.top = top;
                    } else if let Some(panel) = &mut app.subscription_details {
                        panel.top = top;
                    } else if let Some(offset) = &mut app.groups.detail_top {
                        *offset = top;
                    }
                }
                match effect {
                    Effect::CancelRead => jobs.replace([]),
                    Effect::LoadOverview => jobs.replace(
                        [Query::Dashboard, Query::VpnStatus, Query::ProxySelection]
                            .map(Request::Read),
                    ),
                    Effect::Submit(request) => jobs.replace([request]),
                    Effect::EnqueueProbe(request) => jobs.pending.push_back(request),
                    Effect::CancelProbe => jobs.cancel_probe(),
                    _ => {}
                }
            }
        }
        jobs.start(backend, sender)?;
        let Ok(event) = receiver.recv() else {
            return Ok(());
        };
        effect = match event {
            UiEvent::Completed(slot, reply) => {
                let completed = jobs.active[slot]
                    .take()
                    .expect("completion from the active worker");
                let cancelled = completed.cancelled();
                let _ = completed.task.join();
                if cancelled {
                    Effect::None
                } else {
                    app.completed(completed.kind, reply)
                }
            }
            UiEvent::Signal => app.input(Input::Quit),
            UiEvent::TerminalFailed(error) => return Err(error),
            UiEvent::Resize => {
                let size = screen.size()?;
                app.groups.wide = view::wide(size.width, size.height);
                Effect::Redraw
            }
            UiEvent::Key(key) => key_input(key, app.page, app.is_editing())
                .map_or(Effect::None, |input| app.input(input)),
            UiEvent::Paste(text) if app.is_editing() => app.input(Input::Paste(text)),
            UiEvent::PasteTooLong if app.is_editing() => app.input(Input::PasteTooLong),
            _ => Effect::None,
        };
    }
}

fn key_input(key: KeyEvent, page: Page, editing: bool) -> Option<Input> {
    if key.kind != KeyEventKind::Press {
        return None;
    }
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    if control {
        return match key.code {
            KeyCode::Char('c' | 'C') => Some(Input::Quit),
            _ => None,
        };
    }
    if editing {
        match key.code {
            KeyCode::Char(character) => return Some(Input::Character(character)),
            KeyCode::Backspace => return Some(Input::DeletePrevious),
            _ => {}
        }
    }
    Some(match key.code {
        KeyCode::Tab => Input::Visit(view::next_page(page, false)),
        KeyCode::BackTab => Input::Visit(view::next_page(page, true)),
        KeyCode::Up => Input::PreviousRow,
        KeyCode::Down => Input::NextRow,
        KeyCode::Left => Input::ColumnLeft,
        KeyCode::Right => Input::ColumnRight,
        KeyCode::PageUp => Input::PreviousBlock,
        KeyCode::PageDown => Input::NextBlock,
        KeyCode::Home => Input::FirstRow,
        KeyCode::End => Input::LastRow,
        KeyCode::Enter => Input::Enter,
        KeyCode::Esc => Input::Cancel,
        KeyCode::Char(digit @ '1'..='5') => {
            Input::Visit(view::page(usize::from(digit as u8 - b'1')))
        }
        KeyCode::Char('/') => Input::SearchNodes,
        KeyCode::Char('?') => Input::Help,
        KeyCode::Char('a' | 'A') if page == Page::Subscriptions => Input::AddSubscription,
        KeyCode::Char('d' | 'D') if page == Page::Subscriptions => Input::RemoveSubscription,
        KeyCode::Char('u' | 'U') if page == Page::Subscriptions => Input::UpdateSubscription,
        KeyCode::Char('g' | 'G') => Input::LocateNode,
        KeyCode::Char('h' | 'H') if page == Page::Diagnostics => Input::RouteHistory,
        KeyCode::Char('w' | 'W') if page == Page::Diagnostics => Input::WatchRoute,
        KeyCode::Char('b' | 'B') if page == Page::Nodes => Input::BrowseGroups,
        KeyCode::Char('l' | 'L') if page == Page::Nodes => Input::ProviderNodes,
        KeyCode::Char('i' | 'I') => Input::Details,
        KeyCode::Char('t' | 'T') => Input::Probe,
        KeyCode::Char('s' | 'S') => Input::SortNodes,
        KeyCode::Char('x' | 'X') if page == Page::Nodes => Input::ScoreNodes,
        KeyCode::Char('e' | 'E') if page == Page::Nodes => Input::RetryNodeScores,
        KeyCode::Char('j' | 'J') => Input::NextRow,
        KeyCode::Char('k' | 'K') => Input::PreviousRow,
        KeyCode::Char('n' | 'N') => Input::NextBlock,
        KeyCode::Char('p' | 'P') => Input::PreviousBlock,
        KeyCode::Char('v' | 'V') => Input::OpenVpn,
        KeyCode::Char('r' | 'R') => Input::Refresh,
        KeyCode::Char('q' | 'Q') => Input::Quit,
        _ => return None,
    })
}

#[cfg(test)]
mod tests;
