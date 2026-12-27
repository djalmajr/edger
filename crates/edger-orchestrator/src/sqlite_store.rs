//! The connection of a SQLite file that two instances write (EDG-156).
//!
//! SQLite waits for another connection only when it begins: a connection that
//! already reads, in a common transaction or with a `SELECT` still open, and
//! then writes while another one has a change in progress is refused at once
//! (`database is locked`), whatever the busy timeout, because the two could wait
//! for each other for ever. So an operation that writes takes the right to write
//! before it reads, with [`StoreGuard::write`]. A common `transaction()` is for
//! operations that only read.

use std::ops::{Deref, DerefMut};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use edger_core::CoreError;
use rusqlite::{Connection, Transaction, TransactionBehavior};

/// How long an operation waits to begin, from the moment it asks for the
/// connection. A change waits as much again, at most, for the readers of the
/// file when it commits: far below the 30 s that the console waits for an answer.
pub(crate) const WAIT: Duration = Duration::from_secs(5);

pub(crate) struct StoreConnection {
    conn: Mutex<Connection>,
    wait: Duration,
}

impl StoreConnection {
    pub(crate) fn new(conn: Connection) -> Self {
        Self {
            conn: Mutex::new(conn),
            wait: WAIT,
        }
    }

    /// The connection, for one operation. The time in the queue of this process
    /// counts: when another instance keeps the file, the operations that wait
    /// here end together, and not one after the other.
    pub(crate) fn lock(&self) -> Result<StoreGuard<'_>, CoreError> {
        let error = |reason: String| CoreError::new("STORE_ERROR", reason);
        let asked = Instant::now();
        let conn = self.conn.lock();
        let conn = conn.map_err(|_| error("sqlite connection lock poisoned".into()))?;
        let begin_by = asked + self.wait;
        wait_until(&conn, begin_by).map_err(|err| error(err.to_string()))?;
        Ok(StoreGuard {
            conn,
            commit_by: begin_by + self.wait,
        })
    }
}

/// With no time left there is still one attempt.
fn wait_until(conn: &Connection, end: Instant) -> rusqlite::Result<()> {
    conn.busy_timeout(end.saturating_duration_since(Instant::now()))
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
        wait_until(&self.tx, self.commit_by)?;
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
            conn: Mutex::new(conn),
            wait: SHORT,
        };
        (dir, store, other)
    }

    /// How long each of four changes that start together takes to be refused.
    fn four_refusals(store: &StoreConnection) -> Vec<Duration> {
        let change = || {
            let started = Instant::now();
            let mut conn = store.lock().unwrap();
            let done = conn.write().and_then(|tx| {
                tx.execute("INSERT INTO t VALUES (1)", [])?;
                tx.commit()
            });
            assert!(done.unwrap_err().to_string().contains("locked"));
            started.elapsed()
        };
        std::thread::scope(|scope| {
            let all: Vec<_> = (0..4).map(|_| scope.spawn(change)).collect();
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
        // What was refused is undone, and the file is free.
        other
            .execute_batch("COMMIT; BEGIN EXCLUSIVE; COMMIT")
            .unwrap();
        let count = other.query_row("SELECT count(*) FROM t", [], |row| row.get::<_, i64>(0));
        assert_eq!(count.unwrap(), 0);
    }
}
