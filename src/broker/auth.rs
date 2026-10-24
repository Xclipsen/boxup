//! Trust anchors of the brokers: the root-owned system profile, pkexec's
//! caller UID, the administrator-provisioned desktop-user rule, the
//! administrator's automation decision and the per-user session request lock.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::Mode;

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

/// Bind `--restore-home` of `boxup-remote`. An SSH forced command has no
/// `PKEXEC_UID`; its administrator fixed the directory in `authorized_keys`.
/// Under pkexec the unprivileged client chose it, so it must be the caller's
/// own passwd home (see [`bind_pkexec_restore_home`]). `passwd_home` looks up
/// a UID's passwd home. Returns the binding and the recorded requester.
pub fn bind_admin_restore_home(
    requested: &Path,
    pkexec_uid: Option<&OsStr>,
    passwd_home: impl FnOnce(u32) -> Result<Option<PathBuf>>,
) -> Result<(HomeBinding, u32)> {
    let Some(value) = pkexec_uid else {
        return Ok((HomeBinding::from_directory(requested)?, 0));
    };
    let uid = parse_pkexec_uid(Some(value)).context("PKEXEC_UID is malformed")?;
    let home = passwd_home(uid)?.context("the calling user does not exist")?;
    Ok((bind_pkexec_restore_home(requested, uid, &home)?, uid))
}

/// The restore home of an administrator broker started through pkexec: the
/// canonical `requested` directory must be the passwd home of the caller
/// `uid`, bound under the session-broker rules. Otherwise copies and kept
/// versions could be published into a home the caller merely named.
pub fn bind_pkexec_restore_home(
    requested: &Path,
    uid: u32,
    passwd_home: &Path,
) -> Result<HomeBinding> {
    let home = bind_session_home(passwd_home, uid)?;
    let requested = HomeBinding::from_directory(requested)?;
    ensure!(
        requested.path == home.path,
        UiRefusal::InvalidRequest("the restore home must be the caller's home directory")
    );
    Ok(home)
}

/// Written by `setup-automation disable` into the profile's state directory
/// and removed by `setup-automation enable`.
pub const AUTOMATION_DISABLED_MARKER: &str = "automation-disabled";

/// A session may turn automation on only while no administrator turned it off.
/// The marker is inspected without following links. The state directory is
/// root-only, so any entry there was placed by root: a marker that is not the
/// expected regular file also refuses (fail closed). Refusals are
/// `admin_required`, so clients can offer the administrator broker.
pub fn ensure_automation_not_disabled(state_dir: &Path) -> Result<()> {
    let marker = state_dir.join(AUTOMATION_DISABLED_MARKER);
    let metadata = match fs::symlink_metadata(&marker) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("failed to inspect the automation marker"),
    };
    let reason = if metadata.is_file() && metadata.uid() == 0 {
        "an administrator disabled automation"
    } else {
        "the automation marker is not a root-owned regular file"
    };
    Err(anyhow::Error::new(UiRefusal::AdminRequired).context(reason))
}

/// Runtime directory of the per-user session request locks.
pub const SESSION_LOCK_DIR: &str = "/run/boxup-session";

/// Held by `boxup-session` for a whole request, so one desktop user runs at
/// most one passwordless request at a time and overlapping restores or
/// previews cannot keep the shared repository lock held back to back.
#[derive(Debug)]
pub struct SessionRequestLock {
    _file: File,
}

impl SessionRequestLock {
    /// Lock `DIRECTORY/UID.lock` without waiting. The directory is created
    /// with mode 0700 and must be a real directory owned by `trusted_owner`
    /// (root in production) without group or other access; the lock file is
    /// opened relative to it without following links. While another request
    /// of `uid` holds the lock, this fails with the `busy` error.
    pub fn acquire(directory: &Path, uid: u32, trusted_owner: u32) -> Result<Self> {
        match fs::DirBuilder::new().mode(0o700).create(directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).context("failed to create the session lock directory");
            }
        }
        let parent = File::from(
            open(
                directory,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .context("failed to open the session lock directory")?,
        );
        let metadata = parent.metadata()?;
        ensure!(
            metadata.is_dir() && metadata.uid() == trusted_owner && metadata.mode() & 0o077 == 0,
            "session lock directory is not private"
        );
        let file = File::from(
            openat(
                &parent,
                format!("{uid}.lock").as_str(),
                OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::from_bits_truncate(0o600),
            )
            .context("failed to open the session lock")?,
        );
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.uid() == trusted_owner && metadata.mode() & 0o077 == 0,
            "session lock is not a private regular file"
        );
        // SAFETY: flock only reads the valid open descriptor.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = io::Error::last_os_error();
            let context = if error.kind() == io::ErrorKind::WouldBlock {
                "another Boxup operation of this desktop user is still running"
            } else {
                "failed to lock the session request"
            };
            return Err(error).context(context);
        }
        Ok(Self { _file: file })
    }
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
