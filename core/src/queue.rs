use crate::provider::ProviderKind;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::SystemTime;
use tokio::process::Command;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, TryAcquireError};
use tokio::time::{sleep, timeout, Duration};
use tracing::warn;

/// Hard cap on the pre-acquire `ps` probe. A hung `ps` (zombie process table, stuck
/// filesystem) must NEVER block web-lane dispatch — if the probe does not return in time
/// we fail OPEN (treat as "no active external runner") so a flaky `ps` cannot wedge the
/// queue the way the post-timeout cleanup permit-leak did.
const PS_GUARD_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueLane {
    Web,
    Nvidia,
}

#[derive(Debug, Clone)]
pub struct Scheduler {
    web: Arc<Semaphore>,
    web_capacity: Arc<AtomicUsize>,
    nvidia: Arc<Semaphore>,
    groups: Arc<StdMutex<HashMap<String, Weak<Semaphore>>>>,
    web_waiters: Arc<AtomicUsize>,
    web_pacer: Arc<Mutex<Option<SystemTime>>>,
    backlog_spacing: Duration,
    submit_marker: Option<PathBuf>,
}

/// Owns both permits for a dispatched task. The group permit serializes turns that belong to the
/// same root conversation; the lane permit is the scarce browser/GPU capacity. Waiting for either
/// permit or for pacing happens before this value exists, so deferred/queued work consumes no lane.
#[derive(Debug)]
pub struct DispatchPermit {
    _group: Option<OwnedSemaphorePermit>,
    _lane: OwnedSemaphorePermit,
}

struct WaitingGuard(Arc<AtomicUsize>);

impl Drop for WaitingGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Scheduler {
    pub fn new(active_web: usize, active_nvidia: usize) -> Self {
        Self::with_backlog_spacing(active_web, active_nvidia, Duration::ZERO)
    }

    pub fn with_backlog_spacing(
        active_web: usize,
        active_nvidia: usize,
        backlog_spacing: Duration,
    ) -> Self {
        Self::with_backlog_spacing_and_marker(active_web, active_nvidia, backlog_spacing, None)
    }

    pub fn with_backlog_spacing_and_marker(
        active_web: usize,
        active_nvidia: usize,
        backlog_spacing: Duration,
        submit_marker: Option<PathBuf>,
    ) -> Self {
        let web_capacity = active_web.max(1);
        let initial_submit = submit_marker.as_deref().and_then(read_submit_marker);
        Self {
            web: Arc::new(Semaphore::new(web_capacity)),
            web_capacity: Arc::new(AtomicUsize::new(web_capacity)),
            nvidia: Arc::new(Semaphore::new(active_nvidia.max(1))),
            groups: Arc::new(StdMutex::new(HashMap::new())),
            web_waiters: Arc::new(AtomicUsize::new(0)),
            web_pacer: Arc::new(Mutex::new(initial_submit)),
            backlog_spacing,
            submit_marker,
        }
    }

    pub fn lane_for(provider: ProviderKind) -> QueueLane {
        if provider.is_web() {
            QueueLane::Web
        } else {
            QueueLane::Nvidia
        }
    }

    pub async fn acquire_for_provider(
        &self,
        provider: ProviderKind,
    ) -> Result<OwnedSemaphorePermit, tokio::sync::AcquireError> {
        let lane = Self::lane_for(provider);
        if lane == QueueLane::Web {
            wait_for_no_external_checkpoint_runner().await;
        }
        self.semaphore(lane).clone().acquire_owned().await
    }

    /// Fair workflow-aware admission. A same-group turn waits outside the global lane, then joins
    /// the global FIFO after its predecessor completes. When more than one question is contending,
    /// web starts are paced by `backlog_spacing`; a lone question remains immediate.
    pub async fn acquire_for_provider_group(
        &self,
        provider: ProviderKind,
        group_id: &str,
    ) -> Result<DispatchPermit, tokio::sync::AcquireError> {
        let group_wait_started = tokio::time::Instant::now();
        let group = self.group_semaphore(group_id);
        let group_permit = group.acquire_owned().await?;
        let waited_for_group = group_wait_started.elapsed() >= Duration::from_millis(10);

        let lane = Self::lane_for(provider);
        if lane == QueueLane::Web {
            wait_for_no_external_checkpoint_runner().await;
            self.web_waiters.fetch_add(1, Ordering::SeqCst);
            let _waiting = WaitingGuard(self.web_waiters.clone());
            let mut last_started = self.web_pacer.lock().await;
            let backlog = waited_for_group
                || self.web_waiters.load(Ordering::SeqCst) > 1
                || self.web.available_permits() < self.web_capacity();
            if backlog && !self.backlog_spacing.is_zero() {
                self.wait_for_submit_spacing(*last_started).await;
            }
            let lane_permit = self.web.clone().acquire_owned().await?;
            *last_started = Some(SystemTime::now());
            return Ok(DispatchPermit {
                _group: Some(group_permit),
                _lane: lane_permit,
            });
        }

        let lane_permit = self.nvidia.clone().acquire_owned().await?;
        Ok(DispatchPermit {
            _group: Some(group_permit),
            _lane: lane_permit,
        })
    }

    pub fn try_acquire_lane(
        &self,
        lane: QueueLane,
    ) -> Result<OwnedSemaphorePermit, TryAcquireError> {
        self.semaphore(lane).clone().try_acquire_owned()
    }

    pub fn available_permits(&self, lane: QueueLane) -> usize {
        self.semaphore(lane).available_permits()
    }

    pub fn web_capacity(&self) -> usize {
        self.web_capacity.load(Ordering::SeqCst)
    }

    /// Increase the live web-lane capacity without interrupting in-flight browser tasks.
    /// Decreases remain restart-only because Tokio permits already held by active work cannot be
    /// revoked safely.
    pub fn increase_web_capacity(&self, requested: usize) -> usize {
        let requested = requested.max(1);
        let current = self.web_capacity();
        if requested > current {
            self.web.add_permits(requested - current);
            self.web_capacity.store(requested, Ordering::SeqCst);
        }
        self.web_capacity()
    }

    fn semaphore(&self, lane: QueueLane) -> &Arc<Semaphore> {
        match lane {
            QueueLane::Web => &self.web,
            QueueLane::Nvidia => &self.nvidia,
        }
    }

    fn group_semaphore(&self, group_id: &str) -> Arc<Semaphore> {
        let mut groups = self
            .groups
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        groups.retain(|_, semaphore| semaphore.strong_count() > 0);
        if let Some(existing) = groups.get(group_id).and_then(Weak::upgrade) {
            return existing;
        }
        let semaphore = Arc::new(Semaphore::new(1));
        groups.insert(group_id.to_string(), Arc::downgrade(&semaphore));
        semaphore
    }

    async fn wait_for_submit_spacing(&self, last_started: Option<SystemTime>) {
        let Some(last_started) = last_started else {
            return;
        };
        if self.submit_marker.is_none() {
            if let Ok(remaining) =
                (last_started + self.backlog_spacing).duration_since(SystemTime::now())
            {
                sleep(remaining).await;
            }
            return;
        }
        loop {
            let marker = self.latest_submit_marker();
            let active = self.web.available_permits() < self.web_capacity();
            // The previous admitted task has not submitted yet. Keep this waiter outside the lane;
            // if that task exits pre-submit, no question interval needs to be enforced.
            if marker.is_none_or(|submitted| submitted < last_started) {
                if active {
                    sleep(Duration::from_secs(1)).await;
                    continue;
                }
                return;
            }
            let reference = marker
                .filter(|submitted| *submitted >= last_started)
                .unwrap_or(last_started);
            let due = reference + self.backlog_spacing;
            match due.duration_since(SystemTime::now()) {
                Ok(remaining) if !remaining.is_zero() => {
                    sleep(remaining.min(Duration::from_secs(5))).await;
                }
                _ => return,
            }
        }
    }

    fn latest_submit_marker(&self) -> Option<SystemTime> {
        let path = self.submit_marker.as_ref()?;
        read_submit_marker(path)
    }
}

fn read_submit_marker(path: &std::path::Path) -> Option<SystemTime> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let submitted = value.get("submitted_at")?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(submitted)
        .ok()
        .map(|value| value.with_timezone(&chrono::Utc).into())
}

async fn wait_for_no_external_checkpoint_runner() {
    // Bounded best-effort guard: avoid starting a daemon web run while an external
    // `checkpoint_chatgpt.py` *active* run (--checkpoint / --implement) is in flight.
    // F13: the old check grepped the bare string "checkpoint_chatgpt", which also
    // matched deferred-close sleepers (--close-owned-tab-after-delay, which linger
    // ~1h) and one-shot close helpers, so the "1 web run" guard mis-serialized.
    for _ in 0..3 {
        if external_checkpoint_runner_active().await {
            sleep(Duration::from_secs(1)).await;
        } else {
            return;
        }
    }
}

/// Enumerate full process command lines and report whether any represents an
/// *active* checkpoint_chatgpt run. `pgrep -f` yields only PIDs on macOS, so we
/// read full argv via `ps -axww -o command=` (`-ww` = untruncated, so the
/// distinguishing flag is always visible) and apply the pure predicate below.
/// Best-effort: if `ps` is unavailable we do not block.
async fn external_checkpoint_runner_active() -> bool {
    // Wrap the spawn+wait in a hard timeout: `Command::output().await` has no built-in
    // deadline, so a stuck `ps` would otherwise hang here forever while holding back the
    // web run (task stays queued, started_at:null, no permit consumed — exactly one of the
    // wedge signatures from the daemon-stuck incident). On timeout OR spawn error we fail
    // OPEN: this guard is only a best-effort courtesy serialization, never a correctness
    // gate, so "could not determine" must mean "do not block".
    let probe = process_list_command().output();
    let output = match timeout(PS_GUARD_TIMEOUT, probe).await {
        Ok(Ok(out)) => out,
        Ok(Err(_)) => return false,
        Err(_) => {
            warn!(timeout = ?PS_GUARD_TIMEOUT, "external-runner ps probe timed out; proceeding (fail-open)");
            return false;
        }
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(is_active_checkpoint_runner_line)
}

#[cfg(windows)]
fn process_list_command() -> Command {
    let mut cmd = Command::new("powershell.exe");
    cmd.arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-Command")
        .arg(
            "Get-CimInstance Win32_Process | \
             ForEach-Object { if ($_.CommandLine) { $_.CommandLine } }",
        );
    cmd
}

#[cfg(not(windows))]
fn process_list_command() -> Command {
    let mut cmd = Command::new("ps");
    cmd.arg("-axww").arg("-o").arg("command=");
    cmd
}

/// Pure predicate: does this process command line represent an *active*
/// checkpoint_chatgpt run that a daemon web run must serialize behind?
///
/// True only for `--checkpoint` / `--implement` invocations. The deferred-close
/// sleeper (`--close-owned-tab-after-delay`) and one-shot close helpers carry
/// neither flag, so they are excluded — and we additionally refuse any line
/// bearing the deferred-close flag as a defensive guard against a future
/// combined invocation.
fn is_active_checkpoint_runner_line(line: &str) -> bool {
    if !line.contains("checkpoint_chatgpt") {
        return false;
    }
    if line.contains("--close-owned-tab-after-delay") {
        return false;
    }
    line.contains("--checkpoint") || line.contains("--implement")
}

#[cfg(test)]
mod tests {
    use super::{is_active_checkpoint_runner_line, QueueLane, Scheduler};
    use crate::provider::ProviderKind;
    use std::sync::atomic::Ordering;
    use tokio::time::{sleep, Duration, Instant};

    #[test]
    fn active_checkpoint_run_matches_guard() {
        assert!(is_active_checkpoint_runner_line(
            "/usr/bin/python3 /path/checkpoint_chatgpt.py --checkpoint --attach a.md --background"
        ));
        assert!(is_active_checkpoint_runner_line(
            "python3 checkpoint_chatgpt.py --implement brief.md --out-dir /tmp/x"
        ));
    }

    #[test]
    fn deferred_close_sleeper_is_not_active() {
        // F13: the deferred-close sleeper lingers ~1h and must NOT block a web run.
        assert!(!is_active_checkpoint_runner_line(
            "python3 checkpoint_chatgpt.py --close-owned-tab-after-delay --close-delay-seconds 3600"
        ));
        // Defensive: even if a future invocation combined --checkpoint with the
        // deferred-close flag, the deferred-close flag wins (excluded).
        assert!(!is_active_checkpoint_runner_line(
            "python3 checkpoint_chatgpt.py --checkpoint --close-owned-tab-after-delay"
        ));
    }

    #[test]
    fn unrelated_or_bare_lines_do_not_match() {
        assert!(!is_active_checkpoint_runner_line(
            "python3 some_other_tool.py --checkpoint"
        ));
        // A bare checkpoint_chatgpt line with neither active flag (e.g. a one-shot
        // close helper or `--help`) must not serialize a web run.
        assert!(!is_active_checkpoint_runner_line(
            "python3 checkpoint_chatgpt.py --help"
        ));
        assert!(!is_active_checkpoint_runner_line(""));
        // grep for our own predicate source must not self-match in a process list.
        assert!(!is_active_checkpoint_runner_line(
            "rg checkpoint_chatgpt core/src/queue.rs"
        ));
    }

    #[test]
    fn provider_lanes_match_contention_domain() {
        assert_eq!(Scheduler::lane_for(ProviderKind::Chatgpt), QueueLane::Web);
        assert_eq!(Scheduler::lane_for(ProviderKind::Gemini), QueueLane::Web);
        assert_eq!(Scheduler::lane_for(ProviderKind::Nvidia), QueueLane::Nvidia);
    }

    #[test]
    fn separate_lanes_have_independent_caps() {
        let scheduler = Scheduler::new(1, 2);
        let web_permit = scheduler.try_acquire_lane(QueueLane::Web).unwrap();
        assert!(scheduler.try_acquire_lane(QueueLane::Web).is_err());
        let nvidia_one = scheduler.try_acquire_lane(QueueLane::Nvidia).unwrap();
        let nvidia_two = scheduler.try_acquire_lane(QueueLane::Nvidia).unwrap();
        assert!(scheduler.try_acquire_lane(QueueLane::Nvidia).is_err());
        drop(web_permit);
        drop(nvidia_one);
        drop(nvidia_two);
        assert_eq!(scheduler.available_permits(QueueLane::Web), 1);
        assert_eq!(scheduler.available_permits(QueueLane::Nvidia), 2);
    }

    #[test]
    fn live_web_capacity_can_increase_without_revoking_active_permits() {
        let scheduler = Scheduler::new(3, 1);
        let held = scheduler.try_acquire_lane(QueueLane::Web).unwrap();
        assert_eq!(scheduler.web_capacity(), 3);
        assert_eq!(scheduler.available_permits(QueueLane::Web), 2);

        assert_eq!(scheduler.increase_web_capacity(10), 10);
        assert_eq!(scheduler.web_capacity(), 10);
        assert_eq!(scheduler.available_permits(QueueLane::Web), 9);

        assert_eq!(scheduler.increase_web_capacity(4), 10);
        drop(held);
        assert_eq!(scheduler.available_permits(QueueLane::Web), 10);
    }

    #[tokio::test]
    async fn queued_web_question_is_paced_without_preacquiring_the_lane() {
        let spacing = Duration::from_millis(300);
        let scheduler = Scheduler::with_backlog_spacing(1, 1, spacing);
        let first = scheduler
            .acquire_for_provider_group(ProviderKind::Chatgpt, "workflow-a")
            .await
            .unwrap();
        let queued = scheduler.clone();
        let started = Instant::now();
        let second = tokio::spawn(async move {
            queued
                .acquire_for_provider_group(ProviderKind::Chatgpt, "workflow-b")
                .await
                .unwrap()
        });
        for _ in 0..100 {
            if scheduler.web_waiters.load(Ordering::SeqCst) > 0 {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(scheduler.web_waiters.load(Ordering::SeqCst), 1);
        sleep(Duration::from_millis(10)).await;
        drop(first);
        let second = second.await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(250));
        drop(second);
    }
}
