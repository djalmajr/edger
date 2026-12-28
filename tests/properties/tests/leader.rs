//! Which instance may change the shared volume, under any sequence of instances
//! that start, leave and die, and of changes that take long.
//!
//! The instances share one process and one directory. The lock is the real one of
//! the file system, and so is what each instance reads again before it leads.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use edger_core::{Isolate, WorkerManifest, WorkerRef};
use edger_isolation::MockIsolate;
use edger_orchestrator::handover::{BootRole, Handover, LoadedState};
use edger_orchestrator::leadership::{ChangePermit, Leadership};
use edger_orchestrator::{
    build_pipeline, load_manifests_at_boot, ControlAuth, ManifestIndex, OrchestratorState,
    ReservedHosts, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use tear_pbt::prelude::*;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const INSTANCES: usize = 3;

#[derive(Clone, Copy, Debug)]
enum Action {
    /// One more instance, up to three at once.
    Start,
    /// The instance gets the shutdown signal, and waits for its changes for some
    /// seconds, or for as long as they take.
    Leave(usize, Option<u64>),
    /// The instance ends without any warning, with what it was doing.
    Die(usize),
    /// The instance is asked to install a version, by a client that waits for the
    /// answer or by one that has already left.
    Change(usize, bool),
    /// The oldest change writes its version and ends.
    End,
    /// Time passes, in seconds.
    Wait(u64),
}

fn action() -> Gen<Action> {
    use Action::*;
    // The oldest one, which leads most of the time, more often than the others.
    let instance = || gens::constant_from(vec![0, 0, 0, 1, 2]);
    let limit = gens::constant_from(vec![None, Some(1), Some(10)]);
    gens::frequency([
        (2, gens::constant(Start)),
        (
            2,
            gens::tuple((instance(), limit)).map(|(instance, limit)| Leave(instance, limit)),
        ),
        (1, instance().map(Die)),
        (
            4,
            gens::tuple((instance(), gens::bool())).map(|(id, waits)| Change(id, waits)),
        ),
        (4, gens::constant(End)),
        (3, gens::constant_from(vec![1, 1, 5, 40, 400]).map(Wait)),
    ])
}

struct Mock;

impl IsolateFactory for Mock {
    fn create_isolate(&self, _worker: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(MockIsolate::new())
    }
}

struct Instance {
    leadership: Leadership,
    index: ManifestIndex,
    handover: Arc<Handover>,
    /// The shutdown in progress, and whether it has a limit.
    leaving: Option<(JoinHandle<()>, bool)>,
}

impl Instance {
    /// In the order of `bin/edger.rs`.
    async fn start(root: &Path) -> Self {
        let roots = [root.to_path_buf()];
        let server = ServerState::new_unready();
        let role = BootRole::take(&roots, &server.leadership());
        let index = load_manifests_at_boot(&[], None, &roots, ReservedHosts::default()).unwrap();
        let loaded = LoadedState::read(&index, &server).await;
        let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(Mock));
        server.mark_ready(pool.clone());
        let leadership = server.leadership();
        let state = OrchestratorState {
            server,
            pool,
            index: index.clone(),
            auth: ControlAuth::with_static_key("root"),
        };
        let app = build_pipeline(state.clone());
        let handover = Handover::start(role, loaded, state, app, None).await;
        Self {
            leadership,
            index,
            handover: Arc::new(handover),
            leaving: None,
        }
    }

    fn versions(&self) -> BTreeSet<String> {
        let workers = self.index.worker_refs();
        workers.into_iter().map(|worker| worker.version).collect()
    }
}

/// A change that an instance accepted and did not end. To drop it ends it.
struct Change {
    instance: usize,
    work: Work,
}

enum Work {
    /// Its client waits, so an instance without a limit waits for it too.
    Attended {
        _end: oneshot::Sender<()>,
    },
    Unattended {
        _permit: ChangePermit,
    },
}

impl Work {
    fn new(permit: ChangePermit, client_waits: bool) -> Self {
        if !client_waits {
            return Self::Unattended { _permit: permit };
        }
        let (end, ended) = oneshot::channel();
        tokio::spawn(permit.cover(async { ended.await.ok() }));
        Self::Attended { _end: end }
    }
}

#[derive(Default)]
struct Lab {
    /// By the order of the start. `None` when it ended.
    instances: Vec<Option<Instance>>,
    changes: Vec<Change>,
    installed: BTreeSet<String>,
    /// An instance left while one of its changes went on. Its process would end
    /// now, and only that gives the lock back: here it never ends.
    lock_kept: bool,
}

impl Lab {
    /// The instances that did not end, which the actions name by position.
    fn alive(&self, position: usize) -> Option<usize> {
        let mut alive = (0..self.instances.len()).filter(|id| self.instances[*id].is_some());
        alive.nth(position)
    }

    fn check(&mut self) -> Result<(), String> {
        for id in 0..self.instances.len() {
            let leaving = self.instances[id]
                .as_ref()
                .and_then(|instance| instance.leaving.as_ref());
            let Some((_, limited)) = leaving.filter(|(task, _)| task.is_finished()) else {
                continue;
            };
            for change in self.changes.iter().filter(|change| change.instance == id) {
                if !limited && matches!(change.work, Work::Attended { .. }) {
                    return Err(format!(
                        "instance {id} left, and a client waits for its change"
                    ));
                }
                self.lock_kept = true;
            }
            self.instances[id] = None;
        }
        let leaders: Vec<_> = self
            .instances
            .iter()
            .enumerate()
            .filter_map(|(id, instance)| Some((id, instance.as_ref()?)))
            .filter(|(_, instance)| instance.leadership.is_leader())
            .collect();
        if leaders.len() > 1 {
            let ids: Vec<_> = leaders.iter().map(|(id, _)| id).collect();
            return Err(format!("instances {ids:?} lead at once"));
        }
        let Some((leader, instance)) = leaders.first() else {
            return Ok(());
        };
        if let Some(change) = self
            .changes
            .iter()
            .find(|change| change.instance != *leader)
        {
            let other = change.instance;
            return Err(format!(
                "instance {leader} leads during a change of {other}"
            ));
        }
        let versions = instance.versions();
        if versions != self.installed {
            let installed = &self.installed;
            return Err(format!(
                "instance {leader} leads with {versions:?}, not {installed:?}"
            ));
        }
        Ok(())
    }
}

/// The version is on disk and in the index of the instance that installed it.
fn install(root: &Path, index: &mut ManifestIndex, version: &str) {
    let directory = root.join(format!("site@{version}"));
    std::fs::create_dir(&directory).unwrap();
    let manifest =
        format!("name: site\nversion: {version}\nkind: static\nentrypoint: index.html\n");
    std::fs::write(directory.join("index.html"), version).unwrap();
    std::fs::write(directory.join("manifest.yaml"), manifest).unwrap();
    let manifest = WorkerManifest {
        name: "site".into(),
        version: Some(version.into()),
        ..Default::default()
    };
    index.insert(directory, manifest).unwrap();
}

async fn run(actions: &[Action]) -> Result<Vec<&'static str>, String> {
    let root = tempfile::tempdir().unwrap();
    let mut lab = Lab::default();
    let mut labels = Vec::new();
    // A leader and one that waits for it: alone, an instance has nobody to follow.
    for _ in 0..2 {
        lab.instances.push(Some(Instance::start(root.path()).await));
    }
    for action in actions {
        match *action {
            Action::Start => {
                if lab.alive(INSTANCES - 1).is_none() {
                    lab.instances.push(Some(Instance::start(root.path()).await));
                }
            }
            Action::Leave(position, limit) => {
                let Some(id) = lab.alive(position) else {
                    continue;
                };
                let instance = lab.instances[id].as_mut().unwrap();
                if instance.leaving.is_none() {
                    let handover = instance.handover.clone();
                    let limited = limit.is_some();
                    let limit = limit.map(Duration::from_secs);
                    let task = tokio::spawn(async move { handover.step_down(limit).await });
                    instance.leaving = Some((task, limited));
                }
            }
            Action::Die(position) => {
                let Some(id) = lab.alive(position) else {
                    continue;
                };
                let instance = lab.instances[id].take().unwrap();
                if let Some((leaving, _)) = instance.leaving {
                    leaving.abort();
                    let _ = leaving.await;
                }
                lab.changes.retain(|change| change.instance != id);
            }
            Action::Change(position, client_waits) => {
                let Some(id) = lab.alive(position) else {
                    continue;
                };
                let leadership = &lab.instances[id].as_ref().unwrap().leadership;
                let leads = leadership.is_leader();
                let permit = leadership.begin_change();
                if permit.is_ok() != leads {
                    return Err(format!(
                        "instance {id} leads: {leads}, accepts: {}",
                        permit.is_ok()
                    ));
                }
                if let Ok(permit) = permit {
                    lab.changes.push(Change {
                        instance: id,
                        work: Work::new(permit, client_waits),
                    });
                }
            }
            Action::End => {
                if !lab.changes.is_empty() {
                    let change = lab.changes.remove(0);
                    let version = format!("1.{}.0", lab.installed.len());
                    // An instance that gave up waiting ended with its changes.
                    if let Some(instance) = lab.instances[change.instance].as_mut() {
                        install(root.path(), &mut instance.index, &version);
                        lab.installed.insert(version);
                        labels.push("a version installed");
                    }
                }
            }
            Action::Wait(seconds) => tokio::time::sleep(Duration::from_secs(seconds)).await,
        }
        // What the action woke runs before anybody looks at it.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        lab.check()?;
    }

    // The changes end, and time passes: one of the instances that stay leads.
    lab.changes.clear();
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_secs(20)).await;
        lab.check()?;
    }
    let alive: Vec<_> = lab.instances.iter().flatten().collect();
    let leads = alive.iter().any(|instance| instance.leadership.is_leader());
    if leads == (lab.lock_kept || alive.is_empty()) {
        let kept = lab.lock_kept;
        return Err(format!(
            "{} instances, one leads: {leads}, lock kept: {kept}",
            alive.len()
        ));
    }
    labels.push(if lab.lock_kept {
        "the lock stayed with an instance that gave up waiting"
    } else if leads && lab.instances.len() > alive.len() {
        "another instance took over"
    } else {
        "no takeover"
    });
    Ok(labels)
}

/// Never two leaders, never a leader during a change of another instance, and
/// who leads has every version that was installed. When all is quiet one leads.
#[tear_pbt::test(runs = 100)]
fn one_instance_at_a_time_changes_the_volume_and_it_knows_all_of_it() {
    property(gens::vec(action(), 1..=16), |cx, actions| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        match runtime.block_on(run(&actions)) {
            Ok(labels) => labels.iter().for_each(|label| cx.collect(label)),
            Err(wrong) => panic!("{wrong}"),
        }
    })
    // Longer than any limit of the server for a change that nobody waits for.
    .example(vec![
        Action::Change(0, true),
        Action::Leave(0, None),
        Action::Wait(400),
    ])
    .cover("a version installed", 2.0)
    .cover("another instance took over", 2.0)
    // Each case starts real instances: the number of cases is the limit, and not
    // the time that they take on a busy machine.
    .total_generation_timeout_ms(None)
    .check();
}
