//! FIX for issue 5: the pasted `MemoryReclaimer` called
//! `self.db.lock().unwrap()`, panicking on a poisoned mutex. Every lock
//! here returns a `rusqlite::Error` instead.
//!
//! A test-only insertion helper is provided so tests do not need to reach
//! into the locked connection themselves.

use rusqlite::{params, Connection};
use std::sync::Arc;
use std::time::Duration;

/// Per-row payload cap: this is a memory store, not a blob archive.
pub const MAX_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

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
        // SQLite treats "" as a temporary on-disk database deleted
        // on close: a caller typo would silently lose every row.
        // ":memory:" remains available for explicit ephemeral use.
        if db_path.trim().is_empty() {
            return Err(rusqlite::Error::InvalidPath(db_path.into()));
        }
        let conn = Connection::open(db_path)?;
        // Another process holding the DB must not fail every call
        // instantly (default busy timeout is 0).
        conn.busy_timeout(Duration::from_secs(5))?;
        // auto_vacuum must be set before the table is created to
        // take effect; on an existing DB it is a no-op until VACUUM
        // (documented, not hidden). Without it, swept pages stay in
        // the file freelist and the file only ever grows.
        let _ = conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;");
        let _ = conn.query_row("PRAGMA journal_mode=WAL;", [], |r| {
            r.get::<_, String>(0)
        });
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
        // A touch cannot be in the future (1 day clock-skew
        // allowance). Far-future rows would be immortal: sweep's
        // cutoff would never reach them.
        if let Some(now) = crate::unix_now_secs() {
            if last_touched > now.saturating_add(86_400) {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        if payload.len() > MAX_PAYLOAD_BYTES {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let conn = self.db.lock().map_err(|_| poisoned())?;
        conn.execute(
            "INSERT INTO memory (payload, last_touched) VALUES (?1, ?2)",
            params![payload, last_touched as i64] // checked <= i64::MAX above,
        )?;
        Ok(())
    }

    /// Deletes rows older than `default_ttl`. This is the actual reclamation.
    pub fn sweep(&self) -> rusqlite::Result<ReclaimReport> {
        let mut conn = self.db.lock().map_err(|_| poisoned())?;
        let cutoff = crate::unix_now_secs()
            .unwrap_or(0)
            .saturating_sub(self.default_ttl.as_secs());

        // Count + delete in one transaction so the report can
        // never describe a different set than was deleted (another
        // process could insert between the two statements).
        // rusqlite >= 0.40 removed u64 ToSql; bind explicit i64.
        let cutoff_i64 = i64::try_from(cutoff).unwrap_or(i64::MAX);
        let tx = conn.transaction()?;
        let scanned_i64: i64 = tx.query_row(
            "SELECT COUNT(*) FROM memory WHERE last_touched < ?1",
            params![cutoff_i64],
            |r| r.get(0),
        )?;
        let deleted = tx.execute(
            "DELETE FROM memory WHERE last_touched < ?1",
            params![cutoff_i64],
        )?;
        tx.commit()?;
        // Return freed pages to the OS when auto_vacuum is active
        // (best effort; a no-op on pre-existing DBs without it).
        let _ = conn.execute_batch("PRAGMA incremental_vacuum(1024);");
        Ok(ReclaimReport {
            rows_deleted: deleted,
            rows_scanned: usize::try_from(scanned_i64)
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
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
        let now = crate::unix_now_secs().unwrap();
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
        // Round-2: far-future touches are rejected outright (they
        // would be immortal rows sweep can never reach); a small
        // clock-skew allowance still inserts and is kept.
        assert!(rec.insert(b"x", i64::MAX as u64).is_err());
        let now = crate::unix_now_secs().unwrap();
        assert!(rec.insert(b"x", now + 3600).is_ok());
        assert_eq!(rec.sweep().unwrap().rows_deleted, 0);
    }

    #[test]
    fn new_rejects_empty_path_and_insert_caps_payload() {
        assert!(MemoryReclaimer::new("", Duration::from_secs(1)).is_err());
        assert!(MemoryReclaimer::new("   ", Duration::from_secs(1)).is_err());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mem.db");
        let rec = MemoryReclaimer::new(path.to_str().unwrap(), Duration::from_secs(1)).unwrap();
        let big = vec![0u8; MAX_PAYLOAD_BYTES + 1];
        assert!(rec.insert(&big, 0).is_err());
        assert!(rec.insert(b"ok", 0).is_ok());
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
