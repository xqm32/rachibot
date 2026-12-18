//! Bounded async SQLite access adapter (`AsyncDb`) built on `tokio::task::spawn_blocking`.

use std::sync::Arc;

use rb_core::{DomainError, Result};
use rb_store::Db;
use tokio::sync::Semaphore;

const READ_CONCURRENCY: usize = 4;
const WRITE_CONCURRENCY: usize = 1;

/// Non-blocking async facade over [`Db`] using bounded read/write semaphores and
/// `tokio::task::spawn_blocking` (panic-isolated per operation).
#[derive(Debug, Clone)]
pub struct AsyncDb {
    db: Db,
    read_gate: Arc<Semaphore>,
    write_gate: Arc<Semaphore>,
}

impl AsyncDb {
    /// Wraps an initialized [`Db`] with bounded read (4) and serialized write (1) gates.
    pub fn new(db: Db) -> Self {
        Self {
            db,
            read_gate: Arc::new(Semaphore::new(READ_CONCURRENCY)),
            write_gate: Arc::new(Semaphore::new(WRITE_CONCURRENCY)),
        }
    }

    /// Runs a read-only SQLite operation under the bounded read semaphore on a blocking thread.
    pub async fn read<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Db) -> Result<T> + Send + 'static,
    {
        let permit = self
            .read_gate
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| DomainError::unavailable(format!("db read gate closed: {e}")))?;
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || {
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
        let permit = self
            .write_gate
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| DomainError::unavailable(format!("db write gate closed: {e}")))?;
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f(&db)
        })
        .await
        .map_err(|e| DomainError::internal(format!("db write blocking task failed: {e}")))?
    }

    /// Runs graceful WAL checkpoint & optimize after draining all in-flight read and write permits.
    pub async fn shutdown(&self) {
        let read_permits = self
            .read_gate
            .clone()
            .acquire_many_owned(u32::try_from(READ_CONCURRENCY).unwrap_or(4))
            .await
            .ok();
        let write_permit = self.write_gate.clone().acquire_owned().await.ok();
        let db = self.db.clone();
        let _ = tokio::task::spawn_blocking(move || {
            db.shutdown();
            drop((read_permits, write_permit));
        })
        .await;
    }

    /// Reads a cached entry synchronously without entering `spawn_blocking` on cache hit.
    pub fn get_entry_cached(
        &self,
        kind: rb_store::EntryKind,
        name: &str,
    ) -> rb_store::CacheLookup<String> {
        self.db.entries().get_cached(kind, name)
    }

    /// Reads multiple entries synchronously when all requested names are hot in cache.
    pub fn get_entries_batch_cached(
        &self,
        kind: rb_store::EntryKind,
        names: &[&str],
    ) -> Option<Vec<Option<String>>> {
        self.db.entries().get_batch_cached(kind, names)
    }

    /// Resolves an alias chain synchronously when all hops are hot in cache or direct `provider/model`.
    pub fn resolve_alias_cached(
        &self,
        start: &str,
        max_hops: usize,
    ) -> Option<Result<rb_store::ResolvedChain>> {
        self.db.entries().resolve_alias_cached(start, max_hops)
    }

    /// Synchronous shutdown fallback when no Tokio runtime is available.
    pub fn sync_shutdown(&self) {
        self.db.shutdown();
    }

    /// Returns a reference to the underlying synchronous [`Db`] handle (tests only).
    #[cfg(any(test, feature = "test-support"))]
    pub fn sync_db(&self) -> &Db {
        &self.db
    }
}
