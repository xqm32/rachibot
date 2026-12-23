//! Bounded async SQLite access adapter (`AsyncDb`) built on `tokio::task::spawn_blocking`.

use std::sync::Arc;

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
}

impl AsyncDb {
    /// Wraps an initialized [`Db`] with serialized read (1, matching `read_conn`) and write (1) gates.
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

    /// Runs graceful WAL checkpoint & optimize after draining all in-flight read and write permits,
    /// closing both gates so no surviving task can reopen WAL afterwards.
    pub async fn shutdown(&self) {
        let read_permits = self
            .read_gate
            .clone()
            .acquire_many_owned(u32::try_from(READ_CONCURRENCY).unwrap_or(1))
            .await
            .ok();
        let write_permit = self.write_gate.clone().acquire_owned().await.ok();
        self.read_gate.close();
        self.write_gate.close();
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

    /// Reads an entry using the coherent cache, falling back to `spawn_blocking` only on miss.
    pub async fn get_entry(&self, kind: rb_store::EntryKind, name: &str) -> Result<Option<String>> {
        if let rb_store::CacheLookup::Hit(hit) = self.get_entry_cached(kind, name) {
            return Ok(hit);
        }
        let owned = name.to_string();
        self.read(move |db| db.entries().get(kind, &owned)).await
    }

    /// Reads multiple entries in order using the coherent cache, falling back to one SQLite pass on miss.
    pub async fn get_entries_batch(
        &self,
        kind: rb_store::EntryKind,
        names: &[&str],
    ) -> Result<Vec<Option<String>>> {
        if let Some(hits) = self.get_entries_batch_cached(kind, names) {
            return Ok(hits);
        }
        let owned: Vec<String> = names.iter().map(|s| (*s).to_string()).collect();
        self.read(move |db| {
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            db.entries().get_batch(kind, &refs)
        })
        .await
    }

    /// Resolves an alias chain using the coherent cache, falling back to a SQLite snapshot on miss.
    pub async fn resolve_alias(
        &self,
        start: &str,
        max_hops: usize,
    ) -> Result<rb_store::ResolvedChain> {
        if let Some(hit) = self.resolve_alias_cached(start, max_hops) {
            return hit;
        }
        let owned = start.to_string();
        self.read(move |db| db.entries().resolve_alias(&owned, max_hops))
            .await
    }

    /// Returns the first name in `names` whose entry exists and is non-whitespace, using cache first.
    pub async fn find_first_non_empty_entry(
        &self,
        kind: rb_store::EntryKind,
        names: &[&str],
    ) -> Result<Option<String>> {
        if names.is_empty() {
            return Ok(None);
        }
        let mut all_cached = true;
        for &name in names {
            match self.get_entry_cached(kind, name) {
                rb_store::CacheLookup::Hit(Some(v)) if !v.trim().is_empty() => {
                    return Ok(Some(name.to_string()));
                }
                rb_store::CacheLookup::Hit(_) => {}
                rb_store::CacheLookup::Miss => {
                    all_cached = false;
                    break;
                }
            }
        }
        if all_cached {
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

    /// Synchronous shutdown fallback when no Tokio runtime is available.
    pub fn sync_shutdown(&self) {
        self.read_gate.close();
        self.write_gate.close();
        self.db.shutdown();
    }

    /// Returns a reference to the underlying synchronous [`Db`] handle (tests only).
    #[cfg(any(test, feature = "test-support"))]
    pub fn sync_db(&self) -> &Db {
        &self.db
    }
}
