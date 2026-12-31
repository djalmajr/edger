//! (EDG-218) Access statistics of each app, kept on the volume.
//!
//! Every answer of an app that comes out of `dispatch_worker` is counted:
//! requests, bytes as they left (after compression), statuses, the time to
//! the head of the answer, unique visitors (HyperLogLog of a daily-salted
//! HMAC of the address and the User-Agent) and four short lists of keys
//! (paths, countries, referrer origins, devices). The numbers live in
//! SQLite next to the other state of the volume, at
//! `<first worker root>/.edger/access-stats.db`, for `days` days (30 by
//! default). Nothing reaches the file raw: the address, the User-Agent, the
//! cookies and every other header value are never written, and a visitor is
//! one 64-bit hash.
//!
//! The request never waits for the disk: it sends one small sample through
//! a bounded channel (`try_send`); a full channel drops the visit and raises
//! `edger_access_stats_dropped_total`. One thread of its own adds the
//! samples up in memory and writes every 10 s, and once more at the exit
//! (200 ms at most). A failure of the store never reaches a visit: one
//! `warn` per minute, the numbers of at most one hour kept, and a retry; a
//! damaged file is renamed to `access-stats.db.damaged` and a new one
//! begins.
//!
//! Two processes share the file during an update and with the spare
//! instance: every write is an addition in one `IMMEDIATE` transaction, and
//! the HyperLogLog registers are read, joined and written inside it.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use http_body::Frame;
use serde::Serialize;

use crate::pipeline::OrchestratorState;

/// Depth of the channel between the requests and the writer thread.
const QUEUE_DEPTH: usize = 8192;
/// How often the thread adds its memory up to the file.
const WRITE_INTERVAL: Duration = Duration::from_secs(10);
/// The shortest wait of the thread: it wakes on it to refresh the salt.
const TICK: Duration = Duration::from_secs(1);
/// The cap of the four lists, per app, day and kind.
const LIST_KEY_CAP: i64 = 500;
/// The key that gathers the rest once the list is full; the route never shows it.
const REST_KEY: &str = "~rest";
/// The longest path stored, cut on a char boundary.
const PATH_CAP: usize = 200;
/// The User-Agent beyond this is cut before the hash.
const UA_CAP: usize = 1024;
/// The cap of the in-memory accumulation while the store cannot be written.
const ACC_KEY_CAP: usize = 20_000;
/// At most this much of the memory is kept while the store fails.
const FAIL_KEEP: Duration = Duration::from_secs(3600);
/// One `warn` per minute, whatever failed.
const WARN_EVERY: Duration = Duration::from_secs(60);
/// The whole wait of the writer at the exit.
const EXIT_WAIT: Duration = Duration::from_millis(200);
/// The shortest wait of the route for the store of another process.
const READ_BUSY: Duration = Duration::from_secs(4);
/// Registers of the HyperLogLog: 2^12, one byte each.
const HLL_BITS: u32 = 12;
const HLL_M: usize = 1 << HLL_BITS;

/// The upper bounds of the duration histogram, from 1 ms to about 5 min, in
/// steps that grow by about 20%. The last bucket collects everything above.
const HIST_BOUNDS: [u64; 64] = hist_bounds();
const HIST_BUCKETS: usize = HIST_BOUNDS.len() + 1;

const fn hist_bounds() -> [u64; 64] {
    let mut out = [0u64; 64];
    let mut i = 0;
    let mut b = 1u64;
    while i < 64 {
        out[i] = b;
        let step = b.div_ceil(5);
        b += if step == 0 { 1 } else { step };
        i += 1;
    }
    out
}

fn hist_bucket(duration_ms: u64) -> usize {
    HIST_BOUNDS.partition_point(|b| *b <= duration_ms)
}

fn hist_add(hist: &mut [u32], duration_ms: u64) {
    let i = hist_bucket(duration_ms);
    if let Some(slot) = hist.get_mut(i) {
        *slot = slot.saturating_add(1);
    }
}

fn hist_encode(hist: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(hist.len() * 4);
    for n in hist {
        out.extend_from_slice(&n.to_le_bytes());
    }
    out
}

fn hist_decode(blob: &[u8]) -> Vec<u32> {
    let mut out = vec![0u32; HIST_BUCKETS];
    for (i, chunk) in blob
        .as_chunks::<4>()
        .0
        .iter()
        .take(HIST_BUCKETS)
        .enumerate()
    {
        out[i] = u32::from_le_bytes(*chunk);
    }
    out
}

fn hist_merge(dst: &mut [u32], src: &[u8]) {
    for (i, chunk) in src.as_chunks::<4>().0.iter().take(HIST_BUCKETS).enumerate() {
        dst[i] = dst[i].saturating_add(u32::from_le_bytes(*chunk));
    }
}

/// The upper bound of the bucket that holds the `q`-th quantile, or `None`
/// for an empty histogram.
fn hist_percentile(hist: &[u32], q: f64) -> Option<u64> {
    let total: u64 = hist.iter().map(|n| *n as u64).sum();
    if total == 0 {
        return None;
    }
    let want = (total as f64 * q).ceil().max(1.0) as u64;
    let mut acc: u64 = 0;
    for (i, n) in hist.iter().enumerate() {
        acc += *n as u64;
        if acc >= want {
            // The overflow bucket answers with the last bound.
            return Some(HIST_BOUNDS[i.min(HIST_BOUNDS.len() - 1)]);
        }
    }
    Some(HIST_BOUNDS[HIST_BOUNDS.len() - 1])
}

// ---------------------------------------------------------------- visitor

/// HMAC-SHA256 over the workspace's `sha2`, hand-rolled so that no new
/// dependency enters for one hash.
fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut block = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        block[..32].copy_from_slice(&digest);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner_key = block;
    let mut outer_key = block;
    for b in inner_key.iter_mut() {
        *b ^= 0x36;
    }
    for b in outer_key.iter_mut() {
        *b ^= 0x5c;
    }
    let mut inner = Sha256::new();
    inner.update(inner_key);
    inner.update(msg);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(outer_key);
    outer.update(inner);
    outer.finalize().into()
}

/// The HyperLogLog of 2^12 registers, one byte each.
#[derive(Clone)]
pub(crate) struct Hll {
    regs: Box<[u8]>,
}

impl Default for Hll {
    fn default() -> Self {
        Self {
            regs: vec![0u8; HLL_M].into_boxed_slice(),
        }
    }
}

impl Hll {
    fn add(&mut self, hash: u64) {
        let idx = (hash >> (64 - HLL_BITS)) as usize;
        // The 52 bits left end in ones, so a run of zeros cannot outrun the
        // padding and inflate the rank.
        let w = (hash << HLL_BITS) | ((1u64 << HLL_BITS) - 1);
        let rank = (w.leading_zeros() + 1) as u8;
        if rank > self.regs[idx] {
            self.regs[idx] = rank;
        }
    }

    fn merge(&mut self, other: &[u8]) {
        if other.len() != self.regs.len() {
            return;
        }
        for (dst, src) in self.regs.iter_mut().zip(other) {
            if src > dst {
                *dst = *src;
            }
        }
    }

    fn bytes(&self) -> &[u8] {
        &self.regs
    }

    fn estimate(&self) -> u64 {
        let m = HLL_M as f64;
        let mut sum = 0f64;
        let mut zeros = 0usize;
        for r in self.regs.iter() {
            if *r == 0 {
                zeros += 1;
            }
            // A zero register contributes its 2^0 to the harmonic sum: that
            // is what keeps the raw estimate near `alpha * m` while the
            // registers are mostly empty and sends it to linear counting.
            sum += 2f64.powi(-(*r as i32));
        }
        let alpha = 0.7213 / (1.0 + 1.97 / m);
        let e = alpha * m * m / sum;
        if e <= 2.5 * m && zeros > 0 {
            // Linear counting for the small cardinalities.
            (m * (m / zeros as f64).ln()).max(0.0).round() as u64
        } else {
            e.round() as u64
        }
    }
}

/// The device classes of the contract: bot first, then tablet, mobile,
/// desktop, other.
fn classify_device(ua: Option<&str>) -> &'static str {
    let Some(ua) = ua else {
        return "other";
    };
    let has = |needle: &[u8]| contains_ignore_case(ua.as_bytes(), needle);
    if has(b"bot")
        || has(b"crawler")
        || has(b"spider")
        || has(b"curl")
        || has(b"wget")
        || has(b"headless")
        || has(b"lighthouse")
        || has(b"facebookexternalhit")
        || has(b"slackbot")
        || has(b"telegrambot")
        || has(b"whatsapp")
    {
        return "bot";
    }
    if has(b"ipad") || has(b"tablet") || (has(b"android") && !has(b"mobile")) {
        return "tablet";
    }
    if has(b"mobile") || has(b"iphone") || has(b"ipod") || has(b"windows phone") {
        return "mobile";
    }
    if has(b"mozilla") && (has(b"windows nt") || has(b"macintosh") || has(b"linux") || has(b"x11"))
    {
        return "desktop";
    }
    "other"
}

fn contains_ignore_case(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && hay.len() >= needle.len()
        && hay.windows(needle.len()).any(|w| {
            w.iter()
                .zip(needle)
                .all(|(h, n)| h.to_ascii_lowercase() == *n)
        })
}

/// The two-letter country of `CF-IPCountry`, rejecting the unknown markers.
fn country_of(value: Option<&str>) -> Option<String> {
    let v = value?.as_bytes();
    if v.len() != 2 || !v.iter().all(|c| c.is_ascii_uppercase()) || v == b"XX" || v == b"T1" {
        return None;
    }
    String::from_utf8(v.to_vec()).ok()
}

/// The host of the `Referer`, in lower case, not the host of the request.
fn referrer_origin(referer: Option<&str>, request_host: Option<&str>) -> Option<String> {
    let referer = referer?;
    let rest = match (referer.as_bytes().get(..8), referer.as_bytes().get(..7)) {
        (Some(s), _) if s.eq_ignore_ascii_case(b"https://") => &referer["https://".len()..],
        (_, Some(s)) if s.eq_ignore_ascii_case(b"http://") => &referer["http://".len()..],
        _ => return None,
    };
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .filter(|a| !a.is_empty())?;
    let authority = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let host = if let Some(open) = authority.strip_prefix('[') {
        // IPv6 literal: the brackets stay in the key, the parse decides the
        // characters (they include `:`, which the name rule below refuses).
        let (inner, _) = open.split_once(']')?;
        if inner.parse::<IpAddr>().is_err() {
            return None;
        }
        format!("[{inner}]")
    } else {
        authority
            .split(':')
            .next()
            .filter(|h| !h.is_empty())?
            .to_string()
    };
    let host = host.to_ascii_lowercase();
    if host.len() > 253
        || (host.as_bytes()[0] != b'['
            && !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_'))
    {
        return None;
    }
    let same = request_host
        .map(|h| h.split(':').next().unwrap_or(h).to_ascii_lowercase())
        .is_some_and(|h| h == host);
    if same {
        return None;
    }
    Some(host)
}

/// The visitor's address: `CF-Connecting-IP`, else the last item of
/// `X-Forwarded-For`, else the peer of the socket.
fn visitor_address(headers: &HeaderMap, peer: Option<SocketAddr>) -> Option<String> {
    if let Some(ip) = headers
        .get("cf-connecting-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| parse_ip(v.trim()))
    {
        return Some(ip);
    }
    let mut last = None;
    for value in headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
    {
        for item in value.split(',') {
            if let Some(ip) = parse_ip(item.trim()) {
                last = Some(ip);
            }
        }
    }
    last.or_else(|| peer.map(|p| p.ip().to_string()))
}

fn parse_ip(item: &str) -> Option<String> {
    let bare = item.strip_prefix('[').and_then(|i| i.split(']').next());
    if let Some(ip) = bare
        .or(item.split('%').next())
        .and_then(|s| s.parse::<IpAddr>().ok())
    {
        return Some(ip.to_string());
    }
    item.parse::<SocketAddr>().ok().map(|s| s.ip().to_string())
}

/// The path stored for the lists: no control characters, cut on a char
/// boundary at 200 bytes.
fn clean_path(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        let rep = if c.is_control() { '\u{FFFD}' } else { c };
        if out.len() + rep.len_utf8() > PATH_CAP {
            break;
        }
        out.push(rep);
    }
    out
}

// ---------------------------------------------------------------- sample

struct AccessSample {
    worker: String,
    namespace: String,
    version: String,
    /// The instant the visit began: the bucket and the salt of the day come
    /// from this one instant, never from the drain time (EDG-218).
    at_secs: i64,
    status: u16,
    duration_ms: u64,
    bytes: u64,
    path: Option<String>,
    country: Option<String>,
    referrer: Option<String>,
    device: &'static str,
    visitor: Option<u64>,
}

enum Command {
    Sample(Box<AccessSample>),
    Flush(mpsc::Sender<()>),
    Stop(mpsc::Sender<()>),
}

/// The salts of `day` and of the day after it, shared with the requests. The
/// writer has the next one ready long before the UTC day turns over, so the
/// first visit of a day finds its own salt here, with no look at the disk.
struct SaltCell {
    day: i64,
    salt: [u8; 32],
    next: [u8; 32],
}

impl SaltCell {
    /// Before the store answers: a salt of no day, so that the writer takes
    /// the ones of the store, which another process or the run before this
    /// one may have written.
    const NO_DAY: i64 = i64::MIN;

    fn before_the_store(salt: [u8; 32]) -> Self {
        Self {
            day: Self::NO_DAY,
            salt,
            next: salt,
        }
    }
}

struct Shared {
    tx: SyncSender<Command>,
    dropped: AtomicU64,
    /// Live `AccessStats` handles: the last one to leave asks the thread for
    /// its final write.
    handles: AtomicUsize,
    path: PathBuf,
    salt: RwLock<SaltCell>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// The handle on the module, held by `ServerState`.
pub struct AccessStats(Arc<Shared>);

impl Clone for AccessStats {
    fn clone(&self) -> Self {
        self.0.handles.fetch_add(1, Ordering::Relaxed);
        AccessStats(Arc::clone(&self.0))
    }
}

/// Settings of the module, read once at boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccessStatsSettings {
    /// Days of history kept on the volume.
    pub days: u32,
}

impl AccessStatsSettings {
    /// `None` only for `EDGER_ACCESS_STATS=off`. A value that makes no sense
    /// warns and keeps the default, so a typo does not silence the panel.
    pub fn from_env() -> Option<Self> {
        let raw = std::env::var("EDGER_ACCESS_STATS")
            .ok()
            .map(|v| v.trim().to_ascii_lowercase());
        let on = match raw.as_deref() {
            None => true,
            Some("off") => false,
            Some("on") => true,
            Some(other) => {
                tracing::warn!(
                    value = other,
                    "EDGER_ACCESS_STATS is neither on nor off; keeping it on"
                );
                true
            }
        };
        if !on {
            return None;
        }
        let mut days = 30;
        if let Some(raw) = std::env::var_os("EDGER_ACCESS_STATS_DAYS") {
            match raw.to_str().and_then(|v| v.trim().parse::<u32>().ok()) {
                Some(v @ 1..=90) => days = v,
                _ => {
                    tracing::warn!(
                        value = %raw.to_string_lossy(),
                        "EDGER_ACCESS_STATS_DAYS is not a day count from 1 to 90; keeping 30"
                    );
                }
            }
        }
        Some(Self { days })
    }
}

impl AccessStats {
    /// Starts the writer thread over `<first root>/.edger/access-stats.db`.
    /// A store that cannot be opened now does not fail: the thread retries,
    /// and the route answers 503 until it can be read.
    pub fn start(first_root: &Path, settings: AccessStatsSettings) -> Self {
        let dir = first_root.join(".edger");
        let path = dir.join("access-stats.db");
        let mut salt = [0u8; 32];
        if getrandom::fill(&mut salt).is_err() {
            // Without the system's randomness one fixed salt still keeps the
            // privacy rule: the disk never sees the address.
            salt = [7u8; 32];
        }
        let (tx, rx) = mpsc::sync_channel(QUEUE_DEPTH);
        let shared = Arc::new(Shared {
            tx,
            dropped: AtomicU64::new(0),
            handles: AtomicUsize::new(1),
            path,
            salt: RwLock::new(SaltCell::before_the_store(salt)),
            thread: Mutex::new(None),
        });
        let writer = Writer {
            shared: Arc::clone(&shared),
            rx,
            settings,
            acc: Accumulator::default(),
            conn: None,
            last_write: Instant::now(),
            last_purge: Instant::now(),
            last_warn: None,
            failing_since: None,
        };
        let handle = std::thread::Builder::new()
            .name("access-stats".into())
            .spawn(move || writer.run())
            .expect("one thread for the access statistics");
        *shared.thread.lock().unwrap() = Some(handle);
        AccessStats(shared)
    }

    /// Asks the thread to write what it holds, waiting at most `wait`.
    pub(crate) fn flush(&self, wait: Duration) -> bool {
        let (tx, rx) = mpsc::channel();
        if self.0.tx.try_send(Command::Flush(tx)).is_err() {
            return false;
        }
        rx.recv_timeout(wait).is_ok()
    }

    pub(crate) fn dropped_total(&self) -> u64 {
        self.0.dropped.load(Ordering::Relaxed)
    }

    pub(crate) fn metrics_prometheus(&self) -> String {
        format!(
            "# TYPE edger_access_stats_dropped_total counter\nedger_access_stats_dropped_total {}\n",
            self.dropped_total()
        )
    }

    pub(crate) fn db_path(&self) -> &Path {
        &self.0.path
    }

    /// The salt to hash a visitor that started at `now`. Only memory: the
    /// writer holds the lock for the assignment alone, never across a write
    /// to the disk. With a writer that could not work for more than a day
    /// the last salt stays, and the disk still sees only a hash.
    fn salt_for(&self, now: i64) -> [u8; 32] {
        let cell = self.0.salt.read().unwrap();
        if utc_day(now) == cell.day + 1 {
            cell.next
        } else {
            cell.salt
        }
    }
}

impl Drop for AccessStats {
    /// One last write at the exit, 200 ms at most: the last handle in the
    /// process stops the thread, and the ack is the signal (the thread has
    /// its own wait inside `Stop`, never longer than the busy timeout).
    fn drop(&mut self) {
        if self.0.handles.fetch_sub(1, Ordering::AcqRel) != 1 {
            return;
        }
        let (tx, rx) = mpsc::channel();
        if self.0.tx.try_send(Command::Stop(tx)).is_ok() {
            let _ = rx.recv_timeout(EXIT_WAIT);
        }
        let _ = self.0.thread.lock().unwrap().take();
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn utc_day(secs: i64) -> i64 {
    secs.div_euclid(86_400)
}

fn fmt_rfc3339(secs: i64) -> String {
    jiff::Timestamp::from_second(secs)
        .map(|t| t.to_string())
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

// ---------------------------------------------------------------- writing

#[derive(Default)]
struct Counters {
    requests: u64,
    bytes: u64,
    status: [u64; 4],
    hist: Option<Box<[u32]>>,
}

impl Counters {
    fn add(&mut self, sample: &AccessSample) {
        self.requests += 1;
        self.bytes += sample.bytes;
        self.status[status_class(sample.status)] += 1;
        let hist = self
            .hist
            .get_or_insert_with(|| vec![0u32; HIST_BUCKETS].into());
        hist_add(hist, sample.duration_ms);
    }

    fn merge_from(&mut self, other: &Counters) {
        self.requests += other.requests;
        self.bytes += other.bytes;
        for i in 0..4 {
            self.status[i] += other.status[i];
        }
        if let Some(delta) = &other.hist {
            let hist = self
                .hist
                .get_or_insert_with(|| vec![0u32; HIST_BUCKETS].into());
            for (dst, src) in hist.iter_mut().zip(delta.iter()) {
                *dst = dst.saturating_add(*src);
            }
        }
    }
}

fn status_class(status: u16) -> usize {
    match status {
        200..=299 => 0,
        300..=399 => 1,
        400..=499 => 2,
        _ => 3,
    }
}

type HourKey = (String, String, String, i64);
type ListKind = &'static str;
type ListKey = (String, String, i64, ListKind, String);

#[derive(Default)]
struct Accumulator {
    hours: HashMap<HourKey, Counters>,
    days: HashMap<HourKey, Counters>,
    hlls: HashMap<HourKey, Hll>,
    lists: HashMap<ListKey, u64>,
    list_keys: HashMap<(String, String, i64, ListKind), i64>,
}

impl Accumulator {
    fn add(&mut self, sample: &AccessSample) {
        // The bucket is the instant the visit began, captured at the request
        // side: a late drain never moves a visit to the next day (EDG-218).
        let secs = sample.at_secs;
        let hour_key = (
            sample.worker.clone(),
            sample.namespace.clone(),
            sample.version.clone(),
            (secs / 3_600) * 3_600,
        );
        self.hours.entry(hour_key).or_default().add(sample);
        let day_key = (
            sample.worker.clone(),
            sample.namespace.clone(),
            sample.version.clone(),
            utc_day(secs),
        );
        self.days.entry(day_key.clone()).or_default().add(sample);
        if let Some(hash) = sample.visitor {
            self.hlls.entry(day_key.clone()).or_default().add(hash);
        }
        if let Some(path) = &sample.path {
            self.push_list((
                sample.worker.clone(),
                sample.namespace.clone(),
                utc_day(secs),
                "path",
                path.clone(),
            ));
        }
        if let Some(country) = &sample.country {
            self.push_list((
                sample.worker.clone(),
                sample.namespace.clone(),
                utc_day(secs),
                "country",
                country.clone(),
            ));
        }
        if let Some(origin) = &sample.referrer {
            self.push_list((
                sample.worker.clone(),
                sample.namespace.clone(),
                utc_day(secs),
                "referrer",
                origin.clone(),
            ));
        }
        self.push_list((
            sample.worker.clone(),
            sample.namespace.clone(),
            utc_day(secs),
            "device",
            sample.device.to_string(),
        ));
    }

    fn push_list(&mut self, key: ListKey) {
        let group = (key.0.clone(), key.1.clone(), key.2, key.3);
        if self.lists.contains_key(&key)
            || self.list_keys.get(&group).copied().unwrap_or(0) < LIST_KEY_CAP
        {
            if !self.lists.contains_key(&key) {
                *self.list_keys.entry(group).or_default() += 1;
            }
            *self.lists.entry(key).or_default() += 1;
            return;
        }
        let rest = (key.0, key.1, key.2, key.3, REST_KEY.to_string());
        *self.lists.entry(rest).or_default() += 1;
    }

    fn keys(&self) -> usize {
        self.hours.len() + self.days.len() + self.hlls.len() + self.lists.len()
    }

    fn is_empty(&self) -> bool {
        self.hours.is_empty()
            && self.days.is_empty()
            && self.hlls.is_empty()
            && self.lists.is_empty()
    }

    /// While the store fails, the numbers older than `FAIL_KEEP` leave.
    fn forget_older_than(&mut self, hour_secs: i64, day: i64) {
        self.hours.retain(|k, _| k.3 >= hour_secs);
        self.days.retain(|k, _| k.3 >= day);
        self.hlls.retain(|k, _| k.3 >= day);
        self.lists.retain(|k, _| k.2 >= day);
        self.list_keys.retain(|k, _| k.2 >= day);
    }

    /// Puts a failed batch back on top of what arrived since.
    fn restore(&mut self, spent: Accumulator) {
        for (k, v) in spent.hours {
            self.hours.entry(k).or_default().merge_from(&v);
        }
        for (k, v) in spent.days {
            self.days.entry(k).or_default().merge_from(&v);
        }
        for (k, v) in spent.hlls {
            self.hlls.entry(k).or_default().merge(v.bytes());
        }
        for (k, v) in spent.lists {
            *self.lists.entry(k).or_default() += v;
        }
        for (k, v) in spent.list_keys {
            *self.list_keys.entry(k).or_default() = v;
        }
    }
}

struct Writer {
    shared: Arc<Shared>,
    rx: mpsc::Receiver<Command>,
    settings: AccessStatsSettings,
    acc: Accumulator,
    conn: Option<rusqlite::Connection>,
    last_write: Instant,
    last_purge: Instant,
    last_warn: Option<Instant>,
    failing_since: Option<Instant>,
}

impl Writer {
    fn run(mut self) {
        // The salt of the day is in the store: a visit right after a restart
        // must find it, or its visitor would count twice in that day.
        if let Err(err) = self.ensure_conn() {
            self.warn(&err);
        }
        loop {
            let msg = match self.rx.recv_timeout(TICK) {
                Ok(msg) => Some(msg),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => None,
            };
            match msg {
                Some(Command::Sample(sample)) => {
                    if self.acc.keys() >= ACC_KEY_CAP {
                        self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                    } else {
                        self.acc.add(&sample);
                    }
                }
                Some(Command::Flush(ack)) => {
                    self.write(true);
                    let _ = ack.send(());
                }
                Some(Command::Stop(ack)) => {
                    if let Some(conn) = self.conn.as_mut() {
                        let _ = conn.busy_timeout(Duration::from_millis(150));
                    }
                    self.write(true);
                    let _ = ack.send(());
                    return;
                }
                None => {}
            }
            self.refresh_salt();
            self.write(false);
        }
    }

    fn refresh_salt(&mut self) {
        let day = utc_day(now_secs());
        if self.shared.salt.read().unwrap().day == day {
            return;
        }
        // The day turned over: the salt of the new day comes from the store,
        // so that two processes hash the same way. While the store is out,
        // the old salt stays: stable within the day, and the disk still sees
        // nothing but a hash.
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        match ensure_day_salt(conn, &self.shared) {
            Ok(()) => {}
            Err(err) => {
                let _ = conn.execute("SELECT 1", []);
                self.warn(&err)
            }
        }
    }

    fn warn(&mut self, err: &rusqlite::Error) {
        self.failing_since.get_or_insert(Instant::now());
        if self.last_warn.is_none_or(|t| t.elapsed() >= WARN_EVERY) {
            self.last_warn = Some(Instant::now());
            tracing::warn!(
                error = %err,
                path = %self.shared.path.display(),
                "the access statistics cannot be written; keeping the numbers in memory"
            );
        }
    }

    fn write(&mut self, force: bool) {
        if !force && self.last_write.elapsed() < WRITE_INTERVAL {
            return;
        }
        self.last_write = Instant::now();
        if self.acc.is_empty() {
            return;
        }
        match self.write_once() {
            Ok(()) => {
                self.failing_since = None;
                if self.last_purge.elapsed() >= Duration::from_secs(3_600) {
                    self.last_purge = Instant::now();
                    self.purge();
                }
            }
            Err(err) => {
                self.warn(&err);
                if let Some(since) = self.failing_since {
                    if since.elapsed() >= FAIL_KEEP {
                        let cutoff = now_secs() - FAIL_KEEP.as_secs() as i64;
                        self.acc
                            .forget_older_than((cutoff / 3_600) * 3_600, utc_day(cutoff));
                    }
                }
            }
        }
    }

    fn ensure_conn(&mut self) -> Result<(), rusqlite::Error> {
        if self.conn.is_some() {
            return Ok(());
        }
        let conn = match open_writer(&self.shared.path) {
            Ok(conn) => conn,
            Err(err) if is_damaged(&err) => {
                self.quarantine()?;
                // The salts left with the damaged file.
                self.shared.salt.write().unwrap().day = SaltCell::NO_DAY;
                open_writer(&self.shared.path)?
            }
            Err(err) => return Err(err),
        };
        ensure_day_salt(&conn, &self.shared)?;
        self.conn = Some(conn);
        Ok(())
    }

    fn quarantine(&mut self) -> Result<(), rusqlite::Error> {
        // One damaged file is kept: an older one leaves first.
        let mut damaged = self.shared.path.as_os_str().to_os_string();
        damaged.push(".damaged");
        let damaged = PathBuf::from(&damaged);
        let _ = std::fs::remove_file(&damaged);
        std::fs::rename(&self.shared.path, &damaged).map_err(|e| {
            store_io(io::Error::new(
                e.kind(),
                format!("cannot move the damaged access statistics aside: {e}"),
            ))
        })?;
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut side = self.shared.path.as_os_str().to_os_string();
            side.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(&side));
        }
        tracing::warn!(
            path = %self.shared.path.display(),
            "the access statistics file was damaged; a new one begins"
        );
        Ok(())
    }

    fn write_once(&mut self) -> Result<(), rusqlite::Error> {
        self.ensure_conn()?;
        let conn = self.conn.as_mut().expect("just ensured");
        let spent = std::mem::take(&mut self.acc);
        let result = (|| -> Result<(), rusqlite::Error> {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            for (key, c) in &spent.hours {
                write_counters(&tx, "access_hour", "bucket", key, c)?;
            }
            for (key, c) in &spent.days {
                write_counters(&tx, "access_day", "day", key, c)?;
            }
            for (key, hll) in &spent.hlls {
                write_hll(&tx, key, hll)?;
            }
            for (key, n) in &spent.lists {
                write_list(&tx, key, *n)?;
            }
            tx.commit()
        })();
        match result {
            Ok(()) => Ok(()),
            Err(err) => {
                self.acc.restore(spent);
                Err(err)
            }
        }
    }

    fn purge(&mut self) {
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        let cutoff_day = utc_day(now_secs() - i64::from(self.settings.days) * 86_400);
        let today = utc_day(now_secs());
        let _ = conn.execute(
            "DELETE FROM access_hour WHERE bucket < ?1",
            rusqlite::params![cutoff_day * 86_400],
        );
        for table in ["access_day", "access_hll", "access_list"] {
            let _ = conn.execute(
                &format!("DELETE FROM {table} WHERE day < ?1"),
                rusqlite::params![cutoff_day],
            );
        }
        let _ = conn.execute("DELETE FROM salts WHERE day < ?1", rusqlite::params![today]);
    }
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS access_hour(
  worker TEXT NOT NULL, namespace TEXT NOT NULL, version TEXT NOT NULL, bucket INTEGER NOT NULL,
  requests INTEGER NOT NULL DEFAULT 0, bytes INTEGER NOT NULL DEFAULT 0,
  s2 INTEGER NOT NULL DEFAULT 0, s3 INTEGER NOT NULL DEFAULT 0,
  s4 INTEGER NOT NULL DEFAULT 0, s5 INTEGER NOT NULL DEFAULT 0,
  hist BLOB NOT NULL,
  PRIMARY KEY(worker, namespace, version, bucket)
);
CREATE TABLE IF NOT EXISTS access_day(
  worker TEXT NOT NULL, namespace TEXT NOT NULL, version TEXT NOT NULL, day INTEGER NOT NULL,
  requests INTEGER NOT NULL DEFAULT 0, bytes INTEGER NOT NULL DEFAULT 0,
  s2 INTEGER NOT NULL DEFAULT 0, s3 INTEGER NOT NULL DEFAULT 0,
  s4 INTEGER NOT NULL DEFAULT 0, s5 INTEGER NOT NULL DEFAULT 0,
  hist BLOB NOT NULL,
  PRIMARY KEY(worker, namespace, version, day)
);
CREATE TABLE IF NOT EXISTS access_hll(
  worker TEXT NOT NULL, namespace TEXT NOT NULL, version TEXT NOT NULL, day INTEGER NOT NULL,
  regs BLOB NOT NULL,
  PRIMARY KEY(worker, namespace, version, day)
);
CREATE TABLE IF NOT EXISTS access_list(
  worker TEXT NOT NULL, namespace TEXT NOT NULL, day INTEGER NOT NULL, kind TEXT NOT NULL, key TEXT NOT NULL,
  requests INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY(worker, namespace, day, kind, key)
);
CREATE TABLE IF NOT EXISTS salts(
  day INTEGER PRIMARY KEY, salt BLOB NOT NULL
);
";

fn open_writer(path: &Path) -> Result<rusqlite::Connection, rusqlite::Error> {
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(store_io)?;
    }
    if !path.exists() {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(store_io)?;
    }
    let conn = rusqlite::Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "DELETE")?;
    conn.busy_timeout(Duration::from_secs(2))?;
    conn.execute_batch(SCHEMA)?;
    Ok(conn)
}

/// One `io::Error` shaped as a store error: the thread speaks one error type
/// over the whole write path (rusqlite 0.41 has no `Io` variant).
fn store_io(err: io::Error) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
        Some(err.to_string()),
    )
}

/// The salt of `day` in the store, made there when it has none. Another
/// process may write first: what the store has is what both use.
fn day_salt(conn: &rusqlite::Connection, day: i64) -> Result<[u8; 32], rusqlite::Error> {
    let stored = |conn: &rusqlite::Connection| {
        conn.query_row(
            "SELECT salt FROM salts WHERE day = ?1",
            rusqlite::params![day],
            |r| r.get::<_, Vec<u8>>(0),
        )
    };
    if let Some(salt) = stored(conn).ok().and_then(|s| s.try_into().ok()) {
        return Ok(salt);
    }
    let mut fresh = [0u8; 32];
    getrandom::fill(&mut fresh).map_err(|e| store_io(io::Error::other(format!("no salt: {e}"))))?;
    conn.execute(
        "INSERT OR IGNORE INTO salts(day, salt) VALUES(?1, ?2)",
        rusqlite::params![day, &fresh[..]],
    )?;
    Ok(stored(conn)?.try_into().unwrap_or(fresh))
}

fn ensure_day_salt(conn: &rusqlite::Connection, shared: &Shared) -> Result<(), rusqlite::Error> {
    let day = utc_day(now_secs());
    if shared.salt.read().unwrap().day == day {
        return Ok(());
    }
    let ready = SaltCell {
        day,
        salt: day_salt(conn, day)?,
        next: day_salt(conn, day + 1)?,
    };
    *shared.salt.write().unwrap() = ready;
    Ok(())
}

fn write_counters(
    tx: &rusqlite::Transaction<'_>,
    table: &str,
    bucket_col: &str,
    key: &HourKey,
    c: &Counters,
) -> Result<(), rusqlite::Error> {
    let select = format!(
        "SELECT hist FROM {table} WHERE worker=?1 AND namespace=?2 AND version=?3 AND {bucket_col}=?4"
    );
    let existing: Option<Vec<u8>> = tx
        .query_row(
            &select,
            rusqlite::params![&key.0, &key.1, &key.2, key.3],
            |r| r.get(0),
        )
        .ok();
    let mut hist: Vec<u32> = existing
        .as_deref()
        .map(hist_decode)
        .unwrap_or_else(|| vec![0u32; HIST_BUCKETS]);
    if let Some(delta) = &c.hist {
        for (dst, src) in hist.iter_mut().zip(delta.iter()) {
            *dst = dst.saturating_add(*src);
        }
    }
    let blob = hist_encode(&hist);
    let insert = format!(
        "INSERT INTO {table}(worker, namespace, version, {bucket_col}, requests, bytes, s2, s3, s4, s5, hist)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
         ON CONFLICT DO UPDATE SET
           requests = requests + excluded.requests,
           bytes = bytes + excluded.bytes,
           s2 = s2 + excluded.s2, s3 = s3 + excluded.s3,
           s4 = s4 + excluded.s4, s5 = s5 + excluded.s5,
           hist = excluded.hist"
    );
    tx.execute(
        &insert,
        rusqlite::params![
            &key.0,
            &key.1,
            &key.2,
            key.3,
            c.requests as i64,
            c.bytes as i64,
            c.status[0] as i64,
            c.status[1] as i64,
            c.status[2] as i64,
            c.status[3] as i64,
            blob,
        ],
    )?;
    Ok(())
}

fn write_hll(
    tx: &rusqlite::Transaction<'_>,
    key: &HourKey,
    hll: &Hll,
) -> Result<(), rusqlite::Error> {
    let existing: Option<Vec<u8>> = tx
        .query_row(
            "SELECT regs FROM access_hll WHERE worker=?1 AND namespace=?2 AND version=?3 AND day=?4",
            rusqlite::params![&key.0, &key.1, &key.2, key.3],
            |r| r.get(0),
        )
        .ok();
    let mut merged = Hll::default();
    if let Some(bytes) = existing {
        merged.merge(&bytes);
    }
    merged.merge(hll.bytes());
    tx.execute(
        "INSERT INTO access_hll(worker, namespace, version, day, regs) VALUES(?1,?2,?3,?4,?5)
         ON CONFLICT DO UPDATE SET regs = excluded.regs",
        rusqlite::params![&key.0, &key.1, &key.2, key.3, merged.bytes()],
    )?;
    Ok(())
}

fn write_list(
    tx: &rusqlite::Transaction<'_>,
    key: &ListKey,
    n: u64,
) -> Result<(), rusqlite::Error> {
    let exists: Option<i64> = tx
        .query_row(
            "SELECT requests FROM access_list WHERE worker=?1 AND namespace=?2 AND day=?3 AND kind=?4 AND key=?5",
            rusqlite::params![&key.0, &key.1, key.2, key.3, &key.4],
            |r| r.get(0),
        )
        .ok();
    if exists.is_some() {
        return tx.execute(
            "UPDATE access_list SET requests = requests + ?6 WHERE worker=?1 AND namespace=?2 AND day=?3 AND kind=?4 AND key=?5",
            rusqlite::params![&key.0, &key.1, key.2, key.3, &key.4, n as i64],
        ).map(|_| ());
    }
    let count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM access_list WHERE worker=?1 AND namespace=?2 AND day=?3 AND kind=?4 AND key <> ?5",
        rusqlite::params![&key.0, &key.1, key.2, key.3, REST_KEY],
        |r| r.get(0),
    )?;
    let stored_key = if count >= LIST_KEY_CAP {
        REST_KEY
    } else {
        &key.4
    };
    tx.execute(
        "INSERT INTO access_list(worker, namespace, day, kind, key, requests) VALUES(?1,?2,?3,?4,?5,?6)
         ON CONFLICT DO UPDATE SET requests = requests + excluded.requests",
        rusqlite::params![&key.0, &key.1, key.2, key.3, stored_key, n as i64],
    )?;
    Ok(())
}

fn is_damaged(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _)
            if matches!(
                e.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            )
    )
}

// ---------------------------------------------------------------- reading

/// One range of the route.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum AccessRange {
    Hourly24,
    Hourly7d,
    Daily30,
}

impl AccessRange {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "24h" => Some(Self::Hourly24),
            "7d" => Some(Self::Hourly7d),
            "30d" => Some(Self::Daily30),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Hourly24 => "24h",
            Self::Hourly7d => "7d",
            Self::Daily30 => "30d",
        }
    }

    fn points(self) -> usize {
        match self {
            Self::Hourly24 => 24,
            Self::Hourly7d => 168,
            Self::Daily30 => 30,
        }
    }

    fn step(self) -> i64 {
        match self {
            Self::Hourly24 | Self::Hourly7d => 3_600,
            Self::Daily30 => 86_400,
        }
    }

    fn daily(self) -> bool {
        self == Self::Daily30
    }
}

pub(crate) struct AccessQuery {
    pub range: AccessRange,
    pub worker: Option<String>,
    pub namespace: Option<String>,
    pub version: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct AccessReport {
    pub enabled: bool,
    pub range: &'static str,
    pub since: String,
    pub until: String,
    #[serde(rename = "recordedSince")]
    pub recorded_since: Option<String>,
    pub totals: AccessTotals,
    pub points: Vec<AccessPoint>,
    pub top: AccessTop,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apps: Option<Vec<AccessApp>>,
}

#[derive(Serialize)]
pub(crate) struct AccessStatusCounts {
    #[serde(rename = "2xx")]
    pub s2: u64,
    #[serde(rename = "3xx")]
    pub s3: u64,
    #[serde(rename = "4xx")]
    pub s4: u64,
    #[serde(rename = "5xx")]
    pub s5: u64,
}

#[derive(Serialize)]
pub(crate) struct AccessDuration {
    pub p50: Option<u64>,
    pub p95: Option<u64>,
    pub p99: Option<u64>,
}

#[derive(Serialize)]
pub(crate) struct AccessTotals {
    pub requests: u64,
    pub bytes: u64,
    pub status: AccessStatusCounts,
    #[serde(rename = "durationMs")]
    pub duration_ms: AccessDuration,
    pub visitors: u64,
}

#[derive(Serialize)]
pub(crate) struct AccessPoint {
    pub start: String,
    pub requests: u64,
    pub bytes: u64,
    pub status: AccessStatusCounts,
    pub p95: Option<u64>,
    pub visitors: Option<u64>,
}

#[derive(Serialize)]
pub(crate) struct AccessTop {
    pub paths: Vec<AccessTopKey>,
    pub countries: Vec<AccessTopKey>,
    pub referrers: Vec<AccessTopKey>,
    pub devices: Vec<AccessTopKey>,
}

#[derive(Serialize)]
pub(crate) struct AccessTopKey {
    pub key: String,
    pub requests: u64,
}

#[derive(Serialize)]
pub(crate) struct AccessApp {
    pub name: String,
    pub namespace: Option<String>,
    pub requests: u64,
    pub bytes: u64,
    pub errors: u64,
    pub visitors: u64,
}

fn zero_status() -> AccessStatusCounts {
    AccessStatusCounts {
        s2: 0,
        s3: 0,
        s4: 0,
        s5: 0,
    }
}

fn add_status(dst: &mut AccessStatusCounts, row: [i64; 4]) {
    dst.s2 += row[0].max(0) as u64;
    dst.s3 += row[1].max(0) as u64;
    dst.s4 += row[2].max(0) as u64;
    dst.s5 += row[3].max(0) as u64;
}

impl AccessReport {
    /// The answer when the module is off: everything zero, no file read.
    pub(crate) fn disabled(range: AccessRange) -> Self {
        let mut report = zeros_for(range, now_secs());
        report.enabled = false;
        report
    }

    /// The apps array is only there without a `worker` filter.
    pub(crate) fn without_apps(mut self) -> Self {
        self.apps = None;
        self
    }
}

fn zeros_for(range: AccessRange, now: i64) -> AccessReport {
    let step = range.step();
    let last = now - now.rem_euclid(step);
    let first = last - (range.points() as i64 - 1) * step;
    let points = (0..range.points() as i64)
        .map(|i| AccessPoint {
            start: fmt_rfc3339(first + i * step),
            requests: 0,
            bytes: 0,
            status: zero_status(),
            p95: None,
            visitors: if range.daily() { Some(0) } else { None },
        })
        .collect();
    AccessReport {
        enabled: true,
        range: range.as_str(),
        since: fmt_rfc3339(first),
        until: fmt_rfc3339(now),
        recorded_since: None,
        totals: AccessTotals {
            requests: 0,
            bytes: 0,
            status: zero_status(),
            duration_ms: AccessDuration {
                p50: None,
                p95: None,
                p99: None,
            },
            visitors: 0,
        },
        points,
        top: AccessTop {
            paths: vec![],
            countries: vec![],
            referrers: vec![],
            devices: vec![],
        },
        apps: Some(vec![]),
    }
}

/// A store that cannot be read. The route turns this into 503.
#[derive(Debug)]
pub(crate) struct AccessUnavailable;

/// Reads one report from its own connection. `scope_ok` sees the apps whose
/// name the asking key may read: nothing outside it is added up anywhere.
pub(crate) fn read_report(
    path: &Path,
    q: &AccessQuery,
    scope_ok: &dyn Fn(&str) -> bool,
) -> Result<AccessReport, AccessUnavailable> {
    read_report_at(path, q, scope_ok, now_secs())
}

fn read_report_at(
    path: &Path,
    q: &AccessQuery,
    scope_ok: &dyn Fn(&str) -> bool,
    now: i64,
) -> Result<AccessReport, AccessUnavailable> {
    let fail = || AccessUnavailable;
    if !path.exists() {
        // Nothing recorded yet is not a store that cannot be read.
        return Ok(zeros_for(q.range, now));
    }
    let conn =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| fail())?;
    let _ = conn.busy_timeout(READ_BUSY);
    let step = q.range.step();
    let last = now - now.rem_euclid(step);
    let first = last - (q.range.points() as i64 - 1) * step;
    let daily = q.range.daily();
    let (table, bucket_col) = if daily {
        ("access_day", "day")
    } else {
        ("access_hour", "bucket")
    };
    let (day_from, day_to) = (utc_day(first), utc_day(last));

    let mut report = zeros_for(q.range, now);
    let mut total_hist = vec![0u32; HIST_BUCKETS];
    let mut point_hists: Vec<Vec<u32>> = vec![vec![0u32; HIST_BUCKETS]; report.points.len()];
    let mut apps: HashMap<(String, String), (u64, u64, u64)> = HashMap::new();

    // The additive counters and the histograms, one row per app and bucket.
    let mut sql = format!(
        "SELECT worker, namespace, {bucket_col}, requests, bytes, s2, s3, s4, s5, hist FROM {table} WHERE {bucket_col} >= ?1 AND {bucket_col} <= ?2"
    );
    let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![
        Box::new(if daily { day_from } else { first }),
        Box::new(if daily { day_to } else { last }),
    ];
    if let Some(w) = &q.worker {
        args.push(Box::new(w.clone()));
        sql.push_str(&format!(" AND worker = ?{}", args.len()));
    }
    if let Some(ns) = &q.namespace {
        args.push(Box::new(ns.clone()));
        sql.push_str(&format!(" AND namespace = ?{}", args.len()));
    }
    if let Some(v) = &q.version {
        args.push(Box::new(v.clone()));
        sql.push_str(&format!(" AND version = ?{}", args.len()));
    }
    type Row = (String, String, i64, i64, i64, [i64; 4], Vec<u8>);
    let mut rows: Vec<Row> = Vec::new();
    {
        let mut stmt = conn.prepare(&sql).map_err(|_| fail())?;
        let refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        let mapped = stmt
            .query_map(refs.as_slice(), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    [
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, i64>(8)?,
                    ],
                    r.get::<_, Vec<u8>>(9)?,
                ))
            })
            .map_err(|_| fail())?;
        for row in mapped {
            rows.push(row.map_err(|_| fail())?);
        }
    }
    for (worker, namespace, bucket, requests, bytes, status, hist) in rows {
        if !scope_ok(&worker) {
            continue;
        }
        let requests = requests.max(0) as u64;
        let bytes = bytes.max(0) as u64;
        let idx = ((if daily { bucket * 86_400 } else { bucket } - first) / step) as usize;
        if let Some(point) = report.points.get_mut(idx) {
            point.requests += requests;
            point.bytes += bytes;
            add_status(&mut point.status, status);
            hist_merge(&mut point_hists[idx], &hist);
        }
        report.totals.requests += requests;
        report.totals.bytes += bytes;
        add_status(&mut report.totals.status, status);
        hist_merge(&mut total_hist, &hist);
        let app = apps.entry((worker, namespace)).or_default();
        app.0 += requests;
        app.1 += bytes;
        app.2 += status[3].max(0) as u64;
    }
    for (i, ph) in point_hists.iter().enumerate() {
        report.points[i].p95 = hist_percentile(ph, 0.95);
    }
    report.totals.duration_ms = AccessDuration {
        p50: hist_percentile(&total_hist, 0.50),
        p95: hist_percentile(&total_hist, 0.95),
        p99: hist_percentile(&total_hist, 0.99),
    };

    // Visitors: the HyperLogLogs of the UTC days that touch the window. The
    // total is the sum of the days; the same person in two days counts twice.
    let mut sql = String::from(
        "SELECT worker, namespace, day, regs FROM access_hll WHERE day >= ?1 AND day <= ?2",
    );
    let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(day_from), Box::new(day_to)];
    if let Some(w) = &q.worker {
        args.push(Box::new(w.clone()));
        sql.push_str(&format!(" AND worker = ?{}", args.len()));
    }
    if let Some(ns) = &q.namespace {
        args.push(Box::new(ns.clone()));
        sql.push_str(&format!(" AND namespace = ?{}", args.len()));
    }
    if let Some(v) = &q.version {
        args.push(Box::new(v.clone()));
        sql.push_str(&format!(" AND version = ?{}", args.len()));
    }
    let mut per_day: HashMap<i64, Hll> = HashMap::new();
    let mut per_app_day: HashMap<(String, String, i64), Hll> = HashMap::new();
    {
        let mut stmt = conn.prepare(&sql).map_err(|_| fail())?;
        let refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        let mapped = stmt
            .query_map(refs.as_slice(), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                ))
            })
            .map_err(|_| fail())?;
        for row in mapped {
            let (worker, namespace, day, regs) = row.map_err(|_| fail())?;
            if !scope_ok(&worker) {
                continue;
            }
            per_day.entry(day).or_default().merge(&regs);
            per_app_day
                .entry((worker, namespace, day))
                .or_default()
                .merge(&regs);
        }
    }
    let day_totals: HashMap<i64, u64> = per_day.iter().map(|(d, h)| (*d, h.estimate())).collect();
    report.totals.visitors = day_totals.values().sum();
    if daily {
        for (i, point) in report.points.iter_mut().enumerate() {
            point.visitors = Some(day_totals.get(&(day_from + i as i64)).copied().unwrap_or(0));
        }
    }

    // The four lists. The lists are kept per app and day, not per version:
    // a `version` filter narrows the counters and not the lists.
    let mut sql = String::from(
        "SELECT kind, worker, key, SUM(requests) FROM access_list WHERE day >= ?1 AND day <= ?2",
    );
    let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(day_from), Box::new(day_to)];
    if let Some(w) = &q.worker {
        args.push(Box::new(w.clone()));
        sql.push_str(&format!(" AND worker = ?{}", args.len()));
    }
    if let Some(ns) = &q.namespace {
        args.push(Box::new(ns.clone()));
        sql.push_str(&format!(" AND namespace = ?{}", args.len()));
    }
    sql.push_str(" GROUP BY kind, worker, key");
    let mut lists: HashMap<&'static str, HashMap<String, u64>> = HashMap::new();
    {
        let mut stmt = conn.prepare(&sql).map_err(|_| fail())?;
        let refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        let mapped = stmt
            .query_map(refs.as_slice(), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?.max(0) as u64,
                ))
            })
            .map_err(|_| fail())?;
        for row in mapped {
            let (kind, worker, key, n) = row.map_err(|_| fail())?;
            if key == REST_KEY || !scope_ok(&worker) {
                continue;
            }
            let bucket = match kind.as_str() {
                "path" => "paths",
                "country" => "countries",
                "referrer" => "referrers",
                "device" => "devices",
                _ => continue,
            };
            *lists.entry(bucket).or_default().entry(key).or_default() += n;
        }
    }
    let top_of = |name: &str| -> Vec<AccessTopKey> {
        let mut items: Vec<AccessTopKey> = lists
            .get(name)
            .map(|m| {
                m.iter()
                    .map(|(k, n)| AccessTopKey {
                        key: k.clone(),
                        requests: *n,
                    })
                    .collect()
            })
            .unwrap_or_default();
        items.sort_by(|a, b| b.requests.cmp(&a.requests).then(a.key.cmp(&b.key)));
        items.truncate(10);
        items
    };
    report.top.paths = top_of("paths");
    report.top.countries = top_of("countries");
    report.top.referrers = top_of("referrers");
    report.top.devices = top_of("devices");

    // The apps array: only without a worker filter.
    if q.worker.is_some() {
        report.apps = None;
    } else {
        let mut rows: Vec<AccessApp> = Vec::new();
        for ((worker, namespace), (requests, bytes, errors)) in &apps {
            let mut visitors = 0u64;
            for ((w, ns, _), h) in &per_app_day {
                if (w, ns) == (worker, namespace) {
                    visitors += h.estimate();
                }
            }
            rows.push(AccessApp {
                name: worker.clone(),
                namespace: (!namespace.is_empty()).then(|| namespace.clone()),
                requests: *requests,
                bytes: *bytes,
                errors: *errors,
                visitors,
            });
        }
        rows.sort_by(|a, b| b.requests.cmp(&a.requests).then(a.name.cmp(&b.name)));
        rows.truncate(50);
        report.apps = Some(rows);
    }

    // recordedSince: the oldest recorded bucket that the key may see.
    let recorded: Option<i64> = if let Some(w) = &q.worker {
        let mut sql = format!("SELECT MIN({bucket_col}) FROM {table} WHERE worker = ?1");
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(w.clone())];
        if let Some(ns) = &q.namespace {
            args.push(Box::new(ns.clone()));
            sql.push_str(&format!(" AND namespace = ?{}", args.len()));
        }
        if let Some(v) = &q.version {
            args.push(Box::new(v.clone()));
            sql.push_str(&format!(" AND version = ?{}", args.len()));
        }
        let refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        conn.query_row(&sql, refs.as_slice(), |r| r.get::<_, Option<i64>>(0))
            .map_err(|_| fail())?
            .filter(|_| scope_ok(w))
    } else {
        // (EDG-218 F3) The same filters the rest of the answer honours: a
        // namespace on the request never lets a date of an app outside it
        // answer for the start of the record.
        let mut sql = format!("SELECT worker, MIN({bucket_col}) FROM {table}");
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(ns) = &q.namespace {
            args.push(Box::new(ns.clone()));
            sql.push_str(&format!(" WHERE namespace = ?{}", args.len()));
        }
        sql.push_str(" GROUP BY worker");
        let refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        let mut stmt = conn.prepare(&sql).map_err(|_| fail())?;
        let rows: Vec<(String, i64)> = stmt
            .query_map(refs.as_slice(), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .map_err(|_| fail())?
            .filter_map(|row| row.ok())
            .filter(|(w, _)| scope_ok(w))
            .collect();
        rows.iter().map(|(_, min)| *min).min()
    };
    // (EDG-218 F2) On the daily table the bucket is a day number: the start
    // of the record is the start of that UTC day, not the day count read as
    // seconds.
    report.recorded_since = recorded.map(|v| fmt_rfc3339(if daily { v * 86_400 } else { v }));
    Ok(report)
}

// ---------------------------------------------------------------- request side

/// The per-request carrier, inserted by the counting middleware and filled
/// by `dispatch_worker`. The middleware reads the visit from the extensions
/// of the answer (EDG-218); the slot is the path of the errors, whose
/// response is built after the request is gone: `pipeline_handler` copies
/// what the slot holds into the answer of the error.
#[derive(Clone, Default)]
pub(crate) struct AccessVisitSlot {
    inner: Arc<Mutex<Option<AccessVisit>>>,
    stats: Arc<OnceLock<AccessStats>>,
}

impl AccessVisitSlot {
    fn fill(&self, visit: AccessVisit) {
        *self.inner.lock().unwrap() = Some(visit);
    }

    pub(crate) fn of(req: &Request<Body>) -> Option<AccessVisitSlot> {
        req.extensions().get::<AccessVisitSlot>().cloned()
    }

    fn stats(&self) -> Option<AccessStats> {
        self.stats.get().cloned()
    }
}

/// What the counting middleware puts in the extensions of the answer of an
/// app; the middleware takes it back to wrap the body.
#[derive(Clone)]
pub(crate) struct AccessVisit {
    worker: String,
    namespace: String,
    version: String,
    /// The instant this visit began: the salt of the hash and the bucket of
    /// the day come from this one instant (EDG-218).
    at_secs: i64,
    path: Option<String>,
    method_get: bool,
    country: Option<String>,
    referrer: Option<String>,
    device: &'static str,
    visitor: Option<u64>,
    status: u16,
    duration_ms: u64,
}

/// The parts of the dispatch the statistics need, told by `pipeline`.
pub(crate) struct VisitInput<'a> {
    pub headers: &'a HeaderMap,
    pub peer: Option<SocketAddr>,
    pub worker: &'a str,
    pub namespace: Option<&'a str>,
    pub version: &'a str,
    pub path: &'a str,
    pub method: &'a Method,
    pub redacted: bool,
    /// Core apps, `invoke` and the trusted internal (cron) do not count.
    pub skip: bool,
}

/// One counted visit in flight: `dispatch_worker` finishes it with the
/// status of the answer and the time to its head.
pub(crate) struct PendingVisit {
    visit: AccessVisit,
    slot: AccessVisitSlot,
    started: Instant,
}

/// Begins one visit from the slot the middleware left in the request, or
/// `None` when the request is not counted (statistics off, core app,
/// `invoke`, trusted internal).
pub(crate) fn begin_visit(
    slot: Option<AccessVisitSlot>,
    input: &VisitInput<'_>,
) -> Option<PendingVisit> {
    let slot = slot?;
    if input.skip {
        return None;
    }
    let stats = slot.stats()?;
    // One instant for the whole visit: the salt of the hash and the bucket
    // of the day come from it, so a visit just after UTC midnight never
    // hashes with yesterday's salt (EDG-218).
    let now = now_secs();
    let ua = input
        .headers
        .get(header::USER_AGENT)
        .map(|v| v.as_bytes())
        .unwrap_or_default();
    let device = classify_device(
        input
            .headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok()),
    );
    let address = visitor_address(input.headers, input.peer);
    let visitor = address.map(|address| {
        let mut msg = address.into_bytes();
        msg.push(0);
        msg.extend_from_slice(&ua[..ua.len().min(UA_CAP)]);
        let mac = hmac_sha256(&stats.salt_for(now), &msg);
        let mut head = [0u8; 8];
        head.copy_from_slice(&mac[..8]);
        u64::from_be_bytes(head)
    });
    let visitor = if device == "bot" { None } else { visitor };
    let path = if input.redacted {
        crate::operational_log::REDACTED_PATH.to_string()
    } else {
        clean_path(input.path)
    };
    let country = country_of(
        input
            .headers
            .get("cf-ipcountry")
            .and_then(|v| v.to_str().ok()),
    );
    let referrer = referrer_origin(
        input
            .headers
            .get(header::REFERER)
            .and_then(|v| v.to_str().ok()),
        input
            .headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok()),
    );
    Some(PendingVisit {
        visit: AccessVisit {
            worker: input.worker.to_string(),
            namespace: input.namespace.unwrap_or("").to_string(),
            version: input.version.to_string(),
            at_secs: now,
            path: Some(path),
            method_get: input.method == Method::GET,
            country,
            referrer,
            device,
            visitor,
            status: 0,
            duration_ms: 0,
        },
        slot,
        started: Instant::now(),
    })
}

impl PendingVisit {
    /// Settles the visit and returns the value for the response extensions;
    /// the slot carries the same value for the error answer.
    pub(crate) fn finish(mut self, status: StatusCode) -> AccessVisit {
        self.visit.status = status.as_u16();
        self.visit.duration_ms = self.started.elapsed().as_millis() as u64;
        self.slot.fill(self.visit.clone());
        self.visit
    }

    /// The dispatch answer is the status of the error answer. The answer is
    /// built after the request is gone, so the middleware takes the visit
    /// from the slot.
    pub(crate) fn fail(mut self, status: StatusCode) {
        self.visit.status = status.as_u16();
        self.visit.duration_ms = self.started.elapsed().as_millis() as u64;
        self.slot.fill(self.visit);
    }

    /// The answer of a dispatch that no process received (`Recycled`) leaves
    /// the visit to drop: nothing executed, the loop counts the next attempt.
    pub(crate) fn discard(self) {
        drop(self);
    }
}

/// The body wrapper of EDG-218: it counts the bytes as they leave, changes
/// nothing else (`size_hint`, trailers and errors pass as they are), and
/// records once when the body ends or is dropped.
struct CountedBody {
    inner: Body,
    payload: Option<Payload>,
    bytes: u64,
}

struct Payload {
    stats: AccessStats,
    visit: AccessVisit,
    html: bool,
}

impl CountedBody {
    fn record(&mut self) {
        let Some(Payload { stats, visit, html }) = self.payload.take() else {
            return;
        };
        let path = if html && visit.method_get && matches!(visit.status, 200..=399) {
            visit.path.clone()
        } else {
            None
        };
        let sample = Box::new(AccessSample {
            worker: visit.worker,
            namespace: visit.namespace,
            version: visit.version,
            at_secs: visit.at_secs,
            status: visit.status,
            duration_ms: visit.duration_ms,
            bytes: self.bytes,
            path,
            country: visit.country,
            referrer: visit.referrer,
            device: visit.device,
            visitor: visit.visitor,
        });
        if stats.0.tx.try_send(Command::Sample(sample)).is_err() {
            stats.0.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for CountedBody {
    fn drop(&mut self) {
        self.record();
    }
}

impl http_body::Body for CountedBody {
    type Data = bytes::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<bytes::Bytes>, Self::Error>>> {
        use std::task::Poll;
        let this = self.get_mut();
        match std::pin::Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    this.bytes += data.len() as u64;
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(err))) => {
                this.record();
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => {
                this.record();
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// The middleware outside the compression layer: it takes the value that
/// `dispatch_worker` left in the answer, wraps the body, and records the
/// bytes of the answer as they left.
pub(crate) async fn count_access_visits(
    state: State<OrchestratorState>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    let Some(stats) = state.server.access_stats() else {
        return next.run(req).await;
    };
    let slot = AccessVisitSlot::default();
    let _ = slot.stats.set(stats.clone());
    req.extensions_mut().insert(slot.clone());
    let mut res = next.run(req).await;
    let Some(visit) = res
        .extensions_mut()
        .remove::<AccessVisit>()
        .or_else(|| slot.of_self())
    else {
        return res;
    };
    let html = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().starts_with("text/html"));
    let body = std::mem::replace(res.body_mut(), Body::empty());
    *res.body_mut() = Body::new(CountedBody {
        inner: body,
        payload: Some(Payload { stats, visit, html }),
        bytes: 0,
    });
    res
}

impl AccessVisitSlot {
    fn of_self(&self) -> Option<AccessVisit> {
        self.inner.lock().unwrap().take()
    }
}

#[cfg(test)]
#[path = "access_stats_tests.rs"]
mod tests;
