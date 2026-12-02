use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::{Mutex as AsyncMutex, MutexGuard, Notify};

use crate::{
    CredentialProfileId, CredentialRevision, CredentialStore, CredentialValue, StoreError,
    StoredCredential,
};

const CACHE_TTL: Duration = Duration::from_secs(5);

struct PendingJob(Arc<Inner>);

impl Drop for PendingJob {
    fn drop(&mut self) {
        self.0.pending.store(false, Ordering::SeqCst);
        self.0.idle.notify_one();
    }
}

struct Cached {
    value: Option<StoredCredential>,
    loaded_at: Instant,
}

struct Inner {
    cached: Mutex<Option<Cached>>,
    operations: Mutex<()>,
    pending: AtomicBool,
    idle: Notify,
    refresh: AsyncMutex<()>,
}

/// Provides short-lived credential caching and serializes refreshes.
pub(crate) struct CredentialCache {
    store: Arc<dyn CredentialStore>,
    profile: CredentialProfileId,
    inner: Arc<Inner>,
    gate: AsyncMutex<()>,
    process_lock: Option<(PathBuf, String)>,
}

/// A process-wide credential operation lock, released when it leaves scope.
pub(crate) struct ProcessLock {
    _guard: crate::auth::storage::FileLock,
}

impl CredentialCache {
    pub(crate) fn new(store: Arc<dyn CredentialStore>, profile: CredentialProfileId) -> Self {
        Self {
            store,
            profile,
            inner: Arc::new(Inner {
                cached: Mutex::new(None),
                operations: Mutex::new(()),
                pending: AtomicBool::new(false),
                idle: Notify::new(),
                refresh: AsyncMutex::new(()),
            }),
            gate: AsyncMutex::new(()),
            process_lock: None,
        }
    }

    /// Configure the process lock for owned credentials.
    pub(crate) fn with_process_lock(mut self, dir: PathBuf, namespace: &'static str) -> Self {
        self.process_lock = Some((dir, format!("{namespace}\0{}", self.profile.as_str())));
        self
    }

    /// Hold the process lock while a credential operation, including network access, runs.
    pub(crate) async fn lock_process(&self) -> Result<ProcessLock, StoreError> {
        let (dir, identity) = self.process_lock.as_ref().ok_or(StoreError::Unavailable)?;
        let started = Instant::now();
        let dir = dir.clone();
        let identity = identity.clone();
        loop {
            let try_dir = dir.clone();
            let try_identity = identity.clone();
            let result = tokio::task::spawn_blocking(move || {
                crate::auth::storage::try_process_lock(&try_dir, &try_identity)
            })
            .await
            .map_err(|_| StoreError::Unavailable)??;
            if let Some(lock) = result {
                return Ok(ProcessLock { _guard: lock });
            }
            if started.elapsed() >= Duration::from_secs(30) {
                return Err(StoreError::Unavailable);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Load from persistent storage only when the cache is stale.
    pub(crate) async fn load(&self) -> Result<Option<StoredCredential>, StoreError> {
        let _gate = self.gate.lock().await;
        self.wait_idle().await;
        if let Some(value) = self.cached_value() {
            return Ok(value);
        }
        self.read_durable().await
    }

    /// Always reload persistent storage after acquiring the refresh lock.
    pub(crate) async fn reload(&self) -> Result<Option<StoredCredential>, StoreError> {
        let _gate = self.gate.lock().await;
        self.wait_idle().await;
        self.read_durable().await
    }

    /// Persist the write and update the cache.
    pub(crate) async fn compare_and_swap(
        &self,
        expected: Option<CredentialRevision>,
        next: Option<CredentialValue>,
        process_lock: Option<ProcessLock>,
    ) -> Result<CredentialRevision, StoreError> {
        let _gate = self.gate.lock().await;
        self.wait_idle().await;
        let store = Arc::clone(&self.store);
        let profile = self.profile.clone();
        let inner = Arc::clone(&self.inner);
        inner.pending.store(true, Ordering::SeqCst);
        tokio::task::spawn_blocking(move || {
            // Keep the lock until the write completes, even if the future is cancelled.
            let _process_lock = process_lock;
            let _pending = PendingJob(Arc::clone(&inner));
            let _operation = inner.operations.lock().unwrap_or_else(|e| e.into_inner());
            let result = store.compare_and_swap(&profile, expected, next);
            if result.is_ok() {
                *inner.cached.lock().unwrap_or_else(|e| e.into_inner()) = None;
                match store.load(&profile) {
                    Ok(value) => {
                        *inner.cached.lock().unwrap_or_else(|e| e.into_inner()) = Some(Cached {
                            value,
                            loaded_at: Instant::now(),
                        });
                    }
                    Err(error) => return Err(error),
                }
            }
            result
        })
        .await
        .map_err(|_| StoreError::Unavailable)?
    }

    /// Invalidate the cached value.
    pub(crate) async fn invalidate(&self) {
        let _gate = self.gate.lock().await;
        self.wait_idle().await;
        let mut cache = self.inner.cached.lock().unwrap_or_else(|e| e.into_inner());
        *cache = None;
    }

    /// Serialize token refreshes for a profile.
    pub(crate) async fn lock_refresh(&self) -> MutexGuard<'_, ()> {
        self.inner.refresh.lock().await
    }

    fn cached_value(&self) -> Option<Option<StoredCredential>> {
        let cache = self.inner.cached.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .as_ref()
            .and_then(|entry| (entry.loaded_at.elapsed() < CACHE_TTL).then(|| entry.value.clone()))
    }

    async fn wait_idle(&self) {
        loop {
            let notified = self.inner.idle.notified();
            if !self.inner.pending.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }

    async fn read_durable(&self) -> Result<Option<StoredCredential>, StoreError> {
        self.wait_idle().await;
        let store = Arc::clone(&self.store);
        let profile = self.profile.clone();
        let inner = Arc::clone(&self.inner);
        inner.pending.store(true, Ordering::SeqCst);
        tokio::task::spawn_blocking(move || {
            let _pending = PendingJob(Arc::clone(&inner));
            let _operation = inner.operations.lock().unwrap_or_else(|e| e.into_inner());
            let value = store.load(&profile)?;
            *inner.cached.lock().unwrap_or_else(|e| e.into_inner()) = Some(Cached {
                value: value.clone(),
                loaded_at: Instant::now(),
            });
            Ok(value)
        })
        .await
        .map_err(|_| StoreError::Unavailable)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use secrecy::{ExposeSecret, SecretString};
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::SystemTime,
    };

    #[derive(Default)]
    struct MockStore {
        value: Mutex<Option<StoredCredential>>,
        reads: AtomicUsize,
        writes: AtomicUsize,
        fail_next_read: AtomicBool,
    }

    impl CredentialStore for MockStore {
        fn load(&self, _: &CredentialProfileId) -> Result<Option<StoredCredential>, StoreError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.fail_next_read.swap(false, Ordering::SeqCst) {
                return Err(StoreError::Unavailable);
            }
            Ok(self.value.lock().unwrap().clone())
        }
        fn compare_and_swap(
            &self,
            _: &CredentialProfileId,
            expected: Option<CredentialRevision>,
            next: Option<CredentialValue>,
        ) -> Result<CredentialRevision, StoreError> {
            let mut value = self.value.lock().unwrap();
            if value.as_ref().map(|v| v.revision.clone()) != expected {
                return Err(StoreError::Conflict);
            }
            let revision = CredentialRevision(expected.map_or(1, |r| r.0 + 1));
            *value = next.map(|value| StoredCredential {
                revision: revision.clone(),
                value,
            });
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(revision)
        }
    }

    fn profile() -> CredentialProfileId {
        CredentialProfileId::new("test").unwrap()
    }
    fn value(access: &str) -> CredentialValue {
        CredentialValue::Codex {
            access: SecretString::from(access.to_owned()),
            refresh: SecretString::from(String::new()),
            account_id: None,
            expires_at: SystemTime::now(),
        }
    }

    #[tokio::test]
    async fn process_lock_serializes_independent_cache_instances() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(MockStore::default());
        let first = Arc::new(
            CredentialCache::new(store.clone(), profile())
                .with_process_lock(temp.path().join("credentials"), "codex"),
        );
        let second = Arc::new(
            CredentialCache::new(store, profile())
                .with_process_lock(temp.path().join("credentials"), "codex"),
        );
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let holder = tokio::spawn(async move {
            let _lock = first.lock_process().await.unwrap();
            let _ = entered_tx.send(());
            let _ = release_rx.await;
        });
        entered_rx.await.unwrap();

        let (second_tx, second_rx) = tokio::sync::oneshot::channel();
        let waiter = tokio::spawn(async move {
            let _lock = second.lock_process().await.unwrap();
            let _ = second_tx.send(());
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(100), second_rx)
                .await
                .is_err()
        );
        let _ = release_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .unwrap()
            .unwrap();
        holder.await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_cold_reads_are_single_flight() {
        let store = Arc::new(MockStore::default());
        let cache = Arc::new(CredentialCache::new(store.clone(), profile()));
        let mut tasks = Vec::new();
        for _ in 0..128 {
            let cache = Arc::clone(&cache);
            tasks.push(tokio::spawn(async move { cache.load().await.unwrap() }));
        }
        for task in tasks {
            assert!(task.await.unwrap().is_none());
        }
        assert_eq!(store.reads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failed_reload_after_successful_cas_discards_stale_cache() {
        let store = Arc::new(MockStore::default());
        let cache = CredentialCache::new(store.clone(), profile());
        let revision = cache
            .compare_and_swap(None, Some(value("old")), None)
            .await
            .unwrap();
        assert!(cache.load().await.unwrap().is_some());
        store.fail_next_read.store(true, Ordering::SeqCst);

        assert!(matches!(
            cache
                .compare_and_swap(Some(revision), Some(value("new")), None)
                .await,
            Err(StoreError::Unavailable)
        ));
        // Do not return the previous value after a failed reload; fetch persistent state on the next load.
        let loaded = cache.load().await.unwrap().unwrap();
        let CredentialValue::Codex { access, .. } = loaded.value else {
            panic!("Codex value expected");
        };
        assert_eq!(access.expose_secret(), "new");
    }

    #[tokio::test]
    async fn cas_invalidation_and_forced_reload() {
        let store = Arc::new(MockStore::default());
        let cache = CredentialCache::new(store.clone(), profile());
        assert!(cache.load().await.unwrap().is_none());
        let revision = cache
            .compare_and_swap(None, Some(value("first")), None)
            .await
            .unwrap();
        assert_eq!(revision, CredentialRevision(1));
        assert_eq!(store.writes.load(Ordering::SeqCst), 1);
        assert!(cache.load().await.unwrap().is_some());
        // Reload external updates even while the TTL is still valid.
        store
            .compare_and_swap(&profile(), Some(revision), Some(value("second")))
            .unwrap();
        assert_eq!(
            cache.reload().await.unwrap().unwrap().revision,
            CredentialRevision(2)
        );
        cache.invalidate().await;
        assert!(cache.load().await.unwrap().is_some());
    }
}
