//! (EDG-43) What the apps write on their console, kept on the volume.
//!
//! The events in memory are few and end with the process. With
//! `EDGER_CONSOLE_LOGS_PERSIST=on` each line of the console of an app also goes
//! to `<first worker root>/.edger/console-logs/<app>/`, in files of a bounded
//! size (segments), one JSON object per line. Each app has its own quota, so a
//! noisy one never takes the history of another.
//!
//! Two instances share the volume during an update, and each one writes only to
//! its own segments: nothing here needs a lock or the leader. Both remove what
//! is over the quota or too old, which can be done twice.
//!
//! One thread writes, and nobody waits for it: a line that does not fit in its
//! queue is counted, and the next one of that app says how many were lost.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use edger_core::CoreError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

const PERSIST_VAR: &str = "EDGER_CONSOLE_LOGS_PERSIST";
const MAX_MB_VAR: &str = "EDGER_CONSOLE_LOGS_MAX_MB";
const DAYS_VAR: &str = "EDGER_CONSOLE_LOGS_DAYS";
const DEFAULT_MAX_MB: u64 = 20;
const DEFAULT_DAYS: u64 = 7;

const MIB: u64 = 1024 * 1024;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// What waits to be written, at most.
const QUEUE_BYTES: usize = 8 * 1024 * 1024;
/// A segment ends also at this age, or the lines of a quiet app would stay for
/// as long as it writes one now and then.
const SEGMENT_AGE: Duration = DAY;
/// Each start of EdgeR begins a new segment.
const MAX_SEGMENTS: usize = 256;
const MAX_OPEN_FILES: usize = 64;
const SWEEP_EVERY: Duration = Duration::from_secs(60 * 60);
const WARN_EVERY: Duration = Duration::from_secs(60);
/// The clock of the files is a little behind the one of the lines.
const FILE_CLOCK_SLACK_MS: u64 = 1_000;
const READ_WAIT: Duration = Duration::from_secs(5);
const SETTLE_WAIT: Duration = Duration::from_secs(1);
/// What the exit of EdgeR waits for the last lines.
const EXIT_WAIT: Duration = Duration::from_millis(200);
const EXTENSION: &str = "jsonl";
const NOFOLLOW: i32 = rustix::fs::OFlags::NOFOLLOW.bits() as i32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SavedOutputSettings {
    pub max_bytes_per_app: u64,
    pub keep: Duration,
}

impl SavedOutputSettings {
    /// `None`: the output is not kept.
    pub fn from_env() -> Option<Self> {
        Self::read(|name| std::env::var(name).ok())
    }

    fn read(var: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let persist = var(PERSIST_VAR).unwrap_or_default();
        match persist.trim().to_ascii_lowercase().as_str() {
            "on" | "true" | "1" => {}
            "" | "off" | "false" | "0" => return None,
            _ => {
                tracing::warn!("{PERSIST_VAR} must be on or off; the console output is not kept");
                return None;
            }
        }
        let number = |name: &str, default: u64, max: u64| {
            let Some(value) = var(name).filter(|value| !value.trim().is_empty()) else {
                return default;
            };
            match value.trim().parse::<u64>() {
                Ok(value) if (1..=max).contains(&value) => value,
                _ => {
                    tracing::warn!("{name} must be a number from 1 to {max}; using {default}");
                    default
                }
            }
        };
        Some(Self {
            max_bytes_per_app: number(MAX_MB_VAR, DEFAULT_MAX_MB, 200) * MIB,
            keep: DAY * number(DAYS_VAR, DEFAULT_DAYS, 90) as u32,
        })
    }

    fn segment_bytes(self) -> u64 {
        (self.max_bytes_per_app / 16).clamp(64 * 1024, MIB)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedLine {
    pub at_ms: u64,
    pub level: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_id: Option<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    /// Lines of this app lost just before this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_count: Option<u64>,
}

/// The folder of an app: its name for who looks at the volume, and a digest that
/// tells apart two names that read the same.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SavedApp(String);

impl SavedApp {
    /// `worker` is the full name, with the namespace.
    pub fn new(worker: &str) -> Self {
        let digest = Sha256::digest(worker.as_bytes());
        let mut folder: String = worker
            .chars()
            .take(48)
            .map(|ch| match ch {
                'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' => ch,
                _ => '_',
            })
            .collect();
        folder.push('-');
        for byte in &digest[..8] {
            folder.push_str(&format!("{byte:02x}"));
        }
        Self(folder)
    }
}

#[derive(Clone, Debug, Default)]
pub struct SavedOutputQuery {
    pub version: Option<String>,
    pub level: Option<String>,
    /// Any text of the message, whatever the case.
    pub search: Option<String>,
    pub since_ms: Option<u64>,
    pub until_ms: Option<u64>,
    pub before: Option<Cursor>,
    pub limit: Option<usize>,
}

/// The place of a line: when, in which segment, and where in it. The lines of
/// two instances have one order, and a page begins where the last one ended.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Cursor {
    at_ms: u64,
    segment: String,
    offset: u64,
}

impl Cursor {
    pub fn parse(value: &str) -> Option<Self> {
        let mut parts = value.splitn(3, '.');
        let at_ms = parts.next()?.parse().ok()?;
        let offset = parts.next()?.parse().ok()?;
        let segment = parts.next()?;
        let known = |ch: char| ch.is_ascii_hexdigit() || ch == '-';
        (!segment.is_empty() && segment.len() <= 64 && segment.chars().all(known)).then(|| Self {
            at_ms,
            segment: segment.into(),
            offset,
        })
    }
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "{}.{}.{}", self.at_ms, self.offset, self.segment)
    }
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedOutputPage {
    /// The newest first.
    pub lines: Vec<SavedLine>,
    pub next_cursor: Option<String>,
}

enum Job {
    Line(SavedApp, Box<SavedLine>, usize),
    /// Everything before it is on the volume when it is answered.
    Settle(Sender<()>),
}

#[derive(Clone)]
pub struct SavedOutput(Arc<Shared>);

struct Shared {
    dir: PathBuf,
    settings: SavedOutputSettings,
    jobs: Sender<Job>,
    queued: Arc<AtomicUsize>,
    lost: Arc<Lost>,
    /// A search may read the whole quota of an app: one at a time.
    reading: Arc<Semaphore>,
}

#[derive(Default)]
struct Lost {
    total: AtomicU64,
    /// Not said yet by a line of the app.
    unsaid: Mutex<BTreeMap<SavedApp, u64>>,
}

impl Lost {
    fn add(&self, app: &SavedApp, lines: u64) {
        self.total.fetch_add(lines, Ordering::Relaxed);
        let mut unsaid = self.unsaid.lock().unwrap_or_else(PoisonError::into_inner);
        *unsaid.entry(app.clone()).or_default() += lines;
    }

    fn take(&self, app: &SavedApp) -> u64 {
        let mut unsaid = self.unsaid.lock().unwrap_or_else(PoisonError::into_inner);
        unsaid.remove(app).unwrap_or_default()
    }
}

impl SavedOutput {
    /// Starts the thread that writes below `first_root`.
    pub fn start(first_root: &Path, settings: SavedOutputSettings) -> std::io::Result<Self> {
        let dir = first_root.join(".edger").join("console-logs");
        create_private(&dir)?;
        let (jobs, received) = channel();
        let queued = Arc::new(AtomicUsize::new(0));
        let lost = Arc::new(Lost::default());
        let writer = Writer {
            dir: dir.clone(),
            settings,
            instance: uuid::Uuid::new_v4().simple().to_string()[..12].to_string(),
            serial: 0,
            segments: BTreeMap::new(),
            lost: Arc::clone(&lost),
            warned: None,
        };
        let waiting = Arc::clone(&queued);
        std::thread::Builder::new()
            .name("edger-saved-output".into())
            .spawn(move || writer.run(&received, &waiting))?;
        Ok(Self(Arc::new(Shared {
            dir,
            settings,
            jobs,
            queued,
            lost,
            reading: Arc::new(Semaphore::new(1)),
        })))
    }

    /// Never waits. The message must be already without the known secrets.
    pub fn save(&self, app: SavedApp, line: SavedLine) {
        let shared = &self.0;
        // The message, and about what the other fields take.
        let size = line.message.len() + 256;
        if shared.queued.fetch_add(size, Ordering::AcqRel) + size > QUEUE_BYTES {
            shared.queued.fetch_sub(size, Ordering::AcqRel);
            shared.lost.add(&app, 1);
            return;
        }
        if let Err(refused) = shared.jobs.send(Job::Line(app, Box::new(line), size)) {
            shared.queued.fetch_sub(size, Ordering::AcqRel);
            if let Job::Line(app, ..) = refused.0 {
                shared.lost.add(&app, 1);
            }
        }
    }

    pub fn lost_lines_total(&self) -> u64 {
        self.0.lost.total.load(Ordering::Relaxed)
    }

    pub fn settings(&self) -> SavedOutputSettings {
        self.0.settings
    }

    /// Reads in a thread of its own, one search at a time.
    pub async fn page(
        &self,
        app: SavedApp,
        query: SavedOutputQuery,
    ) -> Result<SavedOutputPage, CoreError> {
        let turn = Arc::clone(&self.0.reading).acquire_owned();
        let turn = tokio::time::timeout(READ_WAIT, turn).await;
        let Ok(Ok(turn)) = turn else {
            return Err(CoreError::new(
                "SAVED_OUTPUT_BUSY",
                "another search of the saved output is running; try again",
            ));
        };
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let _turn = turn;
            this.settle(SETTLE_WAIT);
            this.read(&app, &query, now_ms())
        })
        .await
        .map_err(|error| CoreError::new("SAVED_OUTPUT_UNREADABLE", error.to_string()))?
        .map_err(|error| {
            tracing::warn!(%error, "the saved output of an app cannot be read");
            CoreError::new(
                "SAVED_OUTPUT_UNREADABLE",
                "the saved output cannot be read; see the log of EdgeR",
            )
        })
    }

    /// At the exit of EdgeR.
    pub fn finish(&self) {
        self.settle(EXIT_WAIT);
    }

    /// Waits a little for the lines that were already sent.
    fn settle(&self, limit: Duration) {
        let (done, wait) = channel();
        if self.0.jobs.send(Job::Settle(done)).is_ok() {
            let _ = wait.recv_timeout(limit);
        }
    }

    fn read(
        &self,
        app: &SavedApp,
        query: &SavedOutputQuery,
        now_ms: u64,
    ) -> std::io::Result<SavedOutputPage> {
        let settings = self.0.settings;
        let limit = query.limit.unwrap_or(100).clamp(1, 200);
        let search = query.search.as_ref().map(|text| text.to_lowercase());
        // The files go some time after their lines are too old.
        let oldest = now_ms.saturating_sub(settings.keep.as_millis() as u64);
        let wanted = |line: &SavedLine| {
            line.at_ms >= oldest
                && query.since_ms.is_none_or(|since| line.at_ms >= since)
                && query.until_ms.is_none_or(|until| line.at_ms <= until)
                && query.version.as_ref().is_none_or(|v| *v == line.version)
                && query
                    .level
                    .as_ref()
                    .is_none_or(|level| *level == line.level)
                && search
                    .as_ref()
                    .is_none_or(|text| line.message.to_lowercase().contains(text))
        };
        let mut segments = segments_of(&self.0.dir.join(&app.0))?;
        // The newest first. The one that ended before every line of a full page
        // cannot have a line of it, nor can the ones after it.
        segments.reverse();
        let mut found: Vec<(Cursor, SavedLine)> = Vec::new();
        for segment in segments {
            if found.len() > limit
                && found
                    .last()
                    .is_some_and(|(last, _)| segment.ended_ms + FILE_CLOCK_SLACK_MS < last.at_ms)
            {
                break;
            }
            let mut text = Vec::new();
            match open_segment(&segment.path) {
                // Never more than what a writer leaves in one.
                Ok(file) => file.take(4 * MIB).read_to_end(&mut text)?,
                // Removed meanwhile, for its age or the quota.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let mut offset = 0;
            for raw in text.split_inclusive(|byte| *byte == b'\n') {
                let place = Cursor {
                    at_ms: 0,
                    segment: segment.name.clone(),
                    offset,
                };
                offset += raw.len() as u64;
                // A line that a crash cut does not parse.
                let Ok(line) = serde_json::from_slice::<SavedLine>(raw) else {
                    continue;
                };
                let place = Cursor {
                    at_ms: line.at_ms,
                    ..place
                };
                if wanted(&line) && query.before.as_ref().is_none_or(|before| place < *before) {
                    found.push((place, line));
                }
            }
            found.sort_by(|a, b| b.0.cmp(&a.0));
            found.truncate(limit + 1);
        }
        let more = found.len() > limit;
        found.truncate(limit);
        Ok(SavedOutputPage {
            next_cursor: more
                .then(|| found.last().map(|(place, _)| place.to_string()))
                .flatten(),
            lines: found.into_iter().map(|(_, line)| line).collect(),
        })
    }
}

struct Segment {
    path: PathBuf,
    name: String,
    /// When it was last written.
    ended_ms: u64,
    bytes: u64,
}

/// The segments of an app, the oldest first.
fn segments_of(folder: &Path) -> std::io::Result<Vec<Segment>> {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut segments = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension() != Some(&OsString::from(EXTENSION)) {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        let name = name.to_string();
        // Another instance may remove it between the two steps.
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_file() {
            segments.push(Segment {
                name,
                ended_ms: metadata.modified().map_or(0, since_epoch_ms),
                bytes: metadata.len(),
                path,
            });
        }
    }
    segments.sort_by(|a, b| (a.ended_ms, &a.name).cmp(&(b.ended_ms, &b.name)));
    Ok(segments)
}

struct OpenSegment {
    path: PathBuf,
    /// `None`: closed for the number of open files, and opened again when needed.
    file: Option<File>,
    bytes: u64,
    /// The highest `at_ms` in it.
    newest_ms: u64,
    since: Instant,
}

struct Writer {
    dir: PathBuf,
    settings: SavedOutputSettings,
    instance: String,
    serial: u64,
    segments: BTreeMap<SavedApp, OpenSegment>,
    lost: Arc<Lost>,
    warned: Option<Instant>,
}

impl Writer {
    fn run(mut self, jobs: &Receiver<Job>, queued: &AtomicUsize) {
        self.sweep();
        let mut swept = Instant::now();
        loop {
            match jobs.recv_timeout(SWEEP_EVERY.saturating_sub(swept.elapsed())) {
                Ok(Job::Line(app, line, size)) => {
                    self.write(&app, *line);
                    queued.fetch_sub(size, Ordering::AcqRel);
                }
                Ok(Job::Settle(done)) => {
                    let _ = done.send(());
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if swept.elapsed() >= SWEEP_EVERY {
                self.sweep();
                swept = Instant::now();
            }
        }
    }

    fn write(&mut self, app: &SavedApp, mut line: SavedLine) {
        let unsaid = self.lost.take(app);
        if unsaid > 0 {
            line.dropped_count = Some(line.dropped_count.unwrap_or_default() + unsaid);
        }
        let mut text = match serde_json::to_vec(&line) {
            Ok(text) => text,
            Err(_) => return,
        };
        text.push(b'\n');
        if let Err(error) = self.append(app, line.at_ms, &text) {
            // The rest of a line that was cut must not join the next one.
            self.segments.remove(app);
            self.lost.add(app, unsaid.saturating_add(1));
            // What was already counted once.
            self.lost.total.fetch_sub(unsaid, Ordering::Relaxed);
            if self.warned.is_none_or(|at| at.elapsed() >= WARN_EVERY) {
                self.warned = Some(Instant::now());
                tracing::warn!(%error, "the console output of the apps cannot be kept on the volume");
            }
        }
    }

    fn append(&mut self, app: &SavedApp, at_ms: u64, text: &[u8]) -> std::io::Result<()> {
        let limit = self.settings.segment_bytes();
        let full = self.segments.get(app).is_some_and(|segment| {
            segment.bytes + text.len() as u64 > limit
                || segment.since.elapsed() >= SEGMENT_AGE
                // The clock went back: a reader takes the time of the file for
                // the end of its lines.
                || at_ms + FILE_CLOCK_SLACK_MS < segment.newest_ms
        });
        if full {
            self.segments.remove(app);
        }
        if self
            .segments
            .values()
            .filter(|segment| segment.file.is_some())
            .count()
            >= MAX_OPEN_FILES
        {
            for segment in self.segments.values_mut() {
                segment.file = None;
            }
        }
        if let Some(segment) = self.segments.get_mut(app) {
            if segment.file.is_none() {
                segment.file = append_to(&segment.path).ok();
            }
            if let Some(file) = &mut segment.file {
                // Another instance may have removed it for its age.
                if file.metadata()?.nlink() > 0 {
                    file.write_all(text)?;
                    segment.bytes += text.len() as u64;
                    segment.newest_ms = segment.newest_ms.max(at_ms);
                    return Ok(());
                }
            }
            self.segments.remove(app);
        }
        let mut segment = self.begin(app)?;
        if let Some(file) = &mut segment.file {
            file.write_all(text)?;
        }
        segment.bytes = text.len() as u64;
        segment.newest_ms = at_ms;
        self.segments.insert(app.clone(), segment);
        Ok(())
    }

    fn begin(&mut self, app: &SavedApp) -> std::io::Result<OpenSegment> {
        let folder = self.dir.join(&app.0);
        create_private(&folder)?;
        // Also the segment of another instance, which may begin it right now.
        self.prune(&folder, 2 * self.settings.segment_bytes())?;
        self.serial += 1;
        let path = folder.join(format!(
            "{:016}-{}-{:x}.{EXTENSION}",
            now_ms(),
            self.instance,
            self.serial
        ));
        let file = OpenOptions::new()
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        Ok(OpenSegment {
            path,
            file: Some(file),
            bytes: 0,
            newest_ms: 0,
            since: Instant::now(),
        })
    }

    /// Removes the oldest segments until `room` bytes more fit in the quota.
    fn prune(&self, folder: &Path, room: u64) -> std::io::Result<()> {
        let segments = segments_of(folder)?;
        let mut bytes: u64 = segments.iter().map(|segment| segment.bytes).sum();
        let mut left = segments.len();
        let oldest = now_ms().saturating_sub(self.settings.keep.as_millis() as u64);
        for segment in segments {
            let over = bytes + room > self.settings.max_bytes_per_app || left >= MAX_SEGMENTS;
            if !over && segment.ended_ms >= oldest {
                break;
            }
            match std::fs::remove_file(&segment.path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
            bytes = bytes.saturating_sub(segment.bytes);
            left -= 1;
        }
        Ok(())
    }

    /// The apps that write nothing, or that were deleted, get old too.
    fn sweep(&mut self) {
        let Ok(folders) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for folder in folders.flatten() {
            if !folder.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            if let Err(error) = self.prune(&folder.path(), 0) {
                tracing::warn!(%error, "old console output of an app cannot be removed");
            }
            // Only an empty one goes.
            let _ = std::fs::remove_dir(folder.path());
        }
    }
}

fn create_private(dir: &Path) -> std::io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

fn append_to(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .append(true)
        .custom_flags(NOFOLLOW)
        .open(path)
}

fn open_segment(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(NOFOLLOW)
        .open(path)
}

fn since_epoch_ms(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

fn now_ms() -> u64 {
    since_epoch_ms(SystemTime::now())
}

#[cfg(test)]
#[path = "saved_output_tests.rs"]
mod tests;
