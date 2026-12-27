//! EDG-123: whoever reads the log cannot hold the visits. The real binary with
//! its standard output on a pipe that is already full and that nobody reads
//! until the test says so. One test needs `deno` (`EDGER_DENO_BIN` or PATH).
#![cfg(target_os = "linux")]

#[path = "support/clean_env.rs"]
mod clean_env;
#[path = "support/edger_port.rs"]
mod edger_port;

use clean_env::CleanEnv;
use std::fs;
use std::io::{pipe, BufRead, BufReader, ErrorKind, PipeReader, PipeWriter, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use edger_port::Port;
use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};

const ROOT_KEY: &str = "log-root";
/// Generous: the machine may be running other suites.
const PATIENCE: Duration = Duration::from_secs(30);
/// Far above a visit, far below a visit that waits for the reader.
const ANSWER_LIMIT: Duration = Duration::from_secs(5);
/// Longer than an exit that does not wait for the log, and within the 1 s of
/// the one that does.
const READER_DELAY: Duration = Duration::from_millis(300);
const FILLER: &str = "filler";

/// A pipe with no room left: the first line of the program already waits.
fn full_pipe() -> (PipeReader, PipeWriter) {
    let (reader, mut writer) = pipe().unwrap();
    let flags = fcntl_getfl(&writer).unwrap();
    fcntl_setfl(&writer, flags | OFlags::NONBLOCK).unwrap();
    let line = format!("{FILLER}\n");
    loop {
        match writer.write(line.as_bytes()) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => break,
            Err(error) => panic!("{error}"),
        }
    }
    fcntl_setfl(&writer, flags).unwrap();
    (reader, writer)
}

/// What the program wrote, up to its end.
fn read_to_end(mut reader: PipeReader) -> String {
    let mut text = String::new();
    reader.read_to_string(&mut text).unwrap();
    text.lines()
        .filter(|line| *line != FILLER)
        .map(|line| format!("{line}\n"))
        .collect()
}

struct Volume(tempfile::TempDir);

impl Volume {
    fn new() -> Self {
        let volume = Self(tempfile::tempdir().unwrap());
        fs::create_dir(volume.path("core")).unwrap();
        volume.app(
            "page",
            "kind: static-spa\nentrypoint: index.html\n",
            "index.html",
            "the page",
        );
        volume
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn app(&self, name: &str, manifest: &str, file: &str, text: &str) {
        let dir = self.path("apps").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("manifest.yaml"),
            format!("name: {name}\nversion: 1.0.0\n{manifest}"),
        )
        .unwrap();
        fs::write(dir.join(file), text).unwrap();
    }
}

struct Edger {
    child: Child,
    /// Held, so an answer there is of this process: its log cannot say that it
    /// listens, because in these tests nobody reads it.
    port: Port,
}

impl Drop for Edger {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Reply {
    status: u16,
    body: String,
}

impl Edger {
    fn spawn(
        volume: &Volume,
        env: &[(&str, &str)],
        stdout: impl Into<Stdio>,
        stderr: impl Into<Stdio>,
    ) -> Self {
        let port = Port::free();
        let child = Command::new(env!("CARGO_BIN_EXE_edger"))
            .clean_env()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", volume.path("home"))
            .env("TMPDIR", volume.0.path())
            .env("NO_COLOR", "1")
            .env("ROOT_API_KEY", ROOT_KEY)
            .env("EDGER_BIND", "127.0.0.1")
            .env("PORT", port.number().to_string())
            .env("RUNTIME_WORKER_DIRS", volume.path("apps"))
            .env("EDGER_CORE_WORKER_DIR", volume.path("core"))
            .env("EDGER_CORE_WORKER_OVERLAY_DIR", volume.path("overlay"))
            .env("EDGER_API_KEYS_DB", volume.path("keys.db"))
            .env(
                "EDGER_DENO_BIN",
                std::env::var("EDGER_DENO_BIN").unwrap_or_else(|_| "deno".into()),
            )
            .envs(env.iter().copied())
            .current_dir(volume.0.path())
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .unwrap();
        Self { child, port }
    }

    /// Serving, with a log that nobody reads.
    fn stalled(volume: &Volume) -> (Self, PipeReader) {
        Self::stalled_with(volume, &[])
    }

    fn stalled_with(volume: &Volume, env: &[(&str, &str)]) -> (Self, PipeReader) {
        let (log, output) = full_pipe();
        let mut edger = Self::spawn(volume, env, output, Stdio::inherit());
        wait_until("answer of /ready", || {
            if let Some(status) = edger.child.try_wait().unwrap() {
                panic!("edger exited at boot ({status})");
            }
            TcpStream::connect(edger.address())
                .and_then(|stream| {
                    stream.set_read_timeout(Some(ANSWER_LIMIT))?;
                    try_ask(&mut BufReader::new(stream), "GET", "/ready")
                })
                .is_ok_and(|reply| reply.status == 200)
        });
        (edger, log)
    }

    fn address(&self) -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, self.port.number()))
    }

    #[track_caller]
    fn connect(&self) -> BufReader<TcpStream> {
        let stream = TcpStream::connect(self.address()).unwrap();
        stream.set_read_timeout(Some(ANSWER_LIMIT)).unwrap();
        stream.set_nodelay(true).unwrap();
        BufReader::new(stream)
    }

    #[track_caller]
    fn call(&self, method: &str, path: &str) -> Reply {
        ask(&mut self.connect(), method, path)
    }

    #[track_caller]
    fn get(&self, path: &str) -> Reply {
        self.call("GET", path)
    }

    fn metric(&self, name: &str) -> u64 {
        let metrics = self.get("/metrics").body;
        let line = metrics
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '));
        line.unwrap_or_else(|| panic!("no {name}:\n{metrics}"))
            .parse()
            .unwrap()
    }

    fn resident_bytes(&self) -> usize {
        let status = fs::read_to_string(format!("/proc/{}/status", self.child.id())).unwrap();
        let line = status.lines().find(|line| line.starts_with("VmRSS:"));
        let kib = line.unwrap().split_whitespace().nth(1).unwrap();
        kib.parse::<usize>().unwrap() * 1024
    }

    fn signal(&self, signal: &str) {
        let sent = Command::new("kill")
            .args([signal, &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
    }

    #[track_caller]
    fn wait_exit(&mut self) -> Option<i32> {
        let mut code = None;
        wait_until("exit", || {
            code = self.child.try_wait().unwrap();
            code.is_some()
        });
        code.unwrap().code()
    }
}

#[track_caller]
fn wait_until(what: &str, mut reached: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !reached() {
        assert!(Instant::now() < deadline, "no {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// One request on a connection that stays open.
#[track_caller]
fn ask(connection: &mut BufReader<TcpStream>, method: &str, path: &str) -> Reply {
    try_ask(connection, method, path).unwrap_or_else(|error| {
        panic!(
            "no answer for {method} {}: {error}",
            &path[..path.len().min(80)]
        )
    })
}

fn try_ask(
    connection: &mut BufReader<TcpStream>,
    method: &str,
    path: &str,
) -> std::io::Result<Reply> {
    write!(
        connection.get_mut(),
        "{method} {path} HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {ROOT_KEY}\r\naccept-encoding: identity\r\ncontent-length: 0\r\n\r\n"
    )?;
    let read_line = |connection: &mut BufReader<TcpStream>| {
        let mut line = String::new();
        match connection.read_line(&mut line)? {
            0 => Err(ErrorKind::UnexpectedEof.into()),
            _ => std::io::Result::Ok(line.trim_end().to_ascii_lowercase()),
        }
    };
    let status = read_line(connection)?;
    let status = status.split(' ').nth(1).unwrap().parse().unwrap();
    let (mut length, mut chunked) = (0, false);
    loop {
        let header = read_line(connection)?;
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("content-length: ") {
            length = value.parse().unwrap();
        }
        chunked |= header == "transfer-encoding: chunked";
    }
    let mut body = Vec::new();
    let mut take = |connection: &mut BufReader<TcpStream>, count: usize| {
        let start = body.len();
        body.resize(start + count, 0);
        connection.read_exact(&mut body[start..])
    };
    if chunked {
        loop {
            let size = usize::from_str_radix(&read_line(connection)?, 16).unwrap();
            take(connection, size)?;
            read_line(connection)?;
            if size == 0 {
                break;
            }
        }
    } else {
        take(connection, length)?;
    }
    Ok(Reply {
        status,
        body: String::from_utf8(body).unwrap(),
    })
}

/// The counts of the notices, in order.
fn notices(log: &str) -> Vec<u64> {
    log.lines()
        .filter_map(|line| {
            let count = line.split_once("dropped_lines=")?.1.parse().unwrap();
            assert!(line.contains(" WARN "), "{line}");
            Some(count)
        })
        .collect()
}

/// Every line starts with its own date: none was cut or joined to another one.
#[track_caller]
fn lines_are_whole(log: &str) {
    for line in log.lines() {
        assert!(
            line.starts_with("20") && line.matches("Z ").count() == 1,
            "{line}"
        );
    }
}

/// The 1,000 visits to `/page/visit-<n>-` are there, in order; what follows.
#[track_caller]
fn after_the_visits(log: &str) -> &str {
    let mut rest = log;
    for visit in 0..1_000 {
        let path = format!("path=\"/visit-{visit}-\"");
        let Some((_, after)) = rest.split_once(&path) else {
            panic!("{path} is missing or out of order");
        };
        rest = after;
    }
    rest
}

#[test]
fn visits_and_the_control_plane_answer_while_nobody_reads_the_log() {
    let volume = Volume::new();
    let (mut edger, log) = Edger::stalled(&volume);
    let mut connection = edger.connect();
    // Three lines each: more than the 8,192 of the queue, which are about 3 MiB.
    for visit in 0..4_000 {
        let reply = ask(&mut connection, "GET", &format!("/page/?visit={visit}"));
        assert_eq!(reply.status, 200);
        assert!(reply.body.contains("the page"));
    }
    assert_eq!(edger.get("/api/admin/workers").status, 200);
    let disabled = edger.call("POST", "/api/admin/workers/page/disable?version=1.0.0");
    assert_eq!(disabled.status, 200, "{}", disabled.body);
    assert_eq!(edger.get("/page/").status, 404);
    let enabled = edger.call("POST", "/api/admin/workers/page/enable?version=1.0.0");
    assert_eq!(enabled.status, 200, "{}", enabled.body);
    assert_eq!(edger.get("/page/").status, 200);
    let dropped = edger.metric("edger_log_dropped_lines_total");
    assert!(dropped > 0);

    // The reader is back: one notice with all of them, and then the log is as
    // it always was.
    let log = std::thread::spawn(move || read_to_end(log));
    wait_until("empty queue", || {
        let before = edger.metric("edger_log_dropped_lines_total");
        assert_eq!(edger.get("/page/").status, 200);
        edger.metric("edger_log_dropped_lines_total") == before
    });
    std::thread::sleep(READER_DELAY);
    let total = edger.metric("edger_log_dropped_lines_total");
    assert_eq!(edger.get("/page/?last").status, 200);
    edger.signal("-TERM");
    assert_eq!(edger.wait_exit(), Some(0));
    let log = log.join().unwrap();
    lines_are_whole(&log);
    assert_eq!(notices(&log), [total]);
    let after = log.split_once("dropped_lines=").unwrap().1;
    assert!(after.contains("edger.dispatch"), "{after}");
    assert!(after.contains("shutting down the worker pool"), "{after}");
}

/// The other way to build the subscriber, with a collector that is not there.
#[cfg(feature = "otel")]
#[test]
fn with_otel_on_the_visits_answer_and_the_exit_writes_the_queue() {
    let volume = Volume::new();
    let env = [
        ("EDGER_OTEL_ENABLED", "true"),
        ("EDGER_OTEL_REQUIRED", "true"),
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:1"),
        ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
    ];
    let (mut edger, log) = Edger::stalled_with(&volume, &env);
    let mut connection = edger.connect();
    for visit in 0..1_000 {
        let path = format!("/page/visit-{visit}-");
        assert_eq!(ask(&mut connection, "GET", &path).status, 200);
    }
    drop(connection);
    edger.signal("-TERM");
    std::thread::sleep(READER_DELAY);
    let log = read_to_end(log);
    assert_eq!(edger.wait_exit(), Some(0));
    lines_are_whole(&log);
    let rest = after_the_visits(&log);
    assert!(rest.contains("shutting down the worker pool"), "{rest}");
}

#[test]
fn the_memory_does_not_grow_with_what_nobody_reads() {
    const PATH: usize = 16 * 1024;
    let volume = Volume::new();
    let (edger, _log) = Edger::stalled(&volume);
    let mut connection = edger.connect();
    let long = format!("/page/{}", "x".repeat(PATH));
    // 8 MiB of the queue are 512 of these: the limit in lines is far away.
    let visit = |connection: &mut BufReader<TcpStream>, times: usize| {
        for _ in 0..times {
            assert_eq!(ask(connection, "GET", &long).status, 200);
        }
    };
    visit(&mut connection, 1_000);
    let dropped = edger.metric("edger_log_dropped_lines_total");
    assert!(dropped > 0, "the queue took more than 8 MiB");
    let before = edger.resident_bytes();
    visit(&mut connection, 4_000);
    assert!(edger.metric("edger_log_dropped_lines_total") >= dropped + 4_000);
    let grown = edger.resident_bytes().saturating_sub(before);
    // 64 MiB of lines went by.
    assert!(grown < 24 * 1024 * 1024, "{grown} bytes more");
}

#[test]
fn an_exit_writes_what_is_in_the_queue() {
    for (signal, name) in [("-TERM", "SIGTERM"), ("-INT", "SIGINT")] {
        let volume = Volume::new();
        let (mut edger, log) = Edger::stalled(&volume);
        let mut connection = edger.connect();
        for visit in 0..1_000 {
            let path = format!("/page/visit-{visit}-");
            assert_eq!(ask(&mut connection, "GET", &path).status, 200);
        }
        drop(connection);
        edger.signal(signal);
        std::thread::sleep(READER_DELAY);
        let log = read_to_end(log);
        assert_eq!(edger.wait_exit(), Some(0));
        lines_are_whole(&log);
        assert_eq!(notices(&log), [0_u64; 0]);
        let rest = after_the_visits(&log);
        assert!(rest.contains(&format!("{name} received")), "{rest}");
        assert!(rest.contains("shutting down the worker pool"), "{rest}");
    }
}

#[test]
fn an_exit_does_not_wait_for_a_reader_that_does_not_come_back() {
    let volume = Volume::new();
    let (mut edger, _log) = Edger::stalled(&volume);
    assert_eq!(edger.get("/page/").status, 200);
    let started = Instant::now();
    edger.signal("-TERM");
    assert_eq!(edger.wait_exit(), Some(0));
    let took = started.elapsed();
    // It did wait for the queue, and what the rest of the exit takes is little.
    assert!(took >= Duration::from_millis(900), "{took:?}");
    assert!(took < Duration::from_secs(4), "{took:?}");
}

#[test]
fn an_error_at_boot_is_written_and_does_not_hold_the_exit() {
    let volume = Volume::new();
    let env = [("EDGER_RESERVED_HOSTS", "https://not-a-host")];
    for reads in [true, false] {
        let (log, output) = full_pipe();
        let (errors, error_output) = full_pipe();
        let mut edger = Edger::spawn(&volume, &env, output, error_output);
        if reads {
            std::thread::sleep(READER_DELAY);
            let errors = read_to_end(errors);
            assert!(errors.starts_with("Error: "), "{errors}");
            assert!(errors.contains("https://not-a-host"), "{errors}");
        } else {
            wait_until("exit with both outputs full", || {
                edger.child.try_wait().unwrap().is_some()
            });
        }
        assert_eq!(edger.wait_exit(), Some(1));
        drop(log);
    }
}

#[test]
fn a_signal_during_the_boot_is_written_before_the_exit() {
    let volume = Volume::new();
    let (started, ended) = (volume.path("started"), volume.path("ended"));
    let release = format!(
        "kind: static-spa\nentrypoint: index.html\nrelease: \"echo x > {}; sleep 0.5; echo x > {}\"\n",
        started.display(),
        ended.display()
    );
    volume.app("held", &release, "index.html", "held");
    let (log, output) = full_pipe();
    let mut edger = Edger::spawn(&volume, &[], output, Stdio::inherit());
    wait_until("release", || started.exists());
    edger.signal("-TERM");
    wait_until("end of the release", || ended.exists());
    std::thread::sleep(READER_DELAY);
    let log = read_to_end(log);
    assert_eq!(edger.wait_exit(), Some(143));
    lines_are_whole(&log);
    assert!(log.contains("the signal arrived during the boot"), "{log}");
}

#[test]
fn a_closed_output_does_not_stop_the_program() {
    let volume = Volume::new();
    let (mut edger, log) = Edger::stalled(&volume);
    drop(log);
    let before = edger.metric("edger_log_dropped_lines_total");
    for _ in 0..100 {
        assert_eq!(edger.get("/page/").status, 200);
    }
    wait_until("count of the lost lines", || {
        edger.metric("edger_log_dropped_lines_total") >= before + 100
    });
    let spent = cpu_ticks(edger.child.id());
    std::thread::sleep(Duration::from_secs(1));
    // 100 ticks are one second of one core.
    assert!(cpu_ticks(edger.child.id()) - spent < 50, "it loops");
    let started = Instant::now();
    edger.signal("-TERM");
    assert_eq!(edger.wait_exit(), Some(0));
    assert!(started.elapsed() < Duration::from_secs(4));
}

fn cpu_ticks(pid: u32) -> u64 {
    let stat = fs::read_to_string(Path::new("/proc").join(pid.to_string()).join("stat")).unwrap();
    let fields: Vec<_> = stat.rsplit_once(')').unwrap().1.split(' ').collect();
    fields[12].parse::<u64>().unwrap() + fields[13].parse::<u64>().unwrap()
}

/// Real Deno: an app that answers at once, one that streams, the cron and the
/// change of leader, with two instances whose logs nobody reads.
#[test]
fn apps_the_cron_and_the_change_of_leader_go_on_while_nobody_reads_the_log() {
    let volume = Volume::new();
    volume.app(
        "clock",
        "entrypoint: index.ts\ncron:\n  - schedule: \"@every 1s\"\n    path: /tick\n",
        "index.ts",
        r#"let ticks = 0;
Deno.serve((req) => {
  const { pathname } = new URL(req.url);
  if (pathname === "/tick") ticks += 1;
  if (pathname !== "/stream") return new Response(String(ticks));
  let sent = 0;
  return new Response(new ReadableStream({
    pull(c) {
      if (sent++ === 20) return c.close();
      c.enqueue(new TextEncoder().encode("part "));
    },
  }));
});
"#,
    );
    let (mut first, _first_log) = Edger::stalled(&volume);
    let mut connection = first.connect();
    for _ in 0..200 {
        assert_eq!(ask(&mut connection, "GET", "/clock/").status, 200);
        let streamed = ask(&mut connection, "GET", "/clock/stream");
        assert_eq!((streamed.status, streamed.body), (200, "part ".repeat(20)));
    }
    drop(connection);
    let ticks = |edger: &Edger| edger.get("/clock/").body.parse::<u64>().unwrap();
    let before = ticks(&first);
    wait_until("cron on the first one", || ticks(&first) >= before + 2);

    let (second, _second_log) = Edger::stalled(&volume);
    assert_eq!(first.metric("edger_leader"), 1);
    assert_eq!(second.metric("edger_leader"), 0);
    first.signal("-TERM");
    wait_until("new leader", || second.metric("edger_leader") == 1);
    assert_eq!(first.wait_exit(), Some(0));
    let before = ticks(&second);
    wait_until("cron on the second one", || ticks(&second) >= before + 2);
    assert_eq!(second.get("/clock/stream").body, "part ".repeat(20));
}
