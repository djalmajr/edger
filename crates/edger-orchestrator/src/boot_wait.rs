//! (EDG-160) What the start does while another instance keeps one of the SQLite
//! files of this one: it waits, for a time that all of them share.
//!
//! The wait is the busy handler of SQLite, so it holds for every statement of an
//! opening, and none of them begins again. It tries often: another instance that
//! writes without a pause leaves the file free only for moments.

use std::cell::RefCell;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rusqlite::Connection;

const TRY_AGAIN: Duration = Duration::from_millis(5);

/// The wait of one start. The clones share its time.
#[derive(Clone)]
pub struct BootWait(Arc<Mutex<Spent>>);

struct Spent {
    limit: Duration,
    waited: Duration,
    /// The last store that the log named.
    told: Option<&'static str>,
    over: bool,
}

thread_local! {
    static WAITING: RefCell<Option<(BootWait, &'static str)>> = const { RefCell::new(None) };
}

impl BootWait {
    pub fn new(limit: Duration) -> Self {
        Self(Arc::new(Mutex::new(Spent {
            limit,
            waited: Duration::ZERO,
            told: None,
            over: false,
        })))
    }

    /// Run `work`, which opens `store`, in this thread.
    pub fn on<T>(&self, store: &'static str, work: impl FnOnce() -> T) -> T {
        struct Leave;
        impl Drop for Leave {
            fn drop(&mut self) {
                WAITING.set(None);
            }
        }
        WAITING.set(Some((self.clone(), store)));
        let _leave = Leave;
        work()
    }

    /// What the start spent waiting so far, and has less for the apps.
    pub fn waited(&self) -> Duration {
        self.spent(|spent| spent.waited)
    }

    /// Whether an opening failed because the time ended.
    pub fn is_over(&self) -> bool {
        self.spent(|spent| spent.over)
    }

    fn spent<T>(&self, work: impl FnOnce(&mut Spent) -> T) -> T {
        work(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn again(&self, store: &'static str) -> bool {
        let limit = self.spent(|spent| {
            spent.over |= spent.waited >= spent.limit;
            if spent.over || spent.told == Some(store) {
                return None;
            }
            spent.told = Some(store);
            Some(spent.limit.saturating_sub(spent.waited))
        });
        if let Some(limit) = limit {
            tracing::warn!(
                store,
                limit_ms = limit.as_millis() as u64,
                "another instance is using this database; the start waits for it"
            );
        }
        if self.is_over() {
            return false;
        }
        let asleep = Instant::now();
        std::thread::sleep(TRY_AGAIN);
        self.spent(|spent| spent.waited += asleep.elapsed());
        true
    }
}

fn wait_again(_tries: i32) -> bool {
    WAITING.with_borrow(|waiting| {
        waiting
            .as_ref()
            .is_some_and(|(wait, store)| wait.again(store))
    })
}

fn starting() -> bool {
    WAITING.with_borrow(Option::is_some)
}

/// How long `conn` waits for the other connections of its file: `usual`, or, in
/// an opening of the start, what is left of its time. Whoever keeps `conn` sets
/// the usual time again afterwards.
pub(crate) fn set_wait(conn: &mut Connection, usual: Duration) -> rusqlite::Result<()> {
    if starting() {
        conn.busy_handler(Some(wait_again))
    } else {
        conn.busy_timeout(usual)
    }
}

/// The same for the commit, on a connection that began with [`set_wait`].
pub(crate) fn set_commit_wait(conn: &Connection, usual: Duration) -> rusqlite::Result<()> {
    if starting() {
        return Ok(());
    }
    conn.busy_timeout(usual)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file that another connection keeps, and one that asks for it.
    fn kept() -> (tempfile::TempDir, Connection, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.db");
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN EXCLUSIVE").unwrap();
        (dir, other, Connection::open(&path).unwrap())
    }

    fn ask(conn: &mut Connection) -> rusqlite::Result<()> {
        set_wait(conn, Duration::ZERO)?;
        conn.execute_batch("BEGIN IMMEDIATE; COMMIT")
    }

    #[test]
    fn the_time_is_of_all_the_openings_together() {
        let (_dir, _other, mut conn) = kept();
        let wait = BootWait::new(Duration::from_millis(600));
        let started = Instant::now();
        wait.on("one", || ask(&mut conn)).unwrap_err();
        assert!(started.elapsed() >= Duration::from_millis(600));
        assert!(wait.is_over());
        let again = Instant::now();
        wait.on("two", || ask(&mut conn)).unwrap_err();
        assert!(again.elapsed() < Duration::from_millis(300));
    }

    #[test]
    fn it_goes_on_as_soon_as_the_file_is_free() {
        let (_dir, other, mut conn) = kept();
        let wait = BootWait::new(Duration::from_secs(20));
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                other.execute_batch("COMMIT").unwrap();
            });
            wait.on("one", || ask(&mut conn)).unwrap();
        });
        assert!(!wait.is_over());
        let waited = wait.waited();
        assert!(waited > Duration::from_millis(100) && waited < Duration::from_secs(10));
    }

    #[test]
    fn outside_the_start_the_usual_time_holds() {
        let (_dir, _other, mut conn) = kept();
        let wait = BootWait::new(Duration::from_secs(20));
        wait.on("one", || ());
        let started = Instant::now();
        ask(&mut conn).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(wait.waited(), Duration::ZERO);
    }
}
