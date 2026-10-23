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

use anyhow::{Context, Result, ensure};
use nix::fcntl::{AT_FDCWD, AtFlags};
use nix::sys::stat::Mode;
use nix::unistd::{Gid, Uid, fchownat};
use serde::Serialize;
use tempfile::Builder;

use super::fsops::{
    create_directory_all_no_follow, device_of_directory, ensure_no_symlink_components,
    exists_no_follow, open_directory_no_follow, private_directory_chain, remove_tree_no_follow,
    rename_exchange, rename_no_replace, staging_root_for, swap_entries, tree_bytes,
};
use super::journal::{
    EntryKind, EntryState, JournalLock, RECORD_VERSION, RecordEntry, RecordState, RestoreRecord,
    create_record, list_records, load_record, new_record_id, save_record,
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
        let current = EntryKind::of(&target)?;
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
                    item.uid.is_none_or(|uid| uid == home.uid),
                    "the snapshot contains files of another user below {}; use an administrator restore",
                    target.display()
                );
            }
        }
        let unchanged = current == EntryKind::Symlink
            && archived.kind == FileType::Symlink
            && fs::read_link(&target)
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
            files += root_files;
            bytes += root_bytes;
        }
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
        let parent = if candidate == target {
            target.parent().context("restore target has no parent")?
        } else {
            candidate.as_path()
        };
        ensure_no_symlink_components(parent)?;
        ensure!(
            fs::symlink_metadata(parent)?.is_dir(),
            "restore target parent is not a directory: {}",
            parent.display()
        );
        EntryKind::of(&to_target(&root)?)?;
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
    create_directory_all_no_follow(&config.backup.state_dir, Mode::from_bits_truncate(0o700))?;
    let _lock = LocalLock::acquire(&config.backup.state_dir, LockMode::Shared)?;
    let journal_lock = JournalLock::acquire(&config.backup.state_dir)?;
    recover_locked(config, &journal_lock)?;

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

    let parents: Vec<PathBuf> = publish
        .iter()
        .map(|entry| {
            entry
                .target
                .parent()
                .map(Path::to_path_buf)
                .context("restore target has no parent")
        })
        .collect::<Result<_>>()?;
    let targets: Vec<&Path> = publish.iter().map(|entry| entry.target.as_path()).collect();
    let staging_root = staging_root_for(config, &parents, &targets)?;
    ensure_staging_capacity(&staging_root, live.bytes)?;
    let id = new_record_id(request.record_seed.as_deref())?;
    let kept_root = prepare_kept_root(config, request, &id, &parents, &staging_root)?;
    let staging = Builder::new()
        .prefix("inplace-")
        .tempdir_in(&staging_root)?
        .keep();

    let now = utc_now();
    let mut record = RestoreRecord {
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
    create_record(&config.backup.state_dir, &record)?;

    let result = stage_and_publish(backend, config, request, &live, &mut record, &report).await;
    if let Err(error) = result {
        let revert = revert_published(config, &mut record);
        record.state = RecordState::Failed;
        let _ = save_record(&config.backup.state_dir, &mut record);
        let _ = remove_tree_no_follow(&record.staging);
        let _ = remove_empty_kept_root(&record.kept_root);
        if let Err(revert) = revert {
            return Err(error.context(format!(
                "restore {} could not be fully reverted: {revert:#}",
                record.id
            )));
        }
        return Err(error);
    }
    record.state = RecordState::Applied;
    record.kept_bytes = record
        .entries
        .iter()
        .map(|entry| tree_bytes(&entry.kept).unwrap_or(0))
        .sum();
    save_record(&config.backup.state_dir, &mut record)?;
    remove_tree_no_follow(&record.staging)?;
    report(
        RestorePhase::Complete,
        record.entries.len() as u64,
        record.entries.len() as u64,
        record.files,
        record.bytes,
    );
    Ok(record)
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

async fn stage_and_publish<B, R>(
    backend: &B,
    config: &Config,
    request: &InPlaceRequest,
    live: &RestorePlan,
    record: &mut RestoreRecord,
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
    revalidate_snapshot(backend, live).await?;

    for entry in &mut record.entries {
        let metadata = fs::symlink_metadata(&entry.staged)?;
        entry.staged_inode = (metadata.dev(), metadata.ino());
    }
    record.state = RecordState::Publishing;
    save_record(&config.backup.state_dir, record)?;

    let total = record.entries.len() as u64;
    let owner = kept_owner(request, &record.kept_root);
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
        let entry = &mut record.entries[position];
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
        entry.previous = EntryKind::of(&entry.target)?;
        if entry.previous == EntryKind::Absent {
            rename_no_replace(&entry.staged, &entry.target)?;
        } else {
            rename_exchange(&entry.staged, &entry.target)?;
            if let Err(error) = rename_no_replace(&entry.staged, &entry.kept) {
                rename_exchange(&entry.staged, &entry.target)
                    .context("failed to restore the live version after a kept-copy error")?;
                return Err(error.context("the previous version could not be kept"));
            }
        }
        entry.state = EntryState::Published;
        save_record(&config.backup.state_dir, record)?;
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
    if let Some(home) = effective_home(request) {
        let all_in_home = parents
            .iter()
            .all(|parent| parent == &home.path || home.contains(parent));
        if all_in_home && device_of_directory(&home.path)? == device_of_directory(&parents[0])? {
            let root = private_directory_chain(
                &home.path,
                &["Restored", "Boxup", &config.host.id, &leaf],
                (home.uid, home.gid),
            )?;
            return Ok(root);
        }
    }
    ensure!(
        request.scope == RestoreScope::Admin,
        "session restores keep previous versions only inside the home directory"
    );
    let owner = (
        nix::unistd::Uid::effective().as_raw(),
        nix::unistd::Gid::effective().as_raw(),
    );
    private_directory_chain(staging_root, &[&leaf], owner)
}

fn kept_owner(request: &InPlaceRequest, kept_root: &Path) -> (u32, u32) {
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

fn revert_published(config: &Config, record: &mut RestoreRecord) -> Result<()> {
    let mut first_error = None;
    for entry in record.entries.iter_mut().rev() {
        if entry.state != EntryState::Published {
            continue;
        }
        let result = swap_entries(&entry.target, &entry.kept)
            .and_then(|()| remove_tree_no_follow(&entry.kept));
        match result {
            Ok(()) => entry.state = EntryState::Pending,
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    let _ = save_record(&config.backup.state_dir, record);
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn remove_empty_kept_root(path: &Path) -> Result<()> {
    if exists_no_follow(path)? && tree_bytes(path)? == 0 {
        let mut empty = true;
        let mut pending = vec![path.to_path_buf()];
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(&directory)? {
                let entry = entry?;
                if fs::symlink_metadata(entry.path())?.is_dir() {
                    pending.push(entry.path());
                } else {
                    empty = false;
                }
            }
        }
        if empty {
            remove_tree_no_follow(path)?;
        }
    }
    Ok(())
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
/// entry with its kept version.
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
    let journal_lock = JournalLock::acquire(&config.backup.state_dir)?;
    recover_locked(config, &journal_lock)?;
    let mut record = load_record(&config.backup.state_dir, id)?;
    authorize(&record, scope, caller, home)?;
    ensure!(record.can_swap(), "this restore can no longer be changed");
    match desired {
        RecordState::Undone => ensure!(
            matches!(record.state, RecordState::Applied | RecordState::Partial),
            "this restore is not currently applied"
        ),
        _ => ensure!(
            record.state == RecordState::Undone,
            "this restore is not currently undone"
        ),
    }
    let published: Vec<usize> = record
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.state == EntryState::Published)
        .map(|(position, _)| position)
        .collect();
    let order: Vec<usize> = if desired == RecordState::Undone {
        published.iter().rev().copied().collect()
    } else {
        published
    };
    let mut swapped = Vec::with_capacity(order.len());
    for position in order {
        let entry = &record.entries[position];
        if let Err(error) = swap_entries(&entry.target, &entry.kept) {
            for previous in swapped.iter().rev() {
                let entry: &RecordEntry = &record.entries[*previous];
                let _ = swap_entries(&entry.target, &entry.kept);
            }
            return Err(error);
        }
        swapped.push(position);
    }
    record.state = desired;
    save_record(&config.backup.state_dir, &mut record)?;
    Ok(record)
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
    let parent = record
        .kept_root
        .parent()
        .context("kept directory has no parent")?;
    ensure_no_symlink_components(parent)?;
    open_directory_no_follow(parent)?;
    remove_tree_no_follow(&record.kept_root)?;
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

/// Reconcile records left behind by a crash or power loss. Entries whose
/// staged inode is live were published; their previous version is moved from
/// staging to the kept location if the move did not happen yet.
fn recover_locked(config: &Config, _lock: &JournalLock) -> Result<Vec<RestoreRecord>> {
    let mut recovered = Vec::new();
    for mut record in list_records(&config.backup.state_dir)? {
        match record.state {
            RecordState::Prepared => {
                remove_tree_no_follow(&record.staging)?;
                record.state = RecordState::Failed;
            }
            RecordState::Publishing => {
                for entry in &mut record.entries {
                    if entry.state == EntryState::Published {
                        continue;
                    }
                    let live = fs::symlink_metadata(&entry.target)
                        .ok()
                        .map(|metadata| (metadata.dev(), metadata.ino()));
                    if live != Some(entry.staged_inode) {
                        continue;
                    }
                    if entry.previous != EntryKind::Absent
                        && exists_no_follow(&entry.staged)?
                        && !exists_no_follow(&entry.kept)?
                    {
                        rename_no_replace(&entry.staged, &entry.kept)?;
                    }
                    entry.state = EntryState::Published;
                }
                remove_tree_no_follow(&record.staging)?;
                record.state = if record
                    .entries
                    .iter()
                    .any(|entry| entry.state == EntryState::Published)
                {
                    RecordState::Partial
                } else {
                    RecordState::Failed
                };
            }
            _ => continue,
        }
        save_record(&config.backup.state_dir, &mut record)?;
        tracing::warn!(restore = %record.id, state = ?record.state, "reconciled an interrupted restore");
        recovered.push(record);
    }
    Ok(recovered)
}

#[cfg(test)]
thread_local! {
    static FAIL_PUBLISH_AT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
mod tests;
