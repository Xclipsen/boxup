use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use futures::{Stream, TryStreamExt};
use nix::fcntl::{OFlag, RenameFlags, open, renameat2};
use nix::sys::stat::{Mode, SFlag, fstat};
use nix::unistd::Uid;
use serde::{Deserialize, Deserializer, de};
use serde_json::Value;
use thiserror::Error;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::backend::{Backend, DiffStream, FileStream};
use crate::config::{Config, RepositoryConfig, validate_id};
use crate::domain::{
    ArchiveItem, BackupNote, BackupResult, CreateProgress, CreateRequest, DiffEntry,
    ExtractProgress, FileType, RepositoryIdentity, Snapshot,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorgExit {
    Success,
    Warning(i32),
}

#[derive(Debug)]
pub struct BorgOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit: BorgExit,
}

#[derive(Debug, Error)]
pub enum BorgError {
    #[error("Borg completed with warnings: {message}")]
    WarningExit { message: String },
    #[error("Borg exited with error code {code}: {message}")]
    ErrorExit { code: i32, message: String },
    #[error("Borg was terminated by a signal")]
    Signaled,
    #[error("Borg emitted invalid JSON: {0}")]
    InvalidJson(#[from] serde_json::Error),
}

#[derive(Clone)]
pub struct BorgRunner {
    repository: RepositoryConfig,
    cache_dir: PathBuf,
}

impl BorgRunner {
    pub fn new(repository: RepositoryConfig, cache_dir: PathBuf) -> Self {
        Self {
            repository,
            cache_dir,
        }
    }

    pub async fn run<I, S>(&self, args: I, cwd: Option<&Path>, admin: bool) -> Result<BorgOutput>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let (mut command, passphrase) = self.command(args, cwd, admin).await?;
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = spawn_with_passphrase(command, passphrase).await?;
        let mut process_group = ProcessGroupGuard::new(&child);
        let stdout = child.stdout.take().context("Borg stdout unavailable")?;
        let stderr = child.stderr.take().context("Borg stderr unavailable")?;
        let (status, stdout, stderr) = tokio::join!(
            child.wait(),
            crate::pipe::read_limited(stdout, 16 * 1024 * 1024),
            crate::pipe::read_capped(stderr, 64 * 1024)
        );
        process_group.disarm();
        classify_output(status?.code(), stdout?, stderr?.0)
    }

    async fn run_extract_with_progress<I, S>(
        &self,
        args: I,
        cwd: &Path,
        progress: tokio::sync::watch::Sender<ExtractProgress>,
    ) -> Result<BorgOutput>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let (mut command, passphrase) = self.command(args, Some(cwd), false).await?;
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = spawn_with_passphrase(command, passphrase).await?;
        let mut process_group = ProcessGroupGuard::new(&child);
        let stdout = child.stdout.take().context("Borg stdout was unavailable")?;
        let stderr = child.stderr.take().context("Borg stderr was unavailable")?;
        let stdout_task =
            tokio::spawn(async move { crate::pipe::read_limited(stdout, 16 * 1024 * 1024).await });
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr);
            loop {
                let line = match crate::pipe::next_line(&mut lines, 64 * 1024).await {
                    Ok(Some(line)) => line,
                    Ok(None) => break,
                    Err(error) if error.kind() == std::io::ErrorKind::InvalidData => continue,
                    Err(error) => return Err(error.into()),
                };
                let Ok(event) = serde_json::from_str::<BorgProgressLine>(&line) else {
                    continue;
                };
                if event.kind.as_deref() == Some("progress_percent")
                    && event.msgid.as_deref() == Some("extract")
                    && !event.finished
                {
                    if let (Some(current), Some(total)) = (event.current, event.total) {
                        if total > 0 {
                            let _ = progress.send(ExtractProgress {
                                current: current.min(total),
                                total,
                            });
                        }
                    }
                }
            }
            Result::<()>::Ok(())
        });
        let status = child.wait().await.context("failed to wait for Borg")?;
        process_group.disarm();
        let stdout = stdout_task.await.context("Borg stdout task failed")??;
        stderr_task.await.context("Borg progress task failed")??;
        // Progress JSON contains archive paths, so never include raw stderr in errors.
        classify_output(status.code(), stdout, Vec::new())
    }

    async fn run_create_with_progress<I, S>(
        &self,
        args: I,
        progress: tokio::sync::watch::Sender<CreateProgress>,
        mut cancel: tokio::sync::watch::Receiver<bool>,
    ) -> Result<BorgOutput>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let (mut command, passphrase) = self.command(args, None, false).await?;
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = spawn_with_passphrase(command, passphrase).await?;
        let mut process_group = ProcessGroupGuard::new(&child);
        let stdout = child.stdout.take().context("Borg stdout was unavailable")?;
        let stderr = child.stderr.take().context("Borg stderr was unavailable")?;
        let stdout_task =
            tokio::spawn(async move { crate::pipe::read_limited(stdout, 16 * 1024 * 1024).await });
        let progress_output = progress.clone();
        let stderr_task = tokio::spawn(async move {
            let mut diagnostics = Vec::new();
            let mut lines = BufReader::new(stderr);
            loop {
                let line = match crate::pipe::next_line(&mut lines, 64 * 1024).await {
                    Ok(Some(line)) => line,
                    Ok(None) => break,
                    Err(error) if error.kind() == std::io::ErrorKind::InvalidData => continue,
                    Err(error) => return Err(error.into()),
                };
                if let Ok(event) = serde_json::from_str::<BorgCreateProgressLine>(&line) {
                    if event.kind.as_deref() == Some("archive_progress") && !event.finished {
                        if let (
                            Some(files),
                            Some(original_bytes),
                            Some(compressed_bytes),
                            Some(deduplicated_bytes),
                        ) = (
                            event.files,
                            event.original_bytes,
                            event.compressed_bytes,
                            event.deduplicated_bytes,
                        ) {
                            let _ = progress_output.send(CreateProgress {
                                files,
                                original_bytes,
                                compressed_bytes,
                                deduplicated_bytes,
                            });
                        }
                    }
                    if event.kind.as_deref() == Some("log_message")
                        && event
                            .level_name
                            .as_deref()
                            .is_some_and(|level| matches!(level, "WARNING" | "ERROR" | "CRITICAL"))
                    {
                        append_borg_diagnostic(
                            &mut diagnostics,
                            event.message.as_deref().or(event.msgid.as_deref()),
                        );
                    }
                    // Progress events contain source paths. Only numeric progress fields and
                    // explicit warning/error messages are allowed to leave this parser.
                    continue;
                }
                if diagnostics.len() < 8 * 1024 {
                    diagnostics.extend_from_slice(line.as_bytes());
                    diagnostics.push(b'\n');
                }
            }
            Result::<Vec<u8>>::Ok(diagnostics)
        });
        let pid = process_group
            .pid
            .context("Borg process id was unavailable")?;
        let wait = child.wait();
        tokio::pin!(wait);
        let mut cancelled = *cancel.borrow();
        let mut cancel_open = true;
        let status = if cancelled {
            wait_for_cancelled_borg(&mut wait, pid).await?
        } else {
            loop {
                tokio::select! {
                    status = &mut wait => break status.context("failed to wait for Borg")?,
                    changed = cancel.changed(), if cancel_open => {
                        if changed.is_err() {
                            cancel_open = false;
                            continue;
                        }
                        if *cancel.borrow_and_update() {
                            cancelled = true;
                            break wait_for_cancelled_borg(&mut wait, pid).await?;
                        }
                    }
                }
            }
        };
        process_group.disarm();
        let stdout = stdout_task.await.context("Borg stdout task failed")??;
        let stderr = stderr_task.await.context("Borg progress task failed")??;
        if cancelled {
            bail!("Borg create cancelled after a safe shutdown request");
        }
        classify_output(status.code(), stdout, stderr)
    }

    async fn stream_json_lines<I, S, T, F>(
        &self,
        args: I,
        admin: bool,
        parse: F,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<T>> + Send>>>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
        T: Send + 'static,
        F: Fn(&str) -> Result<T> + Send + 'static,
    {
        let (mut command, passphrase) = self.command(args, None, admin).await?;
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = spawn_with_passphrase(command, passphrase).await?;
        let mut process_group = ProcessGroupGuard::new(&child);
        let stdout = child.stdout.take().context("Borg stdout was unavailable")?;
        let stderr = child.stderr.take().context("Borg stderr was unavailable")?;
        let (sender, receiver) = mpsc::channel(128);
        tokio::spawn(async move {
            let stderr_task = tokio::spawn(async move {
                crate::pipe::read_capped(stderr, 64 * 1024)
                    .await
                    .map(|v| v.0)
                    .unwrap_or_default()
            });
            let mut lines = BufReader::new(stdout);
            let mut interrupted = false;
            loop {
                let line = tokio::select! {
                    _ = sender.closed() => { interrupted = true; break; },
                    line = crate::pipe::next_line(&mut lines, 1024 * 1024) => line,
                };
                match line {
                    Ok(Some(line)) if line.trim().is_empty() => continue,
                    Ok(Some(line)) => {
                        let parsed = parse(&line);
                        let invalid = parsed.is_err();
                        if sender.send(parsed).await.is_err() || invalid {
                            interrupted = true;
                            if let Some(pid) = process_group.pid {
                                let _ = nix::sys::signal::killpg(
                                    pid,
                                    nix::sys::signal::Signal::SIGTERM,
                                );
                            }
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        interrupted = true;
                        let _ = sender.send(Err(error.into())).await;
                        if let Some(pid) = process_group.pid {
                            let _ =
                                nix::sys::signal::killpg(pid, nix::sys::signal::Signal::SIGTERM);
                        }
                        break;
                    }
                }
            }
            let status = if interrupted {
                if let Some(pid) = process_group.pid {
                    let _ = nix::sys::signal::killpg(pid, nix::sys::signal::Signal::SIGTERM);
                }
                match tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await {
                    Ok(status) => status,
                    Err(_) => {
                        if let Some(pid) = process_group.pid {
                            let _ =
                                nix::sys::signal::killpg(pid, nix::sys::signal::Signal::SIGKILL);
                        }
                        child.wait().await
                    }
                }
            } else {
                child.wait().await
            };
            process_group.disarm();
            let stderr = stderr_task.await.unwrap_or_default();
            match status {
                Ok(status) if status.code() == Some(0) => {}
                Ok(status) if status.code().is_some_and(is_warning_code) => {
                    let _ = sender
                        .send(Err(BorgError::WarningExit {
                            message: safe_stderr(&stderr),
                        }
                        .into()))
                        .await;
                }
                Ok(status) => {
                    let error: anyhow::Error = match status.code() {
                        Some(code) => BorgError::ErrorExit {
                            code,
                            message: safe_stderr(&stderr),
                        }
                        .into(),
                        None => BorgError::Signaled.into(),
                    };
                    let _ = sender.send(Err(error)).await;
                }
                Err(error) => {
                    let _ = sender.send(Err(error.into())).await;
                }
            }
        });
        Ok(Box::pin(ReceiverStream::new(receiver)))
    }

    async fn command<I, S>(
        &self,
        args: I,
        cwd: Option<&Path>,
        admin: bool,
    ) -> Result<(Command, Vec<u8>)>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let passphrase_path = &self.repository.passphrase_file;
        let (passphrase_file, size) = open_passphrase(passphrase_path)?;
        let passphrase = read_passphrase(passphrase_file, size, passphrase_path)?;

        tokio::fs::create_dir_all(&self.cache_dir)
            .await
            .with_context(|| format!("failed to create Borg cache {}", self.cache_dir.display()))?;
        let cache_metadata = tokio::fs::symlink_metadata(&self.cache_dir).await?;
        ensure!(
            cache_metadata.is_dir() && !cache_metadata.file_type().is_symlink(),
            "Borg cache must be a non-symlink directory"
        );
        let mut command = Command::new(&self.repository.borg_path);
        command.args(args.into_iter().map(Into::into));
        if let Some(path) = cwd {
            command.current_dir(path);
        }
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .env("LC_ALL", "C.UTF-8")
            .env("TZ", "UTC")
            .env("BORG_REPO", &self.repository.location)
            .env("BORG_REMOTE_PATH", &self.repository.remote_path)
            .env("BORG_EXIT_CODES", "modern")
            .env(
                "BORG_LOCK_WAIT",
                self.repository.lock_wait_seconds.to_string(),
            )
            .env("BORG_CACHE_DIR", &self.cache_dir)
            .env("BORG_BASE_DIR", &self.cache_dir)
            .env("BORG_CONFIG_DIR", self.cache_dir.join("config"))
            .env("BORG_SECURITY_DIR", self.cache_dir.join("security"))
            .env("BORG_KEYS_DIR", self.cache_dir.join("keys"))
            .env("BORG_RSH", self.borg_rsh(admin))
            .env("BORG_PASSPHRASE_FD", "0")
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .process_group(0);
        Ok((command, passphrase))
    }

    fn borg_rsh(&self, admin: bool) -> String {
        let ssh_key = if admin {
            self.repository
                .maintenance_ssh_key
                .as_ref()
                .unwrap_or(&self.repository.ssh_key)
        } else {
            &self.repository.ssh_key
        };
        format!(
            "ssh -p {} -i {} -o UserKnownHostsFile={} -o StrictHostKeyChecking=yes -o IdentitiesOnly=yes -o BatchMode=yes -o ServerAliveInterval=30 -o ServerAliveCountMax=3",
            self.repository.ssh_port,
            ssh_key.display(),
            self.repository.known_hosts.display()
        )
    }
}

struct ProcessGroupGuard {
    pid: Option<nix::unistd::Pid>,
}

async fn wait_for_cancelled_borg<F>(
    wait: &mut F,
    pid: nix::unistd::Pid,
) -> Result<std::process::ExitStatus>
where
    F: std::future::Future<Output = std::io::Result<std::process::ExitStatus>> + Unpin,
{
    let _ = nix::sys::signal::killpg(pid, nix::sys::signal::Signal::SIGINT);
    if let Ok(status) = tokio::time::timeout(std::time::Duration::from_secs(30), &mut *wait).await {
        return status.context("failed to wait for cancelled Borg");
    }
    let _ = nix::sys::signal::killpg(pid, nix::sys::signal::Signal::SIGTERM);
    if let Ok(status) = tokio::time::timeout(std::time::Duration::from_secs(10), &mut *wait).await {
        return status.context("failed to wait for terminated Borg");
    }
    let _ = nix::sys::signal::killpg(pid, nix::sys::signal::Signal::SIGKILL);
    wait.await.context("failed to reap killed Borg")
}

impl ProcessGroupGuard {
    fn new(child: &Child) -> Self {
        Self {
            pid: child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .map(nix::unistd::Pid::from_raw),
        }
    }

    fn disarm(&mut self) {
        self.pid = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            // This drop path is the final fallback for an unexpectedly cancelled future.
            // Kill the group so no Borg or SSH descendant can outlive Boxup's lock.
            let _ = nix::sys::signal::killpg(pid, nix::sys::signal::Signal::SIGKILL);
        }
    }
}

#[derive(Clone)]
pub struct BorgBackend {
    runner: BorgRunner,
}

impl BorgBackend {
    pub fn new(config: &Config) -> Self {
        Self {
            runner: BorgRunner::new(config.repository.clone(), config.backup.cache_dir.clone()),
        }
    }

    pub fn runner(&self) -> &BorgRunner {
        &self.runner
    }
}

#[async_trait]
impl Backend for BorgBackend {
    async fn preflight(&self) -> Result<()> {
        let output = require_success(self.runner.run(["--version"], None, false).await?)?;
        let version = String::from_utf8_lossy(&output.stdout);
        ensure!(
            version.contains("borg 1.4"),
            "Borg 1.4 is required; found {}",
            version.trim()
        );
        Ok(())
    }

    async fn repository_exists(&self) -> Result<bool> {
        match self.runner.run(["info"], None, false).await {
            Ok(output) => {
                require_success(output)?;
                Ok(true)
            }
            Err(error) => {
                let text = format!("{error:#}").to_ascii_lowercase();
                if text.contains("does not exist") || text.contains("repository not found") {
                    Ok(false)
                } else {
                    Err(error.context("cannot safely determine whether repository exists"))
                }
            }
        }
    }

    async fn init_repository(&self) -> Result<()> {
        if self.repository_exists().await? {
            bail!("repository already exists; refusing to initialize it");
        }
        require_success(
            self.runner
                .run(["init", "--encryption=repokey-blake2"], None, false)
                .await?,
        )?;
        Ok(())
    }

    async fn repository_identity(&self) -> Result<RepositoryIdentity> {
        let output = require_success(self.runner.run(["info", "--json"], None, false).await?)?;
        let info: RepositoryInfo = serde_json::from_slice(&output.stdout)?;
        validate_borg_id("repository id", &info.repository.id)?;
        ensure!(
            !info.repository.location.is_empty(),
            "Borg repository location is empty"
        );
        Ok(RepositoryIdentity {
            id: info.repository.id,
            location: self.runner.repository.location.clone(),
        })
    }

    async fn list_snapshots(&self) -> Result<Vec<Snapshot>> {
        let output = require_success(self.runner.run(["list", "--json"], None, false).await?)?;
        let listed: RepositoryList = serde_json::from_slice(&output.stdout)?;
        listed.archives.into_iter().map(TryInto::try_into).collect()
    }

    async fn list_files(&self, snapshot: &str, path: Option<&str>) -> Result<FileStream> {
        validate_id("snapshot", snapshot)?;
        if let Some(path) = path {
            validate_literal_archive_path(path)?;
        }
        let mut args: Vec<OsString> = vec!["list".into(), "--json-lines".into()];
        if let Some(path) = path {
            args.extend([
                "--pattern".into(),
                format!("+ pp:{path}").into(),
                "--pattern".into(),
                "- pp:".into(),
            ]);
        }
        args.push(format!("::{snapshot}").into());
        let stream = self
            .runner
            .stream_json_lines(args, false, parse_archive_item)
            .await?;
        let prefix = path.map(str::to_owned);
        Ok(Box::pin(stream.try_filter(move |item| {
            futures::future::ready(prefix.as_ref().is_none_or(|p| path_matches(&item.path, p)))
        })))
    }

    async fn list_files_selected(&self, snapshot: &str, paths: &[String]) -> Result<FileStream> {
        validate_id("snapshot", snapshot)?;
        ensure!(!paths.is_empty(), "file selection cannot be empty");
        let mut ancestors = BTreeSet::new();
        for path in paths {
            validate_literal_archive_path(path)?;
            let mut parent = Path::new(path).parent();
            while let Some(path) = parent.filter(|path| !path.as_os_str().is_empty()) {
                ancestors.insert(
                    path.to_str()
                        .context("archive path ancestor is not UTF-8")?
                        .to_owned(),
                );
                parent = path.parent();
            }
        }
        let mut args: Vec<OsString> = vec!["list".into(), "--json-lines".into()];
        for ancestor in ancestors {
            args.push("--pattern".into());
            args.push(format!("+ pf:{ancestor}").into());
        }
        for path in paths {
            args.push("--pattern".into());
            args.push(format!("+ pp:{path}").into());
        }
        args.push("--pattern".into());
        args.push("- re:.*".into());
        args.push(format!("::{snapshot}").into());
        self.runner
            .stream_json_lines(args, false, parse_archive_item)
            .await
    }

    async fn create(&self, request: &CreateRequest) -> Result<BackupResult> {
        let (progress, _receiver) = tokio::sync::watch::channel(CreateProgress::default());
        let (_cancel, cancel) = tokio::sync::watch::channel(false);
        self.create_with_progress(request, progress, cancel).await
    }

    async fn create_with_progress(
        &self,
        request: &CreateRequest,
        progress: tokio::sync::watch::Sender<CreateProgress>,
        cancel: tokio::sync::watch::Receiver<bool>,
    ) -> Result<BackupResult> {
        validate_id("archive name", &request.archive_name)?;
        let mut args: Vec<OsString> = vec![
            "create".into(),
            "--json".into(),
            "--stats".into(),
            "--progress".into(),
            "--log-json".into(),
        ];
        args.push("--compression".into());
        args.push(request.compression.clone().into());
        if request.one_file_system {
            args.push("--one-file-system".into());
        }
        if request.exclude_caches {
            args.push("--exclude-caches".into());
        }
        if let Some(rate) = request.upload_rate_kib {
            args.push("--upload-ratelimit".into());
            args.push(rate.to_string().into());
        }
        for exclude in &request.excludes {
            args.push("--exclude".into());
            args.push(exclude.into());
        }
        args.push(format!("::{}", request.archive_name).into());
        args.push("--".into());
        args.extend(
            request
                .sources
                .iter()
                .map(|path| path.as_os_str().to_owned()),
        );
        let output = self
            .runner
            .run_create_with_progress(args, progress.clone(), cancel)
            .await?;
        let note = match output.exit {
            BorgExit::Success => None,
            BorgExit::Warning(100) => Some(BackupNote::FilesChangedWhileBeingRead),
            BorgExit::Warning(_) => return require_success(output).map(|_| unreachable!()),
        };
        let created: CreateOutput = serde_json::from_slice(&output.stdout)?;
        if let Some(stats) = &created.archive.stats {
            let _ = progress.send(CreateProgress {
                files: stats.files,
                original_bytes: stats.original_bytes,
                compressed_bytes: stats.compressed_bytes,
                deduplicated_bytes: stats.deduplicated_bytes,
            });
        }
        let snapshot: Snapshot = created.archive.try_into()?;
        ensure!(
            snapshot.name == request.archive_name,
            "Borg created an unexpected archive name"
        );
        Ok(BackupResult {
            snapshot,
            notes: note.into_iter().collect(),
        })
    }

    async fn extract(&self, snapshot: &str, paths: &[String], destination: &Path) -> Result<()> {
        validate_id("snapshot", snapshot)?;
        ensure!(!paths.is_empty(), "extract requires at least one path");
        let mut args: Vec<OsString> = vec!["extract".into()];
        for path in paths {
            validate_literal_archive_path(path)?;
            args.push("--pattern".into());
            args.push(format!("+ pp:{path}").into());
        }
        args.push("--pattern".into());
        args.push("- re:.*".into());
        args.push(format!("::{snapshot}").into());
        require_success(self.runner.run(args, Some(destination), false).await?)?;
        Ok(())
    }

    async fn extract_with_progress(
        &self,
        snapshot: &str,
        paths: &[String],
        destination: &Path,
        progress: tokio::sync::watch::Sender<ExtractProgress>,
    ) -> Result<()> {
        validate_id("snapshot", snapshot)?;
        ensure!(!paths.is_empty(), "extract requires at least one path");
        let mut args: Vec<OsString> =
            vec!["extract".into(), "--progress".into(), "--log-json".into()];
        for path in paths {
            validate_literal_archive_path(path)?;
            args.push("--pattern".into());
            args.push(format!("+ pp:{path}").into());
        }
        args.push("--pattern".into());
        args.push("- re:.*".into());
        args.push(format!("::{snapshot}").into());
        require_success(
            self.runner
                .run_extract_with_progress(args, destination, progress)
                .await?,
        )?;
        Ok(())
    }

    async fn mount(&self, snapshot: &str, target: &Path) -> Result<()> {
        validate_id("snapshot", snapshot)?;
        require_success(
            self.runner
                .run(
                    [
                        OsString::from("mount"),
                        OsString::from(format!("::{snapshot}")),
                        target.as_os_str().to_owned(),
                    ],
                    None,
                    false,
                )
                .await?,
        )?;
        Ok(())
    }

    async fn umount(&self, target: &Path) -> Result<()> {
        require_success(
            self.runner
                .run(
                    [OsString::from("umount"), target.as_os_str().to_owned()],
                    None,
                    false,
                )
                .await?,
        )?;
        Ok(())
    }

    async fn diff(&self, a: &str, b: &str, path: Option<&str>) -> Result<DiffStream> {
        validate_id("snapshot", a)?;
        validate_id("snapshot", b)?;
        if let Some(path) = path {
            validate_literal_archive_path(path)?;
        }
        let stream = self
            .runner
            .stream_json_lines(
                ["diff", "--json-lines", &format!("::{a}"), b],
                false,
                parse_diff_entry,
            )
            .await?;
        let filter = path.map(str::to_owned);
        Ok(Box::pin(stream.try_filter(move |entry| {
            let included = filter
                .as_ref()
                .is_none_or(|prefix| path_matches(&entry.path, prefix));
            futures::future::ready(included)
        })))
    }

    async fn prune(
        &self,
        archive_prefix: &str,
        keep: (u32, u32, u32),
        dry_run: bool,
    ) -> Result<()> {
        ensure!(
            archive_prefix.ends_with('-'),
            "archive prefix must end in '-'"
        );
        validate_id("archive prefix", archive_prefix.trim_end_matches('-'))?;
        let mut args = vec![
            "prune".to_owned(),
            "--list".to_owned(),
            "--glob-archives".to_owned(),
            format!("{archive_prefix}*"),
            "--keep-daily".to_owned(),
            keep.0.to_string(),
            "--keep-weekly".to_owned(),
            keep.1.to_string(),
            "--keep-monthly".to_owned(),
            keep.2.to_string(),
        ];
        if dry_run {
            args.push("--dry-run".into());
        }
        require_success(self.runner.run(args, None, true).await?)?;
        Ok(())
    }

    async fn compact(&self) -> Result<()> {
        require_success(self.runner.run(["compact"], None, true).await?)?;
        Ok(())
    }

    async fn check(&self, verify_data: bool) -> Result<()> {
        let mut args = vec!["check"];
        if verify_data {
            args.push("--verify-data");
        }
        require_success(self.runner.run(args, None, true).await?)?;
        Ok(())
    }

    async fn key_export(&self, destination: &Path) -> Result<()> {
        validate_export_destination(destination)?;
        ensure!(
            !destination.exists(),
            "key export destination already exists"
        );
        let parent = destination
            .parent()
            .context("key export destination has no parent")?;
        let temporary_dir = tempfile::Builder::new()
            .prefix(".boxup-key-")
            .tempdir_in(parent)?;
        let temporary = temporary_dir.path().join("repository.repokey");
        let output = require_success(
            self.runner
                .run(
                    [OsString::from("key"), OsString::from("export")],
                    None,
                    false,
                )
                .await?,
        )?;
        ensure!(!output.stdout.is_empty(), "Borg key export was empty");
        ensure!(
            output.stdout.len() <= 16 * 1024 * 1024,
            "Borg key export was unreasonably large"
        );
        std::fs::write(&temporary, output.stdout)?;
        let metadata = std::fs::symlink_metadata(&temporary)?;
        ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "Borg key export did not create a regular file"
        );
        let mut permissions = metadata.permissions();
        permissions.set_mode(0o600);
        std::fs::set_permissions(&temporary, permissions)?;
        let temporary_parent = File::open(temporary_dir.path())?;
        let parent_file = File::open(parent)?;
        renameat2(
            &temporary_parent,
            temporary
                .file_name()
                .context("temporary key path has no name")?,
            &parent_file,
            destination
                .file_name()
                .context("key export destination has no name")?,
            RenameFlags::RENAME_NOREPLACE,
        )
        .context("failed to publish key export without overwrite")?;
        Ok(())
    }
}

fn open_passphrase(path: &Path) -> Result<(File, usize)> {
    let descriptor = open(
        path,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .with_context(|| format!("failed to open credential {}", path.display()))?;
    let metadata = fstat(&descriptor)?;
    ensure!(
        SFlag::from_bits_truncate(metadata.st_mode).contains(SFlag::S_IFREG),
        "Borg passphrase must be a regular non-symlink file"
    );
    ensure!(
        metadata.st_uid == Uid::effective().as_raw(),
        "Borg passphrase must be owned by the effective user"
    );
    ensure!(
        metadata.st_mode & 0o077 == 0,
        "Borg passphrase must not be accessible by group or other"
    );
    ensure!(
        metadata.st_size >= 0 && metadata.st_size <= 16 * 1024,
        "Borg passphrase is unreasonably large"
    );
    Ok((File::from(descriptor), metadata.st_size as usize))
}

fn read_passphrase(mut file: File, size: usize, path: &Path) -> Result<Vec<u8>> {
    let mut passphrase = Vec::with_capacity(size);
    file.read_to_end(&mut passphrase)
        .with_context(|| format!("failed to read credential {}", path.display()))?;
    while matches!(passphrase.last(), Some(b'\n' | b'\r')) {
        passphrase.pop();
    }
    ensure!(!passphrase.is_empty(), "Borg passphrase file is empty");
    ensure!(
        passphrase.len() <= 16 * 1024,
        "Borg passphrase is unreasonably large"
    );
    ensure!(
        !passphrase.contains(&0),
        "Borg passphrase contains a NUL byte"
    );
    passphrase.push(b'\n');
    Ok(passphrase)
}

fn classify_output(code: Option<i32>, stdout: Vec<u8>, stderr: Vec<u8>) -> Result<BorgOutput> {
    match code {
        Some(0) => Ok(BorgOutput {
            stdout,
            stderr,
            exit: BorgExit::Success,
        }),
        Some(code) if is_warning_code(code) => {
            tracing::warn!("Borg completed with warnings: {}", safe_stderr(&stderr));
            Ok(BorgOutput {
                stdout,
                stderr,
                exit: BorgExit::Warning(code),
            })
        }
        Some(code) => Err(BorgError::ErrorExit {
            code,
            message: safe_stderr(&stderr),
        }
        .into()),
        None => Err(BorgError::Signaled.into()),
    }
}

fn is_warning_code(code: i32) -> bool {
    code == 1 || (100..=127).contains(&code)
}

fn require_success(output: BorgOutput) -> Result<BorgOutput> {
    match output.exit {
        BorgExit::Success => Ok(output),
        BorgExit::Warning(_) => Err(BorgError::WarningExit {
            message: safe_stderr(&output.stderr),
        }
        .into()),
    }
}

fn safe_stderr(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .trim()
        .chars()
        .take(2000)
        .collect()
}

fn validate_literal_archive_path(path: &str) -> Result<()> {
    ensure!(!path.is_empty(), "archive path is empty");
    ensure!(!path.starts_with('/'), "archive path must be relative");
    ensure!(
        !path.chars().any(char::is_control),
        "archive path contains control characters"
    );
    ensure!(
        path.split('/')
            .all(|component| !component.is_empty() && component != "." && component != ".."),
        "archive path is not normalized"
    );
    let components: Vec<_> = Path::new(path).components().collect();
    ensure!(
        components
            .iter()
            .all(|part| matches!(part, std::path::Component::Normal(_))),
        "archive path is not normalized"
    );
    let normalized: PathBuf = components.iter().collect();
    ensure!(
        normalized == Path::new(path),
        "archive path is not normalized"
    );
    Ok(())
}

fn path_matches(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|tail| tail.starts_with('/'))
}

#[derive(Deserialize)]
struct RepositoryList {
    archives: Vec<SnapshotRaw>,
}

#[derive(Deserialize)]
struct RepositoryInfo {
    repository: RepositoryIdentity,
}

#[derive(Deserialize)]
struct CreateOutput {
    archive: SnapshotRaw,
}

#[derive(Deserialize)]
struct SnapshotRaw {
    id: String,
    name: String,
    #[serde(deserialize_with = "deserialize_borg_time")]
    start: DateTime<Utc>,
    #[serde(default, deserialize_with = "deserialize_optional_borg_time")]
    end: Option<DateTime<Utc>>,
    hostname: Option<String>,
    username: Option<String>,
    #[serde(default)]
    stats: Option<CreateStatsRaw>,
}

#[derive(Deserialize)]
struct CreateStatsRaw {
    #[serde(default, rename = "nfiles")]
    files: u64,
    #[serde(default, rename = "original_size")]
    original_bytes: u64,
    #[serde(default, rename = "compressed_size")]
    compressed_bytes: u64,
    #[serde(default, rename = "deduplicated_size")]
    deduplicated_bytes: u64,
}

impl TryFrom<SnapshotRaw> for Snapshot {
    type Error = anyhow::Error;

    fn try_from(value: SnapshotRaw) -> Result<Self> {
        validate_id("snapshot", &value.name)?;
        validate_borg_id("archive id", &value.id)?;
        Ok(Self {
            id: value.id,
            name: value.name,
            start: value.start,
            end: value.end,
            hostname: value.hostname,
            username: value.username,
        })
    }
}

#[derive(Deserialize)]
struct ArchiveItemRaw {
    path: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    size: u64,
    #[serde(default, deserialize_with = "deserialize_optional_borg_time")]
    mtime: Option<DateTime<Utc>>,
    mode: Option<String>,
    uid: Option<u32>,
    gid: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_optional_name")]
    user: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_name")]
    group: Option<String>,
    #[serde(alias = "linktarget")]
    link_target: Option<String>,
    #[serde(default)]
    healthy: Option<bool>,
}

#[derive(Deserialize)]
struct BorgProgressLine {
    #[serde(rename = "type")]
    kind: Option<String>,
    msgid: Option<String>,
    current: Option<u64>,
    total: Option<u64>,
    #[serde(default)]
    finished: bool,
}

#[derive(Deserialize)]
struct BorgCreateProgressLine {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    finished: bool,
    #[serde(rename = "nfiles")]
    files: Option<u64>,
    #[serde(rename = "original_size")]
    original_bytes: Option<u64>,
    #[serde(rename = "compressed_size")]
    compressed_bytes: Option<u64>,
    #[serde(rename = "deduplicated_size")]
    deduplicated_bytes: Option<u64>,
    #[serde(rename = "levelname")]
    level_name: Option<String>,
    message: Option<String>,
    msgid: Option<String>,
}

fn append_borg_diagnostic(output: &mut Vec<u8>, message: Option<&str>) {
    let Some(message) = message.map(str::trim).filter(|message| !message.is_empty()) else {
        return;
    };
    if !output.is_empty() && output.len() < 8 * 1024 {
        output.push(b'\n');
    }
    for character in message.chars() {
        if output.len() >= 8 * 1024 {
            break;
        }
        if !character.is_control() || character == '\t' {
            let mut encoded = [0_u8; 4];
            let encoded = character.encode_utf8(&mut encoded).as_bytes();
            if output.len() + encoded.len() > 8 * 1024 {
                break;
            }
            output.extend_from_slice(encoded);
        }
    }
}

fn parse_archive_item(line: &str) -> Result<ArchiveItem> {
    let raw: ArchiveItemRaw = serde_json::from_str(line)?;
    validate_literal_archive_path(&raw.path)?;
    if let Some(user) = &raw.user {
        validate_borg_name("archive user", user)?;
    }
    if let Some(group) = &raw.group {
        validate_borg_name("archive group", group)?;
    }
    Ok(ArchiveItem {
        path: raw.path,
        kind: FileType::from_borg(&raw.kind),
        size: raw.size,
        mtime: raw.mtime,
        mode: raw.mode,
        uid: raw.uid,
        gid: raw.gid,
        user: raw.user,
        group: raw.group,
        link_target: raw.link_target,
        health: raw
            .healthy
            .map(|healthy| if healthy { "healthy" } else { "damaged" }.into()),
    })
}

fn parse_diff_entry(line: &str) -> Result<DiffEntry> {
    let raw: DiffRaw = serde_json::from_str(line)?;
    validate_literal_archive_path(&raw.path)?;
    Ok(DiffEntry {
        path: raw.path,
        change: serde_json::to_string(&raw.changes)?,
    })
}

async fn spawn_with_passphrase(mut command: Command, mut passphrase: Vec<u8>) -> Result<Child> {
    let mut child = command.spawn().context("failed to execute Borg")?;
    let write_result = async {
        let mut stdin = child
            .stdin
            .take()
            .context("Borg passphrase pipe unavailable")?;
        stdin.write_all(&passphrase).await?;
        stdin.shutdown().await?;
        Result::<()>::Ok(())
    }
    .await;
    passphrase.fill(0);
    if let Err(error) = write_result {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(error).context("failed to write Borg passphrase pipe");
    }
    Ok(child)
}

#[derive(Deserialize)]
struct DiffRaw {
    path: String,
    changes: Value,
}

fn deserialize_borg_time<'de, D>(deserializer: D) -> std::result::Result<DateTime<Utc>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    parse_borg_time(&value).map_err(de::Error::custom)
}

fn deserialize_optional_borg_time<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<DateTime<Utc>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)?
        .map(|value| parse_borg_time(&value).map_err(de::Error::custom))
        .transpose()
}

fn parse_borg_time(value: &str) -> Result<DateTime<Utc>> {
    if let Ok(timestamp) = DateTime::parse_from_rfc3339(value) {
        return Ok(timestamp.with_timezone(&Utc));
    }
    let timestamp = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f")
        .with_context(|| format!("invalid Borg timestamp {value:?}"))?;
    Ok(timestamp.and_utc())
}

fn deserialize_optional_name<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(Value::Number(value)) if value.is_i64() || value.is_u64() => {
            Ok(Some(value.to_string()))
        }
        Some(_) => Err(de::Error::custom(
            "Borg user/group must be a string or integer",
        )),
    }
}

fn validate_borg_id(label: &str, value: &str) -> Result<()> {
    ensure!(
        value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid {label}"
    );
    Ok(())
}

fn validate_borg_name(label: &str, value: &str) -> Result<()> {
    ensure!(value.len() <= 1024, "{label} is too long");
    ensure!(
        !value.chars().any(char::is_control),
        "{label} contains control characters"
    );
    Ok(())
}

fn validate_export_destination(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute(),
        "key export destination must be absolute"
    );
    let text = path
        .to_str()
        .context("key export destination is not UTF-8")?;
    ensure!(
        text == "/"
            || (text.starts_with('/')
                && !text.ends_with('/')
                && text
                    .split('/')
                    .skip(1)
                    .all(|part| !part.is_empty() && part != "." && part != "..")),
        "key export destination is not normalized"
    );
    ensure!(path != Path::new("/"), "key export destination cannot be /");
    let parent = path
        .parent()
        .context("key export destination has no parent")?;
    let metadata = std::fs::symlink_metadata(parent)?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "key export parent must be a non-symlink directory"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn wildcard_paths_remain_literal_prefixes() {
        assert!(path_matches("home/a*", "home/a*"));
        assert!(!path_matches("home/abc", "home/a*"));
    }

    #[test]
    fn archive_paths_must_be_normalized_and_relative() {
        assert!(validate_literal_archive_path("etc/hosts").is_ok());
        assert!(validate_literal_archive_path("../etc/hosts").is_err());
        assert!(validate_literal_archive_path("etc/./hosts").is_err());
        assert!(validate_literal_archive_path("etc//hosts").is_err());
        assert!(validate_literal_archive_path("/etc/hosts").is_err());
    }

    #[test]
    fn parses_borg_local_utc_and_rfc3339_timestamps() {
        assert_eq!(
            parse_borg_time("2026-07-22T04:00:00.123456")
                .unwrap()
                .to_rfc3339(),
            "2026-07-22T04:00:00.123456+00:00"
        );
        assert_eq!(
            parse_borg_time("2026-07-22T04:00:00").unwrap().to_rfc3339(),
            "2026-07-22T04:00:00+00:00"
        );
        assert_eq!(
            parse_borg_time("2026-07-22T06:00:00+02:00")
                .unwrap()
                .to_rfc3339(),
            "2026-07-22T04:00:00+00:00"
        );
    }

    #[test]
    fn passphrase_path_replacement_does_not_change_open_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("passphrase");
        let replacement = temp.path().join("replacement");
        std::fs::write(&path, "opened-file\n").unwrap();
        std::fs::write(&replacement, "replacement\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o600)).unwrap();

        let (file, size) = open_passphrase(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        symlink(&replacement, &path).unwrap();

        assert!(read_passphrase(file, size, &path).unwrap() == b"opened-file\n");
    }

    #[test]
    fn modern_exit_codes_are_distinct() {
        assert_eq!(
            classify_output(Some(0), vec![], vec![]).unwrap().exit,
            BorgExit::Success
        );
        assert_eq!(
            classify_output(Some(1), vec![], vec![]).unwrap().exit,
            BorgExit::Warning(1)
        );
        assert_eq!(
            classify_output(Some(100), vec![], vec![]).unwrap().exit,
            BorgExit::Warning(100)
        );
        assert_eq!(
            classify_output(Some(127), vec![], vec![]).unwrap().exit,
            BorgExit::Warning(127)
        );
        assert!(classify_output(Some(99), vec![], b"error".to_vec()).is_err());
        assert!(classify_output(Some(128), vec![], b"signal".to_vec()).is_err());
        assert!(classify_output(Some(2), vec![], b"error".to_vec()).is_err());
    }

    #[test]
    fn backend_operations_reject_warnings() {
        let output = classify_output(Some(100), vec![], b"warning".to_vec()).unwrap();
        assert!(require_success(output).is_err());
    }
}
