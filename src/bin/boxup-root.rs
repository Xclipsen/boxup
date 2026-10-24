use std::fs;
use std::io::{BufWriter, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow, bail, ensure};
use boxup::backend::Backend;
use boxup::config::ScheduleMode;
use boxup::config::validate_id;
use boxup::domain::{BackupProtocolEvent, BackupProtocolEventKind};
use boxup::index::Index;
use boxup::jobs::{JobRunner, LocalLock, LockMode};
use boxup::{BorgBackend, Config};
use clap::{Parser, Subcommand};
use futures::TryStreamExt;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "boxup-root",
    version,
    about = "Fixed privileged operations for Boxup"
)]
struct Cli {
    #[arg(long, value_name = "FILE")]
    config: PathBuf,
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Subcommand)]
enum Operation {
    Init,
    Backup {
        #[arg(long)]
        progress_json: bool,
    },
    Due,
    Maintenance {
        #[arg(long)]
        dry_run: bool,
    },
    Check {
        #[arg(long)]
        verify_data: bool,
    },
    IndexRefresh,
    IndexDue,
    IndexCompact,
    KeyExport,
    Prepare,
    ValidateConfig,
    PrintSchedule,
    Snapshots {
        #[arg(long)]
        json: bool,
    },
    Ls {
        snapshot: String,
        path: Option<String>,
        #[arg(long)]
        json: bool,
    },
    RestoreOverwrite {
        snapshot: String,
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Read-only comparison of backup sources with the live mount table.
    AuditSources {
        #[arg(long)]
        json: bool,
    },
    /// Read-only health checks; exits non-zero when a check reports an error.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Read-only for the repository: restores a bounded sample into private
    /// staging, compares it with live files, and removes it again.
    Rehearse {
        #[arg(long, default_value_t = boxup::rehearsal::DEFAULT_SAMPLE)]
        sample: usize,
        #[arg(long, default_value_t = boxup::rehearsal::DEFAULT_MAX_BYTES)]
        max_bytes: u64,
        #[arg(long)]
        json: bool,
    },
    /// Encrypt this profile's recovery material for at least two recipients.
    RecoveryBundle {
        #[arg(long = "recipients-file", value_name = "FILE", required = true)]
        recipients_files: Vec<PathBuf>,
        #[arg(long, value_name = "PATH")]
        out: PathBuf,
    },
    /// Print the package lists recorded in one archive's inventory as JSON.
    PackagesInventory {
        snapshot: String,
    },
}

/// Scheduled rehearsals queue behind an active backup instead of failing.
const REHEARSAL_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

#[tokio::main(worker_threads = 2)]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    if let Err(error) = run().await {
        tracing::error!("{error:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    ensure!(
        nix::unistd::Uid::effective().is_root(),
        "boxup-root must run as root"
    );
    let config_path = validate_root_config(&cli.config)?;
    let config = Config::load(&config_path)?;
    config.validate_system_profile(&config_path)?;
    // Reports inspect credential metadata themselves instead of refusing to run.
    if matches!(
        &cli.operation,
        Operation::AuditSources { .. } | Operation::Doctor { .. }
    ) {
        return run_report(&config, &config_path, &cli.operation).await;
    }
    if matches!(&cli.operation, Operation::IndexCompact) {
        let _lock = LocalLock::acquire(&config.backup.state_dir, LockMode::Exclusive)?;
        let stats = Index::compact_local(config.index.path.clone()).await?;
        println!("{}", serde_json::to_string_pretty(&stats)?);
        return Ok(());
    }
    validate_system_credentials(&config)?;
    if matches!(&cli.operation, Operation::Init) {
        ensure_new_setup_mode(&config)?;
    }
    if requires_completed_live_validation(&cli.operation) {
        ensure_live_validation_completed(&config)?;
    }
    match &cli.operation {
        Operation::ValidateConfig => return Ok(()),
        Operation::PrintSchedule => {
            match config.schedule.mode {
                ScheduleMode::Due => println!("due"),
                ScheduleMode::Calendar => println!(
                    "calendar\t{}",
                    config
                        .schedule
                        .calendar
                        .as_deref()
                        .context("calendar schedule is missing")?
                ),
            }
            return Ok(());
        }
        Operation::Prepare => {
            Index::open_with_limit(&config.index.path, config.index.max_bytes)?;
            return Ok(());
        }
        _ => {}
    }
    let mut cancellation = if matches!(
        &cli.operation,
        Operation::Backup {
            progress_json: true
        }
    ) {
        Some(interactive_cancellation()?)
    } else {
        None
    };
    let backend = BorgBackend::new(&config);
    if let Operation::PackagesInventory { snapshot } = &cli.operation {
        // A kept local inventory needs no repository access; otherwise the
        // inventory is restored from the live-validated archive.
        let archived = boxup::packages::load_archived(&backend, &config, snapshot).await?;
        println!("{}", serde_json::to_string(&archived)?);
        return Ok(());
    }
    if matches!(&cli.operation, Operation::IndexDue) {
        let index = Index::open_with_limit(&config.index.path, config.index.max_bytes)?;
        JobRunner::new(&config, &backend, &index)
            .refresh_index_if_needed()
            .await?;
        return Ok(());
    }
    if matches!(&cli.operation, Operation::Due) && Index::exists(&config.index.path) {
        let index = Index::open_read_only(&config.index.path)?;
        if index.last_success("backup")?.is_some_and(|last| {
            boxup::domain::utc_now() - last
                < chrono::Duration::hours(config.schedule.due_hours as i64)
        }) {
            return Ok(());
        }
    }
    if let Some((_, cancel)) = &mut cancellation {
        cancellable_preflight(&backend, cancel).await?;
    } else {
        backend.preflight().await?;
    }
    match cli.operation {
        Operation::IndexDue => unreachable!("handled before preflight"),
        Operation::IndexCompact => {
            unreachable!("local compaction is handled before Borg preflight")
        }
        Operation::Init => {
            let _lock = LocalLock::acquire(&config.backup.state_dir, LockMode::Exclusive)?;
            backend.init_repository().await?;
            complete_live_validation(&config)?;
        }
        Operation::Backup { progress_json } => {
            let index = Index::open_with_limit(&config.index.path, config.index.max_bytes)?;
            let runner = JobRunner::new(&config, &backend, &index);
            if progress_json {
                let output = Mutex::new(BufWriter::new(std::io::stdout()));
                let (cancel_sender, cancel) = cancellation
                    .take()
                    .context("interactive backup cancellation was not initialized")?;
                let snapshot = runner
                    .backup_with_progress_cancellable(
                        |progress| {
                            if write_backup_event(
                                &output,
                                &BackupProtocolEvent {
                                    version: 1,
                                    event: BackupProtocolEventKind::Progress { progress },
                                },
                            )
                            .is_err()
                            {
                                let _ = cancel_sender.send(true);
                            }
                        },
                        cancel,
                    )
                    .await?;
                write_backup_event(
                    &output,
                    &BackupProtocolEvent {
                        version: 1,
                        event: BackupProtocolEventKind::Result { snapshot },
                    },
                )?;
                // Interactive backups do not run inside a unit with OnSuccess.
                // Queue the same fixed, coalescing background job without changing timers.
                let mut command = tokio::process::Command::new("/usr/bin/systemctl");
                command
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .args(["start", "--no-block"])
                    .arg(format!("boxup-index-due@{}.service", config.host.id))
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(true);
                if !matches!(tokio::time::timeout(std::time::Duration::from_secs(10), command.status()).await,
                    Ok(Ok(status)) if status.success())
                {
                    tracing::warn!(
                        "backup succeeded but background indexing could not be queued; run boxup index refresh"
                    );
                }
            } else {
                runner.backup_when_idle().await?;
            }
        }
        Operation::Due => {
            let index = Index::open_with_limit(&config.index.path, config.index.max_bytes)?;
            JobRunner::new(&config, &backend, &index)
                .backup_if_due()
                .await?;
        }
        Operation::Maintenance { dry_run } => {
            let index = Index::open_with_limit(&config.index.path, config.index.max_bytes)?;
            JobRunner::new(&config, &backend, &index)
                .prune(dry_run)
                .await?;
        }
        Operation::Check { verify_data } => {
            let index = Index::open_with_limit(&config.index.path, config.index.max_bytes)?;
            JobRunner::new(&config, &backend, &index)
                .check(verify_data)
                .await?;
        }
        Operation::IndexRefresh => {
            let index = Index::open_with_limit(&config.index.path, config.index.max_bytes)?;
            JobRunner::new(&config, &backend, &index)
                .refresh_index_when_idle()
                .await?;
        }
        Operation::KeyExport => {
            let destination = Path::new("/etc/boxup").join(format!("{}.repokey", config.host.id));
            backend.key_export(&destination).await?;
            println!("Exported repository key to {}", destination.display());
        }
        Operation::Snapshots { json } => {
            let snapshots = backend.list_snapshots().await?;
            ensure!(
                snapshots
                    .iter()
                    .any(|snapshot| snapshot.name.starts_with(&config.archive_prefix())),
                "live repository has no archive matching this profile"
            );
            complete_live_validation(&config)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&snapshots)?);
            } else {
                for snapshot in snapshots {
                    println!("{}\t{}", snapshot.start.to_rfc3339(), snapshot.name);
                }
            }
        }
        Operation::Ls {
            snapshot,
            path,
            json,
        } => {
            let mut stream = backend.list_files(&snapshot, path.as_deref()).await?;
            let mut first = true;
            if json {
                print!("[");
            }
            while let Some(item) = stream.try_next().await? {
                if json {
                    if !first {
                        print!(",");
                    }
                    print!("{}", serde_json::to_string(&item)?);
                    first = false;
                } else {
                    println!("{:?}\t{}\t{}", item.kind, item.size, item.path);
                }
            }
            if json {
                println!("]");
            }
        }
        Operation::RestoreOverwrite { snapshot, paths } => {
            boxup::restore::restore_overwrite_root(&backend, &config, &snapshot, &paths).await?;
        }
        Operation::Rehearse {
            sample,
            max_bytes,
            json,
        } => {
            let index = Index::open_with_limit(&config.index.path, config.index.max_bytes)?;
            let report = boxup::rehearsal::rehearse(
                &backend,
                &config,
                &index,
                &boxup::rehearsal::RehearsalOptions {
                    sample,
                    max_bytes,
                    lock_wait: Some(REHEARSAL_LOCK_WAIT),
                },
            )
            .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", report.render_text());
            }
            ensure!(
                report.succeeded(),
                "restore rehearsal found {} mismatched files",
                report.mismatches.len()
            );
        }
        Operation::RecoveryBundle {
            recipients_files,
            out,
        } => {
            let summary = boxup::recovery::create_bundle(
                &backend,
                &config,
                &boxup::recovery::BundleRequest {
                    recipients_files,
                    out,
                    owner: invoking_user()?,
                },
            )
            .await?;
            print!("{}", summary.render_text());
        }
        Operation::PackagesInventory { .. } => {
            unreachable!("package inventories are handled before Borg preflight")
        }
        Operation::Prepare | Operation::ValidateConfig | Operation::PrintSchedule => unreachable!(),
        Operation::AuditSources { .. } | Operation::Doctor { .. } => {
            unreachable!("read-only reports are handled before credential validation")
        }
    }
    Ok(())
}

/// Never contacts the repository and never reads secret file contents.
async fn run_report(config: &Config, config_path: &Path, operation: &Operation) -> Result<()> {
    let audit = boxup::audit::audit_current(config);
    match operation {
        Operation::AuditSources { json } => {
            if *json {
                println!("{}", serde_json::to_string_pretty(&audit)?);
            } else {
                print!("{}", boxup::audit::render_text(&audit));
            }
        }
        Operation::Doctor { json } => {
            let report = boxup::doctor::run_doctor(&boxup::doctor::DoctorInput {
                host: &config.host.id,
                repository_location: &config.repository.location,
                index_path: &config.index.path,
                state_dir: &config.backup.state_dir,
                due_hours: config.schedule.due_hours,
                backup_timer: boxup::doctor::backup_timer_enabled(&config.host.id).await,
                profile: Some(boxup::doctor::ProfileInput {
                    config,
                    credential_owner: 0,
                    audit: &audit,
                }),
                system_profile: Some(config_path),
                now: boxup::domain::utc_now(),
            });
            if *json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", boxup::doctor::render_text(&report));
            }
            std::io::stdout().flush()?;
            if report.has_errors() {
                // The report itself explains the errors; signal them by status only.
                std::process::exit(1);
            }
        }
        _ => unreachable!("only read-only reports are dispatched here"),
    }
    Ok(())
}

/// Account that started this helper through pkexec or sudo; root otherwise.
/// It only selects who receives an encrypted recovery bundle and which
/// recipient files and output directory are acceptable.
fn invoking_user() -> Result<u32> {
    for variable in ["PKEXEC_UID", "SUDO_UID"] {
        if let Some(value) = std::env::var_os(variable) {
            return value
                .to_str()
                .and_then(|value| value.parse().ok())
                .with_context(|| format!("invalid {variable}"));
        }
    }
    Ok(0)
}

fn write_backup_event(
    output: &Mutex<BufWriter<std::io::Stdout>>,
    event: &BackupProtocolEvent,
) -> Result<()> {
    write_json_line(output, event)
}

/// Operations that write the repository or its derived state. Read-only
/// operations such as listings and rehearsals do not consume the marker.
fn requires_completed_live_validation(operation: &Operation) -> bool {
    matches!(
        operation,
        Operation::Init
            | Operation::Backup { .. }
            | Operation::Due
            | Operation::Maintenance { .. }
            | Operation::Check { .. }
            | Operation::IndexRefresh
            | Operation::IndexDue
    )
}

fn ensure_live_validation_completed(config: &Config) -> Result<()> {
    let marker = validation_marker(config);
    match fs::symlink_metadata(&marker) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file()
                    && !metadata.file_type().is_symlink()
                    && metadata.uid() == 0
                    && metadata.mode() & 0o022 == 0,
                "live validation marker is unsafe"
            );
            bail!("run 'boxup snapshots --live' before writing to this repository")
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn complete_live_validation(config: &Config) -> Result<()> {
    let marker = validation_marker(config);
    match fs::symlink_metadata(&marker) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file()
                    && !metadata.file_type().is_symlink()
                    && metadata.uid() == 0
                    && metadata.mode() & 0o022 == 0,
                "live validation marker is unsafe"
            );
            fs::remove_file(marker)?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn validation_marker(config: &Config) -> PathBuf {
    config.backup.state_dir.join("requires-live-validation")
}

fn ensure_new_setup_mode(config: &Config) -> Result<()> {
    let path = config.backup.state_dir.join("setup-mode");
    let metadata = fs::symlink_metadata(&path).context("setup mode is unavailable")?;
    ensure!(
        metadata.is_file()
            && !metadata.file_type().is_symlink()
            && metadata.uid() == 0
            && metadata.mode() & 0o077 == 0
            && metadata.len() <= 32,
        "setup mode file is unsafe"
    );
    ensure!(
        fs::read_to_string(path)?.trim() == "new",
        "repository initialization is available only for profiles installed explicitly in new mode"
    );
    Ok(())
}

fn write_json_line<T: serde::Serialize>(
    output: &Mutex<BufWriter<std::io::Stdout>>,
    event: &T,
) -> Result<()> {
    let mut output = output
        .lock()
        .map_err(|_| anyhow!("backup progress output lock was poisoned"))?;
    serde_json::to_writer(&mut *output, event)?;
    writeln!(output)?;
    output.flush()?;
    Ok(())
}

fn interactive_cancellation() -> Result<(
    tokio::sync::watch::Sender<bool>,
    tokio::sync::watch::Receiver<bool>,
)> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let (sender, receiver) = tokio::sync::watch::channel(false);
    let signal_sender = sender.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
            _ = hangup.recv() => {}
        }
        let _ = signal_sender.send(true);
    });
    let stdin_sender = sender.clone();
    std::thread::spawn(move || {
        let mut byte = [0_u8; 1];
        let _ = std::io::stdin().read(&mut byte);
        let _ = stdin_sender.send(true);
    });
    Ok((sender, receiver))
}

async fn cancellable_preflight(
    backend: &BorgBackend,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    ensure!(!*cancel.borrow(), "backup cancelled before Borg preflight");
    let preflight = backend.preflight();
    tokio::pin!(preflight);
    loop {
        tokio::select! {
            result = &mut preflight => return result,
            changed = cancel.changed() => {
                if changed.is_ok() && *cancel.borrow_and_update() {
                    bail!("backup cancelled during Borg preflight");
                }
            }
        }
    }
}

fn validate_root_config(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "config path must be absolute");
    ensure!(
        path.extension()
            .is_some_and(|extension| extension == "toml"),
        "config must have a .toml extension"
    );
    let path_metadata = path
        .symlink_metadata()
        .context("failed to inspect config")?;
    ensure!(
        path_metadata.is_file() && !path_metadata.file_type().is_symlink(),
        "root helper config must be a regular non-symlink file"
    );
    let canonical = path
        .canonicalize()
        .context("failed to canonicalize config")?;
    let root = Path::new("/etc/boxup")
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from("/etc/boxup"));
    ensure!(
        canonical.parent() == Some(root.as_path()),
        "root helper accepts only /etc/boxup/*.toml profiles"
    );
    let profile = canonical
        .file_stem()
        .and_then(|value| value.to_str())
        .context("config profile name is not valid UTF-8")?;
    validate_id("config profile", profile)?;
    let root_metadata = root.metadata()?;
    ensure!(
        root_metadata.is_dir() && root_metadata.uid() == 0 && root_metadata.mode() & 0o022 == 0,
        "/etc/boxup must be a root-owned non-writable directory"
    );
    let metadata = canonical.metadata()?;
    ensure!(
        metadata.uid() == 0,
        "root helper config must be owned by root"
    );
    ensure!(
        metadata.mode() & 0o077 == 0,
        "root helper config must be accessible only by root"
    );
    Ok(canonical)
}

fn validate_system_credentials(config: &Config) -> Result<()> {
    let mut secrets = vec![
        config.repository.passphrase_file.as_path(),
        config.repository.ssh_key.as_path(),
    ];
    if let Some(path) = &config.repository.maintenance_ssh_key {
        secrets.push(path);
    }
    if config.notifications.enabled {
        secrets.extend(config.notifications.endpoint_files().map(PathBuf::as_path));
    }
    for path in secrets {
        let metadata = path
            .symlink_metadata()
            .with_context(|| format!("failed to inspect credential {}", path.display()))?;
        ensure!(
            metadata.is_file()
                && !metadata.file_type().is_symlink()
                && metadata.uid() == 0
                && metadata.mode() & 0o077 == 0,
            "credential must be a root-owned mode-0600-or-tighter regular file: {}",
            path.display()
        );
    }
    let known_hosts = config.repository.known_hosts.symlink_metadata()?;
    ensure!(
        known_hosts.is_file()
            && !known_hosts.file_type().is_symlink()
            && known_hosts.uid() == 0
            && known_hosts.mode() & 0o022 == 0,
        "known_hosts must be a root-owned non-writable regular file"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overwrite_restore_accepts_literal_option_shaped_paths() {
        let cli = Cli::try_parse_from([
            "boxup-root",
            "--config",
            "/etc/boxup/desktop.toml",
            "restore-overwrite",
            "desktop-archive",
            "--",
            "-literal",
        ])
        .unwrap();
        let Operation::RestoreOverwrite { snapshot, paths } = cli.operation else {
            panic!("restore-overwrite was not parsed");
        };
        assert_eq!(snapshot, "desktop-archive");
        assert_eq!(paths, ["-literal"]);
    }

    #[test]
    fn read_only_reports_are_fixed_operations() {
        for (operation, expected_json) in [("audit-sources", true), ("doctor", false)] {
            let mut args = vec![
                "boxup-root",
                "--config",
                "/etc/boxup/desktop.toml",
                operation,
            ];
            if expected_json {
                args.push("--json");
            }
            let cli = Cli::try_parse_from(args).unwrap();
            match cli.operation {
                Operation::AuditSources { json } | Operation::Doctor { json } => {
                    assert_eq!(json, expected_json)
                }
                _ => panic!("{operation} was not parsed as a report"),
            }
        }
        assert!(
            Cli::try_parse_from([
                "boxup-root",
                "--config",
                "/etc/boxup/desktop.toml",
                "doctor",
                "/etc/shadow",
            ])
            .is_err()
        );
    }

    #[test]
    fn rehearsal_is_a_fixed_bounded_read_operation() {
        let cli = Cli::try_parse_from([
            "boxup-root",
            "--config",
            "/etc/boxup/desktop.toml",
            "rehearse",
        ])
        .unwrap();
        let Operation::Rehearse {
            sample,
            max_bytes,
            json,
        } = cli.operation
        else {
            panic!("rehearse was not parsed");
        };
        assert_eq!(sample, boxup::rehearsal::DEFAULT_SAMPLE);
        assert_eq!(max_bytes, boxup::rehearsal::DEFAULT_MAX_BYTES);
        assert!(!json);

        let cli = Cli::try_parse_from([
            "boxup-root",
            "--config",
            "/etc/boxup/desktop.toml",
            "rehearse",
            "--json",
            "--sample",
            "5",
            "--max-bytes",
            "1024",
        ])
        .unwrap();
        assert!(matches!(
            cli.operation,
            Operation::Rehearse {
                sample: 5,
                max_bytes: 1024,
                json: true
            }
        ));
        assert!(!requires_completed_live_validation(&cli.operation));
        assert!(requires_completed_live_validation(&Operation::Backup {
            progress_json: false
        }));
        for extra in [["rehearse", "/home"], ["rehearse", "--to"]] {
            assert!(
                Cli::try_parse_from(
                    ["boxup-root", "--config", "/etc/boxup/desktop.toml"]
                        .into_iter()
                        .chain(extra)
                )
                .is_err()
            );
        }
    }

    #[test]
    fn recovery_and_package_operations_are_fixed() {
        let cli = Cli::try_parse_from([
            "boxup-root",
            "--config",
            "/etc/boxup/desktop.toml",
            "recovery-bundle",
            "--recipients-file",
            "/home/user/local.txt",
            "--recipients-file",
            "/home/user/offline.txt",
            "--out",
            "/home/user/desktop.age",
        ])
        .unwrap();
        let Operation::RecoveryBundle {
            recipients_files,
            out,
        } = cli.operation
        else {
            panic!("recovery-bundle was not parsed");
        };
        assert_eq!(recipients_files.len(), 2);
        assert_eq!(out, Path::new("/home/user/desktop.age"));
        assert!(
            Cli::try_parse_from([
                "boxup-root",
                "--config",
                "/etc/boxup/desktop.toml",
                "recovery-bundle",
                "--out",
                "/home/user/desktop.age",
            ])
            .is_err()
        );

        let cli = Cli::try_parse_from([
            "boxup-root",
            "--config",
            "/etc/boxup/desktop.toml",
            "packages-inventory",
            "desktop-archive",
        ])
        .unwrap();
        assert!(matches!(
            cli.operation,
            Operation::PackagesInventory { snapshot } if snapshot == "desktop-archive"
        ));
    }

    #[test]
    fn backup_progress_protocol_is_explicit() {
        let cli = Cli::try_parse_from([
            "boxup-root",
            "--config",
            "/etc/boxup/desktop.toml",
            "backup",
            "--progress-json",
        ])
        .unwrap();
        assert!(matches!(
            cli.operation,
            Operation::Backup {
                progress_json: true
            }
        ));
    }
}
