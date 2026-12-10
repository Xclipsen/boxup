//! Bounded, live-validated reads of small archived regular files.
//!
//! Item resolution (for example the archived Omarchy `shell.json`) and file
//! previews need the content of a few small files without publishing them.
//! The SQLite index is never consulted: the snapshot, its immutable ID and
//! every selected entry come from the live repository. Selections pass the
//! normal restore path checks, only regular files within the byte limit are
//! extracted, extraction happens in a private temporary directory below the
//! configured staging root, the extracted tree is verified against the live
//! manifest, and the temporary directory is always removed.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use futures::TryStreamExt;
use nix::sys::stat::Mode;
use tempfile::{Builder, TempDir};

use super::fsops::create_directory_all_no_follow;
use super::verify::verify_extracted_manifest;
use super::{
    RestorePlan, add_synthetic_ancestors, archive_path_matches, ensure_staging_capacity,
    normalize_paths, revalidate_snapshot, validate_archive_id, validate_archive_path,
};
use crate::backend::Backend;
use crate::config::Config;
use crate::domain::{ArchiveItem, FileType, Snapshot};
use crate::jobs::{LocalLock, LockMode};

/// Upper bound for any single archived read, independent of the caller.
pub const MAX_ARCHIVED_READ_BYTES: u64 = 16 * 1024 * 1024;
/// Upper bound for the number of files read in one extraction.
pub const MAX_ARCHIVED_READ_PATHS: usize = 32;

/// Why an existing archived entry was not read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ArchivedReadRefusal {
    #[error("archived entry is not a regular file: {path}")]
    NotRegularFile { path: String, kind: FileType },
    #[error("archived file exceeds the read limit of {limit} bytes: {path}")]
    TooLarge { path: String, size: u64, limit: u64 },
}

/// Outcome for one requested path of [`read_archived_files`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchivedFile {
    /// The live snapshot has no entry at this path.
    Absent,
    /// The entry exists but is not a regular file within the limit.
    Refused(ArchivedReadRefusal),
    /// Verified content of the archived regular file.
    Content(Vec<u8>),
}

/// Read one small archived regular file.
///
/// Returns `Ok(None)` when the live snapshot has no entry at `path`. An entry
/// that is not a regular file or exceeds `max_bytes` is refused with an error
/// that can be downcast to [`ArchivedReadRefusal`]; nothing is extracted then.
pub async fn read_archived_file<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    snapshot: &str,
    path: &str,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>> {
    let mut files =
        read_archived_files(backend, config, snapshot, &[path.to_owned()], max_bytes).await?;
    match files.pop() {
        Some(ArchivedFile::Content(content)) => Ok(Some(content)),
        Some(ArchivedFile::Absent) => Ok(None),
        Some(ArchivedFile::Refused(refusal)) => Err(refusal.into()),
        None => anyhow::bail!("archived read returned no result"),
    }
}

/// Read several small archived regular files with one live listing and one
/// extraction. The result has one entry per requested path, in order.
pub async fn read_archived_files<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    snapshot: &str,
    paths: &[String],
    max_bytes: u64,
) -> Result<Vec<ArchivedFile>> {
    Ok(
        read_archived(backend, config, snapshot, paths, max_bytes, None)
            .await?
            .files,
    )
}

/// One archived file for display, with the live snapshot it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedPreview {
    pub snapshot: String,
    pub snapshot_id: String,
    /// Normalized archive path.
    pub path: String,
    /// Archived size, when the entry exists.
    pub size: Option<u64>,
    pub file: ArchivedFile,
}

/// Read one archived file for a preview. With `required_uid`, an entry owned
/// by another user is refused with [`super::ForeignOwner`] before extraction.
pub async fn preview_archived_file<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    snapshot: &str,
    path: &str,
    max_bytes: u64,
    required_uid: Option<u32>,
) -> Result<ArchivedPreview> {
    let mut read = read_archived(
        backend,
        config,
        snapshot,
        &[path.to_owned()],
        max_bytes,
        required_uid,
    )
    .await?;
    let path = read
        .requested
        .pop()
        .context("archived read lost the requested path")?;
    let file = read
        .files
        .pop()
        .context("archived read returned no result")?;
    Ok(ArchivedPreview {
        size: read.listed.get(&path).map(|item| item.size),
        snapshot: read.snapshot.name,
        snapshot_id: read.snapshot.id,
        path,
        file,
    })
}

struct ArchivedRead {
    snapshot: Snapshot,
    requested: Vec<String>,
    listed: BTreeMap<String, ArchiveItem>,
    files: Vec<ArchivedFile>,
}

async fn read_archived<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    snapshot: &str,
    paths: &[String],
    max_bytes: u64,
    required_uid: Option<u32>,
) -> Result<ArchivedRead> {
    ensure!(
        (1..=MAX_ARCHIVED_READ_BYTES).contains(&max_bytes),
        "archived read limit must be between 1 and {MAX_ARCHIVED_READ_BYTES} bytes"
    );
    ensure!(!paths.is_empty(), "at least one archived path is required");
    ensure!(
        paths.len() <= MAX_ARCHIVED_READ_PATHS,
        "too many archived paths in one read"
    );
    let requested = paths
        .iter()
        .map(|path| {
            normalize_paths(config, std::slice::from_ref(path))?
                .pop()
                .context("archived path normalization returned nothing")
        })
        .collect::<Result<Vec<_>>>()?;
    let mut unique = requested.clone();
    unique.sort();
    unique.dedup();

    create_directory_all_no_follow(&config.backup.state_dir, Mode::from_bits_truncate(0o700))?;
    let _lock = LocalLock::acquire(&config.backup.state_dir, LockMode::Shared)?;
    let snapshot = live_snapshot(backend, snapshot).await?;
    let listed = list_selected(backend, &snapshot.name, &unique).await?;

    if let Some(uid) = required_uid {
        for path in &unique {
            if let Some(item) = listed.get(path) {
                ensure!(
                    item.uid == Some(uid),
                    super::ForeignOwner(format!("/{path}"))
                );
            }
        }
    }

    let mut outcomes = BTreeMap::new();
    let mut readable = Vec::new();
    for path in &unique {
        let outcome = match listed.get(path) {
            None => ArchivedFile::Absent,
            Some(item) if item.kind != FileType::File => {
                ArchivedFile::Refused(ArchivedReadRefusal::NotRegularFile {
                    path: path.clone(),
                    kind: item.kind,
                })
            }
            Some(item) if item.size > max_bytes => {
                ArchivedFile::Refused(ArchivedReadRefusal::TooLarge {
                    path: path.clone(),
                    size: item.size,
                    limit: max_bytes,
                })
            }
            Some(_) => {
                readable.push(path.clone());
                continue;
            }
        };
        outcomes.insert(path.clone(), outcome);
    }

    if !readable.is_empty() {
        let plan = read_plan(config, &snapshot, &readable, &listed)?;
        create_directory_all_no_follow(
            &config.restore.staging_dir,
            Mode::from_bits_truncate(0o700),
        )
        .with_context(|| {
            format!(
                "failed to create restore staging {}",
                config.restore.staging_dir.display()
            )
        })?;
        ensure_staging_capacity(&config.restore.staging_dir, plan.bytes)?;
        let scratch = Builder::new()
            .prefix("read-")
            .tempdir_in(&config.restore.staging_dir)?;
        let result = extract_and_read(backend, config, &plan, scratch.path(), max_bytes).await;
        let cleanup = remove_scratch(scratch);
        let contents = result?;
        cleanup?;
        for (path, content) in contents {
            outcomes.insert(path, ArchivedFile::Content(content));
        }
    }

    let files = requested
        .iter()
        .map(|path| {
            outcomes
                .get(path)
                .cloned()
                .context("archived read lost a requested path")
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(ArchivedRead {
        snapshot,
        requested,
        listed,
        files,
    })
}

/// Resolve `name` to exactly one live snapshot with a valid immutable ID.
pub(crate) async fn live_snapshot<B: Backend + ?Sized>(
    backend: &B,
    name: &str,
) -> Result<Snapshot> {
    let mut matching = backend
        .list_snapshots()
        .await?
        .into_iter()
        .filter(|candidate| candidate.name == name);
    let snapshot = matching
        .next()
        .context("snapshot does not exist in the live repository")?;
    ensure!(
        matching.next().is_none(),
        "live repository returned a duplicate snapshot name"
    );
    validate_archive_id(&snapshot.id)?;
    Ok(snapshot)
}

/// List `paths` live and keep only the exact entries and their ancestors.
/// Descendants of a selected directory are streamed but not retained.
pub(crate) async fn list_selected<B: Backend + ?Sized>(
    backend: &B,
    snapshot: &str,
    paths: &[String],
) -> Result<BTreeMap<String, ArchiveItem>> {
    let mut stream = backend.list_files_selected(snapshot, paths).await?;
    let mut entries = BTreeMap::new();
    while let Some(item) = stream.try_next().await? {
        validate_archive_path(&item.path)
            .with_context(|| format!("live archive contains an unsafe path: {:?}", item.path))?;
        // Keep the selected entry itself and every ancestor of a selection.
        if paths
            .iter()
            .any(|path| archive_path_matches(path, &item.path))
        {
            let path = item.path.clone();
            ensure!(
                entries.insert(path, item).is_none(),
                "live archive contains a duplicate path"
            );
        }
    }
    Ok(entries)
}

/// Build the validated manifest for the readable files and their ancestors.
fn read_plan(
    config: &Config,
    snapshot: &Snapshot,
    readable: &[String],
    listed: &BTreeMap<String, ArchiveItem>,
) -> Result<RestorePlan> {
    let mut manifest = BTreeMap::new();
    for path in readable {
        let item = listed
            .get(path)
            .context("readable archived file vanished from the listing")?;
        manifest.insert(path.clone(), item.clone());
        let mut ancestor = Path::new(path).parent();
        while let Some(parent) = ancestor.filter(|parent| !parent.as_os_str().is_empty()) {
            let parent_path = parent.to_str().context("archived path is not UTF-8")?;
            if let Some(item) = listed.get(parent_path) {
                ensure!(
                    item.kind == FileType::Directory,
                    "archived path has a non-directory ancestor: {parent_path}"
                );
                manifest.insert(parent_path.to_owned(), item.clone());
            }
            ancestor = parent.parent();
        }
    }
    let mut files = manifest.len() as u64;
    add_synthetic_ancestors(
        readable,
        &mut manifest,
        &mut files,
        config.restore.max_files,
    )?;
    let bytes = readable
        .iter()
        .filter_map(|path| manifest.get(path))
        .map(|item| item.size)
        .try_fold(0_u64, u64::checked_add)
        .context("archived read byte count overflow")?;
    ensure!(
        files <= config.restore.max_files,
        "archived read exceeds max_files"
    );
    ensure!(
        bytes <= config.restore.max_bytes,
        "archived read exceeds max_bytes"
    );
    Ok(RestorePlan {
        snapshot: snapshot.name.clone(),
        snapshot_id: snapshot.id.clone(),
        paths: readable.to_vec(),
        files,
        bytes,
        manifest,
    })
}

async fn extract_and_read<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    plan: &RestorePlan,
    scratch: &Path,
    max_bytes: u64,
) -> Result<Vec<(String, Vec<u8>)>> {
    revalidate_snapshot(backend, plan).await?;
    backend
        .extract(&plan.snapshot, &plan.paths, scratch)
        .await?;
    verify_extracted_manifest(scratch, plan, config)?;
    revalidate_snapshot(backend, plan).await?;
    make_tree_accessible(scratch);
    let mut contents = Vec::with_capacity(plan.paths.len());
    for path in &plan.paths {
        let expected = plan
            .manifest
            .get(path)
            .context("archived file is missing from the validated manifest")?;
        let content = read_extracted(&scratch.join(path), expected.size, max_bytes)
            .with_context(|| format!("failed to read extracted archived file {path}"))?;
        contents.push((path.clone(), content));
    }
    Ok(contents)
}

/// Read a verified regular file from private scratch space without following
/// a final symlink and without reading more than `max_bytes`.
fn read_extracted(path: &Path, expected: u64, max_bytes: u64) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.file_type().is_file(),
        "extracted entry is not a regular file"
    );
    if metadata.permissions().mode() & 0o400 == 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let opened = file.metadata()?;
    ensure!(
        opened.file_type().is_file() && opened.len() == expected,
        "extracted file differs from the validated manifest"
    );
    let mut content = Vec::with_capacity(usize::try_from(expected.min(max_bytes)).unwrap_or(0));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut content)?;
    ensure!(
        content.len() as u64 == expected && expected <= max_bytes,
        "extracted file size differs from the validated manifest"
    );
    Ok(content)
}

/// Borg restores archived directory modes. Make the private scratch tree
/// traversable and removable for an unprivileged caller. Symlinks are never
/// followed: only entries whose own metadata is a directory are changed.
fn make_tree_accessible(root: &Path) {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let _ = fs::set_permissions(&directory, fs::Permissions::from_mode(0o700));
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir()) {
                pending.push(path);
            }
        }
    }
}

fn remove_scratch(scratch: TempDir) -> Result<()> {
    make_tree_accessible(scratch.path());
    scratch
        .close()
        .context("failed to remove temporary archived-read staging")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::restore::test_support::{FakeArchive, FakeEntry, config, extractions};

    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        config: Config,
    }

    fn fixture() -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let mut config = config(&root);
        config.restore.max_files = 1000;
        config.restore.max_bytes = 1_000_000;
        Fixture {
            _temp: temp,
            root,
            config,
        }
    }

    fn archive_path(path: &Path) -> String {
        path.strip_prefix("/").unwrap().to_str().unwrap().to_owned()
    }

    fn staging_is_empty(config: &Config) -> bool {
        !config.restore.staging_dir.exists()
            || fs::read_dir(&config.restore.staging_dir)
                .unwrap()
                .next()
                .is_none()
    }

    #[tokio::test]
    async fn reads_a_small_regular_file_and_removes_its_staging() {
        let fixture = fixture();
        let file = fixture.root.join("home/alice/.config/app/settings.json");
        let mut archive = FakeArchive::new();
        archive.add(&file, FakeEntry::File(b"{\"a\":1}".to_vec()));

        let content = read_archived_file(
            &archive,
            &fixture.config,
            "test-archive",
            &archive_path(&file),
            1024,
        )
        .await
        .unwrap();

        assert_eq!(content.as_deref(), Some(&b"{\"a\":1}"[..]));
        assert_eq!(extractions(&archive), 1);
        assert!(staging_is_empty(&fixture.config));
        assert!(!file.exists());
    }

    #[tokio::test]
    async fn absent_file_is_none_without_extraction() {
        let fixture = fixture();
        let mut archive = FakeArchive::new();
        archive.add(
            &fixture.root.join("home/alice/other"),
            FakeEntry::File(b"x".to_vec()),
        );

        let content = read_archived_file(
            &archive,
            &fixture.config,
            "test-archive",
            &archive_path(&fixture.root.join("home/alice/missing.json")),
            1024,
        )
        .await
        .unwrap();

        assert!(content.is_none());
        assert_eq!(extractions(&archive), 0);
    }

    #[tokio::test]
    async fn oversized_file_and_directory_are_refused_without_extraction() {
        let fixture = fixture();
        let file = fixture.root.join("home/alice/large.json");
        let directory = fixture.root.join("home/alice/folder");
        let mut archive = FakeArchive::new();
        archive.add(&file, FakeEntry::File(vec![b'x'; 100]));
        archive.add(&directory.join("inner"), FakeEntry::File(b"x".to_vec()));

        let error = read_archived_file(
            &archive,
            &fixture.config,
            "test-archive",
            &archive_path(&file),
            10,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ArchivedReadRefusal>(),
            Some(ArchivedReadRefusal::TooLarge {
                size: 100,
                limit: 10,
                ..
            })
        ));

        let error = read_archived_file(
            &archive,
            &fixture.config,
            "test-archive",
            &archive_path(&directory),
            1024,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ArchivedReadRefusal>(),
            Some(ArchivedReadRefusal::NotRegularFile {
                kind: FileType::Directory,
                ..
            })
        ));
        assert_eq!(extractions(&archive), 0);
    }

    #[tokio::test]
    async fn symlink_is_refused() {
        let fixture = fixture();
        let link = fixture.root.join("home/alice/link.json");
        let mut archive = FakeArchive::new();
        archive.add(&link, FakeEntry::Symlink("/etc/shadow".into()));

        let error = read_archived_file(
            &archive,
            &fixture.config,
            "test-archive",
            &archive_path(&link),
            1024,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ArchivedReadRefusal>(),
            Some(ArchivedReadRefusal::NotRegularFile {
                kind: FileType::Symlink,
                ..
            })
        ));
        assert_eq!(extractions(&archive), 0);
    }

    #[tokio::test]
    async fn reads_several_files_in_one_extraction_and_keeps_request_order() {
        let fixture = fixture();
        let first = fixture.root.join("home/alice/a.json");
        let second = fixture.root.join("home/alice/.config/b.json");
        let mut archive = FakeArchive::new();
        archive.add(&first, FakeEntry::File(b"first".to_vec()));
        archive.add(&second, FakeEntry::File(b"second".to_vec()));

        let files = read_archived_files(
            &archive,
            &fixture.config,
            "test-archive",
            &[
                archive_path(&second),
                archive_path(&fixture.root.join("home/alice/none")),
                archive_path(&first),
                archive_path(&second),
            ],
            1024,
        )
        .await
        .unwrap();

        assert_eq!(
            files,
            [
                ArchivedFile::Content(b"second".to_vec()),
                ArchivedFile::Absent,
                ArchivedFile::Content(b"first".to_vec()),
                ArchivedFile::Content(b"second".to_vec()),
            ]
        );
        assert_eq!(extractions(&archive), 1);
        assert!(staging_is_empty(&fixture.config));
    }

    #[tokio::test]
    async fn corrupt_extraction_is_rejected_and_staging_is_removed() {
        let fixture = fixture();
        let file = fixture.root.join("home/alice/a.json");
        let mut archive = FakeArchive::new();
        archive.add(&file, FakeEntry::File(b"data".to_vec()));
        archive.corrupt_extraction = true;

        assert!(
            read_archived_file(
                &archive,
                &fixture.config,
                "test-archive",
                &archive_path(&file),
                1024,
            )
            .await
            .is_err()
        );
        assert!(staging_is_empty(&fixture.config));
    }

    #[tokio::test]
    async fn protected_and_unnormalized_paths_are_refused_before_listing() {
        let fixture = fixture();
        let archive = FakeArchive::new();
        let protected = archive_path(&fixture.config.backup.state_dir.join("last-success.json"));
        for path in [protected.as_str(), "home/../etc/shadow", "", "home//x"] {
            assert!(
                read_archived_file(&archive, &fixture.config, "test-archive", path, 1024)
                    .await
                    .is_err()
            );
        }
        assert!(
            read_archived_file(&archive, &fixture.config, "test-archive", "etc/hosts", 0)
                .await
                .is_err()
        );
        assert_eq!(extractions(&archive), 0);
    }

    #[tokio::test]
    async fn unknown_snapshot_is_refused() {
        let fixture = fixture();
        let file = fixture.root.join("home/alice/a.json");
        let mut archive = FakeArchive::new();
        archive.add(&file, FakeEntry::File(b"data".to_vec()));
        assert!(
            read_archived_file(
                &archive,
                &fixture.config,
                "other-archive",
                &archive_path(&file),
                1024,
            )
            .await
            .is_err()
        );
    }
}
