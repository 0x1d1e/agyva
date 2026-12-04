use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::termios::{OptionalActions, Termios, tcgetattr, tcsetattr};
use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};

use super::super::ESCAPE_BYTE;
use crate::core::error::{Error, Result};

pub(super) const TICK: Duration = Duration::from_millis(10);
const INPUT_CAPACITY: usize = 16 * 1024;

pub(super) fn join_until(handle: JoinHandle<()>, start: Instant, timeout: Duration) {
    while !handle.is_finished() && start.elapsed() < timeout {
        thread::sleep(TICK);
    }
    if handle.is_finished() {
        let _ = handle.join();
    }
}

struct Nonblocking {
    saved: OFlags,
    file: File,
}

impl Nonblocking {
    fn open(fd: impl AsFd) -> io::Result<Self> {
        let file = File::from(rustix::io::fcntl_dupfd_cloexec(fd, 3)?);
        let saved = fcntl_getfl(&file)?;
        fcntl_setfl(&file, saved | OFlags::NONBLOCK)?;
        Ok(Self { saved, file })
    }
}

impl Drop for Nonblocking {
    fn drop(&mut self) {
        let _ = fcntl_setfl(&self.file, self.saved);
    }
}

#[derive(Default)]
pub(super) struct Input {
    active: bool,
    bytes: VecDeque<u8>,
    dropped: usize,
}

impl Input {
    pub(super) fn accept(&mut self, active: bool) {
        self.active = active;
        self.bytes.clear();
    }

    fn push(&mut self, bytes: &[u8]) {
        if self.active {
            let room = INPUT_CAPACITY - self.bytes.len();
            let kept = bytes.len().min(room);
            self.bytes.extend(&bytes[..kept]);
            self.dropped += bytes.len() - kept;
        }
    }

    /// Returns the bytes dropped since the last call, so an overflow episode
    /// is reported once.
    fn take_dropped(&mut self) -> usize {
        std::mem::take(&mut self.dropped)
    }

    pub(super) fn take(&mut self, buffer: &mut Vec<u8>) {
        buffer.extend(self.bytes.drain(..self.bytes.len().min(4096)));
    }
}

#[derive(Default)]
struct Signals(Vec<signal_hook::SigId>);

impl Drop for Signals {
    fn drop(&mut self) {
        for signal in self.0.drain(..) {
            signal_hook::low_level::unregister(signal);
        }
    }
}

struct RawMode {
    saved: Termios,
    tty: File,
}

impl RawMode {
    fn enter(tty: File) -> io::Result<Self> {
        let saved = tcgetattr(&tty)?;
        let mut raw = saved.clone();
        raw.make_raw();
        tcsetattr(&tty, OptionalActions::Now, &raw)?;
        Ok(Self { saved, tty })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = tcsetattr(&self.tty, OptionalActions::Now, &self.saved);
    }
}

pub(super) struct Terminal {
    pub(super) quit: Arc<AtomicBool>,
    pub(super) switch: Arc<AtomicBool>,
    pub(super) input: Arc<Mutex<Input>>,
    pub(super) output: SyncSender<Vec<u8>>,
    messages: SyncSender<Vec<u8>>,
    shutdown: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
    _raw: RawMode,
    _signals: Signals,
    // Stdin/stdout/stderr may share an open file description (the outer PTY).
    // Restore the last saved flags first so the initial flags win.
    flags: NonblockingStdio,
}

#[derive(Default)]
struct NonblockingStdio(Vec<Nonblocking>);

impl NonblockingStdio {
    fn add(&mut self, fd: impl AsFd) -> io::Result<File> {
        self.0.push(Nonblocking::open(fd)?);
        self.0.last().unwrap().file.try_clone()
    }

    fn restore(&mut self) {
        while self.0.pop().is_some() {}
    }
}

impl Drop for NonblockingStdio {
    fn drop(&mut self) {
        self.restore();
    }
}

impl Terminal {
    pub(super) fn open() -> Result<Self> {
        Self::open_io().map_err(|e| Error::io("setting up interactive terminal", e))
    }

    fn open_io() -> io::Result<Self> {
        let stdin = io::stdin();
        let stdout = io::stdout();
        let stderr = io::stderr();
        let quit = Arc::new(AtomicBool::new(false));
        let mut signals = Signals::default();
        for signal in [SIGINT, SIGTERM, SIGHUP] {
            signals
                .0
                .push(signal_hook::flag::register(signal, quit.clone())?);
        }

        let raw = RawMode::enter(File::from(rustix::io::fcntl_dupfd_cloexec(&stdin, 3)?))?;
        let mut flags = NonblockingStdio::default();
        let input_file = flags.add(&stdin)?;
        let output_file = flags.add(&stdout)?;
        let messages_file = flags.add(&stderr)?;
        let switch = Arc::new(AtomicBool::new(false));
        let input = Arc::new(Mutex::new(Input::default()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let (output, out_rx) = mpsc::sync_channel(64);
        let (messages, msg_rx) = mpsc::sync_channel(16);
        let workers = vec![
            {
                let (quit, switch, input) = (quit.clone(), switch.clone(), input.clone());
                let messages = messages.clone();
                thread::spawn(move || read_keyboard(input_file, &quit, &switch, &input, &messages))
            },
            {
                let stop = shutdown.clone();
                thread::spawn(move || write_output(output_file, &out_rx, &stop))
            },
            {
                let stop = shutdown.clone();
                thread::spawn(move || write_output(messages_file, &msg_rx, &stop))
            },
        ];
        Ok(Self {
            quit,
            switch,
            input,
            output,
            messages,
            shutdown,
            workers,
            _raw: raw,
            _signals: signals,
            flags,
        })
    }

    pub(super) fn quitting(&self) -> bool {
        self.quit.load(SeqCst)
    }

    pub(super) fn tty(&self) -> &File {
        &self._raw.tty
    }

    pub(super) fn status(&self, text: &str) {
        send_status(&self.messages, text);
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.quit.store(true, SeqCst);
        self.shutdown.store(true, SeqCst);
        let start = Instant::now();
        for worker in self.workers.drain(..) {
            join_until(worker, start, Duration::from_millis(100));
        }
        self.flags.restore();
    }
}

fn read_keyboard(
    mut tty: File,
    quit: &AtomicBool,
    switch: &AtomicBool,
    input: &Mutex<Input>,
    messages: &SyncSender<Vec<u8>>,
) {
    let mut escaped = false;
    let mut buf = [0; 4096];
    while !quit.load(SeqCst) {
        let mut requested = false;
        // Drain a burst before publishing switch. A quit behind ordinary
        // input takes precedence even when the child cannot accept that input.
        for _ in 0..16 {
            let bytes = match tty.read(&mut buf) {
                Ok(0) => {
                    quit.store(true, SeqCst);
                    return;
                }
                Ok(n) => &buf[..n],
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    quit.store(true, SeqCst);
                    return;
                }
            };
            let mut passthrough = Vec::new();
            for &byte in bytes {
                if std::mem::take(&mut escaped) {
                    match byte {
                        b'q' | b'Q' => {
                            quit.store(true, SeqCst);
                            return;
                        }
                        b's' | b'S' => requested = true,
                        ESCAPE_BYTE => passthrough.push(ESCAPE_BYTE),
                        _ => passthrough.extend([ESCAPE_BYTE, byte]),
                    }
                } else if byte == ESCAPE_BYTE {
                    escaped = true;
                } else {
                    passthrough.push(byte);
                }
            }
            let dropped = {
                let mut input = input.lock().unwrap();
                input.push(&passthrough);
                input.take_dropped()
            };
            if dropped > 0 {
                send_status(
                    messages,
                    &format!("input buffer overflow: {dropped} bytes dropped"),
                );
            }
        }
        if requested {
            switch.store(true, SeqCst);
        }
        thread::sleep(TICK);
    }
}

fn send_status(messages: &SyncSender<Vec<u8>>, text: &str) {
    let _ = messages.try_send(format!("\r\n[agyva wrap] {text}\r\n").into_bytes());
}

fn write_output(mut file: File, rx: &Receiver<Vec<u8>>, stop: &AtomicBool) {
    loop {
        let bytes = match rx.recv_timeout(TICK) {
            Ok(bytes) => bytes,
            Err(mpsc::RecvTimeoutError::Timeout) if !stop.load(SeqCst) => continue,
            Err(_) => return,
        };
        let mut rest = &bytes[..];
        while !rest.is_empty() {
            match file.write(rest) {
                Ok(0) => return,
                Ok(n) => rest = &rest[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && !stop.load(SeqCst) => {
                    thread::sleep(TICK);
                }
                Err(_) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{INPUT_CAPACITY, Input};

    #[test]
    fn input_keeps_bytes_below_capacity_and_reports_drops_once() {
        let mut input = Input::default();
        input.accept(true);

        input.push(&[1; 1024]);
        let mut kept = Vec::new();
        input.take(&mut kept);
        assert_eq!(kept, vec![1; 1024]);
        assert_eq!(input.take_dropped(), 0);

        input.push(&[2; INPUT_CAPACITY]);
        input.push(&[3; 512]);
        assert_eq!(input.take_dropped(), 512);
        assert_eq!(input.take_dropped(), 0);
    }
}
