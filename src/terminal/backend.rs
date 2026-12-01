use std::borrow::Cow;
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

use alacritty_terminal::event::{Event, EventListener, Notify, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, Msg, Notifier, State};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config, SEMANTIC_ESCAPE_CHARS, Term};
use alacritty_terminal::tty::{self, Pty};
use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};

use crate::process::KILL_DELAY;

const SCROLLBACK_LINES: usize = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridSize {
    pub lines: usize,
    pub columns: usize,
    pub cell_width: u16,
    pub cell_height: u16,
}

impl Default for GridSize {
    fn default() -> Self {
        Self {
            lines: 24,
            columns: 80,
            cell_width: 8,
            cell_height: 16,
        }
    }
}

impl GridSize {
    pub fn window_size(self) -> WindowSize {
        WindowSize {
            num_lines: self.lines as u16,
            num_cols: self.columns as u16,
            cell_width: self.cell_width,
            cell_height: self.cell_height,
        }
    }
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.lines
    }

    fn screen_lines(&self) -> usize {
        self.lines
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

#[derive(Clone)]
pub struct Listener {
    sender: UnboundedSender<Event>,
    child_exited: Arc<AtomicBool>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        if matches!(event, Event::ChildExit(_) | Event::Exit) {
            self.child_exited.store(true, Ordering::SeqCst);
        }
        self.sender.unbounded_send(event).ok();
    }
}

pub type TermLock = Arc<FairMutex<Term<Listener>>>;
type IoThread = JoinHandle<(EventLoop<Pty, Listener>, State)>;

pub struct Backend {
    term: TermLock,
    notifier: Notifier,
    child_pid: libc::pid_t,
    child_exited: Arc<AtomicBool>,
    io_thread: Option<IoThread>,
    size: GridSize,
}

impl Backend {
    pub fn spawn(
        shell: Option<tty::Shell>,
        working_directory: PathBuf,
        env: HashMap<String, String>,
    ) -> io::Result<(Self, UnboundedReceiver<Event>)> {
        let size = GridSize::default();
        let options = tty::Options {
            shell,
            working_directory: Some(working_directory),
            drain_on_exit: true,
            env: shell_env(env),
        };
        let pty = tty::new(&options, size.window_size(), 0)?;
        let child_pid = pty.child().id() as libc::pid_t;

        let (sender, events) = mpsc::unbounded();
        let listener = Listener {
            sender,
            child_exited: Arc::new(AtomicBool::new(false)),
        };
        let config = Config {
            scrolling_history: SCROLLBACK_LINES,
            semantic_escape_chars: format!("{SEMANTIC_ESCAPE_CHARS}\u{2500}"),
            ..Config::default()
        };
        let term = Arc::new(FairMutex::new(Term::new(config, &size, listener.clone())));
        let child_exited = listener.child_exited.clone();
        let event_loop = EventLoop::new(term.clone(), listener, pty, options.drain_on_exit, false)?;
        let notifier = Notifier(event_loop.channel());
        let io_thread = event_loop.spawn();

        let backend = Self {
            term,
            notifier,
            child_pid,
            child_exited,
            io_thread: Some(io_thread),
            size,
        };
        Ok((backend, events))
    }

    pub fn term(&self) -> &TermLock {
        &self.term
    }

    pub fn size(&self) -> GridSize {
        self.size
    }

    pub fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        self.notifier.notify(bytes);
    }

    pub fn resize(&mut self, size: GridSize) {
        if size == self.size {
            return;
        }
        self.size = size;
        if let Err(err) = self.notifier.0.send(Msg::Resize(size.window_size())) {
            log::debug!("failed to resize pty: {err}");
        }
        self.term.lock().resize(size);
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        if let Err(err) = self.notifier.0.send(Msg::Shutdown) {
            log::debug!("failed to shut down pty event loop: {err}");
        }
        let Some(io_thread) = self.io_thread.take() else {
            return;
        };
        let child_pid = self.child_pid;
        let child_exited = self.child_exited.clone();
        thread::spawn(move || {
            if !child_exited.load(Ordering::SeqCst) {
                unsafe { libc::killpg(child_pid, libc::SIGTERM) };
                thread::sleep(KILL_DELAY);
                if !child_exited.load(Ordering::SeqCst) {
                    unsafe { libc::kill(child_pid, libc::SIGKILL) };
                }
            }
            if io_thread.join().is_err() {
                log::error!("pty event loop thread panicked");
            }
        });
    }
}

pub fn shell_env(mut env: HashMap<String, String>) -> HashMap<String, String> {
    env.remove("SHLVL");
    if std::env::var("LANG").is_err() {
        env.entry("LANG".to_string())
            .or_insert_with(|| "en_US.UTF-8".to_string());
    }
    env.insert("TERM".to_string(), "xterm-256color".to_string());
    env.insert("COLORTERM".to_string(), "truecolor".to_string());
    env.insert("TERM_PROGRAM".to_string(), "rcs".to_string());
    env
}

pub fn command_input(command: &str) -> Vec<u8> {
    format!("{command}\n").into_bytes()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use alacritty_terminal::index::{Column, Point};
    use futures::channel::mpsc::TryRecvError;

    use super::*;

    fn sh(script: &str) -> (Backend, UnboundedReceiver<Event>) {
        let shell = tty::Shell::new("/bin/sh".into(), vec!["-c".into(), script.into()]);
        Backend::spawn(Some(shell), std::env::temp_dir(), HashMap::new()).unwrap()
    }

    fn events_until_exit(events: &mut UnboundedReceiver<Event>) -> Vec<Event> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut received = Vec::new();
        while Instant::now() < deadline {
            match events.try_recv() {
                Ok(event) => {
                    let exit = matches!(event, Event::Exit);
                    received.push(event);
                    if exit {
                        return received;
                    }
                }
                Err(TryRecvError::Closed) => return received,
                Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        panic!("terminal did not exit in time, got {received:?}");
    }

    fn screen_text(backend: &Backend) -> String {
        let term = backend.term().lock();
        let start = Point::new(term.topmost_line(), Column(0));
        let end = Point::new(term.bottommost_line(), term.last_column());
        term.bounds_to_string(start, end)
    }

    #[test]
    fn exiting_child_emits_child_exit_then_exit() {
        let (_backend, mut events) = sh("exit 0");

        let events = events_until_exit(&mut events);

        let child_exit = events.iter().find_map(|event| match event {
            Event::ChildExit(status) => Some(*status),
            _ => None,
        });
        assert!(child_exit.is_some_and(|status| status.success()));
        assert!(matches!(events.last(), Some(Event::Exit)));
    }

    #[test]
    fn written_command_reaches_the_shell() {
        let (backend, mut events) = sh("read line; echo \"got:$line\"");

        backend.write(command_input("hello"));
        events_until_exit(&mut events);

        assert!(screen_text(&backend).contains("got:hello"));
    }

    #[test]
    fn dropping_backend_kills_child_that_ignores_sigterm_and_sighup() {
        let (backend, _events) = sh("trap '' TERM HUP; while true; do sleep 1; done");
        let child_pid = backend.child_pid;
        std::thread::sleep(Duration::from_millis(200));

        drop(backend);

        let deadline = Instant::now() + Duration::from_secs(5);
        while unsafe { libc::kill(child_pid, 0) } == 0 {
            assert!(
                Instant::now() < deadline,
                "child {child_pid} is still alive"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn command_input_ends_with_newline() {
        assert_eq!(command_input("cargo test"), b"cargo test\n".to_vec());
    }

    #[test]
    fn shell_env_sets_terminal_variables_and_drops_shlvl() {
        let env = HashMap::from([
            ("SHLVL".to_string(), "3".to_string()),
            ("FOO".to_string(), "bar".to_string()),
        ]);

        let env = shell_env(env);

        assert_eq!(env.get("TERM").map(String::as_str), Some("xterm-256color"));
        assert_eq!(env.get("COLORTERM").map(String::as_str), Some("truecolor"));
        assert_eq!(env.get("TERM_PROGRAM").map(String::as_str), Some("rcs"));
        assert_eq!(env.get("FOO").map(String::as_str), Some("bar"));
        assert!(!env.contains_key("SHLVL"));
        assert!(env.contains_key("LANG") || std::env::var("LANG").is_ok());
    }
}
