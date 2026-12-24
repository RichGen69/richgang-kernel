use dashmap::DashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use uuid::Uuid;

/// Why `try_spawn` refused a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnError {
    /// Called outside a Tokio runtime (tokio::spawn would panic).
    NoRuntime,
    /// Bounded registry is at capacity (after pruning finished /
    /// expired entries). The future was NOT spawned.
    Full { max: usize },
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpawnError::NoRuntime => write!(f, "no Tokio runtime in context"),
            SpawnError::Full { max } => {
                write!(f, "task registry at capacity ({max})")
            }
        }
    }
}

impl std::error::Error for SpawnError {}

pub struct TaskRegistry {
    tasks: DashMap<Uuid, (JoinHandle<()>, Instant, Duration)>,
    max_tasks: Option<usize>,
    spawns_since_prune: AtomicUsize,
}

impl Default for TaskRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskRegistry {
    /// Unbounded registry (historical behaviour). Prefer
    /// `bounded` for long-lived registries fed by untrusted or
    /// bursty callers: without a cap, spawn-in-a-loop is a memory
    /// exhaustion vector and finished entries accumulate between
    /// prunes.
    pub fn new() -> Self {
        Self {
            tasks: DashMap::new(),
            max_tasks: None,
            spawns_since_prune: AtomicUsize::new(0),
        }
    }

    /// Registry that refuses new tasks beyond `max` live entries
    /// (finished/expired entries are pruned before refusing).
    pub fn bounded(max: usize) -> Self {
        assert!(max > 0, "bounded registry capacity must be > 0");
        Self {
            tasks: DashMap::new(),
            max_tasks: Some(max),
            spawns_since_prune: AtomicUsize::new(0),
        }
    }

    pub fn capacity(&self) -> Option<usize> {
        self.max_tasks
    }

    /// Spawn, returning an error instead of panicking outside a
    /// runtime or silently growing past capacity.
    pub fn try_spawn<F>(&self, ttl: Duration, fut: F) -> Result<(), SpawnError>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(SpawnError::NoRuntime);
        }
        // Opportunistic prune: finished handles must not accumulate
        // forever just because nobody calls prune(). Every 256
        // spawns keeps this amortized-cheap.
        if self.spawns_since_prune.fetch_add(1, Ordering::Relaxed) % 256 == 255 {
            self.prune();
        }
        if let Some(max) = self.max_tasks {
            if self.tasks.len() >= max {
                self.prune();
                if self.tasks.len() >= max {
                    return Err(SpawnError::Full { max });
                }
            }
        }
        let id = Uuid::new_v4();
        let handle = tokio::spawn(fut);
        self.tasks.insert(id, (handle, Instant::now(), ttl));
        Ok(())
    }

    /// Spawn; returns false if a bounded registry is full.
    /// Panics outside a Tokio runtime, like `tokio::spawn` itself —
    /// use `try_spawn` where that is a recoverable condition.
    pub fn spawn<F>(&self, ttl: Duration, fut: F) -> bool
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        match self.try_spawn(ttl, fut) {
            Ok(()) => true,
            Err(SpawnError::Full { .. }) => false,
            Err(SpawnError::NoRuntime) => {
                panic!("TaskRegistry::spawn called outside a Tokio runtime")
            }
        }
    }

    /// Abort any task that is past TTL and still not finished, and drop
    /// handles of tasks that already finished (otherwise finished entries
    /// accumulate forever in a long-lived registry).
    /// Returns the number of tasks actually aborted — a real number.
    pub fn prune(&self) -> usize {
        let mut aborted = 0;
        let now = Instant::now();
        let removable: Vec<Uuid> = self
            .tasks
            .iter()
            .filter(|e| {
                e.value().0.is_finished()
                    || now.saturating_duration_since(e.value().1) > e.value().2
            })
            .map(|e| *e.key())
            .collect();

        for id in removable {
            if let Some((_, (handle, _, _))) = self.tasks.remove(&id) {
                if !handle.is_finished() {
                    handle.abort();
                    aborted += 1;
                }
            }
        }
        aborted
    }

    /// Total tracked entries, finished or not. After `prune()` this is
    /// the count of still-running, in-TTL tasks.
    pub fn len(&self) -> usize {
        self.tasks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    pub fn alive(&self) -> usize {
        self.tasks.iter().filter(|e| !e.value().0.is_finished()).count()
    }
}

impl Drop for TaskRegistry {
    /// Dropping the registry aborts its tasks. The old behaviour
    /// detached them: JoinHandle drop does not stop a task, so
    /// "owned" tasks kept running untracked after their owner was
    /// gone — the opposite of a kill-switch.
    fn drop(&mut self) {
        for entry in self.tasks.iter() {
            entry.value().0.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn prunes_expired_task() {
        let reg = TaskRegistry::new();
        reg.spawn(Duration::from_millis(10), async {
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(reg.prune(), 1, "expired task not aborted");
        assert_eq!(reg.alive(), 0);
    }

    #[tokio::test]
    async fn prune_drops_finished_tasks_so_registry_does_not_grow_forever() {
        let reg = TaskRegistry::new();
        for _ in 0..200 {
            reg.spawn(Duration::from_secs(30), async {});
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(reg.prune(), 0, "finished tasks are dropped, not aborted");
        assert_eq!(reg.len(), 0);
        assert!(reg.is_empty());
    }

    #[tokio::test]
    async fn does_not_prune_live_task() {
        let reg = TaskRegistry::new();
        reg.spawn(Duration::from_secs(30), async {
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        assert_eq!(reg.prune(), 0);
        assert_eq!(reg.alive(), 1);
    }

    #[tokio::test]
    async fn bounded_registry_refuses_past_capacity() {
        let reg = TaskRegistry::bounded(2);
        assert!(reg.spawn(Duration::from_secs(30), async {
            tokio::time::sleep(Duration::from_secs(30)).await;
        }));
        assert!(reg.spawn(Duration::from_secs(30), async {
            tokio::time::sleep(Duration::from_secs(30)).await;
        }));
        assert_eq!(
            reg.try_spawn(Duration::from_secs(30), async {}),
            Err(SpawnError::Full { max: 2 })
        );
        assert_eq!(reg.len(), 2);
    }

    #[test]
    fn try_spawn_outside_runtime_errors_instead_of_panicking() {
        let reg = TaskRegistry::new();
        assert_eq!(
            reg.try_spawn(Duration::from_secs(1), async {}),
            Err(SpawnError::NoRuntime)
        );
    }

    #[tokio::test]
    async fn dropping_registry_aborts_its_tasks() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Guard(std::sync::Arc<AtomicBool>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = std::sync::Arc::new(AtomicBool::new(false));
        let flag = dropped.clone();
        {
            let reg = TaskRegistry::new();
            reg.spawn(Duration::from_secs(30), async move {
                let _guard = Guard(flag);
                tokio::time::sleep(Duration::from_secs(30)).await;
            });
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!dropped.load(Ordering::SeqCst));
        } // registry dropped here -> task aborted -> future dropped
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(dropped.load(Ordering::SeqCst), "task was detached, not aborted");
    }
}
