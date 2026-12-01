use std::ffi::{CStr, OsStr, OsString};
use std::fs::{self, File};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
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
    let configured_device = device_of_directory(&config.restore.staging_dir)?;
    let target_device = common_device(parents)?;
    if target_device == configured_device {
        return Ok(config.restore.staging_dir.clone());
    }
    let filesystem_root = fallback_staging_parent(&parents[0], target_device)?;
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
    let metadata = fstat(&directory)?;
    ensure!(
        is_directory(&metadata) && metadata.st_uid == 0 && metadata.st_mode & 0o077 == 0,
        "fallback restore staging is not root-owned mode 0700: {}",
        fallback.display()
    );
    Ok(fallback)
}

/// Highest ancestor of `path` that still belongs to `device`. Device numbers
/// separate btrfs subvolumes as well as filesystems, and a rename between two
/// of them fails, so staging must share this root's device.
pub fn filesystem_root(path: &Path, device: u64) -> Result<PathBuf> {
    let mut root = path.to_path_buf();
    while let Some(parent) = root.parent() {
        if device_of_directory(parent)? != device {
            break;
        }
        root = parent.to_path_buf();
    }
    Ok(root)
}

/// The top directory of the filesystem or btrfs subvolume of `parent`, which
/// receives fallback staging. Only a root-owned directory that nobody else can
/// write is safe for root-only staging.
fn fallback_staging_parent(parent: &Path, device: u64) -> Result<PathBuf> {
    let root = filesystem_root(parent, device)?;
    let stat = directory_stat(&open_directory_no_follow(&root)?)?;
    ensure!(
        is_directory(&stat) && stat.st_uid == 0 && stat.st_mode & 0o022 == 0,
        "{} is on a separate filesystem or btrfs subvolume whose top directory {} is not a \
         root-owned, non-writable directory, so no restore staging can be created on it",
        parent.display(),
        root.display()
    );
    Ok(root)
}

/// Planning counterpart of [`staging_root_for`] for in-place restores: refuse
/// targets for which no staging on their filesystem or btrfs subvolume can
/// exist, without creating anything.
pub fn ensure_staging_possible(config: &Config, parents: &[PathBuf]) -> Result<()> {
    let target_device = common_device(parents)?;
    if nearest_existing_device(&config.restore.staging_dir)? == target_device {
        return Ok(());
    }
    fallback_staging_parent(&parents[0], target_device)
        .context("in-place restores are not supported there; restore a copy instead")?;
    Ok(())
}

/// Device of `path`, or of its nearest existing ancestor.
fn nearest_existing_device(path: &Path) -> Result<u64> {
    let mut candidate = path;
    loop {
        match device_of_directory(candidate) {
            Ok(device) => return Ok(device),
            Err(error) if is_not_found(&error) => {
                candidate = candidate.parent().context("no existing ancestor")?;
            }
            Err(error) => return Err(error),
        }
    }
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

/// Test seam: owner, device and mount reported per inode, so tests can
/// simulate foreign directories, btrfs subvolumes and mount points without
/// privileges.
#[cfg(test)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FakeIdentity {
    pub uid: Option<u32>,
    pub device: Option<u64>,
    pub mount: Option<u64>,
}

#[cfg(test)]
type FakeIdentities = std::collections::HashMap<u64, FakeIdentity>;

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
        if let Some(fake) = fake.borrow().get(&stat.st_ino) {
            stat.st_uid = fake.uid.unwrap_or(stat.st_uid);
            stat.st_dev = fake.device.unwrap_or(stat.st_dev);
        }
    });
    stat
}

fn directory_stat(directory: &File) -> Result<FileStat> {
    Ok(identity(fstat(directory)?))
}

/// Mount identity of an open directory whose `fstat` is `stat`. Walks compare
/// it instead of `st_dev`: btrfs subvolumes have their own device number
/// without being mounts, while a bind mount shares the device of its source.
#[cfg_attr(not(test), allow(unused_variables))]
fn mount_id(directory: &File, stat: &FileStat) -> Result<u64> {
    #[cfg(test)]
    if let Some(mount) = FAKE_IDENTITY.with(|fake| fake.borrow().get(&stat.st_ino)?.mount) {
        return Ok(mount);
    }
    match statx_mount_id(directory)? {
        Some(mount) => Ok(mount),
        None => fdinfo_mount_id(directory),
    }
}

/// `statx(STATX_MNT_ID)`; `None` on kernels that do not report it (before 5.8).
pub(crate) fn statx_mount_id(file: &File) -> Result<Option<u64>> {
    let mut buffer = std::mem::MaybeUninit::<libc::statx>::zeroed();
    // SAFETY: the descriptor is open, the path is an empty NUL-terminated
    // string as required by AT_EMPTY_PATH, and the buffer is writable.
    let result = unsafe {
        libc::statx(
            file.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW,
            libc::STATX_MNT_ID,
            buffer.as_mut_ptr(),
        )
    };
    if result != 0 {
        return match Errno::last() {
            Errno::ENOSYS | Errno::EINVAL => Ok(None),
            error => Err(anyhow!(error).context("failed to determine the mount of a directory")),
        };
    }
    // SAFETY: statx succeeded and initialized the buffer.
    let buffer = unsafe { buffer.assume_init() };
    Ok((buffer.stx_mask & libc::STATX_MNT_ID != 0).then_some(buffer.stx_mnt_id))
}

/// The same mount ID from `/proc/self/fdinfo`, available since Linux 3.15.
pub(crate) fn fdinfo_mount_id(file: &File) -> Result<u64> {
    let text = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))
        .context("failed to determine the mount of a directory")?;
    text.lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .and_then(|value| value.trim().parse().ok())
        .context("the kernel reports no mount identity")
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

/// Names in a held directory, read through a fresh descriptor of it; `None`
/// when it holds more than `limit` entries.
fn directory_names(directory: &File, limit: usize) -> Result<Option<Vec<OsString>>> {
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
                0 => Ok(true),
                raw => Err(Errno::from_raw(raw)),
            };
        }
        // SAFETY: readdir returned a valid entry with a NUL-terminated name.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if name != b"." && name != b".." {
            if names.len() == limit {
                break Ok(false);
            }
            names.push(OsStr::from_bytes(name).to_owned());
        }
    };
    // SAFETY: the stream is closed exactly once.
    unsafe { libc::closedir(stream) };
    Ok(result?.then_some(names))
}

fn is_empty_directory(directory: &File) -> Result<bool> {
    Ok(directory_names(directory, 0)?.is_some())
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
            metadata.st_uid == owner.0 || is_empty_directory(&child)?,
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

    /// Flush the held parent directory, making a rename in it durable.
    pub fn sync_parent(&self) -> Result<()> {
        self.parent
            .sync_all()
            .with_context(|| format!("failed to flush the directory of {}", self.path.display()))
    }
}

/// Flush the parents of renamed entries. The rename already happened, so a
/// failure is only reported: callers must not mistake it for a failed rename.
pub fn sync_renamed(entries: &[&EntryAt<'_>]) {
    for entry in entries {
        if let Err(error) = entry.sync_parent() {
            tracing::warn!("{error:#}");
        }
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

/// Whether `path` exists, resolved like [`EntryAt`]: no symlink is followed at
/// any level, and a symlink or file in the middle of the path is an error,
/// not absence.
pub fn exists_no_follow(path: &Path) -> Result<bool> {
    if path == Path::new("/") {
        return Ok(true);
    }
    match EntryAt::open_if_present(path, None)? {
        Some(entry) => Ok(entry.stat()?.is_some()),
        None => Ok(false),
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
    let (source, destination, flags) = match (live_stat.is_some(), kept_stat.is_some()) {
        (false, false) => return Ok(()),
        (true, true) => (
            kept_entry.as_ref().context("kept entry")?,
            live.as_ref().context("live entry")?,
            RenameFlags::RENAME_EXCHANGE,
        ),
        (true, false) => (
            live.as_ref().context("live entry")?,
            kept_entry.as_ref().with_context(|| missing(kept))?,
            RenameFlags::RENAME_NOREPLACE,
        ),
        (false, true) => (
            kept_entry.as_ref().context("kept entry")?,
            live.as_ref().with_context(|| missing(target))?,
            RenameFlags::RENAME_NOREPLACE,
        ),
    };
    rename_at(source, destination, flags)?;
    sync_renamed(&[source, destination]);
    Ok(())
}

/// Owner of the directory that holds `path`; `None` when a component is absent.
pub fn parent_owner(path: &Path) -> Result<Option<u32>> {
    let parent = path.parent().context("path has no parent")?;
    match open_directory_no_follow(parent) {
        Ok(directory) => Ok(Some(directory_stat(&directory)?.st_uid)),
        Err(error) if is_not_found(&error) => Ok(None),
        Err(error) => Err(error),
    }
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
    /// Fail on a directory of another owner or mount.
    Refuse,
    /// Do not enter such a directory.
    Skip,
}

/// Deepest directory level a walk enters; deeper trees are refused.
pub(crate) const MAX_WALK_DEPTH: usize = if cfg!(test) { 200 } else { 4096 };
/// Directory descriptors a walk holds at once. Ancestors further up are
/// released and reopened through `..` when the walk returns to them.
const HELD_LEVELS: usize = if cfg!(test) { 8 } else { 64 };
/// Names a walk holds at once across all levels it is inside.
pub(crate) const MAX_PENDING_NAMES: usize = if cfg!(test) { 2_000 } else { 1 << 20 };

/// Reopen the parent of a held directory through `..`. It must still be the
/// directory recorded by `identity`; otherwise the tree was moved meanwhile.
fn reopen_parent(
    directory: &File,
    identity: (u64, u64),
    path: impl Fn() -> PathBuf,
) -> Result<File> {
    let parent = open_directory_at(directory, OsStr::new(".."))
        .with_context(|| format!("failed to return to {}", path().display()))?;
    let stat = directory_stat(&parent)?;
    ensure!(
        (stat.st_dev, stat.st_ino) == identity,
        "{} was moved while it was walked",
        path().display()
    );
    Ok(parent)
}

/// Walk the tree `name` in `parent` without following links at any level:
/// every directory is opened with `O_NOFOLLOW` relative to its parent's
/// descriptor. Directories must be on the mount of `parent` (btrfs subvolumes
/// of that mount are entered) and, with `required_owner`, belong to that uid.
/// Depth, held descriptors and names held in memory are bounded.
fn walk_tree_at(
    parent: &File,
    name: &OsStr,
    path: &Path,
    required_owner: Option<u32>,
    boundary: Boundary,
    mut visit: impl FnMut(Visit<'_>) -> Result<()>,
) -> Result<()> {
    struct Level {
        /// `None` while released; reopened before the walk returns here.
        directory: Option<File>,
        name: OsString,
        identity: (u64, u64),
        names: std::vec::IntoIter<OsString>,
    }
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
    let mount = mount_id(parent, &directory_stat(parent)?)?;
    // Paths are only built for messages; levels keep their names alone.
    let describe = |stack: &[Level], child: Option<&OsStr>| {
        let mut described = path.to_path_buf();
        for level in stack.iter().skip(1) {
            described.push(&level.name);
        }
        if let Some(child) = child {
            described.push(child);
        }
        described
    };
    let enter = |parent: &File,
                 name: &OsStr,
                 budget: usize,
                 describe: &dyn Fn() -> PathBuf|
     -> Result<Option<Level>> {
        let directory = open_directory_at(parent, name)
            .with_context(|| format!("refusing to follow {}", describe().display()))?;
        let stat = directory_stat(&directory)?;
        let foreign = required_owner.is_some_and(|uid| stat.st_uid != uid);
        if foreign || mount_id(&directory, &stat)? != mount {
            return match boundary {
                Boundary::Skip => Ok(None),
                Boundary::Refuse if foreign => {
                    Err(ForeignOwner(describe().display().to_string()).into())
                }
                Boundary::Refuse => {
                    bail!("refusing to enter the mount point {}", describe().display())
                }
            };
        }
        let names = directory_names(&directory, budget)?.with_context(|| {
            format!(
                "{} holds too many entries to be walked safely",
                describe().display()
            )
        })?;
        Ok(Some(Level {
            directory: Some(directory),
            name: name.to_owned(),
            identity: (stat.st_dev, stat.st_ino),
            names: names.into_iter(),
        }))
    };
    let mut stack: Vec<Level> = Vec::new();
    let mut pending = 0_usize;
    if let Some(level) = enter(parent, name, MAX_PENDING_NAMES, &|| path.to_path_buf())? {
        pending += level.names.len();
        stack.push(level);
    }
    while let Some(level) = stack.last_mut() {
        let Some(child) = level.names.next() else {
            let finished = stack.pop().context("walk stack is empty")?;
            let directory = finished.directory.context("walk lost a directory")?;
            if let Some(above) = stack.last_mut().filter(|above| above.directory.is_none()) {
                let identity = above.identity;
                let reopened = reopen_parent(&directory, identity, || describe(&stack, None))?;
                if let Some(above) = stack.last_mut() {
                    above.directory = Some(reopened);
                }
            }
            drop(directory);
            let holder = match stack.last() {
                Some(level) => level.directory.as_ref().context("walk lost a directory")?,
                None => parent,
            };
            visit(Visit::Leave {
                parent: holder,
                name: &finished.name,
            })?;
            continue;
        };
        pending -= 1;
        let directory = stack
            .last()
            .and_then(|level| level.directory.as_ref())
            .context("walk lost a directory")?;
        let Some(stat) = stat_at(directory, &child)? else {
            continue;
        };
        if !is_directory(&stat) {
            visit(Visit::Entry {
                parent: directory,
                name: &child,
                stat: &stat,
            })?;
            continue;
        }
        ensure!(
            stack.len() < MAX_WALK_DEPTH,
            "{} is nested more than {MAX_WALK_DEPTH} directories deep",
            describe(&stack, Some(&child)).display()
        );
        let budget = MAX_PENDING_NAMES - pending;
        let next = enter(directory, &child, budget, &|| {
            describe(&stack, Some(&child))
        })?;
        if let Some(next) = next {
            pending += next.names.len();
            stack.push(next);
            if let Some(released) = stack.len().checked_sub(HELD_LEVELS + 1) {
                stack[released].directory = None;
            }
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
/// a directory is on another mount or, with `required_dir_owner`, the parent
/// or any directory belongs to another uid.
pub fn remove_tree_no_follow(path: &Path, required_dir_owner: Option<u32>) -> Result<()> {
    let Some(entry) = EntryAt::open_if_present(path, required_dir_owner)? else {
        return Ok(());
    };
    remove_tree_at(&entry, path, required_dir_owner)
}

/// Remove a restore staging tree like [`remove_tree_no_follow`]. Staged trees
/// keep their archived owners, so only the staging area must belong to this
/// process's user: the directory that holds `path` and `path` itself.
pub fn remove_staging_no_follow(path: &Path) -> Result<()> {
    let effective = Some(Uid::effective().as_raw());
    let Some(entry) = EntryAt::open_if_present(path, effective)? else {
        return Ok(());
    };
    entry.ensure_owner(entry.stat()?.as_ref(), effective)?;
    remove_tree_at(&entry, path, None)
}

fn remove_tree_at(entry: &EntryAt<'_>, path: &Path, required_dir_owner: Option<u32>) -> Result<()> {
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
/// Directories on another mount or, with `required_dir_owner`, of another
/// owner are not entered.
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
