//! EDG-122: an instance says that it leads without the app secrets when it
//! leads, not before.
//!
//! One test in this binary, on purpose: `tracing` caches for the whole process
//! whether a line is wanted, so a test without a subscriber next to this one
//! could turn off the lines that it reads.

use std::fs;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use edger_core::{Isolate, WorkerRef};
use edger_isolation::MockIsolate;
use edger_orchestrator::app_secrets::AppSecretVault;
use edger_orchestrator::handover::{BootRole, Handover, LoadedState};
use edger_orchestrator::leadership::{LeaderLock, LockAttempt};
use edger_orchestrator::{
    build_pipeline, load_manifests_at_boot, ControlAuth, OrchestratorState, ReservedHosts,
    ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use zeroize::Zeroizing;

struct Mock;

impl IsolateFactory for Mock {
    fn create_isolate(&self, _worker: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(MockIsolate::new())
    }
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(text);
        Ok(text.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn count(&self, text: &str) -> usize {
        let log = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        log.matches(text).count()
    }
}

/// As in `bin/edger.rs`: another instance leads at the boot. Then it leaves, and
/// neither the vault nor the routing policies can be read.
#[tokio::test(start_paused = true)]
async fn it_says_that_it_leads_only_when_it_does() {
    const LEADS: &str = "leading without them";
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let root = tempfile::tempdir().unwrap();
    let roots = [root.path().to_path_buf()];
    let lock = LeaderLock::for_worker_roots(&roots).unwrap();
    let LockAttempt::Held(leader) = lock.try_acquire().unwrap() else {
        panic!("nobody holds it");
    };
    let server = ServerState::new_unready();
    let role = BootRole::take(&roots, &server.leadership());
    assert!(role.is_standby());
    let database = root.path().join(".edger/app-secrets.db");
    let vault = AppSecretVault::open(database.clone(), Zeroizing::new([7; 32])).unwrap();
    server.set_app_secrets(Arc::new(vault));
    let index = load_manifests_at_boot(&[], None, &roots, ReservedHosts::default()).unwrap();
    let loaded = LoadedState::read(&index, &server).await;
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(Mock));
    server.mark_ready(pool.clone());
    let leadership = server.leadership();
    let state = OrchestratorState {
        server,
        pool,
        index,
        auth: ControlAuth::with_static_key("root"),
    };
    let app = build_pipeline(state.clone());
    let handover = Handover::start(role, loaded, state, app, None).await;

    rusqlite::Connection::open(&database)
        .unwrap()
        .execute_batch("ALTER TABLE app_secrets RENAME COLUMN nonce TO hidden")
        .unwrap();
    let policies = root.path().join(".edger-routing");
    fs::create_dir_all(&policies).unwrap();
    fs::write(policies.join("broken.json"), "{").unwrap();
    drop(leader);

    tokio::time::sleep(Duration::from_secs(200)).await;
    assert!(!leadership.is_leader());
    assert!(log.count("still on standby") > 0);
    assert_eq!(log.count(LEADS), 0);

    fs::remove_file(policies.join("broken.json")).unwrap();
    tokio::time::sleep(Duration::from_secs(40)).await;
    assert!(leadership.is_leader());
    assert_eq!(log.count(LEADS), 1);
    // EDG-147: a file put in place is used without another start.
    assert_eq!(log.count("restart this instance"), 0);
    assert_eq!(log.count("this instance uses it from then on"), 1);
    handover.step_down(Some(Duration::from_secs(1))).await;
}
