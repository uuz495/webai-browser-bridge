use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

#[derive(Debug, Clone)]
pub struct TaskCancellation {
    sender: watch::Sender<bool>,
}

impl TaskCancellation {
    fn new() -> Self {
        let (sender, _receiver) = watch::channel(false);
        Self { sender }
    }

    pub fn cancel(&self) {
        self.sender.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.sender.borrow()
    }

    pub async fn cancelled(&self) {
        let mut receiver = self.sender.subscribe();
        if *receiver.borrow() {
            return;
        }
        while receiver.changed().await.is_ok() {
            if *receiver.borrow() {
                return;
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CancellationRegistry {
    inner: Arc<Mutex<HashMap<String, TaskCancellation>>>,
}

impl CancellationRegistry {
    pub fn token_for(&self, task_id: &str) -> TaskCancellation {
        let mut tasks = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tasks
            .entry(task_id.to_string())
            .or_insert_with(TaskCancellation::new)
            .clone()
    }

    pub fn cancel(&self, task_id: &str) -> Option<TaskCancellation> {
        let token = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(task_id)
            .cloned();
        if let Some(token) = &token {
            token.cancel();
        }
        token
    }

    pub fn remove(&self, task_id: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(task_id);
    }
}

#[cfg(test)]
mod tests {
    use super::CancellationRegistry;

    #[tokio::test]
    async fn cancellation_wakes_existing_and_late_waiters() {
        let registry = CancellationRegistry::default();
        let token = registry.token_for("task-1");
        let waiter = token.clone();
        let join = tokio::spawn(async move { waiter.cancelled().await });
        assert!(registry.cancel("task-1").is_some());
        join.await.unwrap();
        assert!(token.is_cancelled());
        token.cancelled().await;
    }
}
