use crate::nvidia::keypool::SelectedKey;
use crate::provider::ProviderError;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const WINDOW_SECONDS: f64 = 60.0;

#[derive(Debug)]
pub struct KeyThrottle {
    keys: Vec<String>,
    per_key_rpm: u32,
    max_concurrency: usize,
    state: Mutex<ThrottleState>,
    semaphore: Arc<Semaphore>,
    started: Instant,
}

#[derive(Debug)]
struct ThrottleState {
    cursor: usize,
    starts: Vec<VecDeque<f64>>,
}

#[derive(Debug)]
pub struct KeyLease {
    key: SelectedKey,
    permit: Option<OwnedSemaphorePermit>,
}

impl KeyLease {
    pub fn key(&self) -> &SelectedKey {
        &self.key
    }

    pub fn release(mut self) {
        self.permit.take();
    }
}

impl KeyThrottle {
    pub fn new(
        keys: Vec<String>,
        per_key_rpm: u32,
        max_concurrency: u32,
    ) -> Result<Self, ProviderError> {
        if keys.is_empty() {
            return Err(ProviderError::ModelConfig(
                "at least one NVIDIA API key is required".to_string(),
            ));
        }
        let max_concurrency = max_concurrency.max(1) as usize;
        let starts = keys.iter().map(|_| VecDeque::new()).collect();
        Ok(Self {
            keys,
            per_key_rpm,
            max_concurrency,
            state: Mutex::new(ThrottleState { cursor: 0, starts }),
            semaphore: Arc::new(Semaphore::new(max_concurrency)),
            started: Instant::now(),
        })
    }

    pub fn size(&self) -> usize {
        self.keys.len()
    }

    pub fn max_concurrency(&self) -> usize {
        self.max_concurrency
    }

    pub fn try_pick_locked(&self, now_seconds: f64) -> (Option<SelectedKey>, f64) {
        let mut state = self.state.lock().expect("nvidia throttle lock poisoned");
        self.try_pick_with_state(&mut state, now_seconds)
    }

    pub async fn acquire(&self) -> Result<KeyLease, ProviderError> {
        let permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ProviderError::ModelConfig("NVIDIA throttle closed".to_string()))?;
        loop {
            let now = self.now_seconds();
            let (key, wait) = self.try_pick_locked(now);
            if let Some(key) = key {
                return Ok(KeyLease {
                    key,
                    permit: Some(permit),
                });
            }
            // Guard NaN explicitly: `f64::clamp` maps NaN -> NaN, which would panic in
            // `Duration::from_secs_f64`. The original `wait.min(WINDOW_SECONDS).max(0.0)` mapped NaN
            // -> the upper bound, so preserve that. clamp already maps +inf -> WINDOW_SECONDS and
            // -inf -> 0.0, matching the old min().max() on those inputs. (Review fix: not a manual
            // clamp lint — clamp IS used, just NaN-guarded.)
            let bounded_wait = if wait.is_nan() {
                WINDOW_SECONDS
            } else {
                wait.clamp(0.0, WINDOW_SECONDS)
            };
            tokio::time::sleep(std::time::Duration::from_secs_f64(bounded_wait + 0.01)).await;
        }
    }

    fn now_seconds(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    fn try_pick_with_state(
        &self,
        state: &mut ThrottleState,
        now_seconds: f64,
    ) -> (Option<SelectedKey>, f64) {
        let n = self.keys.len();
        if self.per_key_rpm == 0 {
            let i = state.cursor % n;
            state.cursor = i + 1;
            return (
                Some(SelectedKey {
                    value: self.keys[i].clone(),
                    index: i,
                }),
                0.0,
            );
        }

        let mut soonest: Option<f64> = None;
        for offset in 0..n {
            let i = (state.cursor + offset) % n;
            let queue = &mut state.starts[i];
            prune(queue, now_seconds);
            if queue.len() < self.per_key_rpm as usize {
                queue.push_back(now_seconds);
                state.cursor = i + 1;
                return (
                    Some(SelectedKey {
                        value: self.keys[i].clone(),
                        index: i,
                    }),
                    0.0,
                );
            }
            let free_at = queue.front().copied().unwrap_or(now_seconds) + WINDOW_SECONDS;
            if soonest.map(|value| free_at < value).unwrap_or(true) {
                soonest = Some(free_at);
            }
        }
        let wait = soonest
            .map(|value| (value - now_seconds).max(0.0))
            .unwrap_or(0.05);
        (None, wait)
    }
}

fn prune(queue: &mut VecDeque<f64>, now_seconds: f64) {
    let cutoff = now_seconds - WINDOW_SECONDS;
    while queue
        .front()
        .copied()
        .map(|value| value <= cutoff)
        .unwrap_or(false)
    {
        queue.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::KeyThrottle;

    #[test]
    fn try_pick_locked_round_robins_and_enforces_rolling_rpm() {
        let throttle = KeyThrottle::new(vec!["k1".into(), "k2".into()], 2, 4).unwrap();
        assert_eq!(throttle.size(), 2);
        assert_eq!(throttle.max_concurrency(), 4);

        let (first, wait) = throttle.try_pick_locked(0.0);
        assert_eq!(first.unwrap().value, "k1");
        assert_eq!(wait, 0.0);
        let (second, _) = throttle.try_pick_locked(1.0);
        assert_eq!(second.unwrap().value, "k2");
        let (third, _) = throttle.try_pick_locked(2.0);
        assert_eq!(third.unwrap().value, "k1");
        let (fourth, _) = throttle.try_pick_locked(3.0);
        assert_eq!(fourth.unwrap().value, "k2");

        let (saturated, wait) = throttle.try_pick_locked(4.0);
        assert!(saturated.is_none());
        assert!((55.9..=56.0).contains(&wait));

        let (after_window, wait) = throttle.try_pick_locked(60.01);
        assert_eq!(after_window.unwrap().value, "k1");
        assert_eq!(wait, 0.0);
    }

    #[test]
    fn try_pick_locked_treats_non_positive_rpm_as_unlimited() {
        let throttle = KeyThrottle::new(vec!["a".into(), "b".into()], 0, 1).unwrap();
        assert_eq!(throttle.try_pick_locked(0.0).0.unwrap().value, "a");
        assert_eq!(throttle.try_pick_locked(0.0).0.unwrap().value, "b");
        assert_eq!(throttle.try_pick_locked(0.0).0.unwrap().value, "a");
    }
}
