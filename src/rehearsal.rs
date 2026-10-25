//! Restore rehearsal: restore a deterministic sample of regular files from the
//! newest live archive of this profile into a private workspace and compare
//! them with the live source files. Live data is only read, never written.
//!
//! The SQLite index is never consulted for a decision. The snapshot, its
//! manifest and every restored path come from live Borg through the normal
//! live-validated copy restore, including its protected-path, limit and
//! special-file checks.

use std::cmp::Ordering;
use std::collections::{BTreeSet, BinaryHeap};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, ensure};
use futures::TryStreamExt;
use nix::errno::Errno;
use nix::fcntl::{OFlag, openat};
use nix::sys::stat::{Mode, fchmod};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use crate::backend::Backend;
use crate::config::{Config, validate_id};
use crate::domain::{ArchiveItem, FileType, Snapshot};
use crate::index::Index;
use crate::jobs::{JobEvent, LocalLock, LockMode, send_notifications, user_error_message};
use crate::restore::{create_directory_all_no_follow, normalize_paths, open_directory_no_follow};

pub const DEFAULT_SAMPLE: usize = 20;
pub const DEFAULT_MAX_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_SAMPLE: usize = 1000;
const MAX_REHEARSAL_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const REHEARSAL_TIMEOUT: Duration = Duration::from_secs(12 * 60 * 60);
const STALE_WORKSPACE_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const RETAINED_CANDIDATES_PER_FILE: usize = 8;
const COMPARE_CHUNK_BYTES: usize = 64 * 1024;
const WORKSPACE_RANDOM_LENGTH: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RehearsalOptions {
    /// Maximum number of regular files to restore.
    pub sample: usize,
    /// Maximum total size of the restored sample.
    pub max_bytes: u64,
    /// Wait this long for an active Boxup operation instead of failing at once.
    pub lock_wait: Option<Duration>,
}

impl Default for RehearsalOptions {
    fn default() -> Self {
        Self {
            sample: DEFAULT_SAMPLE,
            max_bytes: DEFAULT_MAX_BYTES,
            lock_wait: None,
        }
    }
}

impl RehearsalOptions {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_SAMPLE).contains(&self.sample),
            "rehearsal sample must be between 1 and {MAX_SAMPLE} files"
        );
        ensure!(
            (1..=MAX_REHEARSAL_BYTES).contains(&self.max_bytes),
            "rehearsal max_bytes must be between 1 byte and 64 GiB"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RehearsalMismatch {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RehearsalReport {
    pub snapshot: String,
    pub snapshot_id: String,
    pub sampled: u64,
    pub compared: u64,
    pub changed_since_backup: u64,
    pub mismatches: Vec<RehearsalMismatch>,
    pub bytes: u64,
    pub duration_seconds: u64,
}

impl RehearsalReport {
    pub fn succeeded(&self) -> bool {
        self.mismatches.is_empty()
    }

    /// Path-free summary stored in the job history and sent to notifications.
    pub fn summary(&self) -> String {
        let mismatches = self.mismatches.len();
        format!(
            "{} files, {} compared, {mismatches} {}",
            self.sampled,
            self.compared,
            if mismatches == 1 {
                "mismatch"
            } else {
                "mismatches"
            }
        )
    }

    pub fn render_text(&self) -> String {
        let mut text = format!(
            "Rehearsed archive: {}\nArchive ID: {}\nRestored: {} files ({} bytes) in {}s\nCompared with live files: {}\nChanged since backup: {}\nMismatches: {}\n",
            self.snapshot,
            self.snapshot_id,
            self.sampled,
            self.bytes,
            self.duration_seconds,
            self.compared,
            self.changed_since_backup,
            self.mismatches.len()
        );
        for mismatch in &self.mismatches {
            text.push_str(&format!("  {}: {}\n", mismatch.path, mismatch.reason));
        }
        text.push_str(if self.succeeded() {
            "Result: passed"
        } else {
            "Result: FAILED"
        });
        text
    }
}

/// Restore and verify a sample of the newest live archive of this profile.
/// The outcome is recorded as a `rehearsal` job. A report with mismatches is
/// returned as `Ok`; callers must check [`RehearsalReport::succeeded`].
pub async fn rehearse<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    index: &Index,
    options: &RehearsalOptions,
) -> Result<RehearsalReport> {
    options.validate()?;
    config.validate()?;
    create_directory_all_no_follow(&config.backup.state_dir, Mode::from_bits_truncate(0o700))?;
    let _lock = match options.lock_wait {
        Some(timeout) => {
            LocalLock::acquire_when_available(&config.backup.state_dir, LockMode::Shared, timeout)
                .await?
        }
        None => LocalLock::acquire(&config.backup.state_dir, LockMode::Shared)?,
    };
    let job = index.start_job("rehearsal")?;
    let result = tokio::time::timeout(REHEARSAL_TIMEOUT, rehearse_locked(backend, config, options))
        .await
        .unwrap_or_else(|_| {
            Err(anyhow!(
                "restore rehearsal timed out after {REHEARSAL_TIMEOUT:?}"
            ))
        });
    let (success, message) = match &result {
        Ok(report) => {
            if let Err(error) =
                index.set_job_archive(job, &report.snapshot, &report.snapshot_id, false)
            {
                tracing::warn!("failed to record the rehearsed archive: {error:#}");
            }
            (report.succeeded(), report.summary())
        }
        Err(error) => (false, user_error_message("rehearsal", error)),
    };
    index.finish_job(job, success, Some(&message))?;
    send_notifications(
        config,
        &JobEvent {
            kind: "rehearsal",
            success,
            message: Some(&message),
            archive: result.as_ref().ok().map(|report| report.snapshot.as_str()),
        },
    )
    .await;
    result
}

async fn rehearse_locked<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    options: &RehearsalOptions,
) -> Result<RehearsalReport> {
    let started = Instant::now();
    let snapshot =
        newest_profile_snapshot(backend.list_snapshots().await?, &config.archive_prefix())?;
    let mut selector = SampleSelector::new(config, &snapshot.id, options);
    let mut stream = backend.list_files(&snapshot.name, None).await?;
    while let Some(item) = stream.try_next().await? {
        selector.offer(item);
    }
    drop(stream);
    let sample = selector.finish();
    ensure!(
        !sample.is_empty(),
        "the newest archive has no eligible regular files to rehearse"
    );

    let workspace = Workspace::create(config)?;
    let outcome = restore_and_compare(backend, config, &snapshot, &sample, &workspace).await;
    let removal = workspace.remove();
    let outcome = match (outcome, removal) {
        (Ok(outcome), Ok(())) => outcome,
        (Ok(_), Err(error)) => return Err(error),
        (Err(error), removal) => {
            if let Err(removal) = removal {
                tracing::warn!("{removal:#}");
            }
            return Err(error);
        }
    };
    Ok(RehearsalReport {
        snapshot: snapshot.name,
        snapshot_id: snapshot.id,
        sampled: sample.len() as u64,
        compared: outcome.compared,
        changed_since_backup: outcome.changed_since_backup,
        mismatches: outcome.mismatches,
        bytes: outcome.bytes,
        duration_seconds: started.elapsed().as_secs(),
    })
}

struct ComparisonOutcome {
    compared: u64,
    changed_since_backup: u64,
    mismatches: Vec<RehearsalMismatch>,
    bytes: u64,
}

async fn restore_and_compare<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    snapshot: &Snapshot,
    sample: &[ArchiveItem],
    workspace: &Workspace,
) -> Result<ComparisonOutcome> {
    let paths: Vec<String> = sample.iter().map(|item| item.path.clone()).collect();
    let target = workspace.target();
    let plan = crate::restore::restore(backend, config, &snapshot.name, &paths, &target).await?;
    ensure!(
        plan.snapshot == snapshot.name && plan.snapshot_id == snapshot.id,
        "snapshot identity changed during the rehearsal"
    );
    // Compare against the manifest that the restore itself validated live.
    let expected = paths
        .iter()
        .map(|path| {
            plan.manifest
                .get(path)
                .cloned()
                .with_context(|| format!("restored manifest lacks sampled path {path}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let comparisons = tokio::task::spawn_blocking(move || {
        expected
            .into_iter()
            .map(|item| {
                let comparison = compare_restored_file(&target, &item);
                (item.path, comparison)
            })
            .collect::<Vec<_>>()
    })
    .await
    .context("rehearsal comparison task failed")?;
    let mut outcome = ComparisonOutcome {
        compared: 0,
        changed_since_backup: 0,
        mismatches: Vec::new(),
        bytes: plan.bytes,
    };
    for (path, comparison) in comparisons {
        match comparison {
            Comparison::Identical => outcome.compared += 1,
            Comparison::ChangedSinceBackup => outcome.changed_since_backup += 1,
            Comparison::Mismatch(reason) => {
                outcome.compared += 1;
                outcome.mismatches.push(RehearsalMismatch {
                    path,
                    reason: reason.into(),
                });
            }
        }
    }
    Ok(outcome)
}

fn newest_profile_snapshot(snapshots: Vec<Snapshot>, prefix: &str) -> Result<Snapshot> {
    snapshots
        .into_iter()
        .filter(|snapshot| {
            snapshot.name.starts_with(prefix) && validate_id("snapshot", &snapshot.name).is_ok()
        })
        .max_by(|left, right| {
            left.start
                .cmp(&right.start)
                .then_with(|| left.name.cmp(&right.name))
        })
        .context("live repository has no archive matching this profile")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    score: u64,
    item: ArchiveItem,
}

impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .cmp(&other.score)
            .then_with(|| self.item.path.cmp(&other.item.path))
    }
}

impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Streaming sample selection with bounded memory. Every eligible regular file
/// gets a score derived from the archive ID and its path, so a sample is
/// reproducible for one archive and differs between archives. The lowest
/// scores win, subject to the byte cap and the restore entry limit.
struct SampleSelector<'a> {
    config: &'a Config,
    seed: String,
    sample: usize,
    byte_cap: u64,
    retain: usize,
    internal_roots: Vec<String>,
    internal_prefixes: Vec<String>,
    candidates: BinaryHeap<Candidate>,
}

impl<'a> SampleSelector<'a> {
    fn new(config: &'a Config, seed: &str, options: &RehearsalOptions) -> Self {
        let relative = |path: &Path| {
            path.strip_prefix("/")
                .ok()
                .and_then(Path::to_str)
                .map(str::to_owned)
        };
        let mut internal_roots: Vec<String> = [
            config.backup.state_dir.as_path(),
            config.backup.cache_dir.as_path(),
            config.restore.staging_dir.as_path(),
            Path::new("/var/lib/boxup-recovery"),
            Path::new("/var/lib/boxup-restore"),
            Path::new("/var/lib/boxup-index"),
        ]
        .into_iter()
        .filter_map(relative)
        .collect();
        internal_roots.retain(|root| !root.is_empty());
        // String prefixes also cover SQLite sidecars and rehearsal workspaces.
        let internal_prefixes = [
            relative(&config.index.path),
            relative(&config.restore.staging_dir).map(|path| format!("{path}-rehearsal-")),
        ]
        .into_iter()
        .flatten()
        .collect();
        Self {
            config,
            seed: seed.to_owned(),
            sample: options.sample,
            byte_cap: options.max_bytes.min(config.restore.max_bytes),
            retain: options
                .sample
                .saturating_mul(RETAINED_CANDIDATES_PER_FILE)
                .max(64),
            internal_roots,
            internal_prefixes,
            candidates: BinaryHeap::new(),
        }
    }

    fn eligible(&self, item: &ArchiveItem) -> bool {
        item.kind == FileType::File
            && item.size > 0
            && item.size <= self.byte_cap
            && !has_special_mode_bits(item.mode.as_deref())
            && !self
                .internal_roots
                .iter()
                .any(|root| archive_path_within(&item.path, root))
            && !self
                .internal_prefixes
                .iter()
                .any(|prefix| item.path.starts_with(prefix.as_str()))
            && !item.path.split('/').any(|component| {
                component == ".boxup-restore" || component.starts_with(".boxup-index-compact-")
            })
    }

    fn offer(&mut self, item: ArchiveItem) {
        if !self.eligible(&item) {
            return;
        }
        let candidate = Candidate {
            score: sample_score(&self.seed, &item.path),
            item,
        };
        if self.candidates.len() >= self.retain
            && self
                .candidates
                .peek()
                .is_some_and(|worst| candidate >= *worst)
        {
            return;
        }
        // Skip anything a manual restore would refuse, e.g. protected paths.
        match normalize_paths(self.config, std::slice::from_ref(&candidate.item.path)) {
            Ok(paths) if paths == [candidate.item.path.as_str()] => {}
            _ => return,
        }
        self.candidates.push(candidate);
        if self.candidates.len() > self.retain {
            self.candidates.pop();
        }
    }

    fn finish(self) -> Vec<ArchiveItem> {
        let max_entries = usize::try_from(self.config.restore.max_files).unwrap_or(usize::MAX);
        let mut entries = BTreeSet::new();
        let mut bytes = 0_u64;
        let mut selected = Vec::new();
        for candidate in self.candidates.into_sorted_vec() {
            if selected.len() >= self.sample {
                break;
            }
            let Some(total) = bytes
                .checked_add(candidate.item.size)
                .filter(|total| *total <= self.byte_cap)
            else {
                continue;
            };
            let path = candidate.item.path.as_str();
            let new_entries = archive_ancestors(path)
                .chain(std::iter::once(path))
                .filter(|entry| !entries.contains(*entry))
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if entries.len().saturating_add(new_entries.len()) > max_entries {
                continue;
            }
            entries.extend(new_entries);
            bytes = total;
            selected.push(candidate.item);
        }
        selected
    }
}

fn archive_path_within(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|remainder| remainder.starts_with('/'))
}

fn archive_ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .map(move |(position, _)| &path[..position])
}

/// Set-user-ID and set-group-ID files are never sampled: the service sandbox
/// refuses to recreate them and they gain nothing from a rehearsal.
fn has_special_mode_bits(mode: Option<&str>) -> bool {
    mode.is_some_and(|mode| {
        let bytes = mode.as_bytes();
        [3, 6]
            .into_iter()
            .any(|position| matches!(bytes.get(position), Some(b's' | b'S')))
    })
}

/// FNV-1a over seed and path, finished with the SplitMix64 mixer.
fn sample_score(seed: &str, path: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in seed.bytes().chain([0xff]).chain(path.bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^= hash >> 30;
    hash = hash.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash ^= hash >> 27;
    hash = hash.wrapping_mul(0x94d0_49bb_1331_11eb);
    hash ^ (hash >> 31)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Comparison {
    /// Live file unchanged by size and mtime, and its content is identical.
    Identical,
    /// The live file was modified, removed or cannot be compared safely.
    ChangedSinceBackup,
    /// The restored data is wrong; this fails the rehearsal.
    Mismatch(&'static str),
}

/// Compare one restored file with the live file at its original path. Neither
/// side is opened through a symlink.
fn compare_restored_file(restored_root: &Path, expected: &ArchiveItem) -> Comparison {
    let Ok(mut restored) = open_no_follow(&restored_root.join(&expected.path), false) else {
        return Comparison::Mismatch("restored file is missing or unsafe to open");
    };
    let Ok(restored_metadata) = restored.metadata() else {
        return Comparison::Mismatch("restored file metadata is unavailable");
    };
    if !restored_metadata.is_file() {
        return Comparison::Mismatch("restored entry is not a regular file");
    }
    if restored_metadata.len() != expected.size {
        return Comparison::Mismatch("restored size differs from the live archive manifest");
    }
    let Some(archived_mtime) = expected.mtime else {
        return Comparison::ChangedSinceBackup;
    };
    let Ok(mut live) = open_no_follow(&Path::new("/").join(&expected.path), true) else {
        return Comparison::ChangedSinceBackup;
    };
    let unchanged = |metadata: &fs::Metadata| {
        metadata.is_file()
            && metadata.len() == expected.size
            && mtime_matches(metadata, archived_mtime)
    };
    if !live.metadata().is_ok_and(|metadata| unchanged(&metadata)) {
        return Comparison::ChangedSinceBackup;
    }
    let identical = match contents_identical(&mut restored, &mut live) {
        Ok(identical) => identical,
        Err(ReadSide::Restored) => {
            return Comparison::Mismatch("restored file could not be read");
        }
        Err(ReadSide::Live) => return Comparison::ChangedSinceBackup,
    };
    // A live write during the comparison is a change, not a restore failure.
    if !live.metadata().is_ok_and(|metadata| unchanged(&metadata)) {
        return Comparison::ChangedSinceBackup;
    }
    if identical {
        Comparison::Identical
    } else {
        Comparison::Mismatch("content differs although size and modification time are unchanged")
    }
}

enum ReadSide {
    Restored,
    Live,
}

/// Borg lists modification times in microseconds, converted through a
/// float, so allow a rounding difference of two microseconds. Whole seconds
/// would treat a same-size rewrite within one second as unchanged.
fn mtime_matches(metadata: &fs::Metadata, archived: chrono::DateTime<chrono::Utc>) -> bool {
    let live = i128::from(metadata.mtime()) * 1_000_000 + i128::from(metadata.mtime_nsec() / 1000);
    (live - i128::from(archived.timestamp_micros())).abs() <= 2
}

fn contents_identical(restored: &mut File, live: &mut File) -> Result<bool, ReadSide> {
    let mut left = vec![0_u8; COMPARE_CHUNK_BYTES];
    let mut right = vec![0_u8; COMPARE_CHUNK_BYTES];
    loop {
        let read_left = read_full(restored, &mut left).map_err(|_| ReadSide::Restored)?;
        let read_right = read_full(live, &mut right).map_err(|_| ReadSide::Live)?;
        if read_left != read_right || left[..read_left] != right[..read_right] {
            return Ok(false);
        }
        if read_left == 0 {
            return Ok(true);
        }
    }
}

fn read_full(file: &mut File, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

fn open_no_follow(path: &Path, prefer_noatime: bool) -> Result<File> {
    let parent = path.parent().context("path has no parent")?;
    let name = path.file_name().context("path has no file name")?;
    let directory = open_directory_no_follow(parent)?;
    let flags = OFlag::O_RDONLY
        | OFlag::O_NOFOLLOW
        | OFlag::O_NONBLOCK
        | OFlag::O_NOCTTY
        | OFlag::O_CLOEXEC;
    if prefer_noatime {
        // O_NOATIME needs file ownership or CAP_FOWNER; fall back without it.
        match openat(&directory, name, flags | OFlag::O_NOATIME, Mode::empty()) {
            Ok(file) => return Ok(File::from(file)),
            Err(Errno::EPERM) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(File::from(openat(&directory, name, flags, Mode::empty())?))
}

/// Private sibling of the restore staging directory, e.g.
/// `/var/lib/boxup-restore/HOST-rehearsal-XXXXXX`. A normal restore refuses
/// targets inside staging, and a sibling keeps staging and the target on one
/// filesystem. The directory is removed on every path, including drop.
struct Workspace {
    directory: Option<TempDir>,
}

impl Workspace {
    fn create(config: &Config) -> Result<Self> {
        let staging = &config.restore.staging_dir;
        create_directory_all_no_follow(staging, Mode::from_bits_truncate(0o700))?;
        let parent = staging.parent().context("restore staging has no parent")?;
        let prefix = workspace_prefix(staging)?;
        remove_stale_workspaces(parent, &prefix);
        // An explicit mode: tempfile otherwise applies the caller's umask.
        let directory = tempfile::Builder::new()
            .prefix(&prefix)
            .rand_bytes(WORKSPACE_RANDOM_LENGTH)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)
            .with_context(|| {
                format!(
                    "failed to create rehearsal workspace in {}",
                    parent.display()
                )
            })?;
        let metadata = fs::symlink_metadata(directory.path())?;
        ensure!(
            metadata.is_dir()
                && !metadata.file_type().is_symlink()
                && metadata.uid() == nix::unistd::Uid::effective().as_raw()
                && metadata.mode() & 0o077 == 0,
            "rehearsal workspace is not a private directory"
        );
        Ok(Self {
            directory: Some(directory),
        })
    }

    fn target(&self) -> PathBuf {
        self.directory
            .as_ref()
            .expect("workspace is present until removal")
            .path()
            .join("restored")
    }

    fn remove(mut self) -> Result<()> {
        let directory = self
            .directory
            .take()
            .expect("workspace is present until removal");
        let path = directory.path().to_path_buf();
        make_tree_removable(&path);
        directory
            .close()
            .with_context(|| format!("failed to remove rehearsal workspace {}", path.display()))
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        if let Some(directory) = self.directory.take() {
            make_tree_removable(directory.path());
            drop(directory);
        }
    }
}

fn workspace_prefix(staging: &Path) -> Result<String> {
    let name = staging
        .file_name()
        .and_then(|name| name.to_str())
        .context("restore staging name is not UTF-8")?;
    Ok(format!("{name}-rehearsal-"))
}

/// Archived directories may be read-only; make them writable for removal.
/// Directories are opened without following symlinks.
fn make_tree_removable(root: &Path) {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(handle) = open_directory_no_follow(&directory) else {
            continue;
        };
        let _ = fchmod(&handle, Mode::from_bits_truncate(0o700));
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry
                .file_type()
                .is_ok_and(|kind| kind.is_dir() && !kind.is_symlink())
            {
                pending.push(entry.path());
            }
        }
    }
}

/// Remove workspaces left by a crashed rehearsal. Concurrent rehearsals share
/// the lock, so only workspaces far older than any rehearsal are touched.
fn remove_stale_workspaces(parent: &Path, prefix: &str) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    let owner = nix::unistd::Uid::effective().as_raw();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|name| name.strip_prefix(prefix)) else {
            continue;
        };
        if suffix.len() != WORKSPACE_RANDOM_LENGTH
            || !suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
        {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        let stale = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= STALE_WORKSPACE_AGE);
        if !stale
            || !metadata.is_dir()
            || metadata.file_type().is_symlink()
            || metadata.uid() != owner
        {
            continue;
        }
        make_tree_removable(&path);
        match fs::remove_dir_all(&path) {
            Ok(()) => tracing::info!("removed stale rehearsal workspace {}", path.display()),
            Err(error) => tracing::warn!(
                "failed to remove stale rehearsal workspace {}: {error}",
                path.display()
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::os::unix::fs::symlink;
    use std::time::SystemTime;

    use async_trait::async_trait;
    use chrono::{DateTime, Utc};
    use futures::stream;

    use super::*;
    use crate::BorgBackend;
    use crate::backend::{DiffStream, FileStream};
    use crate::config::*;
    use crate::domain::{
        BackupResult, CreateRequest, DiffEntry, JobState, RepositoryIdentity, Snapshot,
    };

    const MTIME: i64 = 1_700_000_000;

    fn relative(path: &Path) -> String {
        path.strip_prefix("/").unwrap().to_str().unwrap().to_owned()
    }

    // A fractional part checks that comparisons keep sub-second precision.
    const FRACTION_NANOS: u32 = 750_000_000;

    fn timestamp(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(seconds, FRACTION_NANOS).unwrap()
    }

    fn system_time(seconds: i64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::new(u64::try_from(seconds).unwrap(), FRACTION_NANOS)
    }

    fn write_file(path: &Path, content: &[u8], mtime: i64) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(system_time(mtime))
            .unwrap();
    }

    fn test_config(root: &Path) -> Config {
        Config {
            source_path: None,
            version: 1,
            host: HostConfig { id: "test".into() },
            repository: RepositoryConfig {
                location: root.join("repo").display().to_string(),
                passphrase_file: root.join("secret"),
                ssh_key: root.join("key"),
                maintenance_ssh_key: None,
                known_hosts: root.join("known_hosts"),
                ssh_port: 22,
                borg_path: "/usr/bin/borg".into(),
                remote_path: "borg-1.4".into(),
                lock_wait_seconds: 1,
            },
            backup: BackupConfig {
                sources: vec![root.join("live")],
                excludes: vec![],
                one_file_system: true,
                exclude_caches: true,
                compression: "lz4".into(),
                upload_rate_kib: None,
                state_dir: root.join("state"),
                cache_dir: root.join("cache"),
            },
            retention: RetentionConfig {
                keep_daily: 1,
                keep_weekly: 1,
                keep_monthly: 1,
                require_backup_within_hours: 24,
            },
            restore: RestoreConfig {
                staging_dir: root.join("staging"),
                denied_paths: vec!["/etc/boxup".into()],
                max_files: 1000,
                max_bytes: 1024 * 1024 * 1024,
            },
            index: IndexConfig {
                max_bytes: default_index_max_bytes(),
                path: root.join("index.sqlite3"),
            },
            schedule: ScheduleConfig {
                mode: ScheduleMode::Due,
                due_hours: 20,
                calendar: None,
            },
            notifications: NotificationsConfig::default(),
            docker: DockerConfig {
                enabled: false,
                staging_dir: None,
                stop_containers: vec![],
                stop_all_stateful: false,
                stage_mounts: vec![],
                postgres_users: BTreeMap::new(),
                stop_services: vec![],
                service_paths: vec![],
                min_free_bytes: 1,
                docker_path: "/usr/bin/docker".into(),
                rsync_path: "/usr/bin/rsync".into(),
                systemctl_path: "/usr/bin/systemctl".into(),
            },
        }
    }

    fn snapshot(name: &str, id: &str, start: i64) -> Snapshot {
        Snapshot {
            id: id.into(),
            name: name.into(),
            start: DateTime::from_timestamp(start, 0).unwrap(),
            end: None,
            hostname: None,
            username: None,
        }
    }

    fn item(path: &str, kind: FileType, size: u64, mode: &str) -> ArchiveItem {
        ArchiveItem {
            path: path.into(),
            kind,
            size,
            mtime: Some(timestamp(MTIME)),
            mode: Some(mode.into()),
            uid: None,
            gid: None,
            user: None,
            group: None,
            link_target: None,
            health: None,
        }
    }

    fn file_item(path: &str, size: u64) -> ArchiveItem {
        item(path, FileType::File, size, "-rw-r--r--")
    }

    struct ArchivedFile {
        content: Vec<u8>,
        mtime: i64,
        mode: &'static str,
    }

    /// Live-shaped archive: `extract` writes selected files with their
    /// archived mtime and creates missing parents, as Borg does.
    struct FixtureArchive {
        snapshots: Vec<Snapshot>,
        files: BTreeMap<String, ArchivedFile>,
        corrupt_extraction: bool,
    }

    impl FixtureArchive {
        fn new() -> Self {
            Self {
                snapshots: vec![
                    snapshot("test-older", &"b".repeat(64), 10),
                    snapshot("test-newest", &"a".repeat(64), 20),
                    snapshot("other-host-newer", &"c".repeat(64), 30),
                ],
                files: BTreeMap::new(),
                corrupt_extraction: false,
            }
        }

        fn add(&mut self, path: &Path, content: &[u8], mtime: i64) {
            self.add_mode(path, content, mtime, "-rw-r--r--");
        }

        fn add_mode(&mut self, path: &Path, content: &[u8], mtime: i64, mode: &'static str) {
            self.files.insert(
                relative(path),
                ArchivedFile {
                    content: content.to_vec(),
                    mtime,
                    mode,
                },
            );
        }

        fn items(&self) -> Vec<ArchiveItem> {
            let directories: BTreeSet<&str> = self
                .files
                .keys()
                .flat_map(|path| archive_ancestors(path))
                .collect();
            let mut items: Vec<ArchiveItem> = directories
                .into_iter()
                .map(|path| item(path, FileType::Directory, 0, "drwx------"))
                .collect();
            items.extend(self.files.iter().map(|(path, file)| {
                let mut entry = item(path, FileType::File, file.content.len() as u64, file.mode);
                entry.mtime = Some(timestamp(file.mtime));
                entry
            }));
            items.sort_by(|left, right| left.path.cmp(&right.path));
            items
        }
    }

    #[async_trait]
    impl Backend for FixtureArchive {
        async fn preflight(&self) -> Result<()> {
            Ok(())
        }

        async fn repository_exists(&self) -> Result<bool> {
            Ok(true)
        }

        async fn init_repository(&self) -> Result<()> {
            anyhow::bail!("not used")
        }

        async fn repository_identity(&self) -> Result<RepositoryIdentity> {
            anyhow::bail!("not used")
        }

        async fn list_snapshots(&self) -> Result<Vec<Snapshot>> {
            Ok(self.snapshots.clone())
        }

        async fn list_files(&self, snapshot: &str, _path: Option<&str>) -> Result<FileStream> {
            ensure!(snapshot == "test-newest", "rehearsal used an older archive");
            Ok(Box::pin(stream::iter(self.items().into_iter().map(Ok))))
        }

        async fn create(&self, _request: &CreateRequest) -> Result<BackupResult> {
            anyhow::bail!("not used")
        }

        async fn extract(
            &self,
            snapshot: &str,
            paths: &[String],
            destination: &Path,
        ) -> Result<()> {
            ensure!(
                snapshot == "test-newest",
                "rehearsal extracted an older archive"
            );
            for (path, file) in &self.files {
                if paths
                    .iter()
                    .any(|selected| archive_path_within(path, selected))
                {
                    write_file(&destination.join(path), &file.content, file.mtime);
                }
            }
            if self.corrupt_extraction {
                fs::write(destination.join("unexpected"), "corrupt")?;
            }
            Ok(())
        }

        async fn mount(&self, _snapshot: &str, _target: &Path) -> Result<()> {
            anyhow::bail!("not used")
        }

        async fn umount(&self, _target: &Path) -> Result<()> {
            anyhow::bail!("not used")
        }

        async fn diff(&self, _a: &str, _b: &str, _path: Option<&str>) -> Result<DiffStream> {
            Ok(Box::pin(stream::empty::<Result<DiffEntry>>()))
        }

        async fn prune(&self, _prefix: &str, _keep: (u32, u32, u32), _dry_run: bool) -> Result<()> {
            anyhow::bail!("not used")
        }

        async fn compact(&self) -> Result<()> {
            anyhow::bail!("not used")
        }

        async fn check(&self, _verify_data: bool) -> Result<()> {
            anyhow::bail!("not used")
        }

        async fn key_export(&self, _destination: &Path) -> Result<()> {
            anyhow::bail!("not used")
        }
    }

    fn select(
        config: &Config,
        seed: &str,
        options: &RehearsalOptions,
        items: &[ArchiveItem],
    ) -> Vec<String> {
        let mut selector = SampleSelector::new(config, seed, options);
        for item in items {
            selector.offer(item.clone());
        }
        selector
            .finish()
            .into_iter()
            .map(|item| item.path)
            .collect()
    }

    fn workspaces(root: &Path) -> Vec<String> {
        fs::read_dir(root)
            .unwrap()
            .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
            .filter(|name| name.starts_with("staging-rehearsal-"))
            .collect()
    }

    #[test]
    fn sample_is_deterministic_per_archive_and_varies_between_archives() {
        let temp = tempfile::tempdir().unwrap();
        let config = test_config(temp.path());
        let items: Vec<ArchiveItem> = (0..500)
            .map(|position| file_item(&format!("home/user/docs/file-{position:03}"), 1000))
            .collect();
        let options = RehearsalOptions::default();
        let first = select(&config, &"a".repeat(64), &options, &items);
        assert_eq!(first.len(), DEFAULT_SAMPLE);
        assert_eq!(first, select(&config, &"a".repeat(64), &options, &items));

        let mut reversed = items.clone();
        reversed.reverse();
        assert_eq!(first, select(&config, &"a".repeat(64), &options, &reversed));

        let other = select(&config, &"b".repeat(64), &options, &items);
        assert_eq!(other.len(), DEFAULT_SAMPLE);
        assert_ne!(first, other);

        let small = RehearsalOptions {
            sample: 3,
            ..RehearsalOptions::default()
        };
        assert_eq!(select(&config, &"a".repeat(64), &small, &items).len(), 3);
    }

    #[test]
    fn sample_respects_byte_cap_and_restore_limits() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = test_config(temp.path());
        let items: Vec<ArchiveItem> = (0..200)
            .map(|position| {
                file_item(
                    &format!("home/user/docs/file-{position:03}"),
                    1000 + position,
                )
            })
            .collect();
        let sizes: BTreeMap<String, u64> = items
            .iter()
            .map(|item| (item.path.clone(), item.size))
            .collect();

        let capped = RehearsalOptions {
            max_bytes: 5_000,
            ..RehearsalOptions::default()
        };
        let selected = select(&config, &"a".repeat(64), &capped, &items);
        assert!(!selected.is_empty() && selected.len() <= 4);
        assert!(selected.iter().map(|path| sizes[path]).sum::<u64>() <= 5_000);

        config.restore.max_bytes = 3_000;
        let selected = select(
            &config,
            &"a".repeat(64),
            &RehearsalOptions::default(),
            &items,
        );
        assert!(selected.iter().map(|path| sizes[path]).sum::<u64>() <= 3_000);

        // home, home/user and home/user/docs count as restored entries too.
        config.restore.max_bytes = 1024 * 1024;
        config.restore.max_files = 6;
        let selected = select(
            &config,
            &"a".repeat(64),
            &RehearsalOptions::default(),
            &items,
        );
        assert_eq!(selected.len(), 3);

        let oversized = vec![file_item("home/user/huge", 10_000)];
        assert!(select(&config, &"a".repeat(64), &capped, &oversized).is_empty());
    }

    #[test]
    fn sample_skips_protected_internal_and_special_entries() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = test_config(temp.path());
        config.notifications.webhook_file = Some(temp.path().join("live/hook.url"));
        config.notifications.healthcheck_file = Some(temp.path().join("live/ping.url"));
        config.validate().unwrap();
        let mut index_wal = config.index.path.as_os_str().to_owned();
        index_wal.push("-wal");
        let mut items = vec![
            file_item(
                &relative(&config.backup.state_dir.join("inventory/test-a.json")),
                10,
            ),
            file_item(&relative(&config.backup.cache_dir.join("chunks")), 10),
            file_item(
                &relative(&config.restore.staging_dir.join("restore-x/f")),
                10,
            ),
            file_item(&relative(Path::new(&index_wal)), 10),
            file_item(
                &relative(&temp.path().join("staging-rehearsal-abc123/restored/f")),
                10,
            ),
            file_item(&relative(&config.repository.passphrase_file), 10),
            file_item(&relative(&temp.path().join("live/hook.url")), 10),
            file_item(&relative(&temp.path().join("live/ping.url")), 10),
            file_item("etc/boxup/test.toml", 10),
            file_item("var/lib/boxup-restore/test/f", 10),
            file_item("var/lib/boxup-recovery/test/restore-1/f", 10),
            file_item("home/user/.boxup-restore/test/f", 10),
            file_item("home/user/.boxup-index-compact-1/f", 10),
            file_item("home/user/empty", 0),
            item("home/user/setuid", FileType::File, 10, "-rwsr-xr-x"),
            item("home/user/setgid", FileType::File, 10, "-rwxr-Sr-x"),
            item("home/user/dir", FileType::Directory, 0, "drwxr-xr-x"),
            item("home/user/link", FileType::Symlink, 0, "lrwxrwxrwx"),
            item("home/user/fifo", FileType::Fifo, 0, "prw-r--r--"),
            file_item("home/user/control\ncharacter", 10),
        ];
        items.push(file_item("home/user/ok", 10));
        let options = RehearsalOptions {
            sample: MAX_SAMPLE,
            ..RehearsalOptions::default()
        };
        assert_eq!(
            select(&config, &"a".repeat(64), &options, &items),
            ["home/user/ok"]
        );
    }

    #[test]
    fn newest_snapshot_is_selected_live_by_profile_prefix() {
        let snapshots = vec![
            snapshot("test-older", &"b".repeat(64), 10),
            snapshot("test-newest", &"a".repeat(64), 20),
            snapshot("other-newer", &"c".repeat(64), 30),
            snapshot("test-interrupted.checkpoint", &"d".repeat(64), 40),
        ];
        assert_eq!(
            newest_profile_snapshot(snapshots.clone(), "test-")
                .unwrap()
                .name,
            "test-newest"
        );
        assert!(newest_profile_snapshot(snapshots, "missing-").is_err());
    }

    #[test]
    fn modification_times_keep_sub_second_precision() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file");
        fs::write(&path, "x").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(system_time(MTIME))
            .unwrap();
        let metadata = fs::metadata(&path).unwrap();
        let archived = timestamp(MTIME);
        assert!(mtime_matches(&metadata, archived));
        assert!(mtime_matches(
            &metadata,
            archived + chrono::Duration::microseconds(1)
        ));
        assert!(!mtime_matches(
            &metadata,
            archived - chrono::Duration::milliseconds(500)
        ));
        assert!(!mtime_matches(
            &metadata,
            DateTime::from_timestamp(MTIME, 0).unwrap()
        ));
    }

    #[test]
    fn comparison_distinguishes_identical_changed_and_mismatched_files() {
        let temp = tempfile::tempdir().unwrap();
        let live = temp.path().join("live");
        let restored = temp.path().join("restored");
        fs::create_dir_all(&live).unwrap();
        let compare = |name: &str,
                       live_file: Option<(&[u8], i64)>,
                       restored_file: Option<&[u8]>,
                       archived: (u64, Option<i64>)| {
            let path = live.join(name);
            if let Some((content, mtime)) = live_file {
                write_file(&path, content, mtime);
            }
            if let Some(content) = restored_file {
                write_file(&restored.join(relative(&path)), content, MTIME);
            }
            let mut expected = file_item(&relative(&path), archived.0);
            expected.mtime = archived.1.map(timestamp);
            compare_restored_file(&restored, &expected)
        };

        let same = b"identical content";
        let size = same.len() as u64;
        assert_eq!(
            compare("same", Some((same, MTIME)), Some(same), (size, Some(MTIME))),
            Comparison::Identical
        );
        assert_eq!(
            compare(
                "newer",
                Some((same, MTIME + 1)),
                Some(same),
                (size, Some(MTIME))
            ),
            Comparison::ChangedSinceBackup
        );
        assert_eq!(
            compare(
                "grown",
                Some((b"identical content!", MTIME)),
                Some(same),
                (size, Some(MTIME))
            ),
            Comparison::ChangedSinceBackup
        );
        assert_eq!(
            compare("deleted", None, Some(same), (size, Some(MTIME))),
            Comparison::ChangedSinceBackup
        );
        assert_eq!(
            compare("no-mtime", Some((same, MTIME)), Some(same), (size, None)),
            Comparison::ChangedSinceBackup
        );
        assert_eq!(
            compare(
                "tampered",
                Some((b"identical CONTENT", MTIME)),
                Some(same),
                (size, Some(MTIME))
            ),
            Comparison::Mismatch(
                "content differs although size and modification time are unchanged"
            )
        );
        assert_eq!(
            compare(
                "truncated",
                Some((same, MTIME)),
                Some(b"identical"),
                (size, Some(MTIME))
            ),
            Comparison::Mismatch("restored size differs from the live archive manifest")
        );
        assert_eq!(
            compare("unrestored", Some((same, MTIME)), None, (size, Some(MTIME))),
            Comparison::Mismatch("restored file is missing or unsafe to open")
        );

        // Large files are compared in chunks, through the very last byte.
        let mut large = vec![7_u8; COMPARE_CHUNK_BYTES * 3 + 17];
        let large_size = large.len() as u64;
        assert_eq!(
            compare(
                "large",
                Some((&large, MTIME)),
                Some(&large),
                (large_size, Some(MTIME))
            ),
            Comparison::Identical
        );
        let original = large.clone();
        *large.last_mut().unwrap() = 8;
        assert!(matches!(
            compare(
                "large-tail",
                Some((&large, MTIME)),
                Some(&original),
                (large_size, Some(MTIME))
            ),
            Comparison::Mismatch(_)
        ));
    }

    #[test]
    fn comparison_never_follows_live_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let live = temp.path().join("live");
        let restored = temp.path().join("restored");
        let real = temp.path().join("real");
        write_file(&real.join("file"), b"content", MTIME);
        fs::create_dir_all(&live).unwrap();
        symlink(real.join("file"), live.join("leaf")).unwrap();
        symlink(&real, live.join("parent")).unwrap();
        for path in [live.join("leaf"), live.join("parent/file")] {
            write_file(&restored.join(relative(&path)), b"content", MTIME);
            let mut expected = file_item(&relative(&path), 7);
            expected.mtime = Some(timestamp(MTIME));
            assert_eq!(
                compare_restored_file(&restored, &expected),
                Comparison::ChangedSinceBackup,
                "{}",
                path.display()
            );
        }
    }

    #[tokio::test]
    async fn rehearsal_restores_sample_compares_and_records_job_without_touching_live_data() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut config = test_config(root);
        let live = root.join("live");
        config.notifications.webhook_file = Some(live.join("hook.url"));
        write_file(&live.join("same.txt"), b"same content", MTIME);
        write_file(&live.join("changed.txt"), b"changed later", MTIME + 60);
        write_file(&live.join("tampered.txt"), b"live bytes!!", MTIME);
        write_file(
            &live.join("hook.url"),
            b"https://example.invalid/hook",
            MTIME,
        );

        let mut archive = FixtureArchive::new();
        archive.add(&live.join("same.txt"), b"same content", MTIME);
        archive.add(&live.join("changed.txt"), b"changed later", MTIME);
        archive.add(&live.join("tampered.txt"), b"backup bytes", MTIME);
        archive.add(&live.join("deleted.txt"), b"gone", MTIME);
        archive.add(
            &live.join("hook.url"),
            b"https://example.invalid/hook",
            MTIME,
        );
        archive.add(
            &config.backup.state_dir.join("inventory/test-a.json"),
            b"{}",
            MTIME,
        );
        archive.add(Path::new("/etc/boxup/test.toml"), b"profile", MTIME);
        archive.add_mode(&live.join("setuid"), b"binary", MTIME, "-rwsr-xr-x");

        let index = Index::open(&config.index.path).unwrap();
        let report = rehearse(&archive, &config, &index, &RehearsalOptions::default())
            .await
            .unwrap();

        assert_eq!(report.snapshot, "test-newest");
        assert_eq!(report.snapshot_id, "a".repeat(64));
        assert_eq!(report.sampled, 4);
        assert_eq!(report.compared, 2);
        assert_eq!(report.changed_since_backup, 2);
        assert_eq!(report.bytes, 12 + 13 + 12 + 4);
        assert_eq!(
            report.mismatches,
            [RehearsalMismatch {
                path: relative(&live.join("tampered.txt")),
                reason: "content differs although size and modification time are unchanged".into(),
            }]
        );
        assert!(!report.succeeded());
        let json = serde_json::to_value(&report).unwrap();
        let keys: BTreeSet<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            BTreeSet::from([
                "bytes",
                "changed_since_backup",
                "compared",
                "duration_seconds",
                "mismatches",
                "sampled",
                "snapshot",
                "snapshot_id",
            ])
        );

        let job = index.latest_job("rehearsal").unwrap().unwrap();
        assert_eq!(job.state, JobState::Failed);
        assert_eq!(
            job.message.as_deref(),
            Some("4 files, 2 compared, 1 mismatch")
        );
        assert_eq!(job.archive_name.as_deref(), Some("test-newest"));
        assert_eq!(job.archive_id.as_deref(), Some("a".repeat(64).as_str()));

        assert!(workspaces(root).is_empty());
        assert_eq!(
            fs::read_dir(&config.restore.staging_dir).unwrap().count(),
            0
        );
        assert_eq!(
            fs::read(live.join("tampered.txt")).unwrap(),
            b"live bytes!!"
        );
        assert_eq!(
            fs::read(live.join("changed.txt")).unwrap(),
            b"changed later"
        );
        assert_eq!(
            fs::metadata(live.join("changed.txt")).unwrap().mtime(),
            MTIME + 60
        );
        assert!(!live.join("deleted.txt").exists());
    }

    #[tokio::test]
    async fn successful_rehearsal_is_recorded_as_succeeded() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let config = test_config(root);
        let live = root.join("live");
        let mut archive = FixtureArchive::new();
        for position in 0..30 {
            let path = live.join(format!("nested/{}/file-{position}", position % 4));
            write_file(&path, format!("content {position}").as_bytes(), MTIME);
            archive.add(&path, format!("content {position}").as_bytes(), MTIME);
        }
        let index = Index::open(&config.index.path).unwrap();
        let report = rehearse(&archive, &config, &index, &RehearsalOptions::default())
            .await
            .unwrap();
        assert!(report.succeeded());
        assert_eq!(report.sampled, DEFAULT_SAMPLE as u64);
        assert_eq!(report.compared, DEFAULT_SAMPLE as u64);
        assert_eq!(report.summary(), "20 files, 20 compared, 0 mismatches");
        assert!(report.render_text().ends_with("Result: passed"));
        let job = index.latest_job("rehearsal").unwrap().unwrap();
        assert_eq!(job.state, JobState::Succeeded);
        assert!(workspaces(root).is_empty());
    }

    #[tokio::test]
    async fn failed_restore_is_recorded_and_cleans_up() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let config = test_config(root);
        let live = root.join("live");
        write_file(&live.join("file"), b"content", MTIME);
        let mut archive = FixtureArchive::new();
        archive.add(&live.join("file"), b"content", MTIME);
        archive.corrupt_extraction = true;
        let index = Index::open(&config.index.path).unwrap();

        let error = rehearse(&archive, &config, &index, &RehearsalOptions::default())
            .await
            .unwrap_err();

        assert!(format!("{error:#}").contains("unexpected path"));
        let job = index.latest_job("rehearsal").unwrap().unwrap();
        assert_eq!(job.state, JobState::Failed);
        assert!(job.message.unwrap().starts_with("rehearsal failed: "));
        assert!(job.archive_name.is_none());
        assert!(workspaces(root).is_empty());
        assert_eq!(
            fs::read_dir(&config.restore.staging_dir).unwrap().count(),
            0
        );
    }

    #[tokio::test]
    async fn empty_sample_and_busy_lock_fail_without_restoring() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let config = test_config(root);
        let index = Index::open(&config.index.path).unwrap();
        let mut archive = FixtureArchive::new();
        archive.add(Path::new("/etc/boxup/test.toml"), b"profile", MTIME);
        let error = rehearse(&archive, &config, &index, &RehearsalOptions::default())
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("no eligible regular files"));
        assert!(!config.restore.staging_dir.exists());

        let _writer = LocalLock::acquire(&config.backup.state_dir, LockMode::Exclusive).unwrap();
        let jobs = index.recent_jobs(10).unwrap().len();
        assert!(
            rehearse(&archive, &config, &index, &RehearsalOptions::default())
                .await
                .is_err()
        );
        assert_eq!(index.recent_jobs(10).unwrap().len(), jobs);

        let invalid = RehearsalOptions {
            sample: 0,
            ..RehearsalOptions::default()
        };
        assert!(rehearse(&archive, &config, &index, &invalid).await.is_err());
    }

    #[test]
    fn workspace_is_private_and_removed_even_with_read_only_directories() {
        let temp = tempfile::tempdir().unwrap();
        let config = test_config(temp.path());
        for explicit in [true, false] {
            let workspace = Workspace::create(&config).unwrap();
            let path = workspace.target().parent().unwrap().to_path_buf();
            assert!(path.starts_with(temp.path()));
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o077, 0);
            let locked = workspace.target().join("locked");
            write_file(&locked.join("file"), b"data", MTIME);
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
            if explicit {
                workspace.remove().unwrap();
            } else {
                drop(workspace);
            }
            assert!(!path.exists());
        }
    }

    #[test]
    fn only_old_owned_workspace_directories_are_removed_as_stale() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path();
        let old = SystemTime::now() - Duration::from_secs(2 * 24 * 60 * 60);
        let age = |path: &Path| {
            File::open(path).unwrap().set_modified(old).unwrap();
        };
        let stale = parent.join("staging-rehearsal-abc123");
        write_file(&stale.join("restored/locked/file"), b"data", MTIME);
        fs::set_permissions(
            stale.join("restored/locked"),
            fs::Permissions::from_mode(0o500),
        )
        .unwrap();
        age(&stale);
        let recent = parent.join("staging-rehearsal-def456");
        fs::create_dir(&recent).unwrap();
        let odd_name = parent.join("staging-rehearsal-toolong1");
        fs::create_dir(&odd_name).unwrap();
        age(&odd_name);
        let other = parent.join("staging-abc123");
        fs::create_dir(&other).unwrap();
        age(&other);
        let target = parent.join("target");
        fs::create_dir(&target).unwrap();
        age(&target);
        let link = parent.join("staging-rehearsal-lnk123");
        symlink(&target, &link).unwrap();

        remove_stale_workspaces(parent, "staging-rehearsal-");

        assert!(!stale.exists());
        for kept in [&recent, &odd_name, &other, &target] {
            assert!(kept.is_dir(), "{}", kept.display());
        }
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[tokio::test]
    async fn optional_real_borg_rehearsal_uses_only_a_temporary_repository() {
        let borg = Path::new("/usr/bin/borg");
        let Ok(version) = std::process::Command::new(borg)
            .arg("--version")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .output()
        else {
            return;
        };
        if !version.status.success()
            || !String::from_utf8_lossy(&version.stdout).contains("borg 1.4")
        {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut config = test_config(root);
        let repository = root.join("repo");
        config.repository.location = repository.display().to_string();
        fs::write(&config.repository.passphrase_file, "test-passphrase\n").unwrap();
        fs::set_permissions(
            &config.repository.passphrase_file,
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let live = root.join("live");
        write_file(&live.join("a.txt"), b"first fixture", MTIME);
        write_file(&live.join("nested/b.txt"), b"second fixture", MTIME);
        write_file(
            &live.join("nested/deeper/c.bin"),
            &[0_u8, 1, 2, 3, 255],
            MTIME,
        );
        config.validate().unwrap();

        let mut init = std::process::Command::new(borg)
            .args(["init", "--encryption=repokey-blake2"])
            .arg(&repository)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("BORG_PASSPHRASE_FD", "0")
            .env("BORG_BASE_DIR", root.join("borg-init"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::io::Write::write_all(
            init.stdin.as_mut().unwrap(),
            &fs::read(&config.repository.passphrase_file).unwrap(),
        )
        .unwrap();
        assert!(init.wait().unwrap().success());

        let backend = BorgBackend::new(&config);
        backend.preflight().await.unwrap();
        backend
            .create(&CreateRequest {
                archive_name: "test-20260101T000000000000Z-1".into(),
                sources: vec![live.clone()],
                excludes: vec![],
                one_file_system: true,
                exclude_caches: false,
                compression: "lz4".into(),
                upload_rate_kib: None,
            })
            .await
            .unwrap();

        let index = Index::open(&config.index.path).unwrap();
        let report = rehearse(&backend, &config, &index, &RehearsalOptions::default())
            .await
            .unwrap();

        assert!(report.succeeded(), "{report:?}");
        assert_eq!(report.snapshot, "test-20260101T000000000000Z-1");
        assert_eq!(report.sampled, 3);
        assert_eq!(report.compared, 3);
        assert_eq!(report.changed_since_backup, 0);
        assert_eq!(
            index.latest_job("rehearsal").unwrap().unwrap().state,
            JobState::Succeeded
        );
        assert!(workspaces(root).is_empty());
        assert_eq!(fs::read(live.join("a.txt")).unwrap(), b"first fixture");
    }
}
