use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::backend::Backend;
use crate::domain::{
    ArchiveItem, BackupProgress, FileType, JobRecord, JobState, RepositoryIdentity, Snapshot,
    utc_now,
};

mod query;
mod storage;
#[cfg(test)]
pub(crate) mod test_support;
mod tree;

pub use query::{
    MAX_PAGE_LIMIT, MAX_PAGE_OFFSET, MAX_QUERY_BYTES, PathVersion, SEARCH_COUNT_LIMIT, SearchPage,
};
pub use storage::CompactionStats;

pub const INDEX_SCHEMA_VERSION: u32 = 6;
const LEGACY_SCHEMA_VERSION: u32 = 3;
/// Older formats that the next refresh converts to `INDEX_SCHEMA_VERSION`.
const CONVERTIBLE_SCHEMA_VERSIONS: [u32; 3] = [LEGACY_SCHEMA_VERSION, 4, 5];
const INDEX_WRITE_BATCH_SIZE: usize = 1_000;
/// Most results `boxup search` reads from the cache.
const CLI_SEARCH_LIMIT: usize = 1_000;

#[derive(Debug, Default)]
pub struct IndexSummary {
    pub status: IndexStatus,
    pub last_backup: Option<JobRecord>,
    pub latest_backup: Option<JobRecord>,
    pub running_jobs: Vec<JobRecord>,
    pub jobs: Vec<JobRecord>,
    pub estimated_backup_seconds: Option<u64>,
}

pub struct Index {
    path: PathBuf,
    read_only: bool,
    max_bytes: u64,
}

impl Index {
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        Self::open_with_limit(path, crate::config::default_index_max_bytes())
    }

    pub fn open_with_limit(path: impl Into<PathBuf>, max_bytes: u64) -> Result<Self> {
        ensure!(
            max_bytes >= 16 * 1024 * 1024,
            "index size budget is too small"
        );
        let path = path.into();
        let existed = path.exists();
        match fs::symlink_metadata(&path) {
            Ok(metadata) => ensure!(
                metadata.is_file() && !metadata.file_type().is_symlink(),
                "index must be a regular non-symlink file"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create index directory {}", parent.display())
            })?;
        }
        let index = Self {
            path,
            read_only: false,
            max_bytes,
        };
        let connection = index.connect()?;
        connection.pragma_update(None, "journal_mode", "DELETE")?;
        initialize(&connection)?;
        if !existed {
            let mut permissions = fs::metadata(&index.path)?.permissions();
            permissions.set_mode(0o600);
            fs::set_permissions(&index.path, permissions)?;
        }
        Ok(index)
    }

    pub fn open_read_only(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("index is unavailable: {}", path.display()))?;
        ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "index must be a regular non-symlink file"
        );
        let index = Self {
            path,
            read_only: true,
            max_bytes: crate::config::default_index_max_bytes(),
        };
        index.connect()?;
        Ok(index)
    }

    pub fn exists(path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|metadata| {
            metadata.is_file() && !metadata.file_type().is_symlink() && metadata.len() > 0
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read one consistent snapshot without repeatedly competing with the importer.
    pub fn summary(&self) -> Result<IndexSummary> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction()?;
        let summary = IndexSummary {
            status: read_status(&transaction)?,
            last_backup: read_last_success_job(&transaction, "backup")?,
            latest_backup: read_latest_job(&transaction, "backup")?,
            running_jobs: read_running_jobs(&transaction)?,
            jobs: read_recent_jobs(&transaction, 10)?,
            estimated_backup_seconds: read_estimated_backup_seconds(&transaction, 5)?,
        };
        transaction.commit()?;
        Ok(summary)
    }

    pub async fn refresh<B: Backend + ?Sized>(&self, backend: &B) -> Result<RefreshStats> {
        self.upgrade_storage().await?;
        let identity = backend.repository_identity().await?;
        validate_repository_identity(&identity)?;
        let (generation, rebuild) = self.mark_refresh_started(&identity)?;
        let live = backend.list_snapshots().await?;
        if rebuild {
            self.clear_archives()?;
        } else {
            self.remove_incomplete_archives()?;
        }
        let existing = archive_ids(&self.connect()?)?;
        let live_ids: HashMap<_, _> = live
            .iter()
            .map(|snapshot| (snapshot.name.as_str(), snapshot.id.as_str()))
            .collect();
        let stale: Vec<_> = existing
            .iter()
            .filter(|(name, _)| !live_ids.contains_key(name.as_str()))
            .map(|(name, _)| name.clone())
            .collect();
        let removed = existing
            .iter()
            .filter(|(name, id)| live_ids.get(name.as_str()).copied() != Some(id.as_str()))
            .count() as u64;

        let mut archives_added = 0;
        let mut files_added = 0;
        let mut imported_archives = Vec::new();
        for snapshot in live
            .iter()
            .filter(|snapshot| existing.get(&snapshot.name) != Some(&snapshot.id))
        {
            if existing.contains_key(&snapshot.name) {
                self.remove_archive(&snapshot.name)?;
            }
            let archive_id = insert_archive(&self.connect()?, snapshot)?;
            let import_result: Result<u64> = async {
                let mut connection = self.connect()?;
                connection.pragma_update(None, "cache_spill", false)?;
                let page_size: u64 = connection.pragma_query_value(None, "page_size", |r| r.get(0))?;
                let pages: u64 = connection.pragma_query_value(None, "page_count", |r| r.get(0))?;
                ensure!(pages <= self.max_bytes / page_size,
                    "index size budget reached; run 'boxup index compact' or increase index.max_bytes");
                connection.pragma_update(None, "max_page_count", self.max_bytes / page_size)?;
                let mut importer = tree::Importer::new();
                importer.begin_archive(&connection, archive_id)?;
                let mut stream = backend.list_files(&snapshot.name, None).await?;
                let mut batch = Vec::with_capacity(INDEX_WRITE_BATCH_SIZE);
                let mut imported = 0;
                while let Some(item) = stream.try_next().await? {
                    batch.push(item);
                    if batch.len() == INDEX_WRITE_BATCH_SIZE {
                        Self::insert_batch(&mut connection, &mut importer, &batch)?;
                        imported += batch.len() as u64;
                        batch.clear();
                    }
                }
                if !batch.is_empty() {
                    Self::insert_batch(&mut connection, &mut importer, &batch)?;
                    imported += batch.len() as u64;
                }
                Ok(imported)
            }
            .await;
            match import_result {
                Ok(imported) => {
                    self.mark_archive_complete(archive_id)?;
                    files_added += imported;
                }
                Err(error) => {
                    self.remove_archive(&snapshot.name)?;
                    return Err(error);
                }
            }
            archives_added += 1;
            imported_archives.push(snapshot.name.as_str());
        }
        let completed_identity = match backend.repository_identity().await {
            Ok(identity) => identity,
            Err(error) => {
                for name in imported_archives {
                    self.remove_archive(name)?;
                }
                return Err(error);
            }
        };
        if let Err(error) = validate_repository_identity(&completed_identity) {
            for name in imported_archives {
                self.remove_archive(name)?;
            }
            return Err(error);
        }
        if completed_identity != identity {
            for name in imported_archives {
                self.remove_archive(name)?;
            }
            anyhow::bail!("repository identity changed during index refresh");
        }
        let generation = generation
            .checked_add(1)
            .context("index refresh generation overflow")?;
        for name in &stale {
            self.remove_archive(name)?;
        }
        let mut connection = self.connect()?;
        let transaction = connection.transaction()?;
        transaction.execute(
            "INSERT INTO index_meta(
                singleton, schema_version, repository_id, repository_location,
                refresh_generation, refreshed_at, complete
             ) VALUES (1, ?1, ?2, ?3, ?4, ?5, 1)
             ON CONFLICT(singleton) DO UPDATE SET
               schema_version = excluded.schema_version,
               repository_id = excluded.repository_id,
               repository_location = excluded.repository_location,
               refresh_generation = excluded.refresh_generation,
               refreshed_at = excluded.refreshed_at,
               complete = excluded.complete",
            params![
                transaction.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
                identity.id,
                identity.location,
                generation,
                utc_now().to_rfc3339()
            ],
        )?;
        transaction.execute(
            "DELETE FROM jobs WHERE state != 'running' AND finished_at < ?1
             AND id NOT IN (SELECT id FROM jobs ORDER BY id DESC LIMIT 1000)
             AND id NOT IN (SELECT j.id FROM jobs j WHERE j.state='succeeded'
                 AND j.finished_at=(SELECT max(k.finished_at) FROM jobs k WHERE k.kind=j.kind AND k.state='succeeded'))",
            [(utc_now() - chrono::Duration::days(365)).to_rfc3339()],
        )?;
        transaction.commit()?;
        if archives_added > 0 || removed > 0 {
            // Bound planner maintenance to avoid a full scan of a large cache.
            connection.execute_batch("PRAGMA analysis_limit=1000; ANALYZE;")?;
        }
        Ok(RefreshStats {
            archives_added,
            archives_removed: removed,
            files_added,
        })
    }

    pub fn snapshots(&self) -> Result<Vec<Snapshot>> {
        read_snapshots(&self.connect()?)
    }

    fn with_usable_cache<T>(
        &self,
        repository_location: &str,
        _max_age: Duration,
        read: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction()?;
        let status = read_status(&transaction)?;
        ensure!(
            status.repository_location.as_deref() == Some(repository_location)
                && status.is_browsable(),
            "browse index is incomplete, mismatched, or has an invalid timestamp"
        );
        let result = read(&transaction)?;
        transaction.commit()?;
        Ok(result)
    }

    pub fn cached_snapshots(&self, repository: &str, max_age: Duration) -> Result<Vec<Snapshot>> {
        self.with_usable_cache(repository, max_age, read_snapshots)
    }

    pub fn cached_directory_page(
        &self,
        repository: &str,
        max_age: Duration,
        snapshot: &str,
        parent: &str,
        page: std::ops::Range<usize>,
    ) -> Result<(Vec<ArchiveItem>, usize)> {
        ensure!(page.start <= page.end, "invalid browse page");
        self.with_usable_cache(repository, max_age, |connection| {
            match tree::archive_id(connection, snapshot, false)? {
                Some(archive) => tree::directory(connection, archive, parent, Some(page)),
                None => Ok((Vec::new(), 0)),
            }
        })
    }

    pub fn status(&self) -> Result<IndexStatus> {
        read_status(&self.connect()?)
    }

    pub fn is_usable(&self, repository_location: &str, max_age: Duration) -> Result<bool> {
        let status = self.status()?;
        Ok(status.is_complete()
            && status.repository_location.as_deref() == Some(repository_location)
            && status.is_fresh(max_age)?)
    }

    pub fn is_complete(&self) -> Result<bool> {
        Ok(self.status()?.is_complete())
    }

    pub fn is_fresh(&self, max_age: Duration) -> Result<bool> {
        self.status()?.is_fresh(max_age)
    }

    pub fn is_complete_for(&self, repository: &RepositoryIdentity) -> Result<bool> {
        let status = self.status()?;
        Ok(status.is_complete() && status.matches_repository(repository))
    }

    pub async fn is_usable_for_live_repository<B: Backend + ?Sized>(
        &self,
        backend: &B,
        max_age: Duration,
    ) -> Result<bool> {
        let repository = backend.repository_identity().await?;
        validate_repository_identity(&repository)?;
        let status = self.status()?;
        Ok(status.is_complete()
            && status.matches_repository(&repository)
            && status.is_fresh(max_age)?)
    }

    pub fn list_files(&self, snapshot: &str, prefix: Option<&str>) -> Result<Vec<ArchiveItem>> {
        let mut items = Vec::new();
        self.visit_files(snapshot, prefix, |item| {
            items.push(item);
            Ok(())
        })?;
        Ok(items)
    }

    pub fn visit_files(
        &self,
        snapshot: &str,
        prefix: Option<&str>,
        visit: impl FnMut(ArchiveItem) -> Result<()>,
    ) -> Result<()> {
        let connection = self.connect()?;
        match tree::archive_id(&connection, snapshot, false)? {
            Some(archive) => tree::visit(&connection, archive, prefix, visit),
            None => Ok(()),
        }
    }

    pub fn directory_entries(&self, snapshot: &str, parent: &str) -> Result<Vec<ArchiveItem>> {
        let connection = self.connect()?;
        match tree::archive_id(&connection, snapshot, false)? {
            Some(archive) => Ok(tree::directory(&connection, archive, parent, None)?.0),
            None => Ok(Vec::new()),
        }
    }

    pub fn search(&self, query: &str, all_snapshots: bool) -> Result<Vec<SearchResult>> {
        let query = query.trim();
        ensure!(!query.is_empty(), "search query cannot be empty");
        let connection = self.connect()?;
        let latest = if all_snapshots {
            None
        } else {
            newest_archive(&connection)?
        };
        self.search_in_snapshot(query, latest.as_deref())
    }

    pub fn search_snapshot(&self, query: &str, snapshot: &str) -> Result<Vec<SearchResult>> {
        let query = query.trim();
        ensure!(!query.is_empty(), "search query cannot be empty");
        self.search_in_snapshot(query, Some(snapshot))
    }

    fn search_in_snapshot(&self, query: &str, snapshot: Option<&str>) -> Result<Vec<SearchResult>> {
        let connection = self.connect()?;
        let archives = search_archives(&connection, snapshot)?;
        Ok(tree::search(
            &connection,
            query,
            &archives,
            0..CLI_SEARCH_LIMIT,
            CLI_SEARCH_LIMIT,
        )?
        .0)
    }

    pub fn start_job(&self, kind: &str) -> Result<i64> {
        let connection = self.connect()?;
        let now = utc_now().to_rfc3339();
        connection.execute(
            "INSERT INTO jobs(kind, state, started_at, updated_at)
             VALUES (?1, 'running', ?2, ?2)",
            params![kind, now],
        )?;
        Ok(connection.last_insert_rowid())
    }

    pub fn update_job_progress(&self, id: i64, progress: &BackupProgress) -> Result<()> {
        let connection = self.connect()?;
        connection.execute(
            "UPDATE jobs SET phase = ?1, updated_at = ?2, files = ?3,
                 original_bytes = ?4, compressed_bytes = ?5, deduplicated_bytes = ?6
             WHERE id = ?7 AND state = 'running'",
            params![
                progress.phase.as_str(),
                utc_now().to_rfc3339(),
                sqlite_u64(progress.files)?,
                sqlite_u64(progress.original_bytes)?,
                sqlite_u64(progress.compressed_bytes)?,
                sqlite_u64(progress.deduplicated_bytes)?,
                id,
            ],
        )?;
        Ok(())
    }

    pub fn set_job_archive(
        &self,
        id: i64,
        name: &str,
        archive_id: &str,
        stats_recorded: bool,
    ) -> Result<()> {
        let connection = self.connect()?;
        connection.execute(
            "UPDATE jobs SET archive_name = ?1, archive_id = ?2, updated_at = ?3,
                 stats_recorded = ?4
             WHERE id = ?5 AND state = 'running'",
            params![name, archive_id, utc_now().to_rfc3339(), stats_recorded, id],
        )?;
        Ok(())
    }

    pub fn finish_job(&self, id: i64, success: bool, message: Option<&str>) -> Result<()> {
        let connection = self.connect()?;
        connection.execute(
            "UPDATE jobs SET state = ?1, finished_at = ?2, updated_at = ?2, message = ?3
             WHERE id = ?4",
            params![
                if success { "succeeded" } else { "failed" },
                utc_now().to_rfc3339(),
                message,
                id
            ],
        )?;
        Ok(())
    }

    pub fn recent_jobs(&self, limit: u32) -> Result<Vec<JobRecord>> {
        read_recent_jobs(&self.connect()?, limit)
    }

    /// Forget a job that was stopped on purpose rather than failed, such as
    /// one interrupted by a pause. Finished jobs are never removed.
    pub fn discard_running_job(&self, id: i64) -> Result<()> {
        self.connect()?.execute(
            "DELETE FROM jobs WHERE id = ?1 AND state = 'running'",
            params![id],
        )?;
        Ok(())
    }

    pub fn last_success_job(&self, kind: &str) -> Result<Option<JobRecord>> {
        read_last_success_job(&self.connect()?, kind)
    }

    pub fn latest_job(&self, kind: &str) -> Result<Option<JobRecord>> {
        read_latest_job(&self.connect()?, kind)
    }

    pub fn running_jobs(&self) -> Result<Vec<JobRecord>> {
        read_running_jobs(&self.connect()?)
    }

    pub fn estimated_backup_seconds(&self, limit: u32) -> Result<Option<u64>> {
        read_estimated_backup_seconds(&self.connect()?, limit)
    }

    pub fn last_success(&self, kind: &str) -> Result<Option<DateTime<Utc>>> {
        let connection = self.connect()?;
        let value: Option<String> = connection
            .query_row(
                "SELECT finished_at FROM jobs WHERE kind = ?1 AND state = 'succeeded'
                 ORDER BY finished_at DESC LIMIT 1",
                [kind],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        value.map(|value| parse_datetime(&value)).transpose()
    }

    fn connect(&self) -> Result<Connection> {
        let connection = if self.read_only {
            Connection::open_with_flags(
                &self.path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
        } else {
            Connection::open(&self.path)
        }
        .with_context(|| format!("failed to open index {}", self.path.display()))?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.busy_timeout(if self.read_only {
            Duration::from_millis(250)
        } else {
            Duration::from_secs(10)
        })?;
        Ok(connection)
    }

    fn mark_refresh_started(&self, identity: &RepositoryIdentity) -> Result<(u64, bool)> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction()?;
        let previous = transaction
            .query_row(
                "SELECT repository_id, refresh_generation, refreshed_at, complete
                  FROM index_meta WHERE singleton = 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        nonnegative_u64(row.get(1)?, 1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, i64>(3)? == 1,
                    ))
                },
            )
            .optional()?;
        let same_repository = previous
            .as_ref()
            .and_then(|(repository_id, _, _, _)| repository_id.as_deref())
            == Some(identity.id.as_str());
        let rebuild = !same_repository;
        let generation = previous
            .as_ref()
            .filter(|_| same_repository)
            .map_or(0, |(_, generation, _, _)| *generation);
        let refreshed_at = previous
            .as_ref()
            .filter(|_| same_repository)
            .and_then(|(_, _, refreshed_at, _)| refreshed_at.as_deref());
        transaction.execute(
            "INSERT INTO index_meta(
                singleton, schema_version, repository_id, repository_location,
                refresh_generation, refreshed_at, complete
             ) VALUES (1, ?1, ?2, ?3, ?4, ?5, 0)
             ON CONFLICT(singleton) DO UPDATE SET
               schema_version = excluded.schema_version,
               repository_id = excluded.repository_id,
               repository_location = excluded.repository_location,
               refresh_generation = excluded.refresh_generation,
               refreshed_at = excluded.refreshed_at,
               complete = excluded.complete",
            params![
                transaction.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
                identity.id,
                identity.location,
                generation,
                refreshed_at
            ],
        )?;
        transaction.commit()?;
        Ok((generation, rebuild))
    }

    fn insert_batch(
        connection: &mut Connection,
        importer: &mut tree::Importer,
        items: &[ArchiveItem],
    ) -> Result<()> {
        if let Some(parent) = connection.path().and_then(|p| Path::new(p).parent()) {
            let space = nix::sys::statvfs::statvfs(parent)?;
            ensure!(
                space
                    .blocks_available()
                    .saturating_mul(space.fragment_size())
                    >= 256 * 1024 * 1024,
                "index import stopped: less than 256 MiB free space remains"
            );
        }
        let transaction = connection.transaction()?;
        importer.insert(&transaction, items)?;
        transaction.commit()?;
        Ok(())
    }

    fn mark_archive_complete(&self, archive_id: i64) -> Result<()> {
        let connection = self.connect()?;
        let updated = connection.execute(
            "UPDATE archives SET complete = 1 WHERE id = ?1 AND complete = 0",
            [archive_id],
        )?;
        ensure!(updated == 1, "failed to mark imported archive complete");
        Ok(())
    }

    fn remove_incomplete_archives(&self) -> Result<()> {
        let connection = self.connect()?;
        let mut statement = connection.prepare("SELECT name FROM archives WHERE complete = 0")?;
        let names = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        drop(connection);
        for name in names {
            self.remove_archive(&name)?;
        }
        Ok(())
    }

    fn remove_archive(&self, name: &str) -> Result<()> {
        let mut connection = self.connect()?;
        match tree::archive_id(&connection, name, false)? {
            Some(archive) => tree::remove_archive(&mut connection, archive),
            None => Ok(()),
        }
    }

    fn clear_archives(&self) -> Result<()> {
        tree::clear(&mut self.connect()?)
    }

    /// Whether the next refresh converts an older storage format.
    pub fn needs_storage_upgrade(&self) -> Result<bool> {
        let version: u32 = self
            .connect()?
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        Ok(CONVERTIBLE_SCHEMA_VERSIONS.contains(&version))
    }

    /// Convert an older storage format before refreshing. The caller holds
    /// the profile's exclusive lock; the original stays in place until the
    /// conversion is complete, and dropping the refresh cancels it. When the
    /// conversion fails, an empty index in the current format replaces the
    /// cache, so the refresh rebuilds it from the repository instead of
    /// failing again on every run.
    async fn upgrade_storage(&self) -> Result<()> {
        if !self.needs_storage_upgrade()? {
            return Ok(());
        }
        tracing::info!("Converting the browse index to the deduplicated storage format");
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _cancel_on_drop = CancelOnDrop(cancelled.clone());
        let path = self.path.clone();
        let worker_cancel = cancelled.clone();
        let converted =
            tokio::task::spawn_blocking(move || Self::compact_with_cancel(&path, &worker_cancel))
                .await
                .context("index conversion worker failed")?;
        match converted {
            Ok(stats) => {
                tracing::info!(
                    before_bytes = stats.before_bytes,
                    after_bytes = stats.after_bytes,
                    "Converted the browse index"
                );
                Ok(())
            }
            Err(error) if cancelled.load(std::sync::atomic::Ordering::Relaxed) => Err(error),
            Err(error) => {
                tracing::warn!(
                    "Converting the browse index failed; rebuilding it from the repository: {error:#}"
                );
                let path = self.path.clone();
                tokio::task::spawn_blocking(move || Self::replace_with_empty(&path))
                    .await
                    .context("index reset worker failed")?
            }
        }
    }
}

/// Stops a blocking index conversion when its future is dropped.
struct CancelOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefreshStats {
    pub archives_added: u64,
    pub archives_removed: u64,
    pub files_added: u64,
}

#[derive(Debug, Clone, Default, serde::Serialize, PartialEq, Eq)]
pub struct IndexStatus {
    pub schema_version: u32,
    pub repository_id: Option<String>,
    pub repository_location: Option<String>,
    pub refresh_generation: u64,
    pub refreshed_at: Option<DateTime<Utc>>,
    pub complete: bool,
    pub database_bytes: u64,
    pub reusable_bytes: u64,
}

impl IndexStatus {
    /// Historical cache usability does not assert that the remote archive set is current.
    pub fn is_browsable(&self) -> bool {
        self.is_complete() && self.refreshed_at.is_some_and(|time| time <= utc_now())
    }

    pub fn is_complete(&self) -> bool {
        self.schema_version == INDEX_SCHEMA_VERSION && self.has_complete_metadata()
    }

    /// Completeness apart from the storage format, which a conversion keeps.
    fn has_complete_metadata(&self) -> bool {
        self.complete
            && self.refresh_generation > 0
            && self.refreshed_at.is_some()
            && self
                .repository_id
                .as_deref()
                .is_some_and(valid_repository_id)
            && self
                .repository_location
                .as_deref()
                .is_some_and(|value| !value.is_empty() && !value.chars().any(char::is_control))
    }

    pub fn is_fresh(&self, max_age: Duration) -> Result<bool> {
        if !self.is_complete() {
            return Ok(false);
        }
        let refreshed_at = self.refreshed_at.expect("complete status has a timestamp");
        let age = utc_now().signed_duration_since(refreshed_at);
        Ok(age >= chrono::Duration::zero() && age <= chrono::Duration::from_std(max_age)?)
    }

    pub fn matches_repository(&self, repository: &RepositoryIdentity) -> bool {
        self.repository_id.as_deref() == Some(repository.id.as_str())
            && self.repository_location.as_deref() == Some(repository.location.as_str())
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SearchResult {
    pub snapshot: String,
    pub path: String,
    pub kind: FileType,
    pub size: u64,
    pub mtime: Option<DateTime<Utc>>,
}

fn read_snapshots(connection: &Connection) -> Result<Vec<Snapshot>> {
    let mut statement = connection.prepare(
        "SELECT borg_id, name, start, end, hostname, username
         FROM archives ORDER BY start DESC",
    )?;
    let rows = statement.query_map([], snapshot_from_row)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

fn read_status(connection: &Connection) -> Result<IndexStatus> {
    let row = connection
        .query_row(
            "SELECT schema_version, repository_id, repository_location,
                    refresh_generation, refreshed_at, complete
              FROM index_meta WHERE singleton = 1",
            [],
            |row| {
                let refreshed_at = row
                    .get::<_, Option<String>>(4)?
                    .map(|value| parse_time(value, 4))
                    .transpose()?;
                Ok(IndexStatus {
                    schema_version: nonnegative_u32(row.get(0)?, 0)?,
                    repository_id: row.get(1)?,
                    repository_location: row.get(2)?,
                    refresh_generation: nonnegative_u64(row.get(3)?, 3)?,
                    refreshed_at,
                    complete: row.get::<_, i64>(5)? == 1,
                    database_bytes: 0,
                    reusable_bytes: 0,
                })
            },
        )
        .optional()?;
    let mut status = row.unwrap_or_default();
    let page_size: u64 = connection.pragma_query_value(None, "page_size", |r| r.get(0))?;
    let pages: u64 = connection.pragma_query_value(None, "page_count", |r| r.get(0))?;
    let free_pages: u64 = connection.pragma_query_value(None, "freelist_count", |r| r.get(0))?;
    status.database_bytes = pages.saturating_mul(page_size);
    status.reusable_bytes = free_pages.saturating_mul(page_size);
    Ok(status)
}

fn read_last_success_job(connection: &Connection, kind: &str) -> Result<Option<JobRecord>> {
    let columns = if jobs_have_progress_columns(connection)? {
        "phase, updated_at, files, original_bytes, compressed_bytes,
         deduplicated_bytes, archive_name, archive_id, stats_recorded"
    } else {
        "NULL, NULL, 0, 0, 0, 0, NULL, NULL, 0"
    };
    connection
        .query_row(
            &format!(
                "SELECT id, kind, state, started_at, finished_at, message, {columns}
             FROM jobs WHERE kind = ?1 AND state = 'succeeded'
             ORDER BY finished_at DESC LIMIT 1"
            ),
            [kind],
            job_from_row,
        )
        .optional()
        .map_err(Into::into)
}

fn read_latest_job(connection: &Connection, kind: &str) -> Result<Option<JobRecord>> {
    let columns = if jobs_have_progress_columns(connection)? {
        "phase, updated_at, files, original_bytes, compressed_bytes,
         deduplicated_bytes, archive_name, archive_id, stats_recorded"
    } else {
        "NULL, NULL, 0, 0, 0, 0, NULL, NULL, 0"
    };
    connection
        .query_row(
            &format!(
                "SELECT id, kind, state, started_at, finished_at, message, {columns}
                 FROM jobs WHERE kind = ?1 ORDER BY id DESC LIMIT 1"
            ),
            [kind],
            job_from_row,
        )
        .optional()
        .map_err(Into::into)
}

fn read_running_jobs(connection: &Connection) -> Result<Vec<JobRecord>> {
    let columns = if jobs_have_progress_columns(connection)? {
        "phase, updated_at, files, original_bytes, compressed_bytes,
         deduplicated_bytes, archive_name, archive_id, stats_recorded"
    } else {
        "NULL, NULL, 0, 0, 0, 0, NULL, NULL, 0"
    };
    let mut statement = connection.prepare(&format!(
        "SELECT id, kind, state, started_at, finished_at, message, {columns}
         FROM jobs WHERE state = 'running' ORDER BY id DESC"
    ))?;
    let rows = statement.query_map([], job_from_row)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

fn read_recent_jobs(connection: &Connection, limit: u32) -> Result<Vec<JobRecord>> {
    let columns = if jobs_have_progress_columns(connection)? {
        "phase, updated_at, files, original_bytes, compressed_bytes,
         deduplicated_bytes, archive_name, archive_id, stats_recorded"
    } else {
        "NULL, NULL, 0, 0, 0, 0, NULL, NULL, 0"
    };
    let mut statement = connection.prepare(&format!(
        "SELECT id, kind, state, started_at, finished_at, message, {columns}
         FROM jobs ORDER BY id DESC LIMIT ?1"
    ))?;
    let rows = statement.query_map([limit], job_from_row)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

fn read_estimated_backup_seconds(connection: &Connection, limit: u32) -> Result<Option<u64>> {
    let mut statement = connection.prepare(
        "SELECT started_at, finished_at FROM jobs
         WHERE kind = 'backup' AND state = 'succeeded' AND finished_at IS NOT NULL
         ORDER BY finished_at DESC LIMIT ?1",
    )?;
    let rows = statement.query_map([limit], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut durations = Vec::new();
    for row in rows {
        let (started, finished) = row?;
        let seconds = parse_datetime(&finished)?
            .signed_duration_since(parse_datetime(&started)?)
            .num_seconds();
        if (1..=7 * 24 * 60 * 60).contains(&seconds) {
            durations.push(seconds as u64);
        }
    }
    if durations.len() < 3 {
        return Ok(None);
    }
    durations.sort_unstable();
    let middle = durations.len() / 2;
    let median = if durations.len() % 2 == 0 {
        durations[middle - 1]
            .checked_add(durations[middle])
            .context("backup duration estimate overflow")?
            / 2
    } else {
        durations[middle]
    };
    Ok(Some(median))
}

fn initialize(connection: &Connection) -> Result<()> {
    let version: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        version <= INDEX_SCHEMA_VERSION,
        "index schema version {version} is newer than supported version {INDEX_SCHEMA_VERSION}"
    );
    if version == INDEX_SCHEMA_VERSION || CONVERTIBLE_SCHEMA_VERSIONS.contains(&version) {
        return Ok(());
    }
    let tables: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table'",
        [],
        |row| row.get(0),
    )?;
    if tables == 0 {
        tree::initialize(connection)
    } else {
        // Never rewrite a potentially huge cache during a backup or status call.
        // The next index refresh converts the migrated legacy schema.
        initialize_legacy(connection)
    }
}

fn initialize_legacy(connection: &Connection) -> Result<()> {
    let existing_version: u32 =
        connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        existing_version <= LEGACY_SCHEMA_VERSION,
        "index schema version {existing_version} is newer than supported version {LEGACY_SCHEMA_VERSION}"
    );
    if existing_version == LEGACY_SCHEMA_VERSION {
        return Ok(());
    }
    let transaction = connection.unchecked_transaction()?;
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS archives (
            id INTEGER PRIMARY KEY,
            borg_id TEXT NOT NULL,
            name TEXT NOT NULL UNIQUE,
            start TEXT NOT NULL,
            end TEXT,
            hostname TEXT,
            username TEXT,
            complete INTEGER NOT NULL DEFAULT 0 CHECK(complete IN (0, 1))
        );
        CREATE TABLE IF NOT EXISTS files (
            id INTEGER PRIMARY KEY,
            archive_id INTEGER NOT NULL REFERENCES archives(id) ON DELETE CASCADE,
            path TEXT NOT NULL,
            parent TEXT NOT NULL,
            name TEXT NOT NULL,
            type TEXT NOT NULL,
            size INTEGER NOT NULL,
            mtime TEXT,
            mode TEXT,
            uid INTEGER,
            gid INTEGER,
            user_name TEXT,
            group_name TEXT,
            link_target TEXT,
            health TEXT,
            UNIQUE(archive_id, path)
        );
        CREATE INDEX IF NOT EXISTS files_archive_parent ON files(archive_id, parent, name);
        CREATE INDEX IF NOT EXISTS files_archive_path ON files(archive_id, path);
        CREATE INDEX IF NOT EXISTS archives_start ON archives(start DESC);
        CREATE TABLE IF NOT EXISTS index_meta (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
            schema_version INTEGER NOT NULL,
            repository_id TEXT,
            repository_location TEXT,
            refresh_generation INTEGER NOT NULL,
            refreshed_at TEXT,
            complete INTEGER NOT NULL CHECK(complete IN (0, 1))
        );
        CREATE TABLE IF NOT EXISTS jobs (
            id INTEGER PRIMARY KEY,
            kind TEXT NOT NULL,
            state TEXT NOT NULL CHECK(state IN ('running', 'succeeded', 'failed')),
            started_at TEXT NOT NULL,
            finished_at TEXT,
            message TEXT,
            phase TEXT,
            updated_at TEXT,
            files INTEGER NOT NULL DEFAULT 0,
            original_bytes INTEGER NOT NULL DEFAULT 0,
            compressed_bytes INTEGER NOT NULL DEFAULT 0,
            deduplicated_bytes INTEGER NOT NULL DEFAULT 0,
            archive_name TEXT,
            archive_id TEXT,
            stats_recorded INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS jobs_kind_finished ON jobs(kind, finished_at DESC);
        CREATE VIRTUAL TABLE IF NOT EXISTS files_fts USING fts5(
            path, content='files', content_rowid='id', tokenize='trigram'
        );
        CREATE TRIGGER IF NOT EXISTS files_ai AFTER INSERT ON files BEGIN
            INSERT INTO files_fts(rowid, path) VALUES (new.id, new.path);
        END;
        CREATE TRIGGER IF NOT EXISTS files_ad AFTER DELETE ON files BEGIN
            INSERT INTO files_fts(files_fts, rowid, path) VALUES ('delete', old.id, old.path);
        END;
        CREATE TRIGGER IF NOT EXISTS files_au AFTER UPDATE ON files BEGIN
            INSERT INTO files_fts(files_fts, rowid, path) VALUES ('delete', old.id, old.path);
            INSERT INTO files_fts(rowid, path) VALUES (new.id, new.path);
        END;",
    )?;
    if !table_has_column(&transaction, "index_meta", "schema_version")? {
        transaction.execute(
            "ALTER TABLE index_meta ADD COLUMN schema_version INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }
    if !table_has_column(&transaction, "index_meta", "refresh_generation")? {
        transaction.execute(
            "ALTER TABLE index_meta ADD COLUMN refresh_generation INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    if !table_has_column(&transaction, "archives", "complete")? {
        transaction.execute(
            "ALTER TABLE archives ADD COLUMN complete INTEGER NOT NULL DEFAULT 0 CHECK(complete IN (0, 1))",
            [],
        )?;
        transaction.execute(
            "UPDATE archives SET complete = 1
             WHERE EXISTS (
                 SELECT 1 FROM index_meta WHERE singleton = 1 AND complete = 1
             )",
            [],
        )?;
    }
    for (column, definition) in [
        ("phase", "TEXT"),
        ("updated_at", "TEXT"),
        ("files", "INTEGER NOT NULL DEFAULT 0"),
        ("original_bytes", "INTEGER NOT NULL DEFAULT 0"),
        ("compressed_bytes", "INTEGER NOT NULL DEFAULT 0"),
        ("deduplicated_bytes", "INTEGER NOT NULL DEFAULT 0"),
        ("archive_name", "TEXT"),
        ("archive_id", "TEXT"),
        ("stats_recorded", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !table_has_column(&transaction, "jobs", column)? {
            transaction.execute(
                &format!("ALTER TABLE jobs ADD COLUMN {column} {definition}"),
                [],
            )?;
        }
    }
    transaction.execute(
        "INSERT OR IGNORE INTO index_meta(
            singleton, schema_version, repository_id, repository_location,
            refresh_generation, refreshed_at, complete
         ) VALUES (1, ?1, NULL, NULL, 0, NULL, 0)",
        [LEGACY_SCHEMA_VERSION],
    )?;
    transaction.execute(
        "UPDATE index_meta SET schema_version = ?1 WHERE singleton = 1",
        [LEGACY_SCHEMA_VERSION],
    )?;
    transaction.pragma_update(None, "user_version", LEGACY_SCHEMA_VERSION)?;
    transaction.commit()?;
    Ok(())
}

fn table_has_column(connection: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
    for candidate in columns {
        if candidate? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn jobs_have_progress_columns(connection: &Connection) -> Result<bool> {
    for column in [
        "phase",
        "updated_at",
        "files",
        "original_bytes",
        "compressed_bytes",
        "deduplicated_bytes",
        "archive_name",
        "archive_id",
        "stats_recorded",
    ] {
        if !table_has_column(connection, "jobs", column)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn archive_ids(connection: &Connection) -> Result<HashMap<String, String>> {
    let mut statement =
        connection.prepare("SELECT name, borg_id FROM archives WHERE complete = 1")?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Name of the newest complete archive; ties go to the last name.
fn newest_archive(connection: &Connection) -> Result<Option<String>> {
    connection
        .query_row(
            "SELECT name FROM archives WHERE complete = 1 ORDER BY start DESC, name DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
}

/// Complete archives to search, newest first: one named archive, or all.
fn search_archives(
    connection: &Connection,
    snapshot: Option<&str>,
) -> Result<Vec<tree::SearchArchive>> {
    let mut statement = connection.prepare(
        "SELECT id, name FROM archives WHERE complete = 1 AND (?1 IS NULL OR name = ?1)
         ORDER BY start DESC, name",
    )?;
    let rows = statement.query_map([snapshot], |row| {
        Ok(tree::SearchArchive {
            id: row.get(0)?,
            name: row.get(1)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

fn insert_archive(connection: &Connection, snapshot: &Snapshot) -> Result<i64> {
    connection.execute(
        "INSERT INTO archives(borg_id, name, start, end, hostname, username)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            snapshot.id,
            snapshot.name,
            snapshot.start.to_rfc3339(),
            snapshot.end.map(|value| value.to_rfc3339()),
            snapshot.hostname,
            snapshot.username
        ],
    )?;
    Ok(connection.last_insert_rowid())
}

fn parse_file_type(value: &str) -> FileType {
    FileType::from_borg(value)
}

fn snapshot_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Snapshot> {
    Ok(Snapshot {
        id: row.get(0)?,
        name: row.get(1)?,
        start: parse_time(row.get::<_, String>(2)?, 2)?,
        end: row
            .get::<_, Option<String>>(3)?
            .map(|value| parse_time(value, 3))
            .transpose()?,
        hostname: row.get(4)?,
        username: row.get(5)?,
    })
}

fn job_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<JobRecord> {
    let state: String = row.get(2)?;
    Ok(JobRecord {
        id: row.get(0)?,
        kind: row.get(1)?,
        state: match state.as_str() {
            "succeeded" => JobState::Succeeded,
            "failed" => JobState::Failed,
            _ => JobState::Running,
        },
        started_at: parse_time(row.get::<_, String>(3)?, 3)?,
        finished_at: row
            .get::<_, Option<String>>(4)?
            .map(|value| parse_time(value, 4))
            .transpose()?,
        message: row.get(5)?,
        phase: row.get(6)?,
        updated_at: row
            .get::<_, Option<String>>(7)?
            .map(|value| parse_time(value, 7))
            .transpose()?,
        files: nonnegative_u64(row.get(8)?, 8)?,
        original_bytes: nonnegative_u64(row.get(9)?, 9)?,
        compressed_bytes: nonnegative_u64(row.get(10)?, 10)?,
        deduplicated_bytes: nonnegative_u64(row.get(11)?, 11)?,
        archive_name: row.get(12)?,
        archive_id: row.get(13)?,
        stats_recorded: row.get::<_, i64>(14)? == 1,
    })
}

fn valid_repository_id(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn validate_repository_identity(identity: &RepositoryIdentity) -> Result<()> {
    ensure!(
        valid_repository_id(&identity.id),
        "invalid repository identity"
    );
    ensure!(
        !identity.location.is_empty() && !identity.location.chars().any(char::is_control),
        "invalid repository location"
    );
    Ok(())
}

fn nonnegative_u32(value: i64, column: usize) -> rusqlite::Result<u32> {
    u32::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}

fn nonnegative_u64(value: i64, column: usize) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}

fn sqlite_u64(value: u64) -> Result<i64> {
    i64::try_from(value).context("backup progress exceeds SQLite integer range")
}

fn parse_time(value: String, column: usize) -> rusqlite::Result<DateTime<Utc>> {
    parse_datetime(&value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Text, error.into())
    })
}

fn parse_datetime(value: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(value)?.with_timezone(&Utc))
}

fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn historical_cache_remains_browsable_but_is_not_fresh() {
        let temp = tempfile::tempdir().unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        index.connect().unwrap().execute("UPDATE index_meta SET repository_id=?1,repository_location='/repo',refresh_generation=1,refreshed_at=?2,complete=1",
            params!["a".repeat(64), (utc_now()-chrono::Duration::days(90)).to_rfc3339()]).unwrap();
        assert!(index.status().unwrap().is_browsable());
        assert!(!index.is_fresh(Duration::from_secs(86400)).unwrap());
        assert!(
            index
                .cached_snapshots("/repo", Duration::from_secs(86400))
                .is_ok()
        );
        assert!(
            index
                .cached_snapshots("/other", Duration::from_secs(86400))
                .is_err()
        );
    }

    #[test]
    fn creates_fts_schema() {
        let temp = tempfile::tempdir().unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        assert!(index.snapshots().unwrap().is_empty());
        assert_eq!(
            index.status().unwrap(),
            IndexStatus {
                schema_version: INDEX_SCHEMA_VERSION,
                database_bytes: fs::metadata(index.path()).unwrap().len(),
                ..IndexStatus::default()
            }
        );
        assert!(!index.is_complete().unwrap());
        drop(index);
        assert!(
            Index::open_read_only(temp.path().join("index.sqlite3"))
                .unwrap()
                .snapshots()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn usability_requires_matching_complete_recent_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        let connection = index.connect().unwrap();
        connection
            .execute(
                "UPDATE index_meta SET
                   repository_id = ?1, repository_location = ?2,
                   refresh_generation = 1, refreshed_at = ?3, complete = 1",
                params!["a".repeat(64), "/repo", utc_now().to_rfc3339()],
            )
            .unwrap();
        assert!(index.is_usable("/repo", Duration::from_secs(60)).unwrap());
        assert!(!index.is_usable("/other", Duration::from_secs(60)).unwrap());

        connection
            .execute(
                "UPDATE index_meta SET refreshed_at = ?1",
                [(utc_now() - chrono::Duration::minutes(2)).to_rfc3339()],
            )
            .unwrap();
        assert!(!index.is_usable("/repo", Duration::from_secs(60)).unwrap());
        connection
            .execute("UPDATE index_meta SET complete = 0", [])
            .unwrap();
        assert!(!index.is_usable("/repo", Duration::from_secs(600)).unwrap());
    }

    #[test]
    fn cached_pages_are_bounded_and_refuse_an_incomplete_or_mismatched_index() {
        let temp = tempfile::tempdir().unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        let connection = index.connect().unwrap();
        connection
            .execute(
                "UPDATE index_meta SET repository_id = ?1, repository_location = '/repo',
             refresh_generation = 1, refreshed_at = ?2, complete = 1",
                params!["a".repeat(64), utc_now().to_rfc3339()],
            )
            .unwrap();
        let items: Vec<_> = (0..501)
            .map(|i| test_support::item(&format!("dir/file-{i:03}"), FileType::File, 1, 0))
            .collect();
        test_support::archive(&index, "test", 0, &items);
        let age = Duration::from_secs(60);
        let (entries, total) = index
            .cached_directory_page("/repo", age, "test", "dir", 400..600)
            .unwrap();
        assert_eq!(total, 501);
        assert_eq!(entries.len(), 101);
        assert_eq!(entries[0].path, "dir/file-400");
        assert_eq!(entries[100].path, "dir/file-500");
        assert!(
            index
                .cached_directory_page("/other", age, "test", "dir", 0..200)
                .is_err()
        );
        connection
            .execute("UPDATE index_meta SET complete = 0", [])
            .unwrap();
        assert!(
            index
                .cached_directory_page("/repo", age, "test", "dir", 0..200)
                .is_err()
        );
        assert!(index.cached_snapshots("/repo", age).is_err());
    }

    #[test]
    fn empty_or_symlink_database_is_not_reported_as_existing() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let empty = temp.path().join("empty.sqlite3");
        fs::write(&empty, []).unwrap();
        assert!(!Index::exists(&empty));

        let index_path = temp.path().join("index.sqlite3");
        Index::open(&index_path).unwrap();
        assert!(Index::exists(&index_path));
        let link = temp.path().join("index-link.sqlite3");
        symlink(&index_path, &link).unwrap();
        assert!(!Index::exists(&link));
    }

    #[test]
    fn completeness_can_be_bound_to_an_exact_repository_identity() {
        let temp = tempfile::tempdir().unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        let connection = index.connect().unwrap();
        connection
            .execute(
                "UPDATE index_meta SET
                   repository_id = ?1, repository_location = ?2,
                   refresh_generation = 7, refreshed_at = ?3, complete = 1",
                params!["a".repeat(64), "/repo", utc_now().to_rfc3339()],
            )
            .unwrap();
        let expected = RepositoryIdentity {
            id: "a".repeat(64),
            location: "/repo".into(),
        };
        let replacement = RepositoryIdentity {
            id: "b".repeat(64),
            location: "/repo".into(),
        };

        assert!(index.is_complete_for(&expected).unwrap());
        assert!(!index.is_complete_for(&replacement).unwrap());
        assert!(index.is_fresh(Duration::from_secs(60)).unwrap());
    }

    #[test]
    fn writable_open_migrates_pre_metadata_schema() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("index.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE index_meta (
                    singleton INTEGER PRIMARY KEY,
                    repository_id TEXT,
                    repository_location TEXT,
                    refreshed_at TEXT,
                    complete INTEGER NOT NULL
                 );
                 INSERT INTO index_meta VALUES (1, NULL, NULL, NULL, 0);",
            )
            .unwrap();
        drop(connection);

        let index = Index::open(&path).unwrap();
        let status = index.status().unwrap();
        assert_eq!(status.schema_version, LEGACY_SCHEMA_VERSION);
        assert_eq!(status.refresh_generation, 0);
        assert!(!status.complete);
    }

    #[test]
    fn migration_preserves_only_archives_from_a_complete_index() {
        for (globally_complete, expected_archive_complete) in [(0, 0), (1, 1)] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("index.sqlite3");
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(&format!(
                    "CREATE TABLE archives (
                        id INTEGER PRIMARY KEY,
                        borg_id TEXT NOT NULL,
                        name TEXT NOT NULL UNIQUE,
                        start TEXT NOT NULL,
                        end TEXT,
                        hostname TEXT,
                        username TEXT
                     );
                     INSERT INTO archives(borg_id, name, start)
                     VALUES ('{}', 'test-archive', '2026-01-01T00:00:00+00:00');
                     CREATE TABLE index_meta (
                        singleton INTEGER PRIMARY KEY,
                        schema_version INTEGER NOT NULL,
                        repository_id TEXT,
                        repository_location TEXT,
                        refresh_generation INTEGER NOT NULL,
                        refreshed_at TEXT,
                        complete INTEGER NOT NULL
                     );
                     INSERT INTO index_meta VALUES
                        (1, 2, '{}', '/repo', 1, '2026-01-01T00:00:00+00:00', {globally_complete});
                     PRAGMA user_version = 2;",
                    "b".repeat(64),
                    "a".repeat(64),
                ))
                .unwrap();
            drop(connection);

            let index = Index::open(&path).unwrap();
            let complete: i64 = index
                .connect()
                .unwrap()
                .query_row(
                    "SELECT complete FROM archives WHERE name = 'test-archive'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(complete, expected_archive_complete);
            assert_eq!(
                index.status().unwrap().schema_version,
                LEGACY_SCHEMA_VERSION
            );
        }
    }

    #[test]
    fn read_only_status_accepts_legacy_job_rows_until_writable_migration() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("index.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE jobs (
                    id INTEGER PRIMARY KEY,
                    kind TEXT NOT NULL,
                    state TEXT NOT NULL,
                    started_at TEXT NOT NULL,
                    finished_at TEXT,
                    message TEXT
                 );
                 INSERT INTO jobs(kind, state, started_at, finished_at)
                 VALUES ('backup', 'succeeded',
                         '2026-01-01T00:00:00+00:00', '2026-01-01T00:01:00+00:00');
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        drop(connection);

        let index = Index::open_read_only(&path).unwrap();
        let job = index.last_success_job("backup").unwrap().unwrap();
        assert_eq!(job.kind, "backup");
        assert!(!job.stats_recorded);
        assert_eq!(job.original_bytes, 0);
    }

    #[test]
    fn historical_estimate_uses_median_successful_backup_duration() {
        let temp = tempfile::tempdir().unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        let connection = index.connect().unwrap();
        let base = DateTime::UNIX_EPOCH + chrono::Duration::days(1);
        for (position, seconds) in [100, 200, 900].into_iter().enumerate() {
            connection
                .execute(
                    "INSERT INTO jobs(kind, state, started_at, finished_at, updated_at)
                     VALUES ('backup', 'succeeded', ?1, ?2, ?2)",
                    params![
                        (base + chrono::Duration::hours(position as i64)).to_rfc3339(),
                        (base
                            + chrono::Duration::hours(position as i64)
                            + chrono::Duration::seconds(seconds))
                        .to_rfc3339(),
                    ],
                )
                .unwrap();
        }
        connection
            .execute(
                "INSERT INTO jobs(kind, state, started_at, finished_at, updated_at)
                 VALUES ('backup', 'failed', ?1, ?2, ?2)",
                params![
                    base.to_rfc3339(),
                    (base + chrono::Duration::seconds(1)).to_rfc3339()
                ],
            )
            .unwrap();

        assert_eq!(index.estimated_backup_seconds(5).unwrap(), Some(200));
    }

    #[test]
    fn historical_estimate_requires_three_valid_runs() {
        let temp = tempfile::tempdir().unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        for _ in 0..2 {
            let id = index.start_job("backup").unwrap();
            index.finish_job(id, true, None).unwrap();
        }
        assert_eq!(index.estimated_backup_seconds(5).unwrap(), None);
    }

    #[test]
    fn read_only_queries_do_not_wait_for_a_busy_writer() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("index.sqlite3");
        let index = Index::open(&path).unwrap();
        let writer = index.connect().unwrap();
        writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let reader = Index::open_read_only(&path).unwrap();
        let started = std::time::Instant::now();

        assert!(reader.status().is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn opening_a_current_index_does_not_compete_for_the_writer_lock() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("index.sqlite3");
        let index = Index::open(&path).unwrap();
        let writer = index.connect().unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let started = std::time::Instant::now();
        let reader = Index::open(&path).unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(reader.summary().unwrap().jobs.is_empty());
    }

    #[test]
    fn snapshot_search_filters_before_applying_result_limit() {
        let temp = tempfile::tempdir().unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        test_support::archive(
            &index,
            "active",
            0,
            &[test_support::item("wanted/needle", FileType::File, 1, 0)],
        );
        let others: Vec<_> = (0..1000)
            .map(|position| {
                test_support::item(&format!("other/needle-{position:04}"), FileType::File, 1, 0)
            })
            .collect();
        test_support::archive(&index, "newer", 1, &others);

        let results = index.search_snapshot("needle", "active").unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].snapshot, "active");
        assert_eq!(results[0].path, "wanted/needle");
        assert_eq!(index.search("needle", false).unwrap().len(), 1000);
        assert_eq!(index.search("needle", true).unwrap().len(), 1000);
    }
}
