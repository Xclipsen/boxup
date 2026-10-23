use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params_from_iter, types::Value};

use super::{INDEX_SCHEMA_VERSION, Index, LEGACY_SCHEMA_VERSION};

const RESERVE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, serde::Serialize)]
pub struct CompactionStats {
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub entries: u64,
    pub unique_paths: u64,
}

pub(super) fn is_compact(connection: &Connection) -> Result<bool> {
    let version: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    Ok(matches!(version, 4 | INDEX_SCHEMA_VERSION))
}

pub(super) fn entry_table(connection: &Connection) -> Result<&'static str> {
    Ok(if is_compact(connection)? {
        "file_entries"
    } else {
        "files"
    })
}

pub(super) fn initialize_compact(connection: &Connection) -> Result<()> {
    // Reuse the job/archive migrations only for this new, empty database.
    super::initialize_legacy(connection)?;
    let transaction = connection.unchecked_transaction()?;
    transaction.execute_batch(
        "DROP TRIGGER files_ai;
         DROP TRIGGER files_ad;
         DROP TRIGGER files_au;
         DROP TABLE files_fts;
         DROP TABLE files;
         CREATE TABLE file_paths (
             id INTEGER PRIMARY KEY,
             path TEXT NOT NULL UNIQUE,
             parent TEXT NOT NULL,
             name TEXT NOT NULL
         );
         CREATE INDEX file_paths_parent ON file_paths(parent, name);
         CREATE TABLE file_versions (
             id INTEGER PRIMARY KEY,
             path_id INTEGER NOT NULL REFERENCES file_paths(id),
             type TEXT NOT NULL,
             size INTEGER NOT NULL,
             mtime TEXT, mode TEXT, uid INTEGER, gid INTEGER,
             user_name TEXT, group_name TEXT, link_target TEXT, health TEXT
         );
         CREATE UNIQUE INDEX file_versions_value ON file_versions(
             path_id,type,size,ifnull(mtime,0),ifnull(mode,0),
             ifnull(uid,''),ifnull(gid,''),ifnull(user_name,0),
             ifnull(group_name,0),ifnull(link_target,0),ifnull(health,0)
         );
         CREATE TABLE file_entries (
             id INTEGER PRIMARY KEY,
             archive_id INTEGER NOT NULL REFERENCES archives(id) ON DELETE CASCADE,
             path_id INTEGER NOT NULL REFERENCES file_paths(id),
             version_id INTEGER NOT NULL REFERENCES file_versions(id),
             UNIQUE(archive_id, path_id)
         );
         CREATE INDEX file_entries_path ON file_entries(path_id, archive_id);
         CREATE INDEX file_entries_version ON file_entries(version_id);
         CREATE VIEW files AS
             SELECT f.id, f.archive_id, p.path, p.parent, p.name, v.type, v.size,
                    v.mtime, v.mode, v.uid, v.gid, v.user_name, v.group_name,
                    v.link_target, v.health, f.path_id
             FROM file_entries f JOIN file_paths p ON p.id = f.path_id
             JOIN file_versions v ON v.id = f.version_id;
         CREATE VIRTUAL TABLE files_fts USING fts5(
             path, content='file_paths', content_rowid='id', tokenize='trigram'
         );
         CREATE TRIGGER file_paths_ai AFTER INSERT ON file_paths BEGIN
             INSERT INTO files_fts(rowid,path) VALUES(new.id,new.path);
         END;
         CREATE TRIGGER file_paths_ad AFTER DELETE ON file_paths BEGIN
             INSERT INTO files_fts(files_fts,rowid,path) VALUES('delete',old.id,old.path);
         END;
         CREATE TRIGGER files_insert INSTEAD OF INSERT ON files BEGIN
             INSERT INTO file_paths(path,parent,name) VALUES(new.path,new.parent,new.name)
                 ON CONFLICT(path) DO NOTHING;
             INSERT INTO file_versions(path_id,type,size,mtime,mode,uid,gid,
                                       user_name,group_name,link_target,health)
                 VALUES((SELECT id FROM file_paths WHERE path=new.path),
                        new.type,new.size,new.mtime,new.mode,new.uid,new.gid,
                        new.user_name,new.group_name,new.link_target,new.health)
                 ON CONFLICT DO NOTHING;
             INSERT INTO file_entries(archive_id,path_id,version_id)
                 SELECT new.archive_id,v.path_id,v.id FROM file_versions v
                 WHERE v.path_id=(SELECT id FROM file_paths WHERE path=new.path)
                   AND v.type=new.type AND v.size=new.size
                   AND ifnull(v.mtime,0)=ifnull(new.mtime,0)
                   AND ifnull(v.mode,0)=ifnull(new.mode,0)
                   AND ifnull(v.uid,'')=ifnull(new.uid,'')
                   AND ifnull(v.gid,'')=ifnull(new.gid,'')
                   AND ifnull(v.user_name,0)=ifnull(new.user_name,0)
                   AND ifnull(v.group_name,0)=ifnull(new.group_name,0)
                   AND ifnull(v.link_target,0)=ifnull(new.link_target,0)
                   AND ifnull(v.health,0)=ifnull(new.health,0);
         END;
         CREATE TRIGGER file_entries_ad AFTER DELETE ON file_entries BEGIN
             DELETE FROM file_versions WHERE id=old.version_id
                 AND NOT EXISTS(SELECT 1 FROM file_entries WHERE version_id=old.version_id);
             DELETE FROM file_paths WHERE id=old.path_id
                 AND NOT EXISTS(SELECT 1 FROM file_entries WHERE path_id=old.path_id);
         END;",
    )?;
    transaction.execute(
        "UPDATE index_meta SET schema_version=?1",
        [INDEX_SCHEMA_VERSION],
    )?;
    transaction.pragma_update(None, "user_version", INDEX_SCHEMA_VERSION)?;
    transaction.commit()?;
    Ok(())
}

impl Index {
    /// Rebuild only the local cache, without Borg or network access.
    /// The caller must hold the profile's exclusive LocalLock throughout.
    /// The old file remains in place until the replacement is complete and synced.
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

    fn compact_with_cancel(path: &Path, cancelled: &AtomicBool) -> Result<CompactionStats> {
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
        check_space(parent)?;
        let source_index = Index::open_read_only(path)?;
        let mut source = source_index.connect()?;
        let version: u32 = source.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            matches!(version, LEGACY_SCHEMA_VERSION | 4 | INDEX_SCHEMA_VERSION),
            "run an index refresh to upgrade this legacy schema before compacting"
        );
        source.pragma_update(None, "cache_size", -8192)?;
        let snapshot = source.transaction()?;
        let was_complete = super::read_status(&snapshot)?.is_complete();
        let temporary = tempfile::Builder::new()
            .prefix(".boxup-index-compact-")
            .tempfile_in(parent)?;
        let replacement = Index::open(temporary.path())?;
        let mut destination = replacement.connect()?;
        destination.pragma_update(None, "cache_size", -8192)?;

        copy_rows(
            &snapshot,
            &mut destination,
            parent,
            cancelled,
            "archives",
            "id,borg_id,name,start,end,hostname,username,complete",
            "",
        )?;
        copy_rows(
            &snapshot,
            &mut destination,
            parent,
            cancelled,
            "jobs",
            "id,kind,state,started_at,finished_at,message,phase,updated_at,files,original_bytes,compressed_bytes,deduplicated_bytes,archive_name,archive_id,stats_recorded",
            "",
        )?;
        let entries = copy_rows(
            &snapshot,
            &mut destination,
            parent,
            cancelled,
            "files",
            "archive_id,path,parent,name,type,size,mtime,mode,uid,gid,user_name,group_name,link_target,health",
            " ORDER BY id",
        )?;
        destination.execute("DELETE FROM index_meta", [])?;
        copy_rows(
            &snapshot,
            &mut destination,
            parent,
            cancelled,
            "index_meta",
            "singleton,schema_version,repository_id,repository_location,refresh_generation,refreshed_at,complete",
            "",
        )?;
        destination.execute(
            "UPDATE index_meta SET schema_version=?1, complete=?2",
            rusqlite::params![INDEX_SCHEMA_VERSION, was_complete],
        )?;
        let unique_paths: u64 =
            destination.query_row("SELECT count(*) FROM file_paths", [], |row| row.get(0))?;
        destination.execute_batch("PRAGMA analysis_limit=1000; ANALYZE;")?;
        drop(destination);
        snapshot.commit()?;
        drop(source);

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
        if table == "files" && copied > 0 && copied % 1_000_000 == 0 {
            tracing::info!(entries = copied, "Compacting local browsing index");
        }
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
    use rusqlite::{OptionalExtension, params};
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn legacy_fixture(path: &Path, archives: usize, files: usize) {
        let mut connection = Connection::open(path).unwrap();
        super::super::initialize_legacy(&connection).unwrap();
        let transaction = connection.transaction().unwrap();
        for archive in 0..archives {
            transaction
                .execute(
                    "INSERT INTO archives(id,borg_id,name,start,complete) VALUES(?1,?2,?3,?4,1)",
                    params![
                        archive + 1,
                        format!("{archive:064x}"),
                        format!("snap-{archive}"),
                        format!("2026-01-{:02}T00:00:00+00:00", archive + 1)
                    ],
                )
                .unwrap();
            for file in 0..files {
                let parent = format!(
                    "home/example/Documents/{}/project",
                    "long-directory-name/".repeat(10)
                );
                let name = format!("file-{file:04}.txt");
                transaction.execute(
                    "INSERT INTO files(archive_id,path,parent,name,type,size,mtime,mode,uid,gid,user_name,group_name,link_target,health)
                     VALUES(?1,?2,?3,?4,'file',?5,'2026-01-01T00:00:00+00:00','-rw-r-----',1000,1000,'example','users',NULL,'healthy')",
                    params![archive + 1, format!("{parent}/{name}"), parent, name, file + archive],
                ).unwrap();
            }
        }
        transaction.execute(
            "UPDATE index_meta SET repository_id=?1,repository_location='/temporary-fixture',refresh_generation=1,refreshed_at=?2,complete=1",
            params!["a".repeat(64), crate::domain::utc_now().to_rfc3339()],
        ).unwrap();
        transaction.execute(
            "INSERT INTO jobs(kind,state,started_at,finished_at,files,original_bytes,stats_recorded)
             VALUES('backup','succeeded','2026-01-01T00:00:00+00:00','2026-01-01T00:01:00+00:00',10,12345,1)", [],
        ).unwrap();
        transaction.commit().unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o640)).unwrap();
    }

    fn file_rows(index: &Index) -> Vec<Vec<Value>> {
        let connection = index.connect().unwrap();
        let mut query = connection.prepare(
            "SELECT archive_id,path,parent,name,type,size,mtime,mode,uid,gid,user_name,group_name,link_target,health
             FROM files ORDER BY archive_id,path",
        ).unwrap();
        query
            .query_map([], |row| (0..14).map(|i| row.get(i)).collect())
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn v4_compaction_shares_unchanged_versions_and_preserves_changed_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("v4.sqlite");
        let mut connection = Connection::open(&path).unwrap();
        super::super::initialize_legacy(&connection).unwrap();
        connection
            .execute_batch(include_str!("../../tests/fixtures/index-v4.sql"))
            .unwrap();
        let transaction = connection.transaction().unwrap();
        for archive in 1..=20 {
            transaction.execute("INSERT INTO archives(id,borg_id,name,start,complete) VALUES(?1,?2,?3,'2026-01-01T00:00:00Z',1)",
                params![archive, format!("{archive:064x}"), format!("archive-{archive}")]).unwrap();
            let mut insert = transaction.prepare_cached("INSERT INTO files(archive_id,path,parent,name,type,size,mtime,mode,uid,gid,user_name,group_name,link_target,health)
                VALUES(?1,?2,'home/example/Documents/project',?3,'file',?4,'2026-01-01T00:00:00Z','-rw-r-----',1000,1000,?5,'users',NULL,'healthy')").unwrap();
            for file in 0..500 {
                // One changed file per archive; distinguish NULL from empty text too.
                let user: Option<&str> = if file == 1 && archive == 2 {
                    None
                } else if file == 1 && archive == 3 {
                    Some("")
                } else {
                    Some("example")
                };
                insert
                    .execute(params![
                        archive,
                        format!("home/example/Documents/project/file-{file}.txt"),
                        format!("file-{file}.txt"),
                        if file == 0 { archive } else { 100 },
                        user
                    ])
                    .unwrap();
            }
        }
        transaction.execute("UPDATE index_meta SET repository_id=?1,repository_location='/fixture',refresh_generation=1,refreshed_at=?2,complete=1",
            params!["a".repeat(64), crate::domain::utc_now().to_rfc3339()]).unwrap();
        transaction.commit().unwrap();
        drop(connection);
        // Ordinary writes leave the old schema intact, including before compaction.
        let old = Index::open(&path).unwrap();
        assert_eq!(old.status().unwrap().schema_version, 4);
        let before_rows = file_rows(&old);
        let stats = Index::compact(&path).unwrap();
        let index = Index::open(&path).unwrap();
        assert_eq!(file_rows(&index), before_rows);
        assert_eq!(index.status().unwrap().schema_version, INDEX_SCHEMA_VERSION);
        let versions: u64 = index
            .connect()
            .unwrap()
            .query_row("SELECT count(*) FROM file_versions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(versions, 521);
        assert!(stats.after_bytes < stats.before_bytes * 8 / 10);
        eprintln!(
            "v4 -> v5: {} -> {} bytes, {} entries, {} distinct versions",
            stats.before_bytes, stats.after_bytes, stats.entries, versions
        );
        index.remove_archive("archive-2").unwrap();
        assert_eq!(index.list_files("archive-3", None).unwrap().len(), 500);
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
        assert_eq!(
            index
                .connect()
                .unwrap()
                .query_row("SELECT count(*) FROM file_versions", [], |r| r
                    .get::<_, u64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn compact_preserves_history_search_metadata_jobs_and_permissions() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        legacy_fixture(&path, 4, 12);
        let old = Index::open_read_only(&path).unwrap();
        let rows = file_rows(&old);
        let snapshots = serde_json::to_value(old.snapshots().unwrap()).unwrap();
        let jobs = serde_json::to_value(old.recent_jobs(10).unwrap()).unwrap();
        let searches: Vec<_> = ["file-0003", "txt", "fi", "%", "project", "FILE-0003"]
            .iter()
            .map(|q| serde_json::to_value(old.search(q, true).unwrap()).unwrap())
            .collect();
        let current_search = serde_json::to_value(old.search("file-0003", false).unwrap()).unwrap();
        let stats = Index::compact(&path).unwrap();
        assert_eq!((stats.entries, stats.unique_paths), (48, 12));
        let index = Index::open(&path).unwrap();
        assert_eq!(file_rows(&index), rows);
        assert_eq!(
            serde_json::to_value(index.snapshots().unwrap()).unwrap(),
            snapshots
        );
        assert_eq!(
            serde_json::to_value(index.recent_jobs(10).unwrap()).unwrap(),
            jobs
        );
        for (query, expected) in ["file-0003", "txt", "fi", "%", "project", "FILE-0003"]
            .iter()
            .zip(searches)
        {
            assert_eq!(
                serde_json::to_value(index.search(query, true).unwrap()).unwrap(),
                expected
            );
        }
        assert_eq!(
            serde_json::to_value(index.search("file-0003", false).unwrap()).unwrap(),
            current_search
        );
        assert!(
            index
                .is_usable("/temporary-fixture", std::time::Duration::from_secs(60))
                .unwrap()
        );
        let item = index.list_files("snap-0", None).unwrap().remove(0);
        let parent = item.path.rsplit_once('/').unwrap().0;
        assert_eq!(
            index
                .cached_directory_page(
                    "/temporary-fixture",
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
        // Repeat compaction remains lossless and does not require a live backend.
        Index::compact(&path).unwrap();
        assert_eq!(file_rows(&Index::open(&path).unwrap()), rows);
    }

    #[test]
    fn ordinary_legacy_writes_do_not_migrate_or_mislabel_the_index() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        legacy_fixture(&path, 1, 2);
        let index = Index::open(&path).unwrap();
        assert!(!is_compact(&index.connect().unwrap()).unwrap());
        index
            .mark_refresh_started(&crate::domain::RepositoryIdentity {
                id: "a".repeat(64),
                location: "/temporary-fixture".into(),
            })
            .unwrap();
        assert_eq!(
            index.status().unwrap().schema_version,
            LEGACY_SCHEMA_VERSION
        );
        assert_eq!(index.list_files("snap-0", None).unwrap().len(), 2);
    }

    #[test]
    fn repeated_archive_paths_use_substantially_less_space() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        legacy_fixture(&path, 20, 200);
        let stats = Index::compact(&path).unwrap();
        eprintln!(
            "shared-path fixture: {} -> {} bytes, {} entries / {} paths",
            stats.before_bytes, stats.after_bytes, stats.entries, stats.unique_paths
        );
        assert_eq!((stats.entries, stats.unique_paths), (4000, 200));
        assert!(stats.after_bytes < stats.before_bytes / 2);
    }

    #[test]
    fn removing_archives_keeps_shared_paths_until_the_last_reference() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        legacy_fixture(&path, 3, 8);
        Index::compact(&path).unwrap();
        let index = Index::open(path).unwrap();
        index.remove_archive("snap-0").unwrap();
        assert_eq!(
            index.search_snapshot("file-0003", "snap-1").unwrap().len(),
            1
        );
        assert_eq!(
            index
                .connect()
                .unwrap()
                .query_row("SELECT count(*) FROM file_paths", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            8
        );
        index.clear_archives().unwrap();
        assert!(index.search("file", true).unwrap().is_empty());
        assert_eq!(
            index
                .connect()
                .unwrap()
                .query_row("SELECT count(*) FROM file_paths", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            index
                .connect()
                .unwrap()
                .query_row("SELECT count(*) FROM files_fts_docsize", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn failed_compaction_keeps_original_bytes_and_removes_replacement() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        legacy_fixture(&path, 2, 3);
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
    fn compaction_refuses_symlinks_and_hard_links() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.sqlite3");
        legacy_fixture(&path, 1, 2);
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
        legacy_fixture(&path, 1, 2);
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
            legacy_fixture(&path, 2, 4);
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
        legacy_fixture(&path, 10, 300);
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
        legacy_fixture(&path, 1, 2);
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
