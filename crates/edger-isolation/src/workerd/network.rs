//! Which addresses an app on workerd reaches (EDG-231): the ones of `allowNet` in
//! its manifest, else the ones of the operator, else none.
//!
//! workerd has no such list, so two things outside of it make one. Each process
//! has a [`Gate`], an HTTP proxy of EdgeR on the loopback address that only lets
//! the listed destinations through: `fetch`, outgoing WebSockets and `node:https`
//! go by it. `connect()` and `node:net` do not, and for them the kernel
//! ([`only_tcp_port`]) refuses every TCP port but the one of the gate. Neither is
//! enough alone.

use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use edger_core::classify_egress_ip;
use http_body_util::{Either, Empty};
use hyper::body::Incoming;
use hyper::header::{HeaderValue, CONNECTION, HOST, PROXY_AUTHORIZATION, UPGRADE};
use hyper::http::uri::{Authority, Scheme};
use hyper::service::service_fn;
use hyper::upgrade::OnUpgrade;
use hyper::{Method, Request, Response, Uri};
use hyper_util::rt::TokioIo;
use tokio::net::{lookup_host, TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

use crate::multiproc::{ConsoleLogContext, ConsoleLogRecord, ConsoleLogSender, ConsoleStream};

/// Connections of one process at a time; the next one waits.
const MAX_CONNECTIONS: usize = 256;
const DIAL_LIMIT: Duration = Duration::from_secs(10);
/// Refusals that one process says in the console of its app.
const MAX_SAID: usize = 32;

/// Whether an app may reach this address at all, whatever its list says.
pub type AddressCheck = Arc<dyn Fn(IpAddr) -> bool + Send + Sync>;

/// What the operator decides about the network of the apps.
#[derive(Clone)]
pub struct WorkerdNetwork {
    /// For the apps that declare no `allowNet`.
    default: NetworkRules,
    /// Nobody said anything, so they are closed.
    unsaid: bool,
    check: AddressCheck,
}

impl Default for WorkerdNetwork {
    fn default() -> Self {
        Self::new(None, Arc::new(|ip| classify_egress_ip(ip, &[]).is_ok()))
    }
}

impl WorkerdNetwork {
    /// `default` as in `EDGER_WORKERD_ALLOW_NET`: `true` opens, a list limits, and
    /// the rest closes. A list that cannot be read closes too, with a `warn`.
    pub fn new(default: Option<&str>, check: AddressCheck) -> Self {
        let said = default.map(str::trim).unwrap_or_default();
        let rules = match said {
            "" | "false" | "0" | "none" => NetworkRules::closed(),
            "true" | "1" => NetworkRules::Open,
            hosts => {
                let hosts: Vec<_> = hosts.split(',').map(str::to_string).collect();
                NetworkRules::listed(&hosts).unwrap_or_else(|reason| {
                    tracing::warn!(
                        %reason,
                        "EDGER_WORKERD_ALLOW_NET cannot be read; apps without allowNet reach no address"
                    );
                    NetworkRules::closed()
                })
            }
        };
        Self {
            default: rules,
            unsaid: said.is_empty(),
            check,
        }
    }

    /// The rules of a version, by the `allowNet` of its manifest.
    pub(super) fn of(&self, allow_net: Option<&[String]>) -> Result<NetworkRules, String> {
        allow_net.map_or_else(|| Ok(self.default.clone()), NetworkRules::listed)
    }

    pub(super) fn closed_by_default(&self, allow_net: Option<&[String]>) -> bool {
        allow_net.is_none() && self.unsaid
    }

    pub(super) fn check(&self) -> AddressCheck {
        Arc::clone(&self.check)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum NetworkRules {
    /// Every public address, which workerd itself limits.
    Open,
    Only(Vec<Rule>),
}

impl NetworkRules {
    fn closed() -> Self {
        Self::Only(Vec::new())
    }

    /// Every entry has to be understood: one that is not would be a limit that the
    /// author believes in and that does not exist.
    pub(super) fn listed(hosts: &[String]) -> Result<Self, String> {
        let hosts = hosts.iter().map(|host| host.trim());
        let rules = hosts.filter(|host| !host.is_empty()).map(|host| {
            Rule::parse(host).ok_or_else(|| {
                let shown: String = host.chars().take(100).collect();
                format!("{shown:?} is not a host, *.host or IP address, with or without a port")
            })
        });
        rules.collect::<Result<_, _>>().map(Self::Only)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Rule {
    host: RuleHost,
    /// `None` for every port.
    port: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RuleHost {
    Exact(Host),
    /// With the dot before it: only what is below the name, never the name.
    Below(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Host {
    Name(String),
    Ip(IpAddr),
}

impl Rule {
    fn parse(text: &str) -> Option<Self> {
        if let Ok(ip) = text.parse::<Ipv6Addr>() {
            return Some(Self {
                host: RuleHost::Exact(Host::Ip(ip.into())),
                port: None,
            });
        }
        let (host, port) = split_port(text)?;
        let host = match host.strip_prefix("*.") {
            Some(parent) => match Host::parse(parent)? {
                Host::Name(name) => RuleHost::Below(format!(".{name}")),
                Host::Ip(_) => return None,
            },
            None => RuleHost::Exact(Host::parse(host)?),
        };
        Some(Self { host, port })
    }

    fn allows(&self, destination: &Destination) -> bool {
        self.port.is_none_or(|port| port == destination.port)
            && match (&self.host, &destination.host) {
                (RuleHost::Exact(rule), host) => rule == host,
                (RuleHost::Below(parent), Host::Name(name)) => {
                    name.len() > parent.len() && name.ends_with(parent.as_str())
                }
                (RuleHost::Below(_), Host::Ip(_)) => false,
            }
    }
}

/// `host`, `host:port`, `[v6]` or `[v6]:port`.
fn split_port(text: &str) -> Option<(&str, Option<u16>)> {
    let (host, port) = if let Some(rest) = text.strip_prefix('[') {
        let (ip, rest) = rest.split_once(']')?;
        ip.parse::<Ipv6Addr>().ok()?;
        match rest {
            "" => (ip, None),
            rest => (ip, Some(rest.strip_prefix(':')?)),
        }
    } else {
        match text.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (text, None),
        }
    };
    let Some(port) = port else {
        return Some((host, None));
    };
    let digits = port.bytes().all(|byte| byte.is_ascii_digit());
    let port = port.parse().ok().filter(|port| digits && *port != 0)?;
    Some((host, Some(port)))
}

impl Host {
    /// A DNS name, in lower case and without its final dot, or an address.
    fn parse(text: &str) -> Option<Self> {
        if let Ok(ip) = text.parse::<IpAddr>() {
            return Some(Self::Ip(ip));
        }
        let name = text.strip_suffix('.').unwrap_or(text).to_ascii_lowercase();
        let readable = name.len() <= 253
            && name.split('.').all(|label| {
                !label.is_empty()
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            });
        // `127.1` and `2130706433` are addresses for the system, not names.
        let last = name.rsplit('.').next().unwrap_or_default();
        let number = last.starts_with(|first: char| first.is_ascii_digit())
            && (last.starts_with("0x") || last.bytes().all(|byte| byte.is_ascii_digit()));
        (readable && !number).then_some(Self::Name(name))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Destination {
    host: Host,
    port: u16,
}

impl Destination {
    fn of(authority: &Authority, default_port: Option<u16>) -> Option<Self> {
        let (host, port) = split_port(authority.as_str())?;
        Some(Self {
            host: Host::parse(host)?,
            port: port.or(default_port)?,
        })
    }
}

impl std::fmt::Display for Destination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.host {
            Host::Name(name) => write!(f, "{name}:{}", self.port),
            Host::Ip(ip) => SocketAddr::new(*ip, self.port).fmt(f),
        }
    }
}

/// Why a call did not go out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Refusal {
    Unreadable,
    Unlisted,
    Private,
    Unreachable,
}

impl Refusal {
    fn reason(self) -> &'static str {
        match self {
            Self::Unreadable => "the destination of the call cannot be read",
            Self::Unlisted => "it is not an address that allowNet gives to this app",
            Self::Private => "it is an address that no app may reach",
            Self::Unreachable => "it does not answer",
        }
    }
}

/// The way out of one process, as long as this lives.
pub(super) struct Gate {
    port: u16,
    process: Arc<OnceLock<String>>,
    serving: JoinHandle<()>,
}

impl Drop for Gate {
    fn drop(&mut self) {
        // With it go the connections that it has.
        self.serving.abort();
    }
}

struct Door {
    rules: Vec<Rule>,
    check: AddressCheck,
    worker: ConsoleLogContext,
    console: Option<ConsoleLogSender>,
    process: Arc<OnceLock<String>>,
    said: Mutex<HashSet<(Option<Destination>, Refusal)>>,
}

impl Gate {
    pub(super) async fn open(
        rules: Vec<Rule>,
        check: AddressCheck,
        worker: ConsoleLogContext,
        console: Option<ConsoleLogSender>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let process = Arc::new(OnceLock::new());
        let door = Arc::new(Door {
            rules,
            check,
            worker,
            console,
            process: Arc::clone(&process),
            said: Mutex::default(),
        });
        Ok(Self {
            port,
            process,
            serving: tokio::spawn(serve(listener, door)),
        })
    }

    pub(super) fn port(&self) -> u16 {
        self.port
    }

    pub(super) fn address(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The process that it serves, for the lines in the console.
    pub(super) fn serves(&self, process: &str) {
        let _ = self.process.set(process.to_string());
    }
}

async fn serve(listener: TcpListener, door: Arc<Door>) {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut connections = JoinSet::new();
    loop {
        let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
            return;
        };
        while connections.try_join_next().is_some() {}
        match listener.accept().await {
            Ok((stream, _)) => {
                let door = Arc::clone(&door);
                connections.spawn(async move {
                    door.serve(stream).await;
                    drop(slot);
                });
            }
            // No more open files: a busy loop would not help.
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

type Answer = Response<Either<Incoming, Empty<Bytes>>>;

impl Door {
    async fn serve(&self, stream: TcpStream) {
        let tunnel = Mutex::new(None);
        let service = service_fn(|request| self.answer(request, &tunnel));
        // An error is a call that was refused, or a side that left.
        let served = hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(stream), service)
            .with_upgrades()
            .await;
        let tunnel = tunnel.into_inner().unwrap_or_else(PoisonError::into_inner);
        if let (Ok(()), Some((app, mut destination))) = (served, tunnel) {
            if let Ok(app) = app.await {
                let mut app = TokioIo::new(app);
                let _ = tokio::io::copy_bidirectional(&mut app, &mut destination).await;
            }
        }
    }

    /// An error closes the connection without an answer, so that `fetch` fails: an
    /// answer of EdgeR would look like one of the destination.
    async fn answer(
        &self,
        mut request: Request<Incoming>,
        tunnel: &Mutex<Option<(OnUpgrade, TcpStream)>>,
    ) -> Result<Answer, io::Error> {
        let connects = request.method() == Method::CONNECT;
        let authority = request.uri().authority().cloned();
        // An outgoing WebSocket without TLS would need a tunnel of its own.
        let readable = connects
            || (request.uri().scheme() == Some(&Scheme::HTTP)
                && !request.headers().contains_key(UPGRADE));
        let destination = authority
            .as_ref()
            .filter(|_| readable)
            .and_then(|authority| Destination::of(authority, (!connects).then_some(80)));
        let (Some(authority), Some(destination)) = (authority, destination) else {
            return Err(self.refuse(None, Refusal::Unreadable));
        };
        let stream = match self.dial(&destination).await {
            Ok(stream) => stream,
            Err(refusal) => return Err(self.refuse(Some(destination), refusal)),
        };
        if connects {
            let app = hyper::upgrade::on(&mut request);
            *tunnel.lock().unwrap_or_else(PoisonError::into_inner) = Some((app, stream));
            return Ok(Response::new(Either::Right(Empty::new())));
        }
        forward(request, &authority, stream)
            .await
            .map_err(io::Error::other)
    }

    /// Only a checked address is dialled, and never a name: its answer could change
    /// in between.
    async fn dial(&self, destination: &Destination) -> Result<TcpStream, Refusal> {
        if !self.rules.iter().any(|rule| rule.allows(destination)) {
            return Err(Refusal::Unlisted);
        }
        let port = destination.port;
        let connection = async {
            let addresses: Vec<_> = match &destination.host {
                Host::Ip(ip) => vec![SocketAddr::new(*ip, port)],
                Host::Name(name) => lookup_host((name.as_str(), port))
                    .await
                    .map_err(|_| Refusal::Unreachable)?
                    .collect(),
            };
            if addresses.iter().any(|address| !(self.check)(address.ip())) {
                return Err(Refusal::Private);
            }
            TcpStream::connect(addresses.as_slice())
                .await
                .map_err(|_| Refusal::Unreachable)
        };
        timeout(DIAL_LIMIT, connection)
            .await
            .unwrap_or(Err(Refusal::Unreachable))
    }

    /// workerd tells the app only that the connection failed, so its console gets
    /// the reason, once for each destination.
    fn refuse(&self, destination: Option<Destination>, refusal: Refusal) -> io::Error {
        let reason = refusal.reason();
        let to = destination
            .as_ref()
            .map_or_else(|| "a call".to_string(), |to| format!("a call to {to}"));
        let message = format!("EdgeR: {to} did not go out: {reason}");
        let mut said = self.said.lock().unwrap_or_else(PoisonError::into_inner);
        if said.len() < MAX_SAID && said.insert((destination, refusal)) {
            drop(said);
            self.say(message.clone());
        }
        io::Error::other(message)
    }

    fn say(&self, message: String) {
        let Some(console) = &self.console else {
            tracing::warn!(worker = %self.worker.worker, version = %self.worker.version, "{message}");
            return;
        };
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        // A full queue loses the line, as it loses one of the app.
        let _ = console.try_send(ConsoleLogRecord {
            at_ms: now.unwrap_or_default().as_millis(),
            context: self.worker.clone(),
            process_id: self.process.get().cloned().unwrap_or_default(),
            stream: ConsoleStream::Stderr,
            message,
            truncated: false,
            dropped_before: 0,
        });
    }
}

/// One request without TLS, in a connection of its own.
async fn forward(
    mut request: Request<Incoming>,
    authority: &Authority,
    stream: TcpStream,
) -> Result<Answer, Box<dyn std::error::Error + Send + Sync>> {
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    // It ends with the body of the answer.
    tokio::spawn(connection);
    let path = request
        .uri()
        .path_and_query()
        .map_or("/", |path| path.as_str());
    *request.uri_mut() = path.parse::<Uri>()?;
    let headers = request.headers_mut();
    headers.remove(CONNECTION);
    headers.remove("proxy-connection");
    headers.remove(PROXY_AUTHORIZATION);
    // What the list allowed, and not what the app wrote.
    headers.insert(HOST, HeaderValue::from_str(authority.as_str())?);
    let mut response = sender.send_request(request).await?;
    response.headers_mut().remove(CONNECTION);
    Ok(response.map(Either::Left))
}

/// From its start, the process opens TCP connections to this port and to no other
/// one, whatever the address (Landlock, Linux 6.7 or newer).
#[cfg(target_os = "linux")]
pub(super) fn only_tcp_port(command: &mut tokio::process::Command, port: u16) -> io::Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    const ACCESS_NET_CONNECT_TCP: u64 = 1 << 1;
    const RULE_NET_PORT: libc::c_int = 2;
    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
    }
    #[repr(C)]
    struct NetPortAttr {
        allowed_access: u64,
        port: u64,
    }
    fn done(result: libc::c_long) -> io::Result<libc::c_long> {
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(result)
    }

    let attr = RulesetAttr {
        handled_access_fs: 0,
        handled_access_net: ACCESS_NET_CONNECT_TCP,
    };
    // SAFETY: the structure and its size are the ones that the kernel reads. The
    // descriptor is new, is of this call alone and closes on `exec`.
    let ruleset = unsafe {
        let size = std::mem::size_of::<RulesetAttr>();
        let fd = done(libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const RulesetAttr,
            size,
            0u32,
        ))?;
        OwnedFd::from_raw_fd(fd as libc::c_int)
    };
    let rule = NetPortAttr {
        allowed_access: ACCESS_NET_CONNECT_TCP,
        port: port.into(),
    };
    // SAFETY: as above.
    done(unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset.as_raw_fd(),
            RULE_NET_PORT,
            &rule as *const NetPortAttr,
            0u32,
        )
    })?;
    // SAFETY: between `fork` and `exec` it only makes two system calls that are
    // async-signal-safe, and allocates nothing.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            done(libc::syscall(
                libc::SYS_landlock_restrict_self,
                ruleset.as_raw_fd(),
                0u32,
            ))
            .map(drop)
        });
    }
    Ok(())
}

/// Only for development: `connect()` goes around the gate there.
#[cfg(not(target_os = "linux"))]
pub(super) fn only_tcp_port(_command: &mut tokio::process::Command, _port: u16) -> io::Result<()> {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        tracing::warn!("this system has no Landlock: allowNet limits fetch, and not connect()");
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn rules(hosts: &[&str]) -> Vec<Rule> {
        let hosts: Vec<_> = hosts.iter().map(|host| host.to_string()).collect();
        match NetworkRules::listed(&hosts).unwrap() {
            NetworkRules::Only(rules) => rules,
            NetworkRules::Open => unreachable!("a list never opens"),
        }
    }

    fn allows(rule: &str, destination: &str) -> bool {
        let destination = destination.parse::<Authority>().unwrap();
        let destination = Destination::of(&destination, None).expect("a destination");
        rules(&[rule])[0].allows(&destination)
    }

    #[test]
    fn a_rule_allows_its_host_and_its_port() {
        for (rule, yes, no) in [
            (
                "api.test",
                &["api.test:443", "API.test.:80"][..],
                &["x.api.test:443", "api.test.evil:443", "xapi.test:443"][..],
            ),
            (
                "Api.Test.:443",
                &["api.test:443"],
                &["api.test:80", "api.test:4430"],
            ),
            (
                "*.api.test",
                &["a.api.test:1", "a.b.api.test:443"],
                &["api.test:443", "xapi.test:443", "1.2.3.4:443"],
            ),
            ("*.api.test:443", &["a.api.test:443"], &["a.api.test:80"]),
            ("1.2.3.4", &["1.2.3.4:443"], &["1.2.3.5:443", "a.test:443"]),
            (
                "2606:4700::1111",
                &["[2606:4700::1111]:443"],
                &["[2606:4700::1112]:443"],
            ),
            (
                "[2606:4700::1111]:443",
                &["[2606:4700:0::1111]:443"],
                &["[2606:4700::1111]:80"],
            ),
        ] {
            for destination in yes {
                assert!(allows(rule, destination), "{rule} {destination}");
            }
            for destination in no {
                assert!(!allows(rule, destination), "{rule} {destination}");
            }
        }
    }

    #[test]
    fn what_is_not_a_host_is_refused_and_named() {
        for entry in [
            "https://api.test",
            "api.test/v1",
            "api.test:",
            "api.test:0",
            "api.test:65536",
            "api.test:+1",
            "api.test:443:1",
            "*",
            "*.",
            "*.1.2.3.4",
            "a*.test",
            "a..test",
            ".test",
            "user@api.test",
            "10.0.0.0/8",
            "127.1",
            "0x7f.0x1",
            "2130706433",
            "[::1",
            "[api.test]:1",
            "[::1]443",
            "caf\u{e9}.test",
            "a b.test",
        ] {
            let reason = NetworkRules::listed(&[entry.to_string()]).unwrap_err();
            assert!(reason.contains(&format!("{entry:?}")), "{entry}: {reason}");
        }
    }

    #[test]
    fn the_manifest_wins_over_the_operator_who_wins_over_a_closed_network() {
        let check = || -> AddressCheck { Arc::new(|_| true) };
        let listed = ["a.test".to_string()];
        for closed in [
            None,
            Some(""),
            Some(" "),
            Some("false"),
            Some("0"),
            Some("none"),
            Some("https://x"),
        ] {
            let network = WorkerdNetwork::new(closed, check());
            assert_eq!(network.of(None), Ok(NetworkRules::closed()), "{closed:?}");
            assert_eq!(
                network.of(Some(&listed)),
                Ok(NetworkRules::Only(rules(&["a.test"])))
            );
            let unsaid = closed.is_none_or(|said| said.trim().is_empty());
            assert_eq!(network.closed_by_default(None), unsaid, "{closed:?}");
            assert!(!network.closed_by_default(Some(&[])));
        }
        for open in ["true", " 1 "] {
            let network = WorkerdNetwork::new(Some(open), check());
            assert_eq!(network.of(None), Ok(NetworkRules::Open));
            assert_eq!(network.of(Some(&[])), Ok(NetworkRules::closed()));
        }
        let network = WorkerdNetwork::new(Some("a.test, b.test:1"), check());
        assert_eq!(
            network.of(None),
            Ok(NetworkRules::Only(rules(&["a.test", "b.test:1"])))
        );
    }

    /// An app that receives what `fetch` and `connect` would send, as bytes.
    struct Lab {
        gate: Gate,
        console: tokio::sync::mpsc::Receiver<ConsoleLogRecord>,
    }

    impl Lab {
        async fn new(hosts: &[&str], check: AddressCheck) -> Self {
            let (sender, console) = tokio::sync::mpsc::channel(64);
            let worker = ConsoleLogContext {
                namespace: None,
                worker: "app".into(),
                version: "1.0.0".into(),
            };
            let gate = Gate::open(rules(hosts), check, worker, Some(sender))
                .await
                .unwrap();
            gate.serves("7-1");
            Self { gate, console }
        }

        async fn send(&self, head: &str) -> TcpStream {
            let mut app = TcpStream::connect(("127.0.0.1", self.gate.port()))
                .await
                .unwrap();
            app.write_all(head.as_bytes()).await.unwrap();
            app
        }

        /// All that the app receives until the end of the connection.
        async fn answer(&self, head: &str) -> String {
            let mut app = self.send(head).await;
            let mut answer = Vec::new();
            let read = timeout(Duration::from_secs(20), app.read_to_end(&mut answer));
            read.await.expect("the connection ends").unwrap_or_default();
            String::from_utf8(answer).unwrap()
        }

        fn said(&mut self) -> Vec<String> {
            std::iter::from_fn(|| self.console.try_recv().ok())
                .map(|line| {
                    assert_eq!(line.process_id, "7-1");
                    line.message
                })
                .collect()
        }
    }

    fn any() -> AddressCheck {
        Arc::new(|_| true)
    }

    /// One connection: gives back what it received until an empty line, after `reply`.
    async fn destination(reply: &'static str) -> (u16, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            while !received.ends_with(b"\r\n\r\n") {
                received.push(stream.read_u8().await.unwrap());
            }
            stream.write_all(reply.as_bytes()).await.unwrap();
            String::from_utf8(received).unwrap()
        });
        (port, served)
    }

    #[tokio::test]
    async fn a_tunnel_carries_both_ways_to_a_listed_destination() {
        let (port, served) = destination("the answer").await;
        let lab = Lab::new(&["127.0.0.1"], any()).await;
        let mut app = lab
            .send(&format!(
                "CONNECT 127.0.0.1:{port} HTTP/1.1\r\nhost: x\r\n\r\n"
            ))
            .await;
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(app.read_u8().await.unwrap());
        }
        assert!(head.starts_with(b"HTTP/1.1 200"));
        app.write_all(b"any bytes\r\n\r\n").await.unwrap();
        let mut answer = String::new();
        app.read_to_string(&mut answer).await.unwrap();
        assert_eq!(answer, "the answer");
        assert_eq!(served.await.unwrap(), "any bytes\r\n\r\n");
    }

    #[tokio::test]
    async fn a_call_without_tls_goes_out_with_the_host_that_the_list_allowed() {
        let (port, served) =
            destination("HTTP/1.1 201 Created\r\ncontent-length: 2\r\n\r\nok").await;
        let lab = Lab::new(&["127.0.0.1"], any()).await;
        let answer = lab
            .answer(&format!(
                "GET http://127.0.0.1:{port}/a?b=1 HTTP/1.1\r\nhost: other.test\r\nproxy-authorization: x\r\nx-own: 1\r\nconnection: close\r\n\r\n"
            ))
            .await;
        assert!(
            answer.starts_with("HTTP/1.1 201") && answer.ends_with("\r\n\r\nok"),
            "{answer}"
        );
        let received = served.await.unwrap().to_lowercase();
        assert!(
            received.starts_with("get /a?b=1 http/1.1\r\n"),
            "{received}"
        );
        assert!(
            received.contains(&format!("host: 127.0.0.1:{port}\r\n")),
            "{received}"
        );
        assert!(received.contains("x-own: 1"), "{received}");
        assert!(
            !received.contains("other.test") && !received.contains("proxy-"),
            "{received}"
        );
    }

    #[tokio::test]
    async fn a_refused_call_gets_no_answer_and_the_console_says_why_once() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut lab = Lab::new(&["localhost"], Arc::new(|ip: IpAddr| !ip.is_loopback())).await;
        for _ in 0..2 {
            for head in [
                format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n"),
                format!("GET http://other.test:{port}/ HTTP/1.1\r\nhost: localhost\r\n\r\n"),
                // A listed name with a private address.
                format!("CONNECT localhost:{port} HTTP/1.1\r\n\r\n"),
                "GET /ready HTTP/1.1\r\nhost: localhost\r\n\r\n".to_string(),
                "GET https://localhost/ HTTP/1.1\r\nhost: localhost\r\n\r\n".to_string(),
                "GET http://localhost/ HTTP/1.1\r\nhost: localhost\r\nconnection: upgrade\r\nupgrade: websocket\r\n\r\n".to_string(),
            ] {
                assert_eq!(lab.answer(&head).await, "", "{head}");
            }
        }
        let unlisted = "did not go out: it is not an address that allowNet gives to this app";
        assert_eq!(
            lab.said(),
            [
                format!("EdgeR: a call to 127.0.0.1:{port} {unlisted}"),
                format!("EdgeR: a call to other.test:{port} {unlisted}"),
                format!("EdgeR: a call to localhost:{port} did not go out: it is an address that no app may reach"),
                "EdgeR: a call did not go out: the destination of the call cannot be read".to_string(),
            ]
        );
        let knocked = timeout(Duration::from_millis(200), listener.accept()).await;
        assert!(knocked.is_err(), "the destination was reached");
    }

    #[tokio::test]
    async fn nothing_of_a_gate_stays_after_it() {
        let (port, _served) = destination("").await;
        let lab = Lab::new(&["127.0.0.1"], any()).await;
        let own = lab.gate.port();
        let mut app = lab
            .send(&format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n"))
            .await;
        assert_eq!(app.read_u8().await.unwrap(), b'H');
        drop(lab);
        let mut rest = Vec::new();
        let ended = timeout(Duration::from_secs(20), app.read_to_end(&mut rest)).await;
        assert!(ended.is_ok(), "the tunnel stayed open");
        assert!(TcpStream::connect(("127.0.0.1", own)).await.is_err());
    }

    /// What `connect()` of an app would do: the limit is of the process, not of
    /// workerd.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_kernel_keeps_a_process_to_one_port() {
        let gate = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = |listener: &TcpListener| listener.local_addr().unwrap().port();
        let reaches = |to: u16| {
            let mut command = tokio::process::Command::new("bash");
            command.args(["-c", &format!("exec 3<>/dev/tcp/127.0.0.1/{to}")]);
            only_tcp_port(&mut command, port(&gate)).unwrap();
            async move { command.output().await.unwrap() }
        };
        assert!(reaches(port(&gate)).await.status.success());
        let refused = reaches(port(&other)).await;
        assert!(!refused.status.success());
        let reason = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert!(reason.contains("Permission denied"), "{reason}");
    }
}
