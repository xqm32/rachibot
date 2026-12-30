//! Bounded async SQLite access adapter (`AsyncDb`) built on `tokio::task::spawn_blocking`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rb_core::{DomainError, Result};
use rb_store::Db;
use tokio::sync::Semaphore;

const READ_CONCURRENCY: usize = 1;
const WRITE_CONCURRENCY: usize = 1;

/// Non-blocking async facade over [`Db`] using bounded read/write semaphores and
/// `tokio::task::spawn_blocking` (panic-isolated per operation).
#[derive(Debug, Clone)]
pub struct AsyncDb {
    db: Db,
    read_gate: Arc<Semaphore>,
    write_gate: Arc<Semaphore>,
    shutting_down: Arc<AtomicBool>,
}

impl AsyncDb {
    /// Wraps an initialized [`Db`] with serialized read (1, matching `read_conn`) and write (1) gates.
    pub fn new(db: Db) -> Self {
        Self {
            db,
            read_gate: Arc::new(Semaphore::new(READ_CONCURRENCY)),
            write_gate: Arc::new(Semaphore::new(WRITE_CONCURRENCY)),
            shutting_down: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Runs a read-only SQLite operation under the bounded read semaphore on a blocking thread.
    pub async fn read<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Db) -> Result<T> + Send + 'static,
    {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(DomainError::unavailable("db shutting down"));
        }
        let permit = self
            .read_gate
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| DomainError::unavailable(format!("db read gate closed: {e}")))?;
        let db = self.db.clone();
        crate::task::spawn_blocking_traced(move || {
            let _permit = permit;
            f(&db)
        })
        .await
        .map_err(|e| DomainError::internal(format!("db read blocking task failed: {e}")))?
    }

    /// Runs a serialized mutating SQLite operation under the write semaphore on a blocking thread.
    pub async fn write<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Db) -> Result<T> + Send + 'static,
    {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(DomainError::unavailable("db shutting down"));
        }
        let permit = self
            .write_gate
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| DomainError::unavailable(format!("db write gate closed: {e}")))?;
        let db = self.db.clone();
        crate::task::spawn_blocking_traced(move || {
            let _permit = permit;
            f(&db)
        })
        .await
        .map_err(|e| DomainError::internal(format!("db write blocking task failed: {e}")))?
    }

    /// Runs graceful WAL checkpoint & optimize after draining all in-flight read and write permits,
    /// closing both gates so no surviving task can reopen WAL afterwards.
    pub async fn shutdown(&self) {
        struct CloseGatesOnDrop<'a> {
            read_gate: &'a Semaphore,
            write_gate: &'a Semaphore,
        }
        impl Drop for CloseGatesOnDrop<'_> {
            fn drop(&mut self) {
                self.read_gate.close();
                self.write_gate.close();
            }
        }

        self.shutting_down.store(true, Ordering::Release);
        let _close_guard = CloseGatesOnDrop {
            read_gate: &self.read_gate,
            write_gate: &self.write_gate,
        };
        let (read_permits, write_permit) = tokio::join!(
            self.read_gate
                .clone()
                .acquire_many_owned(u32::try_from(READ_CONCURRENCY).unwrap_or(1)),
            self.write_gate.clone().acquire_owned(),
        );
        let read_permits = read_permits.ok();
        let write_permit = write_permit.ok();
        self.read_gate.close();
        self.write_gate.close();
        let db = self.db.clone();
        let _ = crate::task::spawn_blocking_traced(move || {
            if let Err(err) = db.shutdown_checked() {
                tracing::warn!(error = %err, "async db shutdown checkpoint returned error");
            }
            drop((read_permits, write_permit));
        })
        .await;
    }

    /// Reads an entry from SQLite via `spawn_blocking`.
    pub async fn get_entry(&self, kind: rb_store::EntryKind, name: &str) -> Result<Option<String>> {
        let owned = name.to_string();
        self.read(move |db| db.entries().get(kind, &owned)).await
    }

    /// Resolves an alias chain, short-circuiting direct `provider/model` specs before `spawn_blocking`.
    pub async fn resolve_alias(
        &self,
        start: &str,
        max_hops: usize,
    ) -> Result<rb_store::ResolvedChain> {
        let norm = rb_store::normalize_alias_name(start);
        if norm.contains('/') {
            return Ok(rb_store::ResolvedChain {
                target_spec: norm,
                chain: vec![start.to_string()],
            });
        }
        let owned = start.to_string();
        self.read(move |db| db.entries().resolve_alias(&owned, max_hops))
            .await
    }

    /// Returns the first name in `names` whose entry exists and is non-whitespace.
    pub async fn find_first_non_empty_entry(
        &self,
        kind: rb_store::EntryKind,
        names: &[&str],
    ) -> Result<Option<String>> {
        if names.is_empty() {
            return Ok(None);
        }
        let owned: Vec<String> = names.iter().map(|s| (*s).to_string()).collect();
        self.read(move |db| {
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            Ok(db
                .entries()
                .find_first_non_empty(kind, &refs)?
                .map(str::to_string))
        })
        .await
    }

    /// Returns a reference to the underlying synchronous [`Db`] handle (tests only).
    #[cfg(any(test, feature = "test-support"))]
    pub fn sync_db(&self) -> &Db {
        &self.db
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use rb_core::ErrorKind;
    use rb_store::EntryKind;

    use super::*;

    #[tokio::test]
    async fn async_db_serializes_writes_caches_reads_and_rejects_after_shutdown() {
        let adb = AsyncDb::new(Db::open_in_memory().unwrap());

        // Concurrent writes are serialized by write_gate.
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for i in 0..4 {
            let adb_c = adb.clone();
            let in_c = Arc::clone(&in_flight);
            let max_c = Arc::clone(&max_seen);
            handles.push(tokio::spawn(async move {
                adb_c
                    .write(move |db| {
                        let cur = in_c.fetch_add(1, Ordering::AcqRel) + 1;
                        max_c.fetch_max(cur, Ordering::AcqRel);
                        std::thread::sleep(Duration::from_millis(10));
                        db.entries()
                            .set(EntryKind::Kv, &format!("k{i}"), "v", "u1", 10)?;
                        in_c.fetch_sub(1, Ordering::AcqRel);
                        Ok(())
                    })
                    .await
            }));
        }
        for h in handles {
            h.await.unwrap().unwrap();
        }
        assert_eq!(max_seen.load(Ordering::Acquire), 1);

        // AsyncDb read helpers delegate cleanly to SQLite.
        assert_eq!(
            adb.get_entry(EntryKind::Kv, "k0").await.unwrap().as_deref(),
            Some("v")
        );
        assert_eq!(
            adb.find_first_non_empty_entry(EntryKind::Kv, &["missing", "k1"])
                .await
                .unwrap()
                .as_deref(),
            Some("k1")
        );

        // Shutdown drains an in-flight write before closing gates, then rejects subsequent ops.
        let finished = Arc::new(AtomicBool::new(false));
        let fin_c = Arc::clone(&finished);
        let adb_w = adb.clone();
        let inflight_write = tokio::spawn(async move {
            adb_w
                .write(move |db| {
                    std::thread::sleep(Duration::from_millis(30));
                    db.entries().set(EntryKind::Kv, "final", "ok", "u1", 20)?;
                    fin_c.store(true, Ordering::Release);
                    Ok(())
                })
                .await
        });
        tokio::time::sleep(Duration::from_millis(5)).await;
        adb.shutdown().await;
        assert!(finished.load(Ordering::Acquire));
        inflight_write.await.unwrap().unwrap();

        let post_read = adb.read(|_| Ok(())).await.unwrap_err();
        assert_eq!(post_read.kind(), ErrorKind::Unavailable);
        let post_write = adb.write(|_| Ok(())).await.unwrap_err();
        assert_eq!(post_write.kind(), ErrorKind::Unavailable);
    }
}
