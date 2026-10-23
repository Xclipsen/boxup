use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::domain::{ArchiveItem, JobRecord, JobState, Snapshot, utc_now};
use crate::index::{Index, IndexStatus};
use crate::jobs::LocalLock;

pub const UI_PROTOCOL_VERSION: u32 = 1;
pub const UI_INDEX_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UiHealth {
    Healthy,
    Running,
    Failed,
    Stale,
    Unconfigured,
}

#[derive(Debug, Clone, Serialize)]
pub struct UiStatus {
    pub host: String,
    pub health: UiHealth,
    pub last_backup: Option<DateTime<Utc>>,
    pub due: bool,
    pub next_due: Option<DateTime<Utc>>,
    pub index: IndexStatus,
    pub index_usable: bool,
    pub operation_active: bool,
    pub estimated_backup_seconds: Option<u64>,
    pub latest_backup_attempt: Option<JobRecord>,
    pub running_jobs: Vec<JobRecord>,
    pub jobs: Vec<JobRecord>,
    pub automatic_backups: bool,
    pub background_indexing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiEnvelope {
    pub protocol: u32,
    pub request_id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<UiError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiError {
    pub code: String,
    pub message: String,
}

/// Typed refusals with stable protocol error codes. Classification downcasts
/// these instead of matching error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UiRefusal {
    /// The passwordless session scope may not perform this request; the
    /// administrator broker can.
    #[error("this action needs administrator authentication")]
    AdminRequired,
    /// A known action that this broker does not implement yet.
    #[error("this action is not supported by this Boxup broker")]
    UnsupportedAction,
    #[error("invalid request: {0}")]
    InvalidRequest(&'static str),
}

#[derive(Debug, Clone, Deserialize)]
pub struct UiRequest {
    pub protocol: u32,
    pub request_id: String,
    #[serde(flatten)]
    pub action: UiAction,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum UiAction {
    Hello,
    Status,
    Snapshots,
    Browse {
        snapshot: String,
        #[serde(default)]
        parent: String,
        #[serde(default)]
        offset: usize,
        #[serde(default = "default_page_limit")]
        limit: usize,
    },
    BackupStart,
    IndexRefreshStart,
    AutomationSet {
        enabled: bool,
    },
    /// Publish a new copy below the bound home's `Restored/Boxup/HOST`.
    RestoreCopy {
        snapshot: String,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        paths: Vec<String>,
    },
    /// Live, read-only preview of an in-place restore.
    RestorePlan {
        snapshot: String,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        paths: Vec<String>,
    },
    /// Replace live paths and keep the previous versions for undo.
    RestoreReplace {
        snapshot: String,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        paths: Vec<String>,
        confirmation: String,
        #[serde(default)]
        label: Option<String>,
    },
    Restores,
    RestoreUndo {
        id: String,
    },
    RestoreRedo {
        id: String,
    },
    RestoreDiscard {
        id: String,
    },
    Items {
        snapshot: String,
    },
    ItemPlan {
        snapshot: String,
        item: String,
    },
    ItemRestore {
        snapshot: String,
        item: String,
        confirmation: String,
    },
    Search {
        query: String,
        #[serde(default)]
        all_snapshots: bool,
        #[serde(default)]
        offset: usize,
        #[serde(default = "default_page_limit")]
        limit: usize,
    },
    Versions {
        path: String,
    },
    Preview {
        snapshot: String,
        path: String,
    },
}

impl UiAction {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Hello => "hello",
            Self::Status => "status",
            Self::Snapshots => "snapshots",
            Self::Browse { .. } => "browse",
            Self::BackupStart => "backup_start",
            Self::IndexRefreshStart => "index_refresh_start",
            Self::AutomationSet { .. } => "automation_set",
            Self::RestoreCopy { .. } => "restore_copy",
            Self::RestorePlan { .. } => "restore_plan",
            Self::RestoreReplace { .. } => "restore_replace",
            Self::Restores => "restores",
            Self::RestoreUndo { .. } => "restore_undo",
            Self::RestoreRedo { .. } => "restore_redo",
            Self::RestoreDiscard { .. } => "restore_discard",
            Self::Items { .. } => "items",
            Self::ItemPlan { .. } => "item_plan",
            Self::ItemRestore { .. } => "item_restore",
            Self::Search { .. } => "search",
            Self::Versions { .. } => "versions",
            Self::Preview { .. } => "preview",
        }
    }
}

/// Accept either the original single `path` or a `paths` list, never both.
pub fn selection(path: Option<String>, paths: Vec<String>) -> Result<Vec<String>> {
    let selected = match (path, paths.is_empty()) {
        (Some(path), true) => vec![path],
        (None, false) => paths,
        (None, true) => {
            return Err(UiRefusal::InvalidRequest("no restore path was selected").into());
        }
        (Some(_), false) => {
            return Err(UiRefusal::InvalidRequest("use either path or paths, not both").into());
        }
    };
    ensure!(
        selected.len() <= 1000,
        UiRefusal::InvalidRequest("too many restore paths in one request")
    );
    Ok(selected)
}

#[derive(Debug, Clone, Serialize)]
pub struct UiPage<T> {
    pub entries: Vec<T>,
    pub offset: usize,
    pub limit: usize,
    pub total: usize,
    pub truncated: bool,
}

fn default_page_limit() -> usize {
    200
}

pub fn validate_request(request: &UiRequest) -> Result<()> {
    ensure!(
        request.protocol == UI_PROTOCOL_VERSION,
        "unsupported UI protocol version"
    );
    ensure!(
        !request.request_id.is_empty() && request.request_id.len() <= 128,
        UiRefusal::InvalidRequest("invalid request ID")
    );
    ensure!(
        request
            .request_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte)),
        UiRefusal::InvalidRequest("invalid request ID")
    );
    Ok(())
}

pub fn success<T: Serialize>(request_id: String, data: T) -> Result<UiEnvelope> {
    Ok(UiEnvelope {
        protocol: UI_PROTOCOL_VERSION,
        request_id,
        ok: true,
        data: Some(serde_json::to_value(data)?),
        error: None,
    })
}

pub fn failure(request_id: String, code: &str, message: impl Into<String>) -> UiEnvelope {
    UiEnvelope {
        protocol: UI_PROTOCOL_VERSION,
        request_id,
        ok: false,
        data: None,
        error: Some(UiError {
            code: code.to_owned(),
            message: message.into(),
        }),
    }
}

pub fn load_ui_status(
    host: String,
    index_path: &Path,
    state_dir: &Path,
    due_hours: u64,
    repository_location: &str,
    automatic_backups: bool,
    background_indexing: bool,
) -> Result<UiStatus> {
    let summary = if Index::exists(index_path) {
        Index::open_read_only(index_path)?.summary()?
    } else {
        Default::default()
    };
    let mut index = summary.status;
    let index_usable =
        index.repository_location.as_deref() == Some(repository_location) && index.is_browsable();
    let last_success = summary.last_backup;
    let latest = summary.latest_backup;
    let mut running = summary.running_jobs;
    let jobs = summary.jobs;
    let estimate = summary.estimated_backup_seconds;
    index.repository_location = None;
    let last_backup = last_success.as_ref().and_then(|job| job.finished_at);
    let due_after = chrono::Duration::hours(
        i64::try_from(due_hours).context("schedule due interval is too large")?,
    );
    let next_due = last_backup.map(|last| last + due_after);
    let due = next_due.is_none_or(|next| utc_now() >= next);
    let operation_active = LocalLock::is_held(state_dir)?;
    if !operation_active {
        running.clear();
    }
    let health = if latest.as_ref().is_some_and(|job| {
        job.state == JobState::Running
            && operation_active
            && running.first().is_some_and(|running| running.id == job.id)
    }) {
        UiHealth::Running
    } else if latest
        .as_ref()
        .is_some_and(|job| job.state == JobState::Running)
    {
        UiHealth::Stale
    } else if latest
        .as_ref()
        .is_some_and(|job| job.state == JobState::Failed)
    {
        UiHealth::Failed
    } else if last_backup.is_some() {
        UiHealth::Healthy
    } else {
        UiHealth::Unconfigured
    };
    Ok(UiStatus {
        host,
        health,
        last_backup,
        due,
        next_due,
        index,
        index_usable,
        operation_active,
        estimated_backup_seconds: estimate,
        latest_backup_attempt: latest,
        running_jobs: running,
        jobs,
        automatic_backups,
        background_indexing,
    })
}

pub fn cached_snapshots(index_path: &Path, repository_location: &str) -> Result<Vec<Snapshot>> {
    Index::open_read_only(index_path)?.cached_snapshots(repository_location, UI_INDEX_MAX_AGE)
}

pub fn cached_directory(
    index_path: &Path,
    repository_location: &str,
    snapshot: &str,
    parent: &str,
    offset: usize,
    limit: usize,
) -> Result<UiPage<ArchiveItem>> {
    ensure!(
        (1..=500).contains(&limit),
        "browse limit must be between 1 and 500"
    );
    ensure!(offset <= 1_000_000, "browse offset is too large");
    let index = Index::open_read_only(index_path)?;
    let (entries, total) = index.cached_directory_page(
        repository_location,
        UI_INDEX_MAX_AGE,
        snapshot,
        parent,
        offset..offset + limit,
    )?;
    Ok(UiPage {
        entries,
        offset,
        limit,
        total,
        truncated: offset.saturating_add(limit) < total,
    })
}

// anyhow's downcast also finds typed errors below added context layers.
fn refusal(error: &anyhow::Error) -> Option<UiRefusal> {
    if let Some(refusal) = error.downcast_ref::<UiRefusal>() {
        return Some(*refusal);
    }
    // A confined copy that meets another user's files may still be performed
    // by an administrator.
    error
        .downcast_ref::<crate::restore::ForeignOwner>()
        .map(|_| UiRefusal::AdminRequired)
}

pub fn classify_error(error: &anyhow::Error) -> &'static str {
    match refusal(error) {
        Some(UiRefusal::AdminRequired) => return "admin_required",
        Some(UiRefusal::UnsupportedAction) => return "unsupported_action",
        Some(UiRefusal::InvalidRequest(_)) => return "invalid_request",
        None => {}
    }
    let message = format!("{error:#}");
    if error.chain().any(|cause| {
        matches!(cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(code, _))
                if matches!(code.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
    }) {
        "cache_busy"
    } else if message.contains("another Boxup operation") {
        "busy"
    } else if message.contains("index is") {
        "stale_index"
    } else if message.contains("protocol") {
        "unsupported_version"
    } else if message.contains("confirmed") {
        "confirmation_required"
    } else {
        "operation_failed"
    }
}

pub fn public_error_message(error: &anyhow::Error) -> &'static str {
    if let Some(UiRefusal::InvalidRequest(reason)) = refusal(error) {
        return reason;
    }
    match classify_error(error) {
        "admin_required" => "This action needs administrator authentication.",
        "unsupported_action" => "This Boxup version does not support the requested action.",
        "cache_busy" => "The local index is being updated. Status will retry automatically.",
        "busy" => "Another Boxup operation is already running.",
        "stale_index" => "The browsing index is incomplete or stale.",
        "unsupported_version" => "The Boxup UI protocol is incompatible.",
        "confirmation_required" => "Type replace to confirm the replacement.",
        _ => "The Boxup operation failed. Inspect the host logs for details.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locked_status_is_retryable_and_recovers_without_resetting_the_index() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("index.sqlite3");
        let index = Index::open(&path).unwrap();
        let job = index.start_job("backup").unwrap();
        index.finish_job(job, true, None).unwrap();
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let started = std::time::Instant::now();
        let error = load_ui_status("test".into(), &path, temp.path(), 24, "/unused", true, true)
            .unwrap_err();
        assert_eq!(classify_error(&error), "cache_busy");
        assert!(started.elapsed() < Duration::from_secs(1));
        writer.execute_batch("ROLLBACK").unwrap();
        let status =
            load_ui_status("test".into(), &path, temp.path(), 24, "/unused", true, true).unwrap();
        assert_eq!(status.health, UiHealth::Healthy);
        assert_eq!(status.latest_backup_attempt.unwrap().id, job);
        assert!(status.automatic_backups && status.background_indexing);
        assert!(status.index.repository_location.is_none());
    }

    #[test]
    fn corrupt_index_is_not_misreported_as_a_busy_repository() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("locked-index.sqlite3");
        std::fs::write(&path, "invalid database").unwrap();
        let error = load_ui_status(
            "test".into(),
            &path,
            temp.path(),
            24,
            "/unused",
            false,
            false,
        )
        .unwrap_err();
        assert_ne!(classify_error(&error), "cache_busy");
        assert_ne!(classify_error(&error), "busy");
        assert!(!public_error_message(&error).contains("locked-index"));
    }

    #[test]
    fn refusals_are_classified_by_type_not_by_text() {
        let typed = anyhow::Error::new(UiRefusal::AdminRequired).context("outer detail");
        assert_eq!(classify_error(&typed), "admin_required");
        assert_eq!(
            public_error_message(&typed),
            "This action needs administrator authentication."
        );
        let foreign = anyhow::Error::new(crate::restore::ForeignOwner("/home/b/x".into()));
        assert_eq!(classify_error(&foreign), "admin_required");
        let unsupported = anyhow::Error::new(UiRefusal::UnsupportedAction);
        assert_eq!(classify_error(&unsupported), "unsupported_action");
        let invalid = selection(None, Vec::new()).unwrap_err();
        assert_eq!(classify_error(&invalid), "invalid_request");
        assert_eq!(
            public_error_message(&invalid),
            "no restore path was selected"
        );
        for text in [
            "admin_required",
            "this action needs administrator authentication",
        ] {
            assert_eq!(
                classify_error(&anyhow::anyhow!("{text}")),
                "operation_failed"
            );
        }
    }

    #[test]
    fn rejects_unknown_protocol_versions() {
        let request = UiRequest {
            protocol: 2,
            request_id: "test".into(),
            action: UiAction::Hello,
        };
        assert!(validate_request(&request).is_err());
    }

    #[test]
    fn response_envelope_is_versioned() {
        let response = success("request".into(), serde_json::json!({"value": 1})).unwrap();
        assert_eq!(response.protocol, UI_PROTOCOL_VERSION);
        assert!(response.ok);
    }

    #[test]
    fn accepts_index_refresh_action() {
        let request: UiRequest = serde_json::from_value(serde_json::json!({
            "protocol": UI_PROTOCOL_VERSION,
            "request_id": "refresh",
            "action": "index_refresh_start"
        }))
        .unwrap();
        assert!(matches!(request.action, UiAction::IndexRefreshStart));
    }
}
