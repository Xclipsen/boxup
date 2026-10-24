use std::ffi::{CStr, OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::fd::IntoRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, RenameFlags, openat, readlinkat, renameat2};
use nix::sys::stat::{FileStat, Mode, SFlag, fchmod, fstat, fstatat, mkdirat};
use nix::unistd::{Gid, Uid, UnlinkatFlags, fchown, unlinkat};

use super::ForeignOwner;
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
    let target_device = common_device(parents)?;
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
    Ok(directory_stat(&open_directory_no_follow(path)?)?.st_dev)
}

/// The one filesystem that holds every directory in `parents`.
pub fn common_device(parents: &[PathBuf]) -> Result<u64> {
    let mut target_device = None;
    for parent in parents {
        let device = device_of_directory(parent)?;
        ensure!(
            target_device.is_none_or(|expected| expected == device),
            "one restore cannot span multiple filesystems"
        );
        target_device = Some(device);
    }
    target_device.context("restore has no target filesystem")
}

/// Test seam: owner and device reported per inode, so tests can simulate
/// foreign directories and mount points without privileges.
#[cfg(test)]
type FakeIdentities = std::collections::HashMap<u64, (Option<u32>, Option<u64>)>;

#[cfg(test)]
thread_local! {
    pub(crate) static FAKE_IDENTITY: std::cell::RefCell<FakeIdentities> =
        std::cell::RefCell::new(FakeIdentities::new());
    /// Test seam: replaces `/proc/self/mountinfo`.
    pub(crate) static FAKE_MOUNTINFO: std::cell::RefCell<Option<Vec<u8>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg_attr(not(test), allow(unused_mut))]
fn identity(mut stat: FileStat) -> FileStat {
    #[cfg(test)]
    FAKE_IDENTITY.with(|fake| {
        if let Some((uid, device)) = fake.borrow().get(&stat.st_ino) {
            stat.st_uid = uid.unwrap_or(stat.st_uid);
            stat.st_dev = device.unwrap_or(stat.st_dev);
        }
    });
    stat
}

fn directory_stat(directory: &File) -> Result<FileStat> {
    Ok(identity(fstat(directory)?))
}

fn is_directory(stat: &FileStat) -> bool {
    SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT == SFlag::S_IFDIR
}

fn is_regular_file(stat: &FileStat) -> bool {
    SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT == SFlag::S_IFREG
}

/// `fstatat(AT_SYMLINK_NOFOLLOW)` relative to a held directory; `None` when absent.
fn stat_at(directory: &File, name: &OsStr) -> Result<Option<FileStat>> {
    match fstatat(directory, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(identity(stat))),
        Err(Errno::ENOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn open_directory_at(directory: &File, name: &OsStr) -> nix::Result<File> {
    openat(
        directory,
        name,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
}

/// Names in a held directory, read through a fresh descriptor of it.
fn directory_names(directory: &File) -> Result<Vec<OsString>> {
    let fresh = openat(
        directory,
        ".",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?
    .into_raw_fd();
    // SAFETY: `fresh` is an open directory descriptor; the stream owns it on success.
    let stream = unsafe { libc::fdopendir(fresh) };
    if stream.is_null() {
        let error = Errno::last();
        // SAFETY: fdopendir failed, so the descriptor is still owned here.
        unsafe { libc::close(fresh) };
        return Err(error.into());
    }
    let mut names = Vec::new();
    let result = loop {
        Errno::clear();
        // SAFETY: `stream` is a valid directory stream until closedir below.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            break match Errno::last_raw() {
                0 => Ok(()),
                raw => Err(Errno::from_raw(raw)),
            };
        }
        // SAFETY: readdir returned a valid entry with a NUL-terminated name.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if name != b"." && name != b".." {
            names.push(OsStr::from_bytes(name).to_owned());
        }
    };
    // SAFETY: the stream is closed exactly once.
    unsafe { libc::closedir(stream) };
    result?;
    Ok(names)
}

fn ensure_owned_by(stat: &FileStat, required_owner: Option<u32>, path: &Path) -> Result<()> {
    if required_owner.is_some_and(|uid| stat.st_uid != uid) {
        return Err(ForeignOwner(path.display().to_string()).into());
    }
    Ok(())
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Errno>() == Some(&Errno::ENOENT)
}

/// Create (or adopt) private directories below `base`, owned by `owner`.
/// Every component is opened relative to its held parent without following
/// links. An existing directory must already belong to `owner`; one created
/// here may still belong to the caller and is handed over only while empty.
pub fn private_directory_chain(
    base: &Path,
    components: &[&str],
    owner: (u32, u32),
) -> Result<PathBuf> {
    let mut directory = open_directory_no_follow(base)?;
    let mut path = base.to_path_buf();
    let effective = Uid::effective().as_raw();
    for component in components {
        ensure!(
            !component.is_empty()
                && !component.contains('/')
                && *component != "."
                && *component != "..",
            "invalid private directory component"
        );
        let created = match mkdirat(&directory, *component, Mode::from_bits_truncate(0o700)) {
            Ok(()) => true,
            Err(Errno::EEXIST) => false,
            Err(error) => return Err(error.into()),
        };
        let child = open_directory_at(&directory, OsStr::new(component))
            .with_context(|| format!("refusing unsafe directory below {}", base.display()))?;
        let metadata = directory_stat(&child)?;
        ensure!(
            (metadata.st_uid == owner.0 || (created && metadata.st_uid == effective))
                && metadata.st_mode & 0o022 == 0,
            "unsafe private directory below {}",
            base.display()
        );
        // Only a directory created here can change its owner; one swapped in
        // before it was opened must not hand anything over.
        ensure!(
            metadata.st_uid == owner.0 || directory_names(&child)?.is_empty(),
            "unsafe private directory below {}",
            base.display()
        );
        if metadata.st_uid != owner.0 || metadata.st_gid != owner.1 {
            fchown(
                &child,
                Some(Uid::from_raw(owner.0)),
                Some(Gid::from_raw(owner.1)),
            )?;
        }
        if metadata.st_mode & 0o777 != 0o700 {
            fchmod(&child, Mode::from_bits_truncate(0o700))?;
        }
        path.push(component);
        directory = child;
    }
    Ok(path)
}

/// A directory entry addressed through its parent. The parent is opened
/// without following links at any level and every operation on the entry is
/// relative to that descriptor, so renaming a component cannot redirect it.
pub struct EntryAt<'a> {
    parent: File,
    name: &'a OsStr,
    path: &'a Path,
}

impl<'a> EntryAt<'a> {
    /// With `required_owner`, the parent directory must belong to that uid.
    pub fn open(path: &'a Path, required_owner: Option<u32>) -> Result<Self> {
        validate_absolute(path)?;
        let parent = path.parent().context("path has no parent")?;
        let name = path.file_name().context("path has no file name")?;
        let entry = Self {
            parent: open_directory_no_follow(parent)?,
            name,
            path,
        };
        entry.ensure_parent_owner(required_owner)?;
        Ok(entry)
    }

    /// Like [`Self::open`], but `None` when a parent component is absent.
    pub fn open_if_present(path: &'a Path, required_owner: Option<u32>) -> Result<Option<Self>> {
        match Self::open(path, required_owner) {
            Ok(entry) => Ok(Some(entry)),
            Err(error) if is_not_found(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn ensure_parent_owner(&self, required_owner: Option<u32>) -> Result<()> {
        let parent = self.path.parent().unwrap_or(self.path);
        ensure_owned_by(&directory_stat(&self.parent)?, required_owner, parent)
    }

    pub fn stat(&self) -> Result<Option<FileStat>> {
        stat_at(&self.parent, self.name)
    }

    /// Refuse an existing entry that does not belong to `required_owner`.
    pub fn ensure_owner(&self, stat: Option<&FileStat>, required_owner: Option<u32>) -> Result<()> {
        match stat {
            Some(stat) => ensure_owned_by(stat, required_owner, self.path),
            None => Ok(()),
        }
    }

    pub fn read_link(&self) -> Result<OsString> {
        Ok(readlinkat(&self.parent, self.name)?)
    }
}

/// Rename between two held parents without following either leaf.
pub fn rename_at(source: &EntryAt<'_>, target: &EntryAt<'_>, flags: RenameFlags) -> Result<()> {
    renameat2(
        &source.parent,
        source.name,
        &target.parent,
        target.name,
        flags,
    )
    .with_context(|| {
        let verb = if flags.contains(RenameFlags::RENAME_EXCHANGE) {
            "replacement"
        } else {
            "publication"
        };
        format!("atomic {verb} of {} failed", target.path.display())
    })
}

pub fn exists_no_follow(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Exchange whatever exists at `target` and `kept`; this implements undo and
/// redo. A missing kept version is accepted only with `kept_may_be_absent`,
/// otherwise the live entry would be moved away with nothing in its place.
/// With `required_owner`, both parent directories and both existing entries
/// must belong to that uid.
pub fn swap_entries(
    target: &Path,
    kept: &Path,
    kept_may_be_absent: bool,
    required_owner: Option<u32>,
) -> Result<()> {
    let open = |path| -> Result<(Option<EntryAt<'_>>, Option<FileStat>)> {
        let Some(entry) = EntryAt::open_if_present(path, required_owner)? else {
            return Ok((None, None));
        };
        let stat = entry.stat()?;
        entry.ensure_owner(stat.as_ref(), required_owner)?;
        Ok((Some(entry), stat))
    };
    let (live, live_stat) = open(target)?;
    let (kept_entry, kept_stat) = open(kept)?;
    ensure!(
        kept_stat.is_some() || kept_may_be_absent,
        "the kept version {} is missing, so {} was left unchanged",
        kept.display(),
        target.display()
    );
    let missing = |path: &Path| format!("the parent directory of {} is missing", path.display());
    match (live_stat.is_some(), kept_stat.is_some()) {
        (false, false) => Ok(()),
        (true, true) => rename_at(
            kept_entry.as_ref().context("kept entry")?,
            live.as_ref().context("live entry")?,
            RenameFlags::RENAME_EXCHANGE,
        ),
        (true, false) => rename_at(
            live.as_ref().context("live entry")?,
            kept_entry.as_ref().with_context(|| missing(kept))?,
            RenameFlags::RENAME_NOREPLACE,
        ),
        (false, true) => rename_at(
            kept_entry.as_ref().context("kept entry")?,
            live.as_ref().with_context(|| missing(target))?,
            RenameFlags::RENAME_NOREPLACE,
        ),
    }
}

/// Owner of the directory that holds `path`.
pub fn parent_owner(path: &Path) -> Result<u32> {
    let parent = path.parent().context("path has no parent")?;
    Ok(directory_stat(&open_directory_no_follow(parent)?)?.st_uid)
}

enum Visit<'a> {
    /// A non-directory, with metadata from `fstatat` relative to its held parent.
    Entry {
        parent: &'a File,
        name: &'a OsStr,
        stat: &'a FileStat,
    },
    /// Every entry of the directory `name` in `parent` was visited.
    Leave { parent: &'a File, name: &'a OsStr },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Boundary {
    /// Fail on a directory of another owner or filesystem.
    Refuse,
    /// Do not enter such a directory.
    Skip,
}

/// Walk the tree `name` in `parent` without following links at any level:
/// every directory is opened with `O_NOFOLLOW` relative to its held parent
/// and stays open while its entries are visited. Directories must be on the
/// filesystem of `parent` and, with `required_owner`, belong to that uid.
fn walk_tree_at(
    parent: &File,
    name: &OsStr,
    path: &Path,
    required_owner: Option<u32>,
    boundary: Boundary,
    mut visit: impl FnMut(Visit<'_>) -> Result<()>,
) -> Result<()> {
    struct Level {
        directory: File,
        name: OsString,
        path: PathBuf,
        names: std::vec::IntoIter<OsString>,
    }
    let device = directory_stat(parent)?.st_dev;
    let enter = |parent: &File, name: &OsStr, path: &Path| -> Result<Option<Level>> {
        let directory = open_directory_at(parent, name)
            .with_context(|| format!("refusing to follow {}", path.display()))?;
        let stat = directory_stat(&directory)?;
        let foreign = required_owner.is_some_and(|uid| stat.st_uid != uid);
        if foreign || stat.st_dev != device {
            return match boundary {
                Boundary::Skip => Ok(None),
                Boundary::Refuse if foreign => Err(ForeignOwner(path.display().to_string()).into()),
                Boundary::Refuse => {
                    bail!("refusing to enter another filesystem at {}", path.display())
                }
            };
        }
        let names = directory_names(&directory)?.into_iter();
        Ok(Some(Level {
            directory,
            name: name.to_owned(),
            path: path.to_path_buf(),
            names,
        }))
    };
    let Some(stat) = stat_at(parent, name)? else {
        return Ok(());
    };
    if !is_directory(&stat) {
        return visit(Visit::Entry {
            parent,
            name,
            stat: &stat,
        });
    }
    let mut stack: Vec<Level> = enter(parent, name, path)?.into_iter().collect();
    while let Some(level) = stack.last_mut() {
        let Some(child) = level.names.next() else {
            let finished = stack.pop().context("walk stack is empty")?;
            visit(Visit::Leave {
                parent: stack.last().map_or(parent, |level| &level.directory),
                name: &finished.name,
            })?;
            continue;
        };
        let child_path = level.path.join(&child);
        let Some(stat) = stat_at(&level.directory, &child)? else {
            continue;
        };
        if !is_directory(&stat) {
            visit(Visit::Entry {
                parent: &level.directory,
                name: &child,
                stat: &stat,
            })?;
        } else if let Some(next) = enter(&level.directory, &child, &child_path)? {
            stack.push(next);
        }
    }
    Ok(())
}

fn ignore_absent(result: nix::Result<()>) -> nix::Result<()> {
    match result {
        Err(Errno::ENOENT) => Ok(()),
        other => other,
    }
}

/// Remove a tree without following symlinks at any level; absent paths are
/// ignored. Entries are removed with `unlinkat` through held directory
/// descriptors. The whole tree is checked first and nothing is removed when
/// a directory is on another filesystem or, with `required_dir_owner`, the
/// parent or any directory belongs to another uid.
pub fn remove_tree_no_follow(path: &Path, required_dir_owner: Option<u32>) -> Result<()> {
    let Some(entry) = EntryAt::open_if_present(path, required_dir_owner)? else {
        return Ok(());
    };
    let (parent, name) = (&entry.parent, entry.name);
    walk_tree_at(
        parent,
        name,
        path,
        required_dir_owner,
        Boundary::Refuse,
        |_| Ok(()),
    )?;
    walk_tree_at(
        parent,
        name,
        path,
        required_dir_owner,
        Boundary::Refuse,
        |visit| {
            match visit {
                Visit::Entry { parent, name, .. } => {
                    ignore_absent(unlinkat(parent, name, UnlinkatFlags::NoRemoveDir))
                }
                Visit::Leave { parent, name } => {
                    ignore_absent(unlinkat(parent, name, UnlinkatFlags::RemoveDir))
                }
            }
            .with_context(|| format!("failed to remove {}", path.display()))
        },
    )
}

/// Remove a tree that holds nothing but directories, with the checks of
/// [`remove_tree_no_follow`]. Any other entry leaves the whole tree in place;
/// only `rmdir` is used, so no data can be removed.
pub fn remove_empty_tree_no_follow(path: &Path, required_dir_owner: Option<u32>) -> Result<()> {
    let Some(entry) = EntryAt::open_if_present(path, required_dir_owner)? else {
        return Ok(());
    };
    let (parent, name) = (&entry.parent, entry.name);
    let mut empty = true;
    walk_tree_at(
        parent,
        name,
        path,
        required_dir_owner,
        Boundary::Refuse,
        |visit| {
            empty &= matches!(visit, Visit::Leave { .. });
            Ok(())
        },
    )?;
    if !empty {
        return Ok(());
    }
    walk_tree_at(
        parent,
        name,
        path,
        required_dir_owner,
        Boundary::Refuse,
        |visit| match visit {
            Visit::Entry { .. } => bail!("{} is no longer empty", path.display()),
            Visit::Leave { parent, name } => unlinkat(parent, name, UnlinkatFlags::RemoveDir)
                .with_context(|| format!("failed to remove {}", path.display())),
        },
    )
}

/// Total regular-file bytes of a tree, walked like [`remove_tree_no_follow`].
/// Directories on another filesystem or, with `required_dir_owner`, of
/// another owner are not entered.
pub fn tree_bytes(path: &Path, required_dir_owner: Option<u32>) -> Result<u64> {
    let Some(entry) = EntryAt::open_if_present(path, None)? else {
        return Ok(0);
    };
    let mut total = 0_u64;
    walk_tree_at(
        &entry.parent,
        entry.name,
        path,
        required_dir_owner,
        Boundary::Skip,
        |visit| {
            if let Visit::Entry { stat, .. } = visit {
                if is_regular_file(stat) {
                    total = total.saturating_add(u64::try_from(stat.st_size).unwrap_or(0));
                }
            }
            Ok(())
        },
    )?;
    Ok(total)
}

fn mountinfo() -> Result<Vec<u8>> {
    #[cfg(test)]
    if let Some(fake) = FAKE_MOUNTINFO.with(|fake| fake.borrow().clone()) {
        return Ok(fake);
    }
    fs::read("/proc/self/mountinfo").context("failed to read the mount table")
}

/// Mount point field of a mountinfo line, with octal escapes decoded.
fn mount_point(line: &[u8]) -> Option<PathBuf> {
    let field = line.split(|byte| *byte == b' ').nth(4)?;
    let mut decoded = Vec::with_capacity(field.len());
    let mut position = 0;
    while position < field.len() {
        let escaped = field
            .get(position + 1..position + 4)
            .filter(|digits| field[position] == b'\\' && digits.iter().all(u8::is_ascii_digit))
            .and_then(|digits| {
                let value = digits.iter().try_fold(0_u32, |value, digit| match digit {
                    b'0'..=b'7' => Some(value * 8 + u32::from(digit - b'0')),
                    _ => None,
                })?;
                u8::try_from(value).ok()
            });
        match escaped {
            Some(byte) => {
                decoded.push(byte);
                position += 4;
            }
            None => {
                decoded.push(field[position]);
                position += 1;
            }
        }
    }
    Some(PathBuf::from(OsString::from_vec(decoded)))
}

/// Refuse when any of `paths` is or contains a mount point: renaming the tree
/// would carry the mount into the kept version.
pub fn ensure_no_mounts(paths: &[&Path]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    for line in mountinfo()?.split(|byte| *byte == b'\n') {
        let Some(mount_point) = mount_point(line) else {
            continue;
        };
        for path in paths {
            ensure!(
                !mount_point.starts_with(path),
                "{} is or contains the mount point {}; unmount it before restoring",
                path.display(),
                mount_point.display()
            );
        }
    }
    Ok(())
}
