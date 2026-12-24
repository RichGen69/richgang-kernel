//! FIX for issue 5: the pasted `MemoryReclaimer` called
//! `self.db.lock().unwrap()`, panicking on a poisoned mutex. Every lock
//! here returns a `rusqlite::Error` instead.
//!
//! A test-only insertion helper is provided so tests do not need to reach
//! into the locked connection themselves.

use rusqlite::{params, Connection};
use std::sync::Arc;
use std::time::Duration;

pub struct MemoryReclaimer {
    db: Arc<std::sync::Mutex<Connection>>,
    default_ttl: Duration,
}

#[derive(Debug, Default)]
pub struct ReclaimReport {
    pub rows_deleted: usize,
    pub rows_scanned: usize,
}

fn poisoned() -> rusqlite::Error {
    // rusqlite has no dedicated poisoned-mutex variant; InvalidQuery is
    // used as a non-panicking error carrier, documented here so the
    // mapping is explicit rather than hidden.
    rusqlite::Error::InvalidQuery
}

impl MemoryReclaimer {
    pub fn new(db_path: &str, default_ttl: Duration) -> rusqlite::Result<Self> {
        let conn = Connection::open(db_path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS memory (
                id INTEGER PRIMARY KEY,
                payload BLOB,
                last_touched INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_last_touched ON memory(last_touched);",
        )?;
        Ok(Self {
            db: Arc::new(std::sync::Mutex::new(conn)),
            default_ttl,
        })
    }

    /// Insert a row. Used by callers and by tests; returns an error on a
    /// poisoned mutex instead of panicking.
    pub fn insert(&self, payload: &[u8], last_touched: u64) -> rusqlite::Result<()> {
        // SQLite INTEGER is i64; reject out-of-range timestamps explicitly
        // instead of depending on driver conversion behaviour.
        if last_touched > i64::MAX as u64 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let conn = self.db.lock().map_err(|_| poisoned())?;
        conn.execute(
            "INSERT INTO memory (payload, last_touched) VALUES (?1, ?2)",
            params![payload, last_touched],
        )?;
        Ok(())
    }

    /// Deletes rows older than `default_ttl`. This is the actual reclamation.
    pub fn sweep(&self) -> rusqlite::Result<ReclaimReport> {
        let conn = self.db.lock().map_err(|_| poisoned())?;
        let cutoff = u64::try_from(chrono::Utc::now().timestamp())
            .unwrap_or(0)
            .saturating_sub(self.default_ttl.as_secs());

        let scanned: usize = conn.query_row(
            "SELECT COUNT(*) FROM memory WHERE last_touched < ?1",
            params![cutoff],
            |r| r.get(0),
        )?;
        let deleted = conn.execute(
            "DELETE FROM memory WHERE last_touched < ?1",
            params![cutoff],
        )?;
        Ok(ReclaimReport {
            rows_deleted: deleted,
            rows_scanned: scanned,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweeps_expired_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mem.db");
        let rec = MemoryReclaimer::new(path.to_str().unwrap(), Duration::from_secs(1)).unwrap();
        rec.insert(b"x", 0).unwrap();
        let r = rec.sweep().unwrap();
        assert_eq!(r.rows_deleted, 1);
        assert_eq!(r.rows_scanned, 1);
    }

    #[test]
    fn keeps_fresh_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mem.db");
        let rec = MemoryReclaimer::new(path.to_str().unwrap(), Duration::from_secs(3600)).unwrap();
        let now = chrono::Utc::now().timestamp() as u64;
        rec.insert(b"fresh", now).unwrap();
        let r = rec.sweep().unwrap();
        assert_eq!(r.rows_deleted, 0);
        assert_eq!(r.rows_scanned, 0);
    }

    #[test]
    fn insert_rejects_timestamp_beyond_sqlite_i64() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mem.db");
        let rec = MemoryReclaimer::new(path.to_str().unwrap(), Duration::from_secs(1)).unwrap();
        assert!(rec.insert(b"x", u64::MAX).is_err());
        assert!(rec.insert(b"x", i64::MAX as u64).is_ok());
        // Far-future row is kept, not swept.
        assert_eq!(rec.sweep().unwrap().rows_deleted, 0);
    }

    #[test]
    fn sweep_handles_many_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mem.db");
        let rec = MemoryReclaimer::new(path.to_str().unwrap(), Duration::from_secs(1)).unwrap();
        for _ in 0..1000 {
            rec.insert(b"old", 0).unwrap();
        }
        let r = rec.sweep().unwrap();
        assert_eq!(r.rows_deleted, 1000);
        assert_eq!(rec.sweep().unwrap().rows_deleted, 0);
    }

    #[test]
    fn poisoned_mutex_returns_error_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mem.db");
        let rec = MemoryReclaimer::new(path.to_str().unwrap(), Duration::from_secs(1)).unwrap();
        // Poison the mutex by panicking while holding it, in a scoped thread.
        let db = Arc::clone(&rec.db);
        let _ = std::thread::spawn(move || {
            let _guard = db.lock().unwrap();
            panic!("intentional poison for test");
        })
        .join();
        // Must return Err, not panic.
        assert!(rec.sweep().is_err());
        assert!(rec.insert(b"x", 0).is_err());
    }
}
