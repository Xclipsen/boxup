use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, ensure};
use boxup::config::validate_id;
use boxup::restore::{
    create_directory_all_no_follow, ensure_no_symlink_components, normalize_paths, restore,
    restore_original_root,
};
use boxup::ui::{
    UI_PROTOCOL_VERSION, UiAction, UiRequest, cached_directory, cached_snapshots, classify_error,
    failure, load_ui_status, public_error_message, success, validate_request,
};
use boxup::{BorgBackend, Config};
use clap::Parser;
use nix::errno::Errno;
use nix::fcntl::{AT_FDCWD, AtFlags, OFlag, openat};
use nix::sys::stat::{Mode, fchmod, mkdirat};
use nix::unistd::{Gid, Uid, fchown, fchownat};
use serde_json::json;
use tokio::process::Command;

const MAX_REQUEST_BYTES: u64 = 64 * 1024;

#[derive(Parser)]
#[command(name = "boxup-remote", version, about = "Restricted Boxup UI broker")]
struct Cli {
    #[arg(long, value_name = "FILE")]
    config: PathBuf,
    #[arg(long, value_name = "DIRECTORY")]
    restore_home: PathBuf,
}

#[tokio::main(worker_threads = 2)]
async fn main() {
    let cli = Cli::parse();
    let mut input = Vec::new();
    let read_result = std::io::stdin()
        .take(MAX_REQUEST_BYTES + 1)
        .read_to_end(&mut input);
    let request = read_result.context("failed to read request").and_then(|_| {
        ensure!(
            input.len() as u64 <= MAX_REQUEST_BYTES,
            "request is too large"
        );
        serde_json::from_slice::<UiRequest>(&input).context("invalid request JSON")
    });
    let response = match request {
        Ok(request) => {
            let request_id = request.request_id.clone();
            let action = action_name(&request.action);
            match handle(cli, request).await {
                Ok(response) => response,
                Err(error) => {
                    let (code, message) = broker_error(&error);
                    log_failure(&request_id, action, code, &error);
                    failure(request_id, code, message)
                }
            }
        }
        Err(error) => failure("invalid".into(), "invalid_request", format!("{error:#}")),
    };
    match serde_json::to_string(&response) {
        Ok(output) => println!("{output}"),
        Err(error) => {
            eprintln!("failed to serialize response: {error}");
            std::process::exit(1);
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum RestoreStep {
    #[error("destination preparation")]
    Destination,
    #[error("backend preflight")]
    Backend,
    #[error("live restore")]
    Restore,
    #[error("restored copy permissions")]
    Access,
    #[error("rollback copy")]
    Rollback,
}

fn action_name(action: &UiAction) -> &'static str {
    match action {
        UiAction::Hello => "hello",
        UiAction::Status => "status",
        UiAction::Snapshots => "snapshots",
        UiAction::Browse { .. } => "browse",
        UiAction::BackupStart => "backup_start",
        UiAction::IndexRefreshStart => "index_refresh_start",
        UiAction::AutomationSet { .. } => "automation_set",
        UiAction::RestoreCopy { .. } => "restore_copy",
        UiAction::RestoreReplace { .. } => "restore_replace",
    }
}

fn broker_error(error: &anyhow::Error) -> (&'static str, &'static str) {
    let code = classify_error(error);
    if code != "operation_failed" {
        return (code, public_error_message(error));
    }
    match error.downcast_ref::<RestoreStep>() {
        Some(RestoreStep::Destination) => (
            "restore_destination",
            "The restore directory could not be prepared. Check its permissions and staging filesystem.",
        ),
        Some(RestoreStep::Backend) => (
            "restore_backend",
            "Borg could not start. Check the installed Borg version and repository credentials on the host.",
        ),
        Some(RestoreStep::Restore) => (
            "restore_failed",
            "Live validation or extraction failed. Check the selected snapshot, restore limits and host journal.",
        ),
        Some(RestoreStep::Access) => (
            "restore_permissions",
            "The restore was published, but its user permissions could not be set. Check the host journal before retrying.",
        ),
        Some(RestoreStep::Rollback) => (
            "restore_rollback",
            "The rollback copy could not be saved. The original file was not replaced.",
        ),
        None => (code, public_error_message(error)),
    }
}

fn failure_diagnostic(request_id: &str, action: &str, code: &str, error: &anyhow::Error) -> String {
    let request_id = if validate_id("request", request_id).is_ok() {
        request_id
    } else {
        "invalid"
    };
    let stage = error
        .downcast_ref::<RestoreStep>()
        .map(ToString::to_string)
        .unwrap_or_else(|| "request validation or dispatch".into());
    let errno = error.chain().find_map(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error)
            .or_else(|| cause.downcast_ref::<Errno>().map(|errno| *errno as i32))
    });
    // Never serialize raw errors: Borg output and configuration errors may contain secrets.
    format!(
        "Boxup UI request failed: request={request_id} action={action} code={code} stage={stage} errno={errno:?}"
    )
}

fn log_failure(request_id: &str, action: &str, code: &str, error: &anyhow::Error) {
    let message = failure_diagnostic(request_id, action, code, error);
    eprintln!("{message}");
    if let Ok(socket) = std::os::unix::net::UnixDatagram::unbound() {
        let _ = socket.set_nonblocking(true);
        let _ = socket.send_to(
            format!("PRIORITY=3\nSYSLOG_IDENTIFIER=boxup-remote\nMESSAGE={message}").as_bytes(),
            "/run/systemd/journal/socket",
        );
    }
}

async fn handle(cli: Cli, request: UiRequest) -> Result<boxup::ui::UiEnvelope> {
    ensure!(
        nix::unistd::Uid::effective().is_root(),
        "boxup-remote must run as root"
    );
    validate_request(&request)?;
    let config_path = validate_config_path(&cli.config)?;
    let config = Config::load(&config_path)?;
    config.validate_system_profile(&config_path)?;
    let restore_home = validate_restore_home(&cli.restore_home)?;
    let request_id = request.request_id;
    let data = match request.action {
        UiAction::Hello => json!({
            "boxup_version": env!("CARGO_PKG_VERSION"),
            "protocol": UI_PROTOCOL_VERSION,
            "host": config.host.id,
            "restore_home": restore_home,
            "capabilities": [
                "status", "snapshots_cached", "browse_cached", "backup_start",
                "index_refresh_start", "automation_set", "restore_copy", "restore_replace"
            ]
        }),
        UiAction::Status => serde_json::to_value(load_ui_status(
            config.host.id.clone(),
            &config.index.path,
            &config.backup.state_dir,
            config.schedule.due_hours,
            &config.repository.location,
            unit_enabled(&format!("boxup-backup-desktop@{}.timer", config.host.id))
                || unit_enabled(&format!("boxup-backup-server@{}.timer", config.host.id)),
            unit_enabled(&format!("boxup-index@{}.timer", config.host.id)),
        )?)?,
        UiAction::Snapshots => serde_json::to_value(cached_snapshots(
            &config.index.path,
            &config.repository.location,
        )?)?,
        UiAction::Browse {
            snapshot,
            parent,
            offset,
            limit,
        } => serde_json::to_value(cached_directory(
            &config.index.path,
            &config.repository.location,
            &snapshot,
            &parent,
            offset,
            limit,
        )?)?,
        UiAction::BackupStart => {
            start_unit(&format!("boxup-backup-now@{}.service", config.host.id)).await?;
            json!({"accepted": true})
        }
        UiAction::IndexRefreshStart => {
            start_unit(&format!("boxup-index@{}.service", config.host.id)).await?;
            json!({"accepted": true})
        }
        UiAction::AutomationSet { enabled } => {
            set_automation(&config.host.id, enabled).await?;
            json!({"enabled": enabled})
        }
        UiAction::RestoreCopy { snapshot, path } => {
            let target = restore_target(&restore_home, &config.host.id, "restore", &request_id)?;
            let mut restore_config = config.clone();
            prepare_user_restore_parent(&restore_home, &target, &mut restore_config)
                .context(RestoreStep::Destination)?;
            let backend = BorgBackend::new(&restore_config);
            backend_preflight(&backend)
                .await
                .context(RestoreStep::Backend)?;
            let plan = restore(&backend, &restore_config, &snapshot, &[path], &target)
                .await
                .context(RestoreStep::Restore)?;
            normalize_user_copy(&target, &restore_home).context(RestoreStep::Access)?;
            json!({
                "destination": target,
                "files": plan.files,
                "bytes": plan.bytes,
                "snapshot_id": plan.snapshot_id,
            })
        }
        UiAction::RestoreReplace {
            snapshot,
            path,
            confirmation,
        } => {
            ensure!(
                confirmation.eq_ignore_ascii_case("replace"),
                "replacement was not confirmed"
            );
            let normalized = normalize_paths(&config, &[path])?;
            ensure!(normalized.len() == 1, "exactly one path must be selected");
            let target = Path::new("/").join(&normalized[0]);
            let metadata = fs::symlink_metadata(&target).with_context(|| {
                format!("replacement target does not exist: {}", target.display())
            })?;
            ensure!(
                metadata.is_file() && !metadata.file_type().is_symlink(),
                "replacement target must be a regular file"
            );
            let rollback =
                retain_rollback_copy(&restore_home, &config.host.id, &normalized[0], &request_id)
                    .context(RestoreStep::Rollback)?;
            let backend = BorgBackend::new(&config);
            backend_preflight(&backend)
                .await
                .context(RestoreStep::Backend)?;
            let plan = restore_original_root(&backend, &config, &snapshot, &normalized, |_| {})
                .await
                .context(RestoreStep::Restore)?;
            normalize_home_replacement(&target, &restore_home).context(RestoreStep::Access)?;
            json!({
                "replaced": target,
                "rollback": rollback,
                "files": plan.files,
                "bytes": plan.bytes,
                "snapshot_id": plan.snapshot_id,
            })
        }
    };
    success(request_id, data)
}

async fn backend_preflight(backend: &BorgBackend) -> Result<()> {
    use boxup::backend::Backend;
    backend.preflight().await
}

fn validate_config_path(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.parent() == Some(Path::new("/etc/boxup")),
        "profile must be under /etc/boxup"
    );
    let canonical = fs::canonicalize(path)?;
    ensure!(canonical == path, "profile path must be canonical");
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "profile must be a regular file"
    );
    ensure!(
        metadata.uid() == 0 && metadata.mode() & 0o022 == 0,
        "profile must be root-owned and non-writable"
    );
    Ok(canonical)
}

fn validate_restore_home(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_absolute() && path != Path::new("/"),
        "restore home must be an absolute non-root directory"
    );
    let canonical = fs::canonicalize(path)?;
    ensure!(canonical == path, "restore home must be canonical");
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "restore home must be a real directory"
    );
    ensure!(
        metadata.mode() & 0o022 == 0,
        "restore home must not be group or other writable"
    );
    Ok(canonical)
}

fn restore_target(home: &Path, host: &str, kind: &str, request_id: &str) -> Result<PathBuf> {
    validate_id("host", host)?;
    let leaf = format!(
        "{}-{}-{}",
        kind,
        boxup::domain::utc_now().format("%Y%m%dT%H%M%SZ"),
        request_id
    );
    validate_id("restore target", &leaf)?;
    Ok(home.join("Restored/Boxup").join(host).join(leaf))
}

fn prepare_user_restore_parent(home: &Path, target: &Path, config: &mut Config) -> Result<()> {
    ensure!(
        target.starts_with(home) && target != home,
        "restore target must remain below the configured home"
    );
    let parent = target.parent().context("restore target has no parent")?;
    ensure!(
        parent == home.join("Restored/Boxup").join(&config.host.id),
        "unexpected restore parent"
    );
    prepare_user_restore_root(home, &config.host.id)?;
    let target_device = fs::metadata(parent)?.dev();
    create_directory_all_no_follow(&config.restore.staging_dir, Mode::from_bits_truncate(0o700))?;
    if fs::metadata(&config.restore.staging_dir)?.dev() != target_device {
        let mut root = parent.to_path_buf();
        while let Some(next) = root.parent() {
            if fs::metadata(next)?.dev() != target_device {
                break;
            }
            root = next.to_path_buf();
        }
        let metadata = fs::symlink_metadata(&root)?;
        ensure!(
            metadata.uid() == 0 && metadata.mode() & 0o022 == 0,
            "target filesystem root is unsafe"
        );
        config.restore.staging_dir = root.join(".boxup-restore").join(&config.host.id);
        create_directory_all_no_follow(
            &config.restore.staging_dir,
            Mode::from_bits_truncate(0o700),
        )?;
        fs::set_permissions(
            &config.restore.staging_dir,
            fs::Permissions::from_mode(0o700),
        )?;
    }
    Ok(())
}

// Change only the three container directories, never earlier restored trees.
// Every component is opened relative to its held parent without following links.
fn prepare_user_restore_root(home: &Path, host: &str) -> Result<()> {
    validate_id("host", host)?;
    let mut directory = boxup::restore::open_directory_no_follow(home)?;
    let owner = directory.metadata()?;
    for component in ["Restored", "Boxup", host] {
        match mkdirat(&directory, component, Mode::from_bits_truncate(0o700)) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(error) => return Err(error.into()),
        }
        let child = fs::File::from(openat(
            &directory,
            component,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?);
        let metadata = child.metadata()?;
        ensure!(
            (metadata.uid() == 0 || metadata.uid() == owner.uid()) && metadata.mode() & 0o022 == 0,
            "unsafe restore container directory"
        );
        fchown(
            &child,
            Some(Uid::from_raw(owner.uid())),
            Some(Gid::from_raw(owner.gid())),
        )?;
        fchmod(&child, Mode::from_bits_truncate(0o700))?;
        directory = child;
    }
    Ok(())
}

fn normalize_home_replacement(target: &Path, home: &Path) -> Result<()> {
    if target.starts_with(home) && target != home {
        normalize_user_copy(target, home)?;
    }
    Ok(())
}

fn normalize_user_copy(path: &Path, home: &Path) -> Result<()> {
    let metadata = fs::metadata(home)?;
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        return normalize_owner(path, metadata.uid(), metadata.gid(), false);
    }
    let status = std::process::Command::new("/usr/bin/setfacl")
        .args(["-P", "-Rb", "--"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("failed to clear restored ACLs")?;
    ensure!(status.success(), "failed to clear restored ACLs");
    normalize_owner(path, metadata.uid(), metadata.gid(), true)
}

fn normalize_owner(path: &Path, uid: u32, gid: u32, recursive: bool) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    fchownat(
        AT_FDCWD,
        path,
        Some(Uid::from_raw(uid)),
        Some(Gid::from_raw(gid)),
        AtFlags::AT_SYMLINK_NOFOLLOW,
    )?;
    if metadata.is_dir() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        if recursive {
            for entry in fs::read_dir(path)? {
                normalize_owner(&entry?.path(), uid, gid, true)?;
            }
        }
    } else if metadata.is_file() {
        let executable = metadata.mode() & 0o111;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600 | executable))?;
    }
    Ok(())
}

fn retain_rollback_copy(
    home: &Path,
    host: &str,
    archive_path: &str,
    request_id: &str,
) -> Result<PathBuf> {
    prepare_user_restore_root(home, host)?;
    let root = restore_target(home, host, "before-replace", request_id)?;
    let destination = root.join(archive_path);
    let parent = destination
        .parent()
        .context("rollback destination has no parent")?;
    create_directory_all_no_follow(parent, Mode::from_bits_truncate(0o700))?;
    ensure_no_symlink_components(parent)?;
    let source = Path::new("/").join(archive_path);
    let _input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&source)?;
    ensure!(
        !destination.exists(),
        "rollback destination unexpectedly exists"
    );
    let status = std::process::Command::new("/usr/bin/rsync")
        .args(["-aHAXS", "--"])
        .arg(&source)
        .arg(&destination)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("failed to retain rollback copy")?;
    ensure!(status.success(), "failed to retain rollback copy");
    let home_metadata = fs::metadata(home)?;
    normalize_directory_owners(&root, home_metadata.uid(), home_metadata.gid())?;
    Ok(destination)
}

fn normalize_directory_owners(path: &Path, uid: u32, gid: u32) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Ok(());
    }
    fchownat(
        AT_FDCWD,
        path,
        Some(Uid::from_raw(uid)),
        Some(Gid::from_raw(gid)),
        AtFlags::AT_SYMLINK_NOFOLLOW,
    )?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    for entry in fs::read_dir(path)? {
        normalize_directory_owners(&entry?.path(), uid, gid)?;
    }
    Ok(())
}

async fn start_unit(unit: &str) -> Result<()> {
    let status = Command::new("/usr/bin/systemctl")
        .args(["start", "--no-block", unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .status()
        .await?;
    ensure!(status.success(), "systemd rejected the requested operation");
    Ok(())
}

async fn set_automation(host: &str, enabled: bool) -> Result<()> {
    validate_id("host", host)?;
    let status = Command::new("/usr/lib/boxup/setup-automation")
        .args([host, if enabled { "enable" } else { "disable" }])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .status()
        .await?;
    ensure!(
        status.success(),
        "automation helper rejected the requested state"
    );
    Ok(())
}

fn unit_enabled(unit: &str) -> bool {
    std::process::Command::new("/usr/bin/systemctl")
        .args(["is-enabled", "--quiet", unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn restore_targets_stay_below_the_bound_home() {
        let target = restore_target(Path::new("/root"), "vps", "restore", "request-1")
            .expect("valid restore target");
        assert!(target.starts_with("/root/Restored/Boxup/vps"));
        assert!(restore_target(Path::new("/root"), "../vps", "restore", "request-1").is_err());
        assert!(restore_target(Path::new("/root"), "vps", "restore", "../request").is_err());
    }

    #[test]
    fn restore_home_must_be_a_canonical_real_directory() {
        let directory = tempfile::tempdir().expect("temporary restore home");
        assert_eq!(
            validate_restore_home(directory.path()).expect("canonical directory"),
            directory.path()
        );
        let link = directory.path().with_extension("link");
        symlink(directory.path(), &link).expect("temporary symlink");
        assert!(validate_restore_home(&link).is_err());
        fs::remove_file(link).expect("remove temporary symlink");
    }

    #[test]
    fn restore_containers_are_accessible_without_rewriting_previous_results() {
        let home = tempfile::tempdir().unwrap();
        let existing = home.path().join("Restored/Boxup/test/previous");
        fs::create_dir_all(&existing).unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o750)).unwrap();
        let previous = existing.join("file");
        fs::write(&previous, "previous result").unwrap();
        fs::set_permissions(&previous, fs::Permissions::from_mode(0o640)).unwrap();
        prepare_user_restore_root(home.path(), "test").unwrap();
        for relative in ["Restored", "Restored/Boxup", "Restored/Boxup/test"] {
            let metadata = fs::metadata(home.path().join(relative)).unwrap();
            assert_eq!(metadata.uid(), fs::metadata(home.path()).unwrap().uid());
            assert_eq!(metadata.mode() & 0o777, 0o700);
        }
        assert_eq!(fs::metadata(existing).unwrap().mode() & 0o777, 0o750);
        assert_eq!(fs::metadata(previous).unwrap().mode() & 0o777, 0o640);
    }

    #[test]
    fn restore_containers_reject_symlinks_and_writable_directories() {
        for depth in 0..3 {
            let home = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let parts = ["Restored", "Boxup", "test"];
            let mut parent = home.path().to_path_buf();
            for part in &parts[..depth] {
                parent.push(part);
                fs::create_dir(&parent).unwrap();
            }
            symlink(outside.path(), parent.join(parts[depth])).unwrap();
            assert!(prepare_user_restore_root(home.path(), "test").is_err());
            assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        }
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("Restored");
        fs::create_dir(&path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(prepare_user_restore_root(home.path(), "test").is_err());
        assert!(prepare_user_restore_root(home.path(), "../escape").is_err());
    }

    #[test]
    fn user_copies_and_home_replacements_are_readable_without_following_links() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let protected = outside.path().join("untouched");
        fs::write(&protected, "outside").unwrap();
        fs::set_permissions(&protected, fs::Permissions::from_mode(0o400)).unwrap();
        let copy = home.path().join("copy");
        fs::create_dir(&copy).unwrap();
        let file = copy.join("read-only");
        fs::write(&file, "restored").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o400)).unwrap();
        let link = copy.join("link");
        symlink(&protected, &link).unwrap();
        normalize_user_copy(&copy, home.path()).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(&file).unwrap().uid(),
            fs::metadata(home.path()).unwrap().uid()
        );
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
        normalize_home_replacement(&file, home.path()).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "restored");
        normalize_home_replacement(&link, home.path()).unwrap();
        normalize_home_replacement(&protected, home.path()).unwrap();
        assert_eq!(fs::metadata(&protected).unwrap().mode() & 0o777, 0o400);
        assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
    }

    #[test]
    fn restore_failures_report_stage_and_errno_without_internal_data() {
        let error = anyhow::Error::new(std::io::Error::from_raw_os_error(libc::EACCES))
            .context("internal diagnostic path")
            .context(RestoreStep::Destination);
        assert_eq!(broker_error(&error).0, "restore_destination");
        let log = failure_diagnostic("request-1", "restore_copy", broker_error(&error).0, &error);
        assert!(log.contains("stage=destination preparation errno=Some(13)"));
        assert!(!log.contains("internal diagnostic path"));
        let log = failure_diagnostic(
            "bad\ninjected",
            "restore_copy",
            "restore_destination",
            &error,
        );
        assert!(!log.contains('\n'));
        let busy = anyhow::anyhow!("another Boxup operation holds an internal path")
            .context(RestoreStep::Restore);
        assert_eq!(broker_error(&busy).0, "busy");
    }

    #[test]
    fn public_errors_do_not_expose_internal_details() {
        let internal = anyhow::anyhow!("repository secret at /etc/boxup/private");
        assert_eq!(
            public_error_message(&internal),
            "The Boxup operation failed. Inspect the host logs for details."
        );
    }
}
