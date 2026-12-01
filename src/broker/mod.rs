//! Restricted JSON broker behind `boxup-remote` and `boxup-session`.
//!
//! A broker accepts one bounded protocol-v1 request and never takes a command,
//! repository, credential path, destination or unit name from its client. The
//! scope decides what a request may touch: an authenticated administrator may
//! use every action, while the passwordless desktop session is confined to the
//! caller's own home. Every restore is validated against the live repository;
//! the SQLite index is only used for cached status and browsing.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use nix::errno::Errno;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::backend::Backend;
use crate::config::{Config, validate_id};
use crate::index::Index;
use crate::items::{
    ItemContext, ItemNote, ResolvedItem, discover_cached, load_custom_items, resolve_live,
};
use crate::restore::journal::{EntryKind, EntryState, RecordState, RestoreRecord, load_record};
use crate::restore::replace::HomeRemap;
use crate::restore::{
    ArchivedFile, ArchivedReadRefusal, HomeBinding, InPlaceRequest, RestoreScope, discard_restore,
    list_restores, normalize_paths, plan_in_place, preview_archived_file, restore_copy_owned,
    restore_in_place, swap_restore,
};
use crate::ui::{
    UI_PROTOCOL_VERSION, UiAction, UiEnvelope, UiRefusal, UiRequest, archive_path,
    cached_directory, cached_directory_compare, cached_search, cached_snapshots, cached_versions,
    classify_error, failure, load_ui_status, public_error_message, selection, success,
    validate_request,
};

mod auth;
pub mod client;
mod home;
mod system;
#[cfg(test)]
mod tests;

pub use auth::{
    SESSION_LOCK_DIR, SUDOERS_DIR, SessionRequestLock, authorize_desktop_user,
    bind_admin_restore_home, bind_pkexec_restore_home, bind_session_home, desktop_user_rule,
    parse_pkexec_uid, validate_profile_path,
};
pub use home::{normalize_user_copy, prepare_restore_containers, restore_target};
pub use system::{AUTOMATION_ADMIN_DISABLED_STATUS, AutomationChange, SystemOps, Systemd};

pub const MAX_REQUEST_BYTES: u64 = 64 * 1024;
/// Largest archived file a `preview` reads.
pub const MAX_PREVIEW_BYTES: u64 = 256 * 1024;

/// Actions implemented by this broker, in protocol order. Both scopes accept
/// all of them; the session scope additionally confines their parameters.
const ACTIONS: [&str; 21] = [
    "hello",
    "status",
    "snapshots",
    "browse",
    "backup_start",
    "index_refresh_start",
    "automation_set",
    "pause_set",
    "restore_copy",
    "restore_plan",
    "restore_replace",
    "restores",
    "restore_undo",
    "restore_redo",
    "restore_discard",
    "items",
    "item_plan",
    "item_restore",
    "search",
    "versions",
    "preview",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerScope {
    /// An authenticated administrator: Polkit `auth_admin` locally or the SSH
    /// forced command. Kept versions and copies are bound to `restore_home`.
    Admin {
        restore_home: HomeBinding,
        requested_by: u32,
    },
    /// The passwordless desktop session of `uid`, confined to its own `home`.
    Session { home: HomeBinding, uid: u32 },
}

impl BrokerScope {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Admin { .. } => "admin",
            Self::Session { .. } => "session",
        }
    }

    pub fn home(&self) -> &HomeBinding {
        match self {
            Self::Admin { restore_home, .. } => restore_home,
            Self::Session { home, .. } => home,
        }
    }

    /// The UID recorded as the requester of in-place restores.
    pub fn caller(&self) -> u32 {
        match self {
            Self::Admin { requested_by, .. } => *requested_by,
            Self::Session { uid, .. } => *uid,
        }
    }

    /// Journal identifier of failure diagnostics.
    pub fn log_identifier(&self) -> &'static str {
        match self {
            Self::Admin { .. } => "boxup-remote",
            Self::Session { .. } => "boxup-session",
        }
    }

    fn restore_scope(&self) -> RestoreScope {
        match self {
            Self::Admin { .. } => RestoreScope::Admin,
            Self::Session { .. } => RestoreScope::Session,
        }
    }

    /// The only place that builds in-place engine requests, for the brokers
    /// and for the CLI's in-process restores of user-owned profiles.
    pub fn in_place_request(
        &self,
        snapshot: String,
        paths: Vec<String>,
        record_seed: Option<String>,
        label: Option<String>,
    ) -> InPlaceRequest {
        InPlaceRequest {
            snapshot,
            paths,
            scope: self.restore_scope(),
            home: Some(self.home().clone()),
            requested_by: self.caller(),
            record_seed,
            item: None,
            remap: None,
            label,
        }
    }

    /// Publish paths of the archived home `from_home` into the bound home.
    /// Only an administrator may remap; a session gets `admin_required`.
    pub fn remapped_request(
        &self,
        request: InPlaceRequest,
        from_home: Option<String>,
    ) -> Result<InPlaceRequest> {
        let Some(from) = from_home else {
            return Ok(request);
        };
        ensure!(matches!(self, Self::Admin { .. }), UiRefusal::AdminRequired);
        let remap = HomeRemap {
            from,
            to: self.home().clone(),
        };
        remap.validate().map_err(|_| {
            UiRefusal::InvalidRequest("from_home must be home/NAME, var/home/NAME or root")
        })?;
        Ok(InPlaceRequest {
            remap: Some(remap),
            ..request
        })
    }

    /// In-place request for a live-resolved item.
    pub fn item_request(&self, item: &ResolvedItem, record_seed: Option<String>) -> InPlaceRequest {
        InPlaceRequest {
            item: item.recorded_id(),
            ..self.in_place_request(
                item.snapshot.clone(),
                item.paths.clone(),
                record_seed,
                Some(item.label.clone()),
            )
        }
    }

    /// Item discovery and resolution for the bound home. Custom items that
    /// cannot be read are skipped with a warning note.
    pub fn item_context(&self) -> Result<(ItemContext, Vec<ItemNote>)> {
        let home = self.home();
        let mut context = ItemContext::new(&home.archive_prefix()?)?.with_process_owner(home.uid);
        // Unknown groups make live lookups stricter, never wider.
        if let Some(groups) = crate::items::user_groups(home.uid) {
            context = context.with_viewer_groups(groups);
        }
        let custom =
            load_custom_items(home).and_then(|items| context.clone().with_custom_items(items));
        Ok(match custom {
            Ok(context) => (context, Vec::new()),
            Err(error) => {
                tracing::warn!("ignoring unreadable custom restore items: {error:#}");
                (
                    context,
                    vec![ItemNote::warning(
                        "custom_items_unreadable",
                        "~/.config/boxup/items.toml could not be read; custom items are hidden.",
                    )],
                )
            }
        })
    }
}

/// Where a restore failed, for the error code and the redacted journal entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RestoreStep {
    #[error("destination preparation")]
    Destination,
    #[error("backend preflight")]
    Backend,
    #[error("live restore")]
    Restore,
    #[error("restored copy permissions")]
    Access,
    #[error("restore history")]
    History,
}

/// `restore_copy` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyResult {
    pub destination: PathBuf,
    pub files: u64,
    pub bytes: u64,
    pub snapshot_id: String,
}

/// Stable protocol view of an in-place restore record. Staging paths and
/// inode bookkeeping stay internal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreSummary {
    pub id: String,
    pub state: RecordState,
    pub snapshot: String,
    pub snapshot_id: String,
    pub item: Option<String>,
    pub label: Option<String>,
    pub requested_by: u32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub files: u64,
    pub bytes: u64,
    pub kept_root: PathBuf,
    pub kept_bytes: u64,
    pub can_undo: bool,
    pub can_redo: bool,
    pub can_discard: bool,
    pub entries: Vec<RestoreSummaryEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreSummaryEntry {
    pub archive_path: String,
    pub target: PathBuf,
    pub kept: PathBuf,
    pub previous: EntryKind,
    pub state: EntryState,
}

impl From<&RestoreRecord> for RestoreSummary {
    fn from(record: &RestoreRecord) -> Self {
        Self {
            id: record.id.clone(),
            state: record.state,
            snapshot: record.snapshot.clone(),
            snapshot_id: record.snapshot_id.clone(),
            item: record.item.clone(),
            label: record.label.clone(),
            requested_by: record.requested_by,
            created_at: record.created_at,
            updated_at: record.updated_at,
            files: record.files,
            bytes: record.bytes,
            kept_root: record.kept_root.clone(),
            kept_bytes: record.kept_bytes,
            can_undo: record.can_swap()
                && matches!(record.state, RecordState::Applied | RecordState::Partial),
            // A partial record whose undo or redo stopped halfway can go
            // forward again from the entries already taken back.
            can_redo: record.can_swap()
                && (record.state == RecordState::Undone
                    || (record.state == RecordState::Partial
                        && record
                            .entries
                            .iter()
                            .any(|entry| entry.state == EntryState::Reverted))),
            can_discard: matches!(
                record.state,
                RecordState::Applied
                    | RecordState::Undone
                    | RecordState::Partial
                    | RecordState::Failed
            ),
            entries: record
                .entries
                .iter()
                .map(|entry| RestoreSummaryEntry {
                    archive_path: entry.archive_path.clone(),
                    target: entry.target.clone(),
                    kept: entry.kept.clone(),
                    previous: entry.previous,
                    state: entry.state,
                })
                .collect(),
        }
    }
}

/// `preview` result. Text is returned only for valid UTF-8 without NUL bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preview {
    pub snapshot: String,
    pub snapshot_id: String,
    pub path: String,
    pub state: PreviewState,
    pub size: Option<u64>,
    pub text: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewState {
    Text,
    Binary,
    Absent,
    NotRegularFile,
    TooLarge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryChange {
    Undo,
    Redo,
    Discard,
}

pub struct Broker<'a> {
    config: &'a Config,
    scope: BrokerScope,
    system: &'a dyn SystemOps,
    /// Fake proc tree for running-application checks in tests.
    #[cfg(test)]
    proc_root: Option<PathBuf>,
}

impl<'a> Broker<'a> {
    pub fn new(config: &'a Config, scope: BrokerScope, system: &'a dyn SystemOps) -> Self {
        Self {
            config,
            scope,
            system,
            #[cfg(test)]
            proc_root: None,
        }
    }

    pub fn scope(&self) -> &BrokerScope {
        &self.scope
    }

    /// Actions this broker accepts in its scope.
    pub fn capabilities(&self) -> Vec<&'static str> {
        ACTIONS.to_vec()
    }

    pub async fn handle<B: Backend + ?Sized>(
        &self,
        backend: &B,
        request: UiRequest,
    ) -> Result<UiEnvelope> {
        validate_request(&request)?;
        let request_id = request.request_id;
        let config = self.config;
        let host = &config.host.id;
        let data = match request.action {
            UiAction::Hello => json!({
                "boxup_version": env!("CARGO_PKG_VERSION"),
                "protocol": UI_PROTOCOL_VERSION,
                "host": host,
                "scope": self.scope.name(),
                "home": self.scope.home().path,
                "capabilities": self.capabilities(),
            }),
            UiAction::Status => serde_json::to_value(load_ui_status(
                host.clone(),
                &config.index.path,
                &config.backup.state_dir,
                config.schedule.due_hours,
                &config.repository.location,
                self.system
                    .unit_enabled(&format!("boxup-backup-desktop@{host}.timer"))
                    || self
                        .system
                        .unit_enabled(&format!("boxup-backup-server@{host}.timer")),
                self.system
                    .unit_enabled(&format!("boxup-index@{host}.timer")),
            )?)?,
            UiAction::Snapshots => serde_json::to_value(cached_snapshots(
                &config.index.path,
                &config.repository.location,
            )?)?,
            UiAction::Browse {
                snapshot,
                parent,
                offset,
                limit,
                compare: false,
            } => serde_json::to_value(cached_directory(
                &config.index.path,
                &config.repository.location,
                &snapshot,
                &parent,
                offset,
                limit,
            )?)?,
            // Metadata-only comparison, confined to the bound home in both scopes.
            UiAction::Browse {
                snapshot,
                parent,
                offset,
                limit,
                compare: true,
            } => serde_json::to_value(cached_directory_compare(
                &config.index.path,
                &config.repository.location,
                &snapshot,
                &parent,
                offset,
                limit,
                Some(&self.scope.home().path),
            )?)?,
            UiAction::BackupStart => {
                self.system
                    .start_unit(&format!("boxup-backup-now@{host}.service"))?;
                json!({"accepted": true})
            }
            UiAction::IndexRefreshStart => {
                self.system
                    .start_unit(&format!("boxup-index@{host}.service"))?;
                json!({"accepted": true})
            }
            UiAction::AutomationSet { enabled } => {
                // Disabling silently stops unattended backups, so only an
                // administrator may do it; a session may only turn them on,
                // and not after an administrator turned them off. The helper
                // checks that marker under the lock that serializes all
                // automation changes, so a concurrent disable always wins.
                let change = if !enabled {
                    self.require_admin()?;
                    AutomationChange::Disable
                } else if matches!(self.scope, BrokerScope::Session { .. }) {
                    AutomationChange::EnableUnlessAdminDisabled
                } else {
                    AutomationChange::Enable
                };
                self.system.set_automation(host, change)?;
                json!({"enabled": enabled})
            }
            // Unlike disabling automation, a pause always ends by itself, so
            // the session may set one. Running jobs notice it and stop.
            UiAction::PauseSet { minutes: 0 } => {
                crate::pause::clear_pause(&config.backup.state_dir)?;
                // Catch up at once on what the pause deferred; a backup that
                // is not due ends quietly, and its success queues the index.
                let catch_up = self
                    .system
                    .unit_enabled(&format!("boxup-backup-desktop@{host}.timer"))
                    || self
                        .system
                        .unit_enabled(&format!("boxup-backup-server@{host}.timer"));
                if catch_up {
                    self.system
                        .start_unit(&format!("boxup-backup-due@{host}.service"))?;
                }
                json!({"paused_until": null, "catch_up": catch_up})
            }
            UiAction::PauseSet { minutes } => {
                ensure!(
                    minutes <= crate::pause::MAX_PAUSE_MINUTES,
                    UiRefusal::InvalidRequest("a pause lasts at most 720 minutes")
                );
                let until = crate::pause::set_pause(&config.backup.state_dir, minutes)?;
                json!({"paused_until": until})
            }
            UiAction::RestoreCopy {
                snapshot,
                path,
                paths,
            } => {
                let paths = selection(path, paths)?;
                serde_json::to_value(
                    self.restore_copy(backend, &request_id, &snapshot, &paths)
                        .await?,
                )?
            }
            UiAction::RestorePlan {
                snapshot,
                path,
                paths,
                from_home,
            } => {
                let paths = selection(path, paths)?;
                self.confine_paths(&paths)?;
                let request = self.scope.remapped_request(
                    self.scope.in_place_request(snapshot, paths, None, None),
                    from_home,
                )?;
                backend.preflight().await.context(RestoreStep::Backend)?;
                let plan = plan_in_place(backend, config, &request)
                    .await
                    .map_err(|error| at_step(error, RestoreStep::Restore))?;
                serde_json::to_value(&plan)?
            }
            UiAction::RestoreReplace {
                snapshot,
                path,
                paths,
                confirmation,
                label,
                from_home,
            } => {
                ensure!(
                    confirmation.eq_ignore_ascii_case("replace"),
                    UiRefusal::ConfirmationRequired
                );
                let paths = selection(path, paths)?;
                self.confine_paths(&paths)?;
                let request = self.scope.remapped_request(
                    self.scope
                        .in_place_request(snapshot, paths, Some(request_id.clone()), label),
                    from_home,
                )?;
                backend.preflight().await.context(RestoreStep::Backend)?;
                let record = restore_in_place(backend, config, &request, |_| {})
                    .await
                    .map_err(|error| at_step(error, RestoreStep::Restore))?;
                serde_json::to_value(RestoreSummary::from(&record))?
            }
            UiAction::Restores => {
                let caller = match &self.scope {
                    BrokerScope::Admin { .. } => None,
                    BrokerScope::Session { uid, .. } => Some(*uid),
                };
                let restores: Vec<RestoreSummary> = list_restores(config, caller)
                    .context(RestoreStep::History)?
                    .iter()
                    .map(RestoreSummary::from)
                    .collect();
                json!({"restores": restores})
            }
            UiAction::RestoreUndo { id } => self.change_history(&id, HistoryChange::Undo)?,
            UiAction::RestoreRedo { id } => self.change_history(&id, HistoryChange::Redo)?,
            UiAction::RestoreDiscard { id } => self.change_history(&id, HistoryChange::Discard)?,
            UiAction::Items { snapshot } => {
                let (context, notes) = self.scope.item_context()?;
                let index = Index::open_read_only(&config.index.path)?;
                let items =
                    discover_cached(&index, &config.repository.location, &snapshot, &context)?;
                json!({"source": "cache", "snapshot": snapshot, "items": items, "notes": notes})
            }
            UiAction::ItemPlan { snapshot, item } => {
                let item = self.resolve_item(backend, &snapshot, &item).await?;
                let request = self.scope.item_request(&item, None);
                let plan = plan_in_place(backend, config, &request)
                    .await
                    .map_err(|error| at_step(error, RestoreStep::Restore))?;
                json!({"item": item, "plan": plan})
            }
            UiAction::ItemRestore {
                snapshot,
                item,
                confirmation,
            } => {
                ensure!(
                    confirmation.eq_ignore_ascii_case("replace"),
                    UiRefusal::ConfirmationRequired
                );
                let item = self.resolve_item(backend, &snapshot, &item).await?;
                ensure!(item.running_apps.is_empty(), UiRefusal::AppsRunning);
                let request = self.scope.item_request(&item, Some(request_id.clone()));
                let record = restore_in_place(backend, config, &request, |_| {})
                    .await
                    .map_err(|error| at_step(error, RestoreStep::Restore))?;
                json!({
                    "restore": RestoreSummary::from(&record),
                    "post_actions": item.post_actions,
                    "notes": item.notes,
                })
            }
            UiAction::Search {
                query,
                all_snapshots,
                offset,
                limit,
            } => {
                validate_search(&query, offset, limit)?;
                let page = cached_search(
                    &config.index.path,
                    &config.repository.location,
                    &query,
                    all_snapshots,
                    offset,
                    limit,
                )?;
                let mut data = serde_json::to_value(page)?;
                data["source"] = json!("cache");
                data
            }
            UiAction::Versions { path } => {
                let path = archive_path(&path)
                    .map_err(|_| UiRefusal::InvalidRequest("invalid archive path"))?;
                let versions =
                    cached_versions(&config.index.path, &config.repository.location, &path)?;
                json!({"source": "cache", "path": path, "versions": versions})
            }
            UiAction::Preview { snapshot, path } => {
                serde_json::to_value(self.preview(backend, &snapshot, &path).await?)?
            }
        };
        success(request_id, data)
    }

    /// Resolve an item live for the bound home; every path must pass the
    /// session confinement before any plan or restore.
    async fn resolve_item<B: Backend + ?Sized>(
        &self,
        backend: &B,
        snapshot: &str,
        item: &str,
    ) -> Result<ResolvedItem> {
        let (context, _) = self.scope.item_context()?;
        #[cfg(test)]
        let context = match &self.proc_root {
            Some(root) => context.with_proc_root(root),
            None => context,
        };
        backend.preflight().await.context(RestoreStep::Backend)?;
        let item = resolve_live(backend, self.config, snapshot, item, &context)
            .await
            .map_err(|error| at_step(error, RestoreStep::Restore))?;
        self.confine_paths(&item.paths)?;
        Ok(item)
    }

    async fn preview<B: Backend + ?Sized>(
        &self,
        backend: &B,
        snapshot: &str,
        path: &str,
    ) -> Result<Preview> {
        let path =
            archive_path(path).map_err(|_| UiRefusal::InvalidRequest("invalid archive path"))?;
        self.confine_paths(std::slice::from_ref(&path))?;
        let required_uid = match &self.scope {
            BrokerScope::Admin { .. } => None,
            BrokerScope::Session { uid, .. } => Some(*uid),
        };
        backend.preflight().await.context(RestoreStep::Backend)?;
        let read = preview_archived_file(
            backend,
            self.config,
            snapshot,
            &path,
            MAX_PREVIEW_BYTES,
            required_uid,
        )
        .await
        .map_err(|error| at_step(error, RestoreStep::Restore))?;
        let (state, text) = match read.file {
            ArchivedFile::Absent => (PreviewState::Absent, None),
            ArchivedFile::Refused(ArchivedReadRefusal::NotRegularFile { .. }) => {
                (PreviewState::NotRegularFile, None)
            }
            ArchivedFile::Refused(ArchivedReadRefusal::TooLarge { .. }) => {
                (PreviewState::TooLarge, None)
            }
            ArchivedFile::Content(content) => match String::from_utf8(content) {
                Ok(text) if !text.contains('\0') => (PreviewState::Text, Some(text)),
                _ => (PreviewState::Binary, None),
            },
        };
        Ok(Preview {
            snapshot: read.snapshot,
            snapshot_id: read.snapshot_id,
            path: read.path,
            state,
            size: read.size,
            text,
        })
    }

    fn require_admin(&self) -> Result<()> {
        ensure!(
            matches!(self.scope, BrokerScope::Admin { .. }),
            UiRefusal::AdminRequired
        );
        Ok(())
    }

    /// Session restores may only select archived paths strictly below the
    /// caller's home (archive prefix `home/USER`). The restore engine checks
    /// this again; checking first yields the typed `admin_required` refusal.
    fn confine_paths(&self, paths: &[String]) -> Result<()> {
        let BrokerScope::Session { home, .. } = &self.scope else {
            return Ok(());
        };
        for path in normalize_paths(self.config, paths)? {
            ensure!(
                home.contains(&Path::new("/").join(&path)),
                UiRefusal::AdminRequired
            );
        }
        Ok(())
    }

    async fn restore_copy<B: Backend + ?Sized>(
        &self,
        backend: &B,
        request_id: &str,
        snapshot: &str,
        paths: &[String],
    ) -> Result<CopyResult> {
        self.confine_paths(paths)?;
        let home = self.scope.home();
        let host = &self.config.host.id;
        let target = restore_target(&home.path, host, "restore", request_id)?;
        prepare_restore_containers(home, host).context(RestoreStep::Destination)?;
        backend.preflight().await.context(RestoreStep::Backend)?;
        let required_uid = match &self.scope {
            BrokerScope::Admin { .. } => None,
            BrokerScope::Session { uid, .. } => Some(*uid),
        };
        let plan = restore_copy_owned(
            backend,
            self.config,
            snapshot,
            paths,
            &target,
            required_uid,
            |staged| normalize_user_copy(staged, home).context(RestoreStep::Access),
        )
        .await
        .map_err(|error| at_step(error, RestoreStep::Restore))?;
        Ok(CopyResult {
            destination: target,
            files: plan.files,
            bytes: plan.bytes,
            snapshot_id: plan.snapshot_id,
        })
    }

    fn change_history(&self, id: &str, change: HistoryChange) -> Result<serde_json::Value> {
        self.confine_record(id)?;
        let config = self.config;
        let scope = self.scope.restore_scope();
        let caller = self.scope.caller();
        let home = Some(self.scope.home());
        let record = match change {
            HistoryChange::Undo => {
                swap_restore(config, id, RecordState::Undone, scope, caller, home)
            }
            HistoryChange::Redo => {
                swap_restore(config, id, RecordState::Applied, scope, caller, home)
            }
            HistoryChange::Discard => discard_restore(config, id, scope, caller, home),
        }
        .context(RestoreStep::History)?;
        Ok(serde_json::to_value(RestoreSummary::from(&record))?)
    }

    /// A session may change only its own records inside its home. The engine
    /// re-checks this under the journal lock; checking first turns a foreign
    /// record into the typed `admin_required` refusal.
    fn confine_record(&self, id: &str) -> Result<()> {
        let BrokerScope::Session { home, uid } = &self.scope else {
            return Ok(());
        };
        validate_id("restore id", id)
            .map_err(|_| UiRefusal::InvalidRequest("invalid restore ID"))?;
        let Ok(record) = load_record(&self.config.backup.state_dir, id) else {
            return Ok(());
        };
        ensure!(
            record.requested_by == *uid
                && home.contains(&record.kept_root)
                && record
                    .entries
                    .iter()
                    .all(|entry| home.contains(&entry.target) && home.contains(&entry.kept)),
            UiRefusal::AdminRequired
        );
        Ok(())
    }
}

/// Client input of a cached search. It is checked before the cache is opened,
/// so invalid input is `invalid_request` while cache and lock failures keep
/// their own codes.
fn validate_search(query: &str, offset: usize, limit: usize) -> Result<()> {
    let query = query.trim();
    ensure!(
        !query.is_empty(),
        UiRefusal::InvalidRequest("search query cannot be empty")
    );
    ensure!(
        query.len() <= crate::index::MAX_QUERY_BYTES && !query.contains('\0'),
        UiRefusal::InvalidRequest("search query is too long or contains a NUL character")
    );
    ensure!(
        (1..=crate::index::MAX_PAGE_LIMIT).contains(&limit),
        UiRefusal::InvalidRequest("search limit must be between 1 and 500")
    );
    ensure!(
        offset <= crate::index::MAX_PAGE_OFFSET,
        UiRefusal::InvalidRequest("search offset is too large")
    );
    Ok(())
}

/// Attach `step` unless a more specific step was already recorded inside.
fn at_step(error: anyhow::Error, step: RestoreStep) -> anyhow::Error {
    if error.downcast_ref::<RestoreStep>().is_some() {
        error
    } else {
        error.context(step)
    }
}

/// Read one bounded request.
pub fn read_request<R: Read>(input: R) -> Result<UiRequest> {
    let mut bytes = Vec::new();
    input
        .take(MAX_REQUEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("failed to read request")?;
    ensure!(
        bytes.len() as u64 <= MAX_REQUEST_BYTES,
        "request is too large"
    );
    serde_json::from_slice(&bytes).context("invalid request JSON")
}

/// Response to input that could not be parsed as a request at all. Parser
/// messages describe only the client's own input.
pub fn invalid_request_response(error: &anyhow::Error) -> UiEnvelope {
    failure("invalid".into(), "invalid_request", format!("{error:#}"))
}

/// Map an error to a stable code and a public message without internal data.
pub fn broker_error(error: &anyhow::Error) -> (&'static str, &'static str) {
    let code = classify_error(error);
    if code != "operation_failed" {
        return (code, public_error_message(error));
    }
    match error.downcast_ref::<RestoreStep>() {
        Some(RestoreStep::Destination) => (
            "restore_destination",
            "The restore directory could not be prepared. Check its permissions and staging filesystem.",
        ),
        Some(RestoreStep::Backend) => (
            "restore_backend",
            "Borg could not start. Check the installed Borg version and repository credentials on the host.",
        ),
        Some(RestoreStep::Restore) => (
            "restore_failed",
            "Live validation or extraction failed. Check the selected snapshot, restore limits and host journal.",
        ),
        Some(RestoreStep::Access) => (
            "restore_permissions",
            "The restored copy could not be handed to the restore user, so nothing was published. Check the host journal before retrying.",
        ),
        Some(RestoreStep::History) => (
            "restore_history",
            "The restore history entry could not be changed. It may be unknown, already changed or discarded.",
        ),
        None => (code, public_error_message(error)),
    }
}

/// Failure envelope without side effects.
pub fn failure_envelope(request_id: &str, error: &anyhow::Error) -> UiEnvelope {
    let (code, message) = broker_error(error);
    failure(request_id.to_owned(), code, message)
}

/// Failure envelope plus a redacted journal entry under `identifier`.
pub fn failure_response(
    identifier: &str,
    request_id: &str,
    action: &str,
    error: &anyhow::Error,
) -> UiEnvelope {
    let (code, _) = broker_error(error);
    log_failure(identifier, request_id, action, code, error);
    failure_envelope(request_id, error)
}

pub fn failure_diagnostic(
    request_id: &str,
    action: &str,
    code: &str,
    error: &anyhow::Error,
) -> String {
    let request_id = if validate_id("request", request_id).is_ok() {
        request_id
    } else {
        "invalid"
    };
    let stage = error
        .downcast_ref::<RestoreStep>()
        .map(ToString::to_string)
        .unwrap_or_else(|| "request validation or dispatch".into());
    let errno = error.chain().find_map(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error)
            .or_else(|| cause.downcast_ref::<Errno>().map(|errno| *errno as i32))
    });
    // Never serialize raw errors: Borg output and configuration errors may contain secrets.
    format!(
        "Boxup UI request failed: request={request_id} action={action} code={code} stage={stage} errno={errno:?}"
    )
}

pub fn log_failure(
    identifier: &str,
    request_id: &str,
    action: &str,
    code: &str,
    error: &anyhow::Error,
) {
    let message = failure_diagnostic(request_id, action, code, error);
    eprintln!("{message}");
    if let Ok(socket) = std::os::unix::net::UnixDatagram::unbound() {
        let _ = socket.set_nonblocking(true);
        let _ = socket.send_to(
            format!("PRIORITY=3\nSYSLOG_IDENTIFIER={identifier}\nMESSAGE={message}").as_bytes(),
            "/run/systemd/journal/socket",
        );
    }
}

/// Print one response line; a response that cannot be serialized exits 1.
pub fn write_response(response: &UiEnvelope) {
    match serde_json::to_string(response) {
        Ok(output) => println!("{output}"),
        Err(error) => {
            eprintln!("failed to serialize response: {error}");
            std::process::exit(1);
        }
    }
}
