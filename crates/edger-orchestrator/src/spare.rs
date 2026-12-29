//! A second `edger`, loaded, for when the first one ends or hangs (EDG-164).
//!
//! With `EDGER_SPARE=on` the process that the operator starts is only the
//! guardian. It opens the port and starts two instances of the same binary
//! (`instance.rs`): the active one, and then the spare one. It reads nothing
//! from the volume and takes no connection. The port stays open whatever happens
//! to the instances: the connections that come without an active one wait in the
//! queue of the kernel for the next one.
//!
//! What the instances leave behind comes to the guardian, which is the parent of
//! every orphan below it. It kills the processes of a dead instance before the
//! spare takes its place. A PID is given back to the system only when the
//! guardian reaps it, and one thread does both: no signal reaches a stranger.

/// `EDGER_SPARE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpareSetting {
    Off,
    On,
    /// Warned about, once there is a log, and taken as `Off`.
    Invalid,
}

impl SpareSetting {
    pub const VAR: &'static str = "EDGER_SPARE";

    pub fn from_env() -> Self {
        std::env::var_os(Self::VAR).map_or(Self::Off, |value| {
            value.to_str().map_or(Self::Invalid, Self::parse)
        })
    }

    fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "off" => Self::Off,
            "on" => Self::On,
            _ => Self::Invalid,
        }
    }
}

/// Run as the guardian until the end; the exit code of the process.
#[cfg(not(target_os = "linux"))]
pub fn guard() -> anyhow::Result<u8> {
    anyhow::bail!("EDGER_SPARE=on works only on Linux; unset it or use off")
}

#[cfg(target_os = "linux")]
pub use linux::guard;

#[cfg(target_os = "linux")]
mod linux {
    use std::io;
    use std::mem::ManuallyDrop;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::time::{Duration, Instant};

    use rustix::process::{Pid, Signal, WaitOptions, WaitStatus};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::unix::OwnedWriteHalf;
    use tokio::net::TcpStream;
    use tokio::signal::unix::{signal, SignalKind};
    use tokio::sync::mpsc;

    use crate::instance::{
        Reason, SpareState, Start, ToGuardian, ToInstance, CHANNEL_FD, INSTANCE_ARG, LISTENER_FD,
        MEMORY_EXIT_CODE,
    };

    /// Connections that wait for an instance. The kernel cuts it to
    /// `net.core.somaxconn`.
    const BACKLOG: u32 = 4096;

    /// How often the guardian looks at its instances, and asks the active one
    /// whether it lives.
    const LOOK_EVERY: Duration = Duration::from_millis(500);
    const ASK_EVERY: Duration = Duration::from_secs(1);
    const CONNECT_LIMIT: Duration = Duration::from_secs(2);
    /// Without an answer for this long, the active one hangs.
    const HUNG_AFTER: Duration = Duration::from_secs(10);
    /// A machine that is only slow must not end one instance after the other.
    const ONE_HANG_EACH: Duration = Duration::from_secs(5 * 60);
    /// The guardian itself did not run for this long: the silence of the others
    /// says nothing.
    const LATE_LOOK: Duration = Duration::from_secs(2);
    /// A spare that did not answer for this long does not count as ready, and
    /// after the second limit it starts again.
    const SPARE_MUTE: Duration = Duration::from_secs(3);
    const SPARE_LOST: Duration = Duration::from_secs(60);

    /// The shortest wait before an instance starts again.
    const FIRST_WAIT: Duration = Duration::from_secs(1);

    /// How long the processes of a dead instance may take to disappear.
    const SWEEP_LIMIT: Duration = Duration::from_secs(1);

    pub fn guard() -> anyhow::Result<u8> {
        reserve_descriptors()?;
        crate::log_writer::label_lines("guardian");
        crate::tracing_init::init_local_tracing_from_env()?;
        let ip = crate::server::bind_ip_from_env().map_err(anyhow::Error::msg)?;
        let address = SocketAddr::new(ip, crate::server::port_from_env());
        // One thread: the instances end with the thread that started them.
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(Guardian::run(address))
    }

    /// Keep the two numbers that a child gets used in this process, so that
    /// nothing the start of a child needs has one of them.
    fn reserve_descriptors() -> io::Result<()> {
        loop {
            let file = std::fs::File::open("/dev/null")?;
            if file.as_raw_fd() > CHANNEL_FD.max(LISTENER_FD) {
                return Ok(());
            }
            std::mem::forget(file);
        }
    }

    fn open_port(address: SocketAddr) -> io::Result<TcpListener> {
        let socket = match address {
            SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4()?,
            SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6()?,
        };
        socket.set_reuseaddr(true)?;
        socket.bind(address)?;
        socket.listen(BACKLOG)?.into_std()
    }

    /// One instance, as its parent sees it.
    struct Process {
        number: u32,
        pid: Pid,
        channel: OwnedWriteHalf,
        /// Loaded.
        ready: bool,
        born: Instant,
        /// Its last answer to a ping. Only a spare is asked.
        ponged: Instant,
    }

    impl Process {
        fn tell(&self, message: ToInstance) {
            // A full channel is the one of an instance that does not read: it
            // will not live long.
            let _ = self.channel.try_write(message.line().as_bytes());
        }

        /// `self` was not reaped, so the PID is still its own.
        fn signal(&self, signal: Signal) {
            let _ = rustix::process::kill_process(self.pid, signal);
        }
    }

    struct Guardian {
        listener: TcpListener,
        messages: mpsc::UnboundedSender<(u32, ToGuardian)>,
        answers: mpsc::UnboundedSender<u32>,
        /// Where the active one is asked whether it lives.
        addresses: Vec<SocketAddr>,
        active: Option<Process>,
        spare: Option<Process>,
        /// What the active one was last told about the spare.
        told: (u32, SpareState),
        /// The active one ended, and no spare was ready to take its place.
        vacant: Option<(Reason, Instant)>,
        started: u32,
        start_at: Option<Instant>,
        failures: Wait,
        memory: Wait,
        /// No spare before this: the last one ended for memory. It holds no
        /// active one, and stays while one starts.
        spare_after: Option<Instant>,
        /// The spare was stopped to give its memory back.
        evicted: bool,
        hang: HangWatch,
        asked_at: Option<Instant>,
        /// The active one that is being killed because it hangs.
        hung: Option<u32>,
        stopping: Option<Signal>,
    }

    impl Guardian {
        fn new(
            listener: TcpListener,
            messages: mpsc::UnboundedSender<(u32, ToGuardian)>,
            answers: mpsc::UnboundedSender<u32>,
        ) -> io::Result<Self> {
            Ok(Self {
                addresses: reachable(listener.local_addr()?),
                listener,
                messages,
                answers,
                active: None,
                spare: None,
                told: (0, SpareState::None),
                vacant: None,
                started: 0,
                start_at: None,
                failures: Wait::after_failure(),
                memory: Wait::after_memory(),
                spare_after: None,
                evicted: false,
                hang: HangWatch::new(Instant::now()),
                asked_at: None,
                hung: None,
                stopping: None,
            })
        }

        async fn run(address: SocketAddr) -> anyhow::Result<u8> {
            let mut terminate = signal(SignalKind::terminate())?;
            let mut interrupt = signal(SignalKind::interrupt())?;
            let mut child = signal(SignalKind::child())?;
            rustix::process::set_child_subreaper(Some(rustix::process::getpid()))?;
            let listener = open_port(address)?;
            let (messages, mut heard) = mpsc::unbounded_channel();
            let (answers, mut answered) = mpsc::unbounded_channel();
            let mut guardian = Self::new(listener, messages, answers)?;
            tracing::info!(
                config.addr = %address,
                "keeping the port open for two instances of edger"
            );
            guardian.active = Some(guardian.spawn(Start::Active)?);
            let mut look = tokio::time::interval(LOOK_EVERY);
            look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                let start_at = guardian.start_at;
                tokio::select! {
                    biased;
                    _ = terminate.recv() => guardian.stop(Signal::TERM),
                    _ = interrupt.recv() => guardian.stop(Signal::INT),
                    _ = child.recv() => {}
                    Some((number, message)) = heard.recv() => guardian.hear(number, message),
                    Some(number) = answered.recv() => guardian.answered(number),
                    () = until(start_at) => guardian.start_next()?,
                    _ = look.tick() => guardian.look(),
                }
                if let Some(code) = guardian.reap() {
                    guardian.leave_nobody();
                    return Ok(code);
                }
                guardian.publish();
            }
        }

        fn spawn(&mut self, start: Start) -> io::Result<Process> {
            self.started += 1;
            let number = self.started;
            let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
            ours.set_nonblocking(true)?;
            let above = CHANNEL_FD.max(LISTENER_FD) + 1;
            let channel = rustix::io::fcntl_dupfd_cloexec(&theirs, above)?;
            let port = rustix::io::fcntl_dupfd_cloexec(&self.listener, above)?;
            let guardian = rustix::process::getpid();
            let mut command = Command::new(std::env::current_exe()?);
            command
                .arg0("edger")
                .args([INSTANCE_ARG, &number.to_string(), start.as_str()]);
            // SAFETY: between `fork` and `exec` it only makes system calls, and
            // allocates nothing.
            unsafe {
                command.pre_exec(move || {
                    // The session tells its orphans from the ones of the other
                    // instance, and keeps the signals of a terminal away: they
                    // come through the guardian.
                    rustix::process::setsid()?;
                    rustix::process::set_parent_process_death_signal(Some(Signal::KILL))?;
                    // The guardian ended before the call above.
                    if rustix::process::getppid() != Some(guardian) {
                        return Err(rustix::io::Errno::SRCH.into());
                    }
                    give(&channel, CHANNEL_FD)?;
                    give(&port, LISTENER_FD)
                });
            }
            let child = command.spawn()?;
            let (reader, writer) = tokio::net::UnixStream::from_std(ours)?.into_split();
            let messages = self.messages.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(message) = ToGuardian::parse(&line) {
                        let _ = messages.send((number, message));
                    }
                }
            });
            let now = Instant::now();
            tracing::info!(
                number,
                pid = child.id(),
                start = start.as_str(),
                "instance started"
            );
            Ok(Process {
                number,
                pid: Pid::from_child(&child),
                channel: writer,
                ready: false,
                born: now,
                ponged: now,
            })
        }

        /// The time of the next instance has come.
        fn start_next(&mut self) -> anyhow::Result<()> {
            self.start_at = None;
            if self.active.is_none() {
                // Nobody is there to take the place of, and nobody else uses the
                // state: it starts as the first one did.
                self.vacant = None;
                self.active = Some(self.spawn(Start::Active)?);
                return Ok(());
            }
            match self.spawn(Start::Spare) {
                Ok(spare) => self.spare = Some(spare),
                Err(error) => {
                    tracing::warn!(%error, "the spare instance could not be started");
                    self.start_later();
                }
            }
            Ok(())
        }

        fn start_later(&mut self) {
            let wait = self.failures.next();
            self.start_spare_after(wait);
        }

        fn start_spare_after(&mut self, wait: Duration) {
            if !wait.is_zero() {
                tracing::info!(
                    wait_ms = wait.as_millis() as u64,
                    "the next instance starts after a wait"
                );
            }
            self.start_at = Some(Instant::now() + wait);
        }

        /// Nobody serves: what the spare was waiting for does not count.
        fn start_active_soon(&mut self) {
            let now = Instant::now();
            let at = start_without_an_active(self.start_at, now);
            tracing::info!(
                wait_ms = at.saturating_duration_since(now).as_millis() as u64,
                "nothing is loaded; another active instance starts"
            );
            self.start_at = Some(at);
        }

        fn hear(&mut self, number: u32, message: ToGuardian) {
            let now = Instant::now();
            if self.active.as_ref().is_some_and(|it| it.number == number) {
                match message {
                    ToGuardian::Ready => {
                        self.active.as_mut().expect("just seen").ready = true;
                        self.failures.reset();
                        self.first_question(now);
                        if self.stopping.is_none() {
                            let left = self
                                .spare_after
                                .map_or(Duration::ZERO, |at| at.saturating_duration_since(now));
                            self.start_spare_after(left);
                        }
                    }
                    ToGuardian::Accepting => self.first_question(now),
                    ToGuardian::Memory => {
                        if let Some(spare) = &self.spare {
                            self.evicted = true;
                            spare.signal(Signal::KILL);
                        }
                    }
                    ToGuardian::Pong => {}
                }
            } else if let Some(spare) = self.spare.as_mut().filter(|it| it.number == number) {
                spare.ponged = now;
                if message == ToGuardian::Ready {
                    spare.ready = true;
                    self.failures.reset();
                    tracing::info!(number, "the spare instance is ready");
                    self.fill_the_vacancy();
                }
            }
        }

        fn answered(&mut self, number: u32) {
            if self.active.as_ref().is_some_and(|it| it.number == number) {
                self.hang.answered(Instant::now());
            }
        }

        /// The spare takes the place of the active one, once it is ready.
        fn fill_the_vacancy(&mut self) {
            // One that was told to give its memory back is already ending.
            if self.stopping.is_some()
                || self.evicted
                || !self.spare.as_ref().is_some_and(|spare| spare.ready)
            {
                return;
            }
            let Some((reason, since)) = self.vacant.take() else {
                return;
            };
            let spare = self.spare.take().expect("just seen");
            spare.tell(ToInstance::Promote(reason, since.elapsed()));
            tracing::warn!(
                number = spare.number,
                reason = reason.as_str(),
                "the spare instance takes the place of the active one"
            );
            self.active = Some(spare);
            // It has to say that it accepts connections, and that does not come
            // through the port.
            self.hang.restart(Instant::now(), true);
            self.start_later();
        }

        /// The active instance takes connections from now on. It is asked at once:
        /// until its first answer it cannot be told from one out of reach.
        fn first_question(&mut self, now: Instant) {
            self.hang.restart(now, false);
            if let Some(number) = self.active.as_ref().map(|active| active.number) {
                self.ask(number, now);
            }
        }

        fn ask(&mut self, number: u32, now: Instant) {
            self.asked_at = Some(now);
            let (addresses, answers) = (self.addresses.clone(), self.answers.clone());
            tokio::spawn(async move {
                if lives(&addresses).await {
                    let _ = answers.send(number);
                }
            });
        }

        /// The periodic look at both.
        fn look(&mut self) {
            let now = Instant::now();
            let spare_answers = self.spare_state(now) == SpareState::Ready;
            if let Some(spare) = self.spare.as_ref().filter(|spare| spare.ready) {
                if now.duration_since(spare.ponged) >= SPARE_LOST {
                    tracing::warn!(
                        number = spare.number,
                        "the spare instance does not answer; it starts again"
                    );
                    spare.signal(Signal::KILL);
                } else {
                    spare.tell(ToInstance::Ping);
                }
            }
            let Some(active) = self.active.as_ref().filter(|active| active.ready) else {
                return;
            };
            if self.stopping.is_some() || self.hung.is_some() {
                return;
            }
            let number = active.number;
            if self
                .asked_at
                .is_none_or(|asked| now.duration_since(asked) >= ASK_EVERY)
            {
                self.ask(number, now);
            }
            match self.hang.look(now, spare_answers) {
                Verdict::Lives => {}
                Verdict::Alone => tracing::warn!(
                    number,
                    "the active instance does not answer, and nothing can take its place now"
                ),
                Verdict::Unreached => tracing::warn!(
                    number,
                    addresses = ?self.addresses,
                    "the guardian cannot reach the active instance, and will not see it hang; check EDGER_BIND"
                ),
                Verdict::Replace => {
                    tracing::warn!(
                        number,
                        silent_s = HUNG_AFTER.as_secs(),
                        "the active instance does not answer; it is stopped"
                    );
                    self.hung = Some(number);
                    if let Some(active) = &self.active {
                        active.signal(Signal::KILL);
                    }
                }
            }
        }

        fn spare_state(&self, now: Instant) -> SpareState {
            match &self.spare {
                None => SpareState::None,
                Some(spare) if spare.ready && now.duration_since(spare.ponged) < SPARE_MUTE => {
                    SpareState::Ready
                }
                Some(_) => SpareState::Loading,
            }
        }

        /// Keep the active one informed.
        fn publish(&mut self) {
            let state = self.spare_state(Instant::now());
            if let Some(active) = &self.active {
                if self.told != (active.number, state) {
                    self.told = (active.number, state);
                    active.tell(ToInstance::Spare(state));
                }
            }
        }

        /// The signal of the operator: the spare ends now, the active one as an
        /// `edger` alone does.
        fn stop(&mut self, signal: Signal) {
            if self.stopping.is_some() {
                return;
            }
            tracing::info!(signal = signal.as_raw(), "stopping both instances");
            self.stopping = Some(signal);
            self.start_at = None;
            if let Some(spare) = &self.spare {
                spare.signal(Signal::KILL);
            }
            if let Some(active) = &self.active {
                active.signal(signal);
            }
        }

        /// Everything that ended since the last time. The answer is the exit
        /// code, when there is nothing left to guard.
        fn reap(&mut self) -> Option<u8> {
            let mut ended = Vec::new();
            while let Ok(Some(one)) = rustix::process::wait(WaitOptions::NOHANG) {
                ended.push(one);
            }
            // With both gone, the end of the spare comes first: it must not take
            // the place, nor lose its pause.
            ended.sort_by_key(|(pid, _)| self.active.as_ref().is_some_and(|it| it.pid == *pid));
            for (pid, status) in ended {
                if self.active.as_ref().is_some_and(|it| it.pid == pid) {
                    let ended = self.active.take().expect("just seen");
                    if let Some(code) = self.active_ended(&ended, status) {
                        return Some(code);
                    }
                } else if self.spare.as_ref().is_some_and(|it| it.pid == pid) {
                    let ended = self.spare.take().expect("just seen");
                    if let Some(code) = self.spare_ended(&ended, status) {
                        return Some(code);
                    }
                }
            }
            let stopped = self.stopping?;
            (self.active.is_none() && self.spare.is_none()).then(|| 128 + stopped.as_raw() as u8)
        }

        fn active_ended(&mut self, ended: &Process, status: WaitStatus) -> Option<u8> {
            let since = Instant::now();
            let spare = self.spare.as_ref().map(|spare| spare.pid);
            // Before another instance runs the same apps.
            sweep(&self.instances(), |session| Some(session) != spare);
            let code = exit_code(status);
            if self.stopping.is_some() {
                return Some(code);
            }
            let reason = match self.hung.take() {
                Some(number) if number == ended.number => Reason::Hang,
                _ => Reason::Crash,
            };
            tracing::warn!(
                number = ended.number,
                code,
                reason = reason.as_str(),
                "the active instance ended"
            );
            if !ended.ready {
                return Some(code);
            }
            self.vacate(ended.born, code, (reason, since));
            None
        }

        /// The place of the active one is free: for the spare, or for a new one.
        fn vacate(&mut self, born: Instant, code: u8, vacancy: (Reason, Instant)) {
            if i32::from(code) == MEMORY_EXIT_CODE {
                // It was already leaving as the spare when it got the place.
                self.pause_for_memory(born);
            }
            self.vacant = Some(vacancy);
            if self.spare.is_none() {
                self.start_active_soon();
            }
            self.fill_the_vacancy();
        }

        fn spare_ended(&mut self, ended: &Process, status: WaitStatus) -> Option<u8> {
            // Only its own: the active one may have left something to the guardian
            // that is still doing its work.
            sweep(&self.instances(), |session| session == ended.pid);
            let code = exit_code(status);
            let memory = std::mem::take(&mut self.evicted) || i32::from(code) == MEMORY_EXIT_CODE;
            if self.stopping.is_some() {
                return None;
            }
            tracing::warn!(
                number = ended.number,
                code,
                memory,
                "the spare instance ended"
            );
            if !memory {
                if self.active.is_none() {
                    tracing::error!("both instances ended and none was ready");
                    return Some(code.max(1));
                }
                self.start_later();
                return None;
            }
            let wait = self.pause_for_memory(ended.born);
            if self.active.is_none() {
                // It gave way as a spare does, and did not fail.
                self.start_active_soon();
            } else {
                self.start_spare_after(wait);
            }
            None
        }

        /// No spare for a while, longer each time.
        fn pause_for_memory(&mut self, born: Instant) -> Duration {
            if born.elapsed() >= MEMORY_WAIT_FORGET {
                self.memory.reset();
            }
            let wait = self.memory.next();
            self.spare_after = Some(Instant::now() + wait);
            wait
        }

        fn instances(&self) -> Vec<Pid> {
            let both = [&self.active, &self.spare];
            both.into_iter().flatten().map(|it| it.pid).collect()
        }

        /// The last act: nothing that this process started outlives it.
        fn leave_nobody(&mut self) {
            for process in [self.active.take(), self.spare.take()]
                .into_iter()
                .flatten()
            {
                process.signal(Signal::KILL);
            }
            sweep(&[], |_| true);
        }
    }

    /// Give a child its copy of a descriptor, under a number it knows.
    fn give(descriptor: &OwnedFd, number: RawFd) -> io::Result<()> {
        // SAFETY: the number is in use (`reserve_descriptors`), and the child
        // never closes it here.
        let mut place = ManuallyDrop::new(unsafe { OwnedFd::from_raw_fd(number) });
        // Unlike the original, the copy goes through `exec`.
        rustix::io::dup2(descriptor, &mut place)?;
        Ok(())
    }

    async fn until(at: Option<Instant>) {
        match at {
            Some(at) => tokio::time::sleep_until(at.into()).await,
            None => std::future::pending().await,
        }
    }

    /// Where a port opened at `bound` can be reached from here, the best first.
    /// `::` takes IPv4 too, and a machine may have no IPv6 loopback.
    fn reachable(bound: SocketAddr) -> Vec<SocketAddr> {
        let at = |ip| SocketAddr::new(ip, bound.port());
        match bound.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => vec![at(Ipv4Addr::LOCALHOST.into())],
            IpAddr::V6(ip) if ip.is_unspecified() => vec![
                at(Ipv6Addr::LOCALHOST.into()),
                at(Ipv4Addr::LOCALHOST.into()),
            ],
            _ => vec![bound],
        }
    }

    /// A connection to the first of `addresses` that takes one. The kernel does
    /// it by itself, however busy the instance is.
    async fn connect(addresses: &[SocketAddr]) -> io::Result<TcpStream> {
        let mut last = io::ErrorKind::AddrNotAvailable.into();
        for address in addresses {
            match tokio::time::timeout(CONNECT_LIMIT, TcpStream::connect(address)).await {
                Ok(Ok(stream)) => return Ok(stream),
                Ok(Err(error)) => last = error,
                Err(_) => last = io::ErrorKind::TimedOut.into(),
            }
        }
        Err(last)
    }

    /// Whether anything answers `GET /livez`. A slow answer is one too.
    async fn lives(addresses: &[SocketAddr]) -> bool {
        let ask = async {
            let mut stream = connect(addresses).await?;
            stream
                .write_all(b"GET /livez HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
                .await?;
            stream.read(&mut [0; 16]).await
        };
        matches!(tokio::time::timeout(HUNG_AFTER, ask).await, Ok(Ok(read)) if read > 0)
    }

    fn exit_code(status: WaitStatus) -> u8 {
        let signal = status.terminating_signal().map(|signal| 128 + signal);
        let code = status.exit_status().or(signal);
        code.and_then(|code| u8::try_from(code).ok()).unwrap_or(1)
    }

    /// When to start another active instance, with nothing loaded to take the
    /// place of the one that ended. `marked` is when the next spare would start.
    fn start_without_an_active(marked: Option<Instant>, now: Instant) -> Instant {
        let soon = now + FIRST_WAIT;
        marked.map_or(soon, |marked| marked.min(soon))
    }

    /// The memory of a machine does not come back in seconds.
    const MEMORY_WAIT_FORGET: Duration = Duration::from_secs(10 * 60);

    /// A wait that doubles each time.
    #[derive(Debug)]
    struct Wait {
        first: Duration,
        max: Duration,
        next: Duration,
    }

    impl Wait {
        fn new(first: Duration, max: Duration) -> Self {
            Self {
                first,
                max,
                next: first,
            }
        }

        fn after_failure() -> Self {
            Self::new(FIRST_WAIT, Duration::from_secs(30))
        }

        fn after_memory() -> Self {
            Self::new(Duration::from_secs(30), Duration::from_secs(5 * 60))
        }

        fn next(&mut self) -> Duration {
            let wait = self.next;
            self.next = (wait * 2).min(self.max);
            wait
        }

        fn reset(&mut self) {
            self.next = self.first;
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Verdict {
        Lives,
        /// It hangs and nothing is done about it. Said once.
        Alone,
        /// It never answered: who asks may not reach it. Said once.
        Unreached,
        Replace,
    }

    /// Whether the active instance hangs.
    #[derive(Debug)]
    struct HangWatch {
        answered: Instant,
        /// This instance answered at least once, so its silence means something.
        reached: bool,
        looked: Instant,
        replaced: Option<Instant>,
        said: bool,
    }

    impl HangWatch {
        fn new(now: Instant) -> Self {
            Self {
                answered: now,
                reached: false,
                looked: now,
                replaced: None,
                said: false,
            }
        }

        /// Another instance, or the first time that it can answer. `reached` when
        /// its silence counts from now on.
        fn restart(&mut self, now: Instant, reached: bool) {
            self.answered(now);
            self.reached = reached;
            self.looked = now;
        }

        fn answered(&mut self, now: Instant) {
            self.answered = now;
            self.reached = true;
            self.said = false;
        }

        fn look(&mut self, now: Instant, spare_ready: bool) -> Verdict {
            let late = now.duration_since(std::mem::replace(&mut self.looked, now));
            if late > LATE_LOOK {
                tracing::info!(
                    late_ms = late.as_millis() as u64,
                    "the guardian itself did not run; the silence of the active instance counts again from now"
                );
                self.answered = now;
            }
            if now.duration_since(self.answered) < HUNG_AFTER {
                return Verdict::Lives;
            }
            if !self.reached {
                return self.once(Verdict::Unreached);
            }
            let recent = self
                .replaced
                .is_some_and(|replaced| now.duration_since(replaced) < ONE_HANG_EACH);
            if spare_ready && !recent {
                self.replaced = Some(now);
                return Verdict::Replace;
            }
            self.once(Verdict::Alone)
        }

        fn once(&mut self, verdict: Verdict) -> Verdict {
            if std::mem::replace(&mut self.said, true) {
                Verdict::Lives
            } else {
                verdict
            }
        }
    }

    /// Kill the children of this process that are no instance and whose session
    /// is `of_the_dead`, and what they leave behind. The end of a child gives its
    /// own children to this process before it can be reaped, so a look that finds
    /// nobody is the end of all of them.
    fn sweep(instances: &[Pid], of_the_dead: impl Fn(Pid) -> bool) {
        let deadline = Instant::now() + SWEEP_LIMIT;
        let mut killed = 0;
        loop {
            let left: Vec<_> = children()
                .into_iter()
                .filter(|child| !instances.contains(&child.pid) && of_the_dead(child.session))
                .collect();
            if left.is_empty() {
                break;
            }
            if Instant::now() >= deadline {
                tracing::warn!(
                    left = left.len(),
                    "processes of the instance that ended are still there"
                );
                break;
            }
            for child in &left {
                if !child.ended {
                    killed += 1;
                    let _ = rustix::process::kill_process(child.pid, Signal::KILL);
                }
                let _ = rustix::process::waitpid(Some(child.pid), WaitOptions::NOHANG);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        if killed > 0 {
            tracing::info!(killed, "stopped what the instance that ended had left");
        }
    }

    struct Child {
        pid: Pid,
        session: Pid,
        ended: bool,
    }

    /// The children of this process, the ones it inherited included.
    fn children() -> Vec<Child> {
        let me = rustix::process::getpid().as_raw_pid();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|entry| {
                let pid: i32 = entry.file_name().to_str()?.parse().ok()?;
                let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
                let (ended, parent, session) = parent_and_session(&stat)?;
                (parent == me).then_some(Child {
                    pid: Pid::from_raw(pid)?,
                    session: Pid::from_raw(session)?,
                    ended,
                })
            })
            .collect()
    }

    /// `pid (name) state ppid pgrp session …`; the name may have anything in it.
    fn parent_and_session(stat: &str) -> Option<(bool, i32, i32)> {
        let (_, rest) = stat.rsplit_once(')')?;
        let mut fields = rest.split_ascii_whitespace();
        let ended = matches!(fields.next()?, "Z" | "X");
        let parent = fields.next()?.parse().ok()?;
        let session = fields.nth(1)?.parse().ok()?;
        Some((ended, parent, session))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const SECOND: Duration = Duration::from_secs(1);

        /// One look a second. An answer comes in the seconds of `answers`.
        fn verdicts(
            watch: &mut HangWatch,
            from: &mut Instant,
            seconds: u32,
            answers: impl Fn(u32) -> bool,
            spare: bool,
        ) -> Vec<(u32, Verdict)> {
            (1..=seconds)
                .filter_map(|second| {
                    *from += SECOND;
                    if answers(second) {
                        watch.answered(*from);
                    }
                    let verdict = watch.look(*from, spare);
                    (verdict != Verdict::Lives).then_some((second, verdict))
                })
                .collect()
        }

        #[test]
        fn a_hang_is_ten_seconds_without_an_answer() {
            let mut now = Instant::now();
            let mut watch = HangWatch::new(now);
            watch.answered(now);
            assert_eq!(verdicts(&mut watch, &mut now, 60, |s| s % 9 == 0, true), []);
            watch.answered(now);
            assert_eq!(
                verdicts(&mut watch, &mut now, 10, |_| false, true),
                [(10, Verdict::Replace)]
            );
        }

        #[test]
        fn one_replacement_in_five_minutes() {
            let mut now = Instant::now();
            let mut watch = HangWatch::new(now);
            watch.answered(now);
            verdicts(&mut watch, &mut now, 10, |_| false, true);
            watch.restart(now, true);
            // The next one hangs too. It is said once, and it is replaced when the
            // five minutes end.
            assert_eq!(
                verdicts(&mut watch, &mut now, 301, |_| false, true),
                [(10, Verdict::Alone), (300, Verdict::Replace)]
            );
        }

        #[test]
        fn nothing_is_stopped_without_a_spare() {
            let mut now = Instant::now();
            let mut watch = HangWatch::new(now);
            watch.answered(now);
            assert_eq!(
                verdicts(&mut watch, &mut now, 100, |_| false, false),
                [(10, Verdict::Alone)]
            );
            // It did not count as a replacement.
            now += SECOND;
            assert_eq!(watch.look(now, true), Verdict::Replace);
        }

        #[test]
        fn a_machine_that_slept_starts_the_count_again() {
            let mut now = Instant::now();
            let mut watch = HangWatch::new(now);
            watch.answered(now);
            verdicts(&mut watch, &mut now, 9, |_| false, true);
            now += Duration::from_secs(3600);
            assert_eq!(watch.look(now, true), Verdict::Lives);
            assert_eq!(
                verdicts(&mut watch, &mut now, 10, |_| false, true),
                [(10, Verdict::Replace)]
            );
        }

        #[test]
        fn the_wait_doubles_up_to_its_limit() {
            let mut wait = Wait::after_failure();
            let seconds: Vec<_> = (0..7).map(|_| wait.next().as_secs()).collect();
            assert_eq!(seconds, [1, 2, 4, 8, 16, 30, 30]);
            wait.reset();
            assert_eq!(wait.next(), SECOND);
        }

        #[test]
        fn the_name_of_a_process_does_not_confuse() {
            assert_eq!(
                parent_and_session("7 (a) S 1 (b)) Z 42 7 9 0 -1"),
                Some((true, 42, 9))
            );
            assert_eq!(
                parent_and_session("7 (sleep) S 42 7 9 0"),
                Some((false, 42, 9))
            );
            assert_eq!(parent_and_session("7 (sleep) S"), None);
        }

        #[test]
        fn an_instance_that_never_answered_is_not_a_hang() {
            let mut now = Instant::now();
            let mut watch = HangWatch::new(now);
            watch.restart(now, false);
            assert_eq!(
                verdicts(&mut watch, &mut now, 1000, |_| false, true),
                [(10, Verdict::Unreached)]
            );
            // Its first answer, late, makes it one that can hang.
            watch.answered(now);
            assert_eq!(
                verdicts(&mut watch, &mut now, 10, |_| false, true),
                [(10, Verdict::Replace)]
            );
            // What the one before answered says nothing about the next one.
            watch.restart(now, false);
            assert_eq!(
                verdicts(&mut watch, &mut now, 1000, |_| false, true),
                [(10, Verdict::Unreached)]
            );
        }

        /// The active one ended while the spare was loading, and then the spare
        /// ended too: only a spare that gave its memory back is not a failure.
        #[tokio::test]
        async fn a_spare_that_gives_way_without_an_active_one_leaves_its_place() {
            for memory in [true, false] {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let (messages, answers) =
                    (mpsc::unbounded_channel().0, mpsc::unbounded_channel().0);
                let mut guardian = Guardian::new(listener, messages, answers).unwrap();
                guardian.vacant = Some((Reason::Crash, Instant::now()));
                guardian.evicted = memory;
                let mut child = Command::new("false").spawn().unwrap();
                let pid = Pid::from_child(&child);
                let (_, status) = rustix::process::waitpid(Some(pid), WaitOptions::empty())
                    .unwrap()
                    .unwrap();
                // The line above already reaped it.
                let _ = child.wait();
                let (ours, _theirs) = tokio::net::UnixStream::pair().unwrap();
                let now = Instant::now();
                let ended = Process {
                    number: 2,
                    pid,
                    channel: ours.into_split().1,
                    ready: false,
                    born: now,
                    ponged: now,
                };
                let code = guardian.spare_ended(&ended, status);
                if memory {
                    assert_eq!(code, None);
                    let at = guardian.start_at.expect("another one starts");
                    assert!(at <= Instant::now() + SECOND, "{:?}", at - now);
                    // The next spare still waits, longer each time.
                    let wait = |guardian: &Guardian| {
                        let at = guardian.spare_after.expect("a wait");
                        (at - Instant::now()).as_secs_f64().round() as u64
                    };
                    assert_eq!(wait(&guardian), 30);
                    guardian.evicted = true;
                    assert_eq!(guardian.spare_ended(&ended, status), None);
                    assert_eq!(wait(&guardian), 60);
                } else {
                    assert_eq!(code, Some(1));
                }
            }
        }

        /// While an instance takes the place of another nobody accepts, and the
        /// port keeps who comes. The time is only for a connection that the
        /// network loses, and that is asked for again (EDG-173). A kernel can cut
        /// the queue to 128.
        #[tokio::test]
        async fn the_port_keeps_the_connections_that_nobody_accepts_yet() {
            let port = open_port(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
            let address = port.local_addr().unwrap();
            let waiting: Vec<_> = (0..100)
                .map(|n| {
                    std::net::TcpStream::connect_timeout(&address, Duration::from_secs(10))
                        .unwrap_or_else(|error| panic!("connection {n}: {error}"))
                })
                .collect();
            assert_eq!(waiting.len(), 100);
        }

        /// A spare that was already leaving for memory when it got the place ends
        /// as the active one, and the next spare waits all the same.
        #[tokio::test]
        async fn an_active_one_that_was_leaving_as_the_spare_leaves_its_pause() {
            for (code, pause) in [(MEMORY_EXIT_CODE as u8, Some(30)), (1, None)] {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let (messages, answers) =
                    (mpsc::unbounded_channel().0, mpsc::unbounded_channel().0);
                let mut guardian = Guardian::new(listener, messages, answers).unwrap();
                let now = Instant::now();
                guardian.vacate(now, code, (Reason::Crash, now));
                let at = guardian.start_at.expect("another active one starts");
                assert!(at <= Instant::now() + SECOND, "{:?}", at - now);
                let left = guardian
                    .spare_after
                    .map(|at| (at - now).as_secs_f64().round() as u64);
                assert_eq!(left, pause, "{code}");
            }
        }

        /// Both at once: the spare was already told to end when the active one did.
        #[tokio::test]
        async fn a_spare_that_is_ending_for_memory_does_not_take_the_place() {
            for evicted in [true, false] {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let (messages, answers) =
                    (mpsc::unbounded_channel().0, mpsc::unbounded_channel().0);
                let mut guardian = Guardian::new(listener, messages, answers).unwrap();
                let (ours, _theirs) = tokio::net::UnixStream::pair().unwrap();
                let now = Instant::now();
                guardian.spare = Some(Process {
                    number: 2,
                    // Nothing here sends it a signal.
                    pid: rustix::process::getpid(),
                    channel: ours.into_split().1,
                    ready: true,
                    born: now,
                    ponged: now,
                });
                guardian.evicted = evicted;
                guardian.vacant = Some((Reason::Crash, now));
                guardian.fill_the_vacancy();
                assert_eq!(guardian.active.is_none(), evicted);
                assert_eq!(guardian.spare.is_some(), evicted);
            }
        }

        #[test]
        fn an_active_instance_does_not_wait_as_a_spare() {
            let now = Instant::now();
            let after = |marked: Option<Duration>| {
                start_without_an_active(marked.map(|marked| now + marked), now) - now
            };
            assert_eq!(after(None), SECOND);
            assert_eq!(after(Some(SECOND * 300)), SECOND);
            assert_eq!(after(Some(SECOND / 4)), SECOND / 4);
            // The wait ended just now, and the spare did not start yet.
            assert_eq!(start_without_an_active(Some(now), now + SECOND), now);
        }

        #[test]
        fn a_port_on_every_address_is_asked_at_the_loopback() {
            let at = |text: &str| {
                let found = reachable(text.parse().unwrap());
                found.iter().map(ToString::to_string).collect::<Vec<_>>()
            };
            assert_eq!(at("0.0.0.0:80"), ["127.0.0.1:80"]);
            assert_eq!(at("[::]:80"), ["[::1]:80", "127.0.0.1:80"]);
            assert_eq!(at("10.0.0.7:80"), ["10.0.0.7:80"]);
            assert_eq!(at("[::1]:80"), ["[::1]:80"]);
        }

        #[tokio::test]
        async fn the_next_address_is_asked_when_the_first_takes_no_connection() {
            let closed = {
                let taken = TcpListener::bind("127.0.0.1:0").unwrap();
                taken.local_addr().unwrap()
            };
            let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let open = server.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut stream, _) = server.accept().await.unwrap();
                stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
            });
            assert!(!lives(&[closed]).await);
            assert!(lives(&[closed, open]).await);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_on_turns_it_on() {
        for value in ["on", " ON "] {
            assert_eq!(SpareSetting::parse(value), SpareSetting::On, "{value:?}");
        }
        for value in ["", "off", "Off"] {
            assert_eq!(SpareSetting::parse(value), SpareSetting::Off, "{value:?}");
        }
        for value in ["1", "true", "yes", "onn"] {
            assert_eq!(
                SpareSetting::parse(value),
                SpareSetting::Invalid,
                "{value:?}"
            );
        }
    }
}
