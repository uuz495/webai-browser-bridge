use crate::archive_digest::{digest_path, PathDigest};
use crate::config::AppConfig;
use crate::provider::ProviderKind;
use crate::registry::{NewArchiveOutboxEntry, Registry, RegistryError, TabReclaimClaim};
use crate::session::{SessionRecord, SessionState, TabState, TaskOutcome};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
#[cfg(not(windows))]
use std::fs::File;
#[cfg(windows)]
use std::fs::OpenOptions;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
#[cfg(test)]
use tokio::sync::Notify;
use uuid::Uuid;

const CDP_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const REAP_OUTBOX_OPERATION: &str = "reap";

const SESSION_ARTIFACTS: &[&str] = &[
    "reply.md",
    "downloads",
    "warnings.jsonl",
    "opened-tab.json",
    "status.json",
];

#[derive(Debug, thiserror::Error)]
pub enum ReaperError {
    #[error("registry error: {0}")]
    Registry(#[from] RegistryError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("cdp /json returned status {0}")]
    CdpStatus(u16),
    #[error("invalid archive path component: {0}")]
    InvalidArchivePath(String),
    #[error("conflicting root tab ownership on CDP {cdp_port} for nonce {nonce}: {first_task_id} and {second_task_id}")]
    ConflictingTabOwnership {
        cdp_port: u16,
        nonce: String,
        first_task_id: String,
        second_task_id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReapReport {
    pub task_id: String,
    pub archived: bool,
    pub closed_owned_tab: bool,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReapSweepReport {
    pub considered: usize,
    pub selected: usize,
    pub reports: Vec<ReapReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabReclaimReport {
    pub task_id: String,
    pub closed_owned_tab: bool,
    pub tab_state: TabState,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabSweepReport {
    pub considered: usize,
    pub selected: usize,
    pub reports: Vec<TabReclaimReport>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveCdpTab {
    pub id: Option<String>,
    pub url: String,
    pub title: Option<String>,
    pub cdp_port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrphanTabRef {
    pub nonce: String,
    pub target_id: Option<String>,
    pub url: String,
    pub title: Option<String>,
    pub cdp_port: u16,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrphanTabClassification {
    pub ours_to_close: Vec<OrphanTabRef>,
    pub retained_known: Vec<OrphanTabRef>,
    pub unknown_reported: Vec<OrphanTabRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrphanTabCloseReport {
    pub task_id: String,
    pub nonce: String,
    pub closed_owned_tab: bool,
    pub tab_state: TabState,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrphanTabSweepReport {
    pub live_tabs: usize,
    pub ours_to_close: usize,
    pub retained_known: usize,
    pub unknown_reported: usize,
    pub reports: Vec<OrphanTabCloseReport>,
}

#[derive(Debug, Clone)]
pub struct Reaper {
    registry: Arc<Registry>,
    archive_dir: PathBuf,
    archive_instance: Arc<str>,
    archive_sync: Arc<dyn ArchiveSync>,
    retention: ReaperRetentionPolicy,
    tab_reclaim: Duration,
    tab_followup_grace: Duration,
    browser_cdp_ports: Vec<u16>,
    #[cfg(test)]
    archive_claim_hook: Option<Arc<ArchiveClaimTestHook>>,
}

#[cfg(test)]
#[derive(Debug, Default)]
struct ArchiveClaimTestHook {
    claimed: Notify,
    release: Notify,
}

struct ArchiveClaimGuard {
    registry: Arc<Registry>,
    task_id: String,
    operation: String,
    owner_token: String,
    active: bool,
}

impl ArchiveClaimGuard {
    fn owner_token(&self) -> &str {
        &self.owner_token
    }

    fn complete_outbox(mut self) -> Result<(), ReaperError> {
        self.registry.complete_archive_outbox_claimed(
            &self.task_id,
            &self.operation,
            &self.owner_token,
        )?;
        self.active = false;
        Ok(())
    }

    fn release(mut self) -> Result<(), ReaperError> {
        if !self.registry.release_archive_operation(
            &self.task_id,
            &self.operation,
            &self.owner_token,
        )? {
            return Err(RegistryError::ArchiveClaimLost {
                task_id: self.task_id.clone(),
                operation: self.operation.clone(),
            }
            .into());
        }
        self.active = false;
        Ok(())
    }
}

impl Drop for ArchiveClaimGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = self.registry.release_archive_operation(
                &self.task_id,
                &self.operation,
                &self.owner_token,
            );
        }
    }
}

impl Reaper {
    pub fn new(registry: Arc<Registry>, config: &AppConfig) -> Self {
        let mut browser_cdp_ports = vec![config.providers.browser_cdp_port];
        if let Some(fallback) = config.providers.browser_fallback_cdp_port {
            if !browser_cdp_ports.contains(&fallback) {
                browser_cdp_ports.push(fallback);
            }
        }
        Self {
            registry,
            archive_dir: config.storage.archive_dir.clone(),
            archive_instance: Arc::from(format!("reaper-{}", Uuid::new_v4().simple())),
            archive_sync: Arc::new(OsArchiveSync),
            retention: ReaperRetentionPolicy {
                finished_keep: config.retention.finished_keep,
                finished_ttl: Duration::from_secs(
                    config.retention.finished_ttl_hours.saturating_mul(3600),
                ),
                error_ttl: Duration::from_secs(
                    config.retention.error_ttl_hours.saturating_mul(3600),
                ),
            },
            tab_reclaim: Duration::from_secs(
                config.retention.tab_reclaim_minutes.saturating_mul(60),
            ),
            tab_followup_grace: Duration::from_secs(
                config
                    .retention
                    .tab_followup_grace_minutes
                    .saturating_mul(60),
            ),
            browser_cdp_ports,
            #[cfg(test)]
            archive_claim_hook: None,
        }
    }

    #[cfg(test)]
    fn with_archive_claim_hook(mut self, hook: Arc<ArchiveClaimTestHook>) -> Self {
        self.archive_claim_hook = Some(hook);
        self
    }

    #[cfg(test)]
    fn with_archive_sync(mut self, sync: Arc<dyn ArchiveSync>) -> Self {
        self.archive_sync = sync;
        self
    }

    fn claim_archive_operation(
        &self,
        task_id: &str,
        operation: &str,
        takeover_other_instance: bool,
    ) -> Result<Option<ArchiveClaimGuard>, ReaperError> {
        let owner_token = format!("archive-{}", Uuid::new_v4().simple());
        if !self.registry.claim_archive_operation(
            task_id,
            operation,
            &self.archive_instance,
            &owner_token,
            takeover_other_instance,
        )? {
            return Ok(None);
        }
        Ok(Some(ArchiveClaimGuard {
            registry: self.registry.clone(),
            task_id: task_id.to_string(),
            operation: operation.to_string(),
            owner_token,
            active: true,
        }))
    }

    pub async fn confirm_done(&self, task_id: &str) -> Result<ReapReport, ReaperError> {
        let mut session = self.registry.get(task_id)?;
        if session.state == SessionState::Reaped {
            return Ok(ReapReport {
                task_id: session.id,
                archived: false,
                closed_owned_tab: false,
                note: "session was already reaped".to_string(),
            });
        }
        let Some(archive_claim) =
            self.claim_archive_operation(&session.id, REAP_OUTBOX_OPERATION, false)?
        else {
            return Ok(ReapReport {
                task_id: session.id,
                archived: false,
                closed_owned_tab: false,
                note: "archive operation is already owned by another reaper invocation; deferring"
                    .to_string(),
            });
        };
        #[cfg(test)]
        if let Some(hook) = self.archive_claim_hook.as_ref() {
            hook.claimed.notify_one();
            hook.release.notified().await;
        }
        // CLOSE-TIME ATOMIC CLAIM (Stage M review fix, findings 1 & 2): never reap/close a parent whose
        // kept-open tab is being driven by an accepted, in-flight follow-up — AND do the re-check + a
        // tab-state flip in ONE critical section, so a follow-up accepted AFTER the check but BEFORE the
        // async close below cannot slip in. `begin_tab_reclaim` flips `Open -> Reclaiming` under the
        // registry lock; because `accept_followup` requires `Open` under the SAME lock, once we hold the
        // claim no follow-up can be accepted against this tab, so the close below can't race one. The
        // old code checked `has_active_followup_child` once here and then `await`ed the close later,
        // leaving exactly that gap. `confirm_done` is a DIRECT reap, so it defers only on an active
        // child (no deadline gate): the post-timeout cleanup path arms a FUTURE tab deadline as a sweep
        // safety-net yet still wants this inline close to proceed now.
        match self.registry.begin_tab_reclaim(&session.id, |_| None)? {
            TabReclaimClaim::Blocked { record, reason } => {
                return Ok(ReapReport {
                    task_id: record.id,
                    archived: false,
                    closed_owned_tab: false,
                    note: reason,
                });
            }
            TabReclaimClaim::Claimed(record) | TabReclaimClaim::NoOpenTab(record) => {
                session = record;
            }
        }
        if matches!(session.state, SessionState::Done | SessionState::Error) {
            session = self.registry.mark_confirmed(&session.id)?;
        } else if session.state != SessionState::Confirmed {
            self.registry.mark_confirmed(&session.id)?;
            session = self.registry.get(&session.id)?;
        }

        let archive_result =
            copy_verify_session_artifacts(&session, &self.archive_dir, self.archive_sync.as_ref())?;
        let close_result = self.close_owned_tab_if_needed(&session).await;
        if session.provider.is_web()
            && session.parent_task_id.is_none()
            && !close_result.completed()
        {
            let mut notes = archive_result.notes;
            notes.push(close_result.note);
            return Ok(ReapReport {
                task_id: session.id,
                archived: false,
                closed_owned_tab: false,
                note: notes.join("; "),
            });
        }
        if session.provider.is_web() && session.parent_task_id.is_none() {
            session = self
                .registry
                .set_tab_state(&session.id, TabState::Reclaimed)?;
        }
        if archive_result.records.is_empty() {
            self.registry.mark_reaped(&session.id)?;
            archive_claim.release()?;
        } else {
            let outbox_records = archive_result
                .records
                .iter()
                .map(|record| NewArchiveOutboxEntry {
                    kind: "reap".to_string(),
                    source_path: record.source.to_string_lossy().to_string(),
                    archived_path: record.archived.to_string_lossy().to_string(),
                    content_bytes: record.digest.content_bytes,
                    sha256: record.digest.sha256.clone(),
                })
                .collect::<Vec<_>>();
            self.registry.prepare_archive_outbox_claimed(
                &session.id,
                REAP_OUTBOX_OPERATION,
                &outbox_records,
                archive_claim.owner_token(),
            )?;
            self.registry.commit_archive_outbox_claimed(
                &session.id,
                REAP_OUTBOX_OPERATION,
                true,
                archive_claim.owner_token(),
            )?;
            remove_archived_sources_with_sync(&archive_result.sources, self.archive_sync.as_ref())?;
            archive_claim.complete_outbox()?;
        }

        let mut notes = archive_result.notes;
        notes.push(close_result.note);
        Ok(ReapReport {
            task_id: session.id,
            archived: archive_result.archived,
            closed_owned_tab: close_result.closed,
            note: notes
                .into_iter()
                .filter(|note| !note.is_empty())
                .collect::<Vec<_>>()
                .join("; "),
        })
    }

    /// Resume archive operations interrupted after verified copy. No source is removed until the
    /// artifact index (and Reaped state for session archives) is committed in SQLite.
    pub fn recover_archive_outbox(&self) -> Result<usize, ReaperError> {
        let entries = self.registry.list_archive_outbox()?;
        let mut groups = BTreeMap::<(String, String), Vec<_>>::new();
        for entry in entries {
            groups
                .entry((entry.task_id.clone(), entry.operation.clone()))
                .or_default()
                .push(entry);
        }
        for operation in self.registry.list_archive_operations()? {
            let key = (operation.task_id.clone(), operation.operation.clone());
            if operation.owner_instance != self.archive_instance.as_ref()
                && !groups.contains_key(&key)
            {
                if let Some(claim) =
                    self.claim_archive_operation(&operation.task_id, &operation.operation, true)?
                {
                    claim.release()?;
                }
            }
        }
        let mut recovered = 0usize;
        for ((task_id, operation), entries) in groups {
            let archive_claim = if operation == REAP_OUTBOX_OPERATION {
                let Some(claim) = self.claim_archive_operation(&task_id, &operation, true)? else {
                    continue;
                };
                Some(claim)
            } else {
                None
            };
            for entry in &entries {
                let archived = PathBuf::from(&entry.archived_path);
                if !archived.exists() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!(
                            "archive outbox destination is missing for task {task_id}: {}",
                            archived.display()
                        ),
                    )
                    .into());
                }
                let archived_digest = digest_path(&archived)?;
                if archived_digest.content_bytes != entry.content_bytes
                    || archived_digest.sha256 != entry.sha256
                {
                    return Err(std::io::Error::other(format!(
                        "archive outbox destination digest mismatch for task {task_id}: {}",
                        archived.display()
                    ))
                    .into());
                }
                let source = PathBuf::from(&entry.source_path);
                if source.exists() {
                    let source_digest = digest_path(&source)?;
                    if source_digest.content_bytes != entry.content_bytes
                        || source_digest.sha256 != entry.sha256
                    {
                        return Err(std::io::Error::other(format!(
                            "archive outbox source digest mismatch for task {task_id}: {}",
                            source.display()
                        ))
                        .into());
                    }
                }
            }
            if entries.iter().any(|entry| entry.phase != "committed") {
                if let Some(claim) = archive_claim.as_ref() {
                    self.registry.commit_archive_outbox_claimed(
                        &task_id,
                        &operation,
                        true,
                        claim.owner_token(),
                    )?;
                } else {
                    self.registry
                        .commit_archive_outbox(&task_id, &operation, false)?;
                }
            }
            let sources = entries
                .iter()
                .map(|entry| PathBuf::from(&entry.source_path))
                .collect::<Vec<_>>();
            remove_archived_sources_with_sync(&sources, self.archive_sync.as_ref())?;
            if let Some(claim) = archive_claim {
                claim.complete_outbox()?;
            } else {
                self.registry
                    .complete_archive_outbox(&task_id, &operation)?;
            }
            recovered = recovered.saturating_add(1);
        }
        Ok(recovered)
    }

    /// Close a cancelled root's recorded browser tab before Core exposes terminal cancellation.
    /// The runner has already stopped, so no follow-up can race this direct ownership check.
    pub async fn close_for_cancellation(&self, task_id: &str) -> Result<bool, ReaperError> {
        let session = self.registry.get(task_id)?;
        if !session.provider.is_web()
            || session.parent_task_id.is_some()
            || !matches!(session.tab_state, TabState::Open | TabState::Reclaiming)
        {
            return Ok(true);
        }
        let Some(out_dir) = session.out_dir.as_ref().map(PathBuf::from) else {
            self.registry.set_tab_state(task_id, TabState::Reclaimed)?;
            return Ok(true);
        };
        if !out_dir.join("opened-tab.json").is_file() {
            // `tab_state=Open` is armed before runner launch. Once process termination is verified,
            // no evidence file means there is no identified owned target left to close.
            self.registry.set_tab_state(task_id, TabState::Reclaimed)?;
            return Ok(true);
        }
        let close = self.close_owned_tab_by_recorded_nonce(&out_dir).await?;
        if close.completed() {
            self.registry.set_tab_state(task_id, TabState::Reclaimed)?;
            Ok(true)
        } else {
            self.registry.set_tab_state(task_id, TabState::Reclaiming)?;
            Ok(false)
        }
    }

    pub async fn sweep_retention(&self) -> Result<ReapSweepReport, ReaperError> {
        let mut sessions = Vec::new();
        for state in [
            SessionState::Cancelled,
            SessionState::Done,
            SessionState::Error,
            SessionState::Confirmed,
        ] {
            sessions.extend(self.registry.list(10_000, None, Some(state))?);
        }
        let selected =
            select_retention_reap_candidates(&sessions, self.retention, SystemTime::now());
        let mut reports = Vec::new();
        for task_id in &selected {
            match self.confirm_done(task_id).await {
                Ok(report) => reports.push(report),
                Err(err) => reports.push(ReapReport {
                    task_id: task_id.clone(),
                    archived: false,
                    closed_owned_tab: false,
                    note: format!("retention reap failed: {err}"),
                }),
            }
        }
        Ok(ReapSweepReport {
            considered: sessions.len(),
            selected: selected.len(),
            reports,
        })
    }

    pub async fn sweep_tabs(&self) -> Result<TabSweepReport, ReaperError> {
        let sessions = self.terminal_sessions_for_tab_work()?;
        let selected = select_tab_reclaim_candidates(
            &sessions,
            SystemTime::now(),
            self.tab_reclaim,
            self.tab_followup_grace,
        );

        let mut reports = Vec::new();
        for task_id in &selected {
            // CLOSE-TIME ATOMIC CLAIM (Stage M review fix, findings 1 & 2): `selected` is a SNAPSHOT
            // taken before this loop. Between selection and now, a follow-up may have been accepted
            // against this parent — atomically extending its tab deadline AND creating an active child.
            // `begin_tab_reclaim` re-checks the CURRENT row + active-child set UNDER the registry lock
            // and, when still eligible, flips `Open -> Reclaiming` in the same critical section. Because
            // `accept_followup` requires `Open` under the same lock, this flip makes any concurrent (or
            // later) accept reject — so the async `close_owned_tab_if_needed` below cannot race a
            // freshly-accepted follow-up. The `extra_block` honors a deadline pushed past `now` after
            // selection (a follow-up/keep-open reset that the stale snapshot missed).
            let claim = self
                .registry
                .begin_tab_reclaim(task_id, deadline_extended_block_reason)?;
            let session = match claim {
                TabReclaimClaim::Blocked { record, reason } => {
                    reports.push(TabReclaimReport {
                        task_id: record.id,
                        closed_owned_tab: false,
                        tab_state: record.tab_state,
                        note: reason,
                    });
                    continue;
                }
                TabReclaimClaim::NoOpenTab(record) => {
                    // The tab left `Open`/`Reclaiming` between selection and the claim (another path
                    // reclaimed it, or it is no longer terminal). Nothing to reclaim here.
                    reports.push(TabReclaimReport {
                        task_id: record.id,
                        closed_owned_tab: false,
                        tab_state: record.tab_state,
                        note: "close-time recheck: tab no longer eligible for reclaim; skipping"
                            .to_string(),
                    });
                    continue;
                }
                TabReclaimClaim::Claimed(record) => record,
            };
            let close_result = self.close_owned_tab_if_needed(&session).await;
            let updated = if close_result.completed() {
                self.registry
                    .set_tab_state(&session.id, TabState::Reclaimed)?
            } else {
                self.registry.get(&session.id)?
            };
            reports.push(TabReclaimReport {
                task_id: session.id,
                closed_owned_tab: close_result.closed,
                tab_state: updated.tab_state,
                note: close_result.note,
            });
        }

        Ok(TabSweepReport {
            considered: sessions.len(),
            selected: selected.len(),
            reports,
        })
    }

    pub async fn sweep_orphan_tabs(&self) -> Result<OrphanTabSweepReport, ReaperError> {
        let mut live_tabs = Vec::new();
        let mut successful_ports = 0usize;
        let mut last_error = None;
        for port in &self.browser_cdp_ports {
            match self.read_live_cdp_tabs(*port).await {
                Ok(mut tabs) => {
                    successful_ports += 1;
                    live_tabs.append(&mut tabs);
                }
                Err(err) => last_error = Some(err),
            }
        }
        if successful_ports == 0 {
            return Err(last_error.unwrap_or(ReaperError::CdpStatus(0)));
        }
        let sessions = self.terminal_sessions_for_tab_work()?;
        let known_tabs =
            known_owned_tab_nonces(&sessions, &self.archive_dir, self.browser_cdp_ports[0])?;
        let known_nonces = known_tabs.keys().cloned().collect::<BTreeSet<_>>();
        let now = SystemTime::now();
        let reclaimable_nonces = known_tabs
            .iter()
            .filter_map(|(key, owner)| {
                let session = self.registry.get(&owner.task_id).ok()?;
                orphan_owner_requires_close(
                    &session,
                    now,
                    self.tab_reclaim,
                    self.tab_followup_grace,
                )
                .then_some(key.clone())
            })
            .collect::<BTreeSet<_>>();
        let classification = classify_orphan_tabs(&live_tabs, &known_nonces, &reclaimable_nonces);

        let mut reports = Vec::new();
        for owned in &classification.ours_to_close {
            let Some(owner) = known_tabs.get(&(owned.cdp_port, owned.nonce.clone())) else {
                continue;
            };
            let session = self.registry.get(&owner.task_id)?;
            let session = if matches!(session.tab_state, TabState::Open | TabState::Reclaiming) {
                match self.registry.begin_tab_reclaim(&session.id, |record| {
                    (record.tab_state == TabState::Open)
                        .then(|| deadline_extended_block_reason(record))
                        .flatten()
                })? {
                    TabReclaimClaim::Blocked { record, reason } => {
                        reports.push(OrphanTabCloseReport {
                            task_id: record.id,
                            nonce: owned.nonce.clone(),
                            closed_owned_tab: false,
                            tab_state: record.tab_state,
                            note: reason,
                        });
                        continue;
                    }
                    TabReclaimClaim::Claimed(record) | TabReclaimClaim::NoOpenTab(record) => record,
                }
            } else {
                self.registry
                    .set_tab_state(&session.id, TabState::Orphaned)?
            };
            let mut close_session = session.clone();
            close_session.out_dir = Some(owner.close_out_dir.to_string_lossy().to_string());
            let close_result = self.close_owned_tab_if_needed(&close_session).await;
            let final_state = if close_result.completed() {
                TabState::Closed
            } else {
                TabState::Orphaned
            };
            let updated = self.registry.set_tab_state(&session.id, final_state)?;
            reports.push(OrphanTabCloseReport {
                task_id: session.id,
                nonce: owned.nonce.clone(),
                closed_owned_tab: close_result.closed,
                tab_state: updated.tab_state,
                note: close_result.note,
            });
        }

        Ok(OrphanTabSweepReport {
            live_tabs: live_tabs.len(),
            ours_to_close: classification.ours_to_close.len(),
            retained_known: classification.retained_known.len(),
            unknown_reported: classification.unknown_reported.len(),
            reports,
        })
    }

    async fn read_live_cdp_tabs(&self, cdp_port: u16) -> Result<Vec<LiveCdpTab>, ReaperError> {
        let client = reqwest::Client::builder()
            .timeout(CDP_REQUEST_TIMEOUT)
            .build()?;
        let response = client
            .get(format!("http://127.0.0.1:{cdp_port}/json"))
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(ReaperError::CdpStatus(response.status().as_u16()));
        }
        let tabs = response.json::<Vec<CdpTabWire>>().await?;
        Ok(tabs
            .into_iter()
            .filter(|tab| {
                tab.kind
                    .as_deref()
                    .map(|kind| kind == "page")
                    .unwrap_or(true)
            })
            .filter_map(|tab| {
                tab.url.map(|url| LiveCdpTab {
                    id: tab.id,
                    url,
                    title: tab.title,
                    cdp_port,
                })
            })
            .collect())
    }

    async fn read_cdp_browser_instance_id(
        &self,
        cdp_port: u16,
    ) -> Result<Option<String>, ReaperError> {
        let client = reqwest::Client::builder()
            .timeout(CDP_REQUEST_TIMEOUT)
            .build()?;
        let response = client
            .get(format!("http://127.0.0.1:{cdp_port}/json/version"))
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(ReaperError::CdpStatus(response.status().as_u16()));
        }
        let version = response.json::<CdpVersionWire>().await?;
        Ok(version
            .web_socket_debugger_url
            .as_deref()
            .and_then(browser_instance_id_from_websocket_url))
    }

    fn terminal_sessions_for_tab_work(&self) -> Result<Vec<SessionRecord>, ReaperError> {
        let mut sessions = Vec::new();
        for state in [
            SessionState::Cancelled,
            SessionState::Done,
            SessionState::Error,
            SessionState::Confirmed,
            SessionState::Reaped,
        ] {
            sessions.extend(self.registry.list(10_000, None, Some(state))?);
        }
        Ok(sessions)
    }

    async fn close_owned_tab_if_needed(&self, session: &SessionRecord) -> CloseResult {
        if !session.provider.is_web() {
            return CloseResult::not_applicable("provider has no owned browser tab");
        }
        // Root-only tab ownership (review round-3 fix, LOAD-BEARING): a follow-up child REUSES the
        // root's tab — its `opened-tab.json` records the ROOT's #ckpt nonce. Closing "its" tab would
        // close the ROOT's physical tab (aliasing), even while a sibling follow-up is active. A child
        // never owns/closes the tab; the root does. This guards every close path (`sweep_tabs`,
        // `confirm_done`/retention, post-timeout cleanup), which key off `opened-tab.json`, not
        // `tab_state`. The evidence file is preserved for diagnostics; the reaper just never acts on it.
        if session.parent_task_id.is_some() {
            return CloseResult::not_applicable(
                "follow-up child reuses the root's tab; not an owned tab to close",
            );
        }
        let Some(out_dir) = session.out_dir.as_ref().map(PathBuf::from) else {
            return CloseResult::skipped("session has no out_dir for owned-tab close");
        };
        if !out_dir.join("opened-tab.json").is_file() {
            return CloseResult::skipped("opened-tab.json missing; no owned tab close attempted");
        }
        match self.close_owned_tab_by_recorded_nonce(&out_dir).await {
            Ok(result) => result,
            Err(err) => CloseResult::skipped(format!("owned-tab nonce close failed: {err}")),
        }
    }

    /// Verify that a settled root still has exactly one live tab carrying its recorded nonce. The
    /// API performs this fresh CDP read before atomically extending a reusable Open deadline.
    pub async fn owned_root_tab_is_live(
        &self,
        session: &SessionRecord,
    ) -> Result<bool, ReaperError> {
        if !session.provider.is_web()
            || session.parent_task_id.is_some()
            || session.terminal_outcome() != Some(TaskOutcome::Success)
            || !matches!(session.state, SessionState::Done | SessionState::Confirmed)
            || session.tab_state != TabState::Open
        {
            return Ok(false);
        }
        let Some(out_dir) = session.out_dir.as_ref().map(PathBuf::from) else {
            return Ok(false);
        };
        let evidence = match read_opened_tab_evidence(&out_dir.join("opened-tab.json")) {
            Ok(evidence) => evidence,
            Err(ReaperError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(false)
            }
            Err(err) => return Err(err),
        };
        let Some(nonce) = evidence.nonce else {
            return Ok(false);
        };
        let port = evidence
            .cdp_port
            .unwrap_or_else(|| self.browser_cdp_ports[0]);
        let tabs = self.read_live_cdp_tabs(port).await?;
        let nonce_matches = tabs
            .iter()
            .filter(|tab| extract_ckpt_nonce(&tab.url).as_deref() == Some(nonce.as_str()))
            .count();
        if nonce_matches > 0 {
            return Ok(nonce_matches == 1);
        }

        let (Some(target_id), Some(expected_instance_id)) = (
            evidence.id.as_deref(),
            evidence.browser_instance_id.as_deref(),
        ) else {
            return Ok(false);
        };
        let observed_instance_id = self.read_cdp_browser_instance_id(port).await?;
        if observed_instance_id.as_deref() != Some(expected_instance_id) {
            return Ok(false);
        }
        Ok(tabs
            .iter()
            .filter(|tab| tab.id.as_deref() == Some(target_id))
            .count()
            == 1)
    }

    async fn close_owned_tab_by_recorded_nonce(
        &self,
        out_dir: &Path,
    ) -> Result<CloseResult, ReaperError> {
        let evidence = read_opened_tab_evidence(&out_dir.join("opened-tab.json"))?;
        let Some(expected_nonce) = evidence.nonce else {
            return Ok(CloseResult::skipped(
                "opened-tab.json has no ckpt nonce; refused close",
            ));
        };
        let cdp_port = evidence
            .cdp_port
            .unwrap_or_else(|| self.browser_cdp_ports[0]);

        let live_tabs = self.read_live_cdp_tabs(cdp_port).await?;
        let mut recorded_id_live_without_nonce: Option<String> = None;
        if let Some(recorded_id) = evidence.id.as_deref() {
            if let Some(live) = live_tabs
                .iter()
                .find(|tab| tab.id.as_deref() == Some(recorded_id))
            {
                match extract_ckpt_nonce(&live.url) {
                    Some(live_nonce) if live_nonce == expected_nonce => {
                        return Ok(self
                            .close_cdp_tab_ids(
                                cdp_port,
                                &[recorded_id.to_string()],
                                &expected_nonce,
                            )
                            .await);
                    }
                    Some(live_nonce) => {
                        return Ok(CloseResult::skipped(format!(
                            "recorded tab id carries conflicting nonce; refused close: expected={expected_nonce}, live={live_nonce}"
                        )));
                    }
                    None => {
                        recorded_id_live_without_nonce = Some(recorded_id.to_string());
                    }
                }
            }
        }

        let matching_ids = live_tabs
            .iter()
            .filter(|tab| extract_ckpt_nonce(&tab.url).as_deref() == Some(expected_nonce.as_str()))
            .filter_map(|tab| tab.id.clone())
            .collect::<Vec<_>>();
        if matching_ids.is_empty() {
            if let Some(recorded_id) = recorded_id_live_without_nonce {
                let Some(expected_instance_id) = evidence.browser_instance_id.as_deref() else {
                    return Ok(CloseResult::skipped(
                        "recorded tab id is live without its nonce and legacy evidence has no browser instance id; refused close",
                    ));
                };
                let observed_instance_id = self.read_cdp_browser_instance_id(cdp_port).await?;
                if observed_instance_id.as_deref() != Some(expected_instance_id) {
                    return Ok(CloseResult::skipped(
                        "recorded tab id is live without its nonce but the CDP browser instance changed; refused close",
                    ));
                }
                return Ok(self
                    .close_cdp_tab_ids(cdp_port, &[recorded_id], &expected_nonce)
                    .await);
            }
            return Ok(CloseResult::absent(
                "no live tab carrying recorded nonce; already gone",
            ));
        }

        Ok(self
            .close_cdp_tab_ids(cdp_port, &matching_ids, &expected_nonce)
            .await)
    }

    async fn close_cdp_tab_ids(
        &self,
        cdp_port: u16,
        tab_ids: &[String],
        expected_nonce: &str,
    ) -> CloseResult {
        let mut closed = 0usize;
        let mut failed = Vec::new();
        for tab_id in tab_ids {
            match self.close_cdp_tab_by_id(cdp_port, tab_id).await {
                Ok(true) => closed += 1,
                Ok(false) => failed.push(format!("{tab_id}: close endpoint returned non-success")),
                Err(err) => failed.push(format!("{tab_id}: {err}")),
            }
        }
        let mut note = format!(
            "owned-tab nonce close attempted for {} matching tab(s); closed={closed}",
            tab_ids.len()
        );
        if !failed.is_empty() {
            note.push_str(&format!("; failed={}", failed.join(", ")));
        }
        let verified_absent = match self.read_live_cdp_tabs(cdp_port).await {
            Ok(tabs) => {
                let absent = tabs.iter().all(|tab| {
                    !tab_ids
                        .iter()
                        .any(|id| tab.id.as_deref() == Some(id.as_str()))
                        && extract_ckpt_nonce(&tab.url).as_deref() != Some(expected_nonce)
                });
                if !absent {
                    note.push_str("; target still present after close");
                }
                absent
            }
            Err(err) => {
                note.push_str(&format!("; absence verification failed: {err}"));
                false
            }
        };
        CloseResult {
            closed: closed > 0,
            verified_absent,
            note,
        }
    }

    async fn close_cdp_tab_by_id(&self, cdp_port: u16, tab_id: &str) -> Result<bool, ReaperError> {
        let client = reqwest::Client::builder()
            .timeout(CDP_REQUEST_TIMEOUT)
            .build()?;
        let url = format!(
            "http://127.0.0.1:{cdp_port}/json/close/{}",
            percent_encode_path_segment(tab_id)
        );
        for method in [reqwest::Method::PUT, reqwest::Method::GET] {
            let response = client.request(method, &url).send().await?;
            if response.status().is_success() {
                return Ok(true);
            }
            if response.status().as_u16() != 405 && response.status().as_u16() != 501 {
                return Ok(false);
            }
        }
        Ok(false)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ReaperRetentionPolicy {
    pub finished_keep: usize,
    pub finished_ttl: Duration,
    pub error_ttl: Duration,
}

#[derive(Debug, Clone)]
struct OpenedTabEvidence {
    id: Option<String>,
    nonce: Option<String>,
    cdp_port: Option<u16>,
    browser_instance_id: Option<String>,
}

#[derive(Debug, Clone)]
struct KnownOwnedTab {
    task_id: String,
    close_out_dir: PathBuf,
}

#[derive(Debug, Deserialize)]
struct CdpTabWire {
    id: Option<String>,
    url: Option<String>,
    title: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CdpVersionWire {
    #[serde(rename = "webSocketDebuggerUrl")]
    web_socket_debugger_url: Option<String>,
}

pub fn archive_path_for(
    archive_dir: &Path,
    provider: ProviderKind,
    task_id: &str,
) -> Result<PathBuf, ReaperError> {
    validate_path_component(&provider.to_string())?;
    validate_path_component(task_id)?;
    Ok(archive_dir.join(provider.to_string()).join(task_id))
}

pub fn select_retention_reap_candidates(
    sessions: &[SessionRecord],
    policy: ReaperRetentionPolicy,
    now: SystemTime,
) -> Vec<String> {
    let mut finished: Vec<(&SessionRecord, SystemTime)> = sessions
        .iter()
        .filter(|session| {
            matches!(
                session.state,
                SessionState::Done | SessionState::Error | SessionState::Confirmed
            )
        })
        .filter_map(|session| session_finished_time(session).map(|time| (session, time)))
        .collect();

    let mut selected = BTreeSet::new();
    for (session, completed_at) in &finished {
        let ttl = if session.state == SessionState::Error || session.error_kind.is_some() {
            policy.error_ttl
        } else {
            policy.finished_ttl
        };
        if now
            .duration_since(*completed_at)
            .map(|age| age >= ttl)
            .unwrap_or(false)
        {
            selected.insert(session.id.clone());
        }
    }

    finished.sort_by_key(|b| std::cmp::Reverse(b.1));
    if finished.len() > policy.finished_keep {
        for (session, _) in finished.into_iter().skip(policy.finished_keep) {
            selected.insert(session.id.clone());
        }
    }
    selected.into_iter().collect()
}

pub fn select_tab_reclaim_candidates(
    sessions: &[SessionRecord],
    now: SystemTime,
    reclaim: Duration,
    followup_grace: Duration,
) -> Vec<String> {
    sessions
        .iter()
        .filter(|session| session.provider.is_web())
        .filter(|session| session.parent_task_id.is_none())
        .filter(|session| session.state.is_terminal())
        .filter(|session| matches!(session.tab_state, TabState::Open | TabState::Reclaiming))
        .filter(|session| {
            tab_reclaim_deadline(session, reclaim, followup_grace)
                .map(|deadline| now.duration_since(deadline).is_ok())
                .unwrap_or(false)
        })
        .map(|session| session.id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Stage M close-time deadline guard (review fix). Passed as `begin_tab_reclaim`'s `extra_block` by
/// the tab sweep: returns `Some(reason)` when the session's tab deadline has been pushed back into the
/// FUTURE since the sweep selected this row (a follow-up accept or a keep-open extends it). The sweep
/// selects candidates whose deadline was expired at snapshot time, so a now-future deadline means the
/// row must be deferred. `confirm_done` (a direct reap) passes `|_| None` instead. The active-child
/// half of the old guard now lives inside `begin_tab_reclaim` (checked under the registry lock).
fn deadline_extended_block_reason(session: &SessionRecord) -> Option<String> {
    let deadline = session
        .tab_deadline
        .as_deref()
        .and_then(parse_rfc3339_time)?;
    if SystemTime::now().duration_since(deadline).is_err() {
        return Some(
            "close-time recheck: tab deadline was extended after selection; deferring reclaim"
                .to_string(),
        );
    }
    None
}

pub fn compute_tab_deadline(
    now: SystemTime,
    one_shot: bool,
    expects_followup: bool,
    reclaim: Duration,
    followup_grace: Duration,
) -> SystemTime {
    let delay = if expects_followup || !one_shot {
        followup_grace
    } else {
        reclaim
    };
    now.checked_add(delay).unwrap_or(now)
}

pub fn compute_tab_deadline_rfc3339(
    now: SystemTime,
    one_shot: bool,
    expects_followup: bool,
    reclaim: Duration,
    followup_grace: Duration,
) -> String {
    DateTime::<Utc>::from(compute_tab_deadline(
        now,
        one_shot,
        expects_followup,
        reclaim,
        followup_grace,
    ))
    .to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn classify_orphan_tabs(
    live_tabs: &[LiveCdpTab],
    known_nonces: &BTreeSet<(u16, String)>,
    reclaimable_nonces: &BTreeSet<(u16, String)>,
) -> OrphanTabClassification {
    let mut classification = OrphanTabClassification::default();
    for tab in live_tabs {
        let Some(nonce) = extract_ckpt_nonce(&tab.url) else {
            continue;
        };
        let tab_ref = OrphanTabRef {
            nonce: nonce.clone(),
            target_id: tab.id.clone(),
            url: tab.url.clone(),
            title: tab.title.clone(),
            cdp_port: tab.cdp_port,
        };
        let key = (tab.cdp_port, nonce);
        if reclaimable_nonces.contains(&key) {
            classification.ours_to_close.push(tab_ref);
        } else if known_nonces.contains(&key) {
            classification.retained_known.push(tab_ref);
        } else {
            classification.unknown_reported.push(tab_ref);
        }
    }
    classification
}

fn orphan_owner_requires_close(
    session: &SessionRecord,
    now: SystemTime,
    reclaim: Duration,
    followup_grace: Duration,
) -> bool {
    if !session.provider.is_web()
        || session.parent_task_id.is_some()
        || !session.state.is_terminal()
    {
        return false;
    }
    match session.tab_state {
        TabState::Open => tab_reclaim_deadline(session, reclaim, followup_grace)
            .is_some_and(|deadline| now.duration_since(deadline).is_ok()),
        TabState::Reclaiming
        | TabState::Closed
        | TabState::Reclaimed
        | TabState::Orphaned
        | TabState::None => true,
    }
}

fn tab_reclaim_deadline(
    session: &SessionRecord,
    reclaim: Duration,
    followup_grace: Duration,
) -> Option<SystemTime> {
    if let Some(deadline) = session.tab_deadline.as_deref().and_then(parse_rfc3339_time) {
        return Some(deadline);
    }

    let base = session
        .completed_at
        .as_deref()
        .or(session.confirmed_at.as_deref())
        .or(Some(session.updated_at.as_str()))
        .and_then(parse_rfc3339_time)?;
    Some(compute_tab_deadline(
        base,
        session.one_shot,
        session.expects_followup,
        reclaim,
        followup_grace,
    ))
}

fn known_owned_tab_nonces(
    sessions: &[SessionRecord],
    archive_dir: &Path,
    default_cdp_port: u16,
) -> Result<BTreeMap<(u16, String), KnownOwnedTab>, ReaperError> {
    let mut out = BTreeMap::<(u16, String), KnownOwnedTab>::new();
    for session in sessions {
        if !session.provider.is_web()
            || !session.state.is_terminal()
            || session.parent_task_id.is_some()
        {
            continue;
        }
        let mut candidate_dirs = Vec::new();
        if let Some(out_dir) = session.out_dir.as_ref() {
            candidate_dirs.push(PathBuf::from(out_dir));
        }
        if let Ok(archive_dir) = archive_path_for(archive_dir, session.provider, &session.id) {
            candidate_dirs.push(archive_dir);
        }
        for candidate_dir in candidate_dirs {
            let opened_tab = candidate_dir.join("opened-tab.json");
            if let Ok(evidence) = read_opened_tab_evidence(&opened_tab) {
                let Some(nonce) = evidence.nonce else {
                    continue;
                };
                let cdp_port = evidence.cdp_port.unwrap_or(default_cdp_port);
                let key = (cdp_port, nonce.clone());
                if let Some(existing) = out.get(&key) {
                    if existing.task_id != session.id {
                        return Err(ReaperError::ConflictingTabOwnership {
                            cdp_port,
                            nonce,
                            first_task_id: existing.task_id.clone(),
                            second_task_id: session.id.clone(),
                        });
                    }
                    continue;
                }
                out.insert(
                    key,
                    KnownOwnedTab {
                        task_id: session.id.clone(),
                        close_out_dir: candidate_dir,
                    },
                );
            }
        }
    }
    Ok(out)
}

fn read_opened_tab_evidence(path: &Path) -> Result<OpenedTabEvidence, ReaperError> {
    let raw = fs::read_to_string(path)?;
    let value = serde_json::from_str::<JsonValue>(&raw)?;
    Ok(OpenedTabEvidence {
        id: json_string_field(&value, &["id", "target_id", "opened_tab_id"]),
        nonce: opened_tab_nonce_from_value(&value),
        cdp_port: value
            .get("cdp_port")
            .and_then(JsonValue::as_u64)
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port > 0),
        browser_instance_id: value
            .get("browser_instance_id")
            .and_then(JsonValue::as_str)
            .and_then(non_empty_string),
    })
}

fn opened_tab_nonce_from_value(value: &JsonValue) -> Option<String> {
    for key in ["ckpt_nonce", "nonce", "ckpt"] {
        if let Some(nonce) = value
            .get(key)
            .and_then(JsonValue::as_str)
            .and_then(non_empty_string)
        {
            return Some(nonce);
        }
    }
    for key in ["url", "target_url", "initial_url"] {
        if let Some(url) = value.get(key).and_then(JsonValue::as_str) {
            if let Some(nonce) = extract_ckpt_nonce(url) {
                return Some(nonce);
            }
        }
    }
    None
}

fn json_string_field(value: &JsonValue, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(JsonValue::as_str)
            .and_then(non_empty_string)
    })
}

fn percent_encode_path_segment(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(byte));
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn non_empty_string(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn browser_instance_id_from_websocket_url(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "ws" | "wss") {
        return None;
    }
    let segments = url.path_segments()?.collect::<Vec<_>>();
    if segments.len() != 3 || segments[0] != "devtools" || segments[1] != "browser" {
        return None;
    }
    let instance_id = segments[2].trim();
    if instance_id.is_empty()
        || instance_id.len() > 256
        || !instance_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return None;
    }
    Some(instance_id.to_string())
}

fn extract_ckpt_nonce(url: &str) -> Option<String> {
    url.split(['#', '?', '&'])
        .find_map(|part| part.strip_prefix("ckpt="))
        .and_then(non_empty_string)
}

#[derive(Debug)]
struct ArchiveResult {
    archived: bool,
    sources: Vec<PathBuf>,
    records: Vec<ArchivedPathRecord>,
    notes: Vec<String>,
}

#[derive(Debug)]
struct ArchivedPathRecord {
    source: PathBuf,
    archived: PathBuf,
    digest: PathDigest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectorySyncKind {
    Contents,
    ParentEntry,
}

trait ArchiveSync: std::fmt::Debug + Send + Sync {
    fn sync_file(&self, path: &Path) -> io::Result<()>;
    fn sync_directory(&self, path: &Path, kind: DirectorySyncKind) -> io::Result<()>;
}

#[derive(Debug)]
struct OsArchiveSync;

impl ArchiveSync for OsArchiveSync {
    fn sync_file(&self, path: &Path) -> io::Result<()> {
        #[cfg(windows)]
        {
            // FlushFileBuffers requires a handle opened with write access on Windows.
            // File::open() is read-only and therefore fails with ERROR_ACCESS_DENIED.
            OpenOptions::new().write(true).open(path)?.sync_all()
        }
        #[cfg(not(windows))]
        {
            File::open(path)?.sync_all()
        }
    }

    fn sync_directory(&self, path: &Path, _kind: DirectorySyncKind) -> io::Result<()> {
        #[cfg(unix)]
        {
            File::open(path)?.sync_all()
        }
        #[cfg(windows)]
        {
            // Windows can open a directory with FILE_FLAG_BACKUP_SEMANTICS, but
            // FlushFileBuffers on that directory handle returns ERROR_ACCESS_DENIED.
            // There is no portable fsync(directory) equivalent. File payloads are
            // still sync_all()'d before rename/copy; directory-entry durability is
            // therefore delegated to the Windows filesystem/journal instead of
            // turning every otherwise valid archive operation into a hard failure.
            let _ = path;
            Ok(())
        }
        #[cfg(not(any(unix, windows)))]
        {
            File::open(path)?.sync_all()
        }
    }
}

fn copy_verify_session_artifacts(
    session: &SessionRecord,
    archive_dir: &Path,
    sync: &dyn ArchiveSync,
) -> Result<ArchiveResult, ReaperError> {
    let Some(out_dir) = session.out_dir.as_ref().map(PathBuf::from) else {
        return Ok(ArchiveResult {
            archived: false,
            sources: Vec::new(),
            records: Vec::new(),
            notes: vec!["session has no out_dir; archive skipped".to_string()],
        });
    };
    if !out_dir.exists() {
        return Ok(ArchiveResult {
            archived: false,
            sources: Vec::new(),
            records: Vec::new(),
            notes: vec![format!(
                "out_dir missing {}; archive skipped",
                out_dir.display()
            )],
        });
    }
    let dest_dir = archive_path_for(archive_dir, session.provider, &session.id)?;
    create_dir_all_durable(&dest_dir, sync)?;

    let mut sources = Vec::new();
    let mut records = Vec::new();
    let mut notes = Vec::new();
    for artifact in SESSION_ARTIFACTS {
        let source = out_dir.join(artifact);
        if !source.exists() {
            continue;
        }
        if fs::symlink_metadata(&source)?.file_type().is_symlink() {
            notes.push(format!("skipped symlink artifact {}", source.display()));
            continue;
        }
        let dest = dest_dir.join(artifact);
        let digest = copy_path_verified_with_sync(&source, &dest, sync)?;
        sources.push(source.clone());
        records.push(ArchivedPathRecord {
            source,
            archived: dest,
            digest,
        });
    }

    if records.is_empty() {
        notes.push("no expected session artifacts found to archive".to_string());
    } else {
        notes.push(format!(
            "archived {} artifact(s) to {}",
            records.len(),
            dest_dir.display()
        ));
    }
    Ok(ArchiveResult {
        archived: !records.is_empty(),
        sources,
        records,
        notes,
    })
}

fn copy_path_verified_with_sync(
    source: &Path,
    dest: &Path,
    sync: &dyn ArchiveSync,
) -> Result<PathDigest, ReaperError> {
    let source_digest = digest_path(source)?;
    if source.is_file() {
        if let Some(parent) = dest.parent() {
            create_dir_all_durable(parent, sync)?;
        }
        let temp = dest.with_extension("tmp-webai-reap");
        if temp.exists() {
            fs::remove_file(&temp)?;
        }
        fs::copy(source, &temp)?;
        sync.sync_file(&temp)?;
        let temp_digest = digest_path(&temp)?;
        if source_digest != temp_digest {
            return Err(std::io::Error::other(format!(
                "archive digest verification failed for copied file {}",
                source.display()
            ))
            .into());
        }
        if dest.exists() {
            fs::remove_file(dest)?;
        }
        fs::rename(&temp, dest)?;
        sync_parent(dest, sync)?;
        if digest_path(dest)? != source_digest {
            return Err(std::io::Error::other(format!(
                "archive digest verification failed after file rename {}",
                dest.display()
            ))
            .into());
        }
        return Ok(source_digest);
    }

    if source.is_dir() {
        if let Some(parent) = dest.parent() {
            create_dir_all_durable(parent, sync)?;
        }
        let temp = dest.with_extension("tmp-webai-reap");
        if temp.exists() {
            fs::remove_dir_all(&temp)?;
        }
        copy_dir_recursive_with_sync(source, &temp, sync)?;
        if digest_path(&temp)? != source_digest {
            return Err(std::io::Error::other(format!(
                "archive digest verification failed for copied directory {}",
                source.display()
            ))
            .into());
        }
        if dest.exists() {
            fs::remove_dir_all(dest)?;
        }
        fs::rename(&temp, dest)?;
        sync_parent(dest, sync)?;
        if digest_path(dest)? != source_digest {
            return Err(std::io::Error::other(format!(
                "archive digest verification failed after directory rename {}",
                dest.display()
            ))
            .into());
        }
        return Ok(source_digest);
    }
    Err(std::io::Error::other(format!("unsupported archive source {}", source.display())).into())
}

fn copy_dir_recursive_with_sync(
    source: &Path,
    dest: &Path,
    sync: &dyn ArchiveSync,
) -> Result<(), ReaperError> {
    create_dir_all_durable(dest, sync)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let entry_source = entry.path();
        if fs::symlink_metadata(&entry_source)?
            .file_type()
            .is_symlink()
        {
            continue;
        }
        let entry_dest = dest.join(entry.file_name());
        if entry_source.is_dir() {
            copy_dir_recursive_with_sync(&entry_source, &entry_dest, sync)?;
        } else if entry_source.is_file() {
            fs::copy(&entry_source, &entry_dest)?;
            sync.sync_file(&entry_dest)?;
        }
    }
    sync.sync_directory(dest, DirectorySyncKind::Contents)?;
    Ok(())
}

fn remove_archived_sources_with_sync(
    sources: &[PathBuf],
    sync: &dyn ArchiveSync,
) -> Result<(), ReaperError> {
    for source in sources {
        if !source.exists() {
            continue;
        }
        if source.is_dir() {
            fs::remove_dir_all(source)?;
        } else if source.is_file() {
            fs::remove_file(source)?;
        }
        sync_parent(source, sync)?;
    }
    Ok(())
}

fn create_dir_all_durable(path: &Path, sync: &dyn ArchiveSync) -> Result<(), ReaperError> {
    if path.is_dir() {
        return Ok(());
    }
    if path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "archive directory path is not a directory: {}",
                path.display()
            ),
        )
        .into());
    }
    if let Some(parent) = path.parent() {
        create_dir_all_durable(parent, sync)?;
    }
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {}
        Err(err) => return Err(err.into()),
    }
    sync.sync_directory(path, DirectorySyncKind::Contents)?;
    sync_parent(path, sync)?;
    Ok(())
}

fn sync_parent(path: &Path, sync: &dyn ArchiveSync) -> Result<(), ReaperError> {
    if let Some(parent) = path.parent() {
        sync.sync_directory(parent, DirectorySyncKind::ParentEntry)?;
    }
    Ok(())
}

#[derive(Debug)]
struct CloseResult {
    closed: bool,
    verified_absent: bool,
    note: String,
}

impl CloseResult {
    fn skipped(note: impl Into<String>) -> Self {
        Self {
            closed: false,
            verified_absent: false,
            note: note.into(),
        }
    }

    fn not_applicable(note: impl Into<String>) -> Self {
        Self {
            closed: false,
            verified_absent: false,
            note: note.into(),
        }
    }

    fn absent(note: impl Into<String>) -> Self {
        Self {
            closed: false,
            verified_absent: true,
            note: note.into(),
        }
    }

    fn completed(&self) -> bool {
        self.verified_absent
    }
}

fn validate_path_component(value: &str) -> Result<(), ReaperError> {
    let path = Path::new(value);
    let mut components = path.components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(component)), None) if !component.to_string_lossy().is_empty() => {
            Ok(())
        }
        _ => Err(ReaperError::InvalidArchivePath(value.to_string())),
    }
}

fn session_finished_time(session: &SessionRecord) -> Option<SystemTime> {
    session
        .completed_at
        .as_deref()
        .or(Some(session.updated_at.as_str()))
        .and_then(parse_rfc3339_time)
}

fn parse_rfc3339_time(raw: &str) -> Option<SystemTime> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc).into())
        .ok()
}

#[cfg(test)]
mod tests {
    use super::{
        archive_path_for, classify_orphan_tabs, compute_tab_deadline, compute_tab_deadline_rfc3339,
        select_retention_reap_candidates, select_tab_reclaim_candidates, ArchiveClaimTestHook,
        ArchiveSync, DirectorySyncKind, LiveCdpTab, OsArchiveSync, Reaper, ReaperRetentionPolicy,
        REAP_OUTBOX_OPERATION,
    };
    use crate::archive_digest::digest_path;
    use crate::config::AppConfig;
    use crate::provider::ProviderKind;
    use crate::registry::{NewArchiveOutboxEntry, NewSession, Registry, TabReclaimClaim};
    use crate::session::{SessionRecord, SessionState, TabState};
    use axum::extract::{Path as AxumPath, State};
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::{Json, Router};
    use chrono::{DateTime, Utc};
    use serde_json::{json, Value};
    use std::collections::BTreeSet;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, SystemTime};

    #[derive(Clone)]
    struct FakeCdpState {
        has_tab: bool,
        fail_close: bool,
        closed: Arc<AtomicBool>,
        tab_url: String,
        browser_instance_id: String,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ArchiveSyncFailure {
        File,
        Directory,
        Parent,
    }

    #[derive(Debug)]
    struct FailOnceArchiveSync {
        failure: Mutex<Option<ArchiveSyncFailure>>,
    }

    impl FailOnceArchiveSync {
        fn new(failure: ArchiveSyncFailure) -> Self {
            Self {
                failure: Mutex::new(Some(failure)),
            }
        }

        fn should_fail(&self, failure: ArchiveSyncFailure) -> bool {
            let mut pending = self.failure.lock().unwrap();
            if pending.as_ref() == Some(&failure) {
                *pending = None;
                true
            } else {
                false
            }
        }
    }

    impl ArchiveSync for FailOnceArchiveSync {
        fn sync_file(&self, path: &Path) -> std::io::Result<()> {
            if self.should_fail(ArchiveSyncFailure::File) {
                return Err(std::io::Error::other("injected archive file sync failure"));
            }
            ArchiveSync::sync_file(&OsArchiveSync, path)
        }

        fn sync_directory(&self, path: &Path, kind: DirectorySyncKind) -> std::io::Result<()> {
            let failure = match kind {
                DirectorySyncKind::Contents => ArchiveSyncFailure::Directory,
                DirectorySyncKind::ParentEntry => ArchiveSyncFailure::Parent,
            };
            if self.should_fail(failure) {
                return Err(std::io::Error::other(format!(
                    "injected archive {failure:?} sync failure"
                )));
            }
            ArchiveSync::sync_directory(&OsArchiveSync, path, kind)
        }
    }

    async fn fake_cdp_tabs(State(state): State<FakeCdpState>) -> Json<Vec<Value>> {
        if state.has_tab && !state.closed.load(Ordering::SeqCst) {
            Json(vec![json!({
                "id": "target-fallback",
                "type": "page",
                "url": state.tab_url,
                "title": "fallback"
            })])
        } else {
            Json(Vec::new())
        }
    }

    async fn fake_cdp_version(State(state): State<FakeCdpState>) -> Json<Value> {
        Json(json!({
            "webSocketDebuggerUrl": format!(
                "ws://127.0.0.1/devtools/browser/{}",
                state.browser_instance_id
            )
        }))
    }

    async fn fake_cdp_close(
        State(state): State<FakeCdpState>,
        AxumPath(_id): AxumPath<String>,
    ) -> StatusCode {
        if state.fail_close {
            StatusCode::INTERNAL_SERVER_ERROR
        } else {
            state.closed.store(true, Ordering::SeqCst);
            StatusCode::OK
        }
    }

    async fn spawn_fake_cdp(
        has_tab: bool,
        fail_close: bool,
    ) -> (u16, Arc<AtomicBool>, tokio::task::JoinHandle<()>) {
        spawn_fake_cdp_with_identity(
            has_tab,
            fail_close,
            "https://chatgpt.com/c/contract#ckpt=fallback-nonce",
            "browser-current",
        )
        .await
    }

    async fn spawn_fake_cdp_with_identity(
        has_tab: bool,
        fail_close: bool,
        tab_url: &str,
        browser_instance_id: &str,
    ) -> (u16, Arc<AtomicBool>, tokio::task::JoinHandle<()>) {
        let closed = Arc::new(AtomicBool::new(false));
        let state = FakeCdpState {
            has_tab,
            fail_close,
            closed: closed.clone(),
            tab_url: tab_url.to_string(),
            browser_instance_id: browser_instance_id.to_string(),
        };
        let app = Router::new()
            .route("/json", get(fake_cdp_tabs))
            .route("/json/version", get(fake_cdp_version))
            .route("/json/close/{id}", get(fake_cdp_close).put(fake_cdp_close))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (port, closed, handle)
    }

    struct ArchivableFixture {
        session: SessionRecord,
        source: std::path::PathBuf,
        digest: crate::archive_digest::PathDigest,
    }

    fn archive_test_root(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("webai-reaper-{label}-{nanos}"))
    }

    fn create_archivable_fixture(
        registry: &Registry,
        root: &Path,
        directory_artifact: bool,
    ) -> ArchivableFixture {
        let out_dir = root.join("run");
        std::fs::create_dir_all(&out_dir).unwrap();
        let source = if directory_artifact {
            let downloads = out_dir.join("downloads");
            std::fs::create_dir_all(&downloads).unwrap();
            std::fs::write(downloads.join("result.bin"), b"archive-directory").unwrap();
            downloads
        } else {
            let reply = out_dir.join("reply.md");
            std::fs::write(&reply, b"archive-file\n").unwrap();
            reply
        };
        let digest = digest_path(&source).unwrap();
        let session = registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "archive fixture".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        registry
            .set_out_dir(&session.id, out_dir.to_string_lossy().to_string())
            .unwrap();
        registry.mark_running(&session.id).unwrap();
        registry
            .mark_done(&session.id, None, "done".to_string(), None)
            .unwrap();
        ArchivableFixture {
            session: registry.get(&session.id).unwrap(),
            source,
            digest,
        }
    }

    fn archive_test_config(root: &Path) -> AppConfig {
        let mut config = AppConfig::default();
        config.storage.archive_dir = root.join("archive");
        config.retention.finished_keep = 0;
        config.retention.finished_ttl_hours = 0;
        config
    }

    fn assert_complete_archive(
        registry: &Registry,
        config: &AppConfig,
        fixture: &ArchivableFixture,
    ) {
        assert_eq!(
            registry.get(&fixture.session.id).unwrap().state,
            SessionState::Reaped
        );
        assert!(!fixture.source.exists());
        assert_eq!(
            registry
                .artifact_count_for_task(&fixture.session.id)
                .unwrap(),
            1
        );
        assert!(registry.list_archive_outbox().unwrap().is_empty());
        assert!(registry.list_archive_operations().unwrap().is_empty());
        let archived = archive_path_for(
            &config.storage.archive_dir,
            fixture.session.provider,
            &fixture.session.id,
        )
        .unwrap()
        .join(fixture.source.file_name().unwrap());
        assert_eq!(digest_path(&archived).unwrap(), fixture.digest);
    }

    #[test]
    fn archive_path_uses_provider_and_task_id_components() {
        let path =
            archive_path_for(Path::new("/tmp/archive"), ProviderKind::Chatgpt, "task-abc").unwrap();
        assert_eq!(path, Path::new("/tmp/archive/chatgpt/task-abc"));
        assert!(
            archive_path_for(Path::new("/tmp/archive"), ProviderKind::Chatgpt, "../bad").is_err()
        );
    }

    #[test]
    fn retention_selects_old_ttl_and_oldest_beyond_keep() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let policy = ReaperRetentionPolicy {
            finished_keep: 1,
            finished_ttl: Duration::from_secs(500),
            error_ttl: Duration::from_secs(5_000),
        };
        let newest = record("task-new", SessionState::Done, 9_900, None);
        let older_beyond_keep = record("task-old", SessionState::Done, 9_800, None);
        let old_by_ttl = record("task-ttl", SessionState::Done, 1_000, None);
        let selected =
            select_retention_reap_candidates(&[newest, older_beyond_keep, old_by_ttl], policy, now);
        assert_eq!(
            selected,
            vec!["task-old".to_string(), "task-ttl".to_string()]
        );
    }

    #[test]
    fn tab_reclaim_selects_one_shot_past_deadline_only() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let mut eligible = record("task-eligible", SessionState::Done, 9_000, None);
        eligible.tab_state = TabState::Open;
        eligible.tab_deadline = Some(rfc3339(9_999));

        let mut future = record("task-future", SessionState::Done, 9_000, None);
        future.tab_state = TabState::Open;
        future.tab_deadline = Some(rfc3339(10_001));

        let selected = select_tab_reclaim_candidates(
            &[eligible, future],
            now,
            Duration::from_secs(60),
            Duration::from_secs(600),
        );
        assert_eq!(selected, vec!["task-eligible".to_string()]);
    }

    #[test]
    fn tab_reclaim_uses_followup_grace_when_deadline_missing() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let mut within_grace = record("task-within", SessionState::Done, 9_500, None);
        within_grace.tab_state = TabState::Open;
        within_grace.one_shot = false;
        within_grace.expects_followup = true;
        within_grace.tab_deadline = None;

        let mut past_grace = record("task-past", SessionState::Done, 9_000, None);
        past_grace.tab_state = TabState::Open;
        past_grace.one_shot = false;
        past_grace.expects_followup = true;
        past_grace.tab_deadline = None;

        let selected = select_tab_reclaim_candidates(
            &[within_grace, past_grace],
            now,
            Duration::from_secs(60),
            Duration::from_secs(600),
        );
        assert_eq!(selected, vec!["task-past".to_string()]);
    }

    #[test]
    fn tab_reclaim_uses_deadline_even_when_runner_requested_keep_open() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let mut keep_open = record("task-keep", SessionState::Done, 9_000, None);
        keep_open.tab_state = TabState::Open;
        keep_open.tab_deadline = Some(rfc3339(9_999));

        let mut closed = record("task-closed", SessionState::Done, 9_000, None);
        closed.tab_state = TabState::Closed;
        closed.tab_deadline = Some(rfc3339(9_999));

        let mut reclaimed = record("task-reclaimed", SessionState::Done, 9_000, None);
        reclaimed.tab_state = TabState::Reclaimed;
        reclaimed.tab_deadline = Some(rfc3339(9_999));

        let mut nvidia = record("task-nvidia", SessionState::Done, 9_000, None);
        nvidia.provider = ProviderKind::Nvidia;
        nvidia.tab_state = TabState::Open;
        nvidia.tab_deadline = Some(rfc3339(9_999));

        let selected = select_tab_reclaim_candidates(
            &[keep_open, closed, reclaimed, nvidia],
            now,
            Duration::from_secs(60),
            Duration::from_secs(600),
        );
        assert_eq!(selected, vec!["task-keep".to_string()]);
    }

    /// Review fix (crash-safety): a `Reclaiming` tab is an interrupted reclaim (the daemon crashed
    /// between the atomic Open->Reclaiming claim and the final Reclaimed). The sweep must RE-SELECT it
    /// — exactly like an Open tab past its deadline — so the next sweep finishes the close idempotently
    /// instead of leaking the browser tab forever.
    #[test]
    fn tab_reclaim_reselects_an_interrupted_reclaiming_tab() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let mut interrupted = record("task-reclaiming", SessionState::Done, 9_000, None);
        interrupted.tab_state = TabState::Reclaiming;
        interrupted.tab_deadline = Some(rfc3339(9_999));

        let selected = select_tab_reclaim_candidates(
            &[interrupted],
            now,
            Duration::from_secs(60),
            Duration::from_secs(600),
        );
        assert_eq!(selected, vec!["task-reclaiming".to_string()]);
    }

    #[test]
    fn tab_deadline_computation_distinguishes_one_shot_and_followup() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        assert_eq!(
            compute_tab_deadline(
                now,
                true,
                false,
                Duration::from_secs(30),
                Duration::from_secs(180),
            ),
            SystemTime::UNIX_EPOCH + Duration::from_secs(130)
        );
        assert_eq!(
            compute_tab_deadline(
                now,
                true,
                true,
                Duration::from_secs(30),
                Duration::from_secs(180),
            ),
            SystemTime::UNIX_EPOCH + Duration::from_secs(280)
        );
        assert_eq!(
            compute_tab_deadline_rfc3339(
                now,
                false,
                false,
                Duration::from_secs(30),
                Duration::from_secs(180),
            ),
            "1970-01-01T00:04:40Z"
        );
    }

    #[test]
    fn orphan_classification_closes_ours_reports_unknown_and_ignores_no_nonce() {
        let tabs = vec![
            LiveCdpTab {
                id: Some("target-owned".to_string()),
                url: "https://chatgpt.com/c/123#ckpt=owned".to_string(),
                title: Some("owned".to_string()),
                cdp_port: 9223,
            },
            LiveCdpTab {
                id: Some("target-unknown".to_string()),
                url: "https://chatgpt.com/c/456&ckpt=unknown".to_string(),
                title: Some("unknown".to_string()),
                cdp_port: 9222,
            },
            LiveCdpTab {
                id: Some("target-none".to_string()),
                url: "https://chatgpt.com/c/789".to_string(),
                title: None,
                cdp_port: 9222,
            },
        ];
        let known = BTreeSet::from([(9223, "owned".to_string()), (9222, "retained".to_string())]);
        let reclaimable = BTreeSet::from([(9223, "owned".to_string())]);
        let mut tabs = tabs;
        tabs.push(LiveCdpTab {
            id: Some("target-retained".to_string()),
            url: "https://chatgpt.com/c/retained#ckpt=retained".to_string(),
            title: Some("retained".to_string()),
            cdp_port: 9222,
        });
        let classified = classify_orphan_tabs(&tabs, &known, &reclaimable);
        assert_eq!(classified.ours_to_close.len(), 1);
        assert_eq!(classified.ours_to_close[0].nonce, "owned");
        assert_eq!(classified.ours_to_close[0].cdp_port, 9223);
        assert_eq!(classified.unknown_reported.len(), 1);
        assert_eq!(classified.unknown_reported[0].nonce, "unknown");
        assert_eq!(classified.retained_known.len(), 1);
        assert_eq!(classified.retained_known[0].nonce, "retained");
    }

    #[test]
    fn opened_tab_evidence_accepts_nonce_only_prewrite() {
        let root = std::env::temp_dir().join(format!(
            "webai-dispatch-opened-tab-evidence-{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .expect("test clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("opened-tab.json");
        std::fs::write(
            &path,
            r#"{"ckpt_nonce":"nonce-only","target_url":"https://chatgpt.com/#ckpt=nonce-only","cdp_port":9223,"attach_pending":true}"#,
        )
        .unwrap();

        let evidence = super::read_opened_tab_evidence(&path).unwrap();
        assert_eq!(evidence.id, None);
        assert_eq!(evidence.nonce.as_deref(), Some("nonce-only"));
        assert_eq!(evidence.cdp_port, Some(9223));
        assert_eq!(evidence.browser_instance_id, None);
        let _ = std::fs::remove_dir_all(root);
    }

    async fn exercise_recorded_fallback_close(fail_close: bool) -> (TabState, bool) {
        let (primary_port, _primary_closed, primary) = spawn_fake_cdp(false, false).await;
        let (fallback_port, fallback_closed, fallback) = spawn_fake_cdp(true, fail_close).await;
        let root = std::env::temp_dir().join(format!(
            "webai-dual-cdp-{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let out_dir = root.join("run");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(
            out_dir.join("opened-tab.json"),
            serde_json::to_vec(&json!({
                "id": "target-fallback",
                "ckpt_nonce": "fallback-nonce",
                "cdp_port": fallback_port
            }))
            .unwrap(),
        )
        .unwrap();

        let registry = Arc::new(Registry::in_memory().unwrap());
        let session = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "dual cdp".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&session.id).unwrap();
        registry
            .set_out_dir(&session.id, out_dir.to_string_lossy().to_string())
            .unwrap();
        registry
            .mark_tab_open(&session.id, Some("1970-01-01T00:00:00Z".to_string()))
            .unwrap();
        registry
            .mark_done(&session.id, None, "done".to_string(), None)
            .unwrap();

        let mut config = AppConfig::default();
        config.storage.archive_dir = root.join("archive");
        config.providers.browser_cdp_port = primary_port;
        config.providers.browser_fallback_cdp_port = Some(fallback_port);
        let reaper = Reaper::new(registry.clone(), &config);
        let report = reaper.sweep_tabs().await.unwrap();
        assert_eq!(report.selected, 1);
        let state = registry.get(&session.id).unwrap().tab_state;

        primary.abort();
        fallback.abort();
        let closed = fallback_closed.load(Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(root);
        (state, closed)
    }

    #[tokio::test]
    async fn reaper_closes_on_recorded_fallback_port_and_verifies_absence() {
        let (state, closed) = exercise_recorded_fallback_close(false).await;
        assert!(closed);
        assert_eq!(state, TabState::Reclaimed);
    }

    #[tokio::test]
    async fn reaper_keeps_reclaiming_when_recorded_port_close_fails() {
        let (state, closed) = exercise_recorded_fallback_close(true).await;
        assert!(!closed);
        assert_eq!(state, TabState::Reclaiming);
    }

    async fn exercise_nonce_less_cancellation(
        recorded_browser_instance_id: Option<&str>,
        live_browser_instance_id: &str,
    ) -> (bool, TabState, bool) {
        let (port, closed, cdp) = spawn_fake_cdp_with_identity(
            true,
            false,
            "https://chatgpt.com/c/canonical-conversation",
            live_browser_instance_id,
        )
        .await;
        let root = archive_test_root("nonce-less-cancel");
        let out_dir = root.join("run");
        std::fs::create_dir_all(&out_dir).unwrap();
        let mut evidence = json!({
            "id": "target-fallback",
            "ckpt_nonce": "fallback-nonce",
            "cdp_port": port
        });
        if let Some(instance_id) = recorded_browser_instance_id {
            evidence["browser_instance_id"] = json!(instance_id);
        }
        std::fs::write(
            out_dir.join("opened-tab.json"),
            serde_json::to_vec(&evidence).unwrap(),
        )
        .unwrap();

        let registry = Arc::new(Registry::in_memory().unwrap());
        let session = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "cancel after canonical navigation".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&session.id).unwrap();
        registry
            .set_out_dir(&session.id, out_dir.to_string_lossy().to_string())
            .unwrap();
        registry.mark_tab_open(&session.id, None).unwrap();
        registry.request_cancel(&session.id).unwrap();

        let mut config = AppConfig::default();
        config.storage.archive_dir = root.join("archive");
        config.providers.browser_cdp_port = port;
        config.providers.browser_fallback_cdp_port = None;
        let reaper = Reaper::new(registry.clone(), &config);
        let completed = reaper.close_for_cancellation(&session.id).await.unwrap();
        let tab_state = registry.get(&session.id).unwrap().tab_state;
        let physically_closed = closed.load(Ordering::SeqCst);

        cdp.abort();
        let _ = std::fs::remove_dir_all(root);
        (completed, tab_state, physically_closed)
    }

    #[tokio::test]
    async fn cancellation_closes_recorded_target_after_nonce_is_removed_in_same_browser_instance() {
        let (completed, state, closed) =
            exercise_nonce_less_cancellation(Some("browser-current"), "browser-current").await;
        assert!(completed);
        assert!(closed);
        assert_eq!(state, TabState::Reclaimed);
    }

    #[tokio::test]
    async fn cancellation_refuses_nonce_less_target_after_browser_instance_changes() {
        let (completed, state, closed) =
            exercise_nonce_less_cancellation(Some("browser-original"), "browser-restarted").await;
        assert!(!completed);
        assert!(!closed);
        assert_eq!(state, TabState::Reclaiming);
    }

    #[tokio::test]
    async fn cancellation_refuses_legacy_nonce_less_target_without_browser_instance_evidence() {
        let (completed, state, closed) =
            exercise_nonce_less_cancellation(None, "browser-current").await;
        assert!(!completed);
        assert!(!closed);
        assert_eq!(state, TabState::Reclaiming);
    }

    #[tokio::test]
    async fn persistent_root_survives_orphan_sweep_during_followup_grace() {
        let (port, closed, cdp) = spawn_fake_cdp(true, false).await;
        let root = std::env::temp_dir().join(format!(
            "webai-retained-root-{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let out_dir = root.join("run");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(
            out_dir.join("opened-tab.json"),
            serde_json::to_vec(&json!({
                "id": "target-fallback",
                "ckpt_nonce": "fallback-nonce",
                "cdp_port": port,
                "keep_open": true
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            out_dir.join("status.json"),
            br#"{"status":"done","keep_open":true}"#,
        )
        .unwrap();

        let registry = Arc::new(Registry::in_memory().unwrap());
        let parent = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "persistent root".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&parent.id).unwrap();
        registry
            .set_out_dir(&parent.id, out_dir.to_string_lossy().to_string())
            .unwrap();
        registry
            .mark_tab_open(&parent.id, Some("2099-01-01T00:00:00Z".to_string()))
            .unwrap();
        registry
            .mark_done(&parent.id, None, "done".to_string(), None)
            .unwrap();
        let mut config = AppConfig::default();
        config.storage.archive_dir = root.join("archive");
        config.providers.browser_cdp_port = port;
        config.providers.browser_fallback_cdp_port = None;
        let reaper = Reaper::new(registry.clone(), &config);

        let report = reaper.sweep_orphan_tabs().await.unwrap();

        assert_eq!(report.ours_to_close, 0);
        assert_eq!(report.retained_known, 1);
        assert_eq!(registry.get(&parent.id).unwrap().tab_state, TabState::Open);
        assert!(!closed.load(Ordering::SeqCst));
        assert!(reaper
            .owned_root_tab_is_live(&registry.get(&parent.id).unwrap())
            .await
            .unwrap());
        let child = registry
            .accept_followup(
                &parent.id,
                NewSession {
                    provider: ProviderKind::Chatgpt,
                    model_alias: None,
                    prompt: "follow-up".to_string(),
                    attachments: vec![],
                    one_shot: false,
                    expects_followup: true,
                    parent_task_id: Some(parent.id.clone()),
                },
                "2099-01-02T00:00:00Z",
            )
            .unwrap();
        assert_eq!(child.parent_task_id.as_deref(), Some(parent.id.as_str()));

        cdp.abort();
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn reusable_root_liveness_requires_a_fresh_nonce_match() {
        let (port, _closed, cdp) = spawn_fake_cdp(false, false).await;
        let root = std::env::temp_dir().join(format!(
            "webai-root-not-live-{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("opened-tab.json"),
            serde_json::to_vec(&json!({
                "id": "target-fallback",
                "ckpt_nonce": "fallback-nonce",
                "cdp_port": port
            }))
            .unwrap(),
        )
        .unwrap();
        let registry = Arc::new(Registry::in_memory().unwrap());
        let parent = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "missing tab".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&parent.id).unwrap();
        registry
            .set_out_dir(&parent.id, root.to_string_lossy().to_string())
            .unwrap();
        registry
            .mark_tab_open(&parent.id, Some("2099-01-01T00:00:00Z".to_string()))
            .unwrap();
        registry
            .mark_done(&parent.id, None, "done".to_string(), None)
            .unwrap();
        let mut config = AppConfig::default();
        config.providers.browser_cdp_port = port;
        config.providers.browser_fallback_cdp_port = None;
        let reaper = Reaper::new(registry.clone(), &config);

        assert!(!reaper
            .owned_root_tab_is_live(&registry.get(&parent.id).unwrap())
            .await
            .unwrap());
        cdp.abort();
        let _ = std::fs::remove_dir_all(root);
    }

    async fn exercise_nonce_less_root_liveness(
        recorded_browser_instance_id: &str,
        live_browser_instance_id: &str,
    ) -> bool {
        let (port, _closed, cdp) = spawn_fake_cdp_with_identity(
            true,
            false,
            "https://chatgpt.com/c/canonical-conversation",
            live_browser_instance_id,
        )
        .await;
        let root = archive_test_root("nonce-less-root-live");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("opened-tab.json"),
            serde_json::to_vec(&json!({
                "id": "target-fallback",
                "ckpt_nonce": "fallback-nonce",
                "browser_instance_id": recorded_browser_instance_id,
                "cdp_port": port
            }))
            .unwrap(),
        )
        .unwrap();
        let registry = Arc::new(Registry::in_memory().unwrap());
        let parent = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "canonical parent".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&parent.id).unwrap();
        registry
            .set_out_dir(&parent.id, root.to_string_lossy().to_string())
            .unwrap();
        registry
            .mark_tab_open(&parent.id, Some("2099-01-01T00:00:00Z".to_string()))
            .unwrap();
        registry
            .mark_done(&parent.id, None, "done".to_string(), None)
            .unwrap();
        let mut config = AppConfig::default();
        config.providers.browser_cdp_port = port;
        config.providers.browser_fallback_cdp_port = None;
        let reaper = Reaper::new(registry.clone(), &config);

        let live = reaper
            .owned_root_tab_is_live(&registry.get(&parent.id).unwrap())
            .await
            .unwrap();
        cdp.abort();
        let _ = std::fs::remove_dir_all(root);
        live
    }

    #[tokio::test]
    async fn reusable_root_liveness_accepts_same_instance_target_after_nonce_navigation() {
        assert!(exercise_nonce_less_root_liveness("browser-current", "browser-current").await);
    }

    #[tokio::test]
    async fn reusable_root_liveness_rejects_target_after_browser_restart() {
        assert!(!exercise_nonce_less_root_liveness("browser-original", "browser-restarted").await);
    }

    #[tokio::test]
    async fn explicit_confirmation_overrides_runner_keep_open_evidence() {
        let (port, closed, cdp) = spawn_fake_cdp(true, false).await;
        let root = std::env::temp_dir().join(format!(
            "webai-confirm-held-root-{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let out_dir = root.join("run");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(
            out_dir.join("opened-tab.json"),
            serde_json::to_vec(&json!({
                "id": "target-fallback",
                "ckpt_nonce": "fallback-nonce",
                "cdp_port": port,
                "keep_open": true
            }))
            .unwrap(),
        )
        .unwrap();
        let registry = Arc::new(Registry::in_memory().unwrap());
        let parent = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "confirm".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&parent.id).unwrap();
        registry
            .set_out_dir(&parent.id, out_dir.to_string_lossy().to_string())
            .unwrap();
        registry
            .mark_tab_open(&parent.id, Some("2099-01-01T00:00:00Z".to_string()))
            .unwrap();
        registry
            .mark_done(&parent.id, None, "done".to_string(), None)
            .unwrap();
        let mut config = AppConfig::default();
        config.storage.archive_dir = root.join("archive");
        config.providers.browser_cdp_port = port;
        config.providers.browser_fallback_cdp_port = None;
        let reaper = Reaper::new(registry.clone(), &config);

        let report = reaper.confirm_done(&parent.id).await.unwrap();

        assert!(report.closed_owned_tab);
        assert!(closed.load(Ordering::SeqCst));
        assert_eq!(
            registry.get(&parent.id).unwrap().state,
            SessionState::Reaped
        );
        cdp.abort();
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn orphan_nonce_index_uses_root_not_newer_followup_child() {
        let (port, closed, cdp) = spawn_fake_cdp(true, false).await;
        let root = std::env::temp_dir().join(format!(
            "webai-root-nonce-owner-{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root_out = root.join("root-run");
        let child_out = root.join("child-run");
        for dir in [&root_out, &child_out] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(
                dir.join("opened-tab.json"),
                serde_json::to_vec(&json!({
                    "id": "target-fallback",
                    "ckpt_nonce": "fallback-nonce",
                    "cdp_port": port
                }))
                .unwrap(),
            )
            .unwrap();
        }
        let registry = Arc::new(Registry::in_memory().unwrap());
        let parent = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "root".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&parent.id).unwrap();
        registry
            .set_out_dir(&parent.id, root_out.to_string_lossy().to_string())
            .unwrap();
        registry
            .mark_tab_open(&parent.id, Some("1970-01-01T00:00:00Z".to_string()))
            .unwrap();
        registry
            .mark_done(&parent.id, None, "root done".to_string(), None)
            .unwrap();
        registry
            .set_tab_state(&parent.id, TabState::Reclaimed)
            .unwrap();
        let child = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "child".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: Some(parent.id.clone()),
            })
            .unwrap();
        registry.mark_running(&child.id).unwrap();
        registry
            .set_out_dir(&child.id, child_out.to_string_lossy().to_string())
            .unwrap();
        registry
            .mark_done(&child.id, None, "child done".to_string(), None)
            .unwrap();
        let mut config = AppConfig::default();
        config.storage.archive_dir = root.join("archive");
        config.providers.browser_cdp_port = port;
        config.providers.browser_fallback_cdp_port = None;
        let reaper = Reaper::new(registry.clone(), &config);

        let report = reaper.sweep_orphan_tabs().await.unwrap();

        assert_eq!(report.ours_to_close, 1);
        assert_eq!(report.reports.len(), 1);
        assert_eq!(report.reports[0].task_id, parent.id);
        assert_ne!(report.reports[0].task_id, child.id);
        assert!(closed.load(Ordering::SeqCst));
        assert_eq!(
            registry.get(&parent.id).unwrap().tab_state,
            TabState::Closed
        );
        cdp.abort();
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn archive_sync_failures_retry_without_false_reaping() {
        for failure in [
            ArchiveSyncFailure::File,
            ArchiveSyncFailure::Directory,
            ArchiveSyncFailure::Parent,
        ] {
            let root = archive_test_root(&format!("sync-{failure:?}"));
            let registry = Arc::new(Registry::in_memory().unwrap());
            let fixture = create_archivable_fixture(
                &registry,
                &root,
                failure == ArchiveSyncFailure::Directory,
            );
            let config = archive_test_config(&root);
            let dest_dir = archive_path_for(
                &config.storage.archive_dir,
                fixture.session.provider,
                &fixture.session.id,
            )
            .unwrap();
            std::fs::create_dir_all(&dest_dir).unwrap();
            let failing = Reaper::new(registry.clone(), &config)
                .with_archive_sync(Arc::new(FailOnceArchiveSync::new(failure)));

            let error = failing
                .confirm_done(&fixture.session.id)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("injected archive"), "{error}");
            assert_eq!(
                registry.get(&fixture.session.id).unwrap().state,
                SessionState::Confirmed
            );
            assert!(fixture.source.exists());
            assert_eq!(
                registry
                    .artifact_count_for_task(&fixture.session.id)
                    .unwrap(),
                0
            );
            assert!(registry.list_archive_outbox().unwrap().is_empty());
            assert!(registry.list_archive_operations().unwrap().is_empty());

            Reaper::new(registry.clone(), &config)
                .confirm_done(&fixture.session.id)
                .await
                .unwrap();
            assert_complete_archive(&registry, &config, &fixture);
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[tokio::test]
    async fn archive_database_failures_recover_one_indexed_copy() {
        let commit_root = archive_test_root("db-commit");
        let commit_registry = Arc::new(Registry::in_memory().unwrap());
        let commit_fixture = create_archivable_fixture(&commit_registry, &commit_root, false);
        let commit_config = archive_test_config(&commit_root);
        let commit_reaper = Reaper::new(commit_registry.clone(), &commit_config);
        commit_registry.inject_archive_commit_failure_once();

        assert!(commit_reaper
            .confirm_done(&commit_fixture.session.id)
            .await
            .is_err());
        assert_eq!(
            commit_registry
                .get(&commit_fixture.session.id)
                .unwrap()
                .state,
            SessionState::Confirmed
        );
        assert!(commit_fixture.source.exists());
        assert_eq!(
            commit_registry
                .artifact_count_for_task(&commit_fixture.session.id)
                .unwrap(),
            0
        );
        assert_eq!(commit_registry.list_archive_outbox().unwrap().len(), 1);
        assert!(commit_registry
            .list_archive_operations()
            .unwrap()
            .is_empty());
        assert_eq!(commit_reaper.recover_archive_outbox().unwrap(), 1);
        assert_complete_archive(&commit_registry, &commit_config, &commit_fixture);
        let _ = std::fs::remove_dir_all(commit_root);

        let complete_root = archive_test_root("db-complete");
        let complete_registry = Arc::new(Registry::in_memory().unwrap());
        let complete_fixture = create_archivable_fixture(&complete_registry, &complete_root, false);
        let complete_config = archive_test_config(&complete_root);
        let complete_reaper = Reaper::new(complete_registry.clone(), &complete_config);
        complete_registry.inject_archive_complete_failure_once();

        assert!(complete_reaper
            .confirm_done(&complete_fixture.session.id)
            .await
            .is_err());
        assert_eq!(
            complete_registry
                .get(&complete_fixture.session.id)
                .unwrap()
                .state,
            SessionState::Reaped
        );
        assert!(!complete_fixture.source.exists());
        assert_eq!(
            complete_registry
                .artifact_count_for_task(&complete_fixture.session.id)
                .unwrap(),
            1
        );
        assert_eq!(complete_registry.list_archive_outbox().unwrap().len(), 1);
        assert!(complete_registry
            .list_archive_operations()
            .unwrap()
            .is_empty());
        assert_eq!(complete_reaper.recover_archive_outbox().unwrap(), 1);
        assert_complete_archive(&complete_registry, &complete_config, &complete_fixture);
        let _ = std::fs::remove_dir_all(complete_root);
    }

    #[tokio::test]
    async fn concurrent_confirm_and_sweep_share_no_archive_writer() {
        let root = archive_test_root("single-writer");
        let registry = Arc::new(Registry::in_memory().unwrap());
        let fixture = create_archivable_fixture(&registry, &root, false);
        let config = archive_test_config(&root);
        let hook = Arc::new(ArchiveClaimTestHook::default());
        let reaper = Reaper::new(registry.clone(), &config).with_archive_claim_hook(hook.clone());
        let first_reaper = reaper.clone();
        let first_task_id = fixture.session.id.clone();
        let first = tokio::spawn(async move { first_reaper.confirm_done(&first_task_id).await });

        hook.claimed.notified().await;
        let sweep = reaper.sweep_retention().await.unwrap();
        assert_eq!(sweep.selected, 1);
        assert_eq!(sweep.reports.len(), 1);
        assert!(sweep.reports[0].note.contains("already owned"));
        assert!(fixture.source.exists());
        assert_eq!(
            registry
                .artifact_count_for_task(&fixture.session.id)
                .unwrap(),
            0
        );

        hook.release.notify_one();
        assert!(first.await.unwrap().unwrap().archived);
        assert_complete_archive(&registry, &config, &fixture);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn startup_recovery_releases_a_previous_instance_claim_without_outbox() {
        let root = archive_test_root("stale-claim");
        let registry = Arc::new(Registry::in_memory().unwrap());
        let fixture = create_archivable_fixture(&registry, &root, false);
        let config = archive_test_config(&root);
        assert!(registry
            .claim_archive_operation(
                &fixture.session.id,
                REAP_OUTBOX_OPERATION,
                "old-process",
                "old-token",
                false,
            )
            .unwrap());
        let reaper = Reaper::new(registry.clone(), &config);
        assert_eq!(reaper.recover_archive_outbox().unwrap(), 0);
        assert!(registry.list_archive_operations().unwrap().is_empty());
        assert!(fixture.source.exists());

        reaper.confirm_done(&fixture.session.id).await.unwrap();
        assert_complete_archive(&registry, &config, &fixture);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn archive_outbox_recovers_prepared_reap_and_committed_download() {
        let root = std::env::temp_dir().join(format!(
            "webai-archive-outbox-{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let db_path = root.join("registry.sqlite3");
        let registry = Arc::new(Registry::open(&db_path).unwrap());

        let reap = registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "reap".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&reap.id).unwrap();
        registry
            .mark_done(&reap.id, None, "done".to_string(), None)
            .unwrap();
        registry.mark_confirmed(&reap.id).unwrap();
        let reap_source = root.join("reap-source.txt");
        let reap_archive = root.join("reap-archive.txt");
        std::fs::write(&reap_source, b"reap bytes").unwrap();
        std::fs::copy(&reap_source, &reap_archive).unwrap();
        registry
            .prepare_archive_outbox(
                &reap.id,
                "reap",
                &[outbox_record("reap", &reap_source, &reap_archive)],
            )
            .unwrap();

        let download = registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "download".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&download.id).unwrap();
        registry
            .mark_done(&download.id, None, "done".to_string(), None)
            .unwrap();
        let download_source = root.join("download-source.zip");
        let download_archive = root.join("download-archive.zip");
        std::fs::write(&download_source, b"download bytes").unwrap();
        std::fs::copy(&download_source, &download_archive).unwrap();
        registry
            .prepare_archive_outbox(
                &download.id,
                "download",
                &[outbox_record(
                    "download",
                    &download_source,
                    &download_archive,
                )],
            )
            .unwrap();
        registry
            .commit_archive_outbox(&download.id, "download", false)
            .unwrap();

        let mut config = AppConfig::default();
        config.storage.archive_dir = root.join("archive");
        let reaper = Reaper::new(registry.clone(), &config);
        assert_eq!(reaper.recover_archive_outbox().unwrap(), 2);
        assert_eq!(registry.get(&reap.id).unwrap().state, SessionState::Reaped);
        assert_eq!(
            registry.get(&download.id).unwrap().state,
            SessionState::Done
        );
        assert!(!reap_source.exists());
        assert!(!download_source.exists());
        assert!(registry.list_archive_outbox().unwrap().is_empty());

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let artifact_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM artifacts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(artifact_count, 2);
        let digested_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM artifacts WHERE content_bytes > 0 AND length(sha256) = 64",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(digested_count, 2);
        drop(conn);
        drop(reaper);
        drop(registry);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn archive_outbox_keeps_source_when_verified_destination_is_missing() {
        let root = std::env::temp_dir().join(format!(
            "webai-archive-outbox-missing-{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let registry = Arc::new(Registry::open(&root.join("registry.sqlite3")).unwrap());
        let session = registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "missing archive".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&session.id).unwrap();
        registry
            .mark_done(&session.id, None, "done".to_string(), None)
            .unwrap();
        let source = root.join("source.zip");
        std::fs::write(&source, b"still needed").unwrap();
        registry
            .prepare_archive_outbox(
                &session.id,
                "download",
                &[outbox_record(
                    "download",
                    &source,
                    &root.join("missing.zip"),
                )],
            )
            .unwrap();
        let reaper = Reaper::new(registry.clone(), &AppConfig::default());
        assert!(reaper.recover_archive_outbox().is_err());
        assert!(source.exists());
        assert_eq!(registry.list_archive_outbox().unwrap().len(), 1);
        drop(reaper);
        drop(registry);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn archive_outbox_rejects_same_size_destination_corruption_on_restart() {
        let root = std::env::temp_dir().join(format!(
            "webai-archive-outbox-corrupt-{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let registry = Arc::new(Registry::open(&root.join("registry.sqlite3")).unwrap());
        let session = registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "corrupt archive".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&session.id).unwrap();
        registry
            .mark_done(&session.id, None, "done".to_string(), None)
            .unwrap();
        let source = root.join("source.zip");
        let archived = root.join("archived.zip");
        std::fs::write(&source, b"same-size-a").unwrap();
        std::fs::copy(&source, &archived).unwrap();
        registry
            .prepare_archive_outbox(
                &session.id,
                "download",
                &[outbox_record("download", &source, &archived)],
            )
            .unwrap();
        std::fs::write(&archived, b"same-size-b").unwrap();

        let reaper = Reaper::new(registry.clone(), &AppConfig::default());
        let error = reaper.recover_archive_outbox().unwrap_err().to_string();
        assert!(error.contains("destination digest mismatch"), "{error}");
        assert!(
            source.exists(),
            "source must survive failed digest recovery"
        );
        assert_eq!(registry.list_archive_outbox().unwrap().len(), 1);
        drop(reaper);
        drop(registry);
        let _ = std::fs::remove_dir_all(root);
    }

    fn outbox_record(kind: &str, source: &Path, archived: &Path) -> NewArchiveOutboxEntry {
        let digest = digest_path(source).unwrap();
        NewArchiveOutboxEntry {
            kind: kind.to_string(),
            source_path: source.to_string_lossy().to_string(),
            archived_path: archived.to_string_lossy().to_string(),
            content_bytes: digest.content_bytes,
            sha256: digest.sha256,
        }
    }

    fn record(
        id: &str,
        state: SessionState,
        completed_secs: u64,
        error_kind: Option<String>,
    ) -> SessionRecord {
        let completed = rfc3339(completed_secs);
        SessionRecord {
            id: id.to_string(),
            provider: ProviderKind::Chatgpt,
            model_alias: None,
            model_id: None,
            state,
            prompt: String::new(),
            attachments: Vec::new(),
            out_dir: None,
            one_shot: true,
            expects_followup: false,
            parent_task_id: None,
            conversation_seq: 0,
            intent: None,
            queue_group_id: None,
            not_before: None,
            model_attempt: 1,
            retry_mode: None,
            mini_retry_reconstructable: true,
            tab_state: TabState::None,
            tab_deadline: None,
            result_text: None,
            error_kind,
            error_message: None,
            created_at: completed.clone(),
            queued_at: completed.clone(),
            started_at: Some(completed.clone()),
            attempt_started_at: Some(completed.clone()),
            completed_at: Some(completed.clone()),
            updated_at: completed,
            confirmed_at: None,
            reaped_at: None,
        }
    }

    fn rfc3339(secs: u64) -> String {
        DateTime::<Utc>::from(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)).to_rfc3339()
    }

    // ---- Stage M: reaper close-time recheck (review requirement 4) -------------------------------

    /// Build a kept-open web PARENT whose tab deadline is already EXPIRED (so a tab sweep WOULD select
    /// it) and create an in-flight (Queued) follow-up child directly — modelling the race where the
    /// sweep selected the parent on a stale snapshot while a follow-up is now driving the tab. Using
    /// `create_session` (not `accept_followup`) on the child deliberately keeps the parent's deadline
    /// expired, isolating the active-child half of the close-time recheck.
    fn parent_with_active_child_expired_deadline(registry: &Registry) -> (String, String) {
        let parent = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "parent".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&parent.id).unwrap();
        // Deadline 1970 => long expired => the tab sweep selects this row.
        registry
            .mark_tab_open(&parent.id, Some("1970-01-01T00:00:00Z".to_string()))
            .unwrap();
        registry
            .mark_done(&parent.id, None, "answer".to_string(), None)
            .unwrap();
        let child = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "follow-up".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: Some(parent.id.clone()),
            })
            .unwrap();
        (parent.id, child.id)
    }

    #[tokio::test]
    async fn tab_sweep_defers_close_when_an_accepted_followup_is_in_progress() {
        // The atomic accept+deadline-reset cannot stop a sweep that ALREADY selected the parent tab
        // before the reset. The reaper RE-CHECKS at close time against the CURRENT DB row + active-child
        // set and refuses to close a tab whose parent has an in-flight follow-up.
        let registry = Arc::new(Registry::in_memory().unwrap());
        let (parent_id, child_id) = parent_with_active_child_expired_deadline(&registry);
        let (port, _closed, cdp) = spawn_fake_cdp(true, false).await;
        let root = std::env::temp_dir().join(format!("webai-followup-sweep-{parent_id}"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("opened-tab.json"),
            serde_json::to_vec(&json!({
                "id": "target-fallback",
                "ckpt_nonce": "fallback-nonce",
                "cdp_port": port
            }))
            .unwrap(),
        )
        .unwrap();
        registry
            .set_out_dir(&parent_id, root.to_string_lossy().to_string())
            .unwrap();
        let mut config = AppConfig::default();
        config.providers.browser_cdp_port = port;
        config.providers.browser_fallback_cdp_port = None;
        let reaper = Reaper::new(registry.clone(), &config);

        let report = reaper.sweep_tabs().await.unwrap();
        // The expired-deadline parent IS selected (the snapshot is stale) ...
        assert_eq!(
            report.selected, 1,
            "the stale, expired-deadline parent is selected"
        );
        let r = &report.reports[0];
        assert_eq!(r.task_id, parent_id);
        // ... but the close-time recheck DEFERS: nothing was closed and the tab stays Open (NOT
        // Reclaimed), so the in-flight follow-up keeps a live tab to drive.
        assert!(
            !r.closed_owned_tab,
            "must not close a tab with an in-flight follow-up"
        );
        assert!(
            r.note.contains("close-time recheck"),
            "report must explain the deferral: {}",
            r.note
        );
        assert_eq!(
            registry.get(&parent_id).unwrap().tab_state,
            TabState::Open,
            "parent tab must remain Open while a follow-up is in progress"
        );

        // After the child terminalizes (lease released), the next sweep DOES reclaim the expired tab.
        registry.mark_running(&child_id).unwrap();
        registry
            .mark_done(&child_id, None, "child answer".to_string(), None)
            .unwrap();
        let report2 = reaper.sweep_tabs().await.unwrap();
        let r2 = report2
            .reports
            .iter()
            .find(|r| r.task_id == parent_id)
            .expect("parent considered again");
        assert_eq!(
            r2.tab_state,
            TabState::Reclaimed,
            "once the follow-up is done and the deadline lapsed, the tab is reclaimed"
        );
        cdp.abort();
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn confirm_done_defers_reap_when_an_accepted_followup_is_in_progress() {
        // confirm_done (explicit reap / retention sweep / post-timeout cleanup) must also honor the
        // close-time recheck: it leaves the parent in its terminal state with the tab Open instead of
        // reaping it out from under an in-flight follow-up.
        let registry = Arc::new(Registry::in_memory().unwrap());
        let (parent_id, child_id) = parent_with_active_child_expired_deadline(&registry);
        let (port, _closed, cdp) = spawn_fake_cdp(true, false).await;
        let root = std::env::temp_dir().join(format!("webai-followup-confirm-{parent_id}"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("opened-tab.json"),
            serde_json::to_vec(&json!({
                "id": "target-fallback",
                "ckpt_nonce": "fallback-nonce",
                "cdp_port": port
            }))
            .unwrap(),
        )
        .unwrap();
        registry
            .set_out_dir(&parent_id, root.to_string_lossy().to_string())
            .unwrap();
        let mut config = AppConfig::default();
        config.storage.archive_dir = root.join("archive");
        config.providers.browser_cdp_port = port;
        config.providers.browser_fallback_cdp_port = None;
        let reaper = Reaper::new(registry.clone(), &config);

        let report = reaper.confirm_done(&parent_id).await.unwrap();
        assert!(!report.closed_owned_tab);
        assert!(
            report.note.contains("close-time recheck"),
            "confirm_done must explain the deferral: {}",
            report.note
        );
        // The parent was NOT reaped — it stays Done with its tab Open.
        let parent = registry.get(&parent_id).unwrap();
        assert_eq!(parent.state, SessionState::Done);
        assert_eq!(parent.tab_state, TabState::Open);

        // Once the follow-up finishes, confirm_done proceeds to reap.
        registry.mark_running(&child_id).unwrap();
        registry
            .mark_done(&child_id, None, "child answer".to_string(), None)
            .unwrap();
        reaper.confirm_done(&parent_id).await.unwrap();
        assert_eq!(
            registry.get(&parent_id).unwrap().state,
            SessionState::Reaped
        );
        cdp.abort();
        let _ = std::fs::remove_dir_all(root);
    }

    /// Review round-3 fix (tab-ownership aliasing): a follow-up CHILD reuses the ROOT's tab and must
    /// NEVER be treated as a tab owner. Even when a child row adversarially LOOKS like an owner
    /// (terminal + web + tab_state Open + expired deadline — and its `opened-tab.json` would carry the
    /// ROOT's nonce), the reaper must (a) not select it for tab reclaim, (b) not claim it via
    /// `begin_tab_reclaim`, and (c) not attempt a tab close on its behalf — otherwise reclaiming/
    /// confirming the child would close the ROOT's physical tab, possibly while a sibling follow-up is
    /// still driving it.
    #[tokio::test]
    async fn followup_child_is_never_treated_as_a_tab_owner() {
        let registry = Arc::new(Registry::in_memory().unwrap());

        // Root P: Done with an Open, long-expired tab (a normal reclaim candidate / tab owner).
        let parent = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "root".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&parent.id).unwrap();
        registry
            .mark_tab_open(&parent.id, Some("1970-01-01T00:00:00Z".to_string()))
            .unwrap();
        registry
            .mark_done(&parent.id, None, "root answer".to_string(), None)
            .unwrap();

        // Child C: a follow-up, terminal, adversarially forced to LOOK like a tab owner.
        let child = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "follow-up".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: Some(parent.id.clone()),
            })
            .unwrap();
        registry.mark_running(&child.id).unwrap();
        registry
            .mark_done(&child.id, None, "child answer".to_string(), None)
            .unwrap();
        // Force the worst case: a terminal child that looks like an owner of an expired Open tab.
        registry.set_tab_state(&child.id, TabState::Open).unwrap();
        registry
            .extend_tab_deadline(&child.id, "1970-01-01T00:00:00Z".to_string())
            .unwrap();

        let reaper = Reaper::new(registry.clone(), &AppConfig::default());

        // (a) The tab sweep never selects the child as a reclaim candidate (only the root is one).
        let report = reaper.sweep_tabs().await.unwrap();
        assert!(
            report.reports.iter().all(|r| r.task_id != child.id),
            "a follow-up child must never be a tab-reclaim candidate"
        );

        // (b) begin_tab_reclaim treats the child as a non-owner — no flip, tab_state untouched.
        match registry.begin_tab_reclaim(&child.id, |_| None).unwrap() {
            TabReclaimClaim::NoOpenTab(rec) => {
                assert_eq!(
                    rec.tab_state,
                    TabState::Open,
                    "the child's tab_state must be left untouched (never claimed)"
                );
            }
            other => panic!("expected NoOpenTab for a follow-up child, got {other:?}"),
        }

        // (c) confirm_done on the child does NOT attempt a tab close — the root-owner guard fires
        //     before any CDP call, so the root's physical tab is never closed via the child.
        let creport = reaper.confirm_done(&child.id).await.unwrap();
        assert!(
            !creport.closed_owned_tab,
            "confirming a follow-up child must not close a tab"
        );
        assert!(
            creport
                .note
                .contains("follow-up child reuses the root's tab"),
            "confirm_done note must show the root-owner guard fired: {}",
            creport.note
        );
    }
}
