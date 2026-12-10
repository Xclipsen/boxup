use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use chrono::{Duration, Utc};
use nix::errno::Errno;
use nix::sys::signal::{Signal, killpg};
use nix::sys::statvfs::statvfs;
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};

const DOCKER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
const RSYNC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);
const PG_DUMP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60 * 60);
const CURL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);
const REPOSITORY_QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60 * 60);
const BACKUP_REPOSITORY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(23 * 60 * 60);
const INDEX_JOB_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(23 * 60 * 60);
const MAINTENANCE_JOB_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(47 * 60 * 60);
const CHECK_JOB_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(47 * 60 * 60);

use crate::backend::Backend;
use crate::config::{Config, validate_id, validate_service_name};
use crate::domain::{
    BackupPhase, BackupProgress, BackupResult, CreateProgress, CreateRequest, Snapshot, utc_now,
};
use crate::index::{Index, RefreshStats};
use crate::pause::{PAUSE_FILE, PauseWatch, Paused, paused_until};

pub struct JobRunner<'a, B: Backend + ?Sized> {
    config: &'a Config,
    backend: &'a B,
    index: &'a Index,
}

impl<'a, B: Backend + ?Sized> JobRunner<'a, B> {
    pub fn new(config: &'a Config, backend: &'a B, index: &'a Index) -> Self {
        Self {
            config,
            backend,
            index,
        }
    }

    pub async fn backup(&self) -> Result<BackupResult> {
        self.backup_with_progress(|_| {}).await
    }

    pub async fn backup_with_progress<F>(&self, progress: F) -> Result<BackupResult>
    where
        F: Fn(BackupProgress) + Send + Sync,
    {
        let (_cancel, receiver) = tokio::sync::watch::channel(false);
        self.backup_result_with_progress_cancellable(progress, receiver)
            .await
    }

    pub async fn backup_with_progress_cancellable<F>(
        &self,
        progress: F,
        cancel: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Snapshot>
    where
        F: Fn(BackupProgress) + Send + Sync,
    {
        Ok(self
            .backup_result_with_progress_cancellable(progress, cancel)
            .await?
            .snapshot)
    }

    pub async fn backup_result_with_progress_cancellable<F>(
        &self,
        progress: F,
        cancel: tokio::sync::watch::Receiver<bool>,
    ) -> Result<BackupResult>
    where
        F: Fn(BackupProgress) + Send + Sync,
    {
        let _lock = LocalLock::acquire(&self.config.backup.state_dir, LockMode::Exclusive)?;
        self.backup_locked(progress, cancel, None).await
    }

    /// Durable service jobs wait their turn without starting a second writer.
    /// A pause that begins while the job runs stops it cleanly with
    /// [`crate::pause::Paused`].
    pub async fn backup_when_idle(&self) -> Result<BackupResult> {
        let _lock = self.wait_for_repository().await?;
        let pause = PauseWatch::start(&self.config.backup.state_dir);
        self.backup_locked(|_| {}, pause.receiver(), Some(&pause))
            .await
    }

    async fn wait_for_repository(&self) -> Result<LocalLock> {
        LocalLock::acquire_when_available(
            &self.config.backup.state_dir,
            LockMode::Exclusive,
            std::time::Duration::from_secs(23 * 60 * 60),
        )
        .await
    }

    async fn backup_locked<F>(
        &self,
        progress: F,
        mut cancel: tokio::sync::watch::Receiver<bool>,
        pause: Option<&PauseWatch>,
    ) -> Result<BackupResult>
    where
        F: Fn(BackupProgress) + Send + Sync,
    {
        let estimate = self.index.estimated_backup_seconds(5)?;
        let job = self.index.start_job("backup")?;
        let mut reporter = ProgressReporter::new(self.index, job, estimate, &progress);
        reporter.report_phase(BackupPhase::Preparing);
        let mut result = self.backup_inner(&mut reporter, &mut cancel).await;
        // No let chain: the MSRV (1.85) predates them.
        let paused = if result.is_err() {
            pause.and_then(PauseWatch::paused)
        } else {
            None
        };
        if let Some(paused) = paused {
            // Interrupted on purpose, not failed: forget the attempt instead
            // of reporting a failure, so the next run after the pause
            // simply starts again.
            self.index.discard_running_job(job)?;
            tracing::info!("backup stopped cleanly because {paused}");
            return Err(paused.into());
        }
        if let Ok(backup) = &result {
            if let Err(error) = self.index.set_job_archive(
                job,
                &backup.snapshot.name,
                &backup.snapshot.id,
                reporter.stats_recorded(),
            ) {
                result = Err(error.context("failed to record created archive"));
                reporter.report_phase(BackupPhase::Failed);
            } else {
                reporter.report_phase(BackupPhase::Complete);
            }
        } else {
            reporter.report_phase(BackupPhase::Failed);
        }
        let success_message =
            result
                .as_ref()
                .ok()
                .and_then(|backup| match backup.notes.as_slice() {
                    [] => None,
                    [note] => Some(format!("Completed with note: {}", note.message())),
                    notes => Some(format!(
                        "Completed with notes: {}",
                        notes
                            .iter()
                            .map(|note| note.message())
                            .collect::<Vec<_>>()
                            .join("; ")
                    )),
                });
        let archive = result
            .as_ref()
            .ok()
            .map(|backup| backup.snapshot.name.clone());
        self.record_archive_result(
            job,
            "backup",
            &result,
            success_message.as_deref(),
            archive.as_deref(),
        )
        .await?;
        result
    }

    /// Scheduled backup: skips while Boxup is paused and stops cleanly with
    /// [`crate::pause::Paused`] when a pause begins during it.
    pub async fn backup_if_due(&self) -> Result<Option<BackupResult>> {
        let _lock = self.wait_for_repository().await?;
        let pause = PauseWatch::start(&self.config.backup.state_dir);
        if let Some(until) = paused_until(&self.config.backup.state_dir) {
            tracing::info!("scheduled backup skipped: Boxup is paused until {until}");
            return Ok(None);
        }
        if let Some(last) = self.index.last_success("backup")? {
            if utc_now() - last < Duration::hours(self.config.schedule.due_hours as i64) {
                tracing::info!("backup is not due");
                return Ok(None);
            }
        }
        self.backup_locked(|_| {}, pause.receiver(), Some(&pause))
            .await
            .map(Some)
    }

    pub async fn refresh_index(&self) -> Result<RefreshStats> {
        let _lock = LocalLock::acquire(&self.config.backup.state_dir, LockMode::Exclusive)?;
        self.refresh_index_locked(None).await
    }

    /// Cache-only decision for scheduled work, never an authority for repository writes.
    pub fn background_index_needed(&self) -> Result<bool> {
        let stamp = match read_success_stamp(self.config) {
            Ok(stamp) => stamp,
            Err(_) => return Ok(true),
        };
        let status = self.index.status()?;
        if !status.is_complete()
            || status.repository_location.as_deref() != Some(&self.config.repository.location)
        {
            return Ok(true);
        }
        Ok(!self
            .index
            .snapshots()?
            .iter()
            .any(|snapshot| snapshot.name == stamp.archive && snapshot.id == stamp.archive_id))
    }

    /// Scheduled refresh: skips while Boxup is paused and stops cleanly with
    /// [`crate::pause::Paused`] when a pause begins during it.
    pub async fn refresh_index_if_needed(&self) -> Result<Option<RefreshStats>> {
        let _lock = self.wait_for_repository().await?;
        let pause = PauseWatch::start(&self.config.backup.state_dir);
        if let Some(until) = paused_until(&self.config.backup.state_dir) {
            tracing::info!("scheduled index refresh skipped: Boxup is paused until {until}");
            return Ok(None);
        }
        if !self.background_index_needed()? {
            return Ok(None);
        }
        // Converting an older index is local; do it even while the
        // repository is unreachable.
        if !self.index.needs_storage_upgrade()? {
            self.backend.preflight().await?;
        }
        self.refresh_index_locked(Some(&pause)).await.map(Some)
    }

    pub async fn refresh_index_when_idle(&self) -> Result<RefreshStats> {
        let _lock = self.wait_for_repository().await?;
        let pause = PauseWatch::start(&self.config.backup.state_dir);
        self.refresh_index_locked(Some(&pause)).await
    }

    async fn refresh_index_locked(&self, pause: Option<&PauseWatch>) -> Result<RefreshStats> {
        let job = self.index.start_job("index")?;
        let refresh = bounded_operation(
            "index refresh",
            INDEX_JOB_TIMEOUT,
            self.index.refresh(self.backend),
        );
        let result = match pause {
            // The index survives an interrupted refresh: the next one removes
            // incomplete archives and continues. Dropping the refresh stops
            // its Borg listing.
            Some(pause) => tokio::select! {
                result = refresh => result,
                () = pause.wait() => {
                    let paused = pause.paused().unwrap_or(Paused { until: utc_now() });
                    self.index.discard_running_job(job)?;
                    tracing::info!("index refresh stopped because {paused}");
                    return Err(paused.into());
                }
            },
            None => refresh.await,
        };
        self.record_result(job, "index", &result, None).await?;
        result
    }

    pub async fn prune(&self, dry_run: bool) -> Result<()> {
        let _lock = LocalLock::acquire(&self.config.backup.state_dir, LockMode::Exclusive)?;
        let stamp = read_success_stamp(self.config)?;
        ensure!(
            utc_now() - stamp.completed_at
                <= Duration::hours(self.config.retention.require_backup_within_hours as i64),
            "prune refused: the last fully successful backup is too old"
        );
        ensure!(
            stamp.completed_at <= utc_now() + Duration::minutes(5),
            "prune refused: the success stamp is in the future"
        );
        let live = bounded_operation(
            "live archive validation",
            REPOSITORY_QUERY_TIMEOUT,
            self.backend.list_snapshots(),
        )
        .await?;
        ensure!(
            live.iter().any(|snapshot| {
                snapshot.name == stamp.archive
                    && snapshot.id == stamp.archive_id
                    && snapshot.name.starts_with(&self.config.archive_prefix())
            }),
            "prune refused: the stamped backup is absent from the live repository"
        );
        let job = self.index.start_job("maintenance")?;
        let result = bounded_operation("maintenance job", MAINTENANCE_JOB_TIMEOUT, async {
            self.backend
                .prune(
                    &self.config.archive_prefix(),
                    (
                        self.config.retention.keep_daily,
                        self.config.retention.keep_weekly,
                        self.config.retention.keep_monthly,
                    ),
                    dry_run,
                )
                .await?;
            if !dry_run {
                self.backend.compact().await?;
                self.index.refresh(self.backend).await?;
            }
            Ok(())
        })
        .await;
        self.record_result(job, "maintenance", &result, None)
            .await?;
        result
    }

    pub async fn check(&self, verify_data: bool) -> Result<()> {
        let _lock = LocalLock::acquire(&self.config.backup.state_dir, LockMode::Exclusive)?;
        let job = self.index.start_job("check")?;
        let result = bounded_operation(
            "repository check",
            CHECK_JOB_TIMEOUT,
            self.backend.check(verify_data),
        )
        .await;
        self.record_result(job, "check", &result, None).await?;
        result
    }

    async fn backup_inner<F>(
        &self,
        reporter: &mut ProgressReporter<'_, F>,
        cancel: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<BackupResult>
    where
        F: Fn(BackupProgress) + Send + Sync,
    {
        create_private_dir(&self.config.backup.state_dir)?;
        create_private_dir(&self.config.backup.cache_dir)?;
        let docker = DockerManager::new(self.config);
        heartbeat_operation(docker.recover_unfinished(), reporter).await?;
        reporter.report_phase(BackupPhase::Auditing);
        let audit = heartbeat_operation(docker.audit(true), reporter).await?;
        reporter.report_phase(BackupPhase::Staging);
        let docker_snapshot =
            heartbeat_operation(docker.prepare_snapshot(&audit), reporter).await?;
        ensure!(
            !*cancel.borrow(),
            "backup cancelled after application data was safely resumed"
        );

        let archive_name = format!(
            "{}-{}-{}",
            self.config.host.id,
            utc_now().format("%Y%m%dT%H%M%S%fZ"),
            std::process::id()
        );
        let inventory_dir = self.config.backup.state_dir.join("inventory");
        create_private_dir(&inventory_dir)?;
        let inventory = inventory_dir.join(format!("{archive_name}.json"));
        // Best effort by construction: unavailable facts become null plus a note
        // and never fail the backup. Every command is bounded by its own timeout.
        let system = heartbeat_operation(
            async {
                Ok(crate::system::collect_system_inventory(&self.config.backup.sources).await)
            },
            reporter,
        )
        .await?;
        let inventory_value = serde_json::json!({
            "archive": archive_name,
            "created_at": utc_now(),
            "sources": self.config.backup.sources,
            "excludes": self.config.backup.excludes,
            "docker": audit,
            "docker_staged_sources": docker_snapshot.as_ref().map(|snapshot| &snapshot.staged_sources),
            "system": system,
        });
        write_atomic(&inventory, &serde_json::to_vec_pretty(&inventory_value)?)?;

        let mut sources = available_backup_sources(self.config)?;
        add_source_if_uncovered(&mut sources, inventory, self.config.backup.one_file_system);
        if let Some(snapshot) = &docker_snapshot {
            add_source_if_uncovered(
                &mut sources,
                snapshot.source.clone(),
                self.config.backup.one_file_system,
            );
        }
        let mut excludes = self.config.backup.excludes.clone();
        add_internal_exclude(&mut excludes, Path::new("/var/lib/boxup-recovery"), true)?;
        // Historical restore targets can live beside the active host's staging
        // directory. Never back those copies up again through a /var/lib source.
        add_internal_exclude(&mut excludes, Path::new("/var/lib/boxup-restore"), true)?;
        add_internal_exclude(&mut excludes, Path::new("/var/lib/boxup-index"), true)?;
        // Original-path restores may stage on another filesystem, e.g. /home.
        excludes.push("sh:**/.boxup-restore".into());
        excludes.push("sh:**/.boxup-index-compact-*".into());
        for (path, prefix) in [
            (&self.config.backup.cache_dir, true),
            (&self.config.restore.staging_dir, true),
            (&self.config.index.path, false),
            (&self.config.backup.state_dir.join(LOCK_FILE), false),
            (&self.config.backup.state_dir.join(LEGACY_LOCK_FILE), false),
            (&self.config.backup.state_dir.join(INTENT_LOCK_FILE), false),
            (&self.config.backup.state_dir.join(ACTIVITY_FILE), false),
            (&self.config.backup.state_dir.join(PAUSE_FILE), false),
            (
                &self.config.backup.state_dir.join(AUTOMATION_LOCK_FILE),
                false,
            ),
            (&self.config.backup.state_dir.join("setup-mode"), false),
            (
                &self
                    .config
                    .backup
                    .state_dir
                    .join("requires-live-validation"),
                false,
            ),
            (
                &self.config.backup.state_dir.join("last-success.json"),
                false,
            ),
            // Plaintext recovery material while a bundle is being built.
            (
                &self.config.backup.state_dir.join(crate::recovery::WORK_DIR),
                true,
            ),
        ] {
            add_internal_exclude(&mut excludes, path, prefix)?;
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = self.config.index.path.as_os_str().to_os_string();
            sidecar.push(suffix);
            add_internal_exclude(&mut excludes, Path::new(&sidecar), false)?;
        }
        if let Some(snapshot) = &docker_snapshot {
            for source in &snapshot.staged_sources {
                add_internal_exclude(&mut excludes, source, true)?;
            }
        }
        let request = CreateRequest {
            archive_name,
            sources,
            excludes,
            one_file_system: self.config.backup.one_file_system,
            exclude_caches: self.config.backup.exclude_caches,
            compression: self.config.backup.compression.clone(),
            upload_rate_kib: self.config.backup.upload_rate_kib,
        };
        // Containers have been resumed before this deadline starts, so cancellation cannot
        // strand a quiesced workload.
        let snapshot = bounded_operation(
            "backup repository phase",
            BACKUP_REPOSITORY_TIMEOUT,
            async {
                reporter.report_phase(BackupPhase::CreatingArchive);
                let (progress_sender, mut progress_receiver) =
                    tokio::sync::watch::channel(CreateProgress::default());
                let create =
                    self.backend
                        .create_with_progress(&request, progress_sender, cancel.clone());
                tokio::pin!(create);
                let mut progress_open = true;
                let mut stats_received = false;
                let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(1));
                heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let backup = loop {
                    tokio::select! {
                        result = &mut create => break result?,
                        _ = heartbeat.tick() => reporter.heartbeat(),
                        changed = progress_receiver.changed(), if progress_open => {
                            if changed.is_ok() {
                                reporter.report_create(*progress_receiver.borrow_and_update());
                                stats_received = true;
                            } else {
                                progress_open = false;
                            }
                        }
                    }
                };
                let final_progress = *progress_receiver.borrow_and_update();
                if stats_received || final_progress != CreateProgress::default() {
                    reporter.report_create(final_progress);
                    stats_received = true;
                }
                if stats_received {
                    reporter.mark_stats_recorded();
                }
                ensure!(
                    backup.snapshot.name == request.archive_name,
                    "backend created an unexpected archive name"
                );
                validate_archive_id("created archive id", &backup.snapshot.id)?;
                Result::<BackupResult>::Ok(backup)
            },
        )
        .await?;
        reporter.report_phase(BackupPhase::Finalizing);
        write_atomic(
            &self.config.backup.state_dir.join("last-success.json"),
            &serde_json::to_vec_pretty(&SuccessStamp {
                version: 2,
                host: self.config.host.id.clone(),
                archive: snapshot.snapshot.name.clone(),
                archive_id: snapshot.snapshot.id.clone(),
                completed_at: utc_now(),
            })?,
        )?;
        if let Err(error) = clean_inventory(&inventory_dir, &snapshot.snapshot.name) {
            tracing::warn!("local inventory cleanup failed: {error:#}");
        }
        Ok(snapshot)
    }

    async fn record_result<T>(
        &self,
        job: i64,
        kind: &str,
        result: &Result<T>,
        success_message: Option<&str>,
    ) -> Result<()> {
        self.record_archive_result(job, kind, result, success_message, None)
            .await
    }

    async fn record_archive_result<T>(
        &self,
        job: i64,
        kind: &str,
        result: &Result<T>,
        success_message: Option<&str>,
        archive: Option<&str>,
    ) -> Result<()> {
        let (success, message) = match result {
            Ok(_) => (true, success_message.map(str::to_owned)),
            Err(error) => (false, Some(user_error_message(kind, error))),
        };
        self.index.finish_job(job, success, message.as_deref())?;
        send_notifications(
            self.config,
            &JobEvent {
                kind,
                success,
                message: message.as_deref(),
                archive,
            },
        )
        .await;
        Ok(())
    }
}

fn clean_inventory(directory: &Path, current: &str) -> Result<()> {
    // Each inventory is already archived with its backup. Keep recent local copies,
    // touch only our host's canonical filenames, and never follow symlinks.
    let prefix = current
        .rsplit_once('-')
        .and_then(|(s, _)| s.rsplit_once('-'))
        .map(|(host, _)| format!("{host}-"));
    let Some(prefix) = prefix else { return Ok(()) };
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(90 * 86400))
        .context("invalid inventory cutoff")?;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(&prefix)
            || !name.ends_with(".json")
            || name == format!("{current}.json")
        {
            continue;
        }
        let stem = name.strip_suffix(".json").expect("suffix checked");
        let Some((archive, pid)) = stem.rsplit_once('-') else {
            continue;
        };
        let Some((host, stamp)) = archive.rsplit_once('-') else {
            continue;
        };
        if format!("{host}-") != prefix
            || pid.parse::<u32>().is_err()
            || chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%dT%H%M%S%fZ").is_err()
        {
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path())?;
        if metadata.is_file() && !metadata.file_type().is_symlink() && metadata.modified()? < cutoff
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

fn available_backup_sources(config: &Config) -> Result<Vec<PathBuf>> {
    available_sources(&config.backup.sources)
}

fn available_sources(sources: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut available = Vec::new();
    for source in sources {
        match fs::symlink_metadata(source) {
            Ok(_) => available.push(source.clone()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                bail!("configured backup source is absent: {}", source.display());
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to inspect backup source {}", source.display())
                });
            }
        }
    }
    ensure!(
        !available.is_empty(),
        "none of the configured backup folders are present"
    );
    Ok(available)
}

/// Path-free summary suitable for job history and third-party notifications.
pub(crate) fn user_error_message(kind: &str, error: &anyhow::Error) -> String {
    let message = format!("{error:#}").to_ascii_lowercase();
    let reason = if kind == "index"
        && (message.contains("index size budget")
            || message.contains("database or disk is full")
            || message.contains("free space"))
    {
        "local index capacity exhausted; compact the index, increase index.max_bytes, or free disk space"
    } else if message.contains("permission denied") {
        "configured data could not be read"
    } else if message.contains("no such file") || message.contains("not found") {
        "required local data is missing"
    } else if message.contains("ssh")
        || message.contains("connection")
        || message.contains("network")
        || message.contains("repository")
    {
        "the backup destination could not be reached or verified"
    } else if message.contains("cancel") || message.contains("signal") {
        "the operation was interrupted"
    } else if message.contains("lock") || message.contains("another boxup operation") {
        "another Boxup operation is already running"
    } else {
        "open technical details for more information"
    };
    format!("{kind} failed: {reason}")
}

struct ProgressReporter<'a, F>
where
    F: Fn(BackupProgress) + Send + Sync,
{
    index: &'a Index,
    job: i64,
    started: Instant,
    estimate: Option<u64>,
    callback: &'a F,
    current: BackupProgress,
    last_persisted: Instant,
    stats_recorded: bool,
}

impl<'a, F> ProgressReporter<'a, F>
where
    F: Fn(BackupProgress) + Send + Sync,
{
    fn new(index: &'a Index, job: i64, estimate: Option<u64>, callback: &'a F) -> Self {
        let started = Instant::now();
        Self {
            index,
            job,
            started,
            estimate,
            callback,
            current: BackupProgress {
                phase: BackupPhase::Preparing,
                elapsed_seconds: 0,
                estimated_total_seconds: estimate,
                files: 0,
                original_bytes: 0,
                compressed_bytes: 0,
                deduplicated_bytes: 0,
            },
            last_persisted: started
                .checked_sub(std::time::Duration::from_secs(15))
                .unwrap_or(started),
            stats_recorded: false,
        }
    }

    fn report_phase(&mut self, phase: BackupPhase) {
        self.current.phase = phase;
        self.emit(true);
    }

    fn report_create(&mut self, progress: CreateProgress) {
        self.current.files = progress.files;
        self.current.original_bytes = progress.original_bytes;
        self.current.compressed_bytes = progress.compressed_bytes;
        self.current.deduplicated_bytes = progress.deduplicated_bytes;
        self.emit(false);
    }

    fn heartbeat(&mut self) {
        self.emit(false);
    }

    fn mark_stats_recorded(&mut self) {
        self.stats_recorded = true;
    }

    fn stats_recorded(&self) -> bool {
        self.stats_recorded
    }

    fn emit(&mut self, force_persist: bool) {
        self.current.elapsed_seconds = self.started.elapsed().as_secs();
        self.current.estimated_total_seconds = self.estimate;
        (self.callback)(self.current);
        if force_persist || self.last_persisted.elapsed() >= std::time::Duration::from_secs(15) {
            if let Err(error) = self.index.update_job_progress(self.job, &self.current) {
                tracing::warn!("failed to persist backup progress: {error:#}");
            } else {
                self.last_persisted = Instant::now();
            }
        }
    }
}

async fn heartbeat_operation<T, Fut, F>(
    operation: Fut,
    reporter: &mut ProgressReporter<'_, F>,
) -> Result<T>
where
    Fut: Future<Output = Result<T>>,
    F: Fn(BackupProgress) + Send + Sync,
{
    tokio::pin!(operation);
    let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(1));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            result = &mut operation => return result,
            _ = heartbeat.tick() => reporter.heartbeat(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum LockMode {
    Shared,
    Exclusive,
}

/// The repository lock of a profile's state directory. Only the owner of the
/// state directory (root for system profiles) ever opens it: `flock` ignores
/// the open mode, so any process that could open it, even read-only, could
/// hold it exclusively and stall every backup and restore. Lock files that
/// another user could open are refused.
const LOCK_FILE: &str = "repository.lock";
/// The repository lock of Boxup 0.2.0 and earlier. `setup-profile` gave the
/// desktop user read access to it, so it is no longer used by anything.
const LEGACY_LOCK_FILE: &str = "boxup.lock";
/// Writer intent: a writer holds it exclusively while it waits for, and
/// takes, the repository lock; new shared holders take it shared without
/// waiting and yield while a writer waits, so restores and previews cannot
/// starve backups.
const INTENT_LOCK_FILE: &str = "boxup-intent.lock";
/// Status signal for unprivileged readers (the desktop user's
/// `boxup status`/`boxup ui status`). A writer holding the repository lock
/// also holds an open-file-description read lock on its first byte. Readers
/// may open the file read-only (mode 0644) and only test for that lock with
/// `F_OFD_GETLK`. The owner only ever takes read locks on it, which a
/// reader's read locks never conflict with, and a read-only descriptor
/// cannot take a write lock, so no reader can block the owner. `flock`
/// locks on it are independent of these record locks.
const ACTIVITY_FILE: &str = "activity.lock";
/// Root-only lock that serializes `setup-automation` runs.
const AUTOMATION_LOCK_FILE: &str = "automation.lock";

/// Shared repository locks this process holds, by lock path. A nested shared
/// acquisition belongs to an operation that already holds the lock (a
/// rehearsal restoring through the restore engine) and must not yield to a
/// writer that is waiting for that very operation.
static SHARED_HOLDS: std::sync::Mutex<BTreeMap<PathBuf, usize>> =
    std::sync::Mutex::new(BTreeMap::new());

pub struct LocalLock {
    file: File,
    /// Lock path of a shared lock, registered in [`SHARED_HOLDS`].
    shared: Option<PathBuf>,
    /// A writer's read lock on [`ACTIVITY_FILE`]; closing it releases it.
    _activity: Option<File>,
}

impl LocalLock {
    pub async fn acquire_when_available(
        state_dir: &Path,
        mode: LockMode,
        timeout: std::time::Duration,
    ) -> Result<Self> {
        tokio::time::timeout(timeout, async {
            let mut waiting = false;
            let mut delay = std::time::Duration::from_millis(250);
            // A waiting writer keeps its intent lock between attempts, so new
            // shared holders cannot overtake it. Dropping this future (also on
            // timeout) closes the descriptor and releases the intent.
            let mut intent = None;
            loop {
                let attempt = match mode {
                    LockMode::Shared => Self::acquire_shared(state_dir),
                    LockMode::Exclusive => Self::acquire_exclusive(state_dir, &mut intent),
                };
                match attempt {
                    Ok(lock) => return Ok(lock),
                    Err(error) if is_would_block(&error) => {
                        if !waiting {
                            tracing::info!("waiting for the active Boxup operation to finish");
                            waiting = true;
                        }
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(std::time::Duration::from_secs(5));
                    }
                    Err(error) => return Err(error),
                }
            }
        })
        .await
        .context("timed out waiting for another Boxup operation")?
    }

    /// Take the lock without waiting; fails with "another Boxup operation"
    /// when it is held, and a shared request also fails while a writer waits.
    pub fn acquire(state_dir: &Path, mode: LockMode) -> Result<Self> {
        match mode {
            LockMode::Shared => Self::acquire_shared(state_dir),
            LockMode::Exclusive => Self::acquire_exclusive(state_dir, &mut None),
        }
    }

    /// Writer: intent lock (kept in `intent` across polling attempts), then
    /// the repository lock, then release the intent and mark the activity.
    fn acquire_exclusive(state_dir: &Path, intent: &mut Option<IntentLock>) -> Result<Self> {
        create_private_dir(state_dir)?;
        if intent.is_none() {
            let path = state_dir.join(INTENT_LOCK_FILE);
            let file = open_lock_file(&path)?;
            try_flock(&file, libc::LOCK_EX, &path)?;
            *intent = Some(IntentLock(file));
        }
        let path = state_dir.join(LOCK_FILE);
        let file = open_lock_file(&path)?;
        try_flock(&file, libc::LOCK_EX, &path)?;
        *intent = None;
        // Built first, so a failure below still unlocks explicitly.
        let mut lock = Self {
            file,
            shared: None,
            _activity: None,
        };
        lock._activity = Some(hold_activity(state_dir)?);
        Ok(lock)
    }

    /// Reader: intent lock shared without waiting (refused while a writer
    /// waits), then the repository lock shared, then release the intent.
    fn acquire_shared(state_dir: &Path) -> Result<Self> {
        create_private_dir(state_dir)?;
        let path = state_dir.join(LOCK_FILE);
        let mut holds = SHARED_HOLDS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let nested = holds.get(&path).is_some_and(|count| *count > 0);
        let intent = if nested {
            None
        } else {
            let intent_path = state_dir.join(INTENT_LOCK_FILE);
            let file = open_lock_file(&intent_path)?;
            try_flock(&file, libc::LOCK_SH, &intent_path)?;
            Some(IntentLock(file))
        };
        let file = open_lock_file(&path)?;
        try_flock(&file, libc::LOCK_SH, &path)?;
        drop(intent);
        *holds.entry(path.clone()).or_default() += 1;
        Ok(Self {
            file,
            shared: Some(path),
            _activity: None,
        })
    }

    /// Whether a writer (an exclusive operation) holds the repository lock.
    /// The owner of the state directory tests the lock itself. Any other
    /// user, such as the desktop user reading a root profile's state through
    /// its browse descriptor, never opens it and tests [`ACTIVITY_FILE`].
    pub fn is_held(state_dir: &Path) -> Result<bool> {
        Self::is_held_as(state_dir, nix::unistd::geteuid().as_raw())
    }

    fn is_held_as(state_dir: &Path, euid: u32) -> Result<bool> {
        let path = state_dir.join(LOCK_FILE);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.uid() == euid => writer_holds_lock(&path),
            Ok(_) => writer_activity_observed(state_dir),
            // No writer of this Boxup version ever ran.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                writer_activity_observed(state_dir)
            }
            Err(error) => {
                Err(error).with_context(|| format!("failed to inspect {}", path.display()))
            }
        }
    }
}

/// A held writer-intent lock, released explicitly: closing alone would leave
/// it held by a child process forked in the meantime until that child
/// executes.
struct IntentLock(File);

impl Drop for IntentLock {
    fn drop(&mut self) {
        // SAFETY: the descriptor remains valid until after Drop returns.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

impl Drop for LocalLock {
    fn drop(&mut self) {
        if let Some(path) = &self.shared {
            let mut holds = SHARED_HOLDS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(count) = holds.get_mut(path) {
                *count -= 1;
                if *count == 0 {
                    holds.remove(path);
                }
            }
        }
        // SAFETY: the descriptor remains valid until after Drop returns.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Open (or create) a lock file of the state directory's owner without
/// following a final symlink. It must stay a private regular file of the
/// current user: a lock file that another user could open could be held by
/// that user, so it is refused instead of used.
fn open_lock_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    let metadata = file.metadata()?;
    // With an access ACL the group class bits are its mask, so private mode
    // bits also prove that no named ACL entry grants access.
    ensure!(
        metadata.is_file()
            && metadata.uid() == nix::unistd::geteuid().as_raw()
            && metadata.mode() & 0o077 == 0,
        "{} must be a private regular file of the current user; remove it while no Boxup operation runs",
        path.display()
    );
    Ok(file)
}

/// The owner's test: a shared `flock` attempt fails only while a writer
/// holds the lock.
fn writer_holds_lock(path: &Path) -> Result<bool> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .with_context(|| format!("failed to inspect {}", path.display()))?;
    // SAFETY: flock only reads the valid descriptor and does not retain any pointer.
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
    if result == 0 {
        // SAFETY: the descriptor remains valid for this call.
        unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_UN);
        }
        return Ok(false);
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(true)
    } else {
        Err(error).with_context(|| format!("failed to inspect {}", path.display()))
    }
}

/// Byte 0 of [`ACTIVITY_FILE`] as an open-file-description record lock.
fn activity_record(kind: libc::c_int) -> libc::flock {
    // SAFETY: `flock` is a plain C struct for which all-zero bytes are valid;
    // the F_OFD_* commands require a zero `l_pid`.
    let mut record: libc::flock = unsafe { std::mem::zeroed() };
    record.l_type = kind as libc::c_short;
    record.l_whence = libc::SEEK_SET as libc::c_short;
    record.l_start = 0;
    record.l_len = 1;
    record
}

/// Mark a writer as active for unprivileged status readers. The mark lasts
/// until the returned descriptor is closed, also when the process dies.
fn hold_activity(state_dir: &Path) -> Result<File> {
    let path = state_dir.join(ACTIVITY_FILE);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == nix::unistd::geteuid().as_raw()
            && metadata.nlink() == 1,
        "{} must be a regular file of the current user",
        path.display()
    );
    // Readable for status readers, writable (and so write-lockable) only by
    // the owner. Services run with UMask=0077, so set the mode explicitly.
    if metadata.mode() & 0o7777 != 0o644 {
        file.set_permissions(fs::Permissions::from_mode(0o644))
            .with_context(|| format!("failed to set the mode of {}", path.display()))?;
    }
    let record = activity_record(libc::F_RDLCK);
    // SAFETY: fcntl reads the valid descriptor and the initialized record.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &record) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("failed to mark activity in {}", path.display()));
    }
    Ok(file)
}

/// The unprivileged test: open [`ACTIVITY_FILE`] read-only and ask whether
/// a write lock on its first byte would conflict, without taking any lock.
fn writer_activity_observed(state_dir: &Path) -> Result<bool> {
    let path = state_dir.join(ACTIVITY_FILE);
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to inspect {}", path.display()));
        }
    };
    ensure!(
        file.metadata()?.is_file(),
        "{} must be a regular file",
        path.display()
    );
    let mut record = activity_record(libc::F_WRLCK);
    // SAFETY: fcntl reads the valid descriptor and fills the initialized record.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_GETLK, &mut record) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("failed to inspect {}", path.display()));
    }
    Ok(record.l_type != libc::F_UNLCK as libc::c_short)
}

/// Non-blocking `flock`. A held lock fails with `WouldBlock` and the
/// "another Boxup operation" message that clients report as `busy`.
fn try_flock(file: &File, operation: libc::c_int, path: &Path) -> Result<()> {
    // SAFETY: flock only reads the valid open descriptor and does not retain the pointer state.
    let result = unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) };
    if result != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("another Boxup operation holds {}", path.display()));
    }
    Ok(())
}

fn is_would_block(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|cause| cause.kind() == std::io::ErrorKind::WouldBlock)
}

#[derive(Debug, Clone, Serialize)]
pub struct DockerAudit {
    pub available: bool,
    pub containers: Vec<ContainerAudit>,
    pub compose_projects: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContainerAudit {
    pub id: String,
    pub name: String,
    pub image: String,
    pub running: bool,
    pub stateful: bool,
    pub postgres: bool,
    pub compose_project: Option<String>,
    pub mounts: Vec<MountAudit>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MountAudit {
    pub kind: String,
    pub source: PathBuf,
    pub destination: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DockerSnapshot {
    pub source: PathBuf,
    pub staged_sources: Vec<PathBuf>,
}

pub struct DockerManager<'a> {
    config: &'a Config,
}

impl<'a> DockerManager<'a> {
    pub fn new(config: &'a Config) -> Self {
        Self { config }
    }

    pub async fn audit(&self, all: bool) -> Result<DockerAudit> {
        if !self.config.docker.enabled {
            return Ok(DockerAudit {
                available: false,
                containers: Vec::new(),
                compose_projects: Vec::new(),
            });
        }
        let mut list = Command::new(&self.config.docker.docker_path);
        list.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .arg("ps")
            .arg("-q");
        if all {
            list.arg("--all");
        }
        let output = checked_output(list, false, DOCKER_TIMEOUT).await?;
        let ids: Vec<_> = String::from_utf8(output)?
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        if ids.is_empty() {
            return Ok(DockerAudit {
                available: true,
                containers: Vec::new(),
                compose_projects: Vec::new(),
            });
        }
        let mut inspect = Command::new(&self.config.docker.docker_path);
        inspect
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .arg("inspect")
            .args(&ids);
        let raw: Vec<DockerInspect> =
            serde_json::from_slice(&checked_output(inspect, false, DOCKER_TIMEOUT).await?)?;
        ensure!(raw.len() <= 100_000, "Docker returned too many containers");
        for container in &raw {
            validate_id("Docker container id", &container.id)?;
        }
        let mut projects = HashSet::new();
        let containers = raw
            .into_iter()
            .map(|container| {
                let project = container
                    .config
                    .labels
                    .get("com.docker.compose.project")
                    .cloned();
                if let Some(value) = &project {
                    projects.insert(value.clone());
                }
                let mounts: Vec<_> = container
                    .mounts
                    .into_iter()
                    .filter(|mount| !mount.source.as_os_str().is_empty())
                    .map(|mount| MountAudit {
                        kind: mount.kind,
                        source: mount.source,
                        destination: mount.destination,
                        name: mount.name,
                    })
                    .collect();
                ContainerAudit {
                    id: container.id,
                    name: container.name.trim_start_matches('/').to_owned(),
                    postgres: is_official_postgres(&container.config.image),
                    image: container.config.image,
                    running: container.state.running,
                    stateful: mounts.iter().any(|mount| self.mount_is_stageable(mount)),
                    compose_project: project,
                    mounts,
                }
            })
            .collect();
        let mut compose_projects: Vec<_> = projects.into_iter().collect();
        compose_projects.sort();
        Ok(DockerAudit {
            available: true,
            containers,
            compose_projects,
        })
    }

    pub async fn recover_unfinished(&self) -> Result<()> {
        if !self.config.docker.enabled {
            return Ok(());
        }
        let journal_path = self.journal_path()?;
        if !journal_path.exists() {
            return Ok(());
        }
        let journal_metadata = fs::symlink_metadata(&journal_path)?;
        ensure!(
            journal_metadata.is_file()
                && !journal_metadata.file_type().is_symlink()
                && journal_metadata.len() <= 1024 * 1024,
            "Docker recovery journal is not a bounded regular file"
        );
        let journal: QuiesceJournal = serde_json::from_slice(&fs::read(&journal_path)?)?;
        ensure!(
            journal.active.len() <= 10_000,
            "Docker recovery journal is unreasonably large"
        );
        ensure!(
            journal.services.len() <= 10_000,
            "service recovery journal is unreasonably large"
        );
        ensure!(
            matches!(journal.phase.as_str(), "stopping" | "quiesced"),
            "Docker recovery journal has an invalid phase"
        );
        let mut unique = HashSet::new();
        for id in &journal.active {
            validate_id("Docker recovery container id", id)?;
            ensure!(
                unique.insert(id),
                "Docker recovery journal repeats a container id"
            );
        }
        unique.clear();
        for service in &journal.services {
            validate_service_name(service)?;
            ensure!(
                unique.insert(service),
                "Docker recovery journal repeats a service name"
            );
        }
        self.resume(&journal.active, &journal.services).await?;
        fs::remove_file(journal_path)?;
        Ok(())
    }

    pub async fn prepare_snapshot(&self, audit: &DockerAudit) -> Result<Option<DockerSnapshot>> {
        if !self.config.docker.enabled {
            return Ok(None);
        }
        let staging = self
            .config
            .docker
            .staging_dir
            .as_ref()
            .context("Docker staging is not configured")?;
        create_private_dir(staging)?;
        let stats = statvfs(staging)?;
        let free = stats
            .blocks_available()
            .saturating_mul(stats.fragment_size());
        ensure!(
            free >= self.config.docker.min_free_bytes,
            "Docker snapshot refused: staging free space is below min_free_bytes"
        );

        let selected: Vec<_> = audit
            .containers
            .iter()
            .filter(|container| container.stateful)
            .filter(|container| {
                self.config.docker.stop_all_stateful
                    || self
                        .config
                        .docker
                        .stop_containers
                        .iter()
                        .any(|value| value == &container.id || value == &container.name)
            })
            .collect();
        clean_stale_staging(
            staging,
            &selected,
            self.config.docker.service_paths.len(),
            |mount| self.mount_is_stageable(mount),
        )?;
        if selected.is_empty() && self.config.docker.service_paths.is_empty() {
            return Ok(None);
        }

        let mut staged_sources = Vec::new();
        let active: Vec<_> = selected
            .iter()
            .filter(|container| container.running)
            .copied()
            .collect();
        for container in selected.iter().filter(|container| !container.running) {
            ensure!(
                !self.container_is_running(&container.id).await?,
                "stopped container {} became active after the audit; refusing to stage it without quiescing",
                container.name
            );
            staged_sources.extend(self.copy_mounts(container, staging, false).await?);
        }
        for container in &active {
            self.copy_mounts(container, staging, false).await?;
            if container.postgres {
                self.dump_postgres(container, staging).await?;
            }
        }
        let staged_services = self.copy_service_paths(staging, false).await?;

        let mut active_services = Vec::new();
        for service in &self.config.docker.stop_services {
            if self.service_is_active(service).await? {
                active_services.push(service.clone());
            }
        }

        let active: Vec<_> = selected
            .iter()
            .filter(|container| container.running)
            .map(|container| container.id.clone())
            .collect();
        if active.is_empty() && active_services.is_empty() {
            staged_sources.extend(staged_services);
            staged_sources.sort();
            staged_sources.dedup();
            return Ok(Some(DockerSnapshot {
                source: staging.clone(),
                staged_sources,
            }));
        }
        let journal_path = self.journal_path()?;
        write_atomic(
            &journal_path,
            &serde_json::to_vec_pretty(&QuiesceJournal {
                active: active.clone(),
                services: active_services.clone(),
                phase: "stopping".into(),
                created_at: utc_now(),
            })?,
        )?;
        let quiesce_result: Result<Vec<PathBuf>> = async {
            for service in &active_services {
                self.service_action("stop", service, true).await?;
            }
            for id in &active {
                self.docker_action("stop", id, true).await?;
            }
            write_atomic(
                &journal_path,
                &serde_json::to_vec_pretty(&QuiesceJournal {
                    active: active.clone(),
                    services: active_services.clone(),
                    phase: "quiesced".into(),
                    created_at: utc_now(),
                })?,
            )?;
            let mut completed = staged_sources;
            for container in selected
                .iter()
                .filter(|container| container.running || !active_services.is_empty())
            {
                completed.extend(self.copy_mounts(container, staging, true).await?);
            }
            completed.extend(self.copy_service_paths(staging, true).await?);
            completed.sort();
            completed.dedup();
            Ok(completed)
        }
        .await;
        let resume_result = self.resume(&active, &active_services).await;
        match (quiesce_result, resume_result) {
            (Ok(staged_sources), Ok(())) => {
                fs::remove_file(&journal_path)?;
                Ok(Some(DockerSnapshot {
                    source: staging.clone(),
                    staged_sources,
                }))
            }
            (Err(snapshot_error), Ok(())) => {
                fs::remove_file(&journal_path)?;
                Err(snapshot_error)
            }
            (Ok(_), Err(restart_error)) => Err(restart_error.context(
                "Docker staging completed, but container restart/verification failed; recovery journal retained",
            )),
            (Err(snapshot_error), Err(restart_error)) => Err(restart_error.context(format!(
                "container restart/verification failed after snapshot failure ({snapshot_error:#}); recovery journal retained"
            ))),
        }
    }

    async fn copy_mounts(
        &self,
        container: &ContainerAudit,
        staging: &Path,
        interruptible: bool,
    ) -> Result<Vec<PathBuf>> {
        let mut staged = Vec::new();
        for (position, mount) in container.mounts.iter().enumerate() {
            if !self.mount_is_stageable(mount) {
                continue;
            }
            ensure!(
                mount.source.is_absolute(),
                "Docker mount source is not absolute"
            );
            let destination = staging
                .join("mounts")
                .join(&container.id)
                .join(position.to_string());
            self.copy_path(&mount.source, &destination, interruptible)
                .await?;
            staged.push(mount.source.clone());
        }
        Ok(staged)
    }

    async fn copy_service_paths(
        &self,
        staging: &Path,
        interruptible: bool,
    ) -> Result<Vec<PathBuf>> {
        let mut staged = Vec::new();
        for (position, path) in self.config.docker.service_paths.iter().enumerate() {
            let destination = staging.join("services").join(position.to_string());
            self.copy_path(path, &destination, interruptible).await?;
            staged.push(path.clone());
        }
        Ok(staged)
    }

    async fn copy_path(
        &self,
        source: &Path,
        destination: &Path,
        interruptible: bool,
    ) -> Result<()> {
        let metadata = fs::symlink_metadata(source)
            .with_context(|| format!("failed to inspect staged path {}", source.display()))?;
        ensure!(
            metadata.is_dir() || metadata.is_file() || metadata.file_type().is_symlink(),
            "staged path is not a regular file, directory, or symlink: {}",
            source.display()
        );
        create_private_dir(destination)?;
        let mut source_argument = source.as_os_str().to_os_string();
        if metadata.is_dir() {
            source_argument.push("/");
        }
        for attempt in 1..=5 {
            let mut command = Command::new(&self.config.docker.rsync_path);
            command
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .args(["-aHAXS", "--delete", "--numeric-ids", "--"])
                .arg(&source_argument)
                .arg(destination);
            let (status, _) = run_command(command, None, false, interruptible, RSYNC_TIMEOUT)
                .await
                .with_context(|| format!("rsync failed for staged path {}", source.display()))?;
            if status.success() {
                return Ok(());
            }
            if !interruptible && matches!(status.code(), Some(23) | Some(24)) && attempt < 5 {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                continue;
            }
            bail!(
                "rsync failed for staged path {} with {status}",
                source.display()
            );
        }
        unreachable!("bounded rsync retry loop always returns")
    }

    async fn dump_postgres(&self, container: &ContainerAudit, staging: &Path) -> Result<()> {
        let dumps = staging.join("postgres");
        create_private_dir(&dumps)?;
        let output_path = dumps.join(format!("{}.sql", container.id));
        let output_file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&output_path)?;
        let role = self
            .config
            .docker
            .postgres_users
            .get(&container.id)
            .or_else(|| self.config.docker.postgres_users.get(&container.name))
            .map(String::as_str)
            .unwrap_or("postgres");
        let mut command = Command::new(&self.config.docker.docker_path);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .args(["exec", &container.id, "pg_dumpall", "-U", role])
            .stdout(Stdio::from(output_file));
        checked_status(command, true, PG_DUMP_TIMEOUT)
            .await
            .with_context(|| format!("pg_dumpall failed for container {}", container.name))?;
        Ok(())
    }

    async fn docker_action(&self, action: &str, id: &str, interruptible: bool) -> Result<()> {
        let mut command = Command::new(&self.config.docker.docker_path);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .arg(action)
            .arg(id);
        checked_output(command, interruptible, DOCKER_TIMEOUT).await?;
        Ok(())
    }

    async fn service_action(&self, action: &str, service: &str, interruptible: bool) -> Result<()> {
        let mut command = Command::new(&self.config.docker.systemctl_path);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .arg(action)
            .arg(service);
        checked_output(command, interruptible, DOCKER_TIMEOUT).await?;
        Ok(())
    }

    async fn service_is_active(&self, service: &str) -> Result<bool> {
        let mut command = Command::new(&self.config.docker.systemctl_path);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .args(["is-active", "--quiet", service]);
        let status = command_status(command, false, DOCKER_TIMEOUT).await?;
        match status.code() {
            Some(0) => Ok(true),
            Some(3) => Ok(false),
            _ => bail!("systemctl could not determine whether {service} is active: {status}"),
        }
    }

    async fn resume(&self, ids: &[String], services: &[String]) -> Result<()> {
        let mut failures = Vec::new();
        for id in ids {
            let start = self.docker_action("start", id, false).await;
            match (start, self.container_is_running(id).await) {
                (_, Ok(true)) => {}
                (Ok(()), Ok(false)) => {
                    failures.push(format!("{id}: Docker reports container is stopped"))
                }
                (Err(start_error), Ok(false)) => failures.push(format!(
                    "{id}: start failed: {start_error:#}; Docker reports container is stopped"
                )),
                (Ok(()), Err(check_error)) => failures.push(format!(
                    "{id}: running-state check failed: {check_error:#}"
                )),
                (Err(start_error), Err(check_error)) => failures.push(format!(
                    "{id}: start failed: {start_error:#}; running-state check failed: {check_error:#}"
                )),
            }
        }
        for service in services {
            let start = self.service_action("start", service, false).await;
            match (start, self.service_is_active(service).await) {
                (_, Ok(true)) => {}
                (Ok(()), Ok(false)) => {
                    failures.push(format!("{service}: systemd reports service is inactive"))
                }
                (Err(start_error), Ok(false)) => failures.push(format!(
                    "{service}: start failed: {start_error:#}; systemd reports service is inactive"
                )),
                (Ok(()), Err(check_error)) => failures.push(format!(
                    "{service}: active-state check failed: {check_error:#}"
                )),
                (Err(start_error), Err(check_error)) => failures.push(format!(
                    "{service}: start failed: {start_error:#}; active-state check failed: {check_error:#}"
                )),
            }
        }
        ensure!(
            failures.is_empty(),
            "failed to restart containers/services: {}",
            failures.join(", ")
        );
        Ok(())
    }

    fn mount_is_stageable(&self, mount: &MountAudit) -> bool {
        self.config.docker.stage_mounts.is_empty()
            || self
                .config
                .docker
                .stage_mounts
                .iter()
                .any(|path| path == &mount.source)
    }

    async fn container_is_running(&self, id: &str) -> Result<bool> {
        let mut command = Command::new(&self.config.docker.docker_path);
        command.env_clear().env("PATH", "/usr/bin:/bin").args([
            "inspect",
            "--format={{.State.Running}}",
            id,
        ]);
        let output = checked_output(command, false, DOCKER_TIMEOUT).await?;
        match String::from_utf8(output)?.trim() {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => bail!("Docker returned an invalid running state"),
        }
    }

    fn journal_path(&self) -> Result<PathBuf> {
        Ok(self
            .config
            .docker
            .staging_dir
            .as_ref()
            .context("Docker staging is not configured")?
            .join("quiesce-journal.json"))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerInspect {
    id: String,
    name: String,
    config: DockerInspectConfig,
    state: DockerInspectState,
    mounts: Vec<DockerInspectMount>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerInspectConfig {
    image: String,
    #[serde(default)]
    labels: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerInspectState {
    running: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerInspectMount {
    #[serde(rename = "Type")]
    kind: String,
    source: PathBuf,
    destination: String,
    name: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct QuiesceJournal {
    active: Vec<String>,
    #[serde(default)]
    services: Vec<String>,
    phase: String,
    created_at: chrono::DateTime<Utc>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SuccessStamp {
    version: u32,
    host: String,
    archive: String,
    archive_id: String,
    completed_at: chrono::DateTime<Utc>,
}

fn read_success_stamp(config: &Config) -> Result<SuccessStamp> {
    let path = config.backup.state_dir.join("last-success.json");
    let metadata = fs::symlink_metadata(&path)
        .with_context(|| format!("prune refused: no success stamp at {}", path.display()))?;
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "prune refused: success stamp is not a regular file"
    );
    ensure!(metadata.len() <= 64 * 1024, "success stamp is too large");
    let stamp: SuccessStamp = serde_json::from_slice(&fs::read(&path)?)?;
    ensure!(stamp.version == 2, "unsupported success stamp version");
    ensure!(stamp.host == config.host.id, "success stamp host mismatch");
    validate_id("success stamp archive", &stamp.archive)?;
    validate_archive_id("success stamp archive id", &stamp.archive_id)?;
    ensure!(
        stamp.archive.starts_with(&config.archive_prefix()),
        "success stamp archive is outside the host prefix"
    );
    Ok(stamp)
}

fn validate_archive_id(label: &str, value: &str) -> Result<()> {
    ensure!(
        value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid {label}"
    );
    Ok(())
}

fn is_official_postgres(image: &str) -> bool {
    let without_digest = image.split('@').next().unwrap_or(image);
    let without_tag = without_digest
        .rsplit_once(':')
        .map_or(without_digest, |(name, _)| name);
    matches!(
        without_tag,
        "postgres" | "library/postgres" | "docker.io/library/postgres"
    )
}

async fn checked_output(
    command: Command,
    interruptible: bool,
    timeout: std::time::Duration,
) -> Result<Vec<u8>> {
    let (status, output) = run_command(command, None, true, interruptible, timeout).await?;
    ensure!(status.success(), "external program failed with {status}");
    Ok(output)
}

async fn checked_status(
    command: Command,
    interruptible: bool,
    timeout: std::time::Duration,
) -> Result<()> {
    let (status, _) = run_command(command, None, false, interruptible, timeout).await?;
    ensure!(status.success(), "external program failed with {status}");
    Ok(())
}

async fn command_status(
    command: Command,
    interruptible: bool,
    timeout: std::time::Duration,
) -> Result<ExitStatus> {
    Ok(run_command(command, None, false, interruptible, timeout)
        .await?
        .0)
}

enum CommandWait<T> {
    Completed(T),
    Interrupted,
    Terminated,
    TimedOut,
}

async fn run_command(
    mut command: Command,
    input: Option<Vec<u8>>,
    capture_stdout: bool,
    interruptible: bool,
    timeout: std::time::Duration,
) -> Result<(ExitStatus, Vec<u8>)> {
    if capture_stdout {
        command.stdout(Stdio::piped());
    }
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    command
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .process_group(0);

    let mut terminate_signal = if interruptible {
        Some(tokio::signal::unix::signal(
            tokio::signal::unix::SignalKind::terminate(),
        )?)
    } else {
        None
    };
    let mut child = command
        .spawn()
        .context("failed to execute external program")?;
    let process_group = child
        .id()
        .and_then(|value| i32::try_from(value).ok())
        .map(Pid::from_raw)
        .context("external program has no valid process group id")?;
    let stdout = if capture_stdout {
        match child.stdout.take() {
            Some(stdout) => Some(stdout),
            None => {
                terminate_and_reap(&mut child, process_group).await?;
                bail!("external program stdout was unavailable");
            }
        }
    } else {
        None
    };
    let stdin = if input.is_some() {
        match child.stdin.take() {
            Some(stdin) => Some(stdin),
            None => {
                terminate_and_reap(&mut child, process_group).await?;
                bail!("external program stdin was unavailable");
            }
        }
    } else {
        None
    };

    let mut completion = Box::pin(async {
        let read_stdout = async move {
            if let Some(stdout) = stdout {
                let (output, truncated) =
                    crate::pipe::read_capped(stdout, 16 * 1024 * 1024).await?;
                if truncated {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "subprocess output exceeds safety limit",
                    ));
                }
                Ok(output)
            } else {
                Ok(Vec::new())
            }
        };
        let write_stdin = async move {
            if let (Some(mut stdin), Some(input)) = (stdin, input) {
                stdin.write_all(&input).await?;
                stdin.shutdown().await?;
            }
            std::io::Result::Ok(())
        };
        let (status, output, input) = tokio::join!(child.wait(), read_stdout, write_stdin);
        input?;
        Ok::<_, std::io::Error>((status?, output?))
    });
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let outcome = if interruptible {
        tokio::select! {
            result = &mut completion => CommandWait::Completed(result),
            _ = tokio::signal::ctrl_c() => CommandWait::Interrupted,
            _ = terminate_signal.as_mut().expect("terminate signal is configured").recv() => CommandWait::Terminated,
            _ = &mut deadline => CommandWait::TimedOut,
        }
    } else {
        tokio::select! {
            result = &mut completion => CommandWait::Completed(result),
            _ = &mut deadline => CommandWait::TimedOut,
        }
    };
    drop(completion);

    let (status, output) = match outcome {
        CommandWait::Completed(result) => result?,
        CommandWait::Interrupted => {
            terminate_and_reap(&mut child, process_group)
                .await
                .context("operation interrupted; failed to terminate and reap external program")?;
            bail!("operation interrupted");
        }
        CommandWait::Terminated => {
            terminate_and_reap(&mut child, process_group)
                .await
                .context("operation terminated; failed to terminate and reap external program")?;
            bail!("operation terminated");
        }
        CommandWait::TimedOut => {
            terminate_and_reap(&mut child, process_group)
                .await
                .with_context(|| {
                format!(
                    "external program timed out after {timeout:?}; failed to terminate and reap it"
                )
                })?;
            bail!("external program timed out after {timeout:?}");
        }
    };
    Ok((status, output))
}

async fn terminate_and_reap(child: &mut Child, pid: Pid) -> Result<()> {
    let mut leader_reaped = child.try_wait()?.is_some();
    if !leader_reaped {
        if let Err(error) = killpg(pid, Signal::SIGTERM) {
            if error != Errno::ESRCH {
                return Err(error).context("failed to terminate external process group");
            }
        }
        leader_reaped =
            match tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await {
                Ok(result) => {
                    result.context("failed to reap terminated external program")?;
                    true
                }
                Err(_) => false,
            };
    }
    if let Err(error) = killpg(pid, Signal::SIGKILL) {
        if error != Errno::ESRCH {
            return Err(error).context("failed to kill remaining external process group");
        }
    }
    if !leader_reaped {
        child
            .wait()
            .await
            .context("failed to reap killed external program")?;
    }
    Ok(())
}

async fn bounded_operation<T, F>(
    label: &str,
    timeout: std::time::Duration,
    operation: F,
) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    tokio::time::timeout(timeout, operation)
        .await
        .with_context(|| format!("{label} timed out after {timeout:?}"))?
}

const CURL_PATH: &str = "/usr/bin/curl";
const ENDPOINT_FILE_MAX_BYTES: u64 = 4096;
const ENDPOINT_URL_MAX_LEN: usize = 2048;

/// One finished job as reported to notification channels. `message` leaves the
/// machine, so it must be a path-free summary such as `user_error_message`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct JobEvent<'a> {
    pub kind: &'a str,
    pub success: bool,
    pub message: Option<&'a str>,
    pub archive: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotificationChannel {
    Discord,
    Webhook,
    Healthcheck,
}

impl NotificationChannel {
    fn label(self) -> &'static str {
        match self {
            Self::Discord => "Discord",
            Self::Webhook => "webhook",
            Self::Healthcheck => "healthcheck",
        }
    }
}

struct CurlRequest {
    command: Command,
    body: Vec<u8>,
    // Holds the endpoint URL; it must outlive the curl process.
    config_file: tempfile::NamedTempFile,
}

/// Deliver `event` to every configured channel. A failed delivery is logged
/// without its endpoint URL and never changes the job result.
pub(crate) async fn send_notifications(config: &Config, event: &JobEvent<'_>) {
    for (channel, path) in notification_targets(config, event) {
        if let Err(message) =
            deliver_notification(Path::new(CURL_PATH), config, channel, path, event).await
        {
            tracing::warn!("{} notification failed: {message}", channel.label());
        }
    }
}

fn notification_targets<'a>(
    config: &'a Config,
    event: &JobEvent<'_>,
) -> Vec<(NotificationChannel, &'a Path)> {
    let notifications = &config.notifications;
    let mut targets = Vec::new();
    if !notifications.enabled {
        return targets;
    }
    if let Some(path) = &notifications.discord_webhook_file {
        targets.push((NotificationChannel::Discord, path.as_path()));
    }
    if let Some(path) = &notifications.webhook_file {
        if !event.success || notifications.notify_success {
            targets.push((NotificationChannel::Webhook, path.as_path()));
        }
    }
    if event.kind == "backup" {
        if let Some(path) = &notifications.healthcheck_file {
            targets.push((NotificationChannel::Healthcheck, path.as_path()));
        }
    }
    targets
}

/// Errors are returned as already-redacted text.
async fn deliver_notification(
    curl: &Path,
    config: &Config,
    channel: NotificationChannel,
    path: &Path,
    event: &JobEvent<'_>,
) -> std::result::Result<(), String> {
    let url = read_endpoint(path, channel).map_err(|error| format!("{error:#}"))?;
    let result = async {
        let CurlRequest {
            command,
            body,
            config_file,
        } = notification_request(curl, config, channel, &url, event)?;
        let outcome = run_command(command, Some(body), false, false, CURL_TIMEOUT).await;
        drop(config_file);
        let (status, _) = outcome.context("curl notification failed")?;
        ensure!(status.success(), "curl notification failed with {status}");
        Ok::<_, anyhow::Error>(())
    }
    .await;
    result.map_err(|error| redact_endpoint(&format!("{error:#}"), &url))
}

fn read_endpoint(path: &Path, channel: NotificationChannel) -> Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .with_context(|| {
            format!(
                "failed to open {} endpoint file {}",
                channel.label(),
                path.display()
            )
        })?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.file_type().is_file(),
        "notification endpoint must be a regular non-symlink file"
    );
    ensure!(
        metadata.mode() & 0o077 == 0,
        "notification endpoint must not be accessible by group or other"
    );
    let mut text = String::new();
    std::io::Read::read_to_string(
        &mut std::io::Read::take(file, ENDPOINT_FILE_MAX_BYTES + 1),
        &mut text,
    )
    .context("failed to read notification endpoint")?;
    ensure!(
        text.len() as u64 <= ENDPOINT_FILE_MAX_BYTES,
        "notification endpoint file is too large"
    );
    let url = text.trim();
    validate_endpoint(channel, url)?;
    Ok(url.to_owned())
}

fn validate_endpoint(channel: NotificationChannel, url: &str) -> Result<()> {
    let label = channel.label();
    ensure!(
        !url.is_empty() && url.len() <= ENDPOINT_URL_MAX_LEN,
        "{label} endpoint has an invalid length"
    );
    ensure!(
        !url.chars().any(|character| {
            character.is_control() || character.is_whitespace() || matches!(character, '"' | '\\')
        }),
        "{label} endpoint contains unsafe characters"
    );
    match channel {
        NotificationChannel::Discord => ensure!(
            url.starts_with("https://discord.com/api/webhooks/")
                || url.starts_with("https://discordapp.com/api/webhooks/"),
            "notification file does not contain a Discord HTTPS webhook"
        ),
        NotificationChannel::Webhook | NotificationChannel::Healthcheck => {
            let remainder = url
                .strip_prefix("https://")
                .with_context(|| format!("{label} endpoint must be an HTTPS URL"))?;
            ensure!(
                remainder
                    .split(['/', '?', '#'])
                    .next()
                    .is_some_and(|authority| !authority.is_empty()),
                "{label} endpoint has no host"
            );
        }
    }
    if channel == NotificationChannel::Healthcheck {
        ensure!(
            !url.contains(['?', '#']),
            "healthcheck endpoint may not contain a query or fragment"
        );
    }
    Ok(())
}

fn notification_request(
    curl: &Path,
    config: &Config,
    channel: NotificationChannel,
    url: &str,
    event: &JobEvent<'_>,
) -> Result<CurlRequest> {
    let (target, content_type, body) = match channel {
        NotificationChannel::Discord => (
            url.to_owned(),
            "application/json",
            serde_json::to_vec(&discord_payload(config, event))?,
        ),
        NotificationChannel::Webhook => (
            url.to_owned(),
            "application/json",
            serde_json::to_vec(&webhook_payload(config, event, utc_now()))?,
        ),
        NotificationChannel::Healthcheck => (
            healthcheck_url(url, event.success),
            "text/plain; charset=utf-8",
            event_message(event).into_bytes(),
        ),
    };
    curl_request(curl, &config.backup.state_dir, &target, content_type, body)
}

/// The URL can carry a token, so curl receives it only through a private
/// config file, never through argv or the environment.
fn curl_request(
    curl: &Path,
    state_dir: &Path,
    url: &str,
    content_type: &str,
    body: Vec<u8>,
) -> Result<CurlRequest> {
    let mut config_file = tempfile::Builder::new()
        .prefix(".curl-")
        .tempfile_in(state_dir)?;
    writeln!(config_file, "url = \"{url}\"")?;
    config_file.flush()?;
    let mut command = Command::new(curl);
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .args([
            // Must come first: ignore root's .curlrc so only these options apply.
            "-q",
            "--fail",
            "--silent",
            "--show-error",
            "--proto",
            "=https",
            "--connect-timeout",
            "10",
            "--max-time",
            "30",
            "--request",
            "POST",
        ])
        .arg("--config")
        .arg(config_file.path())
        .arg("--header")
        .arg(format!("Content-Type: {content_type}"))
        .args(["--data-binary", "@-"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(CurlRequest {
        command,
        body,
        config_file,
    })
}

fn discord_payload(config: &Config, event: &JobEvent<'_>) -> serde_json::Value {
    serde_json::json!({
        "content": format!(
            "Boxup {} {} on {}",
            event.kind,
            if event.success { "succeeded" } else { "failed" },
            config.host.id
        )
    })
}

fn webhook_payload(
    config: &Config,
    event: &JobEvent<'_>,
    timestamp: chrono::DateTime<Utc>,
) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "host": config.host.id,
        "event": event.kind,
        "status": if event.success { "success" } else { "failure" },
        "message": event_message(event),
        "timestamp": timestamp.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    });
    if let Some(archive) = event.archive {
        payload["archive"] = archive.into();
    }
    payload
}

fn event_message(event: &JobEvent<'_>) -> String {
    event.message.map_or_else(
        || {
            format!(
                "{} {}",
                event.kind,
                if event.success { "succeeded" } else { "failed" }
            )
        },
        str::to_owned,
    )
}

fn healthcheck_url(url: &str, success: bool) -> String {
    if success {
        url.to_owned()
    } else {
        format!("{}/fail", url.trim_end_matches('/'))
    }
}

fn redact_endpoint(message: &str, url: &str) -> String {
    let mut redacted = message.to_owned();
    for secret in [url, url.trim_end_matches('/')] {
        if !secret.is_empty() {
            redacted = redacted.replace(secret, "[redacted endpoint]");
        }
    }
    redacted
}

fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    let parent = path.parent().context("path has no parent")?;
    create_private_dir(parent)?;
    let mut file = tempfile::Builder::new()
        .prefix(".boxup-")
        .tempfile_in(parent)?;
    file.write_all(content)?;
    file.as_file().sync_all()?;
    file.persist(path)
        .map_err(|error| error.error)
        .context("failed to publish atomic state file")?;
    Ok(())
}

fn create_private_dir(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "private path must be a non-symlink directory: {}",
                path.display()
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700).create(path)?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn add_source_if_uncovered(sources: &mut Vec<PathBuf>, item: PathBuf, one_file_system: bool) {
    let item_device = fs::metadata(&item).ok().map(|metadata| metadata.dev());
    let covered = sources.iter().any(|source| {
        if !item.starts_with(source) {
            return false;
        }
        !one_file_system
            || fs::metadata(source)
                .ok()
                .map(|metadata| metadata.dev())
                .zip(item_device)
                .is_some_and(|(source_device, item_device)| source_device == item_device)
    });
    if !covered {
        sources.push(item);
    }
}

fn add_internal_exclude(excludes: &mut Vec<String>, path: &Path, prefix: bool) -> Result<()> {
    let relative = path
        .strip_prefix("/")?
        .to_str()
        .context("internal exclusion path is not UTF-8")?;
    let pattern = format!("{}:{relative}", if prefix { "pp" } else { "pf" });
    if !excludes.contains(&pattern) {
        excludes.push(pattern);
    }
    Ok(())
}

fn clean_stale_staging<F>(
    staging: &Path,
    selected: &[&ContainerAudit],
    service_path_count: usize,
    stageable: F,
) -> Result<()>
where
    F: Fn(&MountAudit) -> bool,
{
    let selected_ids: HashSet<_> = selected
        .iter()
        .map(|container| container.id.as_str())
        .collect();
    let mounts = staging.join("mounts");
    clean_child_directories(&mounts, |name| {
        name.to_str()
            .is_some_and(|name| selected_ids.contains(name))
    })?;
    for container in selected {
        let allowed_positions: HashSet<_> = container
            .mounts
            .iter()
            .enumerate()
            .filter(|(_, mount)| stageable(mount))
            .map(|(position, _)| position.to_string())
            .collect();
        clean_child_directories(&mounts.join(&container.id), |name| {
            name.to_str()
                .is_some_and(|name| allowed_positions.contains(name))
        })?;
    }

    let services = staging.join("services");
    if service_path_count == 0 {
        remove_staging_path(&services)?;
    } else {
        clean_child_directories(&services, |name| {
            name.to_str().is_some_and(|name| {
                name.parse::<usize>().is_ok_and(|position| {
                    position < service_path_count && name == position.to_string()
                })
            })
        })?;
    }

    let postgres = staging.join("postgres");
    match fs::symlink_metadata(&postgres) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            fs::remove_dir_all(&postgres)?;
        }
        Ok(_) => fs::remove_file(&postgres)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn clean_child_directories<F>(path: &Path, keep: F) -> Result<()>
where
    F: Fn(&std::ffi::OsStr) -> bool,
{
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_dir() || metadata.file_type().is_symlink() => {
            fs::remove_file(path)?;
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    create_private_dir(path)?;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if !keep(&entry.file_name()) || !metadata.is_dir() || metadata.file_type().is_symlink() {
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
    }
    Ok(())
}

fn remove_staging_path(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            fs::remove_dir_all(path)?;
        }
        Ok(_) => fs::remove_file(path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn inventory_cleanup_keeps_current_unknown_and_symlink_files() {
        let temp = tempfile::tempdir().unwrap();
        let current = "test-host-20260912T120000000000000Z-42";
        let old = temp
            .path()
            .join("test-host-20260101T120000000000000Z-41.json");
        let unknown = temp.path().join("test-host-not-an-archive.json");
        let kept = temp.path().join(format!("{current}.json"));
        for path in [&old, &unknown, &kept] {
            fs::write(path, "{}").unwrap();
            File::open(path)
                .unwrap()
                .set_times(
                    std::fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH),
                )
                .unwrap();
        }
        let link = temp
            .path()
            .join("test-host-20260101T120000000000000Z-40.json");
        std::os::unix::fs::symlink(&unknown, &link).unwrap();
        clean_inventory(temp.path(), current).unwrap();
        assert!(!old.exists());
        assert!(unknown.exists() && kept.exists());
        assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
    }

    #[test]
    fn frequent_heartbeats_do_not_persist_until_interval_or_phase_change() {
        let temp = tempfile::tempdir().unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let job = index.start_job("backup").unwrap();
        let callback = |_| {};
        let mut reporter = ProgressReporter::new(&index, job, None, &callback);
        reporter.report_phase(BackupPhase::Preparing);
        let initial = index.latest_job("backup").unwrap().unwrap().updated_at;
        for _ in 0..100 {
            reporter.heartbeat();
        }
        assert_eq!(
            index.latest_job("backup").unwrap().unwrap().updated_at,
            initial
        );
        reporter.report_phase(BackupPhase::CreatingArchive);
        assert_eq!(
            index.latest_job("backup").unwrap().unwrap().phase,
            Some(BackupPhase::CreatingArchive.as_str().to_owned())
        );
    }

    #[tokio::test]
    async fn queued_operation_waits_for_exclusive_access_and_releases_it() {
        let temp = tempfile::tempdir().unwrap();
        let first = LocalLock::acquire(temp.path(), LockMode::Exclusive).unwrap();
        let directory = temp.path().to_owned();
        let waiting = tokio::spawn(async move {
            LocalLock::acquire_when_available(
                &directory,
                LockMode::Exclusive,
                std::time::Duration::from_secs(2),
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        drop(first);
        let next = waiting.await.unwrap().unwrap();
        assert!(LocalLock::acquire(temp.path(), LockMode::Exclusive).is_err());
        drop(next);
        LocalLock::acquire(temp.path(), LockMode::Exclusive).unwrap();
    }

    #[tokio::test]
    async fn queued_operation_timeout_does_not_unlock_an_active_job() {
        let temp = tempfile::tempdir().unwrap();
        let _first = LocalLock::acquire(temp.path(), LockMode::Exclusive).unwrap();
        let error = LocalLock::acquire_when_available(
            temp.path(),
            LockMode::Exclusive,
            std::time::Duration::from_millis(25),
        )
        .await
        .err()
        .unwrap();
        assert!(error.to_string().contains("timed out"));
        assert!(LocalLock::is_held(temp.path()).unwrap());
    }

    #[tokio::test]
    async fn queued_operation_does_not_retry_invalid_state_paths() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file");
        fs::write(&path, b"").unwrap();
        let error = LocalLock::acquire_when_available(
            &path,
            LockMode::Exclusive,
            std::time::Duration::from_secs(1),
        )
        .await
        .err()
        .unwrap();
        assert!(!error.to_string().contains("timed out"));
    }

    #[test]
    fn identifies_only_official_postgres_images() {
        assert!(is_official_postgres("postgres:17"));
        assert!(is_official_postgres("docker.io/library/postgres:16"));
        assert!(!is_official_postgres("example/postgres:17"));
        assert!(!is_official_postgres("postgis/postgis:17"));
    }

    #[test]
    fn exclusive_lock_refuses_second_writer() {
        let temp = tempfile::tempdir().unwrap();
        let _first = LocalLock::acquire(temp.path(), LockMode::Exclusive).unwrap();
        assert!(LocalLock::acquire(temp.path(), LockMode::Exclusive).is_err());
    }

    /// A shared repository lock held by another process (a running restore).
    fn foreign_shared_hold(state_dir: &Path) -> File {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(state_dir.join(LOCK_FILE))
            .unwrap();
        // SAFETY: flock only reads the valid descriptor.
        assert_eq!(
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) },
            0
        );
        file
    }

    #[tokio::test]
    async fn shared_lock_is_refused_while_a_writer_waits() {
        let temp = tempfile::tempdir().unwrap();
        let reader = foreign_shared_hold(temp.path());
        let directory = temp.path().to_owned();
        let writer = tokio::spawn(async move {
            LocalLock::acquire_when_available(
                &directory,
                LockMode::Exclusive,
                std::time::Duration::from_secs(10),
            )
            .await
        });
        // The writer takes its intent lock on the first attempt.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!writer.is_finished());

        // New readers fail fast with the busy error instead of overtaking it.
        let error = LocalLock::acquire(temp.path(), LockMode::Shared)
            .err()
            .unwrap();
        assert!(is_would_block(&error));
        assert_eq!(crate::ui::classify_error(&error), "busy");
        // Waiting readers keep yielding to the writer.
        assert!(
            LocalLock::acquire_when_available(
                temp.path(),
                LockMode::Shared,
                std::time::Duration::from_millis(300),
            )
            .await
            .is_err()
        );
        // A second writer fails fast too; the first keeps its place.
        assert!(LocalLock::acquire(temp.path(), LockMode::Exclusive).is_err());

        // Once the running reader finishes, the waiting writer gets the lock.
        drop(reader);
        let writer = writer.await.unwrap().unwrap();
        assert!(LocalLock::acquire(temp.path(), LockMode::Shared).is_err());
        drop(writer);
        LocalLock::acquire(temp.path(), LockMode::Shared).unwrap();
    }

    #[test]
    fn shared_locks_coexist_without_a_waiting_writer() {
        let temp = tempfile::tempdir().unwrap();
        let _reader = foreign_shared_hold(temp.path());
        let first = LocalLock::acquire(temp.path(), LockMode::Shared).unwrap();
        let second = LocalLock::acquire(temp.path(), LockMode::Shared).unwrap();
        // A fail-fast writer that cannot get the lock does not keep its intent.
        assert!(LocalLock::acquire(temp.path(), LockMode::Exclusive).is_err());
        drop((first, second));
        LocalLock::acquire(temp.path(), LockMode::Shared).unwrap();
        assert!(LocalLock::acquire(temp.path(), LockMode::Exclusive).is_err());
    }

    #[tokio::test]
    async fn nested_shared_lock_does_not_yield_to_a_writer_waiting_for_it() {
        let temp = tempfile::tempdir().unwrap();
        let outer = LocalLock::acquire(temp.path(), LockMode::Shared).unwrap();
        let directory = temp.path().to_owned();
        let writer = tokio::spawn(async move {
            LocalLock::acquire_when_available(
                &directory,
                LockMode::Exclusive,
                std::time::Duration::from_secs(10),
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!writer.is_finished());
        // The operation holding `outer` may lock again and finish.
        let inner = LocalLock::acquire(temp.path(), LockMode::Shared).unwrap();
        drop(inner);
        drop(outer);
        drop(writer.await.unwrap().unwrap());
    }

    #[test]
    fn lock_files_are_private_and_never_followed() {
        let temp = tempfile::tempdir().unwrap();
        drop(LocalLock::acquire(temp.path(), LockMode::Exclusive).unwrap());
        for name in [LOCK_FILE, INTENT_LOCK_FILE] {
            let metadata = fs::symlink_metadata(temp.path().join(name)).unwrap();
            assert!(metadata.is_file());
            assert_eq!(metadata.mode() & 0o077, 0, "{name}");
        }

        for name in [LOCK_FILE, INTENT_LOCK_FILE] {
            let state = tempfile::tempdir().unwrap();
            let target = state.path().join("target");
            std::os::unix::fs::symlink(&target, state.path().join(name)).unwrap();
            for mode in [LockMode::Shared, LockMode::Exclusive] {
                assert!(LocalLock::acquire(state.path(), mode).is_err(), "{name}");
            }
            assert!(!target.exists());
        }

        // The activity file is readable by design, but never followed either.
        let state = tempfile::tempdir().unwrap();
        let target = state.path().join("target");
        std::os::unix::fs::symlink(&target, state.path().join(ACTIVITY_FILE)).unwrap();
        assert!(LocalLock::acquire(state.path(), LockMode::Exclusive).is_err());
        assert!(!target.exists());
        assert!(writer_activity_observed(state.path()).is_err());
    }

    /// What the desktop user can do with a file it may read: `flock` works
    /// on read-only descriptors, even exclusively.
    fn reader_flock(path: &Path) -> File {
        let file = File::open(path).unwrap();
        // SAFETY: flock only reads the valid descriptor.
        assert_eq!(
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        file
    }

    #[test]
    fn setup_scripts_keep_lock_files_root_only() {
        let profile = include_str!("../scripts/setup-profile.sh");
        assert!(profile.contains(&format!("\nlock=\"/var/lib/boxup/$profile/{LOCK_FILE}\"\n")));
        assert!(profile.contains(&format!(
            "\nlegacy_lock=\"/var/lib/boxup/$profile/{LEGACY_LOCK_FILE}\"\n"
        )));
        assert!(profile.contains(&format!(
            "\nactivity=\"/var/lib/boxup/$profile/{ACTIVITY_FILE}\"\n"
        )));
        assert!(profile.contains("\ninstall -m 0600 -o root -g root /dev/null \"$lock\"\n"));
        assert!(profile.contains("\ninstall -m 0644 -o root -g root /dev/null \"$activity\"\n"));
        // The browse user gets search access to the state directory only;
        // no lock file ever carries an ACL entry for it.
        let acl_lines: Vec<_> = profile
            .lines()
            .filter(|line| line.contains("setfacl"))
            .collect();
        assert!(!acl_lines.is_empty());
        for line in acl_lines {
            for name in ["$lock", "$legacy_lock", "$activity", ".lock"] {
                assert!(!line.contains(name), "{line}");
            }
        }
        let automation = include_str!("../scripts/setup-automation.sh");
        assert!(automation.contains(&format!(
            "\nautomation_lock=\"$state_dir/{AUTOMATION_LOCK_FILE}\"\n"
        )));
    }

    #[test]
    fn lock_files_another_user_could_open_are_refused() {
        for name in [LOCK_FILE, INTENT_LOCK_FILE] {
            for mode in [0o640, 0o604] {
                let state = tempfile::tempdir().unwrap();
                let path = state.path().join(name);
                fs::write(&path, b"").unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
                for lock in [LockMode::Shared, LockMode::Exclusive] {
                    let error = LocalLock::acquire(state.path(), lock).err().unwrap();
                    assert!(!is_would_block(&error), "{name}");
                    assert!(error.to_string().contains("private regular file"), "{name}");
                }
            }
        }
    }

    #[test]
    fn unprivileged_readers_cannot_block_the_repository_lock() {
        let temp = tempfile::tempdir().unwrap();
        drop(LocalLock::acquire(temp.path(), LockMode::Exclusive).unwrap());

        // Installations from Boxup 0.2.0 gave the desktop user a read ACL on
        // `boxup.lock`. Holding it exclusively no longer blocks anything.
        let legacy = temp.path().join(LEGACY_LOCK_FILE);
        fs::write(&legacy, b"").unwrap();
        fs::set_permissions(&legacy, fs::Permissions::from_mode(0o640)).unwrap();
        let _legacy_hold = reader_flock(&legacy);

        // The activity file is the only state the reader may open. Its
        // `flock` is unrelated, and a read-only descriptor can only take
        // record read locks, which never conflict with the writer's.
        let activity = temp.path().join(ACTIVITY_FILE);
        assert_eq!(
            fs::symlink_metadata(&activity).unwrap().mode() & 0o7777,
            0o644
        );
        let reader = reader_flock(&activity);
        let write = activity_record(libc::F_WRLCK);
        // SAFETY: fcntl reads the valid descriptor and the initialized record.
        assert_ne!(
            unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_OFD_SETLK, &write) },
            0
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF)
        );
        let read = activity_record(libc::F_RDLCK);
        // SAFETY: as above.
        assert_eq!(
            unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_OFD_SETLK, &read) },
            0
        );

        let writer = LocalLock::acquire(temp.path(), LockMode::Exclusive).unwrap();
        drop(writer);
        let reader_lock = LocalLock::acquire(temp.path(), LockMode::Shared).unwrap();
        drop(reader_lock);
        drop(reader);
    }

    #[test]
    fn unprivileged_status_sees_writer_activity_without_the_repository_lock() {
        let temp = tempfile::tempdir().unwrap();
        let me = nix::unistd::geteuid().as_raw();
        let desktop_user = me.wrapping_add(1);
        assert!(!LocalLock::is_held_as(temp.path(), desktop_user).unwrap());

        let writer = LocalLock::acquire(temp.path(), LockMode::Exclusive).unwrap();
        // The reader never opens the repository lock: make it unopenable.
        let lock = temp.path().join(LOCK_FILE);
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(LocalLock::is_held_as(temp.path(), desktop_user).unwrap());
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(LocalLock::is_held(temp.path()).unwrap());
        drop(writer);
        assert!(!LocalLock::is_held_as(temp.path(), desktop_user).unwrap());
        assert!(!LocalLock::is_held(temp.path()).unwrap());

        // Shared holders (restores) are not writers, as before.
        let reader = LocalLock::acquire(temp.path(), LockMode::Shared).unwrap();
        assert!(!LocalLock::is_held_as(temp.path(), desktop_user).unwrap());
        assert!(!LocalLock::is_held(temp.path()).unwrap());
        drop(reader);

        // Services create files with UMask=0077; the writer restores the
        // readable mode.
        let activity = temp.path().join(ACTIVITY_FILE);
        fs::set_permissions(&activity, fs::Permissions::from_mode(0o600)).unwrap();
        let writer = LocalLock::acquire(temp.path(), LockMode::Exclusive).unwrap();
        assert_eq!(
            fs::symlink_metadata(&activity).unwrap().mode() & 0o7777,
            0o644
        );
        assert!(LocalLock::is_held_as(temp.path(), desktop_user).unwrap());
        drop(writer);
        assert!(!LocalLock::is_held_as(temp.path(), desktop_user).unwrap());
    }

    #[test]
    fn internal_excludes_are_literal_borg_patterns() {
        let mut excludes = Vec::new();
        add_internal_exclude(
            &mut excludes,
            Path::new("/var/lib/boxup/index.sqlite3"),
            false,
        )
        .unwrap();
        add_internal_exclude(&mut excludes, Path::new("/var/cache/boxup"), true).unwrap();
        add_internal_exclude(&mut excludes, Path::new("/var/lib/boxup-recovery"), true).unwrap();
        assert_eq!(
            excludes,
            [
                "pf:var/lib/boxup/index.sqlite3",
                "pp:var/cache/boxup",
                "pp:var/lib/boxup-recovery"
            ]
        );
    }

    #[test]
    fn missing_configured_sources_fail_before_backup() {
        let temp = tempfile::tempdir().unwrap();
        let present = temp.path().join("present");
        fs::create_dir(&present).unwrap();
        let missing = temp.path().join("missing");

        let error = available_sources(&[present, missing]).unwrap_err();

        assert!(format!("{error:#}").contains("configured backup source is absent"));
    }

    #[test]
    fn user_errors_are_actionable_without_exposing_paths() {
        let error = anyhow::anyhow!("/secret/source: Permission denied");
        assert_eq!(
            user_error_message("backup", &error),
            "backup failed: configured data could not be read"
        );
    }

    #[tokio::test]
    async fn timed_out_external_process_is_terminated_and_reaped() {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("blocking-command");
        let pid_path = temp.path().join("pid");
        let descendant_pid_path = temp.path().join("descendant-pid");
        fs::write(
            &script,
            "#!/bin/sh\nset -eu\nprintf '%s' \"$$\" >\"$1\"\n/bin/sh -c 'trap \"\" TERM; exec /usr/bin/sleep 30' &\nprintf '%s' \"$!\" >\"$2\"\n",
        )
        .unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&script, permissions).unwrap();
        let mut command = Command::new(&script);
        command.arg(&pid_path).arg(&descendant_pid_path);
        let started = std::time::Instant::now();
        let error = checked_output(command, false, std::time::Duration::from_millis(200))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("timed out"));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));

        let pid: libc::pid_t = fs::read_to_string(pid_path).unwrap().parse().unwrap();
        let descendant_pid: libc::pid_t = fs::read_to_string(descendant_pid_path)
            .unwrap()
            .parse()
            .unwrap();
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        for _ in 0..20 {
            let state = fs::read_to_string(format!("/proc/{descendant_pid}/stat"))
                .ok()
                .and_then(|value| value.split_whitespace().nth(2).map(str::to_owned));
            if state.as_deref().is_none_or(|state| state == "Z") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let descendant_state = fs::read_to_string(format!("/proc/{descendant_pid}/stat"))
            .ok()
            .and_then(|value| value.split_whitespace().nth(2).map(str::to_owned));
        assert!(descendant_state.as_deref().is_none_or(|state| state == "Z"));
        let mut status = 0;
        // SAFETY: waitpid only writes to the valid status pointer; the PID came from our child.
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        assert_eq!(waited, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[tokio::test]
    async fn internal_operations_have_an_enforced_timeout() {
        let error = bounded_operation(
            "test operation",
            std::time::Duration::from_millis(20),
            std::future::pending::<Result<()>>(),
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("test operation timed out"));
    }

    const SECRET_TOKEN: &str = "s3cr3t-token-value";

    fn notification_config(root: &Path) -> Config {
        let mut config: Config = toml::from_str(include_str!("../examples/desktop.toml")).unwrap();
        config.backup.state_dir = root.join("state");
        config.index.path = root.join("index.sqlite3");
        config.notifications.enabled = true;
        config.notifications.discord_webhook_file = Some(root.join("discord"));
        config.notifications.webhook_file = Some(root.join("webhook"));
        config.notifications.healthcheck_file = Some(root.join("healthcheck"));
        config.validate().unwrap();
        create_private_dir(&config.backup.state_dir).unwrap();
        config
    }

    fn write_endpoint(path: &Path, url: &str, mode: u32) {
        fs::write(path, format!("{url}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn event<'a>(kind: &'a str, success: bool) -> JobEvent<'a> {
        JobEvent {
            kind,
            success,
            message: None,
            archive: None,
        }
    }

    #[test]
    fn notification_targets_follow_master_switch_and_channel_rules() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = notification_config(temp.path());
        let channels = |config: &Config, event: &JobEvent<'_>| {
            notification_targets(config, event)
                .into_iter()
                .map(|(channel, _)| channel)
                .collect::<Vec<_>>()
        };
        use NotificationChannel::{Discord, Healthcheck, Webhook};
        assert_eq!(
            channels(&config, &event("backup", true)),
            [Discord, Healthcheck]
        );
        assert_eq!(
            channels(&config, &event("backup", false)),
            [Discord, Webhook, Healthcheck]
        );
        assert_eq!(
            channels(&config, &event("rehearsal", false)),
            [Discord, Webhook]
        );
        assert_eq!(channels(&config, &event("check", true)), [Discord]);
        config.notifications.notify_success = true;
        assert_eq!(channels(&config, &event("index", true)), [Discord, Webhook]);
        config.notifications.enabled = false;
        assert!(channels(&config, &event("backup", false)).is_empty());
    }

    #[test]
    fn webhook_payload_has_the_documented_shape() {
        let temp = tempfile::tempdir().unwrap();
        let config = notification_config(temp.path());
        let timestamp = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let payload = webhook_payload(
            &config,
            &JobEvent {
                kind: "backup",
                success: true,
                message: Some("Completed with note: files changed while being read"),
                archive: Some("desktop-20260101T000000Z-1"),
            },
            timestamp,
        );
        assert_eq!(
            payload,
            serde_json::json!({
                "host": "desktop",
                "event": "backup",
                "status": "success",
                "message": "Completed with note: files changed while being read",
                "archive": "desktop-20260101T000000Z-1",
                "timestamp": "2023-11-14T22:13:20Z",
            })
        );
        let failure = webhook_payload(&config, &event("check", false), timestamp);
        assert_eq!(failure["status"], "failure");
        assert_eq!(failure["message"], "check failed");
        assert!(failure.get("archive").is_none());
        assert_eq!(
            discord_payload(&config, &event("rehearsal", false))["content"],
            "Boxup rehearsal failed on desktop"
        );
        assert_eq!(
            healthcheck_url("https://hc-ping.example/uuid/", false),
            "https://hc-ping.example/uuid/fail"
        );
        assert_eq!(
            healthcheck_url("https://hc-ping.example/uuid", true),
            "https://hc-ping.example/uuid"
        );
    }

    #[test]
    fn endpoint_validation_accepts_only_safe_https_urls() {
        use NotificationChannel::{Discord, Healthcheck, Webhook};
        for (channel, url) in [
            (Discord, "https://discord.com/api/webhooks/1/token"),
            (Webhook, "https://ntfy.example/topic"),
            (Webhook, "https://gotify.example/message?token=abc"),
            (Healthcheck, "https://hc-ping.com/0f2c-uuid"),
        ] {
            validate_endpoint(channel, url).unwrap();
        }
        for (channel, url) in [
            (Discord, "https://example.com/api/webhooks/1/token"),
            (Webhook, "http://ntfy.example/topic"),
            (Webhook, "https:///no-host"),
            (Webhook, "file:///etc/shadow"),
            (Webhook, "https://example.com/a b"),
            (Webhook, "https://example.com/\"quoted"),
            (Webhook, "https://example.com/back\\slash"),
            (Webhook, "https://example.com/new\nline"),
            (Webhook, ""),
            (Healthcheck, "https://hc-ping.com/uuid?create=1"),
            (Healthcheck, "https://hc-ping.com/uuid#fragment"),
        ] {
            let error = validate_endpoint(channel, url).unwrap_err();
            if url.len() > 12 {
                assert!(!format!("{error:#}").contains(url), "{url}");
            }
        }
        let long = format!("https://example.com/{}", "a".repeat(ENDPOINT_URL_MAX_LEN));
        assert!(validate_endpoint(Webhook, &long).is_err());
    }

    #[test]
    fn endpoint_file_must_be_private_regular_and_not_a_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let url = format!("https://ntfy.example/{SECRET_TOKEN}");
        let private = temp.path().join("private");
        write_endpoint(&private, &url, 0o600);
        assert_eq!(
            read_endpoint(&private, NotificationChannel::Webhook).unwrap(),
            url
        );

        let shared = temp.path().join("shared");
        write_endpoint(&shared, &url, 0o644);
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&private, &link).unwrap();
        let oversized = temp.path().join("oversized");
        write_endpoint(&oversized, &"a".repeat(8192), 0o600);
        for path in [&shared, &link, &oversized, &temp.path().join("missing")] {
            let error = read_endpoint(path, NotificationChannel::Webhook).unwrap_err();
            assert!(!format!("{error:#}").contains(SECRET_TOKEN));
        }
    }

    #[test]
    fn curl_request_keeps_endpoint_out_of_argv_and_environment() {
        let temp = tempfile::tempdir().unwrap();
        let url = format!("https://ntfy.example/{SECRET_TOKEN}");
        let request = curl_request(
            Path::new(CURL_PATH),
            temp.path(),
            &url,
            "application/json",
            b"{}".to_vec(),
        )
        .unwrap();
        let command = request.command.as_std();
        assert_eq!(command.get_program(), CURL_PATH);
        let arguments: Vec<String> = command
            .get_args()
            .map(|argument| argument.to_str().unwrap().to_owned())
            .collect();
        // curl honors -q (skip .curlrc) only as the very first argument.
        assert_eq!(arguments[0], "-q");
        assert!(
            arguments
                .iter()
                .all(|argument| !argument.contains(SECRET_TOKEN) && !argument.contains("ntfy"))
        );
        let config_position = arguments
            .iter()
            .position(|argument| argument == "--config")
            .unwrap();
        assert_eq!(
            Path::new(&arguments[config_position + 1]),
            request.config_file.path()
        );
        assert!(
            arguments
                .windows(2)
                .any(|pair| pair == ["--proto", "=https"])
        );
        assert!(
            arguments
                .windows(2)
                .any(|pair| pair == ["--data-binary", "@-"])
        );
        let environment: Vec<_> = command.get_envs().collect();
        assert_eq!(
            environment,
            [(
                std::ffi::OsStr::new("PATH"),
                Some(std::ffi::OsStr::new("/usr/bin:/bin"))
            )]
        );
        assert_eq!(
            fs::read_to_string(request.config_file.path()).unwrap(),
            format!("url = \"{url}\"\n")
        );
        assert_eq!(
            fs::metadata(request.config_file.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let config_path = request.config_file.path().to_path_buf();
        drop(request);
        assert!(!config_path.exists());
    }

    fn fake_curl(directory: &Path, exit_code: u8) -> PathBuf {
        let script = directory.join("fake-curl");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nset -eu\nlog=$(dirname \"$0\")\nprintf '%s\\n' \"$@\" >\"$log/argv\"\ncat >\"$log/stdin\"\nprevious=''\nfor argument in \"$@\"; do\n  if [ \"$previous\" = --config ]; then cp \"$argument\" \"$log/curl-config\"; fi\n  previous=$argument\ndone\nexit {exit_code}\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        script
    }

    #[tokio::test]
    async fn delivery_passes_endpoint_only_through_the_private_curl_config() {
        let temp = tempfile::tempdir().unwrap();
        let config = notification_config(temp.path());
        let tools = temp.path().join("tools");
        fs::create_dir(&tools).unwrap();
        let curl = fake_curl(&tools, 0);
        let webhook = format!("https://ntfy.example/{SECRET_TOKEN}");
        write_endpoint(
            config.notifications.webhook_file.as_ref().unwrap(),
            &webhook,
            0o600,
        );
        let backup = JobEvent {
            kind: "backup",
            success: false,
            message: Some("backup failed: configured data could not be read"),
            archive: None,
        };

        deliver_notification(
            &curl,
            &config,
            NotificationChannel::Webhook,
            config.notifications.webhook_file.as_ref().unwrap(),
            &backup,
        )
        .await
        .unwrap();
        let argv = fs::read_to_string(tools.join("argv")).unwrap();
        assert!(!argv.contains(SECRET_TOKEN));
        assert_eq!(
            fs::read_to_string(tools.join("curl-config")).unwrap(),
            format!("url = \"{webhook}\"\n")
        );
        let body: serde_json::Value =
            serde_json::from_slice(&fs::read(tools.join("stdin")).unwrap()).unwrap();
        assert_eq!(body["host"], "desktop");
        assert_eq!(body["event"], "backup");
        assert_eq!(body["status"], "failure");
        assert_eq!(
            body["message"],
            "backup failed: configured data could not be read"
        );

        let ping = format!("https://hc-ping.example/{SECRET_TOKEN}");
        write_endpoint(
            config.notifications.healthcheck_file.as_ref().unwrap(),
            &ping,
            0o600,
        );
        deliver_notification(
            &curl,
            &config,
            NotificationChannel::Healthcheck,
            config.notifications.healthcheck_file.as_ref().unwrap(),
            &backup,
        )
        .await
        .unwrap();
        assert!(
            !fs::read_to_string(tools.join("argv"))
                .unwrap()
                .contains(SECRET_TOKEN)
        );
        assert_eq!(
            fs::read_to_string(tools.join("curl-config")).unwrap(),
            format!("url = \"{ping}/fail\"\n")
        );
        assert_eq!(
            fs::read_to_string(tools.join("stdin")).unwrap(),
            "backup failed: configured data could not be read"
        );

        let failing = fake_curl(&tools, 22);
        let warning = deliver_notification(
            &failing,
            &config,
            NotificationChannel::Webhook,
            config.notifications.webhook_file.as_ref().unwrap(),
            &backup,
        )
        .await
        .unwrap_err();
        assert!(warning.contains("curl notification failed"));
        assert!(!warning.contains(SECRET_TOKEN));
        assert!(
            fs::read_dir(&config.backup.state_dir)
                .unwrap()
                .all(|entry| !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".curl-"))
        );
    }

    #[test]
    fn redaction_removes_endpoint_from_diagnostics() {
        let url = format!("https://hc-ping.example/{SECRET_TOKEN}/");
        let message = format!("failed for {url} and {}fail", url.trim_end_matches('/'));
        let redacted = redact_endpoint(&message, &url);
        assert!(!redacted.contains(SECRET_TOKEN));
        assert!(redacted.contains("[redacted endpoint]"));
    }

    struct CheckBackend {
        fail: bool,
    }

    #[async_trait::async_trait]
    impl Backend for CheckBackend {
        async fn preflight(&self) -> Result<()> {
            Ok(())
        }

        async fn repository_exists(&self) -> Result<bool> {
            Ok(true)
        }

        async fn init_repository(&self) -> Result<()> {
            bail!("not used")
        }

        async fn repository_identity(&self) -> Result<crate::domain::RepositoryIdentity> {
            bail!("not used")
        }

        async fn list_snapshots(&self) -> Result<Vec<Snapshot>> {
            bail!("not used")
        }

        async fn list_files(
            &self,
            _snapshot: &str,
            _path: Option<&str>,
        ) -> Result<crate::backend::FileStream> {
            bail!("not used")
        }

        async fn create(&self, _request: &CreateRequest) -> Result<BackupResult> {
            bail!("not used")
        }

        async fn extract(&self, _snapshot: &str, _paths: &[String], _target: &Path) -> Result<()> {
            bail!("not used")
        }

        async fn mount(&self, _snapshot: &str, _target: &Path) -> Result<()> {
            bail!("not used")
        }

        async fn umount(&self, _target: &Path) -> Result<()> {
            bail!("not used")
        }

        async fn diff(
            &self,
            _a: &str,
            _b: &str,
            _path: Option<&str>,
        ) -> Result<crate::backend::DiffStream> {
            bail!("not used")
        }

        async fn prune(&self, _prefix: &str, _keep: (u32, u32, u32), _dry_run: bool) -> Result<()> {
            bail!("not used")
        }

        async fn compact(&self) -> Result<()> {
            bail!("not used")
        }

        async fn check(&self, _verify_data: bool) -> Result<()> {
            ensure!(!self.fail, "repository check exploded");
            Ok(())
        }

        async fn key_export(&self, _destination: &Path) -> Result<()> {
            bail!("not used")
        }
    }

    #[tokio::test]
    async fn notification_failures_never_change_the_job_result() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = notification_config(temp.path());
        config.notifications.notify_success = true;
        // Group-readable endpoint files are refused before curl could start.
        for path in config.notifications.endpoint_files() {
            write_endpoint(path, &format!("https://ntfy.example/{SECRET_TOKEN}"), 0o644);
        }
        let index = Index::open(&config.index.path).unwrap();

        JobRunner::new(&config, &CheckBackend { fail: false }, &index)
            .check(false)
            .await
            .unwrap();
        let job = index.latest_job("check").unwrap().unwrap();
        assert_eq!(job.state, crate::domain::JobState::Succeeded);

        let error = JobRunner::new(&config, &CheckBackend { fail: true }, &index)
            .check(false)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("repository check exploded"));
        let job = index.latest_job("check").unwrap().unwrap();
        assert_eq!(job.state, crate::domain::JobState::Failed);
        assert_eq!(
            job.message.as_deref(),
            Some("check failed: the backup destination could not be reached or verified")
        );
    }
}
