use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use nix::errno::Errno;
use nix::fcntl::{AT_FDCWD, AtFlags, OFlag, openat, readlinkat};
use nix::sys::stat::{FileStat, Mode, fstat, fstatat};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::domain::{ArchiveItem, FileType, JobRecord, JobState, Snapshot, utc_now};
use crate::index::{Index, IndexStatus, PathVersion, SearchResult};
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
    /// End of the pause in effect, if Boxup is paused.
    pub paused_until: Option<DateTime<Utc>>,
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
    /// An application the item needs closed is running for the bound user.
    #[error("close the running applications of this item first")]
    AppsRunning,
    /// The live snapshot does not contain the requested item.
    #[error("the item is not in the snapshot")]
    NotInSnapshot,
    #[error("unsupported UI protocol version")]
    UnsupportedVersion,
    #[error("replacement was not confirmed")]
    ConfirmationRequired,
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
        /// Add a metadata-only comparison with the live filesystem.
        #[serde(default)]
        compare: bool,
    },
    BackupStart,
    IndexRefreshStart,
    AutomationSet {
        enabled: bool,
    },
    /// Defer background work for `minutes` (at most a bounded while), or
    /// end the pause with `0`. See [`crate::pause`].
    PauseSet {
        minutes: u32,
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
        /// Archived home (`home/NAME`, `var/home/NAME` or `root`) whose paths
        /// are published into the bound home. Administrator only.
        #[serde(default)]
        from_home: Option<String>,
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
        /// Archived home (`home/NAME`, `var/home/NAME` or `root`) whose paths
        /// are published into the bound home. Administrator only.
        #[serde(default)]
        from_home: Option<String>,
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
    /// Actions that run Borg or change the restore journal. Only these can
    /// hold the repository lock long enough to delay backups.
    pub fn uses_repository(&self) -> bool {
        matches!(
            self,
            Self::RestoreCopy { .. }
                | Self::RestorePlan { .. }
                | Self::RestoreReplace { .. }
                | Self::RestoreUndo { .. }
                | Self::RestoreRedo { .. }
                | Self::RestoreDiscard { .. }
                | Self::ItemPlan { .. }
                | Self::ItemRestore { .. }
                | Self::Preview { .. }
        )
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Hello => "hello",
            Self::Status => "status",
            Self::Snapshots => "snapshots",
            Self::Browse { .. } => "browse",
            Self::BackupStart => "backup_start",
            Self::IndexRefreshStart => "index_refresh_start",
            Self::AutomationSet { .. } => "automation_set",
            Self::PauseSet { .. } => "pause_set",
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
        UiRefusal::UnsupportedVersion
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
        paused_until: crate::pause::paused_until(state_dir),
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

/// Cached search results; the SQLite index is never trusted for restores.
#[derive(Debug, Clone, Serialize)]
pub struct UiSearchPage {
    #[serde(flatten)]
    pub page: UiPage<SearchResult>,
    /// When set, `total` is only a lower bound of the number of matches.
    pub total_capped: bool,
}

/// Page through cached search results of the newest or of all snapshots.
pub fn cached_search(
    index_path: &Path,
    repository_location: &str,
    query: &str,
    all_snapshots: bool,
    offset: usize,
    limit: usize,
) -> Result<UiSearchPage> {
    ensure!(
        (1..=crate::index::MAX_PAGE_LIMIT).contains(&limit),
        "search limit must be between 1 and 500"
    );
    ensure!(
        offset <= crate::index::MAX_PAGE_OFFSET,
        "search offset is too large"
    );
    let index = Index::open_read_only(index_path)?;
    let page = index.search_page(
        repository_location,
        UI_INDEX_MAX_AGE,
        query,
        None,
        all_snapshots,
        offset..offset + limit,
    )?;
    Ok(UiSearchPage {
        page: UiPage {
            entries: page.results,
            offset,
            limit,
            total: page.total,
            truncated: page.total_capped || offset.saturating_add(limit) < page.total,
        },
        total_capped: page.total_capped,
    })
}

/// Cached version history of one archive path, oldest version first.
pub fn cached_versions(
    index_path: &Path,
    repository_location: &str,
    path: &str,
) -> Result<Vec<PathVersion>> {
    let path = archive_path(path)?;
    Index::open_read_only(index_path)?.path_versions(repository_location, UI_INDEX_MAX_AGE, &path)
}

/// Normalize user input such as `/home/user/file/` to the archive-relative
/// `home/user/file`. Only literal paths are accepted: no `.`/`..` or empty parts.
pub fn archive_path(path: &str) -> Result<String> {
    ensure!(path.len() <= 4096, "archive path is too long");
    let path = path.trim_start_matches('/').trim_end_matches('/');
    ensure!(!path.is_empty(), "archive path cannot be empty");
    ensure!(
        !path.contains('\0')
            && path
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != ".."),
        "archive path must be a normalized literal path"
    );
    Ok(path.to_owned())
}

/// Live state of an archived entry, derived from metadata only.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LiveState {
    /// Same type, size and mtime (to the second); symlinks compare their target.
    Same,
    Changed,
    Missing,
    TypeChanged,
    /// Not comparable: unreadable, symlinked ancestor or incomplete metadata.
    Unknown,
    OutOfScope,
}

/// The current filesystem metadata next to an archived entry.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LiveComparison {
    pub state: LiveState,
    pub kind: Option<FileType>,
    pub size: Option<u64>,
    pub mtime: Option<DateTime<Utc>>,
}

impl LiveComparison {
    fn only(state: LiveState) -> Self {
        Self {
            state,
            kind: None,
            size: None,
            mtime: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BrowseEntry {
    #[serde(flatten)]
    pub item: ArchiveItem,
    pub live: LiveComparison,
}

/// Cached directory listing with a metadata-only live comparison per entry.
pub fn cached_directory_compare(
    index_path: &Path,
    repository_location: &str,
    snapshot: &str,
    parent: &str,
    offset: usize,
    limit: usize,
    scope: Option<&Path>,
) -> Result<UiPage<BrowseEntry>> {
    let page = cached_directory(
        index_path,
        repository_location,
        snapshot,
        parent,
        offset,
        limit,
    )?;
    Ok(UiPage {
        entries: compare_live(&page.entries, scope),
        offset: page.offset,
        limit: page.limit,
        total: page.total,
        truncated: page.truncated,
    })
}

/// Compare archived entries with `/` + archive path without following any
/// symlink below `scope` and without reading file contents. Entries outside
/// an absolute `scope` are reported as out of scope; a relative or unopenable
/// scope makes every in-scope entry unknown.
pub fn compare_live(entries: &[ArchiveItem], scope: Option<&Path>) -> Vec<BrowseEntry> {
    let mut tree = LiveTree::open(scope.unwrap_or(Path::new("/")));
    entries
        .iter()
        .map(|item| BrowseEntry {
            live: tree.compare(item),
            item: item.clone(),
        })
        .collect()
}

struct LiveTree<'a> {
    root: &'a Path,
    root_fd: Option<OwnedFd>,
    parent: Option<(PathBuf, std::result::Result<OwnedFd, LiveState>)>,
}

impl<'a> LiveTree<'a> {
    fn open(root: &'a Path) -> Self {
        // The scope itself is trusted caller input and may be reached via a
        // symlink (for example a symlinked /home); nothing below it is followed.
        let root_fd = root
            .is_absolute()
            .then(|| {
                openat(
                    AT_FDCWD,
                    root,
                    OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
                    Mode::empty(),
                )
                .ok()
            })
            .flatten();
        Self {
            root,
            root_fd,
            parent: None,
        }
    }

    fn compare(&mut self, item: &ArchiveItem) -> LiveComparison {
        let Ok(relative) = archive_path(&item.path) else {
            return LiveComparison::only(LiveState::Unknown);
        };
        let live = Path::new("/").join(relative);
        if !self.root.is_absolute() {
            return LiveComparison::only(LiveState::Unknown);
        }
        let Ok(below) = live.strip_prefix(self.root) else {
            return LiveComparison::only(LiveState::OutOfScope);
        };
        let Some(root_fd) = &self.root_fd else {
            return LiveComparison::only(LiveState::Unknown);
        };
        let (Some(parent), Some(name)) = (below.parent(), below.file_name()) else {
            // The entry is the scope directory itself.
            return match fstat(root_fd) {
                Ok(stat) => classify_live(item, &stat, || None),
                Err(_) => LiveComparison::only(LiveState::Unknown),
            };
        };
        if self
            .parent
            .as_ref()
            .is_none_or(|(cached, _)| cached != parent)
        {
            self.parent = Some((parent.to_owned(), open_below(root_fd, parent)));
        }
        let directory = match &self.parent {
            Some((_, Ok(directory))) => directory,
            Some((_, Err(state))) => return LiveComparison::only(*state),
            None => return LiveComparison::only(LiveState::Unknown),
        };
        match fstatat(directory, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) => classify_live(item, &stat, || readlinkat(directory, name).ok()),
            Err(Errno::ENOENT | Errno::ENOTDIR) => LiveComparison::only(LiveState::Missing),
            Err(_) => LiveComparison::only(LiveState::Unknown),
        }
    }
}

/// Open `relative` below `root` one component at a time, refusing symlinks.
fn open_below(root: &OwnedFd, relative: &Path) -> std::result::Result<OwnedFd, LiveState> {
    let mut current = root.try_clone().map_err(|_| LiveState::Unknown)?;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(LiveState::Unknown);
        };
        current = match openat(
            &current,
            name,
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(next) => next,
            Err(Errno::ENOENT) => return Err(LiveState::Missing),
            Err(Errno::ENOTDIR | Errno::ELOOP) => {
                // A symlinked ancestor is never traversed; any other
                // non-directory means the archived path no longer exists.
                return Err(
                    match fstatat(&current, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
                        Ok(stat) if live_file_type(&stat) == FileType::Symlink => {
                            LiveState::Unknown
                        }
                        Ok(_) | Err(Errno::ENOENT) => LiveState::Missing,
                        Err(_) => LiveState::Unknown,
                    },
                );
            }
            Err(_) => return Err(LiveState::Unknown),
        };
    }
    Ok(current)
}

fn live_file_type(stat: &FileStat) -> FileType {
    match stat.st_mode & libc::S_IFMT {
        libc::S_IFREG => FileType::File,
        libc::S_IFDIR => FileType::Directory,
        libc::S_IFLNK => FileType::Symlink,
        libc::S_IFIFO => FileType::Fifo,
        libc::S_IFBLK => FileType::BlockDevice,
        libc::S_IFCHR => FileType::CharDevice,
        libc::S_IFSOCK => FileType::Socket,
        _ => FileType::Other,
    }
}

fn classify_live(
    item: &ArchiveItem,
    stat: &FileStat,
    link_target: impl FnOnce() -> Option<std::ffi::OsString>,
) -> LiveComparison {
    let kind = live_file_type(stat);
    let size = u64::try_from(stat.st_size).unwrap_or(0);
    let same_mtime = item
        .mtime
        .map(|archived| archived.timestamp() == stat.st_mtime);
    let state = if kind != item.kind {
        LiveState::TypeChanged
    } else {
        match (kind, &item.link_target) {
            (FileType::Symlink, Some(target)) => match link_target() {
                Some(live) if live.as_bytes() == target.as_bytes() => LiveState::Same,
                Some(_) => LiveState::Changed,
                None => LiveState::Unknown,
            },
            (FileType::File, _) if size != item.size => LiveState::Changed,
            // Directory and special-file sizes are filesystem-specific.
            _ => match same_mtime {
                Some(true) => LiveState::Same,
                Some(false) => LiveState::Changed,
                None => LiveState::Unknown,
            },
        }
    };
    LiveComparison {
        state,
        kind: Some(kind),
        size: Some(size),
        mtime: DateTime::from_timestamp(
            stat.st_mtime,
            u32::try_from(stat.st_mtime_nsec).unwrap_or(0),
        ),
    }
}

// anyhow's downcast also finds typed errors below added context layers.
fn refusal(error: &anyhow::Error) -> Option<UiRefusal> {
    if let Some(refusal) = error.downcast_ref::<UiRefusal>() {
        return Some(*refusal);
    }
    if error
        .downcast_ref::<crate::items::NotInSnapshot>()
        .is_some()
    {
        return Some(UiRefusal::NotInSnapshot);
    }
    if error
        .downcast_ref::<crate::items::InvalidItemId>()
        .is_some()
    {
        return Some(UiRefusal::InvalidRequest("invalid or unknown item ID"));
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
        Some(UiRefusal::AppsRunning) => return "apps_running",
        Some(UiRefusal::NotInSnapshot) => return "not_in_snapshot",
        Some(UiRefusal::UnsupportedVersion) => return "unsupported_version",
        Some(UiRefusal::ConfirmationRequired) => return "confirmation_required",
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
        "apps_running" => {
            "Close the applications listed by the item plan before restoring this item."
        }
        "not_in_snapshot" => "The selected snapshot does not contain this item.",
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
        let missing = Err::<(), _>(anyhow::anyhow!("listing"))
            .context(crate::items::NotInSnapshot("this item"))
            .unwrap_err();
        assert_eq!(classify_error(&missing), "not_in_snapshot");
        assert_eq!(
            classify_error(&anyhow::Error::new(UiRefusal::AppsRunning)),
            "apps_running"
        );
        let invalid = selection(None, Vec::new()).unwrap_err();
        assert_eq!(classify_error(&invalid), "invalid_request");
        assert_eq!(
            public_error_message(&invalid),
            "no restore path was selected"
        );
        for text in [
            "admin_required",
            "this action needs administrator authentication",
            // Borg and SSH messages must not be mistaken for client errors.
            "ssh: protocol error",
            "repository write was not confirmed by the server",
        ] {
            assert_eq!(
                classify_error(&anyhow::anyhow!("{text}")),
                "operation_failed"
            );
        }
    }

    #[test]
    fn only_repository_actions_take_the_session_request_lock() {
        let action = |value: serde_json::Value| {
            serde_json::from_value::<UiRequest>(
                serde_json::json!({
                    "protocol": 1, "request_id": "t"
                })
                .as_object()
                .unwrap()
                .clone()
                .into_iter()
                .chain(value.as_object().unwrap().clone())
                .collect(),
            )
            .unwrap()
            .action
        };
        for cached in [
            serde_json::json!({"action": "hello"}),
            serde_json::json!({"action": "status"}),
            serde_json::json!({"action": "restores"}),
            serde_json::json!({"action": "items", "snapshot": "s"}),
            serde_json::json!({"action": "search", "query": "q"}),
        ] {
            assert!(!action(cached).uses_repository());
        }
        for repository in [
            serde_json::json!({"action": "restore_plan", "snapshot": "s", "path": "p"}),
            serde_json::json!({"action": "item_restore", "snapshot": "s", "item": "i",
                "confirmation": "replace"}),
            serde_json::json!({"action": "preview", "snapshot": "s", "path": "p"}),
            serde_json::json!({"action": "restore_discard", "id": "x"}),
        ] {
            assert!(action(repository).uses_repository());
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

    fn cache_fixture(path: &Path) {
        let index = Index::open(path).unwrap();
        for (archive, day) in [("a-01", 1), ("a-02", 2), ("a-03", 3)] {
            let items: Vec<_> = [("notes-1.txt", 1), ("notes-2.txt", 2), ("notes-3.txt", 3)]
                .into_iter()
                .filter(|(name, _)| !(archive == "a-02" && *name == "notes-3.txt"))
                .map(|(name, size)| {
                    let mut item = crate::index::test_support::item(
                        &format!("home/example/{name}"),
                        FileType::File,
                        size,
                        1_767_225_600,
                    );
                    (item.mode, item.uid, item.gid, item.user, item.group) =
                        (None, None, None, None, None);
                    item
                })
                .collect();
            crate::index::test_support::archive(&index, archive, day, &items);
        }
        let connection = rusqlite::Connection::open(path).unwrap();
        connection
            .execute(
                "UPDATE index_meta SET repository_id = ?1, repository_location = '/repo',
                 refresh_generation = 1, refreshed_at = ?2, complete = 1",
                rusqlite::params!["a".repeat(64), utc_now().to_rfc3339()],
            )
            .unwrap();
    }

    #[test]
    fn cached_search_pages_and_labels_truncation() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("index.sqlite3");
        cache_fixture(&path);
        let page = cached_search(&path, "/repo", "notes", false, 0, 2).unwrap();
        assert_eq!(page.page.total, 3);
        assert!(page.page.truncated && !page.total_capped);
        assert!(page.page.entries.iter().all(|r| r.snapshot == "a-03"));
        let all = cached_search(&path, "/repo", "notes", true, 6, 10).unwrap();
        assert_eq!((all.page.total, all.page.entries.len()), (8, 2));
        assert!(!all.page.truncated);
        let json = serde_json::to_value(&all).unwrap();
        for key in [
            "entries",
            "offset",
            "limit",
            "total",
            "truncated",
            "total_capped",
        ] {
            assert!(json.get(key).is_some(), "{key}");
        }
        for (offset, limit) in [(0, 0), (0, 501), (1_000_001, 1)] {
            assert!(cached_search(&path, "/repo", "notes", true, offset, limit).is_err());
        }
        let error = cached_search(&path, "/other", "notes", true, 0, 10).unwrap_err();
        assert_eq!(classify_error(&error), "stale_index");
    }

    #[test]
    fn cached_versions_normalize_literal_paths() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("index.sqlite3");
        cache_fixture(&path);
        let versions = cached_versions(&path, "/repo", "/home/example/notes-3.txt/").unwrap();
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].deleted_after.as_deref(), Some("a-02"));
        assert_eq!(versions[1].first_snapshot, "a-03");
        for invalid in ["", "/", "home/../etc", "home//example", "home/./x"] {
            assert!(
                cached_versions(&path, "/repo", invalid).is_err(),
                "{invalid}"
            );
        }
        assert_eq!(archive_path("//etc/hosts//").unwrap(), "etc/hosts");
        let error = cached_versions(&path, "/other", "home/example").unwrap_err();
        assert_eq!(classify_error(&error), "stale_index");
    }

    #[test]
    fn browse_compare_flag_defaults_to_off() {
        for (extra, expected) in [(None, false), (Some(true), true)] {
            let mut request = serde_json::json!({
                "protocol": UI_PROTOCOL_VERSION,
                "request_id": "browse",
                "action": "browse",
                "snapshot": "a-01",
            });
            if let Some(compare) = extra {
                request["compare"] = compare.into();
            }
            let request: UiRequest = serde_json::from_value(request).unwrap();
            let UiAction::Browse { compare, limit, .. } = request.action else {
                panic!("browse was not parsed");
            };
            assert_eq!((compare, limit), (expected, 200));
        }
    }

    mod live {
        use super::super::*;
        use std::fs;
        use std::os::unix::fs::symlink;

        const BASE: i64 = 1_700_000_000;

        /// Path-based, so FIFOs are never opened (that would block).
        fn set_mtime(path: &Path, seconds: i64, nanos: u32) {
            use nix::sys::stat::{UtimensatFlags, utimensat};
            use nix::sys::time::TimeSpec;
            let time = TimeSpec::new(seconds, i64::from(nanos));
            utimensat(
                AT_FDCWD,
                path,
                &time,
                &time,
                UtimensatFlags::NoFollowSymlink,
            )
            .unwrap();
        }

        fn archived(root: &Path, name: &str, kind: FileType, size: u64) -> ArchiveItem {
            ArchiveItem {
                path: root
                    .join(name)
                    .to_str()
                    .unwrap()
                    .trim_start_matches('/')
                    .to_owned(),
                kind,
                size,
                // Sub-second differences are ignored.
                mtime: DateTime::from_timestamp(BASE, 500_000_000),
                mode: None,
                uid: None,
                gid: None,
                user: None,
                group: None,
                link_target: None,
                health: None,
            }
        }

        fn states(entries: &[BrowseEntry]) -> Vec<(&str, LiveState)> {
            entries
                .iter()
                .map(|entry| {
                    (
                        entry.item.path.rsplit('/').next().unwrap(),
                        entry.live.state,
                    )
                })
                .collect()
        }

        #[test]
        fn compare_live_reports_every_state_without_following_symlinks() {
            let temp = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(temp.path()).unwrap();
            let write = |name: &str, contents: &str, seconds: i64| {
                fs::write(root.join(name), contents).unwrap();
                set_mtime(&root.join(name), seconds, 250_000_000);
            };
            write("same.txt", "abc", BASE);
            write("size.txt", "abcd", BASE);
            write("time.txt", "abc", BASE + 10);
            write("no-mtime.txt", "abc", BASE);
            fs::create_dir(root.join("was-file")).unwrap();
            symlink("same.txt", root.join("link")).unwrap();
            symlink("same.txt", root.join("other-link")).unwrap();
            fs::create_dir(root.join("realdir")).unwrap();
            write("realdir/inner.txt", "abc", BASE);
            set_mtime(&root.join("realdir"), BASE, 0);
            symlink("realdir", root.join("linkdir")).unwrap();
            // Opening a FIFO for reading would block: comparison must only lstat.
            nix::unistd::mkfifo(&root.join("pipe"), Mode::S_IRWXU).unwrap();
            set_mtime(&root.join("pipe"), BASE, 0);

            let mut link = archived(&root, "link", FileType::Symlink, 0);
            link.link_target = Some("same.txt".into());
            let mut other_link = archived(&root, "other-link", FileType::Symlink, 0);
            other_link.link_target = Some("elsewhere".into());
            let mut no_mtime = archived(&root, "no-mtime.txt", FileType::File, 3);
            no_mtime.mtime = None;
            let entries = [
                archived(&root, "same.txt", FileType::File, 3),
                archived(&root, "size.txt", FileType::File, 3),
                archived(&root, "time.txt", FileType::File, 3),
                archived(&root, "gone.txt", FileType::File, 3),
                archived(&root, "was-file", FileType::File, 3),
                // Archived as the file the symlink points to: lstat sees a symlink.
                archived(&root, "link", FileType::File, 3),
                link,
                other_link,
                no_mtime,
                archived(&root, "realdir", FileType::Directory, 0),
                archived(&root, "realdir/inner.txt", FileType::File, 3),
                archived(&root, "linkdir/inner.txt", FileType::File, 3),
                archived(&root, "same.txt/child", FileType::File, 3),
                archived(&root, "missingdir/child", FileType::File, 3),
                archived(&root, "pipe", FileType::Fifo, 0),
                archived(Path::new("/"), "etc/boxup-out-of-scope", FileType::File, 3),
            ];
            let compared = compare_live(&entries, Some(&root));
            assert_eq!(
                states(&compared),
                [
                    ("same.txt", LiveState::Same),
                    ("size.txt", LiveState::Changed),
                    ("time.txt", LiveState::Changed),
                    ("gone.txt", LiveState::Missing),
                    ("was-file", LiveState::TypeChanged),
                    ("link", LiveState::TypeChanged),
                    ("link", LiveState::Same),
                    ("other-link", LiveState::Changed),
                    ("no-mtime.txt", LiveState::Unknown),
                    ("realdir", LiveState::Same),
                    ("inner.txt", LiveState::Same),
                    ("inner.txt", LiveState::Unknown),
                    ("child", LiveState::Missing),
                    ("child", LiveState::Missing),
                    ("pipe", LiveState::Same),
                    ("boxup-out-of-scope", LiveState::OutOfScope),
                ]
            );
            assert_eq!(
                compared[0].live,
                LiveComparison {
                    state: LiveState::Same,
                    kind: Some(FileType::File),
                    size: Some(3),
                    mtime: DateTime::from_timestamp(BASE, 250_000_000),
                }
            );
            assert_eq!(compared[4].live.kind, Some(FileType::Directory));
            assert_eq!(compared[5].live.kind, Some(FileType::Symlink));
            assert_eq!(compared[3].live, LiveComparison::only(LiveState::Missing));
            let json = serde_json::to_value(&compared[1]).unwrap();
            assert_eq!(json["type"], "file");
            assert_eq!(json["live"]["state"], "changed");
            assert_eq!(json["live"]["kind"], "file");
            assert_eq!(json["live"]["size"], 4);
            let json = serde_json::to_value(&compared[15]).unwrap();
            assert_eq!(json["live"]["state"], "out_of_scope");
            assert!(json["live"]["kind"].is_null());
        }

        #[test]
        fn compare_live_handles_scope_root_absent_and_relative_scopes() {
            let temp = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(temp.path()).unwrap();
            fs::write(root.join("same.txt"), "abc").unwrap();
            set_mtime(&root.join("same.txt"), BASE, 0);
            set_mtime(&root, BASE, 0);
            let file = archived(&root, "same.txt", FileType::File, 3);
            let mut scope_root = file.clone();
            scope_root.path = root.to_str().unwrap().trim_start_matches('/').to_owned();
            scope_root.kind = FileType::Directory;

            let compared = compare_live(&[scope_root, file.clone()], Some(&root));
            assert_eq!(compared[0].live.state, LiveState::Same);
            assert_eq!(compared[1].live.state, LiveState::Same);
            // Without a scope everything below `/` is compared.
            assert_eq!(
                compare_live(std::slice::from_ref(&file), None)[0]
                    .live
                    .state,
                LiveState::Same
            );
            for scope in [Path::new("relative"), &root.join("absent")] {
                let state = compare_live(std::slice::from_ref(&file), Some(scope))[0]
                    .live
                    .state;
                assert!(matches!(state, LiveState::Unknown | LiveState::OutOfScope));
            }
            assert_eq!(
                compare_live(std::slice::from_ref(&file), Some(Path::new("relative")))[0]
                    .live
                    .state,
                LiveState::Unknown
            );
            let mut malformed = file;
            malformed.path = format!("{}/../same.txt", malformed.path);
            assert_eq!(
                compare_live(&[malformed], Some(&root))[0].live.state,
                LiveState::Unknown
            );
        }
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
