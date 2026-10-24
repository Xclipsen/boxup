//! Trust anchors of the brokers: the root-owned system profile, pkexec's
//! caller UID and the administrator-provisioned desktop-user rule.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use crate::config::validate_id;
use crate::restore::HomeBinding;
use crate::ui::UiRefusal;

/// Directory holding the rules written by `setup-backup-sudo`.
pub const SUDOERS_DIR: &str = "/etc/sudoers.d";

/// Accept only a canonical, root-owned, non-writable `/etc/boxup/*.toml`.
pub fn validate_profile_path(path: &Path) -> Result<PathBuf> {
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

/// Parse pkexec's `PKEXEC_UID`; absent or malformed values yield `None`.
pub fn parse_pkexec_uid(value: Option<&OsStr>) -> Option<u32> {
    let text = value?.to_str()?;
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Bind the caller's passwd home. It must be a real directory owned by the
/// caller, so kept versions and copies can never land in another account.
pub fn bind_session_home(directory: &Path, uid: u32) -> Result<HomeBinding> {
    let home = HomeBinding::from_directory(directory)?;
    ensure!(
        home.uid == uid,
        "the caller's home directory belongs to another user"
    );
    Ok(home)
}

/// `setup-backup-sudo` names its rule `boxup-backup-PROFILE-UID`.
pub fn desktop_user_rule(sudoers_dir: &Path, profile: &str, uid: u32) -> Result<PathBuf> {
    validate_id("profile", profile)?;
    Ok(sudoers_dir.join(format!("boxup-backup-{profile}-{uid}")))
}

/// Prove that an administrator bound `uid` to `profile` as its desktop user:
/// the rule written by `setup-backup-sudo` must be a regular file owned by
/// `trusted_owner` (root in production) that nobody else can modify, inside a
/// directory with the same properties. Every failure is an
/// [`UiRefusal::AdminRequired`] refusal, so clients can fall back to the
/// administrator broker.
pub fn authorize_desktop_user(
    sudoers_dir: &Path,
    profile: &str,
    uid: u32,
    trusted_owner: u32,
) -> Result<()> {
    check_desktop_user_rule(sudoers_dir, profile, uid, trusted_owner).map_err(|error| {
        anyhow::Error::new(UiRefusal::AdminRequired).context(format!(
            "caller is not the desktop user of {profile}: {error:#}"
        ))
    })
}

fn check_desktop_user_rule(
    sudoers_dir: &Path,
    profile: &str,
    uid: u32,
    trusted_owner: u32,
) -> Result<()> {
    let directory = fs::symlink_metadata(sudoers_dir).context("sudoers directory is missing")?;
    ensure!(
        directory.is_dir()
            && !directory.file_type().is_symlink()
            && directory.uid() == trusted_owner
            && directory.mode() & 0o022 == 0,
        "sudoers directory is not a protected directory"
    );
    let rule = desktop_user_rule(sudoers_dir, profile, uid)?;
    let metadata = match fs::symlink_metadata(&rule) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            anyhow::bail!("no desktop-user rule exists")
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "desktop-user rule is not a regular file"
    );
    ensure!(
        metadata.uid() == trusted_owner && metadata.mode() & 0o022 == 0,
        "desktop-user rule has unsafe ownership or permissions"
    );
    Ok(())
}
