//! In-place restore with retained previous versions.
//!
//! Every publication root is staged, verified against the live manifest and
//! then exchanged with the live path. The previous version is moved, never
//! deleted, into a per-restore directory on the same filesystem. Undo and redo
//! swap the two versions again. A durable record makes interrupted
//! publications recoverable.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use nix::fcntl::{AT_FDCWD, AtFlags, RenameFlags};
use nix::sys::stat::Mode;
use nix::unistd::{Gid, Uid, fchownat};
use serde::Serialize;
use tempfile::Builder;

use super::fsops::{
    EntryAt, common_device, create_directory_all_no_follow, device_of_directory, ensure_no_mounts,
    ensure_staging_possible, exists_no_follow, parent_owner, private_directory_chain,
    remove_empty_tree_no_follow, remove_staging_no_follow, remove_tree_no_follow, rename_at,
    staging_root_for, swap_entries, sync_renamed, tree_bytes,
};
use super::journal::{
    EntryKind, EntryState, JOURNAL_WAIT, JournalLock, MAX_RECORD_ENTRIES, PUBLICATION_WAIT,
    RECORD_VERSION, RecordEntry, RecordLock, RecordState, RestoreRecord, assign_sequence,
    create_record, list_records, load_record, new_record_id, record_exists, record_sequence,
    save_record, scan_records,
};
use super::verify::verify_extracted_manifest;
use super::{
    RestorePhase, RestorePlan, RestoreProgress, archive_path_matches, ensure_not_denied,
    ensure_staging_capacity, ensure_target_not_denied, minimal_restore_paths, normalize_paths,
    revalidate_snapshot, validate_archive_path, validate_live_selection_with_progress,
};
use crate::backend::Backend;
use crate::config::{Config, validate_id};
use crate::domain::{FileType, utc_now};
use crate::jobs::{LocalLock, LockMode};

/// Who asked for the restore. `Session` is the passwordless desktop scope:
/// it may only touch the caller's own home and only files the caller owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreScope {
    Admin,
    Session,
}

/// A real home directory that receives user-visible kept versions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeBinding {
    pub path: PathBuf,
    pub uid: u32,
    pub gid: u32,
}

impl HomeBinding {
    pub fn from_directory(path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute() && path != Path::new("/"),
            "restore home must be an absolute non-root directory"
        );
        let canonical = fs::canonicalize(path)?;
        ensure!(canonical == path, "restore home must be canonical");
        let metadata = fs::symlink_metadata(path)?;
        ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "restore home must be a real directory"
        );
        ensure!(
            metadata.mode() & 0o022 == 0,
            "restore home must not be group or other writable"
        );
        Ok(Self {
            path: canonical,
            uid: metadata.uid(),
            gid: metadata.gid(),
        })
    }

    /// Archive-relative form of the home, e.g. `home/alice`.
    pub fn archive_prefix(&self) -> Result<String> {
        Ok(self
            .path
            .strip_prefix("/")?
            .to_str()
            .context("restore home is not UTF-8")?
            .to_owned())
    }

    pub fn contains(&self, path: &Path) -> bool {
        path != self.path && path.starts_with(&self.path)
    }

    pub fn restored_root(&self, host: &str) -> PathBuf {
        self.path.join("Restored/Boxup").join(host)
    }

    /// Create or adopt `~/Restored/Boxup/HOST` as private directories owned by
    /// the home owner, without following links.
    pub fn prepare_restored_root(&self, host: &str) -> Result<PathBuf> {
        validate_id("host", host)?;
        private_directory_chain(
            &self.path,
            &["Restored", "Boxup", host],
            (self.uid, self.gid),
        )
    }
}

/// Publish an archived home of another installation into a home on this
/// system, e.g. `home/olduser/.config/hypr` to `/home/newuser/.config/hypr`.
/// Entries owned by the archived home owner are handed to the new owner;
/// any other owner is refused. Only administrator restores may remap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeRemap {
    /// Archived home: `home/NAME`, `var/home/NAME` or `root`.
    pub from: String,
    pub to: HomeBinding,
}

impl HomeRemap {
    pub fn validate(&self) -> Result<()> {
        validate_archive_path(&self.from).context("invalid remapped home")?;
        let parts: Vec<&str> = self.from.split('/').collect();
        ensure!(
            matches!(
                parts.as_slice(),
                ["root"] | ["home", _] | ["var", "home", _]
            ),
            "only an archived home such as home/NAME can be remapped"
        );
        Ok(())
    }

    /// Live target of an archive path strictly below the remapped home.
    pub fn target_of(&self, archive_path: &str) -> Result<PathBuf> {
        validate_archive_path(archive_path)?;
        let rest = archive_path
            .strip_prefix(&self.from)
            .and_then(|rest| rest.strip_prefix('/'))
            .filter(|rest| !rest.is_empty())
            .with_context(|| {
                format!(
                    "{archive_path} is not below the remapped home {}",
                    self.from
                )
            })?;
        Ok(self.to.path.join(rest))
    }

    fn archive_of(&self, target: &Path) -> Result<String> {
        let rest = target
            .strip_prefix(&self.to.path)
            .ok()
            .and_then(Path::to_str)
            .filter(|rest| !rest.is_empty())
            .with_context(|| {
                format!(
                    "{} is not below the remapped home {}",
                    target.display(),
                    self.to.path.display()
                )
            })?;
        Ok(format!("{}/{rest}", self.from))
    }
}

#[derive(Debug, Clone)]
pub struct InPlaceRequest {
    pub snapshot: String,
    pub paths: Vec<String>,
    pub scope: RestoreScope,
    pub home: Option<HomeBinding>,
    pub requested_by: u32,
    pub record_seed: Option<String>,
    pub item: Option<String>,
    pub label: Option<String>,
    /// Publish below another home than the archived one (administrator only).
    pub remap: Option<HomeRemap>,
}

/// Home that receives kept versions: the remap target when remapping.
fn effective_home(request: &InPlaceRequest) -> Option<&HomeBinding> {
    request
        .remap
        .as_ref()
        .map(|remap| &remap.to)
        .or(request.home.as_ref())
}

/// The uid that must own every live and kept directory that a session
/// restore changes, and every existing entry it moves. Administrators are not
/// confined.
fn confined_owner(scope: RestoreScope, home: Option<&HomeBinding>) -> Result<Option<u32>> {
    match scope {
        RestoreScope::Admin => Ok(None),
        RestoreScope::Session => Ok(Some(
            home.context("session access requires the caller's home")?
                .uid,
        )),
    }
}

/// The home that receives kept versions: every target parent must be inside
/// it and on its filesystem and btrfs subvolume, since kept versions are
/// renamed there.
fn kept_home<'a>(
    request: &'a InPlaceRequest,
    parents: &[PathBuf],
) -> Result<Option<&'a HomeBinding>> {
    let Some(home) = effective_home(request) else {
        return Ok(None);
    };
    let all_in_home = parents
        .iter()
        .all(|parent| parent == &home.path || home.contains(parent));
    Ok(
        (all_in_home && device_of_directory(&home.path)? == common_device(parents)?)
            .then_some(home),
    )
}

/// Location checks shared by the plan and the restore. Targets on a
/// filesystem or btrfs subvolume that cannot hold root-only staging are
/// refused for every scope; a session must also keep previous versions in
/// the home.
fn check_publication(config: &Config, request: &InPlaceRequest, parents: &[PathBuf]) -> Result<()> {
    if parents.is_empty() {
        return Ok(());
    }
    ensure_staging_possible(config, parents)?;
    if request.scope == RestoreScope::Session && kept_home(request, parents)?.is_none() {
        return Err(anyhow::Error::new(crate::ui::UiRefusal::AdminRequired)
            .context("session restores keep previous versions only inside the home directory"));
    }
    Ok(())
}

/// Live path that an archive path is published to.
fn target_of(request: &InPlaceRequest, archive_path: &str) -> Result<PathBuf> {
    match &request.remap {
        Some(remap) => remap.target_of(archive_path),
        None => Ok(Path::new("/").join(archive_path)),
    }
}

fn validate_remap(request: &InPlaceRequest) -> Result<()> {
    let Some(remap) = &request.remap else {
        return Ok(());
    };
    ensure!(
        request.scope == RestoreScope::Admin,
        "home remapping requires an administrator restore"
    );
    remap.validate()?;
    if let Some(home) = &request.home {
        ensure!(
            home == &remap.to,
            "a remapped restore must publish into the bound home"
        );
    }
    Ok(())
}

/// Archived owner of the remapped home. Every remapped entry must have it.
fn remapped_owner(remap: &HomeRemap, live: &RestorePlan) -> Result<(u32, u32)> {
    let home = live
        .manifest
        .get(&remap.from)
        .filter(|item| item.kind == FileType::Directory)
        .with_context(|| {
            format!(
                "the snapshot does not contain the home directory {}",
                remap.from
            )
        })?;
    match (home.uid, home.gid) {
        (Some(uid), Some(gid)) => Ok((uid, gid)),
        _ => anyhow::bail!("the snapshot records no owner for {}", remap.from),
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlannedAction {
    /// Nothing exists at the target; the archived version is created.
    Create,
    /// The live version is replaced and kept for undo.
    Replace,
    /// The live symlink already matches the archive.
    Unchanged,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PlannedEntry {
    pub archive_path: String,
    pub target: PathBuf,
    pub archived: FileType,
    pub current: EntryKind,
    pub action: PlannedAction,
    pub files: u64,
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_target: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InPlacePlan {
    pub snapshot: String,
    pub snapshot_id: String,
    pub files: u64,
    pub bytes: u64,
    pub entries: Vec<PlannedEntry>,
    #[serde(skip)]
    live: RestorePlan,
    #[serde(skip)]
    selected: Vec<String>,
}

/// Validate a selection against the live archive and the live filesystem
/// without changing anything.
pub async fn plan_in_place<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    request: &InPlaceRequest,
) -> Result<InPlacePlan> {
    let paths = selected_paths(config, request)?;
    let live =
        validate_live_selection_with_progress(backend, config, &request.snapshot, &paths, |_| {})
            .await?;
    build_plan(config, request, &paths, live)
}

fn selected_paths(config: &Config, request: &InPlaceRequest) -> Result<Vec<String>> {
    validate_remap(request)?;
    let paths = minimal_restore_paths(normalize_paths(config, &request.paths)?);
    for path in &paths {
        ensure_not_denied(config, path, false)?;
        let target = target_of(request, path)?;
        ensure_target_not_denied(config, &target)?;
        if let Some(home) = effective_home(request) {
            let restored = home.restored_root(&config.host.id);
            ensure!(
                !target.starts_with(&restored) && !restored.starts_with(&target),
                "in-place restore may not overlap kept versions in {}",
                restored.display()
            );
        }
        if request.scope == RestoreScope::Session {
            let home = request
                .home
                .as_ref()
                .context("session restore requires the caller's home")?;
            ensure!(
                home.contains(&target),
                "this restore is limited to files in your home directory"
            );
        }
    }
    Ok(paths)
}

fn build_plan(
    config: &Config,
    request: &InPlaceRequest,
    selected: &[String],
    live: RestorePlan,
) -> Result<InPlacePlan> {
    let roots = publication_roots_mapped(selected, request.remap.as_ref())?;
    let remapped_owner = request
        .remap
        .as_ref()
        .map(|remap| remapped_owner(remap, &live))
        .transpose()?;
    let live_owner = confined_owner(request.scope, request.home.as_ref())?;
    let mut entries = Vec::with_capacity(roots.len());
    let mut files = 0_u64;
    let mut bytes = 0_u64;
    for root in &roots {
        let target = target_of(request, root)?;
        if let Some((uid, gid)) = remapped_owner {
            for item in live
                .manifest
                .values()
                .filter(|item| archive_path_matches(&item.path, root))
            {
                ensure!(
                    item.uid.is_none_or(|value| value == uid)
                        && item.gid.is_none_or(|value| value == gid),
                    "the snapshot contains entries of another owner below {}; they cannot be remapped",
                    target.display()
                );
            }
        }
        let archived = live
            .manifest
            .get(root)
            .with_context(|| format!("restore root is missing from the live manifest: {root}"))?;
        let live_entry = EntryAt::open(&target, None)?;
        let live_stat = live_entry.stat()?;
        let current = EntryKind::of_stat(live_stat.as_ref(), &target)?;
        let (root_files, root_bytes) = live
            .manifest
            .values()
            .filter(|item| archive_path_matches(&item.path, root))
            .fold((0_u64, 0_u64), |(count, size), item| {
                (
                    count + 1,
                    size + if item.kind == FileType::File {
                        item.size
                    } else {
                        0
                    },
                )
            });
        if request.scope == RestoreScope::Session {
            let home = request
                .home
                .as_ref()
                .context("session restore requires a home")?;
            ensure!(
                home.contains(&target),
                "restore target leaves your home directory"
            );
            for item in live
                .manifest
                .values()
                .filter(|item| archive_path_matches(&item.path, root))
            {
                ensure!(
                    item.uid == Some(home.uid),
                    super::ForeignOwner(target.display().to_string())
                );
            }
        }
        let unchanged = current == EntryKind::Symlink
            && archived.kind == FileType::Symlink
            && live_entry
                .read_link()
                .ok()
                .and_then(|value| value.to_str().map(str::to_owned))
                == archived.link_target;
        let action = if unchanged {
            PlannedAction::Unchanged
        } else if current == EntryKind::Absent {
            PlannedAction::Create
        } else {
            PlannedAction::Replace
        };
        if action != PlannedAction::Unchanged {
            live_entry.ensure_parent_owner(live_owner)?;
            live_entry.ensure_owner(live_stat.as_ref(), live_owner)?;
            files += root_files;
            bytes += root_bytes;
        }
        drop(live_entry);
        entries.push(PlannedEntry {
            archive_path: root.clone(),
            target,
            archived: archived.kind,
            current,
            action,
            files: root_files,
            bytes: root_bytes,
            link_target: archived.link_target.clone(),
        });
    }
    ensure!(
        files <= config.restore.max_files,
        "restore exceeds max_files"
    );
    ensure!(
        bytes <= config.restore.max_bytes,
        "restore exceeds max_bytes"
    );
    let publish: Vec<&PlannedEntry> = entries
        .iter()
        .filter(|entry| entry.action != PlannedAction::Unchanged)
        .collect();
    ensure!(
        publish.len() <= MAX_RECORD_ENTRIES,
        "one restore may publish at most {MAX_RECORD_ENTRIES} paths; split the selection"
    );
    let targets: Vec<&Path> = publish.iter().map(|entry| entry.target.as_path()).collect();
    ensure_no_mounts(&targets)?;
    check_publication(config, request, &target_parents(&publish)?)?;
    Ok(InPlacePlan {
        snapshot: live.snapshot.clone(),
        snapshot_id: live.snapshot_id.clone(),
        files,
        bytes,
        entries,
        live,
        selected: selected.to_vec(),
    })
}

fn target_parents(entries: &[&PlannedEntry]) -> Result<Vec<PathBuf>> {
    entries
        .iter()
        .map(|entry| {
            entry
                .target
                .parent()
                .map(Path::to_path_buf)
                .context("restore target has no parent")
        })
        .collect()
}

/// Map each selection to the path that is actually published: the selection
/// itself when it exists, otherwise its highest missing ancestor.
#[cfg(test)]
fn publication_roots(paths: &[String]) -> Result<Vec<String>> {
    publication_roots_mapped(paths, None)
}

/// Like [`publication_roots`], for archive paths published below a remapped
/// home. Returned roots remain archive paths.
fn publication_roots_mapped(paths: &[String], remap: Option<&HomeRemap>) -> Result<Vec<String>> {
    let to_target = |path: &str| match remap {
        Some(remap) => remap.target_of(path),
        None => Ok(Path::new("/").join(path)),
    };
    let to_archive = |target: &Path| match remap {
        Some(remap) => remap.archive_of(target),
        None => Ok(target
            .strip_prefix("/")?
            .to_str()
            .context("restore target is not UTF-8")?
            .to_owned()),
    };
    let mut roots = Vec::with_capacity(paths.len());
    for path in paths {
        let target = to_target(path)?;
        let mut candidate = target.clone();
        let mut root = path.clone();
        loop {
            if exists_no_follow(&candidate)? {
                break;
            }
            root = to_archive(&candidate)?;
            candidate = candidate
                .parent()
                .context("restore target has no existing ancestor")?
                .to_path_buf();
        }
        // The parent of the published root is the existing `candidate` (or the
        // target's parent); it must be a real directory reached without links.
        let root_target = to_target(&root)?;
        let entry = EntryAt::open(&root_target, None).with_context(|| {
            format!(
                "restore target parent is not a safe directory: {}",
                root_target.parent().unwrap_or(&root_target).display()
            )
        })?;
        EntryKind::of_stat(entry.stat()?.as_ref(), &root_target)?;
        roots.push(root);
    }
    Ok(minimal_restore_paths(roots))
}

pub async fn restore_in_place<B, F>(
    backend: &B,
    config: &Config,
    request: &InPlaceRequest,
    progress: F,
) -> Result<RestoreRecord>
where
    B: Backend + ?Sized,
    F: Fn(RestoreProgress),
{
    if let Some(seed) = &request.record_seed {
        validate_id("restore request", seed)?;
    }
    if let Some(item) = &request.item {
        ensure!(
            item.len() <= 256 && !item.chars().any(char::is_control),
            "invalid restore item"
        );
    }
    let paths = selected_paths(config, request)?;
    let state_dir = &config.backup.state_dir;
    create_directory_all_no_follow(state_dir, Mode::from_bits_truncate(0o700))?;
    let _lock = LocalLock::acquire(state_dir, LockMode::Shared)?;
    // The journal lock is held only to recover, to record and to publish.
    // Validation and extraction run without it; the record lock taken with
    // the record keeps recovery away from this restore meanwhile.
    {
        let journal = JournalLock::acquire_async(state_dir, JOURNAL_WAIT).await?;
        recover_locked(config, &journal)?;
    }

    let report = |phase, current, total, files, bytes| {
        progress(RestoreProgress {
            phase,
            current,
            total,
            files,
            bytes,
        })
    };
    report(RestorePhase::Validating, 0, 0, 0, 0);
    let live = validate_live_selection_with_progress(
        backend,
        config,
        &request.snapshot,
        &paths,
        |scanned| report(RestorePhase::Validating, scanned, 0, 0, 0),
    )
    .await?;
    let plan = build_plan(config, request, &paths, live)?;
    let publish: Vec<&PlannedEntry> = plan
        .entries
        .iter()
        .filter(|entry| entry.action != PlannedAction::Unchanged)
        .collect();
    ensure!(
        !publish.is_empty(),
        "the selected paths already match the snapshot"
    );
    let extract_paths: Vec<String> = plan
        .selected
        .iter()
        .filter(|path| {
            publish
                .iter()
                .any(|entry| archive_path_matches(path, &entry.archive_path))
        })
        .cloned()
        .collect();
    let live = narrow_plan(&plan.live, &extract_paths);

    let live_owner = confined_owner(request.scope, request.home.as_ref())?;
    let (mut record, record_lock, kept_owner) = {
        let journal = JournalLock::acquire_async(state_dir, JOURNAL_WAIT).await?;
        prepare_record(
            config, request, &plan, &publish, &live, live_owner, &journal,
        )?
    };

    let staged = stage(backend, config, request, &live, &record, &report).await;
    let journal = match staged {
        Ok(()) => JournalLock::acquire_async(state_dir, PUBLICATION_WAIT).await,
        Err(error) => Err(error),
    };
    let journal = match journal {
        Ok(journal) => journal,
        Err(error) => {
            abandon_unpublished(config, &mut record, live_owner).await;
            return Err(error);
        }
    };
    if let Err(error) = publish_staged(
        config,
        request,
        &live,
        &mut record,
        &report,
        kept_owner,
        &journal,
    ) {
        return Err(fail_publication(
            config,
            &mut record,
            live_owner,
            kept_owner,
            error,
        ));
    }
    record.state = RecordState::Applied;
    record.kept_bytes = kept_bytes(&record, kept_owner);
    save_record(state_dir, &mut record)?;
    drop(journal);
    drop(record_lock);
    if let Err(error) = remove_staging_no_follow(&record.staging) {
        tracing::warn!(restore = %record.id, "failed to remove restore staging: {error:#}");
    }
    report(
        RestorePhase::Complete,
        record.entries.len() as u64,
        record.entries.len() as u64,
        record.files,
        record.bytes,
    );
    Ok(record)
}

/// Under the journal lock: create staging, the kept root and the `prepared`
/// record together with its record lock. Also returns the owner required for
/// the kept tree.
fn prepare_record(
    config: &Config,
    request: &InPlaceRequest,
    plan: &InPlacePlan,
    publish: &[&PlannedEntry],
    live: &RestorePlan,
    live_owner: Option<u32>,
    _journal: &JournalLock,
) -> Result<(RestoreRecord, RecordLock, Option<u32>)> {
    let state_dir = &config.backup.state_dir;
    let id = new_record_id(request.record_seed.as_deref())?;
    ensure!(
        !record_exists(state_dir, &id)?,
        "restore record already exists"
    );
    let parents = target_parents(publish)?;
    let targets: Vec<&Path> = publish.iter().map(|entry| entry.target.as_path()).collect();
    let staging_root = staging_root_for(config, &parents, &targets)?;
    ensure_staging_capacity(&staging_root, live.bytes)?;
    let kept_root = prepare_kept_root(config, request, &id, &parents, &staging_root)?;
    let staging = Builder::new()
        .prefix("inplace-")
        .tempdir_in(&staging_root)?
        .keep();

    let now = utc_now();
    let record = RestoreRecord {
        version: RECORD_VERSION,
        id,
        host: config.host.id.clone(),
        requested_by: request.requested_by,
        created_at: now,
        updated_at: now,
        snapshot: plan.snapshot.clone(),
        snapshot_id: plan.snapshot_id.clone(),
        item: request.item.clone(),
        label: request.label.clone(),
        state: RecordState::Prepared,
        files: live.files,
        bytes: live.bytes,
        kept_root: kept_root.clone(),
        staging: staging.clone(),
        kept_bytes: 0,
        entries: publish
            .iter()
            .map(|entry| {
                Ok(RecordEntry {
                    archive_path: entry.archive_path.clone(),
                    target: entry.target.clone(),
                    // Kept versions mirror the live target, which differs from
                    // the archive path when a home is remapped.
                    kept: kept_root.join(entry.target.strip_prefix("/")?),
                    staged: staging.join(&entry.archive_path),
                    staged_inode: (0, 0),
                    previous: entry.current,
                    state: EntryState::Pending,
                })
            })
            .collect::<Result<_>>()?,
    };
    let created = kept_dir_owner(&kept_root, live_owner).and_then(|kept_owner| {
        let lock = RecordLock::acquire(state_dir, &record.id)?;
        create_record(state_dir, &record)?;
        Ok((lock, kept_owner))
    });
    match created {
        Ok((lock, kept_owner)) => Ok((record, lock, kept_owner)),
        Err(error) => {
            if let Err(cleanup) = remove_staging_no_follow(&staging) {
                tracing::warn!("failed to remove restore staging: {cleanup:#}");
            }
            let _ = remove_empty_tree_no_follow(&kept_root, live_owner);
            Err(error)
        }
    }
}

/// A restore that failed before anything was published: its staging holds
/// only archived copies and is removed. The record becomes `failed`; while
/// the journal stays busy it remains `prepared`, and recovery settles it once
/// this process has released the record lock.
async fn abandon_unpublished(config: &Config, record: &mut RestoreRecord, live_owner: Option<u32>) {
    if let Err(error) = remove_staging_no_follow(&record.staging) {
        tracing::warn!(restore = %record.id, "failed to remove restore staging: {error:#}");
    }
    match JournalLock::acquire_async(&config.backup.state_dir, JOURNAL_WAIT).await {
        Ok(journal) => {
            record.state = RecordState::Failed;
            if let Err(error) = save_record(&config.backup.state_dir, record) {
                tracing::warn!(restore = %record.id, "failed to record the failed restore: {error:#}");
            }
            let _ = remove_empty_tree_no_follow(&record.kept_root, live_owner);
            drop(journal);
        }
        Err(error) => {
            tracing::warn!(restore = %record.id, "the failed restore is reconciled later: {error:#}");
        }
    }
}

/// Under the journal lock, after publication failed: keep every previous
/// version that went into staging, swap published paths back and record the
/// outcome. Staging is removed only when no previous version remains in it.
fn fail_publication(
    config: &Config,
    record: &mut RestoreRecord,
    live_owner: Option<u32>,
    kept_owner: Option<u32>,
    error: anyhow::Error,
) -> anyhow::Error {
    let settled = settle_live_entries(record, &Ok(kept_owner));
    let revert = revert_published(record, live_owner, kept_owner);
    let reverted = settled
        && revert.is_ok()
        && record
            .entries
            .iter()
            .all(|entry| entry.state != EntryState::Published);
    record.state = if reverted {
        RecordState::Failed
    } else {
        RecordState::Partial
    };
    let _ = save_record(&config.backup.state_dir, record);
    if settled {
        if let Err(cleanup) = remove_staging_no_follow(&record.staging) {
            tracing::warn!(restore = %record.id, "failed to remove restore staging: {cleanup:#}");
        }
    }
    if reverted {
        let _ = remove_empty_tree_no_follow(&record.kept_root, kept_owner);
        return error;
    }
    let detail = revert.err().map(|revert| format!(": {revert:#}"));
    error.context(format!(
        "restore {} could not be fully reverted and is recorded as partial{}",
        record.id,
        detail.unwrap_or_default()
    ))
}

/// Restrict a validated plan to `paths`, their descendants and ancestors.
fn narrow_plan(plan: &RestorePlan, paths: &[String]) -> RestorePlan {
    let manifest: BTreeMap<_, _> = plan
        .manifest
        .iter()
        .filter(|(candidate, _)| {
            paths.iter().any(|path| {
                archive_path_matches(candidate, path) || archive_path_matches(path, candidate)
            })
        })
        .map(|(candidate, item)| (candidate.clone(), item.clone()))
        .collect();
    let files = manifest.len() as u64;
    let bytes = manifest
        .values()
        .filter(|item| item.kind == FileType::File)
        .map(|item| item.size)
        .sum();
    RestorePlan {
        snapshot: plan.snapshot.clone(),
        snapshot_id: plan.snapshot_id.clone(),
        paths: paths.to_vec(),
        files,
        bytes,
        manifest,
    }
}

/// Borg creates unselected parents with default metadata. Apply the archived
/// owner and mode to directories between a publication root and the selection.
/// A remapped home assigns its new owner instead of the archived one.
fn apply_parent_metadata(
    staging: &Path,
    root: &str,
    live: &RestorePlan,
    home: Option<&HomeBinding>,
    scope: RestoreScope,
    remap: Option<&HomeRemap>,
) -> Result<()> {
    for selected in live
        .paths
        .iter()
        .filter(|path| archive_path_matches(path, root))
    {
        let mut directory = Some(root.to_owned());
        while let Some(current) = directory {
            if current == *selected {
                break;
            }
            let staged = staging.join(&current);
            let archived = live.manifest.get(&current);
            let mode = archived
                .and_then(|item| item.mode.as_deref())
                .and_then(parse_mode)
                .unwrap_or(0o700);
            let owner = match (
                remap,
                archived.and_then(|item| item.uid),
                archived.and_then(|item| item.gid),
            ) {
                (Some(remap), _, _) => Some((remap.to.uid, remap.to.gid)),
                (None, Some(uid), Some(gid)) => Some((uid, gid)),
                _ => home.map(|home| (home.uid, home.gid)),
            };
            if let Some((uid, gid)) = owner {
                if scope == RestoreScope::Session {
                    let home = home.context("session restore requires a home")?;
                    ensure!(
                        uid == home.uid,
                        "restored data contains directories of another user"
                    );
                }
                fchownat(
                    AT_FDCWD,
                    &staged,
                    Some(Uid::from_raw(uid)),
                    Some(Gid::from_raw(gid)),
                    AtFlags::AT_SYMLINK_NOFOLLOW,
                )?;
            }
            fs::set_permissions(&staged, fs::Permissions::from_mode(mode & 0o7777))?;
            directory = selected
                .strip_prefix(&format!("{current}/"))
                .and_then(|rest| rest.split('/').next())
                .map(|next| format!("{current}/{next}"));
        }
    }
    Ok(())
}

/// Parse Borg's `drwxr-xr-x` style mode into permission bits.
pub(crate) fn parse_mode(value: &str) -> Option<u32> {
    let bytes = value.as_bytes();
    if bytes.len() != 10 {
        return None;
    }
    let mut mode = 0_u32;
    let triplets = [
        (1, 0o400, 0o200, 0o100, 0o4000),
        (4, 0o040, 0o020, 0o010, 0o2000),
        (7, 0o004, 0o002, 0o001, 0o1000),
    ];
    for (offset, read, write, execute, special) in triplets {
        match bytes[offset] {
            b'r' => mode |= read,
            b'-' => {}
            _ => return None,
        }
        match bytes[offset + 1] {
            b'w' => mode |= write,
            b'-' => {}
            _ => return None,
        }
        match bytes[offset + 2] {
            b'x' => mode |= execute,
            b's' | b't' => mode |= execute | special,
            b'S' | b'T' => mode |= special,
            b'-' => {}
            _ => return None,
        }
    }
    Some(mode)
}

/// Extract, verify and prepare every staged tree without the journal lock.
async fn stage<B, R>(
    backend: &B,
    config: &Config,
    request: &InPlaceRequest,
    live: &RestorePlan,
    record: &RestoreRecord,
    report: &R,
) -> Result<()>
where
    B: Backend + ?Sized,
    R: Fn(RestorePhase, u64, u64, u64, u64),
{
    revalidate_snapshot(backend, live).await?;
    let (sender, mut receiver) = tokio::sync::watch::channel(crate::domain::ExtractProgress {
        current: 0,
        total: live.bytes.max(1),
    });
    report(
        RestorePhase::Extracting,
        0,
        live.bytes,
        live.files,
        live.bytes,
    );
    let staging = record.staging.clone();
    let extraction = backend.extract_with_progress(&live.snapshot, &live.paths, &staging, sender);
    tokio::pin!(extraction);
    loop {
        tokio::select! {
            result = &mut extraction => {
                result?;
                break;
            }
            changed = receiver.changed() => {
                if changed.is_ok() {
                    let value = *receiver.borrow_and_update();
                    report(RestorePhase::Extracting, value.current, value.total, live.files, live.bytes);
                }
            }
        }
    }
    report(
        RestorePhase::Verifying,
        0,
        live.files,
        live.files,
        live.bytes,
    );
    verify_extracted_manifest(&record.staging, live, config)?;
    for entry in &record.entries {
        apply_parent_metadata(
            &record.staging,
            &entry.archive_path,
            live,
            effective_home(request),
            request.scope,
            request.remap.as_ref(),
        )?;
    }
    if let Some(remap) = &request.remap {
        for entry in &record.entries {
            assign_remapped_tree(&entry.staged, &remap.to)?;
        }
    }
    if request.scope == RestoreScope::Session {
        let home = request
            .home
            .as_ref()
            .context("session restore requires a home")?;
        for entry in &record.entries {
            confine_session_tree(&entry.staged, home)?;
        }
    }
    revalidate_snapshot(backend, live).await
}

/// Publish the staged trees under the journal lock. Everything that another
/// operation may have changed since planning is checked again here: mount
/// points, owners, and what is live at each target right before its rename.
fn publish_staged<R>(
    config: &Config,
    request: &InPlaceRequest,
    live: &RestorePlan,
    record: &mut RestoreRecord,
    report: &R,
    kept_owner: Option<u32>,
    journal: &JournalLock,
) -> Result<()>
where
    R: Fn(RestorePhase, u64, u64, u64, u64),
{
    let state_dir = &config.backup.state_dir;
    for entry in &mut record.entries {
        let staged = EntryAt::open(&entry.staged, None)?;
        let stat = staged
            .stat()?
            .with_context(|| format!("staged path {} is missing", entry.staged.display()))?;
        entry.staged_inode = (stat.st_dev, stat.st_ino);
    }
    assign_sequence(state_dir, &record.id, journal)?;
    record.state = RecordState::Publishing;
    save_record(state_dir, record)?;

    let total = record.entries.len() as u64;
    let owner = kept_ids(request, &record.kept_root);
    let live_owner = confined_owner(request.scope, request.home.as_ref())?;
    let targets: Vec<&Path> = record
        .entries
        .iter()
        .map(|entry| entry.target.as_path())
        .collect();
    ensure_no_mounts(&targets)?;
    for position in 0..record.entries.len() {
        report(
            RestorePhase::Publishing,
            position as u64,
            total,
            live.files,
            live.bytes,
        );
        #[cfg(test)]
        if FAIL_PUBLISH_AT.with(std::cell::Cell::get) == Some(position) {
            anyhow::bail!("injected publication failure");
        }
        let entry = record.entries[position].clone();
        let kept_parent = entry.kept.parent().context("kept path has no parent")?;
        let relative: Vec<String> = kept_parent
            .strip_prefix(&record.kept_root)?
            .components()
            .map(|component| {
                component
                    .as_os_str()
                    .to_str()
                    .map(str::to_owned)
                    .context("kept path is not UTF-8")
            })
            .collect::<Result<_>>()?;
        let relative: Vec<&str> = relative.iter().map(String::as_str).collect();
        private_directory_chain(&record.kept_root, &relative, owner)?;
        // Every rename below goes through these parent descriptors; a session
        // requires them, and the live entry, to belong to the caller, and a
        // kept directory inside a home must belong to the home owner.
        let target = EntryAt::open(&entry.target, live_owner)?;
        let kept = EntryAt::open(&entry.kept, kept_owner)?;
        let staged = EntryAt::open(&entry.staged, None)?;
        let current = target.stat()?;
        target.ensure_owner(current.as_ref(), live_owner)?;
        let previous = EntryKind::of_stat(current.as_ref(), &entry.target)?;
        // Recovery must know what the exchange is about to move into staging.
        record.entries[position].previous = previous;
        save_record(state_dir, record)?;
        if previous == EntryKind::Absent {
            rename_at(&staged, &target, RenameFlags::RENAME_NOREPLACE)?;
        } else {
            rename_at(&staged, &target, RenameFlags::RENAME_EXCHANGE)?;
            #[cfg(test)]
            if let Some((_, block)) = FAIL_KEEP_AT
                .with(std::cell::Cell::get)
                .filter(|(at, _)| *at == position)
            {
                if block {
                    fs::write(&entry.kept, "blocker")?;
                }
                anyhow::bail!("injected kept-copy and swap-back failure");
            }
            if let Err(error) = rename_at(&staged, &kept, RenameFlags::RENAME_NOREPLACE) {
                rename_at(&staged, &target, RenameFlags::RENAME_EXCHANGE)
                    .context("failed to restore the live version after a kept-copy error")?;
                return Err(error.context("the previous version could not be kept"));
            }
        }
        // The renames must be durable before the record calls them published.
        for held in [&target, &kept, &staged] {
            held.sync_parent()?;
        }
        record.entries[position].state = EntryState::Published;
        save_record(state_dir, record)?;
    }
    Ok(())
}

/// The kept version of a home target stays visible to its owner; everything
/// else is retained in a root-only directory on the target filesystem.
fn prepare_kept_root(
    config: &Config,
    request: &InPlaceRequest,
    id: &str,
    parents: &[PathBuf],
    staging_root: &Path,
) -> Result<PathBuf> {
    let leaf = format!("before-{id}");
    validate_id("kept directory", &leaf)?;
    if let Some(home) = kept_home(request, parents)? {
        return private_directory_chain(
            &home.path,
            &["Restored", "Boxup", &config.host.id, &leaf],
            (home.uid, home.gid),
        );
    }
    check_publication(config, request, parents)?;
    let owner = (
        nix::unistd::Uid::effective().as_raw(),
        nix::unistd::Gid::effective().as_raw(),
    );
    private_directory_chain(staging_root, &[&leaf], owner)
}

/// Owner and group given to new kept directories.
fn kept_ids(request: &InPlaceRequest, kept_root: &Path) -> (u32, u32) {
    match effective_home(request) {
        Some(home) if kept_root.starts_with(&home.path) => (home.uid, home.gid),
        _ => (
            nix::unistd::Uid::effective().as_raw(),
            nix::unistd::Gid::effective().as_raw(),
        ),
    }
}

/// Session restores never hand out privileges: foreign owners are refused,
/// foreign groups are mapped to the caller, and setuid/setgid bits and file
/// capabilities are removed.
fn confine_session_tree(root: &Path, home: &HomeBinding) -> Result<()> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            metadata.uid() == home.uid,
            "restored data contains files of another user"
        );
        if metadata.gid() != home.gid {
            fchownat(
                AT_FDCWD,
                &path,
                None,
                Some(Gid::from_raw(home.gid)),
                AtFlags::AT_SYMLINK_NOFOLLOW,
            )?;
        }
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_file() {
            clear_file_capabilities(&path)?;
            if metadata.mode() & 0o6000 != 0 {
                fs::set_permissions(&path, fs::Permissions::from_mode(metadata.mode() & 0o1777))?;
            }
        } else if metadata.is_dir() {
            for entry in fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        }
    }
    Ok(())
}

/// Hand a staged tree of a remapped home to the new home owner without
/// following links. Archived owners were validated against the old home
/// owner before extraction; Borg may have mapped them by name, so every entry
/// is assigned explicitly. Setuid/setgid bits and file capabilities are never
/// carried over to the new owner.
fn assign_remapped_tree(root: &Path, home: &HomeBinding) -> Result<()> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.uid() != home.uid || metadata.gid() != home.gid {
            fchownat(
                AT_FDCWD,
                &path,
                Some(Uid::from_raw(home.uid)),
                Some(Gid::from_raw(home.gid)),
                AtFlags::AT_SYMLINK_NOFOLLOW,
            )?;
        }
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_file() {
            clear_file_capabilities(&path)?;
            let mode = fs::symlink_metadata(&path)?.mode();
            if mode & 0o6000 != 0 {
                fs::set_permissions(&path, fs::Permissions::from_mode(mode & 0o1777))?;
            }
        } else if metadata.is_dir() {
            for entry in fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        }
    }
    Ok(())
}

/// Remove the `security.capability` attribute if present. Probing first keeps
/// unprivileged callers working: they cannot remove the attribute, but they
/// also cannot have received one.
fn clear_file_capabilities(path: &Path) -> Result<()> {
    let name = CString::new(path.as_os_str().as_bytes())?;
    let attribute = c"security.capability";
    // SAFETY: both strings are NUL-terminated; a null buffer with size 0 only queries the size.
    let size =
        unsafe { libc::lgetxattr(name.as_ptr(), attribute.as_ptr(), std::ptr::null_mut(), 0) };
    if size < 0 {
        let error = std::io::Error::last_os_error();
        ensure!(
            matches!(error.raw_os_error(), Some(libc::ENODATA | libc::ENOTSUP)),
            "failed to inspect file capabilities: {error}"
        );
        return Ok(());
    }
    // SAFETY: both arguments are valid NUL-terminated strings.
    let removed = unsafe { libc::lremovexattr(name.as_ptr(), attribute.as_ptr()) };
    ensure!(
        removed == 0,
        "failed to clear file capabilities: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

/// Swap published entries back and remove the restored copies. Entries that
/// cannot be swapped back stay published. `live_owner` confines the swap,
/// `kept_owner` the removal of the restored copy from the kept tree.
fn revert_published(
    record: &mut RestoreRecord,
    live_owner: Option<u32>,
    kept_owner: Option<u32>,
) -> Result<()> {
    let mut first_error = None;
    for entry in record.entries.iter_mut().rev() {
        if entry.state != EntryState::Published {
            continue;
        }
        let created = entry.previous == EntryKind::Absent;
        match swap_entries(&entry.target, &entry.kept, created, live_owner) {
            Ok(()) => {
                entry.state = EntryState::Pending;
                if let Err(error) = remove_tree_no_follow(&entry.kept, kept_owner) {
                    tracing::warn!(
                        restore = %record.id,
                        "the reverted copy stays at {}: {error:#}",
                        entry.kept.display()
                    );
                }
            }
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// What the staged path of an entry shows after an interrupted publication.
enum Staged {
    /// It still holds the staged tree: nothing was published.
    Unpublished,
    /// The staged tree went live, and any previous version was kept.
    Published,
}

/// Reconcile entries that are not marked published after a failed or
/// interrupted publication. The decision is made on the staged side, which
/// only this process can reach; the live target is never consulted, since
/// its parent may have been renamed or replaced meanwhile:
/// - the staged path still holds the staged inode: nothing was published;
/// - the staged path is gone: the staged tree went live;
/// - the staged path holds another inode: the exchange happened and it holds
///   the previous version, which is moved to the kept location.
///
/// Returns false when a previous version stays in staging or a staged path
/// could not be inspected; staging must then be kept.
fn settle_live_entries(record: &mut RestoreRecord, kept_owner: &Result<Option<u32>>) -> bool {
    let mut settled = true;
    for entry in &mut record.entries {
        // Before publication starts, staged inodes are not recorded yet.
        if entry.state != EntryState::Pending || entry.staged_inode == (0, 0) {
            continue;
        }
        let outcome = (|| -> Result<Staged> {
            let Some(staged) = EntryAt::open_if_present(&entry.staged, None)? else {
                return Ok(Staged::Published);
            };
            let Some(stat) = staged.stat()? else {
                return Ok(Staged::Published);
            };
            if (stat.st_dev, stat.st_ino) == entry.staged_inode {
                return Ok(Staged::Unpublished);
            }
            let owner = match kept_owner {
                Ok(owner) => *owner,
                Err(error) => bail!("the owner of the kept versions is unknown: {error:#}"),
            };
            let kept = EntryAt::open(&entry.kept, owner)?;
            rename_at(&staged, &kept, RenameFlags::RENAME_NOREPLACE)?;
            sync_renamed(&[&staged, &kept]);
            Ok(Staged::Published)
        })();
        match outcome {
            Ok(Staged::Published) => entry.state = EntryState::Published,
            Ok(Staged::Unpublished) => {}
            Err(error) => {
                tracing::warn!(
                    restore = %record.id,
                    "the previous version of {} may stay at {}: {error:#}",
                    entry.target.display(),
                    entry.staged.display()
                );
                settled = false;
            }
        }
    }
    settled
}

/// The uid that must own every directory of a kept tree that is changed or
/// removed. A session is confined to the caller. Otherwise a kept root whose
/// directory belongs to another user than this process (one inside a home)
/// must belong to that user throughout, also for administrators: the user can
/// move directories of others into it. Root-only kept roots in restore
/// staging hold previous versions of any owner.
fn kept_dir_owner(kept_root: &Path, confined: Option<u32>) -> Result<Option<u32>> {
    if confined.is_some() {
        return Ok(confined);
    }
    let effective = nix::unistd::Uid::effective().as_raw();
    Ok(parent_owner(kept_root)?.filter(|owner| *owner != effective))
}

/// Which version of an entry is live: `Some(true)` the archived one,
/// `Some(false)` the previous one, `None` when it was never published.
fn archived_live(state: RecordState, entry: &RecordEntry) -> Option<bool> {
    match entry.state {
        EntryState::Pending => None,
        EntryState::Reverted => Some(false),
        EntryState::Published => Some(state != RecordState::Undone),
    }
}

fn kept_bytes(record: &RestoreRecord, owner: Option<u32>) -> u64 {
    record
        .entries
        .iter()
        .map(|entry| tree_bytes(&entry.kept, owner).unwrap_or(0))
        .sum()
}

fn authorize(
    record: &RestoreRecord,
    scope: RestoreScope,
    caller: u32,
    home: Option<&HomeBinding>,
) -> Result<()> {
    if scope == RestoreScope::Admin {
        return Ok(());
    }
    let home = home.context("session access requires the caller's home")?;
    ensure!(
        record.requested_by == caller,
        "this restore belongs to another user"
    );
    ensure!(
        home.contains(&record.kept_root)
            && record
                .entries
                .iter()
                .all(|entry| home.contains(&entry.target) && home.contains(&entry.kept)),
        "this restore touches paths outside your home directory"
    );
    Ok(())
}

/// Undo (`Undone`) or redo (`Applied`) a restore by swapping every published
/// entry whose other version is live with its kept version.
pub fn swap_restore(
    config: &Config,
    id: &str,
    desired: RecordState,
    scope: RestoreScope,
    caller: u32,
    home: Option<&HomeBinding>,
) -> Result<RestoreRecord> {
    ensure!(
        matches!(desired, RecordState::Applied | RecordState::Undone),
        "a restore can only be undone or redone"
    );
    let state_dir = &config.backup.state_dir;
    let journal_lock = JournalLock::acquire(state_dir)?;
    recover_locked(config, &journal_lock)?;
    let mut record = load_record(state_dir, id)?;
    authorize(&record, scope, caller, home)?;
    ensure!(record.can_swap(), "this restore can no longer be changed");
    let undo = desired == RecordState::Undone;
    let mut archived: Vec<Option<bool>> = record
        .entries
        .iter()
        .map(|entry| archived_live(record.state, entry))
        .collect();
    if undo {
        ensure!(
            matches!(record.state, RecordState::Applied | RecordState::Partial),
            "this restore is not currently applied"
        );
    } else {
        ensure!(
            record.state == RecordState::Undone
                || (record.state == RecordState::Partial && archived.contains(&Some(false))),
            "this restore is not currently undone"
        );
    }
    let owner = confined_owner(scope, home)?;
    // Determined before anything moves: nothing may fail between the swaps
    // and saving the record.
    let kept_owner = kept_dir_owner(&record.kept_root, owner)?;
    ensure_no_newer_overlap(config, &record)?;
    // Undo swaps the entries whose archived version is live, newest first;
    // redo swaps the others in publication order.
    let mut order: Vec<usize> = (0..record.entries.len())
        .filter(|position| archived[*position] == Some(undo))
        .collect();
    if undo {
        order.reverse();
    }
    let paths: Vec<&Path> = order
        .iter()
        .flat_map(|position| {
            let entry = &record.entries[*position];
            [entry.target.as_path(), entry.kept.as_path()]
        })
        .collect();
    ensure_no_mounts(&paths)?;
    let mut swapped = Vec::with_capacity(order.len());
    let mut failure = None;
    for position in order {
        match swap_entry(&record.entries[position], undo, owner, false) {
            Ok(()) => {
                archived[position] = Some(!undo);
                swapped.push(position);
            }
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    if let Some(error) = failure {
        let mut stuck = false;
        for position in swapped.into_iter().rev() {
            match swap_entry(&record.entries[position], !undo, owner, true) {
                Ok(()) => archived[position] = Some(undo),
                Err(back) => {
                    tracing::warn!(
                        restore = %record.id,
                        "{} could not be swapped back: {back:#}",
                        record.entries[position].target.display()
                    );
                    stuck = true;
                }
            }
        }
        if !stuck {
            return Err(error);
        }
        // Record which version of every path is live, so that a later undo
        // or redo continues from here.
        record.state = RecordState::Partial;
        for (entry, archived) in record.entries.iter_mut().zip(&archived) {
            if let Some(archived) = archived {
                entry.state = if *archived {
                    EntryState::Published
                } else {
                    EntryState::Reverted
                };
            }
        }
        record.kept_bytes = kept_bytes(&record, kept_owner);
        save_record(state_dir, &mut record)?;
        return Err(error.context(format!(
            "restore {} stopped halfway and is recorded as partial",
            record.id
        )));
    }
    record.state = desired;
    for entry in &mut record.entries {
        if entry.state == EntryState::Reverted {
            entry.state = EntryState::Published;
        }
    }
    record.kept_bytes = kept_bytes(&record, kept_owner);
    save_record(state_dir, &mut record)?;
    Ok(record)
}

/// Swap one entry with its kept version, towards the previous version when
/// `undo`. Only an undo of a path the restore created may find no kept
/// version. `reversal` marks the swap that takes back a step of a failed
/// undo or redo.
#[cfg_attr(not(test), allow(unused_variables))]
fn swap_entry(entry: &RecordEntry, undo: bool, owner: Option<u32>, reversal: bool) -> Result<()> {
    #[cfg(test)]
    if reversal && FAIL_SWAP_BACK.with(std::cell::Cell::get) {
        bail!("injected swap-back failure");
    }
    let absent_ok = undo && entry.previous == EntryKind::Absent;
    swap_entries(&entry.target, &entry.kept, absent_ok, owner)
}

/// Overlapping restores are undone and redone newest first, in publication
/// order. Otherwise the versions kept by different restores would be swapped
/// into each other's kept directories, and discarding one could delete the
/// original data.
fn ensure_no_newer_overlap(config: &Config, record: &RestoreRecord) -> Result<()> {
    let state_dir = &config.backup.state_dir;
    let targets: Vec<&Path> = record
        .entries
        .iter()
        .filter(|entry| entry.state != EntryState::Pending)
        .map(|entry| entry.target.as_path())
        .collect();
    // Publication sequence first; records without one are older than all
    // others and keep their previous order by creation time and ID.
    let order = |other: &RestoreRecord| -> Result<_> {
        Ok((
            record_sequence(state_dir, &other.id)?,
            other.created_at,
            other.id.clone(),
        ))
    };
    let own = order(record)?;
    let candidates = scan_records(state_dir, |other| {
        matches!(other.state, RecordState::Applied | RecordState::Partial) && other.id != record.id
    })?;
    for other in &candidates {
        let overlap = other
            .entries
            .iter()
            .filter(|entry| archived_live(other.state, entry) == Some(true))
            .find(|entry| {
                targets.iter().any(|target| {
                    target.starts_with(&entry.target) || entry.target.starts_with(target)
                })
            });
        if let Some(entry) = overlap {
            if order(other)? > own {
                bail!(
                    "undo the newer restore {} first; it also changed {}",
                    other.id,
                    entry.target.display()
                );
            }
        }
    }
    Ok(())
}

/// Delete the kept versions of a restore. The live state is not changed.
pub fn discard_restore(
    config: &Config,
    id: &str,
    scope: RestoreScope,
    caller: u32,
    home: Option<&HomeBinding>,
) -> Result<RestoreRecord> {
    let journal_lock = JournalLock::acquire(&config.backup.state_dir)?;
    recover_locked(config, &journal_lock)?;
    let mut record = load_record(&config.backup.state_dir, id)?;
    authorize(&record, scope, caller, home)?;
    ensure!(
        record.state != RecordState::Discarded,
        "this restore was already discarded"
    );
    // Recovery settled every interrupted record above; these still run.
    ensure!(
        !matches!(
            record.state,
            RecordState::Prepared | RecordState::Publishing
        ),
        "this restore is still in progress"
    );
    // Nothing is deleted inside a directory of another user than the owner
    // of the kept tree, and no mount is entered.
    let owner = kept_dir_owner(&record.kept_root, confined_owner(scope, home)?)?;
    ensure_no_mounts(&[record.kept_root.as_path()])?;
    remove_tree_no_follow(&record.kept_root, owner)?;
    record.state = RecordState::Discarded;
    record.kept_bytes = 0;
    save_record(&config.backup.state_dir, &mut record)?;
    Ok(record)
}

pub fn list_restores(config: &Config, caller: Option<u32>) -> Result<Vec<RestoreRecord>> {
    let journal_lock = JournalLock::acquire(&config.backup.state_dir)?;
    recover_locked(config, &journal_lock)?;
    Ok(list_records(&config.backup.state_dir)?
        .into_iter()
        .filter(|record| caller.is_none_or(|uid| record.requested_by == uid))
        .collect())
}

pub fn recover_interrupted_restores(config: &Config) -> Result<Vec<RestoreRecord>> {
    let journal_lock = JournalLock::acquire(&config.backup.state_dir)?;
    recover_locked(config, &journal_lock)
}

/// Reconcile records left behind by a crash or power loss. Every record file
/// is scanned, not only the listed ones; records whose restore is still
/// running hold their record lock and are skipped. Entries are settled by
/// their staged paths (see [`settle_live_entries`]).
fn recover_locked(config: &Config, _lock: &JournalLock) -> Result<Vec<RestoreRecord>> {
    let state_dir = &config.backup.state_dir;
    let mut recovered = Vec::new();
    let interrupted = scan_records(state_dir, |record| {
        matches!(
            record.state,
            RecordState::Prepared | RecordState::Publishing
        )
    })?;
    for candidate in interrupted {
        let Some(record_lock) = RecordLock::try_acquire(state_dir, &candidate.id)? else {
            continue;
        };
        // Read it again under its lock: the restore may have just finished.
        let mut record = load_record(state_dir, &candidate.id)?;
        let owner = kept_dir_owner(&record.kept_root, None);
        let remove_staging = |record: &RestoreRecord| {
            if let Err(error) = remove_staging_no_follow(&record.staging) {
                tracing::warn!(restore = %record.id, "failed to remove restore staging: {error:#}");
            }
        };
        match record.state {
            // Nothing was exchanged: staging holds archived copies only.
            RecordState::Prepared => {
                remove_staging(&record);
                record.state = RecordState::Failed;
            }
            RecordState::Publishing => {
                let settled = settle_live_entries(&mut record, &owner);
                if settled {
                    remove_staging(&record);
                }
                let published = record
                    .entries
                    .iter()
                    .any(|entry| entry.state == EntryState::Published);
                record.state = if published || !settled {
                    RecordState::Partial
                } else {
                    RecordState::Failed
                };
            }
            _ => continue,
        }
        if record.state == RecordState::Failed {
            if let Ok(owner) = owner {
                let _ = remove_empty_tree_no_follow(&record.kept_root, owner);
            }
        }
        save_record(state_dir, &mut record)?;
        drop(record_lock);
        tracing::warn!(restore = %record.id, state = ?record.state, "reconciled an interrupted restore");
        recovered.push(record);
    }
    Ok(recovered)
}

#[cfg(test)]
thread_local! {
    static FAIL_PUBLISH_AT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// Fail after the exchange at an entry, without moving the previous
    /// version or swapping back; `true` also occupies the kept path.
    static FAIL_KEEP_AT: std::cell::Cell<Option<(usize, bool)>> = const { std::cell::Cell::new(None) };
    /// Fail every swap that takes back a step of a failed undo or redo.
    static FAIL_SWAP_BACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
mod tests;
