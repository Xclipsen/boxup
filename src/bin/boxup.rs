use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use boxup::backend::Backend;
use boxup::broker::client::{BrokerCommand, BrokerKind, failure_code};
use boxup::broker::{BrokerScope, CopyResult, RestoreSummary, prepare_restore_containers};
use boxup::config::BrowseConfig;
use boxup::domain::{
    BackupPhase, BackupProgress, BackupProtocolEvent, BackupProtocolEventKind, Snapshot, utc_now,
};
use boxup::index::{Index, IndexStatus};
use boxup::jobs::{DockerManager, JobRunner, LocalLock, LockMode};
use boxup::restore::journal::RecordState;
use boxup::restore::{
    HomeBinding, RestorePhase, RestoreScope, discard_restore, list_restores, plan_in_place,
    restore, restore_in_place, swap_restore, validate_mountpoint,
};
use boxup::{BorgBackend, Config};
use chrono::Utc;
use clap::{Args, Parser, Subcommand};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "boxup", version, about = "Safe Borg 1.4 backup management")]
struct Cli {
    #[arg(
        long,
        global = true,
        value_name = "FILE",
        default_value = "~/.config/boxup/config.toml"
    )]
    config: PathBuf,
    #[arg(long, global = true, value_name = "FILE")]
    browse_config: Option<PathBuf>,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Setup,
    Automation {
        #[command(subcommand)]
        command: AutomationCommand,
    },
    Init,
    Backup {
        #[command(subcommand)]
        command: Option<BackupCommand>,
    },
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Defer background backups and index refreshes for a while, e.g. during
    /// a game; running ones stop cleanly. The pause ends by itself.
    Pause {
        /// Length of the pause in minutes, 1-720; renew it for a longer one.
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..=720))]
        minutes: u32,
    },
    /// End a pause; a backup that became due starts at once.
    Resume,
    /// Stable, cache-only machine interface for desktop integrations.
    Ui {
        #[command(subcommand)]
        command: UiCommand,
    },
    Snapshots {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        live: bool,
    },
    Ls {
        snapshot: String,
        path: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        live: bool,
    },
    Search {
        query: String,
        #[arg(long)]
        all_snapshots: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show cached versions of one archive path across indexed snapshots.
    Versions {
        path: String,
        #[arg(long)]
        json: bool,
    },
    Restore(RestoreArgs),
    /// List, undo, redo or discard in-place restores.
    Restores(RestoresArgs),
    /// Restore items: Omarchy plugins, themes, app settings and folders.
    Items {
        #[command(subcommand)]
        command: ItemsCommand,
    },
    Mount {
        snapshot: String,
        target: PathBuf,
    },
    Umount {
        target: PathBuf,
    },
    Diff {
        a: String,
        b: String,
        path: Option<String>,
        #[arg(long)]
        json: bool,
    },
    Prune {
        #[arg(long)]
        dry_run: bool,
    },
    Check {
        #[arg(long)]
        verify_data: bool,
    },
    /// Restore a sample of the newest live archive into a private workspace
    /// and compare it with the live files; nothing live is written.
    Rehearse(RehearseArgs),
    Index {
        #[command(subcommand)]
        command: IndexCommand,
    },
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    Key {
        #[command(subcommand)]
        command: KeyCommand,
    },
    Audit {
        #[command(subcommand)]
        command: AuditCommand,
    },
    /// Read-only health checks; never contacts the repository.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Encrypted recovery bundles for reinstalling or replacing this machine.
    Recovery {
        #[command(subcommand)]
        command: RecoveryCommand,
    },
    /// Compare archived package lists with this system; never installs anything.
    Packages {
        #[command(subcommand)]
        command: PackagesCommand,
    },
}

#[derive(Subcommand)]
enum RecoveryCommand {
    Bundle {
        #[command(subcommand)]
        command: BundleCommand,
    },
}

#[derive(Subcommand)]
enum BundleCommand {
    /// Encrypt the profile, credentials, known_hosts, a fresh repokey export
    /// and the latest inventory for at least two public recipients.
    Create {
        #[arg(long = "recipients-file", value_name = "FILE", required = true)]
        recipients_files: Vec<PathBuf>,
        #[arg(long, value_name = "PATH")]
        out: PathBuf,
    },
    /// Decrypt a bundle into a private work directory, check it and wipe it.
    Verify {
        bundle: PathBuf,
        #[arg(long, value_name = "FILE")]
        identity: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Show the most recent bundle recorded for this profile.
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum PackagesCommand {
    /// List packages and Flatpaks of a snapshot that are missing here.
    Diff {
        snapshot: String,
        #[arg(long)]
        json: bool,
        /// Write ~/Restored/Boxup/HOST/packages-SNAPSHOT.sh for review.
        #[arg(long)]
        write: bool,
    },
}

#[derive(Subcommand)]
enum BackupCommand {
    Run,
}

#[derive(Subcommand, Clone)]
enum ItemsCommand {
    /// Suggest items of a cached snapshot (newest by default); not live-validated.
    List {
        snapshot: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Resolve an item against the live archive and show what would change.
    Plan {
        snapshot: String,
        item: String,
        #[arg(long)]
        json: bool,
    },
    /// Replace an item in place; previous versions are kept for undo.
    Restore {
        snapshot: String,
        item: String,
        /// Confirm without typing 'replace'.
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum UiCommand {
    Status,
    Snapshots,
    Browse {
        snapshot: String,
        #[arg(default_value = "")]
        parent: String,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 200)]
        limit: usize,
        /// Compare entries below $HOME with live metadata (no contents read).
        #[arg(long)]
        compare: bool,
    },
    /// Page through cached search results.
    Search {
        query: String,
        #[arg(long)]
        all_snapshots: bool,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 200)]
        limit: usize,
    },
    /// Cached version history of one archive path.
    Versions {
        path: String,
    },
    /// Cached restore item suggestions for $HOME.
    Items {
        snapshot: String,
    },
}

#[derive(Subcommand, Clone, Copy)]
enum AutomationCommand {
    Enable,
    Disable,
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum IndexCommand {
    Refresh,
    /// Rebuild the local cache with shared paths; no Borg or network access.
    Compact,
}

#[derive(Subcommand)]
enum KeyCommand {
    Export {
        #[arg(long, value_name = "PATH")]
        to: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    Validate {
        #[arg(long, value_name = "PATH")]
        system_profile: Option<PathBuf>,
    },
    BrowseDescriptor {
        #[arg(long, value_name = "PATH")]
        system_profile: PathBuf,
    },
    #[command(hide = true)]
    CredentialRequirements,
}

#[derive(Subcommand)]
enum AuditCommand {
    Docker {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        running: bool,
    },
    /// Compare backup sources and one_file_system with the live mount table.
    Sources {
        #[arg(long)]
        json: bool,
    },
}

/// Without `--to` or `--in-place`, a safe copy is published below
/// `~/Restored/Boxup/HOST/`.
#[derive(Args)]
struct RestoreArgs {
    snapshot: String,
    #[arg(required = true)]
    paths: Vec<String>,
    /// Publish into this new or empty directory instead of ~/Restored.
    #[arg(long, value_name = "PATH")]
    to: Option<PathBuf>,
    /// Replace the original paths and keep the previous versions for undo.
    #[arg(long, conflicts_with_all = ["to", "overwrite", "sudo"])]
    in_place: bool,
    /// Confirm --in-place without typing 'replace'.
    #[arg(long, requires = "in_place")]
    yes: bool,
    /// Publish paths of this archived home (home/NAME, var/home/NAME or root)
    /// into your home; administrator only.
    // clap treats `requires` as met when the required flag conflicts with a
    // present one, so the conflicts are repeated here.
    #[arg(
        long,
        value_name = "ARCHIVED_HOME",
        requires = "in_place",
        conflicts_with_all = ["to", "overwrite", "sudo"]
    )]
    from_home: Option<String>,
    #[arg(long)]
    overwrite: bool,
    #[arg(long)]
    sudo: bool,
}

#[derive(Args, Clone, Copy)]
struct RehearseArgs {
    /// Number of regular files to restore and compare.
    #[arg(long, value_name = "N", default_value_t = boxup::rehearsal::DEFAULT_SAMPLE)]
    sample: usize,
    /// Upper bound for the total size of the restored sample.
    #[arg(long, value_name = "BYTES", default_value_t = boxup::rehearsal::DEFAULT_MAX_BYTES)]
    max_bytes: u64,
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct RestoresArgs {
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<RestoresCommand>,
}

#[derive(Subcommand, Clone)]
enum RestoresCommand {
    /// Put the previous versions back.
    Undo { id: String },
    /// Apply an undone restore again.
    Redo { id: String },
    /// Delete the kept versions; the live files stay as they are.
    Discard { id: String },
}

#[derive(Serialize)]
struct StatusOutput {
    host: String,
    repository: String,
    last_backup: Option<chrono::DateTime<Utc>>,
    last_backup_details: Option<boxup::domain::JobRecord>,
    due: bool,
    next_due: Option<chrono::DateTime<Utc>>,
    index: IndexStatus,
    index_usable: bool,
    operation_active: bool,
    estimated_backup_seconds: Option<u64>,
    latest_backup_attempt: Option<boxup::domain::JobRecord>,
    running_jobs: Vec<boxup::domain::JobRecord>,
    jobs: Vec<boxup::domain::JobRecord>,
    last_rehearsal: Option<boxup::domain::JobRecord>,
}

const INDEX_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

#[tokio::main(worker_threads = 2)]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();
    let cli = Cli::parse();
    let ui_request = matches!(&cli.command, Commands::Ui { .. });
    if let Err(error) = run(cli).await {
        if ui_request {
            let response = boxup::ui::failure(
                "local".into(),
                boxup::ui::classify_error(&error),
                boxup::ui::public_error_message(&error),
            );
            println!(
                "{}",
                serde_json::to_string(&response).expect("serializable UI error")
            );
        } else {
            tracing::error!("{error:#}");
        }
        std::process::exit(1);
    }
}

async fn run(mut cli: Cli) -> Result<()> {
    let command = cli.command;
    let default_config_selected = cli.config == Path::new("~/.config/boxup/config.toml");
    expand_config_path(&mut cli.config)?;
    if matches!(command, Commands::Setup) {
        return boxup::setup::run_wizard().await;
    }
    if matches!(
        command,
        Commands::Recovery { .. } | Commands::Packages { .. }
    ) {
        let profile = ProfileContext::resolve(
            &cli.config,
            cli.browse_config.as_deref(),
            default_config_selected,
        );
        return match command {
            Commands::Recovery {
                command: RecoveryCommand::Bundle { command },
            } => run_recovery_bundle(command, profile).await,
            Commands::Packages { command } => run_packages(command, profile?).await,
            _ => unreachable!("only recovery and package commands are dispatched here"),
        };
    }
    if cli.browse_config.is_none()
        && default_config_selected
        && !cli.config.exists()
        && supports_auto_browse(&command)
    {
        cli.browse_config = discover_browse_config()?;
    }
    if let Some(path) = &mut cli.browse_config {
        expand_config_path(path)?;
        let browse = BrowseConfig::load(path)?;
        return run_browse(command, browse).await;
    }
    if let Commands::Restore(args) = &command {
        if args.overwrite {
            ensure!(args.sudo, "--overwrite requires --sudo");
            ensure!(
                args.to.as_deref() == Some(Path::new("/")),
                "--overwrite is allowed only with --to /"
            );
            ensure!(
                std::io::stdin().is_terminal(),
                "overwrite restore requires a TTY"
            );
            invoke_root_restore(&cli.config, args).await?;
            return Ok(());
        }
    }
    if matches!(&command, Commands::Init) {
        ensure!(
            is_system_profile_path(&cli.config),
            "repository initialization requires an installed /etc/boxup/HOST.toml profile in explicit new mode"
        );
    }
    if is_system_profile_path(&cli.config) {
        if let Commands::Key {
            command: KeyCommand::Export { to },
        } = &command
        {
            ensure!(
                to.is_none(),
                "system key export uses the fixed /etc/boxup/HOST.repokey destination"
            );
        }
    }
    let operation = restore_operation(&command)?;
    if is_system_profile_path(&cli.config) {
        if let Some((report, json)) = root_report(&command) {
            return run_root_report(&cli.config, report, json).await;
        }
    }
    if is_system_profile_path(&cli.config) {
        if let Some(operation) = operation {
            let mut channel = RestoreChannel::Broker(BrokerRoute::new(&cli.config)?);
            let hint = format!("boxup --config {}", cli.config.display());
            return run_restore_operation(&mut channel, operation, &hint).await;
        }
        if matches!(&command, Commands::Backup { .. }) {
            let snapshot = invoke_root_backup(&cli.config).await?;
            println!("{}", snapshot.name);
            return Ok(());
        }
        if let Some(operation) = delegated_operation(&command) {
            invoke_root_operation(&cli.config, operation).await?;
            return Ok(());
        }
    }
    let config = Config::load(&cli.config)?;
    let backend = BorgBackend::new(&config);
    let checks_index = matches!(
        &command,
        Commands::Status { .. }
            | Commands::Snapshots { .. }
            | Commands::Ls { .. }
            | Commands::Search { .. }
            | Commands::Versions { .. }
    );
    let status_only = matches!(&command, Commands::Status { .. } | Commands::Ui { .. });
    let _index_lock = (checks_index && !status_only)
        .then(|| LocalLock::acquire(&config.backup.state_dir, LockMode::Shared))
        .transpose()?;
    let index_usable = if checks_index && Index::exists(&config.index.path) {
        cached_index_is_usable(
            &config.index.path,
            &config.repository.location,
            INDEX_MAX_AGE,
        )
    } else {
        false
    };
    let requires_live_backend = match &command {
        Commands::Status { .. }
        | Commands::Ui { .. }
        | Commands::Search { .. }
        | Commands::Versions { .. }
        | Commands::Audit { .. }
        | Commands::Doctor { .. }
        | Commands::Config { .. }
        | Commands::Automation { .. }
        | Commands::Pause { .. }
        | Commands::Resume
        | Commands::Restores(_)
        | Commands::Recovery { .. }
        | Commands::Packages { .. }
        | Commands::Setup => false,
        Commands::Index {
            command: IndexCommand::Compact,
        } => false,
        Commands::Restore(args) if args.overwrite => false,
        Commands::Items {
            command: ItemsCommand::List { .. },
        } => false,
        Commands::Snapshots { live, .. } | Commands::Ls { live, .. } => *live || !index_usable,
        _ => true,
    };
    if requires_live_backend {
        backend.preflight().await?;
    }
    if let Some(operation) = operation {
        // A user-owned profile restores in-process, bound to the caller's home.
        let scope = local_scope()?;
        let mut channel = RestoreChannel::Local {
            config: &config,
            backend: &backend,
            scope,
        };
        let hint = if default_config_selected {
            "boxup".to_owned()
        } else {
            format!("boxup --config {}", cli.config.display())
        };
        return run_restore_operation(&mut channel, operation, &hint).await;
    }

    match command {
        Commands::Setup => unreachable!("setup is handled before loading a profile"),
        Commands::Recovery { .. } | Commands::Packages { .. } => {
            unreachable!("recovery and package commands are handled before profile loading")
        }
        Commands::Automation { command } => {
            run_automation(&config.host.id, command).await?;
        }
        Commands::Pause { minutes } => {
            let mut channel = RestoreChannel::Local {
                config: &config,
                backend: &backend,
                scope: local_scope()?,
            };
            run_pause(&mut channel, minutes).await?;
        }
        Commands::Resume => {
            let mut channel = RestoreChannel::Local {
                config: &config,
                backend: &backend,
                scope: local_scope()?,
            };
            run_pause(&mut channel, 0).await?;
        }
        Commands::Init => {
            privilege_notice("init", &cli.config);
            let _lock = LocalLock::acquire(&config.backup.state_dir, LockMode::Exclusive)?;
            backend.init_repository().await?;
            println!("Repository initialized. Export the repokey now and store it separately.");
        }
        Commands::Backup { .. } => {
            privilege_notice("backup", &cli.config);
            let index = Index::open_with_limit(&config.index.path, config.index.max_bytes)?;
            let renderer = Mutex::new(ProgressRenderer::new());
            let (cancel_sender, cancel_receiver) = tokio::sync::watch::channel(false);
            let mut signals = termination_signals()?;
            tokio::spawn(async move {
                if signals.recv().await.is_some() {
                    let _ = cancel_sender.send(true);
                }
            });
            let snapshot = JobRunner::new(&config, &backend, &index)
                .backup_with_progress_cancellable(
                    |progress| {
                        if let Ok(mut renderer) = renderer.lock() {
                            renderer.render(progress);
                        }
                    },
                    cancel_receiver,
                )
                .await?;
            println!("{}", snapshot.name);
        }
        Commands::Status { json } => {
            let status = load_status(
                config.host.id,
                config.repository.location,
                &config.index.path,
                &config.backup.state_dir,
                config.schedule.due_hours,
                index_usable,
            )?;
            print_status(status, json)?;
        }
        Commands::Ui { command } => {
            print_ui_command(
                command,
                config.host.id,
                &config.index.path,
                &config.backup.state_dir,
                config.schedule.due_hours,
                &config.repository.location,
            )?;
        }
        Commands::Snapshots { json, live } => {
            let snapshots = if !live && index_usable {
                match Index::open_read_only(&config.index.path).and_then(|index| index.snapshots())
                {
                    Ok(snapshots) => snapshots,
                    Err(error) => {
                        tracing::warn!(
                            "cached snapshots failed, falling back to live Borg: {error:#}"
                        );
                        backend.preflight().await?;
                        backend.list_snapshots().await?
                    }
                }
            } else {
                backend.list_snapshots().await?
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&snapshots)?);
            } else {
                for snapshot in snapshots {
                    println!("{}\t{}", snapshot.start.to_rfc3339(), snapshot.name);
                }
            }
        }
        Commands::Ls {
            snapshot,
            path,
            json,
            live,
        } => {
            if !live && index_usable {
                write_cached_files(&config.index.path, &snapshot, path.as_deref(), json)?;
            } else {
                write_live_files(&backend, &snapshot, path.as_deref(), json).await?;
            }
        }
        Commands::Search {
            query,
            all_snapshots,
            json,
        } => {
            ensure!(
                index_usable,
                "index is incomplete, stale, or for another repository; run 'boxup index refresh'"
            );
            let results =
                Index::open_read_only(&config.index.path)?.search(&query, all_snapshots)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&results)?);
            } else {
                for result in results {
                    println!("{}\t{}\t{}", result.snapshot, result.size, result.path);
                }
            }
        }
        Commands::Versions { path, json } => {
            print_versions(&config.index.path, &config.repository.location, &path, json)?;
        }
        Commands::Restore(args) => {
            if args.overwrite {
                invoke_root_restore(&cli.config, &args).await?;
            } else {
                ensure!(!args.sudo, "--sudo is valid only with --overwrite");
                let target = args
                    .to
                    .as_deref()
                    .context("restores without --to are handled before profile dispatch")?;
                let plan = restore(&backend, &config, &args.snapshot, &args.paths, target).await?;
                println!(
                    "Restored {} entries ({} bytes) to {}",
                    plan.files,
                    plan.bytes,
                    target.display()
                );
            }
        }
        Commands::Restores(_) | Commands::Items { .. } => {
            unreachable!("restore history and items are handled before dispatch")
        }
        Commands::Mount { snapshot, target } => {
            validate_mountpoint(&target)?;
            backend.mount(&snapshot, &target).await?;
            println!("Mounted {snapshot} at {}", target.display());
        }
        Commands::Umount { target } => {
            ensure!(
                fs::symlink_metadata(&target)?.is_dir(),
                "mountpoint must be a directory"
            );
            backend.umount(&target).await?;
        }
        Commands::Diff { a, b, path, json } => {
            let mut stream = backend.diff(&a, &b, path.as_deref()).await?;
            if json {
                let mut entries = Vec::new();
                while let Some(entry) = stream.try_next().await? {
                    entries.push(entry);
                }
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else {
                while let Some(entry) = stream.try_next().await? {
                    println!("{}\t{}", entry.change, entry.path);
                }
            }
        }
        Commands::Prune { dry_run } => {
            privilege_notice("maintenance", &cli.config);
            let index = Index::open_with_limit(&config.index.path, config.index.max_bytes)?;
            JobRunner::new(&config, &backend, &index)
                .prune(dry_run)
                .await?;
        }
        Commands::Check { verify_data } => {
            privilege_notice("check", &cli.config);
            let index = Index::open_with_limit(&config.index.path, config.index.max_bytes)?;
            JobRunner::new(&config, &backend, &index)
                .check(verify_data)
                .await?;
        }
        Commands::Rehearse(args) => {
            let index = Index::open_with_limit(&config.index.path, config.index.max_bytes)?;
            let report = boxup::rehearsal::rehearse(
                &backend,
                &config,
                &index,
                &boxup::rehearsal::RehearsalOptions {
                    sample: args.sample,
                    max_bytes: args.max_bytes,
                    lock_wait: None,
                },
            )
            .await?;
            print_rehearsal(&report, args.json)?;
        }
        Commands::Index {
            command: IndexCommand::Compact,
        } => {
            let _lock = LocalLock::acquire(&config.backup.state_dir, LockMode::Exclusive)?;
            let stats = Index::compact_local(config.index.path.clone()).await?;
            println!("{}", serde_json::to_string_pretty(&stats)?);
        }
        Commands::Index {
            command: IndexCommand::Refresh,
        } => {
            let index = Index::open_with_limit(&config.index.path, config.index.max_bytes)?;
            let stats = JobRunner::new(&config, &backend, &index)
                .refresh_index()
                .await?;
            println!(
                "Added {} archives and {} files; removed {} archives",
                stats.archives_added, stats.files_added, stats.archives_removed
            );
        }
        Commands::Config {
            command: ConfigCommand::Validate { system_profile },
        } => {
            if let Some(path) = system_profile {
                config.validate_system_profile(&path)?;
            }
            println!("Configuration is valid");
        }
        Commands::Config {
            command: ConfigCommand::BrowseDescriptor { system_profile },
        } => {
            let browse = BrowseConfig::from_system(&config, &system_profile)?;
            print!("{}", toml::to_string(&browse)?);
        }
        Commands::Config {
            command: ConfigCommand::CredentialRequirements,
        } => {
            let notifications = &config.notifications;
            let required: Vec<&str> = [
                (
                    "discord_webhook",
                    notifications.discord_webhook_file.is_some(),
                ),
                ("webhook", notifications.webhook_file.is_some()),
                ("healthcheck", notifications.healthcheck_file.is_some()),
            ]
            .into_iter()
            .filter(|(_, configured)| notifications.enabled && *configured)
            .map(|(name, _)| name)
            .collect();
            println!(
                "{}",
                if required.is_empty() {
                    "none".to_owned()
                } else {
                    required.join(",")
                }
            );
        }
        Commands::Key {
            command: KeyCommand::Export { to },
        } => {
            let destination = to.unwrap_or_else(|| {
                config
                    .backup
                    .state_dir
                    .join("recovery")
                    .join(format!("{}.repokey", config.host.id))
            });
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
                let mut permissions = fs::metadata(parent)?.permissions();
                use std::os::unix::fs::PermissionsExt;
                permissions.set_mode(0o700);
                fs::set_permissions(parent, permissions)?;
            }
            backend.key_export(&destination).await?;
            println!("Exported repository key to {}", destination.display());
        }
        Commands::Audit {
            command: AuditCommand::Docker { json, running },
        } => {
            let audit = DockerManager::new(&config).audit(!running).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&audit)?);
            } else if !audit.available {
                println!("Docker integration is disabled");
            } else {
                println!("Containers: {}", audit.containers.len());
                println!("Compose projects: {}", audit.compose_projects.join(", "));
                for container in audit.containers {
                    println!(
                        "{}\t{}\trunning={}\tstateful={}\tpostgres={}",
                        container.name,
                        container.image,
                        container.running,
                        container.stateful,
                        container.postgres
                    );
                }
            }
        }
        Commands::Audit {
            command: AuditCommand::Sources { json },
        } => {
            print_source_audit(&boxup::audit::audit_current(&config), json)?;
        }
        Commands::Doctor { json } => {
            let audit = boxup::audit::audit_current(&config);
            let report = boxup::doctor::run_doctor(&boxup::doctor::DoctorInput {
                host: &config.host.id,
                repository_location: &config.repository.location,
                index_path: &config.index.path,
                state_dir: &config.backup.state_dir,
                due_hours: config.schedule.due_hours,
                backup_timer: Some(backup_timer_enabled(&config.host.id)),
                profile: Some(boxup::doctor::ProfileInput {
                    config: &config,
                    credential_owner: nix::unistd::Uid::effective().as_raw(),
                    audit: &audit,
                }),
                system_profile: None,
                now: utc_now(),
            });
            print_doctor(&report, json)?;
        }
    }
    Ok(())
}

async fn run_browse(command: Commands, browse: BrowseConfig) -> Result<()> {
    if let Commands::Automation { command } = &command {
        return run_automation(&browse.host, *command).await;
    }
    if let Commands::Pause { .. } | Commands::Resume = &command {
        let minutes = match &command {
            Commands::Pause { minutes } => *minutes,
            _ => 0,
        };
        let mut channel = RestoreChannel::Broker(BrokerRoute::new(&browse.system_profile)?);
        return run_pause(&mut channel, minutes).await;
    }
    if matches!(&command, Commands::Backup { .. }) {
        let snapshot = invoke_root_backup(&browse.system_profile).await?;
        println!("{}", snapshot.name);
        return Ok(());
    }
    // The browse user never opens the root profile's repository lock: it
    // could hold it and stall root's backups. Cached reads rely on SQLite
    // read transactions; status tests the root-written activity file.
    match &command {
        Commands::Doctor { json } => return run_browse_doctor(&browse, *json),
        Commands::Audit {
            command: AuditCommand::Sources { json },
        } => {
            return run_root_report(&browse.system_profile, RootReport::AuditSources, *json).await;
        }
        _ => {}
    }
    if let Some(operation) = restore_operation(&command)? {
        let mut channel = RestoreChannel::Broker(BrokerRoute::new(&browse.system_profile)?);
        return run_restore_operation(&mut channel, operation, "boxup").await;
    }
    ensure!(
        !matches!(&command, Commands::Restore(_)),
        "restore --to and --overwrite need an explicit --config /etc/boxup/HOST.toml; omit --to to restore into ~/Restored/Boxup/HOST"
    );
    let index_exists = Index::exists(&browse.index_path);
    let index_usable = if index_exists && !matches!(&command, Commands::Ui { .. }) {
        cached_index_is_usable(
            &browse.index_path,
            &browse.repository_location,
            INDEX_MAX_AGE,
        )
    } else {
        false
    };
    match command {
        Commands::Status { json } => {
            let status = load_status(
                browse.host,
                browse.repository_location,
                &browse.index_path,
                &browse.state_dir,
                browse.due_hours,
                index_usable,
            )?;
            print_status(status, json)?;
        }
        Commands::Ui { command } => {
            print_ui_command(
                command,
                browse.host,
                &browse.index_path,
                &browse.state_dir,
                browse.due_hours,
                &browse.repository_location,
            )?;
        }
        Commands::Snapshots { json, live } => {
            if live || !index_usable {
                invoke_root_operation(&browse.system_profile, RootOperation::Snapshots { json })
                    .await?;
            } else {
                match Index::open_read_only(&browse.index_path).and_then(|index| index.snapshots())
                {
                    Ok(snapshots) => {
                        if json {
                            println!("{}", serde_json::to_string_pretty(&snapshots)?);
                        } else {
                            for snapshot in snapshots {
                                println!("{}\t{}", snapshot.start.to_rfc3339(), snapshot.name);
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            "cached snapshots failed, falling back to live Borg: {error:#}"
                        );
                        invoke_root_operation(
                            &browse.system_profile,
                            RootOperation::Snapshots { json },
                        )
                        .await?;
                    }
                }
            }
        }
        Commands::Ls {
            snapshot,
            path,
            json,
            live,
        } => {
            if live || !index_usable {
                invoke_root_operation(
                    &browse.system_profile,
                    RootOperation::Ls {
                        snapshot,
                        path,
                        json,
                    },
                )
                .await?;
            } else {
                write_cached_files(&browse.index_path, &snapshot, path.as_deref(), json)?;
            }
        }
        Commands::Search {
            query,
            all_snapshots,
            json,
        } => {
            ensure!(
                index_usable,
                "browse index is incomplete, mismatched, or stale"
            );
            let results =
                Index::open_read_only(&browse.index_path)?.search(&query, all_snapshots)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&results)?);
            } else {
                for result in results {
                    println!("{}\t{}\t{}", result.snapshot, result.size, result.path);
                }
            }
        }
        Commands::Versions { path, json } => {
            print_versions(&browse.index_path, &browse.repository_location, &path, json)?;
        }
        Commands::Index {
            command: IndexCommand::Compact,
        } => {
            invoke_root_operation(&browse.system_profile, RootOperation::IndexCompact).await?;
        }
        Commands::Index {
            command: IndexCommand::Refresh,
        } => {
            invoke_root_operation(&browse.system_profile, RootOperation::IndexRefresh).await?;
        }
        Commands::Rehearse(args) => {
            invoke_root_operation(&browse.system_profile, RootOperation::rehearse(args)).await?;
        }
        Commands::Automation { .. } => unreachable!("automation is handled before index access"),
        Commands::Pause { .. } | Commands::Resume => {
            unreachable!("pause and resume are handled before index access")
        }
        Commands::Setup => unreachable!("setup is handled before browse profile discovery"),
        Commands::Recovery { .. } | Commands::Packages { .. } => {
            unreachable!("recovery and package commands are handled before profile loading")
        }
        _ => bail!(
            "--browse-config supports only backup, automation, pause, resume, status, ui, snapshots, ls, search, versions, index refresh and compact, rehearse, doctor, audit sources, restore without --to, restores, and items"
        ),
    }
    Ok(())
}

fn cached_index_is_usable(path: &Path, repository_location: &str, _max_age: Duration) -> bool {
    match Index::open_read_only(path)
        .and_then(|index| index.status())
        .map(|status| {
            status.is_browsable()
                && status.repository_location.as_deref() == Some(repository_location)
        }) {
        Ok(usable) => usable,
        Err(error) => {
            tracing::warn!(index = %path.display(), "cached index is unavailable: {error:#}");
            false
        }
    }
}

fn load_status(
    host: String,
    repository: String,
    index_path: &Path,
    state_dir: &Path,
    due_hours: u64,
    index_usable: bool,
) -> Result<StatusOutput> {
    let (summary, last_rehearsal) = if Index::exists(index_path) {
        let index = Index::open_read_only(index_path)?;
        (index.summary()?, index.latest_job("rehearsal")?)
    } else {
        Default::default()
    };
    let index = summary.status;
    let last_backup_details = summary.last_backup;
    let latest_backup_attempt = summary.latest_backup;
    let mut running_jobs = summary.running_jobs;
    let jobs = summary.jobs;
    let estimated_backup_seconds = summary.estimated_backup_seconds;
    let last_backup = last_backup_details.as_ref().and_then(|job| job.finished_at);
    let due_after = chrono::Duration::hours(
        i64::try_from(due_hours).context("schedule due interval is too large")?,
    );
    let next_due = last_backup.map(|last| last + due_after);
    let due = next_due.is_none_or(|next| utc_now() >= next);
    let operation_active = LocalLock::is_held(state_dir)?;
    if !operation_active {
        running_jobs.clear();
    }
    Ok(StatusOutput {
        host,
        repository,
        last_backup,
        last_backup_details,
        due,
        next_due,
        index,
        index_usable,
        operation_active,
        estimated_backup_seconds,
        latest_backup_attempt,
        running_jobs,
        jobs,
        last_rehearsal,
    })
}

fn print_ui_command(
    command: UiCommand,
    host: String,
    index_path: &Path,
    state_dir: &Path,
    due_hours: u64,
    repository_location: &str,
) -> Result<()> {
    let data = match command {
        UiCommand::Status => serde_json::to_value(boxup::ui::load_ui_status(
            host.clone(),
            index_path,
            state_dir,
            due_hours,
            repository_location,
            backup_timer_enabled(&host),
            index_timer_enabled(&host),
        )?)?,
        UiCommand::Snapshots => serde_json::to_value(boxup::ui::cached_snapshots(
            index_path,
            repository_location,
        )?)?,
        UiCommand::Browse {
            snapshot,
            parent,
            offset,
            limit,
            compare: false,
        } => serde_json::to_value(boxup::ui::cached_directory(
            index_path,
            repository_location,
            &snapshot,
            &parent,
            offset,
            limit,
        )?)?,
        UiCommand::Browse {
            snapshot,
            parent,
            offset,
            limit,
            compare: true,
        } => {
            // Runs as the calling user; only paths below their home are compared.
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|home| home.is_absolute())
                .context("HOME is unavailable")?;
            serde_json::to_value(boxup::ui::cached_directory_compare(
                index_path,
                repository_location,
                &snapshot,
                &parent,
                offset,
                limit,
                Some(&home),
            )?)?
        }
        UiCommand::Search {
            query,
            all_snapshots,
            offset,
            limit,
        } => {
            let mut data = serde_json::to_value(boxup::ui::cached_search(
                index_path,
                repository_location,
                &query,
                all_snapshots,
                offset,
                limit,
            )?)?;
            data["source"] = json!("cache");
            data
        }
        UiCommand::Versions { path } => {
            let path = boxup::ui::archive_path(&path)?;
            let versions = boxup::ui::cached_versions(index_path, repository_location, &path)?;
            json!({"source": "cache", "path": path, "versions": versions})
        }
        UiCommand::Items { snapshot } => {
            // Runs as the calling user and reads only the cache.
            let (context, notes) = local_scope()?.item_context()?;
            let items = boxup::items::discover_cached(
                &Index::open_read_only(index_path)?,
                repository_location,
                &snapshot,
                &context,
            )?;
            json!({"source": "cache", "snapshot": snapshot, "items": items, "notes": notes})
        }
    };
    println!(
        "{}",
        serde_json::to_string(&boxup::ui::success("local".into(), data)?)?
    );
    Ok(())
}

/// Print cached versions of one path; never contacts the repository.
fn print_versions(
    index_path: &Path,
    repository_location: &str,
    path: &str,
    json: bool,
) -> Result<()> {
    let path = boxup::ui::archive_path(path)?;
    let versions = boxup::ui::cached_versions(index_path, repository_location, &path)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "source": "cache",
                "path": path,
                "versions": versions,
            }))?
        );
        return Ok(());
    }
    for line in versions_table(&path, &versions)? {
        println!("{line}");
    }
    Ok(())
}

fn versions_table(path: &str, versions: &[boxup::index::PathVersion]) -> Result<Vec<String>> {
    // Index contents are untrusted; keep control characters off the terminal.
    let printable = |value: &str| -> String {
        value
            .chars()
            .map(|c| if c.is_control() { '?' } else { c })
            .collect()
    };
    let mut lines = vec![
        "Cached index data, not live-validated; restores revalidate the live archive.".to_owned(),
        format!("Path: {}", printable(path)),
    ];
    if versions.is_empty() {
        lines.push("No indexed snapshot contains this path.".to_owned());
        return Ok(lines);
    }
    let mut rows = vec![[
        "FIRST SNAPSHOT".to_owned(),
        "LAST SNAPSHOT".to_owned(),
        "ARCHIVES".to_owned(),
        "TYPE".to_owned(),
        "SIZE".to_owned(),
        "MODIFIED (UTC)".to_owned(),
        "NOTE".to_owned(),
    ]];
    for version in versions {
        rows.push([
            printable(&version.first_snapshot),
            printable(&version.last_snapshot),
            version.snapshots.to_string(),
            serde_json::to_value(version.kind)?
                .as_str()
                .unwrap_or("other")
                .to_owned(),
            human_bytes(version.size),
            version.mtime.map_or_else(
                || "-".to_owned(),
                |mtime| mtime.format("%Y-%m-%d %H:%M:%S").to_string(),
            ),
            version
                .deleted_after
                .as_deref()
                .map(|name| format!("missing from {}", printable(name)))
                .unwrap_or_default(),
        ]);
    }
    let mut widths = [0; 7];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    for row in rows {
        let line = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect::<Vec<_>>()
            .join("  ");
        lines.push(line.trim_end().to_owned());
    }
    Ok(lines)
}

fn print_status(status: StatusOutput, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }
    let running = status.running_jobs.first();
    let latest_backup = status.latest_backup_attempt.as_ref();
    let health = if latest_backup.is_some_and(|job| {
        job.state == boxup::domain::JobState::Running
            && status.operation_active
            && running.is_some_and(|running| running.id == job.id)
    }) {
        "running"
    } else if latest_backup.is_some_and(|job| job.state == boxup::domain::JobState::Running) {
        "stale"
    } else if latest_backup.is_some_and(|job| job.state == boxup::domain::JobState::Failed) {
        "last attempt failed"
    } else if status.last_backup.is_some() {
        "healthy"
    } else {
        "no successful backup"
    };
    println!("Host: {}", status.host);
    println!("Repository: {}", status.repository);
    println!("Backup: {health}");
    println!(
        "Last success: {}",
        status
            .last_backup
            .map(|value| value.to_rfc3339())
            .unwrap_or_else(|| "never".into())
    );
    if let Some(job) = &status.last_backup_details {
        if let Some(archive) = &job.archive_name {
            println!("Archive: {archive}");
        }
        if let Some(finished) = job.finished_at {
            let seconds = finished
                .signed_duration_since(job.started_at)
                .num_seconds()
                .max(0) as u64;
            println!("Duration: {}", human_duration(seconds));
        }
        if job.stats_recorded {
            println!(
                "Data: {} logical, {} compressed, {} new, {} files",
                human_bytes(job.original_bytes),
                human_bytes(job.compressed_bytes),
                human_bytes(job.deduplicated_bytes),
                job.files
            );
        } else {
            println!("Data: unknown (backup predates statistics tracking)");
        }
    }
    println!(
        "Next due: {}{}",
        status
            .next_due
            .map(|value| value.to_rfc3339())
            .unwrap_or_else(|| "now".into()),
        if status.due { " (due)" } else { "" }
    );
    if let Some(job) = running {
        println!(
            "Current job: {} ({})  {} files  {} processed",
            job.phase.as_deref().unwrap_or("starting"),
            if status.operation_active {
                "active"
            } else {
                "stale"
            },
            job.files,
            human_bytes(job.original_bytes)
        );
    } else if status.operation_active {
        println!("Current job: operation active (details not yet recorded)");
    }
    if let Some(estimate) = status.estimated_backup_seconds {
        println!("Historical estimate: ~{}", human_duration(estimate));
    } else {
        println!("Historical estimate: unavailable (need 3 successful runs)");
    }
    println!(
        "Index storage: {} ({} reusable inside the database)",
        human_bytes(status.index.database_bytes),
        human_bytes(status.index.reusable_bytes)
    );
    if status.index.schema_version < boxup::index::INDEX_SCHEMA_VERSION
        && status.index.schema_version > 0
    {
        println!("Index storage: older format; the next index refresh converts it");
    }
    println!(
        "Index: {}{}",
        if status.index.complete {
            "complete"
        } else {
            "incomplete"
        },
        if status.index_usable {
            ", usable"
        } else {
            ", not usable"
        }
    );
    println!(
        "Index refreshed: {}",
        status
            .index
            .refreshed_at
            .map(|value| value.to_rfc3339())
            .unwrap_or_else(|| "never".into())
    );
    match &status.last_rehearsal {
        Some(job) => println!(
            "Restore rehearsal: {:?} {}{}",
            job.state,
            job.finished_at.unwrap_or(job.started_at).to_rfc3339(),
            job.message
                .as_deref()
                .map_or_else(String::new, |message| format!(" ({message})"))
        ),
        None => println!("Restore rehearsal: never"),
    }
    if !status.jobs.is_empty() {
        println!("Recent jobs:");
        for job in status.jobs.iter().take(5) {
            let duration = job.finished_at.map(|finished| {
                human_duration(
                    finished
                        .signed_duration_since(job.started_at)
                        .num_seconds()
                        .max(0) as u64,
                )
            });
            println!(
                "  {}  {:?}  {}{}",
                job.started_at.to_rfc3339(),
                job.state,
                job.kind,
                duration.map_or_else(String::new, |value| format!("  {value}"))
            );
            if let Some(message) = &job.message {
                println!("  {message}");
            }
        }
    }
    Ok(())
}

/// Prints the report and fails the command when restored data did not match.
fn print_rehearsal(report: &boxup::rehearsal::RehearsalReport, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
    } else {
        println!("{}", report.render_text());
    }
    ensure!(
        report.succeeded(),
        "restore rehearsal found {} mismatched files",
        report.mismatches.len()
    );
    Ok(())
}

struct ProgressRenderer {
    interactive: bool,
    last_phase: Option<BackupPhase>,
    last_log: Instant,
}

impl ProgressRenderer {
    fn new() -> Self {
        Self {
            interactive: std::io::stderr().is_terminal(),
            last_phase: None,
            last_log: Instant::now()
                .checked_sub(Duration::from_secs(60))
                .unwrap_or_else(Instant::now),
        }
    }

    fn render(&mut self, progress: BackupProgress) {
        let phase_changed = self.last_phase != Some(progress.phase);
        let terminal = matches!(progress.phase, BackupPhase::Complete | BackupPhase::Failed);
        if !self.interactive && !phase_changed && self.last_log.elapsed() < Duration::from_secs(30)
        {
            return;
        }

        let line = format_backup_progress(progress);
        if self.interactive {
            eprint!("\r\x1b[2K{line}");
            if terminal {
                eprintln!();
            }
            let _ = std::io::stderr().flush();
        } else {
            eprintln!("{line}");
        }
        self.last_phase = Some(progress.phase);
        self.last_log = Instant::now();
    }
}

fn format_backup_progress(progress: BackupProgress) -> String {
    let phase = match progress.phase {
        BackupPhase::Preparing => "Preparing",
        BackupPhase::Auditing => "Auditing",
        BackupPhase::Staging => "Staging application data",
        BackupPhase::CreatingArchive => "Creating archive",
        BackupPhase::RefreshingIndex => "Refreshing index",
        BackupPhase::Finalizing => "Finalizing",
        BackupPhase::Complete => "Backup complete",
        BackupPhase::Failed => "Backup failed",
    };
    let (bar, estimate) = estimated_bar(progress);
    let mut details = format!(
        "{} files  {} processed  {} new",
        progress.files,
        human_bytes(progress.original_bytes),
        human_bytes(progress.deduplicated_bytes)
    );
    if progress.elapsed_seconds > 0 && progress.original_bytes > 0 {
        details.push_str(&format!(
            "  {}/s",
            human_bytes(progress.original_bytes / progress.elapsed_seconds)
        ));
    }
    format!(
        "{phase:<24} [{bar}] {estimate}  elapsed {}  {details}",
        human_duration(progress.elapsed_seconds)
    )
}

fn estimated_bar(progress: BackupProgress) -> (String, String) {
    const WIDTH: usize = 18;
    if matches!(progress.phase, BackupPhase::Complete) {
        return ("=".repeat(WIDTH), "100%".into());
    }
    if let Some(total) = progress.estimated_total_seconds.filter(|total| *total > 0) {
        let ratio = (progress.elapsed_seconds as f64 / total as f64).min(0.95);
        let filled = (ratio * WIDTH as f64).floor() as usize;
        let bar = format!("{}{}", "=".repeat(filled), ".".repeat(WIDTH - filled));
        let estimate = if progress.elapsed_seconds < total {
            format!(
                "~{:.0}%  ETA ~{}",
                ratio * 100.0,
                human_duration(total - progress.elapsed_seconds)
            )
        } else {
            "~95%  longer than estimate".into()
        };
        return (bar, estimate);
    }
    let position = (progress.elapsed_seconds as usize) % WIDTH;
    let mut bar = vec!['.'; WIDTH];
    bar[position] = '=';
    (
        bar.into_iter().collect(),
        "estimating (need 3 successful runs)".into(),
    )
}

fn human_duration(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = seconds % 3600 / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

struct ListingOutput {
    output: std::io::BufWriter<std::io::Stdout>,
    json: bool,
    first: bool,
}

impl ListingOutput {
    fn new(json: bool) -> Result<Self> {
        let mut output = std::io::BufWriter::new(std::io::stdout());
        if json {
            write!(output, "[")?;
        }
        Ok(Self {
            output,
            json,
            first: true,
        })
    }
    fn item(&mut self, item: &boxup::domain::ArchiveItem) -> Result<()> {
        if self.json {
            if !self.first {
                write!(self.output, ",")?;
            }
            serde_json::to_writer(&mut self.output, item)?;
        } else {
            writeln!(self.output, "{:?}\t{}\t{}", item.kind, item.size, item.path)?;
        }
        self.first = false;
        Ok(())
    }
    fn finish(mut self) -> Result<()> {
        if self.json {
            writeln!(self.output, "]")?;
        }
        self.output.flush()?;
        Ok(())
    }
}

fn write_cached_files(
    index_path: &Path,
    snapshot: &str,
    prefix: Option<&str>,
    json: bool,
) -> Result<()> {
    let index = Index::open_read_only(index_path)?;
    let mut output = ListingOutput::new(json)?;
    index.visit_files(snapshot, prefix, |item| output.item(&item))?;
    output.finish()
}

async fn write_live_files(
    backend: &BorgBackend,
    snapshot: &str,
    path: Option<&str>,
    json: bool,
) -> Result<()> {
    let mut stream = backend.list_files(snapshot, path).await?;
    let mut output = ListingOutput::new(json)?;
    while let Some(item) = stream.try_next().await? {
        output.item(&item)?;
    }
    output.finish()
}

fn expand_config_path(path: &mut PathBuf) -> Result<()> {
    if path == Path::new("~") || path.starts_with("~/") {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME is unavailable")?;
        *path = home.join(path.strip_prefix("~").expect("prefix checked"));
    }
    ensure!(path.is_absolute(), "config path must be absolute");
    Ok(())
}

fn supports_auto_browse(command: &Commands) -> bool {
    match command {
        // Explicit destinations and emergency overwrite keep requiring an
        // explicit profile.
        Commands::Restore(args) => args.to.is_none() && !args.overwrite,
        _ => matches!(
            command,
            Commands::Backup { .. }
                | Commands::Automation { .. }
                | Commands::Pause { .. }
                | Commands::Resume
                | Commands::Status { .. }
                | Commands::Ui { .. }
                | Commands::Snapshots { .. }
                | Commands::Ls { .. }
                | Commands::Search { .. }
                | Commands::Rehearse(_)
                | Commands::Versions { .. }
                | Commands::Restores(_)
                | Commands::Items { .. }
                | Commands::Index {
                    command: IndexCommand::Refresh | IndexCommand::Compact,
                }
                | Commands::Doctor { .. }
                | Commands::Audit {
                    command: AuditCommand::Sources { .. },
                }
        ),
    }
}

fn discover_browse_config() -> Result<Option<PathBuf>> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is unavailable")?;
    discover_browse_config_in(&home.join(".config/boxup"))
}

fn discover_browse_config_in(directory: &Path) -> Result<Option<PathBuf>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("failed to inspect browse config directory"),
    };
    let mut candidates = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.is_file()
            && !metadata.file_type().is_symlink()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with("-browse.toml"))
        {
            candidates.push(path);
        }
    }
    candidates.sort();
    ensure!(
        candidates.len() <= 1,
        "multiple browse profiles found; select one with --browse-config"
    );
    Ok(candidates.pop())
}

async fn invoke_root_backup(config: &Path) -> Result<Snapshot> {
    let mut signals = termination_signals()?;
    let mut cancellation_reported = false;
    let mut command = if nix::unistd::Uid::effective().is_root() {
        Command::new("/usr/lib/boxup/boxup-root")
    } else {
        let mut command = Command::new("/usr/bin/sudo");
        command.arg("-n");
        command.arg("/usr/lib/boxup/boxup-root");
        command
    };
    let mut child = command
        .arg("--config")
        .arg(config)
        .arg("backup")
        .arg("--progress-json")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .context("failed to start fixed privileged backup helper")?;
    let mut control = Some(
        child
            .stdin
            .take()
            .context("backup helper control pipe was unavailable")?,
    );
    let stdout = child
        .stdout
        .take()
        .context("backup helper stdout was unavailable")?;
    let mut lines = BufReader::new(stdout).lines();
    let mut renderer = ProgressRenderer::new();
    let mut snapshot = None;
    let mut complete = false;
    'progress: loop {
        let line = tokio::select! {
            line = lines.next_line() => line?,
            signal = signals.recv(), if !complete => {
                if signal.is_none() {
                    continue;
                }
                if !cancellation_reported {
                    cancellation_reported = true;
                    eprintln!("Cancellation requested; waiting until application data is safely resumed...");
                }
                drop(control.take());
                break 'progress;
            }
        };
        let Some(line) = line else {
            break;
        };
        let event: BackupProtocolEvent = serde_json::from_str(&line)
            .context("privileged backup helper emitted invalid progress data")?;
        ensure!(event.version == 1, "unsupported backup progress protocol");
        match event.event {
            BackupProtocolEventKind::Progress { progress } => {
                complete = progress.phase == BackupPhase::Complete;
                renderer.render(progress);
            }
            BackupProtocolEventKind::Result { snapshot: result } => snapshot = Some(result),
        }
    }
    drop(lines);
    drop(control.take());
    let status = child
        .wait()
        .await
        .context("failed to wait for fixed privileged backup helper")?;
    if cancellation_reported {
        bail!("backup cancelled");
    }
    ensure!(
        status.success(),
        "backup did not complete; open 'boxup' for status and details"
    );
    snapshot.context("privileged backup helper returned no result")
}

fn termination_signals() -> Result<tokio::sync::mpsc::UnboundedReceiver<nix::sys::signal::Signal>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let signal = tokio::select! {
                value = interrupt.recv() => value.map(|_| nix::sys::signal::Signal::SIGINT),
                value = terminate.recv() => value.map(|_| nix::sys::signal::Signal::SIGTERM),
                value = hangup.recv() => value.map(|_| nix::sys::signal::Signal::SIGHUP),
            };
            let Some(signal) = signal else {
                break;
            };
            if sender.send(signal).is_err() {
                break;
            }
        }
    });
    Ok(receiver)
}

fn privilege_notice(operation: &str, config: &Path) {
    if !nix::unistd::Uid::effective().is_root() {
        tracing::info!(
            "running {operation} unprivileged; /etc/boxup profiles are delegated to fixed boxup-root operations automatically"
        );
        tracing::debug!(config = %config.display(), "selected config");
    }
}

async fn run_automation(host: &str, command: AutomationCommand) -> Result<()> {
    match command {
        AutomationCommand::Status { json } => {
            let backup = backup_timer_enabled(host);
            let index = index_timer_enabled(host);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "automatic_backups": backup,
                        "background_indexing": index,
                    }))?
                );
            } else {
                println!(
                    "Automatic backups: {}\nBackground indexing: {}",
                    if backup { "On" } else { "Off" },
                    if index { "On" } else { "Off" }
                );
            }
            return Ok(());
        }
        AutomationCommand::Enable | AutomationCommand::Disable => {}
    }

    let action = match command {
        AutomationCommand::Enable => "enable",
        AutomationCommand::Disable => "disable",
        AutomationCommand::Status { .. } => unreachable!(),
    };
    let mut child = if nix::unistd::Uid::effective().is_root() {
        Command::new("/usr/lib/boxup/setup-automation")
    } else {
        let mut child = Command::new("/usr/bin/pkexec");
        child.arg("/usr/lib/boxup/setup-automation");
        child
    };
    let status = child
        .arg(host)
        .arg(action)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await
        .context("failed to change Boxup automation")?;
    ensure!(status.success(), "could not change Boxup automation");
    Ok(())
}

fn backup_timer_enabled(host: &str) -> bool {
    unit_enabled(&format!("boxup-backup-desktop@{host}.timer"))
        || unit_enabled(&format!("boxup-backup-server@{host}.timer"))
}

fn index_timer_enabled(host: &str) -> bool {
    unit_enabled(&format!("boxup-index@{host}.timer"))
}

fn unit_enabled(unit: &str) -> bool {
    std::process::Command::new("/usr/bin/systemctl")
        .args(["is-enabled", "--quiet", unit])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[derive(Clone)]
enum RootOperation {
    Init,
    Maintenance {
        dry_run: bool,
    },
    Check {
        verify_data: bool,
    },
    IndexRefresh,
    IndexCompact,
    KeyExport,
    Snapshots {
        json: bool,
    },
    Ls {
        snapshot: String,
        path: Option<String>,
        json: bool,
    },
    Rehearse {
        sample: usize,
        max_bytes: u64,
        json: bool,
    },
}

impl RootOperation {
    fn rehearse(args: RehearseArgs) -> Self {
        Self::Rehearse {
            sample: args.sample,
            max_bytes: args.max_bytes,
            json: args.json,
        }
    }
}

fn is_system_profile_path(path: &Path) -> bool {
    path.parent() == Some(Path::new("/etc/boxup"))
        && path
            .extension()
            .is_some_and(|extension| extension == "toml")
}

fn delegated_operation(command: &Commands) -> Option<RootOperation> {
    match command {
        Commands::Init => Some(RootOperation::Init),
        Commands::Prune { dry_run } => Some(RootOperation::Maintenance { dry_run: *dry_run }),
        Commands::Check { verify_data } => Some(RootOperation::Check {
            verify_data: *verify_data,
        }),
        Commands::Index {
            command: IndexCommand::Compact,
        } => Some(RootOperation::IndexCompact),
        Commands::Index {
            command: IndexCommand::Refresh,
        } => Some(RootOperation::IndexRefresh),
        Commands::Key {
            command: KeyCommand::Export { .. },
        } => Some(RootOperation::KeyExport),
        Commands::Snapshots { json, .. } => Some(RootOperation::Snapshots { json: *json }),
        Commands::Ls {
            snapshot,
            path,
            json,
            ..
        } => Some(RootOperation::Ls {
            snapshot: snapshot.clone(),
            path: path.clone(),
            json: *json,
        }),
        Commands::Rehearse(args) => Some(RootOperation::rehearse(*args)),
        _ => None,
    }
}

async fn invoke_root_operation(config: &Path, operation: RootOperation) -> Result<()> {
    let mut command = if nix::unistd::Uid::effective().is_root() {
        Command::new("/usr/lib/boxup/boxup-root")
    } else {
        let mut command = Command::new("/usr/bin/pkexec");
        command.arg("/usr/lib/boxup/boxup-root");
        command
    };
    command.arg("--config").arg(config);
    match operation {
        RootOperation::Init => {
            command.arg("init");
        }
        RootOperation::Maintenance { dry_run } => {
            command.arg("maintenance");
            if dry_run {
                command.arg("--dry-run");
            }
        }
        RootOperation::Check { verify_data } => {
            command.arg("check");
            if verify_data {
                command.arg("--verify-data");
            }
        }
        RootOperation::IndexRefresh => {
            command.arg("index-refresh");
        }
        RootOperation::IndexCompact => {
            command.arg("index-compact");
        }
        RootOperation::KeyExport => {
            command.arg("key-export");
        }
        RootOperation::Snapshots { json } => {
            command.arg("snapshots");
            if json {
                command.arg("--json");
            }
        }
        RootOperation::Ls {
            snapshot,
            path,
            json,
        } => {
            command.arg("ls").arg(snapshot);
            if let Some(path) = path {
                command.arg(path);
            }
            if json {
                command.arg("--json");
            }
        }
        RootOperation::Rehearse {
            sample,
            max_bytes,
            json,
        } => {
            command
                .arg("rehearse")
                .arg("--sample")
                .arg(sample.to_string())
                .arg("--max-bytes")
                .arg(max_bytes.to_string());
            if json {
                command.arg("--json");
            }
        }
    }
    let status = command
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await
        .context("failed to execute fixed privileged helper")?;
    ensure!(status.success(), "privileged operation failed");
    Ok(())
}

/// Profile selected for recovery and package commands.
enum ProfileContext {
    /// Root-owned `/etc/boxup/HOST.toml`, used through fixed root operations.
    System {
        profile: PathBuf,
        host: String,
        state_dir: PathBuf,
    },
    /// A profile readable by the caller, used in-process.
    User(Box<Config>),
}

impl ProfileContext {
    fn resolve(
        config: &Path,
        browse_config: Option<&Path>,
        default_selected: bool,
    ) -> Result<Self> {
        if let Some(path) = browse_config {
            let mut path = path.to_path_buf();
            expand_config_path(&mut path)?;
            return Ok(Self::from_browse(BrowseConfig::load(&path)?));
        }
        if is_system_profile_path(config) {
            let host = config
                .file_stem()
                .and_then(|value| value.to_str())
                .context("system profile name is not UTF-8")?;
            boxup::config::validate_id("host", host)?;
            return Ok(Self::System {
                profile: config.to_path_buf(),
                host: host.to_owned(),
                state_dir: Path::new("/var/lib/boxup").join(host),
            });
        }
        if default_selected && !config.exists() {
            let browse = discover_browse_config()?
                .context("no Boxup profile was found; select one with --config")?;
            return Ok(Self::from_browse(BrowseConfig::load(&browse)?));
        }
        Ok(Self::User(Box::new(Config::load(config)?)))
    }

    fn from_browse(browse: BrowseConfig) -> Self {
        Self::System {
            profile: browse.system_profile,
            host: browse.host,
            state_dir: browse.state_dir,
        }
    }

    fn host(&self) -> &str {
        match self {
            Self::System { host, .. } => host,
            Self::User(config) => &config.host.id,
        }
    }

    fn state_dir(&self) -> &Path {
        match self {
            Self::System { state_dir, .. } => state_dir,
            Self::User(config) => &config.backup.state_dir,
        }
    }
}

async fn run_recovery_bundle(
    command: BundleCommand,
    profile: Result<ProfileContext>,
) -> Result<()> {
    match command {
        BundleCommand::Create {
            recipients_files,
            out,
        } => {
            let recipients_files = recipients_files
                .iter()
                .map(std::path::absolute)
                .collect::<std::io::Result<Vec<_>>>()?;
            let out = std::path::absolute(&out)?;
            match profile? {
                ProfileContext::System { profile, .. } => {
                    let mut args: Vec<std::ffi::OsString> = vec!["recovery-bundle".into()];
                    for file in recipients_files {
                        args.push("--recipients-file".into());
                        args.push(file.into());
                    }
                    args.push("--out".into());
                    args.push(out.into());
                    invoke_root_helper(&profile, &args, false).await?;
                }
                ProfileContext::User(config) => {
                    let backend = BorgBackend::new(&config);
                    backend.preflight().await?;
                    let summary = boxup::recovery::create_bundle(
                        &backend,
                        &config,
                        &boxup::recovery::BundleRequest {
                            recipients_files,
                            out,
                            owner: nix::unistd::Uid::effective().as_raw(),
                        },
                    )
                    .await?;
                    print!("{}", summary.render_text());
                }
            }
        }
        BundleCommand::Verify {
            bundle,
            identity,
            json,
        } => {
            // Verification also works on a fresh system without any profile.
            let marker_state_dir = match profile {
                Ok(profile) => Some(profile.state_dir().to_path_buf()),
                Err(error) => {
                    tracing::debug!("no profile for comparison: {error:#}");
                    None
                }
            };
            let report = boxup::recovery::verify_bundle(&boxup::recovery::VerifyRequest {
                bundle: std::path::absolute(&bundle)?,
                identity: std::path::absolute(&identity)?,
                work_base: boxup::recovery::default_verify_base()?,
                marker_state_dir,
            })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", report.render_text());
            }
            ensure!(report.ok, "the recovery bundle did not pass verification");
        }
        BundleCommand::Status { json } => {
            let status = boxup::recovery::bundle_status(profile?.state_dir())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                print!("{}", status.render_text());
            }
        }
    }
    Ok(())
}

async fn run_packages(command: PackagesCommand, profile: ProfileContext) -> Result<()> {
    let PackagesCommand::Diff {
        snapshot,
        json,
        write,
    } = command;
    boxup::config::validate_id("snapshot", &snapshot)?;
    let archived = match &profile {
        ProfileContext::System { profile, .. } => {
            let output = invoke_root_helper(
                profile,
                &["packages-inventory".into(), snapshot.clone().into()],
                true,
            )
            .await?;
            let archived: boxup::packages::ArchivedPackages = serde_json::from_slice(&output)
                .context("the privileged helper returned invalid package data")?;
            ensure!(
                archived.archive == snapshot,
                "the privileged helper returned package data of another archive"
            );
            archived
        }
        ProfileContext::User(config) => {
            let backend = BorgBackend::new(config);
            boxup::packages::load_archived(&backend, config, &snapshot).await?
        }
    };
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    let current = boxup::packages::query_current(home.as_deref()).await?;
    let diff = boxup::packages::diff_packages(profile.host(), &archived, &current);
    let script = if write {
        ensure!(
            diff.packages_recorded || diff.flatpaks.is_some(),
            "this archive records no package or Flatpak lists; no script was written"
        );
        let home = home.context("HOME is unavailable for the package script")?;
        let home = boxup::restore::replace::HomeBinding::from_directory(&fs::canonicalize(home)?)?;
        let content = boxup::packages::render_script(&diff, utc_now())?;
        Some(boxup::packages::write_script(
            &home,
            profile.host(),
            &snapshot,
            &content,
        )?)
    } else {
        None
    };
    if json {
        let mut value = serde_json::to_value(&diff)?;
        value["script"] = serde_json::to_value(&script)?;
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        print!("{}", boxup::packages::render_text(&diff));
        if let Some(path) = script {
            println!(
                "Script: {}\nBoxup installs nothing. Review it, then run the commands you want yourself.",
                path.display()
            );
        }
    }
    Ok(())
}

/// Run one fixed `boxup-root` operation for a system profile. Standard
/// output is captured (bounded) when `capture` is set, otherwise shown.
async fn invoke_root_helper(
    config: &Path,
    args: &[std::ffi::OsString],
    capture: bool,
) -> Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    const MAX_OUTPUT: u64 = 16 * 1024 * 1024;
    let mut command = if nix::unistd::Uid::effective().is_root() {
        Command::new("/usr/lib/boxup/boxup-root")
    } else {
        let mut command = Command::new("/usr/bin/pkexec");
        command.arg("/usr/lib/boxup/boxup-root");
        command
    };
    command
        .arg("--config")
        .arg(config)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(if capture {
            Stdio::piped()
        } else {
            Stdio::inherit()
        })
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .context("failed to execute fixed privileged helper")?;
    let mut output = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        stdout.take(MAX_OUTPUT + 1).read_to_end(&mut output).await?;
        ensure!(
            output.len() as u64 <= MAX_OUTPUT,
            "privileged helper output is too large"
        );
    }
    let status = child
        .wait()
        .await
        .context("failed to wait for fixed privileged helper")?;
    ensure!(status.success(), "privileged operation failed");
    Ok(output)
}

async fn invoke_root_restore(config: &Path, args: &RestoreArgs) -> Result<()> {
    ensure!(
        config.starts_with("/etc/boxup"),
        "privileged restore requires a profile under /etc/boxup"
    );
    let mut command = if nix::unistd::Uid::effective().is_root() {
        Command::new("/usr/lib/boxup/boxup-root")
    } else {
        let mut command = Command::new("/usr/bin/pkexec");
        command.arg("/usr/lib/boxup/boxup-root");
        command
    };
    command
        .arg("--config")
        .arg(config)
        .arg("restore-overwrite")
        .arg(&args.snapshot)
        .args(&args.paths)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let status = command
        .status()
        .await
        .context("failed to execute fixed privileged helper")?;
    ensure!(status.success(), "privileged restore failed");
    Ok(())
}

/// Read-only reports that need the root-only system profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootReport {
    AuditSources,
    Doctor,
}

fn root_report(command: &Commands) -> Option<(RootReport, bool)> {
    match command {
        Commands::Audit {
            command: AuditCommand::Sources { json },
        } => Some((RootReport::AuditSources, *json)),
        Commands::Doctor { json } => Some((RootReport::Doctor, *json)),
        _ => None,
    }
}

/// Runs a fixed read-only report in the privileged helper, which always emits
/// JSON, and renders it here so both output formats behave identically.
async fn run_root_report(config: &Path, report: RootReport, json: bool) -> Result<()> {
    use tokio::io::AsyncReadExt;

    const REPORT_LIMIT: u64 = 16 * 1024 * 1024;
    let mut command = if nix::unistd::Uid::effective().is_root() {
        Command::new("/usr/lib/boxup/boxup-root")
    } else {
        let mut command = Command::new("/usr/bin/pkexec");
        command.arg("/usr/lib/boxup/boxup-root");
        command
    };
    command
        .arg("--config")
        .arg(config)
        .arg(match report {
            RootReport::AuditSources => "audit-sources",
            RootReport::Doctor => "doctor",
        })
        .arg("--json")
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .context("failed to execute fixed privileged helper")?;
    let stdout = child
        .stdout
        .take()
        .context("privileged helper output was unavailable")?;
    let mut output = Vec::new();
    stdout
        .take(REPORT_LIMIT + 1)
        .read_to_end(&mut output)
        .await
        .context("failed to read privileged report")?;
    if output.len() as u64 > REPORT_LIMIT {
        let _ = child.kill().await;
        bail!("privileged report exceeds the safety limit");
    }
    let status = child
        .wait()
        .await
        .context("failed to wait for fixed privileged helper")?;
    match report {
        RootReport::AuditSources => {
            ensure!(status.success(), "privileged operation failed");
            let audit: boxup::audit::SourceAudit = serde_json::from_slice(&output)
                .context("privileged helper returned an invalid source audit")?;
            print_source_audit(&audit, json)
        }
        RootReport::Doctor => {
            // The helper exits non-zero when the report contains errors.
            let Ok(doctor) = serde_json::from_slice::<boxup::doctor::DoctorReport>(&output) else {
                bail!("privileged operation failed");
            };
            print_doctor(&doctor, json)
        }
    }
}

fn run_browse_doctor(browse: &BrowseConfig, json: bool) -> Result<()> {
    let report = boxup::doctor::run_doctor(&boxup::doctor::DoctorInput {
        host: &browse.host,
        repository_location: &browse.repository_location,
        index_path: &browse.index_path,
        state_dir: &browse.state_dir,
        due_hours: browse.due_hours,
        backup_timer: Some(backup_timer_enabled(&browse.host)),
        profile: None,
        system_profile: Some(&browse.system_profile),
        now: utc_now(),
    });
    print_doctor(&report, json)
}

fn print_source_audit(audit: &boxup::audit::SourceAudit, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(audit)?);
    } else {
        print!("{}", boxup::audit::render_text(audit));
    }
    Ok(())
}

fn print_doctor(report: &boxup::doctor::DoctorReport, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
    } else {
        print!("{}", boxup::doctor::render_text(report));
    }
    std::io::stdout().flush()?;
    let errors = report
        .checks
        .iter()
        .filter(|check| check.severity == boxup::doctor::Severity::Error)
        .count();
    ensure!(errors == 0, "doctor found {errors} error(s)");
    Ok(())
}

/// Restore commands that run through a broker or the in-process engine,
/// rather than into an explicit `--to` destination.
enum RestoreOperation {
    Copy {
        snapshot: String,
        paths: Vec<String>,
    },
    InPlace {
        snapshot: String,
        paths: Vec<String>,
        yes: bool,
        from_home: Option<String>,
    },
    History {
        command: Option<RestoresCommand>,
        json: bool,
    },
    Items(ItemsCommand),
}

fn restore_operation(command: &Commands) -> Result<Option<RestoreOperation>> {
    Ok(match command {
        Commands::Restore(args) if args.overwrite || args.to.is_some() => None,
        Commands::Restore(args) => {
            ensure!(!args.sudo, "--sudo is valid only with --overwrite");
            Some(if args.in_place {
                RestoreOperation::InPlace {
                    snapshot: args.snapshot.clone(),
                    paths: args.paths.clone(),
                    yes: args.yes,
                    from_home: args.from_home.clone(),
                }
            } else {
                RestoreOperation::Copy {
                    snapshot: args.snapshot.clone(),
                    paths: args.paths.clone(),
                }
            })
        }
        Commands::Restores(args) => Some(RestoreOperation::History {
            command: args.command.clone(),
            json: args.json,
        }),
        Commands::Items { command } => Some(RestoreOperation::Items(command.clone())),
        _ => None,
    })
}

/// How restore operations reach the engine: in-process for a user-owned
/// profile, or through a fixed broker for an installed system profile.
enum RestoreChannel<'a> {
    Local {
        config: &'a Config,
        backend: &'a BorgBackend,
        scope: BrokerScope,
    },
    Broker(BrokerRoute),
}

/// Broker selection for an installed system profile. The passwordless
/// session broker serves paths inside `$HOME`; other paths, and requests the
/// session broker refuses with `admin_required`, use the administrator broker
/// and its Polkit authentication. Root calls the administrator broker directly.
struct BrokerRoute {
    profile: PathBuf,
    home: PathBuf,
    admin: bool,
}

impl BrokerRoute {
    fn new(profile: &Path) -> Result<Self> {
        Ok(Self {
            profile: profile.to_path_buf(),
            home: current_home()?,
            admin: nix::unistd::Uid::effective().is_root(),
        })
    }

    fn command(&self, kind: BrokerKind) -> BrokerCommand {
        BrokerCommand {
            kind,
            profile: self.profile.clone(),
            restore_home: self.home.clone(),
            elevate: !nix::unistd::Uid::effective().is_root(),
        }
    }

    async fn call(&mut self, action: Value, session_allowed: bool) -> Result<Value> {
        if !self.admin && session_allowed {
            match self.command(BrokerKind::Session).call(action.clone()).await {
                Err(error) if failure_code(&error) == Some("admin_required") => {
                    eprintln!("This request needs administrator authentication.");
                }
                result => return result,
            }
        }
        // Stay with the administrator broker for the rest of this command so a
        // plan and its replacement are served by the same scope.
        self.admin = true;
        self.command(BrokerKind::Admin).call(action).await
    }
}

/// In-process scope of a user-owned profile, bound to the caller's home.
fn local_scope() -> Result<BrokerScope> {
    Ok(BrokerScope::Admin {
        restore_home: HomeBinding::from_directory(&current_home()?)?,
        requested_by: nix::unistd::Uid::effective().as_raw(),
    })
}

/// Send one protocol action: through the broker route for a system profile,
/// or through the same broker logic in-process for a user-owned profile.
async fn channel_call(
    channel: &mut RestoreChannel<'_>,
    action: Value,
    session_allowed: bool,
) -> Result<Value> {
    match channel {
        RestoreChannel::Broker(route) => route.call(action, session_allowed).await,
        RestoreChannel::Local {
            config,
            backend,
            scope,
        } => {
            let request_id = boxup::broker::client::new_request_id();
            let request = serde_json::from_slice(&boxup::broker::client::request_bytes(
                &request_id,
                action,
            )?)?;
            let broker = boxup::broker::Broker::new(config, scope.clone(), &boxup::broker::Systemd);
            broker
                .handle(*backend, request)
                .await?
                .data
                .context("the restore returned no data")
        }
    }
}

/// `boxup pause` (minutes > 0) and `boxup resume` (0): one `pause_set`
/// request, which the passwordless session broker accepts.
async fn run_pause(channel: &mut RestoreChannel<'_>, minutes: u32) -> Result<()> {
    let data = channel_call(
        channel,
        json!({"action": "pause_set", "minutes": minutes}),
        true,
    )
    .await?;
    match data.get("paused_until").and_then(Value::as_str) {
        Some(until) => println!("Boxup is paused until {until}."),
        None if data.get("catch_up") == Some(&Value::Bool(true)) => {
            println!("Boxup resumed; a backup that became due starts now.")
        }
        None => println!("Boxup resumed."),
    }
    Ok(())
}

/// `$HOME` in the canonical form the brokers require.
fn current_home() -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is unavailable")?;
    fs::canonicalize(&home).with_context(|| format!("HOME is not accessible: {}", home.display()))
}

/// Whether every selection is a normalized path strictly below `home`. This
/// only picks a broker; the broker validates the selection again.
fn paths_inside_home(paths: &[String], home: &Path) -> bool {
    !paths.is_empty()
        && paths.iter().all(|path| {
            let archive = path.strip_prefix('/').unwrap_or(path);
            let normal = archive
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..");
            let target = Path::new("/").join(archive);
            normal && target != home && target.starts_with(home)
        })
}

/// Serialized form of `InPlacePlan`, shared by brokers and in-process plans.
#[derive(Deserialize)]
struct PlanView {
    snapshot: String,
    files: u64,
    bytes: u64,
    entries: Vec<PlanEntryView>,
}

#[derive(Deserialize)]
struct PlanEntryView {
    target: PathBuf,
    archived: String,
    current: String,
    action: String,
    files: u64,
    bytes: u64,
}

async fn run_restore_operation(
    channel: &mut RestoreChannel<'_>,
    operation: RestoreOperation,
    command_hint: &str,
) -> Result<()> {
    match operation {
        RestoreOperation::Copy { snapshot, paths } => {
            let result = restore_copy(channel, &snapshot, &paths).await?;
            println!(
                "Restored {} entries ({}) from {snapshot} to {}",
                result.files,
                human_bytes(result.bytes),
                result.destination.display()
            );
        }
        RestoreOperation::InPlace {
            snapshot,
            paths,
            yes,
            from_home,
        } => restore_replace(channel, &snapshot, &paths, yes, from_home, command_hint).await?,
        RestoreOperation::History { command, json } => {
            restore_history(channel, command, json).await?;
        }
        RestoreOperation::Items(command) => run_items(channel, command, command_hint).await?,
    }
    Ok(())
}

async fn restore_copy(
    channel: &mut RestoreChannel<'_>,
    snapshot: &str,
    paths: &[String],
) -> Result<CopyResult> {
    match channel {
        RestoreChannel::Local {
            config,
            backend,
            scope,
        } => {
            let container = prepare_restore_containers(scope.home(), &config.host.id)?;
            let target = container.join(format!("restore-{}", utc_now().format("%Y%m%dT%H%M%SZ")));
            let plan = restore(*backend, config, snapshot, paths, &target).await?;
            Ok(CopyResult {
                destination: target,
                files: plan.files,
                bytes: plan.bytes,
                snapshot_id: plan.snapshot_id,
            })
        }
        RestoreChannel::Broker(route) => {
            let inside = paths_inside_home(paths, &route.home);
            let data = route
                .call(
                    json!({"action": "restore_copy", "snapshot": snapshot, "paths": paths}),
                    inside,
                )
                .await?;
            Ok(serde_json::from_value(data)?)
        }
    }
}

async fn restore_replace(
    channel: &mut RestoreChannel<'_>,
    snapshot: &str,
    paths: &[String],
    yes: bool,
    from_home: Option<String>,
    command_hint: &str,
) -> Result<()> {
    // Remapping another installation's home is an administrator restore.
    let session_allowed =
        |route: &BrokerRoute| from_home.is_none() && paths_inside_home(paths, &route.home);
    let plan: PlanView = match channel {
        RestoreChannel::Local {
            config,
            backend,
            scope,
        } => {
            let request = scope.remapped_request(
                scope.in_place_request(snapshot.into(), paths.to_vec(), None, None),
                from_home.clone(),
            )?;
            serde_json::from_value(serde_json::to_value(
                plan_in_place(*backend, config, &request).await?,
            )?)?
        }
        RestoreChannel::Broker(route) => {
            let inside = session_allowed(route);
            let data = route
                .call(
                    json!({"action": "restore_plan", "snapshot": snapshot, "paths": paths,
                        "from_home": from_home}),
                    inside,
                )
                .await?;
            serde_json::from_value(data)?
        }
    };
    print_plan(&plan);
    if plan.entries.iter().all(|entry| entry.action == "unchanged") {
        println!("Nothing to restore: the selected paths already match the snapshot.");
        return Ok(());
    }
    confirm_replacement(yes)?;
    let summary = match channel {
        RestoreChannel::Local {
            config,
            backend,
            scope,
        } => {
            let request = scope.remapped_request(
                scope.in_place_request(snapshot.into(), paths.to_vec(), None, None),
                from_home.clone(),
            )?;
            let last = std::cell::Cell::new(None);
            let record = restore_in_place(*backend, config, &request, |progress| {
                if last.replace(Some(progress.phase)) != Some(progress.phase) {
                    eprintln!("{}", restore_phase_label(progress.phase));
                }
            })
            .await?;
            RestoreSummary::from(&record)
        }
        RestoreChannel::Broker(route) => {
            let inside = session_allowed(route);
            let data = route
                .call(
                    json!({"action": "restore_replace", "snapshot": snapshot, "paths": paths,
                        "confirmation": "replace", "from_home": from_home}),
                    inside,
                )
                .await?;
            serde_json::from_value(data)?
        }
    };
    print_replacement(&summary, command_hint);
    Ok(())
}

async fn restore_history(
    channel: &mut RestoreChannel<'_>,
    command: Option<RestoresCommand>,
    json: bool,
) -> Result<()> {
    let Some(command) = command else {
        let restores: Vec<RestoreSummary> = match channel {
            RestoreChannel::Local { config, .. } => list_restores(config, None)?
                .iter()
                .map(RestoreSummary::from)
                .collect(),
            RestoreChannel::Broker(route) => {
                let data = route.call(json!({"action": "restores"}), true).await?;
                serde_json::from_value(data.get("restores").cloned().unwrap_or_default())?
            }
        };
        return print_restores(&restores, json);
    };
    let (action, id) = match &command {
        RestoresCommand::Undo { id } => ("restore_undo", id),
        RestoresCommand::Redo { id } => ("restore_redo", id),
        RestoresCommand::Discard { id } => ("restore_discard", id),
    };
    let summary = match channel {
        RestoreChannel::Local { config, scope, .. } => {
            let caller = scope.caller();
            let home = Some(scope.home());
            let record = match &command {
                RestoresCommand::Undo { .. } => swap_restore(
                    config,
                    id,
                    RecordState::Undone,
                    RestoreScope::Admin,
                    caller,
                    home,
                )?,
                RestoresCommand::Redo { .. } => swap_restore(
                    config,
                    id,
                    RecordState::Applied,
                    RestoreScope::Admin,
                    caller,
                    home,
                )?,
                RestoresCommand::Discard { .. } => {
                    discard_restore(config, id, RestoreScope::Admin, caller, home)?
                }
            };
            RestoreSummary::from(&record)
        }
        RestoreChannel::Broker(route) => {
            let data = route
                .call(json!({"action": action, "id": id}), true)
                .await?;
            serde_json::from_value(data)?
        }
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else if matches!(command, RestoresCommand::Discard { .. }) {
        println!("Deleted the kept versions of restore {}.", summary.id);
    } else {
        println!(
            "Restore {} is now {}.",
            summary.id,
            state_label(summary.state)
        );
        for entry in &summary.entries {
            println!("  {}", entry.target.display());
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct ItemListView {
    snapshot: String,
    items: Vec<ItemSummaryView>,
    #[serde(default)]
    notes: Vec<ItemNoteView>,
}

#[derive(Deserialize)]
struct ItemSummaryView {
    id: String,
    label: String,
    description: String,
    paths: Vec<String>,
    present_paths: usize,
    notes: Vec<ItemNoteView>,
}

#[derive(Deserialize)]
struct ItemNoteView {
    level: String,
    message: String,
    #[serde(default)]
    path: Option<String>,
}

#[derive(Deserialize)]
struct ResolvedItemView {
    label: String,
    snapshot: String,
    missing_paths: Vec<String>,
    notes: Vec<ItemNoteView>,
    running_apps: Vec<String>,
}

#[derive(Deserialize)]
struct PostActionView {
    #[serde(rename = "type")]
    kind: String,
    description: String,
    #[serde(default)]
    argv: Option<Vec<String>>,
}

async fn run_items(
    channel: &mut RestoreChannel<'_>,
    command: ItemsCommand,
    command_hint: &str,
) -> Result<()> {
    match command {
        ItemsCommand::List { snapshot, json } => {
            let snapshot = match snapshot {
                Some(snapshot) => snapshot,
                None => {
                    let snapshots =
                        channel_call(channel, json!({"action": "snapshots"}), true).await?;
                    snapshots
                        .get(0)
                        .and_then(|snapshot| snapshot.get("name"))
                        .and_then(Value::as_str)
                        .context("the browsing cache has no snapshots; run boxup index refresh")?
                        .to_owned()
                }
            };
            let data = channel_call(
                channel,
                json!({"action": "items", "snapshot": snapshot}),
                true,
            )
            .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&data)?);
                return Ok(());
            }
            let list: ItemListView = serde_json::from_value(data)?;
            println!(
                "Restore items in {} (cached index data, not live-validated):",
                list.snapshot
            );
            print_notes(&list.notes);
            for item in &list.items {
                println!(
                    "  {:<40} {} ({}; {}/{} paths cached)",
                    boxup::audit::printable(&item.id),
                    boxup::audit::printable(&item.label),
                    boxup::audit::printable(&item.description),
                    item.present_paths,
                    item.paths.len()
                );
                for note in &item.notes {
                    println!(
                        "      {}: {}",
                        note.level,
                        boxup::audit::printable(&note.message)
                    );
                }
            }
            if list.items.is_empty() {
                println!("  No items found.");
            }
            println!(
                "Plan one with: {command_hint} items plan {} ITEM",
                boxup::audit::printable(&list.snapshot)
            );
        }
        ItemsCommand::Plan {
            snapshot,
            item,
            json,
        } => {
            let data = channel_call(
                channel,
                json!({"action": "item_plan", "snapshot": snapshot, "item": item}),
                true,
            )
            .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&data)?);
                return Ok(());
            }
            print_item_plan(&data)?;
        }
        ItemsCommand::Restore {
            snapshot,
            item,
            yes,
            json,
        } => {
            let data = channel_call(
                channel,
                json!({"action": "item_plan", "snapshot": snapshot, "item": item}),
                true,
            )
            .await?;
            if !json {
                print_item_plan(&data)?;
            }
            let resolved: ResolvedItemView = serde_json::from_value(data["item"].clone())?;
            ensure!(
                resolved.running_apps.is_empty(),
                "close {} before restoring this item",
                resolved.running_apps.join(", ")
            );
            let plan: PlanView = serde_json::from_value(data["plan"].clone())?;
            if plan.entries.iter().all(|entry| entry.action == "unchanged") {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({"restore": null, "unchanged": true}))?
                    );
                } else {
                    println!("Nothing to restore: the item already matches the snapshot.");
                }
                return Ok(());
            }
            confirm_replacement(yes)?;
            let data = channel_call(
                channel,
                json!({"action": "item_restore", "snapshot": resolved.snapshot,
                    "item": item, "confirmation": "replace"}),
                true,
            )
            .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&data)?);
                return Ok(());
            }
            let summary: RestoreSummary = serde_json::from_value(data["restore"].clone())?;
            print_replacement(&summary, command_hint);
            let actions: Vec<PostActionView> =
                serde_json::from_value(data["post_actions"].clone()).unwrap_or_default();
            run_post_actions(&actions)?;
        }
    }
    Ok(())
}

fn print_notes(notes: &[ItemNoteView]) {
    for note in notes {
        match &note.path {
            Some(path) => println!(
                "  {}: {} (/{})",
                note.level,
                boxup::audit::printable(&note.message),
                boxup::audit::printable(path)
            ),
            None => println!(
                "  {}: {}",
                note.level,
                boxup::audit::printable(&note.message)
            ),
        }
    }
}

fn print_item_plan(data: &Value) -> Result<()> {
    let item: ResolvedItemView = serde_json::from_value(data["item"].clone())?;
    let plan: PlanView = serde_json::from_value(data["plan"].clone())?;
    println!("Item: {}", boxup::audit::printable(&item.label));
    print_notes(&item.notes);
    for path in &item.missing_paths {
        println!("  not in the snapshot: /{}", boxup::audit::printable(path));
    }
    if !item.running_apps.is_empty() {
        println!(
            "  close before restoring: {}",
            boxup::audit::printable(&item.running_apps.join(", "))
        );
    }
    print_plan(&plan);
    Ok(())
}

/// Follow-up actions are suggestions. On a terminal, each one runs only after
/// its own confirmation, as the calling user and without a shell; anything
/// outside the fixed allowlist is shown but never run.
fn run_post_actions(actions: &[PostActionView]) -> Result<()> {
    if actions.is_empty() {
        return Ok(());
    }
    println!("Suggested follow-up actions:");
    let home = current_home().ok();
    let interactive = std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && !nix::unistd::Uid::effective().is_root();
    for action in actions {
        let description = boxup::audit::printable(&action.description);
        let Some(argv) = action
            .argv
            .as_deref()
            .filter(|argv| post_action_allowed(&action.kind, argv, home.as_deref()))
        else {
            println!("  - {description}");
            continue;
        };
        let shown = boxup::audit::printable(&argv.join(" "));
        println!("  - {description}\n      {shown}");
        if !interactive {
            continue;
        }
        print!("    Run it now? [y/N] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            continue;
        }
        match std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .status()
        {
            Ok(status) if status.success() => println!("    Done."),
            Ok(status) => println!("    Failed with {status}."),
            Err(error) => println!("    Could not start: {error}"),
        }
    }
    Ok(())
}

fn post_action_allowed(kind: &str, argv: &[String], home: Option<&Path>) -> bool {
    let Some(program) = argv.first() else {
        return false;
    };
    match kind {
        "omarchy_plugin_rescan" => program == "omarchy-shell",
        "omarchy_plugin_enable" | "omarchy_theme_set" => program == "omarchy",
        "hyprland_reload" => program == "hyprctl",
        "run_install_script" => {
            let path = Path::new(program);
            argv.len() == 1
                && path.is_absolute()
                && path.file_name() == Some(std::ffi::OsStr::new("install"))
                && path
                    .components()
                    .all(|part| !matches!(part, std::path::Component::ParentDir))
                && home.is_some_and(|home| path.starts_with(home) && path != home)
        }
        _ => false,
    }
}

fn confirm_replacement(yes: bool) -> Result<()> {
    if yes {
        return Ok(());
    }
    ensure!(
        std::io::stdin().is_terminal(),
        "in-place restore needs confirmation on a terminal; pass --yes to confirm"
    );
    // The prompt goes to stderr so --json output stays parseable.
    eprint!("Type 'replace' to replace these paths: ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    ensure!(
        answer.trim().eq_ignore_ascii_case("replace"),
        "replacement was not confirmed"
    );
    Ok(())
}

fn print_plan(plan: &PlanView) {
    println!("Live plan from {}:", plan.snapshot);
    for entry in &plan.entries {
        let detail = match entry.action.as_str() {
            "unchanged" => entry.archived.clone(),
            "create" => format!(
                "new {}; {} entries, {}",
                entry.archived,
                entry.files,
                human_bytes(entry.bytes)
            ),
            _ => format!(
                "{} replaces current {}; {} entries, {}",
                entry.archived,
                entry.current,
                entry.files,
                human_bytes(entry.bytes)
            ),
        };
        println!(
            "  {:<10} {}  ({detail})",
            entry.action,
            entry.target.display()
        );
    }
    println!(
        "Total: {} entries, {}. Current versions are kept for undo.",
        plan.files,
        human_bytes(plan.bytes)
    );
}

fn print_replacement(summary: &RestoreSummary, command_hint: &str) {
    println!("Restore {} is {}.", summary.id, state_label(summary.state));
    for entry in &summary.entries {
        let previous = if entry.previous == boxup::restore::journal::EntryKind::Absent {
            "created".to_owned()
        } else {
            format!(
                "previous {} kept",
                serde_json::to_value(entry.previous)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default()
            )
        };
        println!("  {}  ({previous})", entry.target.display());
    }
    println!(
        "Previous versions are kept in {} ({}).",
        summary.kept_root.display(),
        human_bytes(summary.kept_bytes)
    );
    println!("Undo with: {command_hint} restores undo {}", summary.id);
    println!(
        "Delete the kept versions with: {command_hint} restores discard {}",
        summary.id
    );
}

fn print_restores(restores: &[RestoreSummary], json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(restores)?);
        return Ok(());
    }
    if restores.is_empty() {
        println!("No in-place restores recorded.");
        return Ok(());
    }
    for summary in restores {
        let target = summary
            .entries
            .first()
            .map(|entry| entry.target.display().to_string())
            .unwrap_or_default();
        let more = summary.entries.len().saturating_sub(1);
        let actions: Vec<&str> = [
            (summary.can_undo, "undo"),
            (summary.can_redo, "redo"),
            (summary.can_discard, "discard"),
        ]
        .into_iter()
        .filter_map(|(available, action)| available.then_some(action))
        .collect();
        println!(
            "{}\t{}\t{}\t{}\t{}{}\tkept {}\t[{}]",
            summary.id,
            state_label(summary.state),
            summary.created_at.to_rfc3339(),
            summary.snapshot,
            target,
            if more > 0 {
                format!(" (+{more} more)")
            } else {
                String::new()
            },
            human_bytes(summary.kept_bytes),
            actions.join(", ")
        );
    }
    Ok(())
}

fn state_label(state: RecordState) -> &'static str {
    match state {
        RecordState::Prepared => "prepared",
        RecordState::Publishing => "publishing",
        RecordState::Applied => "applied",
        RecordState::Undone => "undone",
        RecordState::Partial => "partially applied",
        RecordState::Failed => "failed",
        RecordState::Discarded => "discarded",
    }
}

fn restore_phase_label(phase: RestorePhase) -> &'static str {
    match phase {
        RestorePhase::Validating => "Validating against the live repository...",
        RestorePhase::Extracting => "Extracting...",
        RestorePhase::Verifying => "Verifying the extracted files...",
        RestorePhase::Publishing => "Replacing the selected paths...",
        RestorePhase::Complete => "Restore complete.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_supports_discovery_and_fixed_privileged_delegation() {
        let cli = Cli::try_parse_from(["boxup", "index", "compact"]).unwrap();
        assert!(supports_auto_browse(&cli.command));
        assert!(matches!(
            delegated_operation(&cli.command),
            Some(RootOperation::IndexCompact)
        ));
    }

    #[test]
    fn restore_cli_accepts_literal_option_shaped_paths_after_delimiter() {
        let cli = Cli::try_parse_from([
            "boxup",
            "restore",
            "--to",
            "/restore",
            "host-archive",
            "--",
            "-literal",
        ])
        .unwrap();
        let Commands::Restore(args) = cli.command else {
            panic!("restore command was not parsed");
        };
        assert_eq!(args.paths, ["-literal"]);
    }

    #[test]
    fn restore_without_destination_is_a_safe_copy_that_discovers_browse_profiles() {
        let cli =
            Cli::try_parse_from(["boxup", "restore", "host-archive", "/home/a/notes"]).unwrap();
        assert!(supports_auto_browse(&cli.command));
        let Some(RestoreOperation::Copy { snapshot, paths }) =
            restore_operation(&cli.command).unwrap()
        else {
            panic!("restore without --to is not a copy");
        };
        assert_eq!(snapshot, "host-archive");
        assert_eq!(paths, ["/home/a/notes"]);

        let explicit =
            Cli::try_parse_from(["boxup", "restore", "--to", "/restore", "host-archive", "p"])
                .unwrap();
        assert!(!supports_auto_browse(&explicit.command));
        assert!(restore_operation(&explicit.command).unwrap().is_none());
        let overwrite = Cli::try_parse_from([
            "boxup",
            "restore",
            "host-archive",
            "etc",
            "--to",
            "/",
            "--overwrite",
            "--sudo",
        ])
        .unwrap();
        assert!(!supports_auto_browse(&overwrite.command));
        assert!(restore_operation(&overwrite.command).unwrap().is_none());
        let sudo =
            Cli::try_parse_from(["boxup", "restore", "host-archive", "p", "--sudo"]).unwrap();
        assert!(restore_operation(&sudo.command).is_err());
    }

    #[test]
    fn in_place_restore_requires_compatible_flags() {
        let cli = Cli::try_parse_from([
            "boxup",
            "restore",
            "host-archive",
            "/home/a/.config/hypr",
            "--in-place",
            "--yes",
        ])
        .unwrap();
        assert!(supports_auto_browse(&cli.command));
        assert!(matches!(
            restore_operation(&cli.command).unwrap(),
            Some(RestoreOperation::InPlace { yes: true, .. })
        ));
        for invalid in [
            &["boxup", "restore", "a", "p", "--yes"][..],
            &["boxup", "restore", "a", "p", "--in-place", "--to", "/x"],
            &["boxup", "restore", "a", "p", "--in-place", "--overwrite"],
            &["boxup", "restore", "a", "p", "--in-place", "--sudo"],
        ] {
            assert!(Cli::try_parse_from(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn restore_history_commands_parse() {
        let list = Cli::try_parse_from(["boxup", "restores"]).unwrap();
        assert!(supports_auto_browse(&list.command));
        assert!(matches!(
            restore_operation(&list.command).unwrap(),
            Some(RestoreOperation::History {
                command: None,
                json: false
            })
        ));
        let json = Cli::try_parse_from(["boxup", "restores", "--json"]).unwrap();
        assert!(matches!(
            restore_operation(&json.command).unwrap(),
            Some(RestoreOperation::History { json: true, .. })
        ));
        for (action, expected) in [("undo", "ID-1"), ("redo", "ID-2"), ("discard", "ID-3")] {
            let cli =
                Cli::try_parse_from(["boxup", "restores", action, expected, "--json"]).unwrap();
            let Some(RestoreOperation::History {
                command: Some(command),
                json: true,
            }) = restore_operation(&cli.command).unwrap()
            else {
                panic!("{action} was not parsed");
            };
            let (RestoresCommand::Undo { id }
            | RestoresCommand::Redo { id }
            | RestoresCommand::Discard { id }) = command;
            assert_eq!(id, expected);
        }
        assert!(Cli::try_parse_from(["boxup", "restores", "undo"]).is_err());
        assert!(Cli::try_parse_from(["boxup", "restores", "rollback", "ID"]).is_err());
    }

    #[test]
    fn only_normalized_paths_below_home_use_the_session_broker() {
        let home = Path::new("/home/alice");
        let inside = [
            "/home/alice/Documents".into(),
            "home/alice/.config/hypr".into(),
        ];
        assert!(paths_inside_home(&inside, home));
        for outside in [
            "/home/alice",
            "/home/alicex/notes",
            "/home/alice/../bob",
            "/home/alice//notes",
            "/etc/hosts",
        ] {
            assert!(!paths_inside_home(&[outside.into()], home), "{outside}");
        }
        assert!(!paths_inside_home(
            &["/home/alice/a".into(), "/etc/hosts".into()],
            home
        ));
        assert!(!paths_inside_home(&[], home));
    }

    #[test]
    fn plans_are_read_from_the_protocol_shape() {
        let plan: PlanView = serde_json::from_value(json!({
            "snapshot": "host-archive",
            "snapshot_id": "a".repeat(64),
            "files": 2,
            "bytes": 10,
            "entries": [{
                "archive_path": "home/a/x", "target": "/home/a/x", "archived": "file",
                "current": "file", "action": "replace", "files": 1, "bytes": 10
            }, {
                "archive_path": "home/a/l", "target": "/home/a/l", "archived": "symlink",
                "current": "symlink", "action": "unchanged", "files": 1, "bytes": 0,
                "link_target": "x"
            }]
        }))
        .unwrap();
        assert_eq!(plan.entries.len(), 2);
        assert_eq!(plan.entries[1].action, "unchanged");
        assert_eq!(state_label(RecordState::Undone), "undone");
    }

    #[test]
    fn backup_run_subcommand_is_optional() {
        let short = Cli::try_parse_from(["boxup", "backup"]).unwrap();
        let Commands::Backup { command } = short.command else {
            panic!("backup command was not parsed");
        };
        assert!(command.is_none());

        let legacy = Cli::try_parse_from(["boxup", "backup", "run"]).unwrap();
        let Commands::Backup { command } = legacy.command else {
            panic!("backup run command was not parsed");
        };
        assert!(matches!(command, Some(BackupCommand::Run)));
    }

    #[test]
    fn rehearse_delegates_to_the_fixed_root_operation() {
        let cli = Cli::try_parse_from(["boxup", "rehearse"]).unwrap();
        assert!(supports_auto_browse(&cli.command));
        assert!(matches!(
            delegated_operation(&cli.command),
            Some(RootOperation::Rehearse {
                sample: boxup::rehearsal::DEFAULT_SAMPLE,
                max_bytes: boxup::rehearsal::DEFAULT_MAX_BYTES,
                json: false
            })
        ));
        let cli = Cli::try_parse_from([
            "boxup",
            "rehearse",
            "--sample",
            "3",
            "--max-bytes",
            "4096",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            delegated_operation(&cli.command),
            Some(RootOperation::Rehearse {
                sample: 3,
                max_bytes: 4096,
                json: true
            })
        ));
        assert!(Cli::try_parse_from(["boxup", "rehearse", "--to", "/tmp"]).is_err());
    }

    #[test]
    fn ui_search_versions_and_compare_parse_as_cache_only_commands() {
        let cli = Cli::try_parse_from([
            "boxup",
            "ui",
            "search",
            "notes",
            "--all-snapshots",
            "--offset",
            "5",
            "--limit",
            "10",
        ])
        .unwrap();
        assert!(supports_auto_browse(&cli.command));
        let Commands::Ui {
            command:
                UiCommand::Search {
                    query,
                    all_snapshots,
                    offset,
                    limit,
                },
        } = cli.command
        else {
            panic!("ui search was not parsed");
        };
        assert_eq!(
            (query.as_str(), all_snapshots, offset, limit),
            ("notes", true, 5, 10)
        );

        let cli = Cli::try_parse_from(["boxup", "ui", "search", "notes"]).unwrap();
        let Commands::Ui {
            command:
                UiCommand::Search {
                    all_snapshots,
                    offset,
                    limit,
                    ..
                },
        } = cli.command
        else {
            panic!("ui search defaults were not parsed");
        };
        assert_eq!((all_snapshots, offset, limit), (false, 0, 200));

        let cli = Cli::try_parse_from(["boxup", "ui", "versions", "/home/user/file"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Ui {
                command: UiCommand::Versions { ref path }
            } if path == "/home/user/file"
        ));

        for (arguments, expected) in [
            (&["boxup", "ui", "browse", "snap", "home"][..], false),
            (
                &["boxup", "ui", "browse", "snap", "home", "--compare"][..],
                true,
            ),
        ] {
            let cli = Cli::try_parse_from(arguments).unwrap();
            let Commands::Ui {
                command: UiCommand::Browse { compare, .. },
            } = cli.command
            else {
                panic!("ui browse was not parsed");
            };
            assert_eq!(compare, expected);
        }
    }

    #[test]
    fn versions_table_labels_cache_and_sanitizes_index_text() {
        let day = |d| chrono::DateTime::UNIX_EPOCH + chrono::Duration::days(d);
        let version = boxup::index::PathVersion {
            kind: boxup::domain::FileType::File,
            size: 2048,
            mtime: Some(day(1)),
            mode: None,
            link_target: None,
            first_snapshot: "host-a".into(),
            last_snapshot: "host-\x1b[2Jb".into(),
            first_seen: day(2),
            last_seen: day(3),
            snapshots: 2,
            deleted_after: Some("host-c".into()),
            deleted_seen: Some(day(4)),
        };
        let lines = versions_table("home/user/file", &[version]).unwrap();
        assert!(lines[0].starts_with("Cached index data, not live-validated"));
        assert_eq!(lines[1], "Path: home/user/file");
        assert!(lines[2].starts_with("FIRST SNAPSHOT  LAST SNAPSHOT"));
        assert_eq!(
            lines[3],
            "host-a          host-?[2Jb     2         file  2.0 KiB  1970-01-02 00:00:00  missing from host-c"
        );
        assert!(lines.iter().all(|line| !line.contains('\x1b')));
        let empty = versions_table("home/user/file", &[]).unwrap();
        assert_eq!(empty[2], "No indexed snapshot contains this path.");
    }

    #[test]
    fn versions_is_cache_only_and_supports_browse_discovery() {
        let cli = Cli::try_parse_from(["boxup", "versions", "home/user/file", "--json"]).unwrap();
        assert!(supports_auto_browse(&cli.command));
        assert!(delegated_operation(&cli.command).is_none());
        let Commands::Versions { path, json } = cli.command else {
            panic!("versions was not parsed");
        };
        assert_eq!((path.as_str(), json), ("home/user/file", true));
        assert!(Cli::try_parse_from(["boxup", "versions"]).is_err());
    }

    #[test]
    fn recovery_and_package_commands_parse() {
        let cli = Cli::try_parse_from([
            "boxup",
            "recovery",
            "bundle",
            "create",
            "--recipients-file",
            "local.txt",
            "--recipients-file",
            "offline.txt",
            "--out",
            "desktop.age",
        ])
        .unwrap();
        let Commands::Recovery {
            command:
                RecoveryCommand::Bundle {
                    command:
                        BundleCommand::Create {
                            recipients_files,
                            out,
                        },
                },
        } = cli.command
        else {
            panic!("recovery bundle create was not parsed");
        };
        assert_eq!(recipients_files.len(), 2);
        assert_eq!(out, Path::new("desktop.age"));
        assert!(
            Cli::try_parse_from(["boxup", "recovery", "bundle", "create", "--out", "x.age"])
                .is_err()
        );

        let cli = Cli::try_parse_from([
            "boxup",
            "recovery",
            "bundle",
            "verify",
            "desktop.age",
            "--identity",
            "/media/key.txt",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Recovery {
                command: RecoveryCommand::Bundle {
                    command: BundleCommand::Verify { json: true, .. }
                }
            }
        ));
        assert!(
            Cli::try_parse_from(["boxup", "recovery", "bundle", "verify", "desktop.age"]).is_err()
        );
        assert!(Cli::try_parse_from(["boxup", "recovery", "bundle", "status"]).is_ok());

        let cli = Cli::try_parse_from(["boxup", "packages", "diff", "desktop-archive", "--write"])
            .unwrap();
        assert!(!supports_auto_browse(&cli.command));
        assert!(delegated_operation(&cli.command).is_none());
        let Commands::Packages {
            command:
                PackagesCommand::Diff {
                    snapshot,
                    json,
                    write,
                },
        } = cli.command
        else {
            panic!("packages diff was not parsed");
        };
        assert_eq!(snapshot, "desktop-archive");
        assert!(write && !json);
    }

    #[test]
    fn recovery_profiles_resolve_system_profiles_without_reading_them() {
        let profile =
            ProfileContext::resolve(Path::new("/etc/boxup/desktop.toml"), None, false).unwrap();
        assert_eq!(profile.host(), "desktop");
        assert_eq!(profile.state_dir(), Path::new("/var/lib/boxup/desktop"));
        assert!(matches!(profile, ProfileContext::System { .. }));
        assert!(
            ProfileContext::resolve(Path::new("/etc/boxup/bad.name.toml"), None, false).is_err()
        );
    }

    #[test]
    fn index_refresh_supports_automatic_browse_profile_discovery() {
        let cli = Cli::try_parse_from(["boxup", "index", "refresh"]).unwrap();
        assert!(supports_auto_browse(&cli.command));
    }

    #[test]
    fn no_subcommand_shows_cli_help() {
        let error = match Cli::try_parse_from(["boxup"]) {
            Ok(_) => panic!("CLI unexpectedly accepted a missing subcommand"),
            Err(error) => error,
        };
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn discovers_only_one_regular_browse_profile() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("boxup");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("ignored.toml"), "").unwrap();
        let expected = directory.join("desktop-browse.toml");
        fs::write(&expected, "").unwrap();
        assert_eq!(
            discover_browse_config_in(&directory).unwrap(),
            Some(expected)
        );

        fs::write(directory.join("server-browse.toml"), "").unwrap();
        let error = discover_browse_config_in(&directory).unwrap_err();
        assert!(error.to_string().contains("multiple browse profiles"));
    }

    #[test]
    fn doctor_and_source_audit_parse_and_delegate_to_fixed_reports() {
        let cli = Cli::try_parse_from(["boxup", "doctor", "--json"]).unwrap();
        assert!(matches!(cli.command, Commands::Doctor { json: true }));
        assert!(supports_auto_browse(&cli.command));
        assert_eq!(root_report(&cli.command), Some((RootReport::Doctor, true)));
        assert!(delegated_operation(&cli.command).is_none());

        let cli = Cli::try_parse_from(["boxup", "audit", "sources"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Audit {
                command: AuditCommand::Sources { json: false }
            }
        ));
        assert!(supports_auto_browse(&cli.command));
        assert_eq!(
            root_report(&cli.command),
            Some((RootReport::AuditSources, false))
        );

        let cli = Cli::try_parse_from(["boxup", "audit", "docker", "--json"]).unwrap();
        assert!(!supports_auto_browse(&cli.command));
        assert_eq!(root_report(&cli.command), None);
        assert!(Cli::try_parse_from(["boxup", "doctor", "--fix"]).is_err());
    }

    #[test]
    fn malformed_index_is_not_considered_usable() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("index.sqlite3");
        fs::write(&path, "not sqlite").unwrap();
        assert!(!cached_index_is_usable(&path, "/repository", INDEX_MAX_AGE));
    }

    fn items_command(arguments: &[&str]) -> ItemsCommand {
        let cli = Cli::try_parse_from(arguments).unwrap();
        assert!(supports_auto_browse(&cli.command), "{arguments:?}");
        assert!(delegated_operation(&cli.command).is_none(), "{arguments:?}");
        let Some(RestoreOperation::Items(command)) = restore_operation(&cli.command).unwrap()
        else {
            panic!("{arguments:?} is not an item operation");
        };
        command
    }

    #[test]
    fn items_commands_parse_into_item_operations() {
        assert!(matches!(
            items_command(&["boxup", "items", "list"]),
            ItemsCommand::List {
                snapshot: None,
                json: false
            }
        ));
        let ItemsCommand::List { snapshot, json } =
            items_command(&["boxup", "items", "list", "host-archive", "--json"])
        else {
            panic!("items list was not parsed");
        };
        assert_eq!(snapshot.as_deref(), Some("host-archive"));
        assert!(json);

        let ItemsCommand::Plan {
            snapshot,
            item,
            json,
        } = items_command(&[
            "boxup",
            "items",
            "plan",
            "host-archive",
            "omarchy-plugin:la.clock",
        ])
        else {
            panic!("items plan was not parsed");
        };
        assert_eq!(
            (snapshot.as_str(), item.as_str(), json),
            ("host-archive", "omarchy-plugin:la.clock", false)
        );

        let ItemsCommand::Restore {
            snapshot,
            item,
            yes,
            json,
        } = items_command(&[
            "boxup",
            "items",
            "restore",
            "host-archive",
            "app:git",
            "--yes",
        ])
        else {
            panic!("items restore was not parsed");
        };
        assert_eq!(
            (snapshot.as_str(), item.as_str(), yes, json),
            ("host-archive", "app:git", true, false)
        );
        assert!(matches!(
            items_command(&["boxup", "items", "restore", "s", "custom:x", "--json"]),
            ItemsCommand::Restore {
                yes: false,
                json: true,
                ..
            }
        ));

        for invalid in [
            &["boxup", "items"][..],
            &["boxup", "items", "list", "a", "b"],
            &["boxup", "items", "plan", "host-archive"],
            &["boxup", "items", "restore", "host-archive"],
            &["boxup", "items", "restore", "s", "app:git", "--to", "/x"],
            &["boxup", "items", "restore", "s", "app:git", "--in-place"],
            &["boxup", "items", "undo", "s", "app:git"],
        ] {
            assert!(Cli::try_parse_from(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn ui_items_is_a_cache_only_ui_command() {
        let cli = Cli::try_parse_from(["boxup", "ui", "items", "host-archive"]).unwrap();
        assert!(supports_auto_browse(&cli.command));
        assert!(delegated_operation(&cli.command).is_none());
        assert!(restore_operation(&cli.command).unwrap().is_none());
        assert!(matches!(
            cli.command,
            Commands::Ui {
                command: UiCommand::Items { ref snapshot }
            } if snapshot == "host-archive"
        ));
        assert!(Cli::try_parse_from(["boxup", "ui", "items"]).is_err());
    }

    #[test]
    fn from_home_is_an_in_place_restore_option() {
        let cli = Cli::try_parse_from([
            "boxup",
            "restore",
            "host-archive",
            "home/old/.config/hypr",
            "--in-place",
            "--from-home",
            "home/old",
        ])
        .unwrap();
        assert!(supports_auto_browse(&cli.command));
        let Some(RestoreOperation::InPlace {
            snapshot,
            paths,
            yes,
            from_home,
        }) = restore_operation(&cli.command).unwrap()
        else {
            panic!("--from-home was not an in-place restore");
        };
        assert_eq!(snapshot, "host-archive");
        assert_eq!(paths, ["home/old/.config/hypr"]);
        assert!(!yes);
        assert_eq!(from_home.as_deref(), Some("home/old"));

        let plain =
            Cli::try_parse_from(["boxup", "restore", "host-archive", "p", "--in-place"]).unwrap();
        assert!(matches!(
            restore_operation(&plain.command).unwrap(),
            Some(RestoreOperation::InPlace {
                from_home: None,
                ..
            })
        ));
        for invalid in [
            &["boxup", "restore", "a", "p", "--from-home", "home/old"][..],
            &[
                "boxup",
                "restore",
                "a",
                "p",
                "--from-home",
                "home/old",
                "--yes",
            ],
            // Never silently ignored by a copy into --to or a root overwrite.
            &[
                "boxup",
                "restore",
                "a",
                "p",
                "--to",
                "/x",
                "--from-home",
                "home/old",
            ],
            &[
                "boxup",
                "restore",
                "a",
                "p",
                "--to",
                "/",
                "--overwrite",
                "--sudo",
                "--from-home",
                "home/old",
            ],
            &["boxup", "restore", "a", "p", "--in-place", "--from-home"],
        ] {
            assert!(Cli::try_parse_from(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn only_allowlisted_follow_up_actions_may_run() {
        let home = Path::new("/home/alice");
        let argv = |parts: &[&str]| -> Vec<String> {
            parts.iter().map(|part| (*part).to_owned()).collect()
        };
        for (kind, command) in [
            (
                "omarchy_plugin_rescan",
                argv(&["omarchy-shell", "shell", "rescanPlugins"]),
            ),
            (
                "omarchy_plugin_enable",
                argv(&[
                    "omarchy", "plugin", "enable", "la.clock", "right", "--index", "2",
                ]),
            ),
            (
                "omarchy_theme_set",
                argv(&["omarchy", "theme", "set", "fuji"]),
            ),
            ("hyprland_reload", argv(&["hyprctl", "reload"])),
            (
                "run_install_script",
                argv(&["/home/alice/workspace/omarchy-plugins/install"]),
            ),
            ("run_install_script", argv(&["/home/alice/install"])),
        ] {
            assert!(
                post_action_allowed(kind, &command, Some(home)),
                "{kind} {command:?}"
            );
        }

        for (kind, command) in [
            // Each type allows exactly its own program, by bare name.
            ("omarchy_plugin_rescan", argv(&["omarchy", "shell"])),
            (
                "omarchy_plugin_rescan",
                argv(&["/usr/bin/omarchy-shell", "shell", "rescanPlugins"]),
            ),
            ("omarchy_plugin_enable", argv(&["omarchy-shell", "plugin"])),
            ("omarchy_plugin_enable", argv(&["sh", "-c", "omarchy"])),
            ("omarchy_theme_set", argv(&["hyprctl", "reload"])),
            ("hyprland_reload", argv(&["omarchy", "reload"])),
            ("hyprland_reload", argv(&["bash"])),
            // Install scripts: absolute, no `..`, inside the home, named
            // install, and without arguments.
            ("run_install_script", argv(&["install"])),
            ("run_install_script", argv(&["./install"])),
            ("run_install_script", argv(&["workspace/install"])),
            ("run_install_script", argv(&["/home/alice/../bob/install"])),
            (
                "run_install_script",
                argv(&["/home/alice/workspace/../../bob/install"]),
            ),
            (
                "run_install_script",
                argv(&["/home/alice/workspace/../install"]),
            ),
            ("run_install_script", argv(&["/home/bob/install"])),
            ("run_install_script", argv(&["/home/alicex/install"])),
            ("run_install_script", argv(&["/usr/local/bin/install"])),
            ("run_install_script", argv(&["/home/alice/workspace/setup"])),
            ("run_install_script", argv(&["/home/alice/install.sh"])),
            (
                "run_install_script",
                argv(&["/home/alice/workspace/install", "--force"]),
            ),
            ("run_install_script", argv(&["omarchy"])),
            // Unknown types, hints and empty command lines.
            ("hint", argv(&["hyprctl", "reload"])),
            ("shell", argv(&["omarchy"])),
            ("", argv(&["omarchy"])),
            ("OMARCHY_THEME_SET", argv(&["omarchy", "theme", "set", "x"])),
            ("hyprland_reload", Vec::new()),
            ("run_install_script", Vec::new()),
        ] {
            assert!(
                !post_action_allowed(kind, &command, Some(home)),
                "{kind} {command:?}"
            );
        }
        // Without a known home no install script runs.
        assert!(!post_action_allowed(
            "run_install_script",
            &argv(&["/home/alice/workspace/install"]),
            None
        ));
        assert!(post_action_allowed(
            "hyprland_reload",
            &argv(&["hyprctl", "reload"]),
            None
        ));
    }
}
