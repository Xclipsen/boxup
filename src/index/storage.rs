use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params, params_from_iter, types::Value};

use super::{
    CONVERTIBLE_SCHEMA_VERSIONS, INDEX_SCHEMA_VERSION, Index, insert_archive, parse_datetime,
    parse_file_type, tree,
};
use crate::domain::{ArchiveItem, Snapshot};

const RESERVE_BYTES: u64 = 256 * 1024 * 1024;
/// Name prefix of a replacement database while it is written, followed by
/// the index file name.
const REPLACEMENT_PREFIX: &str = ".boxup-index-compact-";
const JOB_COLUMNS: &str = "id,kind,state,started_at,finished_at,message,phase,updated_at,files,original_bytes,compressed_bytes,deduplicated_bytes,archive_name,archive_id,stats_recorded";
const META_COLUMNS: &str = "singleton,schema_version,repository_id,repository_location,refresh_generation,refreshed_at,complete";
/// Entries per transaction while converting an older format.
const CONVERSION_BATCH_SIZE: usize = 5_000;

#[derive(Debug, serde::Serialize)]
pub struct CompactionStats {
    pub before_bytes: u64,
    pub after_bytes: u64,
    /// Archive entries written; one per path and archive.
    pub entries: u64,
    pub unique_paths: u64,
}

impl Index {
    /// Rebuild only the local cache, without Borg or network access, in the
    /// current storage format. The caller must hold the profile's exclusive
    /// LocalLock throughout. The old file remains in place until the
    /// replacement is complete and synced.
    pub fn compact(path: &Path) -> Result<CompactionStats> {
        Self::compact_with_cancel(path, &AtomicBool::new(false))
    }

    /// Keep Ctrl-C/SIGTERM cancellation cooperative so the replacement is removed.
    pub async fn compact_local(path: PathBuf) -> Result<CompactionStats> {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancelled.clone();
        let mut worker =
            tokio::task::spawn_blocking(move || Self::compact_with_cancel(&path, &worker_cancel));
        tokio::select! {
            result = &mut worker => return result.context("index compaction worker failed")?,
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
        cancelled.store(true, Ordering::Relaxed);
        worker.await.context("index compaction worker failed")?
    }

    pub(super) fn compact_with_cancel(
        path: &Path,
        cancelled: &AtomicBool,
    ) -> Result<CompactionStats> {
        ensure!(
            !cancelled.load(Ordering::Relaxed),
            "index compaction cancelled; original retained"
        );
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let original = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        let before = original.metadata()?;
        ensure!(before.is_file(), "index must be a regular file");
        ensure!(
            before.nlink() == 1,
            "refusing to replace a hard-linked index"
        );
        let prefix = replacement_prefix(path)?;
        remove_stale_replacements(parent, &prefix)?;
        check_space(parent)?;
        let source_index = Index::open_read_only(path)?;
        let mut source = source_index.connect()?;
        let version: u32 = source.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            version == INDEX_SCHEMA_VERSION || CONVERTIBLE_SCHEMA_VERSIONS.contains(&version),
            "run an index refresh to upgrade this legacy schema before compacting"
        );
        source.pragma_update(None, "cache_size", -65536)?;
        let temporary = tempfile::Builder::new()
            .prefix(&prefix)
            .tempfile_in(parent)?;
        if version == INDEX_SCHEMA_VERSION {
            // VACUUM INTO writes a consistent snapshot of its own.
            source.execute(
                "VACUUM INTO ?1",
                [temporary
                    .path()
                    .to_str()
                    .context("index path is not UTF-8")?],
            )?;
        } else {
            convert(&mut source, temporary.path(), parent, cancelled)?;
        }
        drop(source);
        let (entries, unique_paths) = {
            let replacement = Index::open_read_only(temporary.path())?.connect()?;
            (
                count_entries(&replacement)?,
                replacement.query_row("SELECT count(*) FROM paths", [], |row| row.get(0))?,
            )
        };

        copy_access_attributes(&original, temporary.as_file())?;
        temporary.as_file().sync_all()?;
        let after_bytes = temporary.as_file().metadata()?.len();
        let current = fs::symlink_metadata(path)?;
        ensure!(
            current.dev() == before.dev()
                && current.ino() == before.ino()
                && current.len() == before.len()
                && current.mtime() == before.mtime()
                && current.mtime_nsec() == before.mtime_nsec()
                && current.ctime() == before.ctime()
                && current.ctime_nsec() == before.ctime_nsec(),
            "index changed during compaction; original retained"
        );
        ensure!(
            !cancelled.load(Ordering::Relaxed),
            "index compaction cancelled; original retained"
        );
        temporary
            .persist(path)
            .context("failed to publish compacted index; original retained")?;
        File::open(parent)?
            .sync_all()
            .context("compacted index published, but directory sync failed")?;
        Ok(CompactionStats {
            before_bytes: before.len(),
            after_bytes,
            entries,
            unique_paths,
        })
    }
}

impl Index {
    /// Replace the cache with an empty index in the current format, marked
    /// incomplete, so the next refresh rebuilds it from the repository. Job
    /// history and refresh metadata are kept when the old cache still reads.
    /// The caller holds the profile's exclusive lock.
    pub(super) fn replace_with_empty(path: &Path) -> Result<()> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let original = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        let metadata = original.metadata()?;
        ensure!(
            metadata.is_file() && metadata.nlink() == 1,
            "index must be a regular file without hard links"
        );
        let prefix = replacement_prefix(path)?;
        remove_stale_replacements(parent, &prefix)?;
        let temporary = tempfile::Builder::new()
            .prefix(&prefix)
            .tempfile_in(parent)?;
        {
            let replacement = Index::open(temporary.path())?;
            let mut destination = replacement.connect()?;
            if let Err(error) = keep_history(path, &mut destination, parent) {
                tracing::warn!(
                    "the old browse index could not be read; starting without its job history: {error:#}"
                );
                destination.execute_batch(
                    "DELETE FROM jobs;
                     DELETE FROM index_meta;
                     INSERT INTO index_meta(
                         singleton, schema_version, repository_id, repository_location,
                         refresh_generation, refreshed_at, complete
                     ) VALUES (1, 0, NULL, NULL, 0, NULL, 0);",
                )?;
            }
            destination.execute(
                "UPDATE index_meta SET schema_version = ?1, complete = 0",
                [INDEX_SCHEMA_VERSION],
            )?;
        }
        copy_access_attributes(&original, temporary.as_file())?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(path)
            .context("failed to publish the new index; original retained")?;
        File::open(parent)?
            .sync_all()
            .context("new index published, but directory sync failed")?;
        Ok(())
    }
}

/// Copy the job history and refresh metadata of the cache at `path`.
fn keep_history(path: &Path, destination: &mut Connection, parent: &Path) -> Result<()> {
    let source = Index::open_read_only(path)?.connect()?;
    let never = AtomicBool::new(false);
    copy_rows(
        &source,
        destination,
        parent,
        &never,
        "jobs",
        JOB_COLUMNS,
        "",
    )?;
    destination.execute("DELETE FROM index_meta", [])?;
    copy_rows(
        &source,
        destination,
        parent,
        &never,
        "index_meta",
        META_COLUMNS,
        "",
    )?;
    Ok(())
}

fn replacement_prefix(path: &Path) -> Result<String> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("index file name is not UTF-8")?;
    Ok(format!("{REPLACEMENT_PREFIX}{name}-"))
}

/// Delete replacements of this index that a killed compaction left behind.
/// Callers hold the profile's exclusive lock, so none of them is still being
/// written.
fn remove_stale_replacements(parent: &Path, prefix: &str) -> Result<()> {
    let owner = nix::unistd::geteuid().as_raw();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        if !entry.file_name().to_string_lossy().starts_with(prefix) {
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path())?;
        if metadata.is_file() && metadata.uid() == owner {
            fs::remove_file(entry.path()).with_context(|| {
                format!(
                    "failed to remove stale index replacement {}",
                    entry.path().display()
                )
            })?;
        }
    }
    Ok(())
}

/// Archive entries of a current index: each span holds one entry per archive
/// in its range.
fn count_entries(connection: &Connection) -> Result<u64> {
    let archives = connection
        .prepare("SELECT id FROM archives ORDER BY id")?
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut statement = connection.prepare("SELECT first_archive, last_archive FROM spans")?;
    let mut rows = statement.query([])?;
    let mut entries = 0;
    while let Some(row) = rows.next()? {
        let (first, last): (i64, i64) = (row.get(0)?, row.get(1)?);
        let from = archives.partition_point(|id| *id < first);
        let to = archives.partition_point(|id| *id <= last);
        entries += to.saturating_sub(from) as u64;
    }
    Ok(entries)
}

/// Copy an index of an older format into a new current one at `target`.
/// Complete archives are imported oldest first, so unchanged entries of
/// consecutive archives share one span.
fn convert(
    source: &mut Connection,
    target: &Path,
    parent: &Path,
    cancelled: &AtomicBool,
) -> Result<()> {
    let snapshot = source.transaction()?;
    let status = super::read_status(&snapshot)?;
    let was_complete = status.has_complete_metadata()
        && CONVERTIBLE_SCHEMA_VERSIONS.contains(&status.schema_version);
    let replacement = Index::open(target)?;
    let mut destination = replacement.connect()?;
    // A failed conversion discards the file, and a finished one is synced
    // before publication, so the replacement needs no journal.
    destination.pragma_update(None, "journal_mode", "OFF")?;
    destination.pragma_update(None, "synchronous", "OFF")?;
    destination.pragma_update(None, "cache_size", -65536)?;

    copy_rows(
        &snapshot,
        &mut destination,
        parent,
        cancelled,
        "jobs",
        JOB_COLUMNS,
        "",
    )?;
    destination.execute("DELETE FROM index_meta", [])?;
    copy_rows(
        &snapshot,
        &mut destination,
        parent,
        cancelled,
        "index_meta",
        META_COLUMNS,
        "",
    )?;
    destination.execute(
        "UPDATE index_meta SET schema_version = ?1, complete = ?2",
        params![INDEX_SCHEMA_VERSION, was_complete],
    )?;

    let archives = {
        let mut statement = snapshot.prepare(
            "SELECT id, borg_id, name, start, end, hostname, username FROM archives
             WHERE complete = 1 ORDER BY start, id",
        )?;
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut importer = tree::Importer::new();
    let mut entries = 0;
    let mut statement = snapshot.prepare(
        "SELECT path, type, size, mtime, mode, uid, gid, user_name, group_name, link_target, health
         FROM files WHERE archive_id = ?1",
    )?;
    for (old_id, borg_id, name, start, end, hostname, username) in archives {
        let archive = insert_archive(
            &destination,
            &Snapshot {
                id: borg_id,
                name,
                start: parse_datetime(&start)?,
                end: end.as_deref().map(parse_datetime).transpose()?,
                hostname,
                username,
            },
        )?;
        importer.begin_archive(&destination, archive)?;
        let mut rows = statement.query([old_id])?;
        let mut batch = Vec::with_capacity(CONVERSION_BATCH_SIZE);
        loop {
            let row = rows.next()?;
            if let Some(row) = row {
                let kind: String = row.get(1)?;
                let size: i64 = row.get(2)?;
                batch.push(ArchiveItem {
                    path: row.get(0)?,
                    kind: parse_file_type(&kind),
                    size: size.max(0) as u64,
                    mtime: row
                        .get::<_, Option<String>>(3)?
                        .as_deref()
                        .map(parse_datetime)
                        .transpose()
                        .context("the old index holds an unreadable modification time")?,
                    mode: row.get(4)?,
                    uid: row.get(5)?,
                    gid: row.get(6)?,
                    user: row.get(7)?,
                    group: row.get(8)?,
                    link_target: row.get(9)?,
                    health: row.get(10)?,
                });
            }
            if batch.len() == CONVERSION_BATCH_SIZE || (row.is_none() && !batch.is_empty()) {
                ensure!(
                    !cancelled.load(Ordering::Relaxed),
                    "index compaction cancelled; original retained"
                );
                check_space(parent)?;
                let transaction = destination.transaction()?;
                importer.insert(&transaction, &batch)?;
                transaction.commit()?;
                entries += batch.len() as u64;
                if entries / 1_000_000 != (entries - batch.len() as u64) / 1_000_000 {
                    tracing::info!(entries, "Converting the browse index");
                }
                batch.clear();
            }
            if row.is_none() {
                break;
            }
        }
        destination.execute("UPDATE archives SET complete = 1 WHERE id = ?1", [archive])?;
    }
    drop(statement);
    destination.execute_batch("PRAGMA analysis_limit=1000; ANALYZE;")?;
    drop(destination);
    snapshot.commit()?;
    Ok(())
}

fn check_space(parent: &Path) -> Result<()> {
    let stats = nix::sys::statvfs::statvfs(parent)?;
    let free = stats
        .blocks_available()
        .saturating_mul(stats.fragment_size());
    ensure!(
        free >= RESERVE_BYTES,
        "not enough space to compact index while retaining the original (256 MiB reserve)"
    );
    Ok(())
}

fn copy_rows(
    source: &Connection,
    destination: &mut Connection,
    parent: &Path,
    cancelled: &AtomicBool,
    table: &str,
    columns: &str,
    order: &str,
) -> Result<u64> {
    // All SQL identifiers are fixed call-site constants, never database contents.
    let count = columns.split(',').count();
    let placeholders = vec!["?"; count].join(",");
    let insert = format!("INSERT INTO {table}({columns}) VALUES({placeholders})");
    let mut query = source.prepare(&format!("SELECT {columns} FROM {table}{order}"))?;
    let mut rows = query.query([])?;
    let mut copied = 0;
    loop {
        ensure!(
            !cancelled.load(Ordering::Relaxed),
            "index compaction cancelled; original retained"
        );
        check_space(parent)?;
        let transaction = destination.transaction()?;
        let mut batch = 0;
        {
            let mut statement = transaction.prepare_cached(&insert)?;
            while batch < 1000 {
                let Some(row) = rows.next()? else { break };
                let values = (0..count)
                    .map(|i| row.get::<_, Value>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                statement.execute(params_from_iter(values))?;
                batch += 1;
            }
        }
        transaction.commit()?;
        copied += batch;
        if batch < 1000 {
            return Ok(copied);
        }
    }
}

fn copy_access_attributes(source: &File, target: &File) -> Result<()> {
    let metadata = source.metadata()?;
    let target_metadata = target.metadata()?;
    if (metadata.uid(), metadata.gid()) != (target_metadata.uid(), target_metadata.gid()) {
        nix::unistd::fchown(
            target,
            Some(nix::unistd::Uid::from_raw(metadata.uid())),
            Some(nix::unistd::Gid::from_raw(metadata.gid())),
        )?;
    }
    target.set_permissions(metadata.permissions())?;
    // Preserve POSIX browse ACLs as well as other xattrs. A failed copy aborts
    // publication instead of silently revoking access for the desktop user.
    let names_len = unsafe { libc::flistxattr(source.as_raw_fd(), std::ptr::null_mut(), 0) };
    if names_len < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut names = vec![0u8; names_len as usize];
    let length =
        unsafe { libc::flistxattr(source.as_raw_fd(), names.as_mut_ptr().cast(), names.len()) };
    if length < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    for name in names[..length as usize].split_inclusive(|b| *b == 0) {
        let key = std::ffi::CStr::from_bytes_with_nul(name)?;
        let value_len =
            unsafe { libc::fgetxattr(source.as_raw_fd(), key.as_ptr(), std::ptr::null_mut(), 0) };
        if value_len < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut value = vec![0u8; value_len as usize];
        let length = unsafe {
            libc::fgetxattr(
                source.as_raw_fd(),
                key.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        if length < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let result = unsafe {
            libc::fsetxattr(
                target.as_raw_fd(),
                key.as_ptr(),
                value.as_ptr().cast(),
                length as usize,
                0,
            )
        };
        if result < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::FileType;
    use crate::index::test_support::{self, LEGACY, Legacy, item};
    use rusqlite::OptionalExtension;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const REPOSITORY: &str = "/temporary-fixture";

    fn entry(path: &str, size: u64) -> ArchiveItem {
        let mut entry = item(path, FileType::File, size, 1_767_225_600);
        entry.mode = Some("-rw-r-----".into());
        entry.group = Some("users".into());
        entry.health = Some("healthy".into());
        entry
    }

    /// An older cache of `archives` archives with `files` long paths each;
    /// with `changing`, every file changes in every archive.
    fn legacy_fixture(
        path: &Path,
        schema: Legacy,
        archives: usize,
        files: usize,
        changing: bool,
    ) -> Vec<Vec<ArchiveItem>> {
        let connection = test_support::legacy_index(path, schema);
        let parent = format!(
            "home/example/Documents/{}project",
            "long-directory-name/".repeat(10)
        );
        let mut all = Vec::new();
        for archive in 0..archives {
            let items: Vec<_> = (0..files)
                .map(|file| {
                    let size = if changing { file + archive } else { file };
                    entry(&format!("{parent}/file-{file:04}.txt"), size as u64)
                })
                .collect();
            test_support::legacy_archive(
                &connection,
                &format!("snap-{archive}"),
                archive as i64 + 1,
                &items,
            );
            all.push(items);
        }
        test_support::mark_complete(&connection, REPOSITORY);
        connection
            .execute(
                "INSERT INTO jobs(kind,state,started_at,finished_at,files,original_bytes,stats_recorded)
                 VALUES('backup','succeeded','2026-01-01T00:00:00+00:00','2026-01-01T00:01:00+00:00',10,12345,1)",
                [],
            )
            .unwrap();
        drop(connection);
        fs::set_permissions(path, fs::Permissions::from_mode(0o640)).unwrap();
        all
    }

    fn count(index: &Index, table: &str) -> u64 {
        index
            .connect()
            .unwrap()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    fn sorted(mut items: Vec<ArchiveItem>) -> Vec<ArchiveItem> {
        items.sort_by(|a, b| a.path.cmp(&b.path));
        items
    }

    #[test]
    fn conversion_keeps_every_entry_of_every_older_format() {
        for schema in LEGACY {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("index.sqlite3");
            let connection = test_support::legacy_index(&path, schema);
            let mut expected = Vec::new();
            for archive in 1..=20 {
                let items: Vec<_> = (0..500)
                    .map(|file| {
                        let mut entry = entry(
                            &format!("home/example/Documents/project/file-{file}.txt"),
                            if file == 0 { archive as u64 } else { 100 },
                        );
                        // One owner change per archive; NULL differs from empty text.
                        if file == 1 && archive == 2 {
                            entry.user = None;
                        } else if file == 1 && archive == 3 {
                            entry.user = Some(String::new());
                        }
                        entry
                    })
                    .collect();
                test_support::legacy_archive(
                    &connection,
                    &format!("archive-{archive}"),
                    archive,
                    &items,
                );
                expected.push(sorted(items));
            }
            test_support::mark_complete(&connection, REPOSITORY);
            drop(connection);
            let stats = Index::compact(&path).unwrap();
            let index = Index::open(&path).unwrap();
            assert_eq!(index.status().unwrap().schema_version, INDEX_SCHEMA_VERSION);
            assert!(index.is_complete().unwrap(), "{schema:?}");
            for (archive, items) in expected.iter().enumerate() {
                assert_eq!(
                    &index
                        .list_files(&format!("archive-{}", archive + 1), None)
                        .unwrap(),
                    items,
                    "{schema:?}"
                );
            }
            // 498 unchanged files, 20 sizes of file 0 and 3 owners of file 1.
            assert_eq!(count(&index, "versions"), 521);
            // File 1 returns to its first owner, which opens a second span.
            assert_eq!(count(&index, "spans"), 498 + 20 + 4);
            assert_eq!(stats.entries, 20 * 500);
            assert!(stats.after_bytes < stats.before_bytes, "{stats:?}");

            index.remove_archive("archive-2").unwrap();
            assert_eq!(index.list_files("archive-3", None).unwrap(), expected[2]);
            assert!(
                index
                    .connect()
                    .unwrap()
                    .query_row("PRAGMA foreign_key_check", [], |_| Ok(()))
                    .optional()
                    .unwrap()
                    .is_none()
            );
            index.clear_archives().unwrap();
            for table in ["versions", "spans", "paths", "names", "names_fts_docsize"] {
                assert_eq!(count(&index, table), 0, "{table}");
            }
        }
    }

    #[test]
    fn conversion_preserves_snapshots_jobs_metadata_and_permissions() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        let archives = legacy_fixture(&path, Legacy::V3, 4, 12, false);
        let old = Index::open_read_only(&path).unwrap();
        let snapshots = serde_json::to_value(old.snapshots().unwrap()).unwrap();
        let jobs = serde_json::to_value(old.recent_jobs(10).unwrap()).unwrap();
        drop(old);
        let stats = Index::compact(&path).unwrap();
        // 12 files below 14 directory levels.
        assert_eq!((stats.entries, stats.unique_paths), (48, 26));
        let index = Index::open(&path).unwrap();
        for (archive, items) in archives.iter().enumerate() {
            assert_eq!(
                &index.list_files(&format!("snap-{archive}"), None).unwrap(),
                items
            );
        }
        assert_eq!(
            serde_json::to_value(index.snapshots().unwrap()).unwrap(),
            snapshots
        );
        assert_eq!(
            serde_json::to_value(index.recent_jobs(10).unwrap()).unwrap(),
            jobs
        );
        assert!(
            index
                .is_usable(REPOSITORY, std::time::Duration::from_secs(60))
                .unwrap()
        );
        let parent = archives[0][0].path.rsplit_once('/').unwrap().0;
        assert_eq!(
            index
                .cached_directory_page(
                    REPOSITORY,
                    std::time::Duration::from_secs(60),
                    "snap-0",
                    parent,
                    2..5
                )
                .unwrap()
                .0
                .len(),
            3
        );
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o640);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        // Compacting the current format is lossless too and needs no backend.
        let again = Index::compact(&path).unwrap();
        assert_eq!((again.entries, again.unique_paths), (48, 26));
        assert_eq!(
            Index::open(&path)
                .unwrap()
                .list_files("snap-3", None)
                .unwrap(),
            archives[3]
        );
    }

    #[test]
    fn ordinary_legacy_writes_do_not_convert_or_mislabel_the_index() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        legacy_fixture(&path, Legacy::V3, 1, 2, false);
        let index = Index::open(&path).unwrap();
        index
            .mark_refresh_started(&crate::domain::RepositoryIdentity {
                id: "a".repeat(64),
                location: REPOSITORY.into(),
            })
            .unwrap();
        assert_eq!(
            index.status().unwrap().schema_version,
            super::super::LEGACY_SCHEMA_VERSION
        );
        let error = index.list_files("snap-0", None).unwrap_err();
        assert!(
            format!("{error:#}").contains("older storage format"),
            "{error:#}"
        );
    }

    #[test]
    fn unchanged_entries_of_consecutive_archives_share_one_span() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        legacy_fixture(&path, Legacy::V5, 20, 200, false);
        let stats = Index::compact(&path).unwrap();
        eprintln!(
            "v5 -> v6: {} -> {} bytes, {} entries / {} paths",
            stats.before_bytes, stats.after_bytes, stats.entries, stats.unique_paths
        );
        let index = Index::open(&path).unwrap();
        assert_eq!(stats.entries, 4000);
        assert_eq!(count(&index, "spans"), 200);
        assert!(stats.after_bytes < stats.before_bytes / 2, "{stats:?}");
    }

    #[test]
    fn removing_archives_moves_span_ends_and_prunes_what_only_they_held() {
        let root = tempfile::tempdir().unwrap();
        let index = Index::open(root.path().join("index.sqlite3")).unwrap();
        let shared: Vec<_> = (0..8)
            .map(|file| entry(&format!("home/example/file-{file:04}"), 1))
            .collect();
        let mut middle = shared.clone();
        middle.push(entry("home/example/only-middle/inner", 1));
        test_support::archive(&index, "snap-0", 1, &shared);
        test_support::archive(&index, "snap-1", 2, &middle);
        test_support::archive(&index, "snap-2", 3, &shared);
        assert_eq!(count(&index, "spans"), 9);

        index.remove_archive("snap-0").unwrap();
        assert_eq!(
            index.search_snapshot("file-0003", "snap-1").unwrap().len(),
            1
        );
        index.remove_archive("snap-1").unwrap();
        assert_eq!(index.list_files("snap-2", None).unwrap(), shared);
        // The entry only the middle archive held is gone, with its directory.
        assert!(index.search("only-middle", true).unwrap().is_empty());
        assert_eq!(count(&index, "paths"), 2 + 8);
        assert_eq!(count(&index, "spans"), 8);

        // Removing the newest archive moves span ends back, so the next
        // archive extends only what the remaining newest archive holds.
        test_support::archive(&index, "snap-3", 4, &shared[..4]);
        index.remove_archive("snap-3").unwrap();
        test_support::archive(&index, "snap-4", 5, &shared[4..]);
        assert_eq!(index.list_files("snap-2", None).unwrap(), shared);
        assert_eq!(index.list_files("snap-4", None).unwrap(), shared[4..]);
        assert_eq!(count(&index, "spans"), 8);

        index.clear_archives().unwrap();
        assert!(index.search("file", true).unwrap().is_empty());
        for table in ["paths", "names", "names_fts_docsize", "archives"] {
            assert_eq!(count(&index, table), 0, "{table}");
        }
    }

    #[test]
    fn an_archive_listing_a_path_twice_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let index = Index::open(root.path().join("index.sqlite3")).unwrap();
        let mut connection = index.connect().unwrap();
        let archive = insert_archive(&connection, &test_support::snapshot("twice", 1)).unwrap();
        let mut importer = tree::Importer::new();
        importer.begin_archive(&connection, archive).unwrap();
        let transaction = connection.transaction().unwrap();
        let duplicate = entry("home/example/file", 1);
        let error = importer
            .insert(&transaction, &[duplicate.clone(), duplicate])
            .unwrap_err();
        assert!(format!("{error:#}").contains("twice"), "{error:#}");
    }

    #[tokio::test]
    async fn refresh_converts_an_older_index_before_importing() {
        use crate::restore::test_support::{FakeArchive, FakeEntry};
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        let connection = test_support::legacy_index(&path, Legacy::V5);
        let items = vec![entry("home/example/notes.txt", 3)];
        test_support::legacy_archive(&connection, "test-archive", 0, &items);
        // The fake repository and its one archive, as already indexed.
        connection
            .execute_batch(&format!(
                "UPDATE archives SET borg_id = '{}', start = '1970-01-01T00:00:00+00:00';
                 UPDATE index_meta SET repository_id = '{}', repository_location = '/test',
                     refresh_generation = 1, refreshed_at = '2026-01-01T00:00:00+00:00', complete = 1;",
                "a".repeat(64),
                "f".repeat(64)
            ))
            .unwrap();
        drop(connection);
        let mut fake = FakeArchive::new();
        fake.add(
            Path::new("/home/example/notes.txt"),
            FakeEntry::File(b"abc".to_vec()),
        );

        let index = Index::open(&path).unwrap();
        let stats = index.refresh(&fake).await.unwrap();
        assert_eq!((stats.archives_added, stats.files_added), (0, 0));
        let status = index.status().unwrap();
        assert_eq!(status.schema_version, INDEX_SCHEMA_VERSION);
        assert!(status.is_complete());
        assert_eq!(index.list_files("test-archive", None).unwrap(), items);
    }

    /// Conversion speed and sizes for a cache shaped like a desktop's:
    /// `cargo test --release --lib benchmark_conversion -- --ignored --nocapture`
    /// with `BOXUP_BENCH_FILES` and `BOXUP_BENCH_ARCHIVES`.
    #[test]
    #[ignore = "benchmark"]
    fn benchmark_conversion_of_a_large_older_cache() {
        let setting = |name: &str, default: usize| {
            std::env::var(name)
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(default)
        };
        let files = setting("BOXUP_BENCH_FILES", 100_000);
        let archives = setting("BOXUP_BENCH_ARCHIVES", 20);
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        let connection = test_support::legacy_index(&path, Legacy::V5);
        let started = std::time::Instant::now();
        for archive in 0..archives {
            let items: Vec<_> = (0..files)
                .map(|file| {
                    // About 13 levels deep; one file in a hundred changes per archive.
                    let size = if file % 100 == archive % 100 { archive } else { 0 };
                    entry(
                        &format!(
                            "home/example/workspace/project-{}/src/module-{}/component-{}/part-{}/detail/more/even-more/file-{file}.rs",
                            file / 20_000,
                            file / 2_000,
                            file / 200,
                            file / 20
                        ),
                        size as u64,
                    )
                })
                .collect();
            test_support::legacy_archive(
                &connection,
                &format!("archive-{archive:03}"),
                archive as i64,
                &items,
            );
        }
        test_support::mark_complete(&connection, REPOSITORY);
        drop(connection);
        eprintln!(
            "built {} entries in {:?}",
            files * archives,
            started.elapsed()
        );
        let started = std::time::Instant::now();
        let stats = Index::compact(&path).unwrap();
        let elapsed = started.elapsed();
        eprintln!(
            "converted {} entries in {:?} ({:.2} µs each): {} -> {} bytes, {} paths",
            stats.entries,
            elapsed,
            elapsed.as_secs_f64() * 1e6 / stats.entries as f64,
            stats.before_bytes,
            stats.after_bytes,
            stats.unique_paths
        );
        let index = Index::open(&path).unwrap();
        let age = std::time::Duration::from_secs(600);
        let started = std::time::Instant::now();
        let (page, total) = index
            .cached_directory_page(
                REPOSITORY,
                age,
                "archive-000",
                "home/example/workspace/project-0/src/module-0/component-0/part-0/detail/more/even-more",
                0..200,
            )
            .unwrap();
        eprintln!(
            "directory page of {} / {total} in {:?}",
            page.len(),
            started.elapsed()
        );
        let started = std::time::Instant::now();
        let search = index
            .search_page(REPOSITORY, age, "file-4242", None, true, 0..50)
            .unwrap();
        eprintln!(
            "search with {} matches in {:?}",
            search.total,
            started.elapsed()
        );
        let started = std::time::Instant::now();
        let versions = index
            .path_versions(
                REPOSITORY,
                age,
                "home/example/workspace/project-0/src/module-0/component-0/part-0/detail/more/even-more/file-0.rs",
            )
            .unwrap();
        eprintln!("{} versions in {:?}", versions.len(), started.elapsed());
    }

    #[test]
    fn failed_compaction_keeps_original_bytes_and_removes_replacement() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        legacy_fixture(&path, Legacy::V3, 2, 3, true);
        Connection::open(&path)
            .unwrap()
            .execute("DROP TABLE jobs", [])
            .unwrap();
        let bytes = fs::read(&path).unwrap();
        assert!(Index::compact(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        assert!(Index::compact_with_cancel(&path, &AtomicBool::new(true)).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn a_replacement_left_by_a_killed_compaction_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        legacy_fixture(&path, Legacy::V3, 1, 2, true);
        fs::write(
            root.path().join(".boxup-index-compact-index.sqlite3-stale"),
            b"partial",
        )
        .unwrap();
        // Another index's replacement in the same directory is not ours.
        fs::write(
            root.path().join(".boxup-index-compact-other.sqlite3-x"),
            b"busy",
        )
        .unwrap();
        let elsewhere = root.path().join("elsewhere");
        fs::write(&elsewhere, b"keep").unwrap();
        symlink(
            &elsewhere,
            root.path().join(".boxup-index-compact-index.sqlite3-link"),
        )
        .unwrap();
        Index::compact(&path).unwrap();
        let mut names: Vec<_> = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                ".boxup-index-compact-index.sqlite3-link",
                ".boxup-index-compact-other.sqlite3-x",
                "elsewhere",
                "index.sqlite3"
            ]
        );
        assert_eq!(fs::read(&elsewhere).unwrap(), b"keep");
    }

    #[tokio::test]
    async fn a_failed_conversion_leaves_an_empty_index_for_a_rebuild() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        legacy_fixture(&path, Legacy::V5, 2, 3, false);
        // An entry the conversion cannot read.
        Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE file_versions SET mtime = 'garbage' WHERE id = 1",
                [],
            )
            .unwrap();
        let index = Index::open(&path).unwrap();
        index.upgrade_storage().await.unwrap();
        let status = index.status().unwrap();
        assert_eq!(status.schema_version, INDEX_SCHEMA_VERSION);
        assert!(!status.complete);
        assert_eq!(status.repository_location.as_deref(), Some(REPOSITORY));
        assert!(index.snapshots().unwrap().is_empty());
        assert_eq!(index.recent_jobs(10).unwrap().len(), 1);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o640);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn compaction_refuses_symlinks_and_hard_links() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        legacy_fixture(&path, Legacy::V3, 1, 2, true);
        let bytes = fs::read(&path).unwrap();
        let link = root.path().join("link");
        symlink(&path, &link).unwrap();
        assert!(Index::compact(&link).is_err());
        fs::hard_link(&path, root.path().join("hardlink")).unwrap();
        assert!(Index::compact(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn compaction_preserves_extended_access_metadata() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        legacy_fixture(&path, Legacy::V3, 1, 2, true);
        let file = File::open(&path).unwrap();
        let key = c"user.boxup-test";
        let value = b"access-metadata";
        assert_eq!(
            unsafe {
                libc::fsetxattr(
                    file.as_raw_fd(),
                    key.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                )
            },
            0
        );
        Index::compact(&path).unwrap();
        let new_file = File::open(&path).unwrap();
        let mut actual = [0u8; 64];
        let size = unsafe {
            libc::fgetxattr(
                new_file.as_raw_fd(),
                key.as_ptr(),
                actual.as_mut_ptr().cast(),
                actual.len(),
            )
        };
        assert_eq!(&actual[..size as usize], value);
    }

    #[test]
    fn incomplete_cache_cannot_become_trusted_by_compaction() {
        for update in ["complete=0", "schema_version=2"] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("index.sqlite3");
            legacy_fixture(&path, Legacy::V3, 2, 4, true);
            Connection::open(&path)
                .unwrap()
                .execute(&format!("UPDATE index_meta SET {update}"), [])
                .unwrap();
            Index::compact(&path).unwrap();
            assert!(!Index::open(&path).unwrap().is_complete().unwrap());
            assert_eq!(Index::open(&path).unwrap().snapshots().unwrap().len(), 2);
        }
    }

    #[test]
    fn cancellation_during_copy_retains_original_and_cleans_partial_database() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        legacy_fixture(&path, Legacy::V3, 10, 300, true);
        let original = fs::read(&path).unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let watcher_cancel = cancelled.clone();
        let directory = root.path().to_owned();
        let watcher = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            while started.elapsed() < std::time::Duration::from_secs(5) {
                if fs::read_dir(&directory).unwrap().flatten().any(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".boxup-index-compact-")
                }) {
                    watcher_cancel.store(true, Ordering::Relaxed);
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            panic!("compaction never created its replacement");
        });
        let result = Index::compact_with_cancel(&path, &cancelled);
        watcher.join().unwrap();
        assert!(format!("{:#}", result.unwrap_err()).contains("cancelled"));
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn named_browse_acl_survives_replacement() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        legacy_fixture(&path, Legacy::V3, 1, 2, true);
        let result = std::process::Command::new("setfacl")
            .args(["-m", "u:12345:r--"])
            .arg(&path)
            .output();
        let output = match result {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            other => other.unwrap(),
        };
        assert!(output.status.success());
        let acl = || {
            std::process::Command::new("getfacl")
                .args(["-cpn"])
                .arg(&path)
                .output()
                .unwrap()
                .stdout
        };
        let before = acl();
        Index::compact(&path).unwrap();
        assert_eq!(acl(), before);
    }
}
