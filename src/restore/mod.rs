//! Live-validated restore. The SQLite index is never trusted here: every
//! selection is checked against the live archive manifest and the immutable
//! archive ID is revalidated before and after extraction.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use futures::TryStreamExt;
use nix::fcntl::{RenameFlags, renameat2};
use nix::sys::stat::Mode;
use tempfile::Builder;

use crate::backend::Backend;
use crate::config::{Config, validate_absolute};
use crate::domain::{ArchiveItem, FileType};
use crate::jobs::{LocalLock, LockMode};

pub mod archived;
mod emergency;
mod fsops;
pub mod journal;
pub mod replace;
#[cfg(test)]
pub(crate) mod test_support;
mod verify;

pub use archived::{
    ArchivedFile, ArchivedPreview, ArchivedReadRefusal, MAX_ARCHIVED_READ_BYTES,
    preview_archived_file, read_archived_file, read_archived_files,
};
pub use emergency::restore_overwrite_root;
pub use fsops::{
    create_directory_all_no_follow, ensure_no_symlink_components, open_directory_no_follow,
    private_directory_chain, staging_root_for,
};
pub use replace::{
    HomeBinding, InPlacePlan, InPlaceRequest, PlannedAction, PlannedEntry, RestoreScope,
    discard_restore, list_restores, plan_in_place, recover_interrupted_restores, restore_in_place,
    swap_restore,
};
use verify::verify_extracted_manifest;

/// A confined copy restore found archived entries of another user at or below
/// the selection. Only an administrator restore may copy them.
#[derive(Debug, thiserror::Error)]
#[error("the selection contains files of another user at {0}; use an administrator restore")]
pub struct ForeignOwner(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePlan {
    pub snapshot: String,
    pub snapshot_id: String,
    pub paths: Vec<String>,
    pub files: u64,
    pub bytes: u64,
    pub(crate) manifest: BTreeMap<String, ArchiveItem>,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RestorePhase {
    Validating,
    Extracting,
    Verifying,
    Publishing,
    Complete,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct RestoreProgress {
    pub phase: RestorePhase,
    pub current: u64,
    pub total: u64,
    pub files: u64,
    pub bytes: u64,
}

pub async fn restore<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    snapshot: &str,
    inputs: &[String],
    target: &Path,
) -> Result<RestorePlan> {
    restore_copy_owned(backend, config, snapshot, inputs, target, None, |_| Ok(())).await
}

/// [`restore`] with two optional confinements. `required_uid` refuses archived
/// entries at or below the selection that belong to another user. `prepare`
/// runs on the verified staged tree, while it is still private to the staging
/// directory, immediately before publication.
pub async fn restore_copy_owned<B, F>(
    backend: &B,
    config: &Config,
    snapshot: &str,
    inputs: &[String],
    target: &Path,
    required_uid: Option<u32>,
    prepare: F,
) -> Result<RestorePlan>
where
    B: Backend + ?Sized,
    F: FnOnce(&Path) -> Result<()>,
{
    let paths = normalize_paths(config, inputs)?;
    validate_restore_target(target)?;
    ensure_target_not_denied(config, target)?;
    create_directory_all_no_follow(&config.backup.state_dir, Mode::from_bits_truncate(0o700))?;
    let _lock = LocalLock::acquire(&config.backup.state_dir, LockMode::Shared)?;
    let plan = validate_live_selection(backend, config, snapshot, &paths).await?;
    if let Some(uid) = required_uid {
        ensure_selection_owned_by(&plan, uid)?;
    }
    validate_new_target(target)?;
    let target_parent = target.parent().context("restore target has no parent")?;
    ensure_no_symlink_components(target_parent)?;
    open_directory_no_follow(target_parent)
        .context("restore target parent does not exist or is unsafe")?;
    // Publication is one rename, so staging must live on the target filesystem.
    let staging_root = staging_root_for(config, &[target_parent.to_path_buf()], &[target])?;

    ensure_staging_capacity(&staging_root, plan.bytes)?;
    let staging = Builder::new()
        .prefix("restore-")
        .tempdir_in(&staging_root)?;
    revalidate_snapshot(backend, &plan).await?;
    backend
        .extract(&plan.snapshot, &paths, staging.path())
        .await?;
    verify_extracted_manifest(staging.path(), &plan, config)?;
    prepare(staging.path())?;
    revalidate_snapshot(backend, &plan).await?;
    publish_directory(staging.path(), target)?;
    Ok(plan)
}

/// Ancestors above the selection (such as `home`) legitimately belong to other
/// users and are not restored as content, so only selected subtrees count.
fn ensure_selection_owned_by(plan: &RestorePlan, uid: u32) -> Result<()> {
    for item in plan.manifest.values() {
        let selected = plan
            .paths
            .iter()
            .any(|path| archive_path_matches(&item.path, path));
        if selected && item.uid.is_some_and(|owner| owner != uid) {
            return Err(ForeignOwner(format!("/{}", item.path)).into());
        }
    }
    Ok(())
}

pub(crate) fn minimal_restore_paths(mut paths: Vec<String>) -> Vec<String> {
    paths.sort();
    let mut minimal: Vec<String> = Vec::with_capacity(paths.len());
    for path in paths {
        if !minimal
            .iter()
            .any(|ancestor| archive_path_matches(&path, ancestor))
        {
            minimal.push(path);
        }
    }
    minimal
}

// Use the validated live manifest and the actual staging filesystem. This is a
// preflight estimate, not a reservation; concurrent writers can still exhaust space.
pub(crate) fn ensure_staging_capacity(staging: &Path, bytes: u64) -> Result<()> {
    let stats = nix::sys::statvfs::statvfs(staging)?;
    let available = stats
        .blocks_available()
        .saturating_mul(stats.fragment_size());
    let required = bytes
        .checked_add(64 * 1024 * 1024)
        .context("restore size exceeds available storage")?;
    ensure!(
        available >= required,
        "insufficient restore staging space: need {required} bytes including reserve, available {available}"
    );
    Ok(())
}

pub fn normalize_paths(config: &Config, inputs: &[String]) -> Result<Vec<String>> {
    config.validate()?;
    ensure!(!inputs.is_empty(), "at least one restore path is required");
    ensure!(inputs.len() <= 10_000, "too many restore path selections");
    let mut normalized = Vec::with_capacity(inputs.len());
    for input in inputs {
        ensure!(
            !input.chars().any(char::is_control),
            "restore path contains control characters"
        );
        let archive_path = input.strip_prefix('/').unwrap_or(input);
        ensure!(
            !archive_path.is_empty(),
            "restoring archive root is not allowed"
        );
        validate_archive_path(archive_path)
            .with_context(|| format!("invalid restore path {input:?}"))?;
        let relative = archive_path.to_owned();
        ensure_not_denied(config, &relative, true)?;
        if !normalized.contains(&relative) {
            normalized.push(relative);
        }
    }
    Ok(normalized)
}

pub fn validate_mountpoint(target: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(target)
        .with_context(|| format!("mountpoint does not exist: {}", target.display()))?;
    ensure!(
        !metadata.file_type().is_symlink(),
        "mountpoint may not be a symlink"
    );
    ensure!(metadata.is_dir(), "mountpoint must be a directory");
    ensure!(
        fs::read_dir(target)?.next().is_none(),
        "mountpoint must be empty"
    );
    ensure!(
        Path::new("/usr/bin/fusermount3").exists() || Path::new("/usr/bin/fusermount").exists(),
        "FUSE userspace support is missing; install pyfuse3 or llfuse and fusermount"
    );
    let fuse_module = std::process::Command::new("/usr/bin/python3")
        .args([
            "-c",
            "import importlib.util,sys; sys.exit(0 if importlib.util.find_spec('pyfuse3') or importlib.util.find_spec('llfuse') else 1)",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    ensure!(
        fuse_module.is_ok_and(|status| status.success()),
        "Borg mount requires the pyfuse3 or llfuse Python module"
    );
    Ok(())
}

pub(crate) async fn validate_live_selection<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    snapshot: &str,
    paths: &[String],
) -> Result<RestorePlan> {
    validate_live_selection_with_progress(backend, config, snapshot, paths, |_| {}).await
}

pub(crate) async fn validate_live_selection_with_progress<B, F>(
    backend: &B,
    config: &Config,
    snapshot: &str,
    paths: &[String],
    mut progress: F,
) -> Result<RestorePlan>
where
    B: Backend + ?Sized,
    F: FnMut(u64),
{
    let snapshots = backend.list_snapshots().await?;
    let mut matching = snapshots
        .into_iter()
        .filter(|candidate| candidate.name == snapshot);
    let snapshot = matching
        .next()
        .context("snapshot does not exist in the live repository")?;
    ensure!(
        matching.next().is_none(),
        "live repository returned a duplicate snapshot name"
    );
    validate_archive_id(&snapshot.id)?;
    let mut stream = backend.list_files_selected(&snapshot.name, paths).await?;
    let mut files = 0_u64;
    let mut bytes = 0_u64;
    let mut scanned = 0_u64;
    let mut found = vec![false; paths.len()];
    let mut manifest = BTreeMap::new();
    while let Some(item) = stream.try_next().await? {
        scanned = scanned
            .checked_add(1)
            .context("archive scan count overflow")?;
        if scanned == 1 || scanned % 250 == 0 {
            progress(scanned);
        }
        validate_archive_path(&item.path)
            .with_context(|| format!("live archive contains an unsafe path: {:?}", item.path))?;
        let selected = paths
            .iter()
            .enumerate()
            .filter_map(|(position, path)| {
                archive_path_matches(&item.path, path).then_some(position)
            })
            .collect::<Vec<_>>();
        let ancestor = paths
            .iter()
            .any(|path| item.path != *path && archive_path_matches(path, &item.path));
        if !selected.is_empty() || ancestor {
            for position in selected {
                found[position] = true;
            }
            if ancestor {
                ensure!(
                    item.kind == FileType::Directory,
                    "restore path has a non-directory archive ancestor: {}",
                    item.path
                );
            }
            ensure!(
                !item.kind.is_special(),
                "restore contains unsupported special file: {}",
                item.path
            );
            files = files
                .checked_add(1)
                .context("restore file count overflow")?;
            if item.kind == FileType::File {
                bytes = bytes
                    .checked_add(item.size)
                    .context("restore byte count overflow")?;
            }
            ensure!(
                files <= config.restore.max_files,
                "restore exceeds max_files"
            );
            ensure!(
                bytes <= config.restore.max_bytes,
                "restore exceeds max_bytes"
            );
            ensure!(
                manifest.insert(item.path.clone(), item).is_none(),
                "live archive contains a duplicate path"
            );
        }
    }
    progress(scanned);
    for (path, exists) in paths.iter().zip(found) {
        ensure!(exists, "selected path is absent from live snapshot: {path}");
    }
    add_synthetic_ancestors(paths, &mut manifest, &mut files, config.restore.max_files)?;
    Ok(RestorePlan {
        snapshot: snapshot.name,
        snapshot_id: snapshot.id,
        paths: paths.to_vec(),
        files,
        bytes,
        manifest,
    })
}

pub(crate) fn add_synthetic_ancestors(
    paths: &[String],
    manifest: &mut BTreeMap<String, ArchiveItem>,
    files: &mut u64,
    max_files: u64,
) -> Result<()> {
    for selected in paths {
        let mut ancestor = Path::new(selected).parent();
        while let Some(path) = ancestor.filter(|path| !path.as_os_str().is_empty()) {
            let path = path
                .to_str()
                .context("restore path ancestor is not UTF-8")?;
            if !manifest.contains_key(path) {
                *files = files
                    .checked_add(1)
                    .context("restore file count overflow")?;
                ensure!(*files <= max_files, "restore exceeds max_files");
                manifest.insert(
                    path.to_owned(),
                    ArchiveItem {
                        path: path.to_owned(),
                        kind: FileType::Directory,
                        size: 0,
                        mtime: None,
                        mode: None,
                        uid: None,
                        gid: None,
                        user: None,
                        group: None,
                        link_target: None,
                        health: None,
                    },
                );
            }
            ancestor = path.rsplit_once('/').map(|(parent, _)| Path::new(parent));
        }
    }
    Ok(())
}

pub(crate) async fn revalidate_snapshot<B: Backend + ?Sized>(
    backend: &B,
    plan: &RestorePlan,
) -> Result<()> {
    let snapshots = backend.list_snapshots().await?;
    let matching: Vec<_> = snapshots
        .iter()
        .filter(|snapshot| snapshot.name == plan.snapshot)
        .collect();
    ensure!(
        matching.len() == 1 && matching[0].id == plan.snapshot_id,
        "snapshot identity changed during restore"
    );
    Ok(())
}

pub(crate) fn ensure_not_denied(
    config: &Config,
    relative: &str,
    allow_inventory: bool,
) -> Result<()> {
    let absolute = Path::new("/").join(relative);
    let inventory = config.backup.state_dir.join("inventory");
    let mut denied: Vec<&Path> = config
        .restore
        .denied_paths
        .iter()
        .map(PathBuf::as_path)
        .collect();
    denied.extend([
        config.repository.passphrase_file.as_path(),
        config.repository.ssh_key.as_path(),
        config.repository.known_hosts.as_path(),
        config.backup.state_dir.as_path(),
        config.backup.cache_dir.as_path(),
        config.index.path.as_path(),
        config.restore.staging_dir.as_path(),
    ]);
    if let Some(path) = &config.source_path {
        denied.push(path);
    }
    if let Some(path) = &config.repository.maintenance_ssh_key {
        denied.push(path);
    }
    denied.extend(config.notifications.endpoint_files().map(PathBuf::as_path));
    for path in denied {
        if allow_inventory
            && path == config.backup.state_dir
            && (absolute == inventory || absolute.starts_with(&inventory))
        {
            continue;
        }
        if absolute == path || absolute.starts_with(path) || path.starts_with(&absolute) {
            bail!(
                "restore selection overlaps protected path {}",
                path.display()
            );
        }
    }
    Ok(())
}

pub(crate) fn ensure_target_not_denied(config: &Config, target: &Path) -> Result<()> {
    let relative = target
        .strip_prefix("/")?
        .to_str()
        .context("restore target is not UTF-8")?;
    ensure_not_denied(config, relative, false)?;
    if let Some(path) = &config.docker.staging_dir {
        ensure!(
            target != path && !target.starts_with(path) && !path.starts_with(target),
            "restore target overlaps Docker staging path {}",
            path.display()
        );
    }
    Ok(())
}

pub(crate) fn archive_path_matches(candidate: &str, selected: &str) -> bool {
    candidate == selected
        || candidate
            .strip_prefix(selected)
            .is_some_and(|remainder| remainder.starts_with('/'))
}

fn validate_new_target(target: &Path) -> Result<()> {
    match fs::symlink_metadata(target) {
        Ok(metadata) => {
            ensure!(
                !metadata.file_type().is_symlink(),
                "restore target may not be a symlink"
            );
            ensure!(
                metadata.is_dir(),
                "existing restore target must be a directory"
            );
            ensure!(
                fs::read_dir(target)?.next().is_none(),
                "existing restore target must be empty"
            );
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn validate_restore_target(target: &Path) -> Result<()> {
    validate_absolute(target)?;
    ensure!(
        target != Path::new("/"),
        "normal restore target cannot be /"
    );
    Ok(())
}

fn publish_directory(staging: &Path, target: &Path) -> Result<()> {
    let target_parent = target.parent().context("restore target has no parent")?;
    ensure_no_symlink_components(target_parent)?;
    match fs::symlink_metadata(target) {
        Ok(_) => {
            validate_new_target(target)?;
            fs::remove_dir(target).context("failed to remove the existing empty restore target")?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let staging_parent = staging.parent().context("restore staging has no parent")?;
    let staging_name = staging
        .file_name()
        .context("restore staging has no file name")?;
    let target_name = target
        .file_name()
        .context("restore target has no file name")?;
    let staging_parent = open_directory_no_follow(staging_parent)?;
    let target_parent = open_directory_no_follow(target_parent)?;
    renameat2(
        &staging_parent,
        staging_name,
        &target_parent,
        target_name,
        RenameFlags::RENAME_NOREPLACE,
    )
    .context("atomic no-replace restore publication failed")?;
    Ok(())
}

pub(crate) fn validate_archive_path(path: &str) -> Result<()> {
    ensure!(!path.is_empty(), "archive path is empty");
    ensure!(!path.starts_with('/'), "archive path must be relative");
    ensure!(
        !path.chars().any(char::is_control),
        "archive path contains control characters"
    );
    ensure!(
        path.split('/')
            .all(|part| !part.is_empty() && part != "." && part != ".."),
        "archive path is not normalized"
    );
    ensure!(
        Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_))),
        "archive path contains unsupported components"
    );
    Ok(())
}

fn validate_archive_id(id: &str) -> Result<()> {
    ensure!(
        id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "live snapshot has an invalid immutable archive ID"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use async_trait::async_trait;
    use futures::stream;
    use std::os::unix::fs::symlink;

    use super::test_support::{archive_item, config};
    use super::*;
    use crate::backend::{DiffStream, FileStream};
    use crate::domain::{CreateRequest, DiffEntry, RepositoryIdentity, Snapshot};

    #[test]
    fn restore_capacity_refuses_impossible_manifest_without_creating_files() {
        let temp = tempfile::tempdir().unwrap();
        assert!(ensure_staging_capacity(temp.path(), u64::MAX).is_err());
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
        assert!(ensure_staging_capacity(temp.path(), 0).is_ok());
    }

    #[test]
    fn rejects_traversal_and_root() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        assert!(normalize_paths(&config, &["../etc/shadow".into()]).is_err());
        assert!(normalize_paths(&config, &["/".into()]).is_err());
    }

    #[test]
    fn wildcard_is_preserved_literally() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        assert_eq!(
            normalize_paths(&config, &["/home/a*".into()]).unwrap(),
            ["home/a*"]
        );
        assert!(archive_path_matches("home/a*", "home/a*"));
        assert!(!archive_path_matches("home/alice", "home/a*"));
    }

    #[test]
    fn selector_prefixes_are_preserved_as_literal_names() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let inputs = ["re:item", "sh:item", "fm:item", "pp:item", "pf:item"].map(str::to_owned);
        assert_eq!(normalize_paths(&config, &inputs).unwrap(), inputs);
    }

    #[test]
    fn rejects_non_normal_restore_selections() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        for input in [
            "home/./user",
            "home/../user",
            "/home//user",
            "home/user/",
            "//home/user",
            "home/new\nline",
        ] {
            assert!(normalize_paths(&config, &[input.into()]).is_err());
        }
    }

    #[test]
    fn restore_path_normalization_rejects_invalid_configured_paths() {
        let temp = tempfile::tempdir().unwrap();
        let mut invalid_config = config(temp.path());
        invalid_config.backup.sources = vec!["/home/./user".into()];
        assert!(normalize_paths(&invalid_config, &["home/user".into()]).is_err());

        let mut invalid_config = config(temp.path());
        invalid_config.restore.denied_paths = vec!["/etc/../secret".into()];
        assert!(normalize_paths(&invalid_config, &["home/user".into()]).is_err());
    }

    #[test]
    fn rejects_credential_and_loaded_config_paths() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = config(temp.path());
        config.source_path = Some("/home/user/.config/boxup/config.toml".into());
        config.repository.maintenance_ssh_key = Some("/etc/boxup/maintenance_key".into());
        config.notifications.discord_webhook_file = Some("/run/credentials/webhook".into());

        assert!(normalize_paths(&config, &["/home/user/.config".into()]).is_err());
        assert!(normalize_paths(&config, &["/etc/boxup/maintenance_key".into()]).is_err());
        assert!(normalize_paths(&config, &["/run/credentials".into()]).is_err());
    }

    #[test]
    fn rejects_existing_nonempty_destination() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("occupied"), "x").unwrap();
        assert!(validate_new_target(temp.path()).is_err());
    }

    #[test]
    fn rejects_non_normal_target_components() {
        assert!(validate_restore_target(Path::new("/tmp/./restore")).is_err());
        assert!(validate_restore_target(Path::new("/tmp/../restore")).is_err());
        assert!(validate_restore_target(Path::new("/tmp//restore")).is_err());
        assert!(validate_restore_target(Path::new("/tmp/restore\nname")).is_err());
    }

    #[test]
    fn allows_selecting_archived_docker_staging_for_external_restore() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = config(temp.path());
        let docker_staging = temp.path().join("docker-staging");
        config.docker.enabled = true;
        config.docker.staging_dir = Some(docker_staging.clone());
        let selected = docker_staging
            .strip_prefix("/")
            .unwrap()
            .display()
            .to_string();
        assert_eq!(
            normalize_paths(&config, std::slice::from_ref(&selected)).unwrap(),
            [selected]
        );
        assert!(ensure_target_not_denied(&config, &docker_staging).is_err());
        assert!(ensure_target_not_denied(&config, &temp.path().join("external-restore")).is_ok());
    }

    #[test]
    fn allows_selecting_archived_inventory_only_for_external_restore() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let inventory = config.backup.state_dir.join("inventory/archive.json");
        let selected = inventory.strip_prefix("/").unwrap().display().to_string();

        assert_eq!(
            normalize_paths(&config, std::slice::from_ref(&selected)).unwrap(),
            [selected]
        );
        assert!(
            normalize_paths(
                &config,
                &[config
                    .backup
                    .state_dir
                    .join("last-success.json")
                    .strip_prefix("/")
                    .unwrap()
                    .display()
                    .to_string()]
            )
            .is_err()
        );
        assert!(ensure_target_not_denied(&config, &inventory).is_err());
        assert!(ensure_target_not_denied(&config, &temp.path().join("external-restore")).is_ok());
    }

    #[test]
    fn rejects_target_symlink_hazard() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = temp.path().join("link");
        symlink(&real, &link).unwrap();
        assert!(validate_new_target(&link).is_err());
        assert!(ensure_no_symlink_components(&link).is_err());
    }

    #[test]
    fn directory_creation_never_follows_a_symlink_component() {
        let temp = tempfile::tempdir().unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let link = temp.path().join("link");
        symlink(&outside, &link).unwrap();

        assert!(
            create_directory_all_no_follow(&link.join("created"), Mode::from_bits_truncate(0o700))
                .is_err()
        );
        assert!(!outside.join("created").exists());
    }

    #[test]
    fn publishes_into_an_existing_empty_destination() {
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("staging");
        let target = temp.path().join("target");
        fs::create_dir(&staging).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(staging.join("restored"), "data").unwrap();

        publish_directory(&staging, &target).unwrap();

        assert_eq!(fs::read_to_string(target.join("restored")).unwrap(), "data");
        assert!(!staging.exists());
    }

    #[test]
    fn parent_restore_selection_supersedes_selected_descendants() {
        assert_eq!(
            minimal_restore_paths(vec![
                "home/alice/.config/hypr/hyprland.conf".into(),
                "home/alice/.config/hypr".into(),
                "home/alice/Documents".into(),
            ]),
            ["home/alice/.config/hypr", "home/alice/Documents"]
        );
    }

    #[test]
    fn publication_never_replaces_an_occupied_destination() {
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("staging");
        let target = temp.path().join("target");
        fs::create_dir(&staging).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(staging.join("restored"), "new").unwrap();
        fs::write(target.join("existing"), "old").unwrap();

        assert!(publish_directory(&staging, &target).is_err());
        assert_eq!(fs::read_to_string(target.join("existing")).unwrap(), "old");
        assert_eq!(fs::read_to_string(staging.join("restored")).unwrap(), "new");
    }

    struct RestoreBackend {
        state_dir: PathBuf,
        snapshot_calls: AtomicUsize,
        lock_observed: Arc<AtomicBool>,
        change_identity_at: Option<usize>,
    }

    #[async_trait]
    impl Backend for RestoreBackend {
        async fn preflight(&self) -> Result<()> {
            Ok(())
        }

        async fn repository_exists(&self) -> Result<bool> {
            Ok(true)
        }

        async fn init_repository(&self) -> Result<()> {
            bail!("not used")
        }

        async fn repository_identity(&self) -> Result<RepositoryIdentity> {
            Ok(RepositoryIdentity {
                id: "f".repeat(64),
                location: "/test".into(),
            })
        }

        async fn list_snapshots(&self) -> Result<Vec<Snapshot>> {
            let call = self.snapshot_calls.fetch_add(1, Ordering::SeqCst);
            let id = if self
                .change_identity_at
                .is_some_and(|change_identity_at| call >= change_identity_at)
            {
                "b".repeat(64)
            } else {
                "a".repeat(64)
            };
            Ok(vec![Snapshot {
                id,
                name: "test-archive".into(),
                start: chrono::DateTime::UNIX_EPOCH,
                end: None,
                hostname: None,
                username: None,
            }])
        }

        async fn list_files(&self, _snapshot: &str, _path: Option<&str>) -> Result<FileStream> {
            Ok(Box::pin(stream::iter([
                Ok(archive_item("etc", FileType::Directory, 0)),
                Ok(archive_item("etc/hosts", FileType::File, 4)),
            ])))
        }

        async fn create(&self, _request: &CreateRequest) -> Result<crate::domain::BackupResult> {
            bail!("not used")
        }

        async fn extract(
            &self,
            _snapshot: &str,
            paths: &[String],
            destination: &Path,
        ) -> Result<()> {
            ensure!(paths == ["etc/hosts"], "unexpected restore selection");
            self.lock_observed.store(
                LocalLock::acquire(&self.state_dir, LockMode::Exclusive).is_err(),
                Ordering::SeqCst,
            );
            fs::create_dir(destination.join("etc"))?;
            fs::write(destination.join("etc/hosts"), "data")?;
            Ok(())
        }

        async fn mount(&self, _snapshot: &str, _target: &Path) -> Result<()> {
            bail!("not used")
        }

        async fn umount(&self, _target: &Path) -> Result<()> {
            bail!("not used")
        }

        async fn diff(&self, _a: &str, _b: &str, _path: Option<&str>) -> Result<DiffStream> {
            Ok(Box::pin(stream::empty::<Result<DiffEntry>>()))
        }

        async fn prune(
            &self,
            _archive_prefix: &str,
            _keep: (u32, u32, u32),
            _dry_run: bool,
        ) -> Result<()> {
            bail!("not used")
        }

        async fn compact(&self) -> Result<()> {
            bail!("not used")
        }

        async fn check(&self, _verify_data: bool) -> Result<()> {
            bail!("not used")
        }

        async fn key_export(&self, _destination: &Path) -> Result<()> {
            bail!("not used")
        }
    }

    #[tokio::test]
    async fn restore_holds_lock_and_revalidates_archive_id_before_publish() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let lock_observed = Arc::new(AtomicBool::new(false));
        let backend = RestoreBackend {
            state_dir: config.backup.state_dir.clone(),
            snapshot_calls: AtomicUsize::new(0),
            lock_observed: Arc::clone(&lock_observed),
            change_identity_at: Some(2),
        };
        let target = temp.path().join("published");

        let error = restore(
            &backend,
            &config,
            "test-archive",
            &["etc/hosts".into()],
            &target,
        )
        .await
        .unwrap_err();

        assert!(format!("{error:#}").contains("snapshot identity changed"));
        assert!(lock_observed.load(Ordering::SeqCst));
        assert!(!target.exists());
    }

    #[tokio::test]
    async fn restore_revalidates_archive_id_before_extraction() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let lock_observed = Arc::new(AtomicBool::new(false));
        let backend = RestoreBackend {
            state_dir: config.backup.state_dir.clone(),
            snapshot_calls: AtomicUsize::new(0),
            lock_observed: Arc::clone(&lock_observed),
            change_identity_at: Some(1),
        };
        let target = temp.path().join("published");

        let error = restore(
            &backend,
            &config,
            "test-archive",
            &["etc/hosts".into()],
            &target,
        )
        .await
        .unwrap_err();

        assert!(format!("{error:#}").contains("snapshot identity changed"));
        assert!(!lock_observed.load(Ordering::SeqCst));
        assert!(!target.exists());
    }
}
