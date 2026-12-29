//! The log on its way to the standard output (EDG-123).
//!
//! Whoever logs only leaves the line in a queue; one thread writes it. When the
//! reader of the output stops reading, that thread is the only one that waits.
//! The queue holds at most [`MAX_LINES`] and [`MAX_BYTES`], the line being
//! written included: a line that does not fit is dropped and counted, and a
//! `warn` with the count goes out after the lines that came before the gap.
//!
//! What is still in the queue when the process is killed (`SIGKILL`) is lost.
//! Every other way out of the binary calls [`finish`].

use std::collections::VecDeque;
use std::io::{self, ErrorKind, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use tracing_subscriber::fmt::MakeWriter;

pub const MAX_LINES: u64 = 8_192;
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
/// How long the exit waits for the queues, all the calls of [`finish`] together.
pub const EXIT_LIMIT: Duration = Duration::from_secs(1);

/// Between two attempts on an output in non-blocking mode that is full.
const FULL_OUTPUT_PAUSE: Duration = Duration::from_millis(10);

static STDOUT: LogQueue = LogQueue::new();
/// The few messages that do not go through `tracing`. Apart from the log, so
/// that an error at boot is seen even when nobody reads the standard output.
static STDERR: LogQueue = LogQueue::new();

/// Start the thread of the standard output and return the writer of the log.
pub fn stdout_writer() -> io::Result<LogWriter> {
    STDOUT.start("edger-log", || unbuffered(io::stdout()))?;
    Ok(LogWriter(&STDOUT))
}

static LABEL: OnceLock<String> = OnceLock::new();

/// (EDG-164) Say in every line of the standard output which of the processes
/// that share it wrote the line.
pub fn label_lines(instance: &str) {
    let _ = LABEL.set(format!(" instance={instance}\n"));
}

fn labeled<'a>(line: &'a [u8], label: Option<&str>) -> std::borrow::Cow<'a, [u8]> {
    match (label, line.strip_suffix(b"\n")) {
        (Some(label), Some(text)) => [text, label.as_bytes()].concat().into(),
        _ => line.into(),
    }
}

/// Leave one line for the standard error, without waiting for its reader.
pub fn stderr_line(text: &str) {
    // (EDG-64) Last barrier for lines that do not go through `tracing`.
    let line = format!("{}\n", crate::known_secrets::redact(text));
    match STDERR.start("edger-stderr", || unbuffered(io::stderr())) {
        Ok(()) => STDERR.push(line.as_bytes()),
        Err(_) => {
            let _ = io::stderr().write_all(line.as_bytes());
        }
    }
}

/// Wait until what was logged is written, or until [`EXIT_LIMIT`] after the
/// first call. For the end of the process only.
pub fn finish() {
    static DEADLINE: OnceLock<Instant> = OnceLock::new();
    let deadline = *DEADLINE.get_or_init(|| Instant::now() + EXIT_LIMIT);
    STDOUT.wait_written(deadline);
    STDERR.wait_written(deadline);
}

/// Lines of the log that never reached the standard output.
pub fn dropped_lines_total() -> u64 {
    STDOUT.dropped_total.load(Ordering::Relaxed)
}

/// The stream without the buffer and the lock of the standard library, which
/// the exit of the process also uses.
#[cfg(unix)]
fn unbuffered<S: Write + Send + std::os::fd::AsFd + 'static>(stream: S) -> Box<dyn Write + Send> {
    match stream.as_fd().try_clone_to_owned() {
        Ok(fd) => Box::new(std::fs::File::from(fd)),
        Err(_) => Box::new(stream),
    }
}

#[cfg(not(unix))]
fn unbuffered<S: Write + Send + 'static>(stream: S) -> Box<dyn Write + Send> {
    Box::new(stream)
}

/// The writer of the `tracing` formatter, which gives it one whole line a call.
#[derive(Clone, Copy)]
pub struct LogWriter(&'static LogQueue);

impl Write for LogWriter {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        let label = LABEL.get().map(String::as_str);
        // (EDG-64) Last barrier: every finished line passes here, whatever
        // layer produced it, before it reaches the queue.
        let labeled = labeled(line, label);
        let redacted = crate::known_secrets::redact_bytes(&labeled);
        self.0.push(&redacted);
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for LogWriter {
    type Writer = Self;

    fn make_writer(&'a self) -> Self {
        *self
    }
}

struct LogQueue {
    state: Mutex<State>,
    /// There is something for the thread to write.
    work: Condvar,
    /// The thread ended a write.
    written: Condvar,
    dropped_total: AtomicU64,
}

struct State {
    started: bool,
    lines: VecDeque<Box<[u8]>>,
    /// Bytes of `lines` and of the line being written.
    bytes: usize,
    /// Lines that entered the queue, and the ones that left it, written or not.
    /// The difference is what the queue holds.
    accepted: u64,
    settled: u64,
    /// Dropped lines without a notice yet, and the last line before the gap.
    unreported: u64,
    report_after: u64,
    reporting: bool,
    /// The last write failed: a notice waits for a line that gets through.
    output_failed: bool,
}

impl State {
    fn drop_line(&mut self) {
        if self.unreported == 0 {
            self.report_after = self.accepted;
        }
        self.unreported += 1;
    }

    fn notice_is_due(&self) -> bool {
        self.unreported > 0 && !self.output_failed && self.settled >= self.report_after
    }
}

enum Work {
    Line(Box<[u8]>),
    Notice(u64),
}

impl LogQueue {
    const fn new() -> Self {
        Self {
            state: Mutex::new(State {
                started: false,
                lines: VecDeque::new(),
                bytes: 0,
                accepted: 0,
                settled: 0,
                unreported: 0,
                report_after: 0,
                reporting: false,
                output_failed: false,
            }),
            work: Condvar::new(),
            written: Condvar::new(),
            dropped_total: AtomicU64::new(0),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn start(
        &'static self,
        thread: &str,
        output: impl FnOnce() -> Box<dyn Write + Send>,
    ) -> io::Result<()> {
        let mut state = self.state();
        if !state.started {
            let output = Output {
                stream: output(),
                torn: false,
            };
            std::thread::Builder::new()
                .name(thread.into())
                .spawn(move || self.write_forever(output))?;
            state.started = true;
        }
        Ok(())
    }

    fn push(&self, line: &[u8]) {
        let mut state = self.state();
        if state.accepted - state.settled < MAX_LINES
            && line.len() <= MAX_BYTES.saturating_sub(state.bytes)
        {
            state.bytes += line.len();
            state.accepted += 1;
            state.lines.push_back(line.into());
        } else {
            state.drop_line();
            self.dropped_total.fetch_add(1, Ordering::Relaxed);
        }
        drop(state);
        self.work.notify_one();
    }

    fn write_forever(&self, mut output: Output) {
        loop {
            match self.next() {
                Work::Line(line) => {
                    let written = output.write_line(&line);
                    let mut state = self.state();
                    state.bytes -= line.len();
                    state.settled += 1;
                    state.output_failed = !written;
                    if !written {
                        state.drop_line();
                        self.dropped_total.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Work::Notice(count) => {
                    let written = output
                        .write_line(&labeled(&notice(count), LABEL.get().map(String::as_str)));
                    let mut state = self.state();
                    state.reporting = false;
                    state.output_failed = !written;
                    if !written {
                        state.unreported += count;
                    }
                }
            }
            self.written.notify_all();
        }
    }

    fn next(&self) -> Work {
        let mut state = self.state();
        loop {
            if state.notice_is_due() {
                state.reporting = true;
                return Work::Notice(std::mem::take(&mut state.unreported));
            }
            if let Some(line) = state.lines.pop_front() {
                return Work::Line(line);
            }
            state = self
                .work
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Whether the lines logged before the call, and the notice of the dropped
    /// ones, left the queue before the deadline.
    fn wait_written(&self, deadline: Instant) -> bool {
        let mut state = self.state();
        if !state.started {
            return true;
        }
        let last = state.accepted;
        while state.settled < last || state.reporting || state.notice_is_due() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            state = self
                .written
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}

struct Output {
    stream: Box<dyn Write + Send>,
    /// The last line was cut by an error: the next one starts on a new line.
    torn: bool,
}

impl Output {
    /// False when the line did not go out whole. A closed output or a panic
    /// costs that line only.
    fn write_line(&mut self, line: &[u8]) -> bool {
        if self.torn && self.write(b"\n") != 1 {
            return false;
        }
        let written = self.write(line);
        self.torn = written > 0 && written < line.len();
        written == line.len()
    }

    /// How many bytes went out before an error.
    fn write(&mut self, bytes: &[u8]) -> usize {
        let mut written = 0;
        while written < bytes.len() {
            let attempt = catch_unwind(AssertUnwindSafe(|| self.stream.write(&bytes[written..])));
            match attempt {
                Ok(Ok(count)) if count > 0 => written += count,
                Ok(Err(error)) if error.kind() == ErrorKind::Interrupted => {}
                Ok(Err(error)) if error.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(FULL_OUTPUT_PAUSE);
                }
                _ => break,
            }
        }
        written
    }
}

/// The notice in the format of the other lines. It goes straight to the output:
/// through the queue, a full one would drop it too.
fn notice(count: u64) -> Vec<u8> {
    #[derive(Clone, Default)]
    struct Line(Arc<Mutex<Vec<u8>>>);

    impl Write for Line {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let mut line = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            line.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let line = Line::default();
    let writer = line.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        tracing::warn!(
            dropped_lines = count,
            "log lines were dropped because the output did not take them"
        );
    });
    let mut line = line.0.lock().unwrap_or_else(PoisonError::into_inner);
    std::mem::take(&mut *line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_label_is_in_the_line_and_only_when_there_is_one() {
        assert_eq!(*labeled(b"a line\n", None), *b"a line\n");
        assert_eq!(
            *labeled(b"a line\n", Some(" instance=2\n")),
            *b"a line instance=2\n"
        );
    }

    /// An output that the test closes, breaks and reads.
    #[derive(Clone, Default)]
    struct Pipe(Arc<(Mutex<PipeState>, Condvar)>);

    #[derive(Default)]
    struct PipeState {
        stalled: bool,
        /// What the next writes do before the output works again.
        faults: VecDeque<Fault>,
        always: Option<Fault>,
        calls: usize,
        text: Vec<u8>,
    }

    #[derive(Clone, Copy)]
    enum Fault {
        Closed,
        Full,
        Panic,
        Takes(usize),
    }

    impl Write for Pipe {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let (state, changed) = &*self.0;
            let mut state = changed
                .wait_while(state.lock().unwrap(), |state| state.stalled)
                .unwrap();
            state.calls += 1;
            let fault = state.faults.pop_front().or(state.always);
            let taken = match fault {
                None => bytes.len(),
                Some(Fault::Takes(count)) => count,
                Some(Fault::Closed) => return Err(ErrorKind::BrokenPipe.into()),
                Some(Fault::Full) => return Err(ErrorKind::WouldBlock.into()),
                Some(Fault::Panic) => {
                    drop(state);
                    panic!("the output of the test panics");
                }
            };
            state.text.extend_from_slice(&bytes[..taken]);
            Ok(taken)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Pipe {
        fn set(&self, change: impl FnOnce(&mut PipeState)) {
            change(&mut self.0 .0.lock().unwrap());
            self.0 .1.notify_all();
        }

        /// The lines without the colors.
        fn lines(&self) -> Vec<String> {
            let text = String::from_utf8(self.0 .0.lock().unwrap().text.clone()).unwrap();
            let mut plain = String::new();
            let mut rest = text.as_str();
            while let Some((before, after)) = rest.split_once('\u{1b}') {
                plain.push_str(before);
                rest = after.split_once('m').unwrap().1;
            }
            plain.push_str(rest);
            plain.lines().map(String::from).collect()
        }

        fn calls(&self) -> usize {
            self.0 .0.lock().unwrap().calls
        }
    }

    fn queue_to(pipe: &Pipe) -> &'static LogQueue {
        let queue: &'static LogQueue = Box::leak(Box::new(LogQueue::new()));
        let output = pipe.clone();
        queue
            .start("log-writer-test", move || Box::new(output))
            .unwrap();
        queue
    }

    fn stalled() -> (Pipe, &'static LogQueue) {
        let pipe = Pipe::default();
        pipe.set(|state| state.stalled = true);
        let queue = queue_to(&pipe);
        (pipe, queue)
    }

    #[track_caller]
    fn all_written(queue: &LogQueue) {
        assert!(queue.wait_written(Instant::now() + Duration::from_secs(20)));
    }

    fn dropped(queue: &LogQueue) -> u64 {
        queue.dropped_total.load(Ordering::Relaxed)
    }

    /// The count of a notice, when the line is one.
    fn noticed(line: &str) -> Option<u64> {
        assert!(!line.contains("dropped_lines=") || line.contains(" WARN "));
        line.split_once("dropped_lines=")?.1.parse().ok()
    }

    #[test]
    fn a_full_queue_drops_the_new_line_counts_it_and_says_so_once() {
        let (pipe, queue) = stalled();
        for line in 0..8_192 {
            queue.push(format!("line {line}\n").as_bytes());
        }
        assert_eq!(dropped(queue), 0);
        for _ in 0..3 {
            queue.push(b"too many\n");
        }
        assert_eq!(dropped(queue), 3);

        pipe.set(|state| state.stalled = false);
        all_written(queue);
        queue.push(b"later\n");
        all_written(queue);
        let lines = pipe.lines();
        assert_eq!(lines.len(), 8_194);
        for (number, line) in lines[..8_192].iter().enumerate() {
            assert_eq!(line, &format!("line {number}"));
        }
        assert_eq!(noticed(&lines[8_192]), Some(3), "{}", lines[8_192]);
        assert_eq!(lines[8_193], "later");
        assert_eq!(dropped(queue), 3);
    }

    #[test]
    fn the_queue_holds_eight_mebibytes_and_not_one_more() {
        let (pipe, queue) = stalled();
        let mut line = vec![b'x'; 1024 * 1024];
        *line.last_mut().unwrap() = b'\n';
        for _ in 0..8 {
            queue.push(&line);
        }
        assert_eq!(dropped(queue), 0);
        queue.push(b"\n");
        assert_eq!(dropped(queue), 1);

        pipe.set(|state| state.stalled = false);
        all_written(queue);
        assert_eq!(noticed(pipe.lines().last().unwrap()), Some(1));
        // The room is back.
        queue.push(&line);
        all_written(queue);
        assert_eq!(dropped(queue), 1);
        assert_eq!(pipe.lines().len(), 10);
    }

    #[test]
    fn a_line_larger_than_the_queue_is_dropped_alone() {
        let pipe = Pipe::default();
        let queue = queue_to(&pipe);
        queue.push(b"before\n");
        queue.push(&vec![b'x'; 8 * 1024 * 1024 + 1]);
        queue.push(b"after\n");
        all_written(queue);
        let lines = pipe.lines();
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(
            lines.iter().filter_map(|line| noticed(line)).sum::<u64>(),
            1
        );
        assert_eq!(lines[0], "before");
        assert!(lines.contains(&"after".to_string()));
        assert_eq!(dropped(queue), 1);
    }

    #[test]
    fn many_threads_keep_their_lines_whole_and_in_order() {
        let pipe = Pipe::default();
        let queue = queue_to(&pipe);
        std::thread::scope(|scope| {
            for thread in 0..8 {
                scope.spawn(move || {
                    for line in 0..1_000 {
                        queue.push(format!("{thread} {line} {}\n", "x".repeat(line)).as_bytes());
                    }
                });
            }
        });
        all_written(queue);
        assert_eq!(dropped(queue), 0);
        let mut next = [0_usize; 8];
        for line in pipe.lines() {
            let fields: Vec<_> = line.split(' ').collect();
            let (thread, number) = (fields[0].parse::<usize>().unwrap(), next_number(&fields));
            assert_eq!(number, next[thread], "thread {thread}");
            next[thread] += 1;
        }
        assert_eq!(next, [1_000; 8]);
    }

    /// The number of a line of the test above, whose text has that length.
    fn next_number(fields: &[&str]) -> usize {
        let number = fields[1].parse().unwrap();
        assert_eq!(fields[2].len(), number);
        number
    }

    #[test]
    fn drops_while_the_output_comes_and_goes_add_up() {
        let pipe = Pipe::default();
        let queue = queue_to(&pipe);
        std::thread::scope(|scope| {
            let writers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        for _ in 0..20_000 {
                            queue.push(b"visit\n");
                        }
                    })
                })
                .collect();
            while writers.iter().any(|writer| !writer.is_finished()) {
                pipe.set(|state| state.stalled = true);
                std::thread::sleep(Duration::from_millis(5));
                pipe.set(|state| state.stalled = false);
                std::thread::sleep(Duration::from_micros(200));
            }
        });
        all_written(queue);
        let lines = pipe.lines();
        let written = lines.iter().filter(|line| *line == "visit").count() as u64;
        let notices: Vec<_> = lines.iter().filter_map(|line| noticed(line)).collect();
        assert!(dropped(queue) > 0, "the queue never filled");
        assert_eq!(notices.iter().sum::<u64>(), dropped(queue));
        assert_eq!(written + dropped(queue), 80_000);
        assert_eq!(written + notices.len() as u64, lines.len() as u64);
        // A gap costs one notice, not one per line.
        assert!(notices.len() as u64 <= 2 + written / 8_192, "{notices:?}");
    }

    #[test]
    fn a_closed_output_costs_one_attempt_a_line_and_the_notice_waits_for_it() {
        let pipe = Pipe::default();
        pipe.set(|state| state.always = Some(Fault::Closed));
        let queue = queue_to(&pipe);
        for _ in 0..10 {
            queue.push(b"lost\n");
        }
        all_written(queue);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(pipe.calls(), 10);
        assert_eq!(dropped(queue), 10);

        pipe.set(|state| state.always = None);
        queue.push(b"back\n");
        all_written(queue);
        let lines = pipe.lines();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0], "back");
        assert_eq!(noticed(&lines[1]), Some(10));
        assert_eq!(dropped(queue), 10);
    }

    #[test]
    fn a_notice_that_fails_is_told_later_with_the_same_lines() {
        let (pipe, queue) = stalled();
        queue.push(&vec![b'x'; 8 * 1024 * 1024 + 1]);
        pipe.set(|state| {
            state.faults.push_back(Fault::Closed);
            state.stalled = false;
        });
        all_written(queue);
        assert_eq!(pipe.lines().len(), 0);
        queue.push(b"back\n");
        all_written(queue);
        let lines = pipe.lines();
        assert_eq!(lines[0], "back");
        assert_eq!(noticed(&lines[1]), Some(1));
        assert_eq!((lines.len(), dropped(queue)), (2, 1));
    }

    #[test]
    fn a_line_cut_by_an_error_does_not_join_the_next_one() {
        let pipe = Pipe::default();
        pipe.set(|state| {
            state.faults = [Fault::Takes(3), Fault::Closed].into();
        });
        let queue = queue_to(&pipe);
        queue.push(b"cut line\n");
        queue.push(b"whole line\n");
        all_written(queue);
        let lines = pipe.lines();
        assert_eq!(lines[..2], ["cut", "whole line"]);
        assert_eq!(noticed(&lines[2]), Some(1));
        assert_eq!((lines.len(), dropped(queue)), (3, 1));
    }

    #[test]
    fn an_output_in_non_blocking_mode_gets_the_whole_line() {
        let pipe = Pipe::default();
        pipe.set(|state| {
            state.faults = [Fault::Full, Fault::Takes(3), Fault::Full].into();
        });
        let queue = queue_to(&pipe);
        queue.push(b"one line\n");
        all_written(queue);
        assert_eq!(pipe.lines(), ["one line"]);
        assert_eq!(dropped(queue), 0);
    }

    #[test]
    fn a_panic_in_the_thread_costs_one_line_and_the_log_goes_on() {
        let pipe = Pipe::default();
        pipe.set(|state| state.faults.push_back(Fault::Panic));
        let queue = queue_to(&pipe);
        queue.push(b"lost\n");
        queue.push(b"kept\n");
        all_written(queue);
        let lines = pipe.lines();
        assert_eq!(lines[0], "kept");
        assert_eq!(noticed(&lines[1]), Some(1));
        assert_eq!((lines.len(), dropped(queue)), (2, 1));
    }

    #[test]
    fn a_known_secret_is_redacted_before_the_queue() {
        use std::io::Write as _;
        let canary = "log-canary-2d91-xx";
        crate::known_secrets::register_known_secret(canary);
        let pipe = Pipe::default();
        let queue = queue_to(&pipe);
        let mut writer = LogWriter(queue);
        writer
            .write_all(format!("line {canary} tail\n").as_bytes())
            .unwrap();
        all_written(queue);
        let lines = pipe.lines();
        assert_eq!(lines, ["line [redacted] tail"], "{lines:?}");
    }

    #[test]
    fn the_exit_waits_for_the_queue_and_not_past_its_deadline() {
        let (pipe, queue) = stalled();
        for _ in 0..9_000 {
            queue.push(b"line\n");
        }
        let started = Instant::now();
        assert!(!queue.wait_written(started + Duration::from_millis(200)));
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert!(started.elapsed() < Duration::from_secs(5));

        pipe.set(|state| state.stalled = false);
        all_written(queue);
        // The notice is part of what the exit waits for.
        assert_eq!(noticed(pipe.lines().last().unwrap()), Some(808));
    }
}
