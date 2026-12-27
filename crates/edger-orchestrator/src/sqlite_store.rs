//! The connection of a SQLite file that two instances write (EDG-156).
//!
//! SQLite waits for another connection only when it begins: a connection that
//! already reads, in a common transaction or with a `SELECT` still open, and
//! then writes while another one has a change in progress is refused at once
//! (`database is locked`), whatever the busy timeout, because the two could wait
//! for each other for ever. So an operation that writes takes the right to write
//! before it reads, with [`StoreGuard::write`]. A common `transaction()` is for
//! operations that only read.

use std::cell::Cell;
use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use edger_core::CoreError;
use rusqlite::{Connection, Transaction, TransactionBehavior};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::boot_wait::{set_commit_wait, set_wait};

/// How long an operation waits to begin, from the moment it asks for the
/// connection. A change waits as much again, at most, for the readers of the
/// file when it commits: far below the 30 s that the console waits for an answer.
/// All the operations of one request share these two limits ([`one_request`]).
pub(crate) const WAIT: Duration = Duration::from_secs(5);
/// How long an answer waits for a write that it does not depend on.
const ASIDE: Duration = Duration::from_millis(100);
/// Between two tries of a thread that waits for a connection.
const TRY_AGAIN: Duration = Duration::from_millis(2);

/// Two connections of one file: a change that waits for another instance does
/// not hold the reads.
///
/// Asynchronous code never calls [`Self::write`] nor [`Self::read`], which block
/// the thread, and with it the visits to every app. It takes a turn first, which
/// is an asynchronous wait, and works in a thread of its own ([`Turn::run`]).
/// There is one turn to write and one to read, so a store never has more than
/// two of the threads that the whole EdgeR shares for blocking work.
pub(crate) struct StoreConnection {
    writer: Side,
    /// `None` in memory, where a second connection would be another database.
    reader: Option<Side>,
    wait: Duration,
}

struct Side {
    conn: Mutex<Connection>,
    turn: Queue,
}

/// One turn at a time, in the order of arrival, without a thread for who waits.
pub(crate) struct Queue(Arc<Semaphore>);

impl Queue {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Semaphore::new(1)))
    }

    pub(crate) async fn next(&self, wait: Duration) -> Result<Turn, CoreError> {
        let spent = Spent::new();
        let limits = Limits::after(spent.before(), wait);
        let permit = Arc::clone(&self.0).acquire_owned();
        // It looks for a free turn before it looks at the time.
        let permit = tokio::time::timeout_at(limits.begin_by.into(), permit).await;
        Ok(Turn {
            permit: permit.map_err(|_| locked())?.map_err(store_error)?,
            limits,
            _spent: Some(spent),
        })
    }
}

impl Side {
    fn new(conn: Connection) -> Self {
        Self {
            conn: Mutex::new(conn),
            turn: Queue::new(),
        }
    }
}

/// Until when the operation of a turn begins, and until when it commits.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    begin_by: Instant,
    commit_by: Instant,
}

impl Limits {
    fn after(waited: Duration, wait: Duration) -> Self {
        let now = Instant::now();
        Self {
            begin_by: now + wait.saturating_sub(waited),
            commit_by: now + (wait * 2).saturating_sub(waited),
        }
    }

    /// The ones of the turn that runs in this thread, if one does.
    pub(crate) fn of_this_turn() -> Option<Self> {
        LIMITS.get()
    }

    pub(crate) fn to_begin(self, conn: &mut Connection) -> rusqlite::Result<()> {
        set_wait(conn, left(self.begin_by))
    }

    pub(crate) fn to_commit(self, conn: &Connection) -> rusqlite::Result<()> {
        set_commit_wait(conn, left(self.commit_by))
    }

    /// The time in the queue counts: when another instance keeps the file, the
    /// operations that wait here end together, and not one after the other.
    pub(crate) fn lock<T>(self, conn: &Mutex<T>) -> Result<MutexGuard<'_, T>, CoreError> {
        loop {
            match conn.try_lock() {
                Ok(conn) => return Ok(conn),
                Err(TryLockError::Poisoned(_)) => {
                    return Err(store_error("sqlite connection lock poisoned"))
                }
                Err(TryLockError::WouldBlock) if Instant::now() >= self.begin_by => {
                    return Err(locked())
                }
                Err(TryLockError::WouldBlock) => std::thread::sleep(TRY_AGAIN),
            }
        }
    }
}

thread_local! {
    /// The limits of the turn that runs in this thread.
    static LIMITS: Cell<Option<Limits>> = const { Cell::new(None) };
}

tokio::task_local! {
    /// How long the operations of this request took so far.
    static WAITED: Arc<Mutex<Duration>>;
}

/// Run `request` with one wait for all of its operations.
pub(crate) async fn one_request<F: Future>(request: F) -> F::Output {
    WAITED.scope(Arc::default(), request).await
}

/// `work` goes on in another task as a part of the same request.
pub(crate) fn same_request<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let waited = WAITED.try_with(Arc::clone).ok();
    async move {
        match waited {
            Some(waited) => WAITED.scope(waited, work).await,
            None => work.await,
        }
    }
}

fn store_error(reason: impl std::fmt::Display) -> CoreError {
    CoreError::new("STORE_ERROR", reason.to_string())
}

/// What SQLite says when its own wait ends.
fn locked() -> CoreError {
    store_error("database is locked")
}

impl StoreConnection {
    pub(crate) fn in_memory(conn: Connection) -> Self {
        Self {
            writer: Side::new(conn),
            reader: None,
            wait: WAIT,
        }
    }

    /// `writer`, and a second connection of its file.
    pub(crate) fn with_reader(writer: Connection, path: &Path) -> rusqlite::Result<Self> {
        // Not opened as read-only: such a connection cannot undo what an instance
        // left when it died in the middle of a commit.
        let reader = Connection::open(path)?;
        reader.busy_timeout(WAIT)?;
        reader.pragma_update(None, "query_only", true)?;
        Ok(Self {
            writer: Side::new(writer),
            reader: Some(Side::new(reader)),
            wait: WAIT,
        })
    }

    fn reader(&self) -> &Side {
        self.reader.as_ref().unwrap_or(&self.writer)
    }

    /// The connection that writes, for one operation. It blocks the thread.
    pub(crate) fn write(&self) -> Result<StoreGuard<'_>, CoreError> {
        self.guard(&self.writer)
    }

    /// The one that only reads. It sees every commit made before this call.
    pub(crate) fn read(&self) -> Result<StoreGuard<'_>, CoreError> {
        self.guard(self.reader())
    }

    fn guard<'a>(&self, side: &'a Side) -> Result<StoreGuard<'a>, CoreError> {
        let limits =
            Limits::of_this_turn().unwrap_or_else(|| Limits::after(Duration::ZERO, self.wait));
        let mut conn = limits.lock(&side.conn)?;
        limits.to_begin(&mut conn).map_err(store_error)?;
        Ok(StoreGuard {
            conn,
            commit_by: limits.commit_by,
        })
    }

    pub(crate) async fn write_turn(&self) -> Result<Turn, CoreError> {
        self.writer.turn.next(self.wait).await
    }

    pub(crate) async fn read_turn(&self) -> Result<Turn, CoreError> {
        self.reader().turn.next(self.wait).await
    }

    /// The turn to write when nobody has it, for a write that may as well not
    /// happen.
    pub(crate) fn free_write_turn(&self) -> Option<Turn> {
        Some(Turn {
            permit: Arc::clone(&self.writer.turn.0).try_acquire_owned().ok()?,
            limits: Limits::after(Duration::ZERO, self.wait),
            _spent: None,
        })
    }
}

/// Adds to the time of the request, however the operation ends.
struct Spent {
    asked: Instant,
    request: Option<Arc<Mutex<Duration>>>,
}

impl Spent {
    fn new() -> Self {
        Self {
            asked: Instant::now(),
            request: WAITED.try_with(Arc::clone).ok(),
        }
    }

    fn before(&self) -> Duration {
        self.request.as_ref().map_or(Duration::ZERO, |all| {
            *all.lock().unwrap_or_else(PoisonError::into_inner)
        })
    }
}

impl Drop for Spent {
    fn drop(&mut self) {
        if let Some(all) = &self.request {
            *all.lock().unwrap_or_else(PoisonError::into_inner) += self.asked.elapsed();
        }
    }
}

/// The right to use one of the connections, for one operation.
pub(crate) struct Turn {
    permit: OwnedSemaphorePermit,
    limits: Limits,
    _spent: Option<Spent>,
}

impl Turn {
    /// Run `work` away from the threads of the runtime. Once it started it goes
    /// on to its end, with the turn, even when nobody waits for it any more.
    pub(crate) async fn run<T: Send + 'static>(
        self,
        work: impl FnOnce() -> Result<T, CoreError> + Send + 'static,
    ) -> Result<T, CoreError> {
        struct Forget;
        impl Drop for Forget {
            fn drop(&mut self) {
                LIMITS.set(None);
            }
        }
        let Self {
            permit,
            limits,
            _spent,
        } = self;
        let change = crate::leadership::current_change();
        let done = tokio::task::spawn_blocking(move || {
            let _held = (permit, change);
            LIMITS.set(Some(limits));
            let _forget = Forget;
            work()
        });
        done.await
            .unwrap_or_else(|err| Err(store_error(format!("store task failed: {err}"))))
    }

    /// The same for a write that the answer does not depend on: it is waited for
    /// only while it is quick.
    pub(crate) async fn run_aside(
        self,
        work: impl FnOnce() -> Result<(), CoreError> + Send + 'static,
    ) {
        let done = tokio::spawn(async move {
            if let Err(err) = self.run(work).await {
                tracing::warn!(code = %err.code, "a write of the console store was skipped: {}", err.message);
            }
        });
        let _ = tokio::time::timeout(ASIDE, done).await;
    }
}

/// With no time left there is still one attempt.
fn left(end: Instant) -> Duration {
    end.saturating_duration_since(Instant::now())
}

pub(crate) struct StoreGuard<'a> {
    conn: MutexGuard<'a, Connection>,
    commit_by: Instant,
}

impl StoreGuard<'_> {
    /// A transaction that has the right to write from its start.
    pub(crate) fn write(&mut self) -> rusqlite::Result<WriteTransaction<'_>> {
        let commit_by = self.commit_by;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Ok(WriteTransaction { tx, commit_by })
    }
}

impl Deref for StoreGuard<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.conn
    }
}

impl DerefMut for StoreGuard<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }
}

/// Undone when it is dropped without a commit.
pub(crate) struct WriteTransaction<'a> {
    tx: Transaction<'a>,
    commit_by: Instant,
}

impl WriteTransaction<'_> {
    pub(crate) fn commit(self) -> rusqlite::Result<()> {
        set_commit_wait(&self.tx, left(self.commit_by))?;
        self.tx.commit()
    }

    pub(crate) fn rollback(self) -> rusqlite::Result<()> {
        self.tx.rollback()
    }
}

impl Deref for WriteTransaction<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.tx
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::path::Path;
    use std::time::{Duration, Instant};

    use rusqlite::Connection;

    /// Much less than an operation waits, and much more than one takes.
    const HELD: Duration = Duration::from_millis(400);

    /// `work`, started while another connection has a change that it commits
    /// only [`HELD`] later.
    pub(crate) fn while_another_writes<T: std::fmt::Debug>(
        path: &Path,
        work: impl FnOnce() -> T,
    ) -> T {
        while_another_has(
            path,
            "CREATE TABLE IF NOT EXISTS other (v); BEGIN IMMEDIATE; INSERT INTO other VALUES (1)",
            work,
        )
    }

    /// `work`, started while another connection reads `table`.
    pub(crate) fn while_another_reads<T: std::fmt::Debug>(
        path: &Path,
        table: &str,
        work: impl FnOnce() -> T,
    ) -> T {
        while_another_has(path, &format!("BEGIN; SELECT * FROM {table}"), work)
    }

    fn while_another_has<T: std::fmt::Debug>(
        path: &Path,
        start: &str,
        work: impl FnOnce() -> T,
    ) -> T {
        let other = Connection::open(path).unwrap();
        other.execute_batch(start).unwrap();
        let started = Instant::now();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(HELD);
            other.execute_batch("COMMIT").unwrap();
        });
        let done = work();
        // Otherwise the two never met, and the test proves nothing.
        let waited = started.elapsed() >= HELD - Duration::from_millis(50);
        holder.join().unwrap();
        assert!(
            waited,
            "it ended while the other one still had the file: {done:?}"
        );
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHORT: Duration = Duration::from_millis(400);

    fn store() -> (tempfile::TempDir, StoreConnection, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let open = || Connection::open(dir.path().join("store.db")).unwrap();
        let (conn, other) = (open(), open());
        other.execute_batch("CREATE TABLE t (v)").unwrap();
        let store = StoreConnection {
            writer: Side::new(conn),
            reader: None,
            wait: SHORT,
        };
        (dir, store, other)
    }

    /// How long a change takes to be refused: in the queue, at its start or at
    /// its commit.
    fn refusal(store: &StoreConnection) -> Duration {
        let started = Instant::now();
        let done = store.write().and_then(|mut conn| {
            let tx = conn.write().map_err(store_error)?;
            let done = tx.execute("INSERT INTO t VALUES (1)", []);
            done.and_then(|_| tx.commit()).map_err(store_error)
        });
        assert!(done.unwrap_err().message.contains("locked"));
        started.elapsed()
    }

    /// The same for each of four changes that start together.
    fn four_refusals(store: &StoreConnection) -> Vec<Duration> {
        std::thread::scope(|scope| {
            let all: Vec<_> = (0..4).map(|_| scope.spawn(|| refusal(store))).collect();
            all.into_iter().map(|one| one.join().unwrap()).collect()
        })
    }

    #[test]
    fn who_waits_for_a_writer_in_the_queue_does_not_wait_again() {
        let (_dir, store, other) = store();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        for took in four_refusals(&store) {
            assert!(took >= SHORT * 8 / 10, "{took:?}");
            assert!(took < SHORT * 2, "{took:?}");
        }
    }

    #[test]
    fn a_reader_that_does_not_end_holds_a_change_for_a_limited_time() {
        let (_dir, store, other) = store();
        other.execute_batch("BEGIN; SELECT * FROM t").unwrap();
        for took in four_refusals(&store) {
            assert!(took >= SHORT * 8 / 10, "{took:?}");
            assert!(took < SHORT * 3, "{took:?}");
        }
        // The one that reaches its commit at once has both waits.
        let alone = refusal(&store);
        assert!(alone >= SHORT * 16 / 10, "{alone:?}");
        assert!(alone < SHORT * 3, "{alone:?}");
        // What was refused is undone, and the file is free.
        other
            .execute_batch("COMMIT; BEGIN EXCLUSIVE; COMMIT")
            .unwrap();
        let count = other.query_row("SELECT count(*) FROM t", [], |row| row.get::<_, i64>(0));
        assert_eq!(count.unwrap(), 0);
    }

    /// A store with a second connection, and another instance that writes.
    fn busy_store() -> (tempfile::TempDir, Arc<StoreConnection>, Connection) {
        let (dir, _, other) = store();
        let path = dir.path().join("store.db");
        let mut store =
            StoreConnection::with_reader(Connection::open(&path).unwrap(), &path).unwrap();
        store.wait = SHORT;
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        (dir, Arc::new(store), other)
    }

    async fn insert(store: &Arc<StoreConnection>) -> Result<(), CoreError> {
        let of = Arc::clone(store);
        let turn = store.write_turn().await?;
        turn.run(move || {
            let conn = of.write()?;
            let done = conn.execute("INSERT INTO t VALUES (1)", []);
            done.map(drop).map_err(store_error)
        })
        .await
    }

    async fn count(store: &Arc<StoreConnection>) -> Result<i64, CoreError> {
        let of = Arc::clone(store);
        let turn = store.read_turn().await?;
        turn.run(move || {
            let conn = of.read()?;
            conn.query_row("SELECT count(*) FROM t", [], |row| row.get(0))
                .map_err(store_error)
        })
        .await
    }

    /// The runtime of the test has one thread: a wait in it would stop the timer,
    /// as it stops the visits.
    #[tokio::test]
    async fn a_write_waits_away_from_the_runtime_and_a_read_does_not_wait() {
        let (_dir, store, other) = busy_store();
        let started = Instant::now();
        let write = insert(&store);
        let mut write = std::pin::pin!(write);
        let mut reads = 0;
        loop {
            tokio::select! {
                biased;
                done = &mut write => {
                    assert_eq!(done.unwrap_err().code, "STORE_ERROR");
                    break;
                }
                () = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
            let asked = Instant::now();
            assert_eq!(count(&store).await.unwrap(), 0);
            assert!(asked.elapsed() < SHORT / 2, "{:?}", asked.elapsed());
            reads += 1;
        }
        assert!(started.elapsed() >= SHORT * 8 / 10);
        assert!(reads >= 4, "{reads}");
        other.execute_batch("COMMIT").unwrap();
        insert(&store).await.unwrap();
        assert_eq!(count(&store).await.unwrap(), 1);
    }

    /// While the other one commits, not even a read begins.
    #[tokio::test]
    async fn a_read_waits_away_from_the_runtime() {
        let (_dir, store, other) = busy_store();
        other.execute_batch("COMMIT; BEGIN EXCLUSIVE").unwrap();
        let read = count(&store);
        let mut read = std::pin::pin!(read);
        let short = tokio::time::timeout(SHORT / 4, &mut read);
        let asked = Instant::now();
        assert!(short.await.is_err());
        assert!(asked.elapsed() < SHORT / 2, "{:?}", asked.elapsed());
        other.execute_batch("COMMIT").unwrap();
        assert_eq!(read.await.unwrap(), 0);
    }

    /// The bundler, the vault and the check of the links use the same threads.
    #[test]
    fn who_waits_for_the_turn_has_no_thread() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(3)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (_dir, store, _other) = busy_store();
            let all: Vec<_> = (0..20)
                .map(|_| {
                    let store = Arc::clone(&store);
                    tokio::spawn(async move { insert(&store).await })
                })
                .collect();
            tokio::time::sleep(SHORT / 8).await;
            let asked = Instant::now();
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            assert!(asked.elapsed() < SHORT / 4, "{:?}", asked.elapsed());
            for one in all {
                assert_eq!(one.await.unwrap().unwrap_err().code, "STORE_ERROR");
            }
            assert!(asked.elapsed() < SHORT * 2, "{:?}", asked.elapsed());
        });
    }

    /// Clients that come and go do not add up in those threads.
    #[test]
    fn who_left_during_the_wait_leaves_one_thread_at_most() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(3)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (_dir, store, _other) = busy_store();
            for _ in 0..10 {
                let gone = tokio::time::timeout(SHORT / 80, insert(&store)).await;
                assert!(gone.is_err());
            }
            let asked = Instant::now();
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            assert!(asked.elapsed() < SHORT / 4, "{:?}", asked.elapsed());
        });
    }

    #[tokio::test]
    async fn the_wait_for_the_turn_ends_with_the_time_of_the_operation() {
        let (_dir, store, other) = busy_store();
        other.execute_batch("COMMIT").unwrap();
        let turn = store.write_turn().await.unwrap();
        let asked = Instant::now();
        let refused = insert(&store).await.unwrap_err();
        assert_eq!(refused.code, "STORE_ERROR");
        assert_eq!(refused.message, "database is locked");
        let took = asked.elapsed();
        assert!(took >= SHORT * 8 / 10 && took < SHORT * 2, "{took:?}");
        // The turn to read is another one.
        assert_eq!(count(&store).await.unwrap(), 0);
        drop(turn);
        insert(&store).await.unwrap();
    }

    /// With the time over, a free file is still used, and a busy one refuses at
    /// once instead of waiting again.
    #[tokio::test]
    async fn the_operations_of_one_request_share_its_time() {
        let (_dir, store, other) = busy_store();
        one_request(async {
            insert(&store).await.unwrap_err();
            let asked = Instant::now();
            insert(&store).await.unwrap_err();
            assert!(asked.elapsed() < SHORT / 2, "{:?}", asked.elapsed());
            other.execute_batch("COMMIT").unwrap();
            insert(&store).await.unwrap();
        })
        .await;
        assert_eq!(count(&store).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_write_that_started_ends_without_who_asked() {
        let (_dir, store, other) = busy_store();
        let gone = tokio::time::timeout(SHORT / 4, insert(&store)).await;
        assert!(gone.is_err());
        // Another one left while it was still in the queue: it never starts.
        let gone = tokio::time::timeout(SHORT / 8, insert(&store)).await;
        assert!(gone.is_err());
        other.execute_batch("COMMIT").unwrap();
        // The turn comes only after the first one ended.
        insert(&store).await.unwrap();
        assert_eq!(count(&store).await.unwrap(), 2);
    }

    /// A read right after a change of the other connection already sees it.
    #[tokio::test]
    async fn a_read_sees_every_change_made_before_it() {
        let (_dir, store, other) = busy_store();
        other.execute_batch("COMMIT").unwrap();
        for changes in 1..=50 {
            insert(&store).await.unwrap();
            assert_eq!(count(&store).await.unwrap(), changes);
        }
    }
}
