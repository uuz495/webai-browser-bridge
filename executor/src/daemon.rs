use crate::http::{self, HelperError};
use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

pub const DAEMON_LABEL: &str = "com.suwen.webai-dispatch";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchdJobState {
    Absent,
    Loaded,
    Running,
}

fn launchd_job_state(status_ok: bool, output: &str) -> LaunchdJobState {
    if !status_ok {
        LaunchdJobState::Absent
    } else if output.lines().any(|line| line.trim() == "state = running") {
        LaunchdJobState::Running
    } else {
        LaunchdJobState::Loaded
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadyProbe {
    Ready,
    NotReady,
    ConnectionRefused,
}

pub trait DaemonControl {
    fn start_managed_daemon(&self) -> Result<(), HelperError>;
    fn probe(&self) -> ReadyProbe;
}

pub struct ColdstartBudget {
    pub interval: Duration,
    pub total: Duration,
    pub max_attempts: u32,
}

impl Default for ColdstartBudget {
    fn default() -> Self {
        Self {
            interval: Duration::from_millis(500),
            total: Duration::from_secs(30),
            max_attempts: 60,
        }
    }
}

fn executor_unavailable() -> HelperError {
    HelperError::new(
        "executor temporarily unavailable; retry shortly",
        "executor-unavailable",
    )
}

fn wait_until_ready(
    control: &dyn DaemonControl,
    budget: ColdstartBudget,
    sleep: impl Fn(Duration),
    clock: impl Fn() -> Instant,
) -> Result<(), HelperError> {
    let start = clock();
    let mut attempts = 0;
    loop {
        if control.probe() == ReadyProbe::Ready {
            return Ok(());
        }
        if attempts >= budget.max_attempts || clock().duration_since(start) >= budget.total {
            return Err(executor_unavailable());
        }
        sleep(budget.interval);
        attempts += 1;
    }
}

pub fn coldstart_and_wait(
    control: &dyn DaemonControl,
    budget: ColdstartBudget,
) -> Result<(), HelperError> {
    // A submit can lose a race with launchd startup and observe ECONNREFUSED immediately before the
    // resident daemon becomes ready. Re-probe before touching launchd so that race never kickstarts
    // an already-running service or changes its macOS privacy identity.
    if control.probe() == ReadyProbe::Ready {
        return Ok(());
    }
    let _ = control.start_managed_daemon();
    wait_until_ready(control, budget, thread::sleep, Instant::now)
}

pub fn submit_with_coldstart<F>(
    mut submit_fn: F,
    control: &dyn DaemonControl,
    budget: ColdstartBudget,
) -> Result<Value, HelperError>
where
    F: FnMut() -> Result<Value, HelperError>,
{
    match submit_fn() {
        Ok(value) => Ok(value),
        Err(err) if http::is_connection_refused(&err) => {
            coldstart_and_wait(control, budget)?;
            submit_fn().map_err(|retry_err| {
                if http::is_connection_refused(&retry_err) {
                    executor_unavailable()
                } else {
                    retry_err
                }
            })
        }
        Err(err) => Err(err),
    }
}

pub struct LaunchdControl {
    base_url: String,
    uid: String,
    plist: PathBuf,
}

impl LaunchdControl {
    pub fn new(base_url: &str) -> Self {
        let uid = Command::new("/usr/bin/id")
            .arg("-u")
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .unwrap_or_default();
        let plist = std::env::var("HOME")
            .map(|home| {
                PathBuf::from(home)
                    .join("Library/LaunchAgents")
                    .join(format!("{DAEMON_LABEL}.plist"))
            })
            .unwrap_or_default();
        Self {
            base_url: base_url.to_string(),
            uid,
            plist,
        }
    }
}

impl DaemonControl for LaunchdControl {
    fn start_managed_daemon(&self) -> Result<(), HelperError> {
        let domain = format!("gui/{}", self.uid);
        let target = format!("{domain}/{DAEMON_LABEL}");
        let printed = Command::new("launchctl")
            .arg("print")
            .arg(&target)
            .output()
            .map_err(|_| executor_unavailable())?;
        let state = launchd_job_state(
            printed.status.success(),
            &String::from_utf8_lossy(&printed.stdout),
        );
        if state == LaunchdJobState::Running {
            return Ok(());
        }

        if state == LaunchdJobState::Absent {
            let bootstrapped = Command::new("launchctl")
                .arg("bootstrap")
                .arg(&domain)
                .arg(&self.plist)
                .output()
                .map_err(|_| executor_unavailable())?;
            if !bootstrapped.status.success() {
                // Another helper may have bootstrapped the same resident job concurrently. Accept
                // only a fresh proof that the label now exists; all other failures remain closed.
                let raced = Command::new("launchctl")
                    .arg("print")
                    .arg(&target)
                    .output()
                    .map_err(|_| executor_unavailable())?;
                if launchd_job_state(
                    raced.status.success(),
                    &String::from_utf8_lossy(&raced.stdout),
                ) == LaunchdJobState::Absent
                {
                    return Err(executor_unavailable());
                }
            }
        }

        // Deliberately omit `-k`: ordinary helper calls may start a loaded-but-stopped job, but
        // cannot terminate or replace a resident Core. Explicit deployment owns restarts.
        let kicked = Command::new("launchctl")
            .arg("kickstart")
            .arg(&target)
            .output()
            .map_err(|_| executor_unavailable())?;
        if !kicked.status.success() {
            return Err(executor_unavailable());
        }
        Ok(())
    }

    fn probe(&self) -> ReadyProbe {
        http::readyz(&self.base_url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    struct FakeControl {
        script: RefCell<Vec<ReadyProbe>>,
        starts: Cell<usize>,
        fail_start: bool,
    }

    impl FakeControl {
        fn new(mut script: Vec<ReadyProbe>) -> Self {
            script.reverse();
            Self {
                script: RefCell::new(script),
                starts: Cell::new(0),
                fail_start: false,
            }
        }

        fn with_start_error(mut script: Vec<ReadyProbe>) -> Self {
            script.reverse();
            Self {
                script: RefCell::new(script),
                starts: Cell::new(0),
                fail_start: true,
            }
        }
    }

    impl DaemonControl for FakeControl {
        fn start_managed_daemon(&self) -> Result<(), HelperError> {
            self.starts.set(self.starts.get() + 1);
            if self.fail_start {
                Err(HelperError::new("ignored", "ignored"))
            } else {
                Ok(())
            }
        }

        fn probe(&self) -> ReadyProbe {
            self.script
                .borrow_mut()
                .pop()
                .unwrap_or(ReadyProbe::NotReady)
        }
    }

    fn budget(max_attempts: u32) -> ColdstartBudget {
        ColdstartBudget {
            interval: Duration::from_millis(1),
            total: Duration::from_secs(30),
            max_attempts,
        }
    }

    fn connection_refused() -> HelperError {
        HelperError::new("daemon connection failed", "daemon-unreachable")
    }

    #[test]
    fn wait_until_ready_returns_ok_when_initially_ready() {
        let control = FakeControl::new(vec![ReadyProbe::Ready]);
        let now = Instant::now();
        wait_until_ready(&control, budget(1), |_| {}, || now).expect("ready");
    }

    #[test]
    fn wait_until_ready_retries_until_ready() {
        let control = FakeControl::new(vec![
            ReadyProbe::ConnectionRefused,
            ReadyProbe::ConnectionRefused,
            ReadyProbe::NotReady,
            ReadyProbe::Ready,
        ]);
        let now = Instant::now();
        wait_until_ready(&control, budget(5), |_| {}, || now).expect("ready after retries");
    }

    #[test]
    fn wait_until_ready_errors_at_attempt_cap() {
        let control = FakeControl::new(vec![
            ReadyProbe::NotReady,
            ReadyProbe::NotReady,
            ReadyProbe::NotReady,
        ]);
        let now = Instant::now();
        let err = wait_until_ready(&control, budget(2), |_| {}, || now).unwrap_err();
        assert_eq!(err.kind, "executor-unavailable");
    }

    #[test]
    fn wait_until_ready_errors_at_wall_clock_cap() {
        let control = FakeControl::new(vec![ReadyProbe::NotReady, ReadyProbe::NotReady]);
        let start = Instant::now();
        let ticks = Cell::new(0_u64);
        let clock = || {
            let tick = ticks.get();
            ticks.set(tick + 1);
            start + Duration::from_secs(tick * 10)
        };
        let err = wait_until_ready(
            &control,
            ColdstartBudget {
                interval: Duration::from_millis(1),
                total: Duration::from_secs(1),
                max_attempts: 60,
            },
            |_| {},
            clock,
        )
        .unwrap_err();
        assert_eq!(err.kind, "executor-unavailable");
    }

    #[test]
    fn coldstart_and_wait_reuses_a_daemon_that_won_the_startup_race() {
        let control = FakeControl::with_start_error(vec![ReadyProbe::Ready]);
        coldstart_and_wait(&control, budget(1)).expect("ready despite start error");
        assert_eq!(control.starts.get(), 0);
    }

    #[test]
    fn coldstart_and_wait_starts_a_daemon_only_after_a_failed_reprobe() {
        let control = FakeControl::new(vec![ReadyProbe::ConnectionRefused, ReadyProbe::Ready]);
        coldstart_and_wait(&control, budget(1)).expect("ready after managed start");
        assert_eq!(control.starts.get(), 1);
    }

    #[test]
    fn submit_with_coldstart_ok_first_never_starts() {
        let control = FakeControl::new(vec![ReadyProbe::Ready]);
        let value =
            submit_with_coldstart(|| Ok(serde_json::json!({"ok": true})), &control, budget(1))
                .expect("submit ok");
        assert_eq!(value["ok"].as_bool(), Some(true));
        assert_eq!(control.starts.get(), 0);
    }

    #[test]
    fn submit_with_coldstart_retries_after_connection_refused() {
        let control = FakeControl::new(vec![ReadyProbe::ConnectionRefused, ReadyProbe::Ready]);
        let calls = Cell::new(0);
        let value = submit_with_coldstart(
            || {
                let call = calls.get();
                calls.set(call + 1);
                if call == 0 {
                    Err(connection_refused())
                } else {
                    Ok(serde_json::json!({"ok": true}))
                }
            },
            &control,
            budget(1),
        )
        .expect("retry ok");
        assert_eq!(value["ok"].as_bool(), Some(true));
        assert_eq!(calls.get(), 2);
        assert_eq!(control.starts.get(), 1);
    }

    #[test]
    fn submit_with_coldstart_reuses_a_daemon_that_becomes_ready_after_refusal() {
        let control = FakeControl::new(vec![ReadyProbe::Ready]);
        let calls = Cell::new(0);
        let value = submit_with_coldstart(
            || {
                let call = calls.get();
                calls.set(call + 1);
                if call == 0 {
                    Err(connection_refused())
                } else {
                    Ok(serde_json::json!({"ok": true}))
                }
            },
            &control,
            budget(1),
        )
        .expect("retry ok");
        assert_eq!(value["ok"].as_bool(), Some(true));
        assert_eq!(control.starts.get(), 0);
    }

    #[test]
    fn submit_with_coldstart_maps_retry_connection_refused() {
        let control = FakeControl::new(vec![ReadyProbe::ConnectionRefused, ReadyProbe::Ready]);
        let err =
            submit_with_coldstart(|| Err(connection_refused()), &control, budget(1)).unwrap_err();
        assert_eq!(err.kind, "executor-unavailable");
        assert_eq!(control.starts.get(), 1);
    }

    #[test]
    fn submit_with_coldstart_propagates_non_connection_error() {
        let control = FakeControl::new(vec![ReadyProbe::Ready]);
        let err = submit_with_coldstart(
            || Err(HelperError::new("workflow lease required", "lease-missing")),
            &control,
            budget(1),
        )
        .unwrap_err();
        assert_eq!(err.kind, "lease-missing");
        assert_eq!(err.message, "workflow lease required");
        assert_eq!(control.starts.get(), 0);
    }

    #[test]
    fn executor_unavailable_message_is_sanitized() {
        let err = executor_unavailable();
        for needle in [
            "127.0.0.1",
            "8766",
            "/v1/",
            "/readyz",
            "/healthz",
            "launchctl",
            "com.suwen.webai-dispatch",
            "queue",
            "scripts/",
        ] {
            assert!(!err.message.contains(needle));
        }
    }

    #[test]
    fn launchd_state_requires_an_exact_running_state() {
        assert_eq!(launchd_job_state(false, ""), LaunchdJobState::Absent);
        assert_eq!(
            launchd_job_state(true, "state = spawn scheduled\n"),
            LaunchdJobState::Loaded
        );
        assert_eq!(
            launchd_job_state(true, "state = running\npid = 42\n"),
            LaunchdJobState::Running
        );
        assert_eq!(
            launchd_job_state(true, "message = state = running later\n"),
            LaunchdJobState::Loaded
        );
    }
}
