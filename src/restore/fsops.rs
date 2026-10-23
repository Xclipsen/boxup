use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use nix::errno::Errno;
use nix::fcntl::{OFlag, RenameFlags, openat, renameat2};
use nix::sys::stat::{Mode, fchmod, mkdirat};
use nix::unistd::{Gid, Uid, fchown};

use crate::config::{Config, validate_absolute, validate_id};

pub fn ensure_no_symlink_components(path: &Path) -> Result<()> {
    validate_absolute(path)?;
    let mut current = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(value) => {
                current.push(value);
                let metadata = fs::symlink_metadata(&current)?;
                ensure!(
                    !metadata.file_type().is_symlink(),
                    "path traverses symlink: {}",
                    current.display()
                );
            }
            _ => bail!("path contains unsupported components: {}", path.display()),
        }
    }
    Ok(())
}

pub fn create_directory_all_no_follow(path: &Path, mode: Mode) -> Result<()> {
    validate_absolute(path)?;
    let mut directory = File::open("/")?;
    for component in path.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let child = match openat(&directory, name, flags, Mode::empty()) {
            Ok(child) => child,
            Err(Errno::ENOENT) => {
                match mkdirat(&directory, name, mode) {
                    Ok(()) | Err(Errno::EEXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                openat(&directory, name, flags, Mode::empty()).with_context(|| {
                    format!(
                        "refusing to follow directory component in {}",
                        path.display()
                    )
                })?
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "refusing to follow directory component in {}",
                        path.display()
                    )
                });
            }
        };
        directory = File::from(child);
    }
    Ok(())
}

pub fn open_directory_no_follow(path: &Path) -> Result<File> {
    validate_absolute(path)?;
    let mut directory = File::open("/")?;
    for component in path.components() {
        if let Component::Normal(name) = component {
            let child = openat(
                &directory,
                name,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .with_context(|| {
                format!(
                    "refusing to follow directory component in {}",
                    path.display()
                )
            })?;
            directory = File::from(child);
        }
    }
    Ok(directory)
}

/// Select restore staging on the filesystem that holds every `parents` entry.
/// The configured staging directory is used when it shares that filesystem;
/// otherwise a root-owned `.boxup-restore/HOST` directory is created at the
/// filesystem root so publication remains a single rename.
pub fn staging_root_for(
    config: &Config,
    parents: &[PathBuf],
    targets: &[&Path],
) -> Result<PathBuf> {
    create_directory_all_no_follow(&config.restore.staging_dir, Mode::from_bits_truncate(0o700))
        .with_context(|| {
            format!(
                "failed to create restore staging {}",
                config.restore.staging_dir.display()
            )
        })?;
    let configured_device = open_directory_no_follow(&config.restore.staging_dir)?
        .metadata()?
        .dev();
    let mut target_device = None;
    for parent in parents {
        ensure_no_symlink_components(parent)?;
        let device = open_directory_no_follow(parent)?.metadata()?.dev();
        ensure!(
            target_device.is_none_or(|expected| expected == device),
            "one restore cannot span multiple filesystems"
        );
        target_device = Some(device);
    }
    let target_device = target_device.context("restore has no target filesystem")?;
    if target_device == configured_device {
        return Ok(config.restore.staging_dir.clone());
    }
    let filesystem_root = filesystem_root(&parents[0], target_device)?;
    let root_metadata = fs::symlink_metadata(&filesystem_root)?;
    ensure!(
        root_metadata.is_dir()
            && !root_metadata.file_type().is_symlink()
            && root_metadata.uid() == 0
            && root_metadata.mode() & 0o022 == 0,
        "target filesystem root is not a root-owned non-writable directory: {}",
        filesystem_root.display()
    );
    validate_id("host", &config.host.id)?;
    let fallback = filesystem_root.join(".boxup-restore").join(&config.host.id);
    for target in targets {
        ensure!(
            *target != fallback && !target.starts_with(&fallback) && !fallback.starts_with(target),
            "restore target overlaps fallback staging: {}",
            target.display()
        );
    }
    create_directory_all_no_follow(&fallback, Mode::from_bits_truncate(0o700))?;
    let directory = open_directory_no_follow(&fallback)?;
    fchmod(&directory, Mode::from_bits_truncate(0o700))?;
    let metadata = directory.metadata()?;
    ensure!(
        metadata.is_dir() && metadata.uid() == 0 && metadata.mode() & 0o077 == 0,
        "fallback restore staging is not root-owned mode 0700: {}",
        fallback.display()
    );
    Ok(fallback)
}

/// Highest ancestor of `path` that still belongs to `device`.
pub fn filesystem_root(path: &Path, device: u64) -> Result<PathBuf> {
    let mut root = path.to_path_buf();
    while let Some(parent) = root.parent() {
        if open_directory_no_follow(parent)?.metadata()?.dev() != device {
            break;
        }
        root = parent.to_path_buf();
    }
    Ok(root)
}

pub fn device_of_directory(path: &Path) -> Result<u64> {
    Ok(open_directory_no_follow(path)?.metadata()?.dev())
}

/// Create (or adopt) private directories below `base`, owned by `owner`.
/// Every component is opened relative to its held parent without following
/// links, and only directories owned by root or `owner` are accepted.
pub fn private_directory_chain(
    base: &Path,
    components: &[&str],
    owner: (u32, u32),
) -> Result<PathBuf> {
    let mut directory = open_directory_no_follow(base)?;
    let mut path = base.to_path_buf();
    for component in components {
        ensure!(
            !component.is_empty()
                && !component.contains('/')
                && *component != "."
                && *component != "..",
            "invalid private directory component"
        );
        match mkdirat(&directory, *component, Mode::from_bits_truncate(0o700)) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(error) => return Err(error.into()),
        }
        let child = File::from(
            openat(
                &directory,
                *component,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .with_context(|| format!("refusing unsafe directory below {}", base.display()))?,
        );
        let metadata = child.metadata()?;
        ensure!(
            (metadata.uid() == 0 || metadata.uid() == owner.0) && metadata.mode() & 0o022 == 0,
            "unsafe private directory below {}",
            base.display()
        );
        if metadata.uid() != owner.0 || metadata.gid() != owner.1 {
            fchown(
                &child,
                Some(Uid::from_raw(owner.0)),
                Some(Gid::from_raw(owner.1)),
            )?;
        }
        if metadata.mode() & 0o777 != 0o700 {
            fchmod(&child, Mode::from_bits_truncate(0o700))?;
        }
        path.push(component);
        directory = child;
    }
    Ok(path)
}

fn split_parent(path: &Path) -> Result<(File, &OsStr)> {
    let parent = path.parent().context("path has no parent")?;
    let name = path.file_name().context("path has no file name")?;
    ensure_no_symlink_components(parent)?;
    Ok((open_directory_no_follow(parent)?, name))
}

/// Atomically move `source` to the absent `target` without following either leaf.
pub fn rename_no_replace(source: &Path, target: &Path) -> Result<()> {
    let (source_parent, source_name) = split_parent(source)?;
    let (target_parent, target_name) = split_parent(target)?;
    renameat2(
        &source_parent,
        source_name,
        &target_parent,
        target_name,
        RenameFlags::RENAME_NOREPLACE,
    )
    .with_context(|| format!("atomic publication of {} failed", target.display()))
}

/// Atomically exchange two existing entries without following either leaf.
pub fn rename_exchange(first: &Path, second: &Path) -> Result<()> {
    let (first_parent, first_name) = split_parent(first)?;
    let (second_parent, second_name) = split_parent(second)?;
    renameat2(
        &first_parent,
        first_name,
        &second_parent,
        second_name,
        RenameFlags::RENAME_EXCHANGE,
    )
    .with_context(|| format!("atomic replacement of {} failed", second.display()))
}

pub fn exists_no_follow(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Exchange whatever exists at `target` and `kept`. Either side may be absent.
/// This single primitive implements publication, undo and redo.
pub fn swap_entries(target: &Path, kept: &Path) -> Result<()> {
    match (exists_no_follow(target)?, exists_no_follow(kept)?) {
        (true, true) => rename_exchange(kept, target),
        (true, false) => rename_no_replace(target, kept),
        (false, true) => rename_no_replace(kept, target),
        (false, false) => Ok(()),
    }
}

/// Remove a tree without following symlinks. Absent paths are ignored.
pub fn remove_tree_no_follow(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            ensure_no_symlink_components(path)?;
            fs::remove_dir_all(path).with_context(|| format!("failed to remove {}", path.display()))
        }
        Ok(_) => {
            fs::remove_file(path).with_context(|| format!("failed to remove {}", path.display()))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Total regular-file bytes of a tree, without following symlinks.
pub fn tree_bytes(path: &Path) -> Result<u64> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    if metadata.is_file() {
        return Ok(metadata.len());
    }
    if !metadata.is_dir() {
        return Ok(0);
    }
    let mut total = 0_u64;
    let mut pending = vec![path.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let metadata = fs::symlink_metadata(entry.path())?;
            if metadata.is_dir() {
                pending.push(entry.path());
            } else if metadata.is_file() {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    Ok(total)
}
