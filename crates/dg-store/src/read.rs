//! Small read-only connection pool (§4.2).

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use dg_types::{DgError, Result};
use rusqlite::{Connection, OpenFlags};

/// Read source: either a pool of read-only connections or the writer connection
/// (for in-memory databases, where a second connection cannot see the same data).
pub enum ReadPool {
    File {
        conns: Vec<Mutex<Connection>>,
        next: AtomicUsize,
    },
    Writer,
}

impl ReadPool {
    /// Opens `size` read-only connections to `path`.
    pub fn open_file(path: &std::path::Path, size: usize) -> Result<Self> {
        let size = size.max(1);
        let mut conns = Vec::with_capacity(size);
        for _ in 0..size {
            let conn = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|e| DgError::Storage(format!("open read connection: {e}")))?;
            conn.execute_batch(
                "PRAGMA foreign_keys=ON;
                 PRAGMA busy_timeout=5000;",
            )
            .map_err(|e| DgError::Storage(format!("configure read connection: {e}")))?;
            conns.push(Mutex::new(conn));
        }
        Ok(Self::File {
            conns,
            next: AtomicUsize::new(0),
        })
    }

    /// True when reads must go through the writer actor.
    #[must_use]
    pub fn is_writer(&self) -> bool {
        matches!(self, Self::Writer)
    }

    /// Runs `f` on a pooled connection.
    pub fn with_conn<R>(&self, f: impl FnOnce(&Connection) -> Result<R>) -> Option<Result<R>> {
        match self {
            Self::File { conns, next } => {
                let idx = next.fetch_add(1, Ordering::Relaxed) % conns.len();
                let guard = conns[idx]
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                Some(f(&guard))
            }
            Self::Writer => None,
        }
    }
}
