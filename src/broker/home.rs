//! Restore results published into a bound home directory.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, ensure};
use nix::fcntl::{AT_FDCWD, AtFlags};
use nix::unistd::{Gid, Uid, fchownat};

use crate::config::validate_id;
use crate::restore::{HomeBinding, private_directory_chain};

/// `HOME/Restored/Boxup/HOST/KIND-TIMESTAMP-REQUEST`; every generated
/// component is validated so a request cannot leave the container.
pub fn restore_target(home: &Path, host: &str, kind: &str, request_id: &str) -> Result<PathBuf> {
    validate_id("host", host)?;
    let leaf = format!(
        "{}-{}-{}",
        kind,
        crate::domain::utc_now().format("%Y%m%dT%H%M%SZ"),
        request_id
    );
    validate_id("restore target", &leaf)?;
    Ok(home.join("Restored/Boxup").join(host).join(leaf))
}

/// Create or adopt the three container directories `Restored/Boxup/HOST` for
/// the home owner with mode 0700. Earlier restore results are never changed.
pub fn prepare_restore_containers(home: &HomeBinding, host: &str) -> Result<PathBuf> {
    validate_id("host", host)?;
    private_directory_chain(
        &home.path,
        &["Restored", "Boxup", host],
        (home.uid, home.gid),
    )
}

/// Hand a restored copy to the home owner: clear inherited ACLs, set the owner,
/// keep useful executable bits and guarantee owner access. Changing the owner
/// also clears setuid/setgid bits and file capabilities. The broker applies
/// this to the still-private staged tree, before publication, so the owner can
/// not swap entries while root walks it.
pub fn normalize_user_copy(path: &Path, home: &HomeBinding) -> Result<()> {
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        return normalize_owner(path, home.uid, home.gid, false);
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
    normalize_owner(path, home.uid, home.gid, true)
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
