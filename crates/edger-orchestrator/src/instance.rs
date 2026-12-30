//! An `edger` that runs behind a guardian (EDG-164, `spare.rs`).
//!
//! The guardian starts two of them from the same binary. The active one is an
//! `edger` like any other. The spare one loads everything, takes no connection
//! and does not try the leader lock until the guardian tells it to.
//!
//! What the guardian gives to each one is in two descriptors: the channel
//! between the two, private to them, and the port, already open. Both are closed
//! to every child from the first moment of `main`, before there is any other
//! thread: no app gets them.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use edger_isolation::SpareMemory;
use tokio::sync::{mpsc, watch};

use crate::observability::{
    OperationalEventInput, OperationalEventLevel, OperationalEventSource, OperationalStore,
};

/// `edger --instance <number> <active|spare>`. Only the guardian uses it.
pub const INSTANCE_ARG: &str = "--instance";
pub const CHANNEL_FD: RawFd = 3;
pub const LISTENER_FD: RawFd = 4;

/// The exit code of a spare that left to give its memory back.
pub const MEMORY_EXIT_CODE: i32 = 75;

/// How long the takeover may hold the connections. After it they are accepted
/// with what the spare had loaded.
pub const TAKEOVER_LIMIT: Duration = Duration::from_secs(5);

/// How long the active one waits for the guardian to end the spare. After it, it
/// makes room by itself.
const SPARE_LEAVES_WITHIN: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    Active,
    Spare,
}

impl Start {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Spare => "spare",
        }
    }
}

/// Why the spare takes the place of the active one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Crash,
    Hang,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Crash => "crash",
            Self::Hang => "hang",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SpareState {
    None = 0,
    Loading = 1,
    Ready = 2,
}

/// One line of the guardian.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToInstance {
    Ping,
    Spare(SpareState),
    /// With how long ago the active one ended.
    Promote(Reason, Duration),
}

impl ToInstance {
    pub fn line(self) -> String {
        match self {
            Self::Ping => "ping\n".into(),
            Self::Spare(SpareState::None) => "spare none\n".into(),
            Self::Spare(SpareState::Loading) => "spare loading\n".into(),
            Self::Spare(SpareState::Ready) => "spare ready\n".into(),
            Self::Promote(reason, since) => {
                format!("promote {} {}\n", reason.as_str(), since.as_millis())
            }
        }
    }

    pub fn parse(line: &str) -> Option<Self> {
        let words: Vec<_> = line.split_ascii_whitespace().collect();
        Some(match words[..] {
            ["ping"] => Self::Ping,
            ["spare", "none"] => Self::Spare(SpareState::None),
            ["spare", "loading"] => Self::Spare(SpareState::Loading),
            ["spare", "ready"] => Self::Spare(SpareState::Ready),
            ["promote", reason, since] => Self::Promote(
                match reason {
                    "crash" => Reason::Crash,
                    "hang" => Reason::Hang,
                    _ => return None,
                },
                Duration::from_millis(since.parse().ok()?),
            ),
            _ => return None,
        })
    }
}

/// One line of an instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToGuardian {
    /// Loaded. The active one takes connections from here on.
    Ready,
    /// The spare that was promoted takes connections.
    Accepting,
    /// The answer to a ping, from its async runtime.
    Pong,
    /// The container is running out of memory: end the spare.
    Memory,
}

impl ToGuardian {
    pub fn line(self) -> &'static str {
        match self {
            Self::Ready => "ready\n",
            Self::Accepting => "accepting\n",
            Self::Pong => "pong\n",
            Self::Memory => "memory\n",
        }
    }

    pub fn parse(line: &str) -> Option<Self> {
        Some(match line.trim_end() {
            "ready" => Self::Ready,
            "accepting" => Self::Accepting,
            "pong" => Self::Pong,
            "memory" => Self::Memory,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Promotion {
    pub reason: Reason,
    /// When the guardian saw the end of the active one.
    pub since: Instant,
}

/// The two moments of a takeover: when the guardian asks for it, and when the
/// connections may be accepted.
#[derive(Clone, Debug)]
pub struct Takeover {
    promoted: watch::Sender<Option<Promotion>>,
    open: watch::Sender<bool>,
}

impl Default for Takeover {
    fn default() -> Self {
        Self {
            promoted: watch::channel(None).0,
            open: watch::channel(false).0,
        }
    }
}

impl Takeover {
    /// The first one counts.
    pub fn promote(&self, promotion: Promotion) {
        self.promoted.send_if_modified(|current| {
            let first = current.is_none();
            if first {
                *current = Some(promotion);
            }
            first
        });
    }

    pub async fn promoted(&self) -> Promotion {
        let mut promoted = self.promoted.subscribe();
        let seen = promoted.wait_for(Option::is_some).await;
        // `self` has the sender.
        seen.ok().and_then(|promotion| *promotion).expect("sent")
    }

    pub fn is_promoted(&self) -> bool {
        self.promoted.borrow().is_some()
    }

    /// Nothing that is served from here on is older than the last change.
    pub fn open(&self) {
        self.open.send_replace(true);
    }

    pub async fn opened(&self) {
        let _ = self.open.subscribe().wait_for(|open| *open).await;
    }
}

/// The side of the instance.
#[derive(Clone, Debug)]
pub struct InstanceLink {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    number: u32,
    start: Start,
    channel: UnixStream,
    listener: Mutex<Option<TcpListener>>,
    spare: AtomicU8,
    /// Since when the guardian was asked to end the spare that is there now.
    asked: Mutex<Option<Instant>>,
    takeover: Takeover,
}

impl InstanceLink {
    /// The link of this process, when a guardian started it. The first thing of
    /// `main`: the descriptors are still open to every child until it returns.
    pub fn from_args() -> std::io::Result<Option<Self>> {
        let args: Vec<_> = std::env::args().skip(1).collect();
        Self::parse(&args)
            .map(|(number, start)| {
                Self::new(
                    number,
                    start,
                    UnixStream::from(inherited(CHANNEL_FD)?),
                    TcpListener::from(inherited(LISTENER_FD)?),
                )
            })
            .transpose()
    }

    /// Whether these are the arguments that the guardian gives to an instance.
    pub(crate) fn is_asked_by(args: &[std::ffi::OsString]) -> bool {
        let args: Option<Vec<_>> = args
            .iter()
            .map(|arg| arg.to_str().map(str::to_string))
            .collect();
        args.is_some_and(|args| Self::parse(&args).is_some())
    }

    fn parse(args: &[String]) -> Option<(u32, Start)> {
        let [option, number, start] = args else {
            return None;
        };
        let start = [Start::Active, Start::Spare]
            .into_iter()
            .find(|known| known.as_str() == start)?;
        (option == INSTANCE_ARG)
            .then(|| number.parse().ok())
            .flatten()
            .map(|number| (number, start))
    }

    fn new(
        number: u32,
        start: Start,
        channel: UnixStream,
        listener: TcpListener,
    ) -> std::io::Result<Self> {
        // Whether both are what they should be.
        channel.peer_addr()?;
        listener.local_addr()?;
        Ok(Self {
            inner: Arc::new(Inner {
                number,
                start,
                channel,
                listener: Mutex::new(Some(listener)),
                spare: AtomicU8::new(SpareState::None as u8),
                asked: Mutex::new(None),
                takeover: Takeover::default(),
            }),
        })
    }

    pub fn number(&self) -> u32 {
        self.inner.number
    }

    pub fn starts_as_spare(&self) -> bool {
        self.inner.start == Start::Spare
    }

    pub fn takeover(&self) -> &Takeover {
        &self.inner.takeover
    }

    /// The port, once.
    pub fn listener(&self) -> std::io::Result<TcpListener> {
        self.inner
            .listener
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or_else(|| std::io::Error::other("the port is already in use here"))
    }

    pub fn say(&self, message: ToGuardian) {
        // A line this short goes in one write. The end of the guardian is seen
        // by who reads.
        let _ = (&self.inner.channel).write_all(message.line().as_bytes());
    }

    /// Listen to the guardian, on a thread of its own: the state of the spare is
    /// for the memory guard, which does not depend on the async runtime. A ping
    /// is answered by the runtime, because that is what it asks about.
    pub fn listen(&self) -> std::io::Result<()> {
        let (pinged, mut pings) = mpsc::unbounded_channel();
        let link = self.clone();
        tokio::spawn(async move {
            while pings.recv().await.is_some() {
                link.say(ToGuardian::Pong);
            }
        });
        let link = self.clone();
        std::thread::Builder::new()
            .name("edger-guardian".into())
            .spawn(move || {
                for line in BufReader::new(&link.inner.channel).lines() {
                    match line.as_deref().map(ToInstance::parse) {
                        Ok(Some(ToInstance::Ping)) => {
                            let _ = pinged.send(());
                        }
                        Ok(Some(message)) => link.told(message),
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
                // The kernel kills this process with the guardian; this is for
                // where it cannot.
                std::process::exit(1);
            })?;
        Ok(())
    }

    fn told(&self, message: ToInstance) {
        match message {
            ToInstance::Ping => {}
            ToInstance::Spare(state) => {
                let mut asked = self.asked();
                if state == SpareState::None {
                    *asked = None;
                }
                self.inner.spare.store(state as u8, Ordering::Release);
            }
            ToInstance::Promote(reason, ago) => {
                let now = Instant::now();
                self.inner.takeover.promote(Promotion {
                    reason,
                    since: now.checked_sub(ago).unwrap_or(now),
                });
            }
        }
    }

    fn asked(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.inner
            .asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn spare_is(&self, state: SpareState) -> bool {
        self.inner.spare.load(Ordering::Acquire) == state as u8
    }

    /// For `/metrics`.
    pub fn spare_ready(&self) -> bool {
        self.spare_is(SpareState::Ready)
    }

    /// Return when this instance may accept connections: at once for the active
    /// one; for the spare, after the guardian asked for it and the state was read
    /// again, or [`TAKEOVER_LIMIT`] after that.
    pub async fn wait_to_accept(&self, events: &OperationalStore) {
        if !self.starts_as_spare() {
            self.say(ToGuardian::Ready);
            return;
        }
        let takeover = self.takeover();
        let promotion = takeover.promoted().await;
        let in_time = tokio::time::timeout(
            TAKEOVER_LIMIT.saturating_sub(promotion.since.elapsed()),
            takeover.opened(),
        )
        .await
        .is_ok();
        self.say(ToGuardian::Accepting);
        let duration_ms = promotion.since.elapsed().as_millis() as u64;
        let reason = promotion.reason.as_str();
        if in_time {
            tracing::warn!(
                reason,
                duration_ms,
                "the active process ended and this one took its place"
            );
        } else {
            tracing::warn!(
                reason,
                duration_ms,
                "the active process ended and the state could not be read again in time; serving the apps as they were loaded until it is"
            );
        }
        events.record(OperationalEventInput {
            source: OperationalEventSource::Orchestrator,
            kind: "instance.takeover".into(),
            level: OperationalEventLevel::Warn,
            namespace: None,
            worker: None,
            version: None,
            process_id: None,
            request_id: None,
            trace_id: None,
            outcome: Some(if in_time { "completed" } else { "timed_out" }.into()),
            status: None,
            duration_ms: Some(duration_ms),
            timeout_ms: None,
            code: Some(reason.into()),
            message: Some(format!("instance {} took over", self.number())),
            truncated: None,
            dropped_count: None,
            method: None,
            path: None,
            content_type: None,
        });
    }
}

impl SpareMemory for InstanceLink {
    fn is_spare(&self) -> bool {
        self.starts_as_spare() && !self.takeover().is_promoted()
    }

    fn leave(&self) {
        tracing::warn!("the container is running out of memory; the spare process ends to make room and comes back later");
        crate::log_writer::finish();
        std::process::exit(MEMORY_EXIT_CODE);
    }

    fn spare_leaves(&self) -> bool {
        if self.spare_is(SpareState::None) {
            return false;
        }
        let mut asked = self.asked();
        let since = asked.get_or_insert_with(|| {
            tracing::warn!(
                "the container is running out of memory; the spare process is stopped to make room"
            );
            self.say(ToGuardian::Memory);
            Instant::now()
        });
        since.elapsed() < SPARE_LEAVES_WITHIN
    }
}

/// A descriptor of the guardian, closed to the children of this process.
fn inherited(fd: RawFd) -> std::io::Result<OwnedFd> {
    // SAFETY: only used to ask whether it is open.
    let there = unsafe { BorrowedFd::borrow_raw(fd) };
    rustix::io::fcntl_setfd(there.as_fd(), rustix::io::FdFlags::CLOEXEC)?;
    // SAFETY: open, and nothing else in this process has it: it was inherited,
    // and this runs once, before anything is opened.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(start: Start) -> (InstanceLink, UnixStream) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        (InstanceLink::new(7, start, ours, listener).unwrap(), theirs)
    }

    #[test]
    fn every_line_reads_back_and_no_other_does() {
        for message in [
            ToInstance::Ping,
            ToInstance::Spare(SpareState::None),
            ToInstance::Spare(SpareState::Loading),
            ToInstance::Spare(SpareState::Ready),
            ToInstance::Promote(Reason::Crash, Duration::from_millis(12)),
            ToInstance::Promote(Reason::Hang, Duration::ZERO),
        ] {
            assert_eq!(ToInstance::parse(&message.line()), Some(message));
        }
        for message in [
            ToGuardian::Ready,
            ToGuardian::Accepting,
            ToGuardian::Pong,
            ToGuardian::Memory,
        ] {
            assert_eq!(ToGuardian::parse(message.line()), Some(message));
        }
        for line in [
            "",
            "promote",
            "promote crash",
            "promote x 1",
            "promote crash -1",
            "spare",
        ] {
            assert_eq!(ToInstance::parse(line), None, "{line:?}");
            assert_eq!(ToGuardian::parse(line), None, "{line:?}");
        }
    }

    #[test]
    fn only_the_arguments_of_the_guardian_make_an_instance() {
        let parse = |line: &str| {
            let args: Vec<_> = line.split(' ').map(str::to_string).collect();
            InstanceLink::parse(&args)
        };
        assert_eq!(parse("--instance 3 spare"), Some((3, Start::Spare)));
        assert_eq!(parse("--instance 1 active"), Some((1, Start::Active)));
        for line in [
            "",
            "--instance",
            "--instance x spare",
            "--instance 1 other",
            "x 1 spare",
        ] {
            assert_eq!(parse(line), None, "{line:?}");
        }
    }

    /// The memory of the active one: the spare goes first, once, and not for ever.
    #[test]
    fn the_spare_is_asked_to_leave_once_and_only_while_it_is_there() {
        let (link, guardian) = pair(Start::Active);
        guardian.set_nonblocking(true).unwrap();
        let mut said = BufReader::new(guardian);
        let mut next = || {
            let mut line = String::new();
            let _ = said.read_line(&mut line);
            line
        };
        assert!(!link.spare_leaves(), "nobody else to make room");
        assert_eq!(next(), "");
        for state in [SpareState::Loading, SpareState::Ready] {
            link.told(ToInstance::Spare(state));
            assert!(link.spare_leaves());
            assert!(link.spare_leaves());
            assert_eq!(next(), "memory\n");
            assert_eq!(next(), "");
            link.told(ToInstance::Spare(SpareState::None));
            assert!(!link.spare_leaves());
        }
        link.told(ToInstance::Spare(SpareState::Ready));
        *link.asked() = Instant::now().checked_sub(SPARE_LEAVES_WITHIN);
        assert!(!link.spare_leaves(), "a guardian that does nothing");
        assert!(!link.is_spare());
    }

    #[tokio::test]
    async fn a_spare_accepts_only_after_the_takeover() {
        let (link, _guardian) = pair(Start::Spare);
        let events = OperationalStore::default();
        assert!(link.is_spare());
        let waiting = {
            let (link, events) = (link.clone(), events.clone());
            tokio::spawn(async move { link.wait_to_accept(&events).await })
        };
        // Opened, but nobody asked for it.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        link.told(ToInstance::Promote(Reason::Hang, Duration::ZERO));
        assert!(!link.is_spare());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished(), "the state was not read yet");
        link.takeover().open();
        waiting.await.unwrap();
    }

    #[tokio::test]
    async fn the_connections_do_not_wait_for_a_takeover_that_does_not_end() {
        let (link, _guardian) = pair(Start::Spare);
        let ago = TAKEOVER_LIMIT - Duration::from_millis(100);
        link.told(ToInstance::Promote(Reason::Crash, ago));
        let started = Instant::now();
        link.wait_to_accept(&OperationalStore::default()).await;
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(90), "{waited:?}");
        assert!(waited < Duration::from_secs(3), "{waited:?}");
    }
}
