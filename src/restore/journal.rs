//! Durable records of in-place restores. Each record lists every replaced
//! target and where its previous version was kept, so a restore can be undone,
//! redone and recovered after a crash. Records live in the root-only state
//! directory and are written atomically.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use nix::sys::stat::{FileStat, SFlag};
use serde::{Deserialize, Serialize};

use super::fsops::create_directory_all_no_follow;
use crate::config::validate_id;
use crate::domain::utc_now;

pub const RECORD_VERSION: u32 = 1;
const MAX_RECORD_BYTES: u64 = 4 * 1024 * 1024;
/// Published paths per restore; keeps records well below `MAX_RECORD_BYTES`.
pub const MAX_RECORD_ENTRIES: usize = 1000;
const MAX_LISTED_RECORDS: usize = 500;
/// Hard bound for scans that must see every record, such as crash recovery.
const MAX_SCANNED_RECORDS: usize = 100_000;
const JOURNAL_WAIT: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 5000 });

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
    /// Kind of `path` from `fstatat(AT_SYMLINK_NOFOLLOW)` metadata, if present.
    pub fn of_stat(stat: Option<&FileStat>, path: &Path) -> Result<Self> {
        let Some(stat) = stat else {
            return Ok(Self::Absent);
        };
        match SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT {
            SFlag::S_IFLNK => Ok(Self::Symlink),
            SFlag::S_IFDIR => Ok(Self::Directory),
            SFlag::S_IFREG => Ok(Self::File),
            _ => bail!("unsupported file type at {}", path.display()),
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
/// A restore holds it during extraction, so waiting is bounded.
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
        let deadline = Instant::now() + JOURNAL_WAIT;
        loop {
            // SAFETY: the descriptor is valid for the lifetime of `file`.
            let result = unsafe {
                libc::flock(
                    std::os::fd::AsRawFd::as_raw_fd(&file),
                    libc::LOCK_EX | libc::LOCK_NB,
                )
            };
            if result == 0 {
                return Ok(Self { _file: file });
            }
            let error = io::Error::last_os_error();
            ensure!(
                matches!(error.raw_os_error(), Some(libc::EWOULDBLOCK | libc::EINTR)),
                "failed to lock the restore journal: {error}"
            );
            ensure!(
                Instant::now() < deadline,
                "another Boxup operation is using the restore history; retry when it has finished"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

pub fn record_exists(state_dir: &Path, id: &str) -> Result<bool> {
    match fs::symlink_metadata(record_path(state_dir, id)?) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Refuse a record that could not be read back.
pub fn ensure_record_fits(record: &RestoreRecord) -> Result<()> {
    let size = serde_json::to_vec_pretty(record)?.len() as u64;
    ensure!(
        record.entries.len() <= MAX_RECORD_ENTRIES && size <= MAX_RECORD_BYTES / 2,
        "this restore publishes too many paths for one record; split it into smaller restores"
    );
    Ok(())
}

pub fn create_record(state_dir: &Path, record: &RestoreRecord) -> Result<()> {
    ensure_record_fits(record)?;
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

/// The 500 newest records, newest first. Unreadable records are skipped
/// with a warning.
pub fn list_records(state_dir: &Path) -> Result<Vec<RestoreRecord>> {
    read_records(state_dir, MAX_LISTED_RECORDS, |_| true)
}

/// Every record that satisfies `keep`, newest first, for decisions that must
/// not miss old records (crash recovery, overlapping restores). Only a hard
/// bound far above the listing limit applies.
pub fn scan_records(
    state_dir: &Path,
    keep: impl Fn(&RestoreRecord) -> bool,
) -> Result<Vec<RestoreRecord>> {
    read_records(state_dir, MAX_SCANNED_RECORDS, keep)
}

fn read_records(
    state_dir: &Path,
    limit: usize,
    keep: impl Fn(&RestoreRecord) -> bool,
) -> Result<Vec<RestoreRecord>> {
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
    if limit == MAX_SCANNED_RECORDS && names.len() > limit {
        tracing::warn!(
            records = names.len(),
            "only the {limit} newest restore records are scanned"
        );
    }
    names.truncate(limit);
    let mut records = Vec::new();
    for id in names {
        match read_record(&directory.join(format!("{id}.json"))) {
            Ok(record) if keep(&record) => records.push(record),
            Ok(_) => {}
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
