//! Durable records of in-place restores. Each record lists every replaced
//! target and where its previous version was kept, so a restore can be undone,
//! redone and recovered after a crash. Records live in the root-only state
//! directory and are written atomically.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::fsops::create_directory_all_no_follow;
use crate::config::validate_id;
use crate::domain::utc_now;

pub const RECORD_VERSION: u32 = 1;
const MAX_RECORD_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LISTED_RECORDS: usize = 500;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecordState {
    /// Planned and staged; nothing published yet.
    Prepared,
    /// Publication in progress. Seen after a crash only.
    Publishing,
    /// Archived versions are live; previous versions are kept.
    Applied,
    /// Previous versions are live again; archived versions are kept.
    Undone,
    /// Interrupted publication was reconciled; some entries are live.
    Partial,
    /// Failed before or during publication and fully reverted.
    Failed,
    /// Kept versions were deleted; nothing can be swapped anymore.
    Discarded,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Absent,
    File,
    Directory,
    Symlink,
}

impl EntryKind {
    pub fn of(path: &Path) -> Result<Self> {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => Ok(Self::Symlink),
            Ok(metadata) if metadata.is_dir() => Ok(Self::Directory),
            Ok(metadata) if metadata.is_file() => Ok(Self::File),
            Ok(_) => bail!("unsupported file type at {}", path.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::Absent),
            Err(error) => Err(error.into()),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EntryState {
    Pending,
    Published,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecordEntry {
    /// Archive-relative source of the published tree.
    pub archive_path: String,
    /// Absolute live path that was published.
    pub target: PathBuf,
    /// Where the version that is not live is kept.
    pub kept: PathBuf,
    /// Staged location before publication; holds the previous version only
    /// transiently between the exchange and the move to `kept`.
    pub staged: PathBuf,
    /// Device and inode of the staged tree, used to detect publication after a crash.
    pub staged_inode: (u64, u64),
    pub previous: EntryKind,
    pub state: EntryState,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RestoreRecord {
    pub version: u32,
    pub id: String,
    pub host: String,
    pub requested_by: u32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub snapshot: String,
    pub snapshot_id: String,
    #[serde(default)]
    pub item: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    pub state: RecordState,
    pub files: u64,
    pub bytes: u64,
    /// Root of all kept versions for this record.
    pub kept_root: PathBuf,
    /// Temporary staging directory; removed once publication settles.
    pub staging: PathBuf,
    #[serde(default)]
    pub kept_bytes: u64,
    pub entries: Vec<RecordEntry>,
}

impl RestoreRecord {
    pub fn can_swap(&self) -> bool {
        matches!(
            self.state,
            RecordState::Applied | RecordState::Undone | RecordState::Partial
        )
    }
}

pub fn new_record_id(seed: Option<&str>) -> Result<String> {
    let now = utc_now();
    let suffix = match seed {
        Some(seed) => {
            validate_id("restore request", seed)?;
            seed.chars().take(40).collect::<String>()
        }
        None => format!("{:x}{:x}", std::process::id(), now.timestamp_subsec_nanos()),
    };
    let id = format!("{}-{}", now.format("%Y%m%dT%H%M%SZ"), suffix);
    validate_id("restore id", &id)?;
    Ok(id)
}

pub fn records_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("restores")
}

fn record_path(state_dir: &Path, id: &str) -> Result<PathBuf> {
    validate_id("restore id", id)?;
    Ok(records_dir(state_dir).join(format!("{id}.json")))
}

/// Exclusive lock serializing publication, undo, redo, discard and recovery.
pub struct JournalLock {
    _file: File,
}

impl JournalLock {
    pub fn acquire(state_dir: &Path) -> Result<Self> {
        let directory = records_dir(state_dir);
        create_directory_all_no_follow(
            &directory,
            nix::sys::stat::Mode::from_bits_truncate(0o700),
        )?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(directory.join(".lock"))?;
        // SAFETY: the descriptor is valid for the lifetime of `file`.
        let result = unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_EX) };
        ensure!(result == 0, "failed to lock the restore journal");
        Ok(Self { _file: file })
    }
}

pub fn create_record(state_dir: &Path, record: &RestoreRecord) -> Result<()> {
    let path = record_path(state_dir, &record.id)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .context("restore record already exists")?;
    file.write_all(&serde_json::to_vec_pretty(record)?)?;
    file.sync_all()?;
    sync_directory(&records_dir(state_dir))
}

pub fn save_record(state_dir: &Path, record: &mut RestoreRecord) -> Result<()> {
    record.updated_at = utc_now();
    let path = record_path(state_dir, &record.id)?;
    let directory = records_dir(state_dir);
    let temporary = directory.join(format!(".{}.tmp", record.id));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&temporary)?;
    file.write_all(&serde_json::to_vec_pretty(record)?)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, &path)?;
    sync_directory(&directory)
}

pub fn load_record(state_dir: &Path, id: &str) -> Result<RestoreRecord> {
    let path = record_path(state_dir, id)?;
    read_record(&path).with_context(|| format!("unknown restore {id}"))
}

fn read_record(path: &Path) -> Result<RestoreRecord> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_RECORD_BYTES,
        "restore record is not a bounded regular file"
    );
    ensure!(
        metadata.uid() == nix::unistd::Uid::effective().as_raw() && metadata.mode() & 0o022 == 0,
        "restore record has unsafe ownership or permissions"
    );
    let mut text = Vec::new();
    file.take(MAX_RECORD_BYTES).read_to_end(&mut text)?;
    let record: RestoreRecord = serde_json::from_slice(&text)?;
    ensure!(
        record.version == RECORD_VERSION,
        "unsupported restore record version"
    );
    validate_id("restore id", &record.id)?;
    Ok(record)
}

/// Newest records first. Unreadable records are skipped with a warning.
pub fn list_records(state_dir: &Path) -> Result<Vec<RestoreRecord>> {
    let directory = records_dir(state_dir);
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut names = Vec::new();
    for entry in entries {
        let name = entry?.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Some(id) = name.strip_suffix(".json") {
            if !id.starts_with('.') && validate_id("restore id", id).is_ok() {
                names.push(id.to_owned());
            }
        }
    }
    names.sort_unstable_by(|a, b| b.cmp(a));
    names.truncate(MAX_LISTED_RECORDS);
    let mut records = Vec::with_capacity(names.len());
    for id in names {
        match read_record(&directory.join(format!("{id}.json"))) {
            Ok(record) => records.push(record),
            Err(error) => {
                tracing::warn!(restore = %id, "skipping unreadable restore record: {error:#}")
            }
        }
    }
    Ok(records)
}

fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}
