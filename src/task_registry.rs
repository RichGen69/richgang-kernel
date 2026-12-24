use dashmap::DashMap;
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use uuid::Uuid;

pub struct TaskRegistry {
    tasks: DashMap<Uuid, (JoinHandle<()>, Instant, Duration)>,
}

impl Default for TaskRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskRegistry {
    pub fn new() -> Self {
        Self {
            tasks: DashMap::new(),
        }
    }

    pub fn spawn<F>(&self, ttl: Duration, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let id = Uuid::new_v4();
        let handle = tokio::spawn(fut);
        self.tasks.insert(id, (handle, Instant::now(), ttl));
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
}
