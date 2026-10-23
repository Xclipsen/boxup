//! Emergency root merge. Not transactional; see docs/RESTORE.md.

use std::fs::{self, File};
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use nix::errno::Errno;
use nix::fcntl::{OFlag, openat, renameat};
use nix::sys::stat::{Mode, fchmod, futimens};
use nix::sys::time::TimeSpec;
use nix::unistd::{Gid, Uid, fchown};
use tempfile::Builder;

use super::fsops::{create_directory_all_no_follow, open_directory_no_follow};
use super::verify::verify_extracted_manifest;
use super::{
    RestorePlan, ensure_not_denied, ensure_staging_capacity, normalize_paths, revalidate_snapshot,
    validate_live_selection,
};
use crate::backend::Backend;
use crate::config::Config;
use crate::jobs::{LocalLock, LockMode};

pub async fn restore_overwrite_root<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    snapshot: &str,
    inputs: &[String],
) -> Result<RestorePlan> {
    ensure!(
        nix::unistd::Uid::effective().is_root(),
        "overwrite restore requires root"
    );
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "overwrite restore requires a TTY"
    );
    let paths = normalize_paths(config, inputs)?;
    // Archived inventory may be selected for external copies, never merged into live state.
    for path in &paths {
        ensure_not_denied(config, path, false)?;
    }
    create_directory_all_no_follow(&config.backup.state_dir, Mode::from_bits_truncate(0o700))?;
    let _lock = LocalLock::acquire(&config.backup.state_dir, LockMode::Shared)?;
    let plan = validate_live_selection(backend, config, snapshot, &paths).await?;
    println!(
        "Dry run: {} paths, {} bytes from {} would be merged into /.",
        plan.files, plan.bytes, plan.snapshot
    );
    print!("Type 'RESTORE {} TO /' to continue: ", snapshot);
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    ensure!(
        answer.trim_end() == format!("RESTORE {snapshot} TO /"),
        "confirmation did not match"
    );

    create_directory_all_no_follow(&config.restore.staging_dir, Mode::from_bits_truncate(0o700))?;
    ensure!(
        open_directory_no_follow(&config.restore.staging_dir)?
            .metadata()?
            .dev()
            == File::open("/")?.metadata()?.dev(),
        "overwrite staging must be on the root filesystem"
    );
    ensure_staging_capacity(&config.restore.staging_dir, plan.bytes)?;
    let staging = Builder::new()
        .prefix("overwrite-")
        .tempdir_in(&config.restore.staging_dir)?;
    revalidate_snapshot(backend, &plan).await?;
    backend
        .extract(&plan.snapshot, &paths, staging.path())
        .await?;
    verify_extracted_manifest(staging.path(), &plan, config)?;
    revalidate_snapshot(backend, &plan).await?;
    merge_without_following(staging.path(), Path::new("/"))?;
    Ok(plan)
}

pub(super) fn merge_without_following(source: &Path, destination: &Path) -> Result<()> {
    let destination = File::open(destination)?;
    merge_into_directory(source, &destination)
}

fn merge_into_directory(source: &Path, destination: &File) -> Result<()> {
    let source_directory = File::open(source)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let metadata = fs::symlink_metadata(&source_path)?;
        if metadata.is_dir() {
            match renameat(
                &source_directory,
                entry.file_name().as_os_str(),
                destination,
                entry.file_name().as_os_str(),
            ) {
                Ok(()) => continue,
                Err(Errno::ENOTEMPTY | Errno::EEXIST) => {
                    let child = openat(
                        destination,
                        entry.file_name().as_os_str(),
                        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                        Mode::empty(),
                    )
                    .context("refusing to traverse a destination symlink or non-directory")?;
                    let child = File::from(child);
                    merge_into_directory(&source_path, &child)?;
                    fchown(
                        &child,
                        Some(Uid::from_raw(metadata.uid())),
                        Some(Gid::from_raw(metadata.gid())),
                    )?;
                    fchmod(&child, Mode::from_bits_truncate(metadata.mode()))?;
                    futimens(
                        &child,
                        &TimeSpec::new(metadata.atime(), metadata.atime_nsec()),
                        &TimeSpec::new(metadata.mtime(), metadata.mtime_nsec()),
                    )?;
                    fs::remove_dir(&source_path)?;
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            renameat(
                &source_directory,
                entry.file_name().as_os_str(),
                destination,
                entry.file_name().as_os_str(),
            )
            .context("failed to publish restore entry without following links")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn overwrite_merge_refuses_symlink_directory_traversal() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        let outside = temp.path().join("outside");
        fs::create_dir(&source).unwrap();
        fs::create_dir(source.join("existing")).unwrap();
        fs::write(source.join("existing/restored"), "new").unwrap();
        fs::create_dir(&destination).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("untouched"), "old").unwrap();
        symlink(&outside, destination.join("existing")).unwrap();

        let result = merge_without_following(&source, &destination);
        assert_eq!(
            fs::read_to_string(outside.join("untouched")).unwrap(),
            "old"
        );
        assert!(!outside.join("restored").exists());
        if result.is_ok() {
            assert_eq!(
                fs::read_to_string(destination.join("existing/restored")).unwrap(),
                "new"
            );
        }
    }
}
