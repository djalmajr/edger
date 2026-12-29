//! Known secret values (EDG-64): a value EdgeR handed to an app is
//! replaced by `[redacted]` wherever app text can surface.
//!
//! Values are kept only in memory, never on the disk, and a single instance
//! serves the whole process. A value stays known until the process ends, so
//! an old process can still print a rotated value. At most
//! [`MAX_KNOWN_SECRETS`] values and [`MAX_KNOWN_BYTES`] bytes of searched
//! forms are kept; past either limit the oldest value that was not
//! delivered again goes away, with one warning.
//!
//! Values shorter than [`MIN_SECRET_LEN`] bytes are not searched: they
//! would redact ordinary text. A multi-line value (a PEM key) also
//! contributes each line of at least [`MIN_LINE_LEN`] bytes, and each
//! long line in its JSON-escaped form, because the console reaches the
//! log line by line. The JSON-escaped form of a value is searched too,
//! when it differs. Base64, URL encoding and a value split across two
//! lines are not searched.
//!
//! A duplicate registration only moves the value in the order and does
//! not rebuild anything, unless the first one is still at work. A new
//! value is built into a fresh automaton outside the lock the readers
//! use, and `register` returns only when an automaton with the value is
//! installed. If the automaton cannot be built,
//! redaction falls back to a plain value-by-value search.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

use aho_corasick::{AhoCorasick, MatchKind};
use zeroize::Zeroizing;

pub const MAX_KNOWN_SECRETS: usize = 4_096;
pub const MAX_KNOWN_BYTES: usize = 4 * 1024 * 1024;
pub const MIN_SECRET_LEN: usize = 8;
pub const MIN_LINE_LEN: usize = 16;
pub const REPLACEMENT: &[u8] = b"[redacted]";

struct Entry {
    value: Zeroizing<String>,
    /// The searched forms of this value, computed once at registration.
    forms: Arc<Vec<Vec<u8>>>,
    /// Bytes of the searched forms, for the byte limit.
    bytes: usize,
    /// The first generation with this value: an older automaton lacks it.
    generation: u64,
}

struct Entries {
    values: VecDeque<Entry>,
    /// Bumped on every new value; the automaton carries the generation
    /// it was built from, so a build never installs over a newer one.
    generation: u64,
    total_bytes: usize,
    warned_over_limit: bool,
}

/// One searched form, in the forms of its value.
#[derive(Clone)]
struct Form {
    of: Arc<Vec<Vec<u8>>>,
    at: usize,
}

impl Form {
    fn bytes(&self) -> &[u8] {
        &self.of[self.at]
    }
}

struct AutomatonState {
    automaton: Option<AhoCorasick>,
    /// Every form in byte order, so that the ones that start with a text are
    /// together: a cut tail is looked up, not compared with each form.
    sorted: Vec<Form>,
    generation: u64,
    /// Whether any automaton was installed yet.
    installed: bool,
    /// The last build failed; redaction searches value by value.
    build_failed: bool,
    warned_build_failed: bool,
}

pub struct KnownSecrets {
    entries: RwLock<Entries>,
    automaton: RwLock<AutomatonState>,
}

impl fmt::Debug for KnownSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("KnownSecrets(..)")
    }
}

impl Default for KnownSecrets {
    fn default() -> Self {
        Self::new()
    }
}

impl KnownSecrets {
    pub fn new() -> Self {
        Self {
            entries: RwLock::new(Entries {
                values: VecDeque::new(),
                generation: 0,
                total_bytes: 0,
                warned_over_limit: false,
            }),
            automaton: RwLock::new(AutomatonState {
                automaton: None,
                sorted: Vec::new(),
                generation: 0,
                installed: false,
                build_failed: false,
                warned_build_failed: false,
            }),
        }
    }

    fn read_entries(&self) -> RwLockReadGuard<'_, Entries> {
        self.entries
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write_entries(&self) -> RwLockWriteGuard<'_, Entries> {
        self.entries
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn read_automaton(&self) -> RwLockReadGuard<'_, AutomatonState> {
        self.automaton
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write_automaton(&self) -> RwLockWriteGuard<'_, AutomatonState> {
        self.automaton
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn is_empty(&self) -> bool {
        self.read_entries().values.is_empty()
    }

    pub fn known_count(&self) -> usize {
        self.read_entries().values.len()
    }

    pub fn known_bytes(&self) -> usize {
        self.read_entries().total_bytes
    }

    /// Record a value before it is delivered to an app. Values under the
    /// minimum length are ignored.
    pub fn register(&self, value: &str) {
        if let Some(generation) = self.enter(value) {
            self.install(generation);
        }
    }

    /// Keeps the value and says which generation has to be installed before
    /// it is delivered, or nothing when the installed one already has it.
    fn enter(&self, value: &str) -> Option<u64> {
        let forms = patterns(value);
        if forms.is_empty() {
            return None;
        }
        let bytes: usize = forms.iter().map(Vec::len).sum();
        let mut warn_over_limit = false;
        let (first, newest) = {
            let mut entries = self.write_entries();
            // Delivered again: it becomes the newest, so it is not the
            // first one forgotten when a limit passes.
            let known = entries
                .values
                .iter()
                .position(|entry| entry.value.as_str() == value)
                .and_then(|position| entries.values.remove(position));
            let entry = known.unwrap_or_else(|| {
                entries.total_bytes += bytes;
                entries.generation += 1;
                Entry {
                    value: Zeroizing::new(value.to_string()),
                    forms: Arc::new(forms),
                    bytes,
                    generation: entries.generation,
                }
            });
            let first = entry.generation;
            entries.values.push_back(entry);
            while entries.values.len() > MAX_KNOWN_SECRETS || entries.total_bytes > MAX_KNOWN_BYTES
            {
                let Some(old) = entries.values.pop_front() else {
                    break;
                };
                entries.total_bytes -= old.bytes;
                warn_over_limit |= !std::mem::replace(&mut entries.warned_over_limit, true);
            }
            (first, entries.generation)
        };
        if warn_over_limit {
            tracing::warn!(
                limit = MAX_KNOWN_SECRETS,
                byte_limit = MAX_KNOWN_BYTES,
                "known secrets limit reached; the oldest values are no longer redacted"
            );
        }
        // Another thread can have the same new value, still on its way to the
        // automaton: who comes second must not deliver it before that.
        (self.read_automaton().generation < first).then_some(newest)
    }

    /// Build the automaton from a snapshot of the entries, outside the
    /// lock the readers use, and install it only when no newer value
    /// was registered meanwhile.
    fn install(&self, generation: u64) {
        let known = self.forms();
        let sorted = sorted(&known);
        match build(&known) {
            Ok(built) => {
                let mut state = self.write_automaton();
                if state.installed && state.generation > generation {
                    // A newer value already installed an automaton
                    // built from a snapshot that includes this one.
                    return;
                }
                // This build is at least as new as what is installed.
                state.automaton = Some(built);
                state.sorted = sorted;
                state.build_failed = false;
                state.installed = true;
                state.generation = generation;
            }
            Err(()) => {
                let mut state = self.write_automaton();
                if state.installed && state.generation > generation {
                    return;
                }
                state.automaton = None;
                state.sorted = sorted;
                state.build_failed = true;
                state.installed = true;
                state.generation = generation;
                let first = !state.warned_build_failed;
                state.warned_build_failed = true;
                drop(state);
                if first {
                    tracing::warn!(
                        "known secrets automaton could not be built; searching value by value"
                    );
                }
            }
        }
    }

    fn forms(&self) -> Vec<Arc<Vec<Vec<u8>>>> {
        let entries = self.read_entries();
        entries
            .values
            .iter()
            .map(|entry| Arc::clone(&entry.forms))
            .collect()
    }

    pub fn redact<'a>(&self, input: &'a str) -> Cow<'a, str> {
        let redacted = self.redact_bytes(input.as_bytes());
        match redacted {
            Cow::Borrowed(_) => Cow::Borrowed(input),
            Cow::Owned(bytes) => {
                Cow::Owned(String::from_utf8(bytes).unwrap_or_else(|error| {
                    String::from_utf8_lossy(&error.into_bytes()).into_owned()
                }))
            }
        }
    }

    pub fn redact_bytes<'a>(&self, input: &'a [u8]) -> Cow<'a, [u8]> {
        let state = self.read_automaton();
        if state.build_failed {
            drop(state);
            return self.redact_fallback(input);
        }
        let Some(automaton) = state.automaton.as_ref() else {
            return Cow::Borrowed(input);
        };
        // Every match, including overlapping ones: overlapping matches are
        // merged, so a value inside another one leaves no piece behind.
        let mut ranges: Vec<std::ops::Range<usize>> = automaton
            .find_overlapping_iter(input)
            .map(|matched| matched.start()..matched.end())
            .collect();
        if ranges.is_empty() {
            return Cow::Borrowed(input);
        }
        ranges.sort_by(|a, b| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
        let mut out = Vec::with_capacity(input.len());
        let mut cursor = 0;
        for range in ranges {
            if range.start < cursor {
                // Overlapping the segment just replaced: only its end
                // moves, never the start of the next copy.
                cursor = cursor.max(range.end);
                continue;
            }
            out.extend_from_slice(&input[cursor..range.start]);
            out.extend_from_slice(REPLACEMENT);
            cursor = range.end;
        }
        out.extend_from_slice(&input[cursor..]);
        Cow::Owned(out)
    }

    /// Plain value-by-value search, for when the automaton could not be
    /// built. Patterns are tried longest first at each position.
    fn redact_fallback<'a>(&self, input: &'a [u8]) -> Cow<'a, [u8]> {
        let known = self.forms();
        let mut forms: Vec<&[u8]> = known
            .iter()
            .flat_map(|forms| forms.iter().map(Vec::as_slice))
            .collect();
        if forms.is_empty() {
            return Cow::Borrowed(input);
        }
        forms.sort_by_key(|pattern| std::cmp::Reverse(pattern.len()));
        let mut out = Vec::with_capacity(input.len());
        let mut cursor = 0;
        while cursor < input.len() {
            let rest = &input[cursor..];
            let matched = forms.iter().find(|pattern| rest.starts_with(pattern));
            match matched {
                Some(pattern) => {
                    out.extend_from_slice(REPLACEMENT);
                    cursor += pattern.len();
                }
                None => {
                    out.push(input[cursor]);
                    cursor += 1;
                }
            }
        }
        Cow::Owned(out)
    }

    /// A truncated line (the console cut it at 4 KiB) may end with the
    /// beginning of a known value. Replace that tail when it is a proper
    /// prefix of at least [`MIN_SECRET_LEN`] bytes. A trailing `…`, the
    /// mark of the cut, is kept.
    pub fn redact_truncated_tail<'a>(&self, input: &'a str) -> Cow<'a, str> {
        let (core, suffix) = match input.strip_suffix('…') {
            Some(core) => (core, "…"),
            None => (input, ""),
        };
        if core.len() < MIN_SECRET_LEN {
            return Cow::Borrowed(input);
        }
        let state = self.read_automaton();
        let cut = (0..=core.len() - MIN_SECRET_LEN).find(|&start| {
            core.is_char_boundary(start) && starts_a_form(&state.sorted, &core.as_bytes()[start..])
        });
        let Some(cut) = cut else {
            return Cow::Borrowed(input);
        };
        let mut out = String::with_capacity(input.len() + REPLACEMENT.len());
        out.push_str(&core[..cut]);
        out.push_str("[redacted]");
        out.push_str(suffix);
        Cow::Owned(out)
    }
}

fn sorted(known: &[Arc<Vec<Vec<u8>>>]) -> Vec<Form> {
    let mut sorted: Vec<Form> = known
        .iter()
        .flat_map(|of| (0..of.len()).map(move |at| Form { of: of.clone(), at }))
        .collect();
    sorted.sort_unstable_by(|a, b| a.bytes().cmp(b.bytes()));
    sorted
}

/// Whether a form starts with `text` and goes on after it. In byte order the
/// first form above `text` is one of them, when there is any.
fn starts_a_form(sorted: &[Form], text: &[u8]) -> bool {
    let above = sorted.partition_point(|form| form.bytes() <= text);
    sorted
        .get(above)
        .is_some_and(|form| form.bytes().starts_with(text))
}

fn build(known: &[Arc<Vec<Vec<u8>>>]) -> Result<AhoCorasick, ()> {
    #[cfg(test)]
    BUILDS.with(|builds| builds.set(builds.get() + 1));
    if take_force_build_failure() {
        return Err(());
    }
    let mut seen: std::collections::HashSet<&[u8]> = std::collections::HashSet::new();
    let mut found: Vec<&[u8]> = Vec::new();
    for forms in known {
        for pattern in forms.iter() {
            if seen.insert(pattern.as_slice()) {
                found.push(pattern.as_slice());
            }
        }
    }
    AhoCorasick::builder()
        .match_kind(MatchKind::Standard)
        .build(found)
        .map_err(|_| ())
}

#[cfg(test)]
thread_local! {
    static FORCE_BUILD_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// How many automata this thread built.
    static BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn force_next_build_failure() {
    FORCE_BUILD_FAILURE.with(|flag| flag.set(true));
}

#[cfg(test)]
fn take_force_build_failure() -> bool {
    FORCE_BUILD_FAILURE.with(|flag| flag.replace(false))
}

#[cfg(not(test))]
fn take_force_build_failure() -> bool {
    false
}

/// Every form of `value` worth searching: itself, each long line, each
/// long line in its JSON-escaped form, and its JSON-escaped form.
fn patterns(value: &str) -> Vec<Vec<u8>> {
    if value.len() < MIN_SECRET_LEN {
        return Vec::new();
    }
    let mut out: Vec<Vec<u8>> = Vec::new();
    let add = |pattern: &str, out: &mut Vec<Vec<u8>>| {
        let bytes = pattern.as_bytes().to_vec();
        if !bytes.is_empty() && !out.contains(&bytes) {
            out.push(bytes);
        }
    };
    add(value, &mut out);
    for line in value.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.len() >= MIN_LINE_LEN {
            add(line, &mut out);
            let escaped = json_escaped(line);
            if escaped != line {
                add(&escaped, &mut out);
            }
        }
    }
    let escaped = json_escaped(value);
    if escaped != value {
        add(&escaped, &mut out);
    }
    out
}

fn json_escaped(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out
}

static KNOWN: OnceLock<Arc<KnownSecrets>> = OnceLock::new();

/// The process-wide instance, created on first registration. The read path
/// is one atomic load when nothing is known yet.
pub fn known_secrets() -> Option<Arc<KnownSecrets>> {
    KNOWN.get().cloned()
}

pub fn register_known_secret(value: &str) {
    KNOWN
        .get_or_init(|| Arc::new(KnownSecrets::new()))
        .register(value);
}

pub fn redact(input: &str) -> Cow<'_, str> {
    match KNOWN.get() {
        Some(known) => known.redact(input),
        None => Cow::Borrowed(input),
    }
}

pub fn redact_bytes(input: &[u8]) -> Cow<'_, [u8]> {
    match KNOWN.get() {
        Some(known) => known.redact_bytes(input),
        None => Cow::Borrowed(input),
    }
}

/// [`KnownSecrets::redact_truncated_tail`] on the process instance.
pub fn redact_truncated_tail(input: &str) -> Cow<'_, str> {
    match KNOWN.get() {
        Some(known) => known.redact_truncated_tail(input),
        None => Cow::Borrowed(input),
    }
}

#[cfg(test)]
#[path = "known_secrets_tests.rs"]
mod tests;
