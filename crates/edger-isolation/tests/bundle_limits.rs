//! EDG-108: one bundle at a time, bounded in time and memory, through the
//! public entries production uses (`resolve_bundle_entry` for the persistent
//! process, `DenoIsolate::execute_fetch` for `EDGER_JS_RUNTIME=bridge`).
//!
//! The bundler is a fake `deno` (a shell script) whose behavior each test
//! chooses, so the limits can be small. The real one runs in the `#[ignore]`
//! test. The fake records its process ids, and every test that kills it proves
//! that neither the leader nor its children are left.

#![cfg(all(target_os = "linux", feature = "deno", feature = "multiproc"))]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use edger_core::{parse_worker_config, Isolate, SerializedRequest, WorkerConfig, WorkerManifest};
use edger_isolation::deno::{stop_bundling, BundleLimits, DenoFacade};
use edger_isolation::{BundleEntry, DenoCliBundler, DenoIsolate, IsolationError};

/// The turn is one per process: every test of this binary needs it for itself.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const LONG: Duration = Duration::from_secs(30);

fn limits(timeout: Duration, memory_mb: u64) -> BundleLimits {
    BundleLimits {
        timeout,
        memory_bytes: memory_mb * 1024 * 1024,
    }
}

fn roomy() -> BundleLimits {
    limits(LONG, 1024)
}

/// A temp root with workers, a fake `deno` and its records. `mode-<app>` files
/// select what `deno bundle` does for that app; without one it succeeds.
struct Lab {
    root: tempfile::TempDir,
}

impl Lab {
    fn new() -> Self {
        let lab = Self {
            root: tempfile::tempdir().unwrap(),
        };
        // $app is the name of the worker directory (the bundler's cwd; the
        // graph check of the minimal fallback runs in a directory below it).
        let script = r#"#!/bin/sh
rec=ROOT/rec
if [ "$1" = "--version" ]; then
  if [ -f "$rec/hang-version" ]; then echo "$$" >> "$rec/pids"; exec sleep 300; fi
  echo "deno 9.9.9 (fake ROOT)"; exit 0
fi
app=$(pwd | sed 's|^ROOT/workers/||; s|/\..*||; s|/|_|g')
step=$1
[ "$1" = info ] && [ "$(pwd)" != "ROOT/workers/$(echo "$app" | sed 's|_|/|')" ] && step=fallback
mode=$(cat "$rec/mode-$step-$app" 2>/dev/null)
echo "$step $app" >> "$rec/calls"
echo "$$" >> "$rec/pids"
case "$mode" in
  hang) sleep 300 & echo "$!" >> "$rec/pids"; touch "$rec/hung-$app"; wait ;;
  orphan) sleep 300 & echo "$!" >> "$rec/pids" ;;
  eat) ulimit -v 3000000; sh -c 'echo "$$" >> "$0/pids"; exec awk "BEGIN { s = sprintf(\"%1048576s\", \"\"); while (1) a[n++] = s n }"' "$rec" & wait ;;
  fail) echo "error: broken app" >&2; exit 1 ;;
  registry) echo "error: fetching @esbuild from registry.npmjs.org failed" >&2; exit 1 ;;
  noise) head -c 30000000 /dev/zero | tr '\0' x >&2; echo "error: last words" >&2; exit 1 ;;
  flood) head -c 100000000 /dev/zero; exit 0 ;;
  slow) sleep 0.5 ;;
  nap-*) sleep "${mode#nap-}" ;;
esac
if [ "$1" = "info" ]; then printf '{"roots":[],"modules":[]}'; exit 0; fi
out=; prev=
for a in "$@"; do [ "$prev" = "--output" ] && out="$a"; prev="$a"; done
printf '%s' "${GOMEMLIMIT}" > "$rec/gomemlimit"
echo "end $app" >> "$rec/calls"
printf 'const bundled = true;\n' > "$out"
"#
        .replace("ROOT", &lab.root.path().canonicalize().unwrap().display().to_string());
        fs::create_dir_all(lab.rec()).unwrap();
        fs::create_dir_all(lab.root.path().join("workers")).unwrap();
        fs::write(lab.deno(), script).unwrap();
        fs::set_permissions(lab.deno(), fs::Permissions::from_mode(0o755)).unwrap();
        lab
    }

    fn rec(&self) -> PathBuf {
        self.root.path().join("rec")
    }

    fn deno(&self) -> PathBuf {
        self.root.path().join("fake-deno")
    }

    fn worker(&self, name: &str) -> PathBuf {
        let dir = self.root.path().join("workers").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("index.ts"),
            "import { value } from './lib.ts';\nDeno.serve(() => new Response(value));\n",
        )
        .unwrap();
        fs::write(dir.join("lib.ts"), "export const value = 'ok';\n").unwrap();
        dir
    }

    fn mode(&self, step: &str, app: &str, mode: &str) {
        fs::write(self.rec().join(format!("mode-{step}-{app}")), mode).unwrap();
    }

    fn heal(&self, step: &str, app: &str) {
        fs::remove_file(self.rec().join(format!("mode-{step}-{app}"))).unwrap();
    }

    /// Changes the files of the app, as a new deploy or an edit in place does.
    fn edit(&self, app: &str) {
        let lib = self.worker_path(app).join("lib.ts");
        let source = fs::read_to_string(&lib).unwrap();
        fs::write(lib, format!("{source}// edited\n")).unwrap();
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.rec().join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn count(&self, call: &str) -> usize {
        self.calls().iter().filter(|line| *line == call).count()
    }

    fn bundler(&self, limits: BundleLimits) -> DenoCliBundler {
        DenoCliBundler::new(self.deno().to_string_lossy()).with_limits(limits)
    }

    async fn resolve(
        &self,
        limits: BundleLimits,
        app: &str,
        wait: Duration,
    ) -> Result<BundleEntry, IsolationError> {
        resolve(self.bundler(limits), self.worker_path(app), wait).await
    }

    fn worker_path(&self, app: &str) -> PathBuf {
        self.root.path().join("workers").join(app)
    }

    async fn until_hung(&self, app: &str) {
        let marker = self.rec().join(format!("hung-{app}"));
        eventually("the fake bundler hangs", || marker.exists()).await;
    }

    /// Every process the fake recorded, as `(pid, is it still running)`.
    fn processes(&self) -> Vec<(u32, bool)> {
        fs::read_to_string(self.rec().join("pids"))
            .unwrap_or_default()
            .lines()
            .map(|line| line.trim().parse().unwrap())
            .map(|pid| (pid, alive(pid)))
            .collect()
    }

    fn assert_no_process_left(&self, at_least: usize) {
        let processes = self.processes();
        assert!(processes.len() >= at_least, "{processes:?}");
        assert!(processes.iter().all(|(_, alive)| !alive), "{processes:?}");
    }
}

impl Drop for Lab {
    /// Also after a failed assertion: end the fakes this lab recorded and that
    /// still run (all of them are `sh`, `sleep`, `awk` or `cat`).
    fn drop(&mut self) {
        for (pid, alive) in self.processes() {
            let comm = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
            if alive && ["fake-deno", "sh", "sleep", "awk", "gawk", "cat"].contains(&comm.trim()) {
                let _ = std::process::Command::new("kill")
                    .args(["-9", &pid.to_string()])
                    .status();
            }
        }
    }
}

fn alive(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        !stat
            .rsplit_once(") ")
            .is_some_and(|(_, rest)| rest.starts_with(['Z', 'X']))
    })
}

async fn resolve(
    bundler: DenoCliBundler,
    worker: PathBuf,
    wait: Duration,
) -> Result<BundleEntry, IsolationError> {
    let fallback = tempfile::tempdir().unwrap();
    let entry = worker.join("index.ts");
    let resolved = bundler.resolve_bundle_entry(&worker, &entry, fallback.path(), wait);
    // Above every limit used here: a bundle without one fails the test
    // instead of hanging it.
    tokio::time::timeout(Duration::from_secs(45), resolved)
        .await
        .expect("no limit stopped the bundle")
}

async fn eventually(what: &str, check: impl Fn() -> bool) {
    let started = Instant::now();
    while !check() {
        assert!(started.elapsed() < LONG, "never happened: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn code(result: &Result<BundleEntry, IsolationError>) -> &str {
    match result {
        Ok(_) => "ok",
        Err(err) => &err.code,
    }
}

/// Collects the `warn` lines of the whole binary, one string per event.
struct WarnLog;

static WARNINGS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

impl tracing::Subscriber for WarnLog {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push_str(&format!("{field}={value:?} "));
            }
        }
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        WARNINGS.lock().unwrap().push(fields.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test(flavor = "multi_thread")]
async fn the_log_names_the_app_the_limit_and_the_way_out_once() {
    let _serial = SERIAL.lock().await;
    let _ = tracing::subscriber::set_global_default(WarnLog);
    let lab = Lab::new();
    lab.worker("logged/3.1.4");
    lab.mode("bundle", "logged_3.1.4", "hang");
    let result = lab
        .resolve(
            limits(Duration::from_millis(300), 1024),
            "logged/3.1.4",
            LONG,
        )
        .await;
    assert_eq!(code(&result), "DENO_BUNDLE_TIMEOUT");
    let warnings = WARNINGS.lock().unwrap().clone();
    let of_app: Vec<_> = warnings
        .iter()
        .filter(|line| line.contains("logged/3.1.4"))
        .collect();
    assert_eq!(of_app.len(), 1, "{warnings:?}");
    for part in [
        "DENO_BUNDLE_TIMEOUT",
        "300 ms",
        "EDGER_BUNDLE_TIMEOUT_MS",
        "single file",
    ] {
        assert!(of_app[0].contains(part), "{part}: {}", of_app[0]);
    }
}

// ---- C1: one at a time

#[tokio::test(flavor = "multi_thread")]
async fn different_apps_and_versions_bundle_one_at_a_time_and_all_come_up() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new();
    for (app, label) in [
        ("a", "a"),
        ("shop/1.0.0", "shop_1.0.0"),
        ("shop/2.0.0", "shop_2.0.0"),
    ] {
        lab.worker(app);
        lab.mode("bundle", label, "slow");
    }
    let (a, one, two) = tokio::join!(
        lab.resolve(roomy(), "a", LONG),
        lab.resolve(roomy(), "shop/1.0.0", LONG),
        lab.resolve(roomy(), "shop/2.0.0", LONG),
    );
    let paths = [a, one, two].map(|entry| entry.unwrap().bundle.path);
    assert!(paths[1].contains("/shop/1.0.0/") && paths[2].contains("/shop/2.0.0/"));
    let calls = lab.calls();
    assert_eq!(calls.len(), 9, "{calls:?}");
    for bundle in calls.chunks(3) {
        let app = bundle[0].strip_prefix("info ").expect("starts with info");
        assert_eq!(bundle[1], format!("bundle {app}"), "{calls:?}");
        assert_eq!(bundle[2], format!("end {app}"), "{calls:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queue_longer_than_the_worker_timeout_answers_busy_and_a_cache_hit_does_not_wait() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new();
    for app in ["cached", "stuck", "late"] {
        lab.worker(app);
    }
    // Zero wait: a free turn is taken anyway.
    lab.resolve(roomy(), "cached", Duration::ZERO)
        .await
        .unwrap();
    lab.mode("bundle", "stuck", "hang");
    let stuck = tokio::spawn(resolve(
        lab.bundler(limits(Duration::from_secs(4), 1024)),
        lab.worker_path("stuck"),
        LONG,
    ));
    lab.until_hung("stuck").await;

    lab.resolve(roomy(), "cached", Duration::ZERO)
        .await
        .expect("a cache hit needs no turn");
    for wait in [Duration::ZERO, Duration::from_millis(200)] {
        let err = lab.resolve(roomy(), "late", wait).await.unwrap_err();
        assert_eq!(err.code, "DENO_BUNDLE_BUSY");
        assert!(err.message.contains("late"), "{}", err.message);
    }
    assert_eq!(lab.count("info late"), 0, "nothing ran out of turn");

    // It is in line again, and comes up once the stuck one is cut.
    lab.resolve(roomy(), "late", LONG).await.unwrap();
    assert_eq!(code(&stuck.await.unwrap()), "DENO_BUNDLE_TIMEOUT");
    lab.assert_no_process_left(4);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_bundle_gives_the_turn_back() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new();
    lab.worker("broken");
    lab.worker("next");
    lab.mode("bundle", "broken", "fail");
    let err = lab.resolve(roomy(), "broken", LONG).await.unwrap_err();
    assert_eq!(err.code, "DENO_BUNDLE_FAILED");
    assert!(err.message.contains("broken app"));
    lab.resolve(roomy(), "next", Duration::ZERO)
        .await
        .expect("the turn is free");

    // An ordinary failure is not paused: the next request bundles again.
    let again = lab.resolve(roomy(), "broken", LONG).await;
    assert_eq!(code(&again), "DENO_BUNDLE_FAILED");
    assert_eq!(lab.count("bundle broken"), 2);
}

/// Two versions of one app and other apps: only the bundle that reached the
/// limit is paused.
#[tokio::test(flavor = "multi_thread")]
async fn an_app_that_keeps_hanging_does_not_starve_the_others() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new();
    for app in ["shop/1.0.0", "shop/2.0.0", "a", "b"] {
        lab.worker(app);
    }
    lab.mode("bundle", "shop_1.0.0", "hang");
    let short = limits(Duration::from_millis(1500), 1024);
    let first = lab.resolve(short, "shop/1.0.0", LONG).await;
    assert_eq!(code(&first), "DENO_BUNDLE_TIMEOUT");

    // Requests for the stuck version go on, with no pause between them.
    let (bundler, stuck) = (lab.bundler(short), lab.worker_path("shop/1.0.0"));
    let requests = tokio::spawn(async move {
        loop {
            let started = Instant::now();
            let result = resolve(bundler.clone(), stuck.clone(), LONG).await;
            assert_eq!(code(&result), "DENO_BUNDLE_TIMEOUT");
            assert!(started.elapsed() < Duration::from_secs(1), "at once");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    for app in ["a", "shop/2.0.0", "b"] {
        lab.resolve(roomy(), app, Duration::from_millis(500))
            .await
            .unwrap_or_else(|err| panic!("{app}: {err}"));
    }
    assert!(!requests.is_finished(), "every answer was the pause");
    requests.abort();
    assert_eq!(lab.count("bundle shop_1.0.0"), 1);
}

/// Refused even while the turn is taken: the pause never joins the queue.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_bundle_answers_without_waiting_for_the_turn() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new();
    lab.worker("fat");
    lab.worker("busy");
    lab.mode("bundle", "fat", "eat");
    lab.mode("bundle", "busy", "hang");
    let first = lab
        .resolve(limits(LONG, 150), "fat", LONG)
        .await
        .unwrap_err();
    assert_eq!(first.code, "DENO_BUNDLE_MEMORY");
    let busy = tokio::spawn(resolve(
        lab.bundler(limits(Duration::from_secs(3), 1024)),
        lab.worker_path("busy"),
        LONG,
    ));
    lab.until_hung("busy").await;
    let started = Instant::now();
    let again = lab.resolve(roomy(), "fat", LONG).await.unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(again.code, first.code);
    let message = &again.message;
    let seconds = message.strip_prefix("bundle paused for ").expect(message);
    let (seconds, rest) = seconds.split_once(" s: ").expect(message);
    let left: u64 = seconds.parse().expect(message);
    assert!((50..=60).contains(&left), "{message}");
    for part in [
        "fat used more than 150 MB",
        &format!("tries again in {left} s"),
        "single file",
    ] {
        assert!(rest.contains(part), "{part}: {message}");
    }
    let root = lab.root.path().display().to_string();
    assert!(!message.contains(&root), "{message}");
    assert!(!busy.is_finished());
    let _ = busy.await;
}

/// Equal uncached bundles wait in line with no single flight: the first one
/// that reaches the limit answers for all of them.
#[tokio::test(flavor = "multi_thread")]
async fn uncached_requests_already_in_line_do_not_repeat_the_limit() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new();
    let worker = lab.worker("app");
    fs::write(worker.join(".edger-bundle-cache"), "").unwrap();
    lab.mode("bundle", "app", "hang");
    let short = limits(Duration::from_secs(1), 1024);
    let (a, b, c) = tokio::join!(
        lab.resolve(short, "app", LONG),
        lab.resolve(short, "app", LONG),
        lab.resolve(short, "app", LONG),
    );
    for result in [a, b, c] {
        assert_eq!(code(&result), "DENO_BUNDLE_TIMEOUT");
    }
    assert_eq!(lab.count("bundle app"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_wait_in_line_does_not_count_toward_the_time_limit() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new();
    lab.worker("first");
    lab.worker("second");
    lab.mode("bundle", "first", "nap-3");
    lab.mode("bundle", "second", "nap-1.5");
    let first = tokio::spawn(resolve(
        lab.bundler(roomy()),
        lab.worker_path("first"),
        LONG,
    ));
    eventually("the first one bundles", || lab.count("bundle first") == 1).await;
    // 3 s in line plus 1.5 s of bundle, with a limit of 4 s.
    lab.resolve(limits(Duration::from_secs(4), 1024), "second", LONG)
        .await
        .expect("only its own time counts");
    first.await.unwrap().unwrap();
}

/// The variable is read from the environment, so this runs in its own process.
#[test]
fn a_gomemlimit_of_the_operator_is_kept() {
    let _serial = SERIAL.blocking_lock();
    if std::env::var_os("GOMEMLIMIT").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "a_gomemlimit_of_the_operator_is_kept"])
            .env("GOMEMLIMIT", "700MiB")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
        return;
    }
    let lab = Lab::new();
    lab.worker("app");
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(lab.resolve(roomy(), "app", LONG))
        .unwrap();
    let seen = fs::read_to_string(lab.rec().join("gomemlimit")).unwrap();
    assert_eq!(seen, "700MiB");
}

// ---- T1: time

#[tokio::test(flavor = "multi_thread")]
async fn a_bundler_that_hangs_is_killed_with_its_children_and_an_edited_app_retries() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new();
    lab.worker("app");
    lab.worker("other");
    // `info` first, then `bundle`: both steps are bounded.
    for (step, at_least) in [("info", 2), ("bundle", 5)] {
        lab.mode(step, "app", "hang");
        let started = Instant::now();
        let err = lab
            .resolve(limits(Duration::from_millis(700), 1024), "app", LONG)
            .await
            .unwrap_err();
        assert_eq!(err.code, "DENO_BUNDLE_TIMEOUT", "{step}");
        for part in ["app", "700 ms", "EDGER_BUNDLE_TIMEOUT_MS", "single file"] {
            assert!(err.message.contains(part), "{part}: {}", err.message);
        }
        assert!(started.elapsed() >= Duration::from_millis(700));
        assert!(started.elapsed() < Duration::from_secs(10));
        lab.assert_no_process_left(at_least);
        lab.heal(step, "app");
        lab.edit("app");
    }
    let calls = lab.calls();
    assert_eq!(lab.count("bundle app"), 1, "no retry on its own: {calls:?}");

    lab.resolve(roomy(), "other", Duration::ZERO).await.unwrap();
    lab.resolve(roomy(), "app", Duration::ZERO)
        .await
        .expect("the edited app bundles");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_time_limit_covers_the_minimal_fallback_and_keeps_its_code() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new();
    lab.worker("app");
    lab.mode("bundle", "app", "registry");
    lab.mode("fallback", "app", "hang");
    let result = lab
        .resolve(limits(Duration::from_secs(2), 1024), "app", LONG)
        .await;
    assert_eq!(code(&result), "DENO_BUNDLE_TIMEOUT");
    assert_eq!(lab.count("bundle app"), 2, "{:?}", lab.calls());
    assert_eq!(lab.count("fallback app"), 1, "{:?}", lab.calls());
    lab.assert_no_process_left(5);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_child_left_behind_by_a_finished_bundler_is_killed() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new();
    lab.worker("app");
    lab.mode("bundle", "app", "orphan");
    let started = Instant::now();
    lab.resolve(roomy(), "app", LONG).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    lab.assert_no_process_left(3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_version_probe_that_hangs_is_cut_and_not_remembered() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new();
    lab.worker("app");
    fs::write(lab.rec().join("hang-version"), "").unwrap();
    let result = lab
        .resolve(limits(Duration::from_millis(400), 1024), "app", LONG)
        .await;
    assert_eq!(code(&result), "DENO_BUNDLE_TIMEOUT");
    lab.assert_no_process_left(1);
    fs::remove_file(lab.rec().join("hang-version")).unwrap();
    lab.resolve(roomy(), "app", LONG).await.unwrap();
}

// ---- L1: memory

#[tokio::test(flavor = "multi_thread")]
async fn a_bundler_child_that_eats_memory_is_killed_and_edger_goes_on() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new();
    lab.worker("app");
    lab.worker("other");
    lab.mode("bundle", "app", "eat");
    // `ulimit` keeps the fake below 3 GB even if the limit under test fails.
    let err = lab
        .resolve(limits(Duration::from_secs(8), 150), "app", LONG)
        .await
        .unwrap_err();
    assert_eq!(err.code, "DENO_BUNDLE_MEMORY");
    for part in ["app", "150 MB", "EDGER_BUNDLE_MEMORY_MB", "single file"] {
        assert!(err.message.contains(part), "{part}: {}", err.message);
    }
    lab.assert_no_process_left(3);
    lab.resolve(limits(LONG, 150), "other", Duration::ZERO)
        .await
        .expect("a normal bundle fits in the same limit");
    let target = fs::read_to_string(lab.rec().join("gomemlimit")).unwrap();
    assert_eq!(target, "39321600", "esbuild is asked to stay in a quarter");
}

#[tokio::test(flavor = "multi_thread")]
async fn endless_output_is_bounded_in_this_process() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new();
    lab.worker("app");
    lab.mode("bundle", "app", "noise");
    let err = lab.resolve(roomy(), "app", LONG).await.unwrap_err();
    assert_eq!(err.code, "DENO_BUNDLE_FAILED");
    assert!(err.message.contains("error: last words"));
    assert!(err.message.len() < 100_000, "{}", err.message.len());
    assert_eq!(err.message.matches("bytes omitted").count(), 1);

    lab.heal("bundle", "app");
    lab.mode("info", "app", "flood");
    let result = lab.resolve(roomy(), "app", LONG).await;
    assert_eq!(code(&result), "DENO_BUNDLE_MEMORY");
    lab.assert_no_process_left(3);
}

// ---- lifetime

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_request_leaves_the_version_free_to_bundle_again() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new();
    lab.worker("app");
    lab.mode("bundle", "app", "hang");
    let request = tokio::spawn(resolve(
        lab.bundler(limits(Duration::from_secs(2), 1024)),
        lab.worker_path("app"),
        LONG,
    ));
    lab.until_hung("app").await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    lab.heal("bundle", "app");

    // The shared build goes on until its limit and fails; the version is not
    // stuck behind it.
    eventually("the abandoned build ends", || {
        lab.processes().iter().all(|(_, alive)| !alive)
    })
    .await;
    eventually_resolves(&lab, "app").await;
    lab.assert_no_process_left(5);
}

async fn eventually_resolves(lab: &Lab, app: &str) {
    // A request may still join the abandoned build and get its error once.
    let first = lab.resolve(roomy(), app, LONG).await;
    if first.is_err() {
        assert_eq!(code(&first), "DENO_BUNDLE_TIMEOUT");
        lab.edit(app);
        lab.resolve(roomy(), app, LONG).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_request_stops_the_bundle_nobody_else_can_use() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new();
    // A file where the cache directory goes: the uncached path.
    let worker = lab.worker("app");
    fs::write(worker.join(".edger-bundle-cache"), "").unwrap();
    lab.worker("other");
    lab.mode("bundle", "app", "hang");
    let request = tokio::spawn(resolve(lab.bundler(roomy()), worker, LONG));
    lab.until_hung("app").await;
    request.abort();
    lab.resolve(roomy(), "other", Duration::from_secs(10))
        .await
        .expect("the turn comes back long before the 30 s limit");
    lab.assert_no_process_left(3);
}

#[test]
fn a_runtime_that_goes_away_does_not_wait_for_the_bundler() {
    let _serial = SERIAL.blocking_lock();
    let lab = Lab::new();
    lab.worker("app");
    lab.mode("bundle", "app", "hang");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.spawn(resolve(lab.bundler(roomy()), lab.worker_path("app"), LONG));
    runtime.block_on(lab.until_hung("app"));
    let started = Instant::now();
    drop(runtime);
    assert!(started.elapsed() < Duration::from_secs(10));
    lab.assert_no_process_left(3);

    // Neither the turn nor the version stays taken.
    lab.heal("bundle", "app");
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(lab.resolve(roomy(), "app", Duration::ZERO))
        .unwrap();
}

/// `stop_bundling` is for good in a process, so this one runs in its own.
#[test]
fn shutdown_kills_the_running_bundle_and_refuses_the_ones_in_line() {
    const CHILD: &str = "EDGER_TEST_STOP_BUNDLING_CHILD";
    let _serial = SERIAL.blocking_lock();
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("shutdown_kills_the_running_bundle_and_refuses_the_ones_in_line")
            .env(CHILD, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
        return;
    }
    let lab = Lab::new();
    lab.worker("app");
    lab.worker("late");
    lab.mode("bundle", "app", "hang");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let running = runtime.spawn(resolve(lab.bundler(roomy()), lab.worker_path("app"), LONG));
    runtime.block_on(lab.until_hung("app"));
    let waiting = runtime.spawn(resolve(lab.bundler(roomy()), lab.worker_path("late"), LONG));

    let started = Instant::now();
    assert!(stop_bundling(Duration::from_secs(10)));
    lab.assert_no_process_left(3);
    for request in [running, waiting] {
        let result = runtime.block_on(request).unwrap();
        assert_eq!(code(&result), "DENO_BUNDLE_STOPPED");
    }
    let after = runtime.block_on(lab.resolve(roomy(), "late", LONG));
    assert_eq!(code(&after), "DENO_BUNDLE_STOPPED");
    assert_eq!(lab.count("info late"), 0);
    drop(runtime);
    assert!(started.elapsed() < Duration::from_secs(10));
}

// ---- the other ways into the bundler

#[tokio::test(flavor = "multi_thread")]
async fn the_uncached_path_waits_its_turn_and_has_the_same_limits() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new();
    let worker = lab.worker("app");
    fs::write(worker.join(".edger-bundle-cache"), "").unwrap();
    lab.worker("stuck");
    lab.mode("bundle", "stuck", "hang");
    let stuck = tokio::spawn(resolve(
        lab.bundler(limits(Duration::from_secs(2), 1024)),
        lab.worker_path("stuck"),
        LONG,
    ));
    lab.until_hung("stuck").await;
    let busy = lab
        .resolve(roomy(), "app", Duration::from_millis(100))
        .await;
    assert_eq!(code(&busy), "DENO_BUNDLE_BUSY");
    let _ = stuck.await.unwrap();

    lab.mode("bundle", "app", "hang");
    let cut = lab
        .resolve(limits(Duration::from_millis(500), 1024), "app", LONG)
        .await;
    assert_eq!(code(&cut), "DENO_BUNDLE_TIMEOUT");
    lab.assert_no_process_left(6);
    lab.heal("bundle", "app");
    let again = lab.resolve(roomy(), "app", LONG).await;
    assert_eq!(code(&again), "DENO_BUNDLE_TIMEOUT", "paused here too");
    lab.edit("app");
    let entry = lab.resolve(roomy(), "app", LONG).await.unwrap();
    assert!(entry.dir.is_some(), "the per-process bundle");
}

fn bridge_config(worker: &Path, timeout_ms: u64) -> WorkerConfig {
    let mut config = parse_worker_config(&WorkerManifest {
        name: "bridge".into(),
        ..WorkerManifest::default()
    });
    config.worker_dir = Some(worker.to_path_buf());
    config.timeout_ms = timeout_ms;
    config
}

fn request() -> SerializedRequest {
    SerializedRequest {
        method: "GET".into(),
        uri: "/".into(),
        headers: vec![],
        body: None,
        request_id: "req".into(),
        base_href: None,
    }
}

/// The bridge takes its executable from the environment, so it runs in a
/// process of its own with `EDGER_DENO_BIN` and the operator's variables.
#[test]
fn the_bridge_waits_its_turn_and_obeys_the_operator_limits() {
    const CHILD: &str = "EDGER_TEST_BRIDGE_LAB";
    let _serial = SERIAL.blocking_lock();
    let Some(root) = std::env::var_os(CHILD).map(PathBuf::from) else {
        let lab = Lab::new();
        lab.worker("app");
        lab.worker("late");
        lab.mode("bundle", "app", "hang");
        lab.mode("bundle", "late", "eat");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("the_bridge_waits_its_turn_and_obeys_the_operator_limits")
            .env(CHILD, lab.root.path())
            .env("EDGER_DENO_BIN", lab.deno())
            .env("EDGER_BUNDLE_TIMEOUT_MS", "5000")
            .env("EDGER_BUNDLE_MEMORY_MB", "150")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
        lab.assert_no_process_left(6);
        return;
    };
    let app = bridge_config(&root.join("workers/app"), 30_000);
    let late = root.join("workers/late");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let fetch = |config: WorkerConfig| async move {
            DenoIsolate::new(DenoFacade::default())
                .execute_fetch(request(), &config)
                .await
                .unwrap_err()
        };
        // The request goes away: its bundle is stopped and the turn is free.
        let cancelled = tokio::spawn(fetch(app.clone()));
        let marker = root.join("rec/hung-app");
        eventually("the bridge bundle hangs", || marker.exists()).await;
        let busy = fetch(bridge_config(&late, 100)).await;
        assert_eq!(busy.code, "DENO_BUNDLE_BUSY");
        cancelled.abort();
        let started = Instant::now();
        let memory = fetch(bridge_config(&late, 30_000)).await;
        assert_eq!(memory.code, "DENO_BUNDLE_MEMORY");
        assert!(started.elapsed() < Duration::from_millis(4500));
        let again = fetch(bridge_config(&late, 30_000)).await;
        assert_eq!(again.code, "DENO_BUNDLE_MEMORY");
        let calls = fs::read_to_string(root.join("rec/calls")).unwrap();
        assert_eq!(calls.matches("bundle late").count(), 1, "paused: {calls}");
        let timeout = fetch(app).await;
        assert_eq!(timeout.code, "DENO_BUNDLE_TIMEOUT");
        assert!(timeout.message.contains("5000 ms"), "{}", timeout.message);
    });
}

// ---- the real bundler

/// A bundle of about 20 MB fits in the default limits with the real `deno`,
/// and the same bundle is cut when the limit is below what it needs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the real deno (EDGER_DENO_BIN) and about 1.5 GB of memory"]
async fn a_real_20_mb_bundle_fits_in_the_default_limits() {
    let _serial = SERIAL.lock().await;
    let root = tempfile::tempdir().unwrap();
    let mut index = String::new();
    for module in 0..200 {
        let mut source = String::new();
        let mut item = 0;
        while source.len() < 100 * 1024 {
            source.push_str(&format!(
                "export function f{module}_{item}(input, options = {{}}) {{\n  const state = {{ id: {item}, tags: [\"a{item}\"], nested: {{ on: true }} }};\n  for (const [key, value] of Object.entries(input ?? {{}})) state[key] = typeof value === \"string\" ? value.trim() : options.fallback ?? null;\n  return async (request) => {{ try {{ return await request?.(state); }} catch (error) {{ return `failed ${{error.message}}`; }} }};\n}}\n"
            ));
            item += 1;
        }
        fs::write(root.path().join(format!("m{module}.js")), source).unwrap();
        index.push_str(&format!("export * from \"./m{module}.js\";\n"));
    }
    index.push_str("Deno.serve(() => new Response(\"ok\"));\n");
    fs::write(root.path().join("index.ts"), index).unwrap();
    fs::write(root.path().join("deno.json"), "{}\n").unwrap();

    let tight = DenoCliBundler::default().with_limits(limits(LONG, 200));
    let result = resolve(tight, root.path().to_path_buf(), LONG).await;
    assert_eq!(code(&result), "DENO_BUNDLE_MEMORY");
    fs::write(root.path().join("deno.json"), "{ }\n").unwrap();

    let started = Instant::now();
    let entry = resolve(DenoCliBundler::default(), root.path().to_path_buf(), LONG)
        .await
        .unwrap();
    let size = fs::metadata(&entry.bundle.path).unwrap().len();
    println!(
        "bundle of {size} bytes in {} ms",
        started.elapsed().as_millis()
    );
    assert!(size > 20_000_000, "{size}");
}
