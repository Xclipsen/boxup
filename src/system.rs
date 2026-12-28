//! Best-effort description of the backed-up system. The inventory is archived
//! with every backup so a fresh installation can see which packages, desktop
//! settings and filesystem layout existed. Collection never fails a backup:
//! every unavailable fact becomes `null` plus a short note.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use nix::errno::Errno;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};

use crate::domain::utc_now;

/// Upper bound for one inventory command, including output collection.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const COMMAND_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const MAX_LIST_ENTRIES: usize = 100_000;
const MAX_NAME_LENGTH: usize = 256;
const MOUNTINFO_LIMIT: u64 = 16 * 1024 * 1024;
const MAX_MOUNTS: usize = 100_000;
const SMALL_FILE_LIMIT: u64 = 64 * 1024;
const MAX_HOME_CANDIDATES: usize = 1_000;

const PACMAN: &str = "/usr/bin/pacman";
const APT_MARK: &str = "/usr/bin/apt-mark";
const FLATPAK: &str = "/usr/bin/flatpak";

/// The `system` object of `STATE/inventory/ARCHIVE.json`. Its field names are a
/// stable contract for restore tooling; any field may be `null`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SystemInventory {
    pub collected_at: DateTime<Utc>,
    pub os: Option<OsInfo>,
    pub kernel: Option<String>,
    pub packages: PackageInventory,
    pub flatpaks: Option<Vec<String>>,
    pub omarchy: Option<OmarchyInfo>,
    pub mounts: Option<Vec<InventoryMount>>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OsInfo {
    pub id: Option<String>,
    pub version_id: Option<String>,
    pub pretty_name: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PackageManager {
    Pacman,
    Dpkg,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PackageInventory {
    pub manager: Option<PackageManager>,
    pub explicit: Option<Vec<String>>,
    pub foreign: Option<Vec<String>>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OmarchyInfo {
    pub version: Option<String>,
    pub theme: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InventoryMount {
    pub target: String,
    pub source: String,
    pub fstype: String,
    pub subvolume: Option<String>,
    pub options: String,
}

/// Result of one bounded external command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandOutcome {
    /// The program ran to completion; `code` is `None` when a signal ended it.
    Exited { code: Option<i32>, stdout: Vec<u8> },
    /// The program could not be started, timed out, or exceeded the output limit.
    Failed(String),
}

/// Runs fixed inventory programs. Tests substitute recorded outputs.
// async_trait marks its boxed futures `must_use` twice.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait CommandRunner: Send + Sync {
    async fn run(&self, program: &Path, args: &[&str]) -> CommandOutcome;
}

/// Shell-free runner with a cleared environment, a deadline and bounded output.
pub struct SystemCommandRunner {
    pub timeout: Duration,
}

impl Default for SystemCommandRunner {
    fn default() -> Self {
        Self {
            timeout: COMMAND_TIMEOUT,
        }
    }
}

#[async_trait]
impl CommandRunner for SystemCommandRunner {
    async fn run(&self, program: &Path, args: &[&str]) -> CommandOutcome {
        let mut command = tokio::process::Command::new(program);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return CommandOutcome::Failed(format!("could not start ({error})")),
        };
        let process_group = child
            .id()
            .and_then(|value| i32::try_from(value).ok())
            .map(Pid::from_raw);
        let Some(stdout) = child.stdout.take() else {
            terminate(&mut child, process_group).await;
            return CommandOutcome::Failed("output was unavailable".into());
        };
        let completed = tokio::time::timeout(self.timeout, async {
            tokio::join!(
                crate::pipe::read_capped(stdout, COMMAND_OUTPUT_LIMIT),
                child.wait()
            )
        })
        .await;
        match completed {
            Ok((Ok((stdout, false)), Ok(status))) => CommandOutcome::Exited {
                code: status.code(),
                stdout,
            },
            Ok((Ok((_, true)), _)) => {
                terminate(&mut child, process_group).await;
                CommandOutcome::Failed("output exceeded the safety limit".into())
            }
            Ok((Err(error), _)) | Ok((_, Err(error))) => {
                terminate(&mut child, process_group).await;
                CommandOutcome::Failed(format!("could not be read ({error})"))
            }
            Err(_) => {
                terminate(&mut child, process_group).await;
                CommandOutcome::Failed(format!(
                    "timed out after {} seconds",
                    self.timeout.as_secs()
                ))
            }
        }
    }
}

async fn terminate(child: &mut tokio::process::Child, process_group: Option<Pid>) {
    if let Some(group) = process_group {
        if let Err(error) = killpg(group, Signal::SIGKILL) {
            if error != Errno::ESRCH {
                tracing::warn!("failed to stop inventory command: {error}");
            }
        }
    }
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
}

/// Collects the inventory of the running system for an archive.
pub async fn collect_system_inventory(sources: &[PathBuf]) -> SystemInventory {
    Collector::new("/", &SystemCommandRunner::default())
        .collect(sources)
        .await
}

/// Inventory collector rooted at a filesystem prefix so tests can use fixtures.
pub struct Collector<'a> {
    root: PathBuf,
    runner: &'a dyn CommandRunner,
}

impl<'a> Collector<'a> {
    pub fn new(root: impl Into<PathBuf>, runner: &'a dyn CommandRunner) -> Self {
        Self {
            root: root.into(),
            runner,
        }
    }

    pub async fn collect(&self, sources: &[PathBuf]) -> SystemInventory {
        let mut notes = Vec::new();
        let os = self.os_release(&mut notes);
        let kernel = self.kernel(&mut notes);
        let packages = self.packages().await;
        let flatpaks = self.flatpaks(&mut notes).await;
        let omarchy = self.omarchy(sources, &mut notes);
        let mounts = self.mounts(&mut notes);
        SystemInventory {
            collected_at: utc_now(),
            os,
            kernel,
            packages,
            flatpaks,
            omarchy,
            mounts,
            notes,
        }
    }

    fn host_path(&self, absolute: &str) -> PathBuf {
        self.root.join(absolute.trim_start_matches('/'))
    }

    fn os_release(&self, notes: &mut Vec<String>) -> Option<OsInfo> {
        for candidate in ["/etc/os-release", "/usr/lib/os-release"] {
            match read_limited(&self.host_path(candidate), SMALL_FILE_LIMIT, true) {
                Ok(bytes) => return Some(parse_os_release(&String::from_utf8_lossy(&bytes))),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    notes.push(format!("os-release could not be read: {error}"));
                    return None;
                }
            }
        }
        notes.push("os-release is missing".into());
        None
    }

    fn kernel(&self, notes: &mut Vec<String>) -> Option<String> {
        match read_limited(
            &self.host_path("/proc/sys/kernel/osrelease"),
            SMALL_FILE_LIMIT,
            true,
        ) {
            Ok(bytes) => {
                let value = clean_text(String::from_utf8_lossy(&bytes).trim());
                if value.is_none() {
                    notes.push("kernel release is empty or invalid".into());
                }
                value
            }
            Err(error) => {
                notes.push(format!("kernel release could not be read: {error}"));
                None
            }
        }
    }

    async fn packages(&self) -> PackageInventory {
        let mut inventory = PackageInventory::default();
        if self.program_exists(PACMAN) {
            inventory.manager = Some(PackageManager::Pacman);
            inventory.explicit = self
                .name_list(PACMAN, &["-Qqen"], true, &mut inventory.notes)
                .await;
            inventory.foreign = self
                .name_list(PACMAN, &["-Qqem"], true, &mut inventory.notes)
                .await;
        } else if self.program_exists(APT_MARK) {
            inventory.manager = Some(PackageManager::Dpkg);
            inventory.explicit = self
                .name_list(APT_MARK, &["showmanual"], false, &mut inventory.notes)
                .await;
            inventory.foreign = Some(Vec::new());
        } else {
            inventory
                .notes
                .push("no supported package manager (pacman or apt-mark) was found".into());
        }
        inventory
    }

    async fn flatpaks(&self, notes: &mut Vec<String>) -> Option<Vec<String>> {
        if !self.program_exists(FLATPAK) {
            return None;
        }
        let list = self
            .name_list(
                FLATPAK,
                &["list", "--app", "--columns=application"],
                false,
                notes,
            )
            .await;
        if list.is_some() && nix::unistd::Uid::effective().is_root() {
            notes.push(
                "flatpaks lists system-wide installations; per-user installations are not included"
                    .into(),
            );
        }
        list
    }

    /// `empty_on_status_one`: pacman reports "nothing matched" with status 1.
    async fn name_list(
        &self,
        program: &str,
        args: &[&str],
        empty_on_status_one: bool,
        notes: &mut Vec<String>,
    ) -> Option<Vec<String>> {
        let label = format!(
            "{} {}",
            Path::new(program)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            args.join(" ")
        );
        match self.runner.run(Path::new(program), args).await {
            CommandOutcome::Exited {
                code: Some(0),
                stdout,
            } => match parse_name_list(&stdout) {
                Ok((names, rejected, truncated)) => {
                    if rejected > 0 {
                        notes.push(format!("{label}: ignored {rejected} invalid lines"));
                    }
                    if truncated {
                        notes.push(format!(
                            "{label}: list truncated to {MAX_LIST_ENTRIES} entries"
                        ));
                    }
                    Some(names)
                }
                Err(reason) => {
                    notes.push(format!("{label}: {reason}"));
                    None
                }
            },
            CommandOutcome::Exited {
                code: Some(1),
                stdout,
            } if empty_on_status_one && stdout.iter().all(u8::is_ascii_whitespace) => {
                Some(Vec::new())
            }
            CommandOutcome::Exited { code, .. } => {
                notes.push(match code {
                    Some(code) => format!("{label} failed with exit status {code}"),
                    None => format!("{label} was terminated by a signal"),
                });
                None
            }
            CommandOutcome::Failed(reason) => {
                notes.push(format!("{label} failed: {reason}"));
                None
            }
        }
    }

    fn program_exists(&self, program: &str) -> bool {
        fs::metadata(self.host_path(program)).is_ok_and(|metadata| metadata.is_file())
    }

    fn omarchy(&self, sources: &[PathBuf], notes: &mut Vec<String>) -> Option<OmarchyInfo> {
        let mut version = read_limited(
            &self.host_path("/usr/share/omarchy/version"),
            SMALL_FILE_LIMIT,
            true,
        )
        .ok()
        .and_then(|bytes| token(&bytes));
        let homes: Vec<_> = self
            .candidate_homes(sources)
            .into_iter()
            .filter(|home| {
                [".config/omarchy", ".local/state/omarchy"]
                    .iter()
                    .any(|marker| directory_below(home, Path::new(marker)))
            })
            .collect();
        let theme = match homes.as_slice() {
            [] => None,
            [home] => {
                if version.is_none() {
                    version = read_below(home, Path::new(".local/share/omarchy/version"))
                        .and_then(|bytes| token(&bytes));
                }
                omarchy_theme(home)
            }
            _ => {
                notes.push(
                    "Omarchy theme omitted: several backed-up home directories contain Omarchy settings"
                        .into(),
                );
                None
            }
        };
        (version.is_some() || theme.is_some()).then_some(OmarchyInfo { version, theme })
    }

    /// Homes are derived only from configured sources; the backup runs as root
    /// and must not guess which desktop user the archive belongs to.
    fn candidate_homes(&self, sources: &[PathBuf]) -> Vec<PathBuf> {
        let mut names = BTreeSet::new();
        let mut all = false;
        for source in sources {
            if source == Path::new("/") || source == Path::new("/home") {
                all = true;
            } else if let Ok(rest) = source.strip_prefix("/home") {
                if let Some(Component::Normal(name)) = rest.components().next() {
                    names.insert(name.to_os_string());
                }
            }
        }
        let home_root = self.host_path("/home");
        if all {
            if let Ok(entries) = fs::read_dir(&home_root) {
                for entry in entries.flatten().take(MAX_HOME_CANDIDATES) {
                    names.insert(entry.file_name());
                }
            }
        }
        names
            .into_iter()
            .filter(|name| {
                name.to_str().is_some_and(|name| {
                    !name.is_empty()
                        && !name.starts_with(['.', '-'])
                        && name
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
                })
            })
            .map(|name| home_root.join(name))
            .filter(|home| {
                fs::symlink_metadata(home)
                    .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
            })
            .collect()
    }

    fn mounts(&self, notes: &mut Vec<String>) -> Option<Vec<InventoryMount>> {
        match MountTable::read(&self.host_path("/proc/self/mountinfo")) {
            Ok(table) => {
                if table.skipped_lines > 0 {
                    notes.push(format!(
                        "mount table: ignored {} unparsable lines",
                        table.skipped_lines
                    ));
                }
                Some(
                    table
                        .visible()
                        .into_iter()
                        .filter(|entry| {
                            !is_runtime_path(&entry.target)
                                && !matches!(
                                    ignore_reason(entry),
                                    Some(
                                        IgnoreReason::Pseudo
                                            | IgnoreReason::Runtime
                                            | IgnoreReason::Container
                                    )
                                )
                        })
                        .map(|entry| InventoryMount {
                            target: entry.target.to_string_lossy().into_owned(),
                            source: entry.source.clone(),
                            fstype: entry.fstype.clone(),
                            subvolume: entry.subvolume(),
                            options: entry.options(),
                        })
                        .collect(),
                )
            }
            Err(error) => {
                notes.push(format!("mount table could not be read: {error:#}"));
                None
            }
        }
    }
}

fn omarchy_theme(home: &Path) -> Option<String> {
    for file in [
        ".local/state/omarchy/current/theme.name",
        ".config/omarchy/current/theme.name",
    ] {
        if let Some(theme) = read_below(home, Path::new(file)).and_then(|bytes| token(&bytes)) {
            return Some(theme);
        }
    }
    // Older releases point current/theme at the theme directory. Read the link
    // text only; never follow it.
    let link = Path::new(".config/omarchy/current/theme");
    if !directory_below(home, link.parent()?) {
        return None;
    }
    let target = fs::read_link(home.join(link)).ok()?;
    token(target.file_name()?.to_string_lossy().as_bytes())
}

/// True when every component below `base` is a real directory, never a symlink.
fn directory_below(base: &Path, relative: &Path) -> bool {
    let mut current = base.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return false;
        };
        current.push(name);
        if !fs::symlink_metadata(&current)
            .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
        {
            return false;
        }
    }
    true
}

/// Reads a small regular file below a user-controlled directory without
/// following symlinks in any component and without blocking on FIFOs.
fn read_below(base: &Path, relative: &Path) -> Option<Vec<u8>> {
    if !directory_below(base, relative.parent()?) {
        return None;
    }
    read_limited(&base.join(relative), SMALL_FILE_LIMIT, false).ok()
}

fn read_limited(path: &Path, limit: u64, follow: bool) -> std::io::Result<Vec<u8>> {
    let mut flags = libc::O_NONBLOCK | libc::O_CLOEXEC;
    if !follow {
        flags |= libc::O_NOFOLLOW;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds the safety limit",
        ));
    }
    Ok(bytes)
}

/// First line of a small descriptor file, restricted to a harmless character set.
fn token(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let value = text.lines().next()?.trim();
    (!value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "._-+ ()".contains(character)))
    .then(|| value.to_owned())
}

fn clean_text(value: &str) -> Option<String> {
    let value: String = value
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_NAME_LENGTH)
        .collect();
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

pub fn parse_os_release(text: &str) -> OsInfo {
    let mut info = OsInfo::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let slot = match key.trim() {
            "ID" => &mut info.id,
            "VERSION_ID" => &mut info.version_id,
            "PRETTY_NAME" => &mut info.pretty_name,
            _ => continue,
        };
        *slot = clean_text(&unquote(value.trim()));
    }
    info
}

fn unquote(value: &str) -> String {
    let quote = match value.chars().next() {
        Some(quote @ ('"' | '\'')) if value.len() >= 2 && value.ends_with(quote) => quote,
        _ => return value.to_owned(),
    };
    let inner = &value[1..value.len() - 1];
    if quote == '\'' {
        return inner.to_owned();
    }
    let mut result = String::with_capacity(inner.len());
    let mut characters = inner.chars();
    while let Some(character) = characters.next() {
        if character == '\\' {
            if let Some(next) = characters.next() {
                result.push(next);
            }
        } else {
            result.push(character);
        }
    }
    result
}

/// Returns (names, rejected line count, truncated).
fn parse_name_list(bytes: &[u8]) -> std::result::Result<(Vec<String>, usize, bool), String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "output is not UTF-8".to_owned())?;
    let mut names = Vec::new();
    let mut rejected = 0;
    let mut truncated = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.len() > MAX_NAME_LENGTH
            || line
                .chars()
                .any(|character| character.is_control() || character.is_whitespace())
        {
            rejected += 1;
            continue;
        }
        if names.len() == MAX_LIST_ENTRIES {
            truncated = true;
            break;
        }
        names.push(line.to_owned());
    }
    Ok((names, rejected, truncated))
}

/// One line of `/proc/self/mountinfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    /// `major:minor` of the mounted filesystem.
    pub device: String,
    /// Directory of the filesystem that is mounted (differs for bind mounts).
    pub root: PathBuf,
    pub target: PathBuf,
    pub mount_options: String,
    pub fstype: String,
    pub source: String,
    pub super_options: String,
}

impl MountEntry {
    /// Btrfs subvolume from the `subvol=` super option.
    pub fn subvolume(&self) -> Option<String> {
        if self.fstype != "btrfs" {
            return None;
        }
        self.super_options
            .split(',')
            .find_map(|option| option.strip_prefix("subvol="))
            .map(|value| String::from_utf8_lossy(&unescape(value.as_bytes())).into_owned())
    }

    /// Mount and filesystem options combined like `findmnt` shows them.
    pub fn options(&self) -> String {
        let mut seen = BTreeSet::new();
        let mut options = Vec::new();
        for option in self
            .mount_options
            .split(',')
            .chain(self.super_options.split(','))
        {
            if !option.is_empty() && seen.insert(option) {
                options.push(option);
            }
        }
        options.join(",")
    }

    /// Mounts with equal identity report the same `st_dev`, so Borg's
    /// `--one-file-system` does not treat the boundary between them as a new
    /// filesystem. Btrfs reports a distinct device for every subvolume.
    pub fn identity(&self) -> (String, Option<String>) {
        (self.device.clone(), self.subvolume())
    }

    /// True for a bind mount of a directory inside a filesystem or subvolume.
    pub fn is_bind(&self) -> bool {
        match self.subvolume() {
            Some(subvolume) => self.root != Path::new(&subvolume),
            None => self.root != Path::new("/"),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MountTable {
    pub entries: Vec<MountEntry>,
    pub skipped_lines: usize,
}

impl MountTable {
    /// The live table of this process's mount namespace.
    pub fn read_current() -> Result<Self> {
        Self::read(Path::new("/proc/self/mountinfo"))
    }

    pub fn read(path: &Path) -> Result<Self> {
        let bytes = read_limited(path, MOUNTINFO_LIMIT, true)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let table = Self::parse(&bytes);
        ensure!(
            !table.entries.is_empty(),
            "mount table {} contains no mounts",
            path.display()
        );
        Ok(table)
    }

    pub fn parse(bytes: &[u8]) -> Self {
        let mut table = Self::default();
        for line in bytes.split(|byte| *byte == b'\n') {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            if table.entries.len() == MAX_MOUNTS {
                table.skipped_lines += 1;
                continue;
            }
            match parse_mountinfo_line(line) {
                Some(entry) => table.entries.push(entry),
                None => table.skipped_lines += 1,
            }
        }
        table
    }

    /// Mounts that are reachable: a later mount on the same target hides earlier ones.
    pub fn visible(&self) -> Vec<&MountEntry> {
        let mut latest = std::collections::HashMap::new();
        for (position, entry) in self.entries.iter().enumerate() {
            latest.insert(entry.target.as_path(), position);
        }
        self.entries
            .iter()
            .enumerate()
            .filter(|(position, entry)| latest.get(entry.target.as_path()) == Some(position))
            .map(|(_, entry)| entry)
            .collect()
    }

    /// The visible mount that contains `path` (longest matching target).
    pub fn containing(&self, path: &Path) -> Option<&MountEntry> {
        self.visible()
            .into_iter()
            .filter(|entry| path.starts_with(&entry.target))
            .max_by_key(|entry| entry.target.components().count())
    }
}

fn parse_mountinfo_line(line: &[u8]) -> Option<MountEntry> {
    let fields: Vec<&[u8]> = line.split(|byte| *byte == b' ').collect();
    let separator = fields.iter().position(|field| *field == b"-")?;
    if separator < 6 || fields.len() < separator + 3 {
        return None;
    }
    let text = |field: &[u8]| std::str::from_utf8(field).ok().map(str::to_owned);
    std::str::from_utf8(fields[0]).ok()?.parse::<u64>().ok()?;
    std::str::from_utf8(fields[1]).ok()?.parse::<u64>().ok()?;
    let device = text(fields[2])?;
    if !device.contains(':') {
        return None;
    }
    let path = |field: &[u8]| -> Option<PathBuf> {
        let bytes = unescape(field);
        bytes
            .first()
            .is_some_and(|byte| *byte == b'/')
            .then(|| PathBuf::from(OsString::from_vec(bytes)))
    };
    Some(MountEntry {
        device,
        root: path(fields[3])?,
        target: path(fields[4])?,
        mount_options: text(fields[5])?,
        fstype: String::from_utf8_lossy(&unescape(fields[separator + 1])).into_owned(),
        source: String::from_utf8_lossy(&unescape(fields[separator + 2])).into_owned(),
        super_options: fields
            .get(separator + 3)
            .and_then(|field| text(field))
            .unwrap_or_default(),
    })
}

/// Decodes the kernel's octal escapes such as `\040` for a space.
fn unescape(field: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(field.len());
    let mut position = 0;
    while position < field.len() {
        if field[position] == b'\\'
            && position + 3 < field.len()
            && field[position + 1..position + 4]
                .iter()
                .all(|digit| (b'0'..=b'7').contains(digit))
        {
            let value = field[position + 1..position + 4]
                .iter()
                .fold(0u16, |value, digit| value * 8 + u16::from(digit - b'0'));
            if let Ok(byte) = u8::try_from(value) {
                output.push(byte);
                position += 4;
                continue;
            }
        }
        output.push(field[position]);
        position += 1;
    }
    output
}

/// Why a mount is not expected to be part of a backup.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum IgnoreReason {
    /// Kernel or memory-backed filesystem such as proc, sysfs or tmpfs.
    Pseudo,
    /// Runtime location such as /run, /dev or /tmp.
    Runtime,
    Network,
    Removable,
    Fuse,
    /// Container image layers and runtime mounts.
    Container,
    /// Read-only images such as squashfs snaps or ISO files.
    Image,
    /// Shared folders of a hypervisor.
    Virtual,
    /// Boxup's own state, cache, index or staging areas.
    Internal,
}

impl IgnoreReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pseudo => "pseudo",
            Self::Runtime => "runtime",
            Self::Network => "network",
            Self::Removable => "removable",
            Self::Fuse => "fuse",
            Self::Container => "container",
            Self::Image => "image",
            Self::Virtual => "virtual",
            Self::Internal => "internal",
        }
    }
}

const PSEUDO_FILESYSTEMS: &[&str] = &[
    "proc",
    "sysfs",
    "devtmpfs",
    "devpts",
    "tmpfs",
    "ramfs",
    "cgroup",
    "cgroup2",
    "securityfs",
    "debugfs",
    "tracefs",
    "pstore",
    "bpf",
    "mqueue",
    "hugetlbfs",
    "configfs",
    "fusectl",
    "autofs",
    "efivarfs",
    "binfmt_misc",
    "nsfs",
    "rpc_pipefs",
    "selinuxfs",
    "nfsd",
    "devfs",
    "usbfs",
];
const NETWORK_FILESYSTEMS: &[&str] = &[
    "nfs",
    "nfs4",
    "cifs",
    "smb3",
    "smbfs",
    "ceph",
    "glusterfs",
    "afs",
    "davfs",
    "ncpfs",
    "lustre",
    "fuse.sshfs",
    "fuse.rclone",
    "fuse.s3fs",
    "fuse.gcsfuse",
    "fuse.davfs2",
    "fuse.glusterfs",
    "fuse.cephfs",
];
const CONTAINER_FILESYSTEMS: &[&str] = &["overlay", "aufs", "shiftfs", "fuse.fuse-overlayfs"];
const IMAGE_FILESYSTEMS: &[&str] = &["squashfs", "iso9660", "udf", "erofs", "cramfs"];
const VIRTUAL_FILESYSTEMS: &[&str] = &["vboxsf", "virtiofs", "9p", "vmhgfs", "fuse.vmhgfs-fuse"];

/// Runtime locations whose mounts disappear with the session or boot.
/// Removable media below `/run/media` are not runtime state.
fn is_runtime_path(target: &Path) -> bool {
    !target.starts_with("/run/media")
        && ["/proc", "/sys", "/dev", "/run", "/tmp", "/var/tmp"]
            .iter()
            .any(|prefix| target.starts_with(prefix))
}

/// Classifies mounts that a backup should normally not contain. `None` means a
/// persistent local filesystem.
pub fn ignore_reason(entry: &MountEntry) -> Option<IgnoreReason> {
    let fstype = entry.fstype.as_str();
    let target = entry.target.as_path();
    let below = |prefix: &str| target.starts_with(prefix);
    if PSEUDO_FILESYSTEMS.contains(&fstype) {
        Some(IgnoreReason::Pseudo)
    } else if NETWORK_FILESYSTEMS.contains(&fstype) {
        Some(IgnoreReason::Network)
    } else if CONTAINER_FILESYSTEMS.contains(&fstype)
        || below("/var/lib/docker")
        || below("/var/lib/containers")
    {
        Some(IgnoreReason::Container)
    } else if IMAGE_FILESYSTEMS.contains(&fstype) {
        Some(IgnoreReason::Image)
    } else if VIRTUAL_FILESYSTEMS.contains(&fstype) {
        Some(IgnoreReason::Virtual)
    } else if fstype == "fuse" || fstype.starts_with("fuse.") {
        Some(IgnoreReason::Fuse)
    } else if below("/run/media") || below("/media") {
        Some(IgnoreReason::Removable)
    } else if is_runtime_path(target) {
        Some(IgnoreReason::Runtime)
    } else {
        None
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    pub(crate) const DESKTOP_MOUNTINFO: &str = "\
43 1 0:35 /@ / rw,relatime shared:1 - btrfs /dev/mapper/root rw,compress=zstd:3,ssd,space_cache=v2,subvolid=256,subvol=/@
40 43 0:7 / /dev rw,nosuid shared:2 - devtmpfs devtmpfs rw,size=16258636k,mode=755
45 43 0:25 / /sys rw,nosuid,nodev,noexec,relatime shared:5 - sysfs sysfs rw
51 43 0:24 / /proc rw,nosuid,nodev,noexec,relatime shared:11 - proc proc rw
52 43 0:28 / /run rw,nosuid,nodev shared:12 - tmpfs tmpfs rw,size=6555704k,mode=755
55 43 0:35 /@log /var/log rw,relatime shared:93 - btrfs /dev/mapper/root rw,compress=zstd:3,ssd,space_cache=v2,subvolid=258,subvol=/@log
59 43 0:35 /@pkg /var/cache/pacman/pkg rw,relatime shared:96 - btrfs /dev/mapper/root rw,compress=zstd:3,ssd,space_cache=v2,subvolid=259,subvol=/@pkg
41 43 0:35 /@home /home rw,relatime shared:99 - btrfs /dev/mapper/root rw,compress=zstd:3,ssd,space_cache=v2,subvolid=257,subvol=/@home
73 43 0:56 / /tmp rw,nosuid,nodev shared:175 - tmpfs tmpfs rw,size=16389256k
68 43 259:1 / /boot rw,relatime shared:170 - vfat /dev/nvme0n1p1 rw,fmask=0077,dmask=0077
612 52 0:84 / /run/user/1000/gvfs rw,nosuid,nodev,relatime shared:661 - fuse.gvfsd-fuse gvfsd-fuse rw,user_id=1000
737 52 8:1 / /run/media/alice/My\\040Disk rw,nosuid,nodev,relatime shared:691 - ntfs3 /dev/sda1 rw,uid=1000
";

    #[derive(Default)]
    pub(crate) struct FakeRunner {
        pub(crate) outcomes: HashMap<String, CommandOutcome>,
        pub(crate) calls: Mutex<Vec<String>>,
    }

    impl FakeRunner {
        fn with(mut self, command: &str, outcome: CommandOutcome) -> Self {
            self.outcomes.insert(command.to_owned(), outcome);
            self
        }
    }

    #[async_trait]
    impl CommandRunner for FakeRunner {
        async fn run(&self, program: &Path, args: &[&str]) -> CommandOutcome {
            let key = format!("{} {}", program.display(), args.join(" "));
            self.calls.lock().unwrap().push(key.clone());
            self.outcomes
                .get(&key)
                .cloned()
                .unwrap_or_else(|| CommandOutcome::Failed("unexpected command".into()))
        }
    }

    fn ok(stdout: &str) -> CommandOutcome {
        CommandOutcome::Exited {
            code: Some(0),
            stdout: stdout.as_bytes().to_vec(),
        }
    }

    fn write(root: &Path, relative: &str, content: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn fixture_root() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("usr/lib")).unwrap();
        fs::write(
            root.join("usr/lib/os-release"),
            "NAME=\"Arch Linux\"\nID=arch\nPRETTY_NAME=\"Arch \\\"Linux\\\"\"\n# VERSION_ID=1\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("etc")).unwrap();
        std::os::unix::fs::symlink("../usr/lib/os-release", root.join("etc/os-release")).unwrap();
        write(root, "proc/sys/kernel/osrelease", "6.17.1-arch1-1\n");
        write(root, "proc/self/mountinfo", DESKTOP_MOUNTINFO);
        temp
    }

    #[test]
    fn mountinfo_parser_decodes_btrfs_subvolumes_escapes_and_overmounts() {
        let mut text = DESKTOP_MOUNTINFO.to_owned();
        text.push_str("not a mount line\n");
        text.push_str(
            "90 41 0:35 /@home/alice/shared /srv/shared rw,relatime master:3 shared:7 - btrfs /dev/mapper/root rw,subvolid=257,subvol=/@home\n",
        );
        text.push_str("91 43 0:60 / /boot rw,relatime - ext4 /dev/sdb1 rw\n");
        let table = MountTable::parse(text.as_bytes());
        assert_eq!(table.skipped_lines, 1);
        let home = table
            .entries
            .iter()
            .find(|entry| entry.target == Path::new("/home"))
            .unwrap();
        assert_eq!(home.subvolume().as_deref(), Some("/@home"));
        assert!(!home.is_bind());
        assert_eq!(
            home.options(),
            "rw,relatime,compress=zstd:3,ssd,space_cache=v2,subvolid=257,subvol=/@home"
        );
        let removable = table
            .entries
            .iter()
            .find(|entry| entry.source == "/dev/sda1")
            .unwrap();
        assert_eq!(removable.target, Path::new("/run/media/alice/My Disk"));
        assert_eq!(ignore_reason(removable), Some(IgnoreReason::Removable));
        let shared = table
            .entries
            .iter()
            .find(|entry| entry.target == Path::new("/srv/shared"))
            .unwrap();
        assert!(shared.is_bind());
        assert_eq!(shared.identity(), home.identity());
        // The later /boot mount hides the earlier one.
        let boot = table.containing(Path::new("/boot/loader")).unwrap();
        assert_eq!(boot.fstype, "ext4");
        assert_eq!(
            table
                .visible()
                .iter()
                .filter(|entry| entry.target == Path::new("/boot"))
                .count(),
            1
        );
        assert_eq!(
            table.containing(Path::new("/home/alice")).unwrap().target,
            Path::new("/home")
        );
        assert_eq!(
            table.containing(Path::new("/etc")).unwrap().target,
            Path::new("/")
        );
    }

    #[test]
    fn mount_classification_ignores_pseudo_runtime_network_and_fuse() {
        let table = MountTable::parse(DESKTOP_MOUNTINFO.as_bytes());
        let reason = |target: &str| {
            ignore_reason(
                table
                    .entries
                    .iter()
                    .find(|entry| entry.target == Path::new(target))
                    .unwrap(),
            )
        };
        assert_eq!(reason("/proc"), Some(IgnoreReason::Pseudo));
        assert_eq!(reason("/tmp"), Some(IgnoreReason::Pseudo));
        assert_eq!(reason("/run/user/1000/gvfs"), Some(IgnoreReason::Fuse));
        assert_eq!(reason("/var/log"), None);
        assert_eq!(reason("/boot"), None);
        let nfs = MountTable::parse(
            b"1 0 0:90 / /mnt/nas rw - nfs4 nas:/export rw\n2 0 0:91 / /snap/core/1 ro - squashfs /dev/loop0 ro\n3 0 8:3 / /run/keys rw - ext4 /dev/sda3 rw\n",
        );
        let reasons: Vec<_> = nfs.entries.iter().map(ignore_reason).collect();
        assert_eq!(
            reasons,
            [
                Some(IgnoreReason::Network),
                Some(IgnoreReason::Image),
                Some(IgnoreReason::Runtime)
            ]
        );
        assert!(MountTable::parse(b"").entries.is_empty());
        assert_eq!(unescape(b"a\\134b\\0c\\"), b"a\\b\\0c\\");
    }

    #[tokio::test]
    async fn collects_pacman_flatpak_omarchy_and_mounts_from_fixtures() {
        let temp = fixture_root();
        let root = temp.path();
        write(root, "usr/bin/pacman", "");
        write(root, "usr/bin/flatpak", "");
        write(root, "usr/share/omarchy/version", "4.0.0.alpha\n");
        write(
            root,
            "home/alice/.local/state/omarchy/current/theme.name",
            "tokyo-night\n",
        );
        fs::create_dir_all(root.join("home/bob")).unwrap();
        let runner = FakeRunner::default()
            .with("/usr/bin/pacman -Qqen", ok("base\nlinux\n\nbad name\n"))
            .with(
                "/usr/bin/pacman -Qqem",
                CommandOutcome::Exited {
                    code: Some(1),
                    stdout: Vec::new(),
                },
            )
            .with(
                "/usr/bin/flatpak list --app --columns=application",
                ok("org.example.App\n"),
            );
        let inventory = Collector::new(root, &runner)
            .collect(&["/home".into(), "/etc".into()])
            .await;
        let os = inventory.os.as_ref().unwrap();
        assert_eq!(os.id.as_deref(), Some("arch"));
        assert_eq!(os.version_id, None);
        assert_eq!(os.pretty_name.as_deref(), Some("Arch \"Linux\""));
        assert_eq!(inventory.kernel.as_deref(), Some("6.17.1-arch1-1"));
        assert_eq!(inventory.packages.manager, Some(PackageManager::Pacman));
        assert_eq!(
            inventory.packages.explicit.as_deref(),
            Some(&["base".to_owned(), "linux".to_owned()][..])
        );
        assert_eq!(inventory.packages.foreign.as_deref(), Some(&[][..]));
        assert!(inventory.packages.notes[0].contains("ignored 1 invalid lines"));
        assert_eq!(
            inventory.flatpaks.as_deref(),
            Some(&["org.example.App".to_owned()][..])
        );
        assert_eq!(
            inventory.omarchy,
            Some(OmarchyInfo {
                version: Some("4.0.0.alpha".into()),
                theme: Some("tokyo-night".into())
            })
        );
        let mounts = inventory.mounts.as_ref().unwrap();
        let targets: Vec<_> = mounts.iter().map(|mount| mount.target.as_str()).collect();
        assert_eq!(
            targets,
            [
                "/",
                "/var/log",
                "/var/cache/pacman/pkg",
                "/home",
                "/boot",
                "/run/media/alice/My Disk"
            ]
        );
        assert_eq!(mounts[1].subvolume.as_deref(), Some("/@log"));
        assert_eq!(mounts[4].subvolume, None);

        let value = serde_json::to_value(&inventory).unwrap();
        let object = value.as_object().unwrap();
        let mut keys: Vec<_> = object.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "collected_at",
                "flatpaks",
                "kernel",
                "mounts",
                "notes",
                "omarchy",
                "os",
                "packages"
            ]
        );
        assert_eq!(value["packages"]["manager"], "pacman");
        assert!(
            chrono::DateTime::parse_from_rfc3339(value["collected_at"].as_str().unwrap()).is_ok()
        );
        assert_eq!(
            value["mounts"][1],
            serde_json::json!({
                "target": "/var/log",
                "source": "/dev/mapper/root",
                "fstype": "btrfs",
                "subvolume": "/@log",
                "options": "rw,relatime,compress=zstd:3,ssd,space_cache=v2,subvolid=258,subvol=/@log"
            })
        );
    }

    #[tokio::test]
    async fn failures_and_missing_tools_become_null_with_notes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, "usr/bin/pacman", "");
        write(root, "usr/bin/flatpak", "");
        let runner = FakeRunner::default()
            .with(
                "/usr/bin/pacman -Qqen",
                CommandOutcome::Failed("timed out after 20 seconds".into()),
            )
            .with(
                "/usr/bin/pacman -Qqem",
                CommandOutcome::Exited {
                    code: Some(1),
                    stdout: b"error: something\n".to_vec(),
                },
            )
            .with(
                "/usr/bin/flatpak list --app --columns=application",
                CommandOutcome::Exited {
                    code: None,
                    stdout: Vec::new(),
                },
            );
        let inventory = Collector::new(root, &runner)
            .collect(&["/home".into()])
            .await;
        assert_eq!(inventory.os, None);
        assert_eq!(inventory.kernel, None);
        assert_eq!(inventory.mounts, None);
        assert_eq!(inventory.omarchy, None);
        assert_eq!(inventory.flatpaks, None);
        assert_eq!(inventory.packages.manager, Some(PackageManager::Pacman));
        assert_eq!(inventory.packages.explicit, None);
        assert_eq!(inventory.packages.foreign, None);
        assert!(inventory.packages.notes[0].contains("timed out"));
        assert!(inventory.packages.notes[1].contains("exit status 1"));
        assert!(
            inventory
                .notes
                .iter()
                .any(|note| note.contains("terminated by a signal"))
        );
        assert!(
            inventory
                .notes
                .iter()
                .any(|note| note.contains("os-release"))
        );
        assert!(
            inventory
                .notes
                .iter()
                .any(|note| note.contains("mount table"))
        );

        // Debian-style systems report manual packages without a foreign list.
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "usr/bin/apt-mark", "");
        let runner = FakeRunner::default().with("/usr/bin/apt-mark showmanual", ok("bash\nsudo\n"));
        let inventory = Collector::new(temp.path(), &runner).collect(&[]).await;
        assert_eq!(inventory.packages.manager, Some(PackageManager::Dpkg));
        assert_eq!(inventory.packages.explicit.unwrap(), ["bash", "sudo"]);
        assert_eq!(inventory.packages.foreign.unwrap(), Vec::<String>::new());
        assert_eq!(inventory.flatpaks, None);
        assert!(runner.calls.lock().unwrap().len() == 1);

        // Without any supported package manager nothing is executed.
        let temp = tempfile::tempdir().unwrap();
        let runner = FakeRunner::default();
        let inventory = Collector::new(temp.path(), &runner).collect(&[]).await;
        assert_eq!(inventory.packages.manager, None);
        assert_eq!(inventory.packages.explicit, None);
        assert_eq!(inventory.packages.notes.len(), 1);
        assert!(runner.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn omarchy_detection_never_follows_user_symlinks_or_guesses_users() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let runner = FakeRunner::default();
        let collector = Collector::new(root, &runner);
        let secret = root.join("secret");
        fs::write(&secret, "root-only-secret\n").unwrap();
        fs::create_dir_all(root.join("home/alice/.local/state/omarchy/current")).unwrap();
        std::os::unix::fs::symlink(
            &secret,
            root.join("home/alice/.local/state/omarchy/current/theme.name"),
        )
        .unwrap();
        // Legacy layout: current/theme is a link whose name is read, not followed.
        fs::create_dir_all(root.join("home/alice/.config/omarchy/current")).unwrap();
        std::os::unix::fs::symlink(
            "/home/alice/.config/omarchy/themes/catppuccin",
            root.join("home/alice/.config/omarchy/current/theme"),
        )
        .unwrap();
        let mut notes = Vec::new();
        let info = collector
            .omarchy(&["/home/alice/Documents".into()], &mut notes)
            .unwrap();
        assert_eq!(info.theme.as_deref(), Some("catppuccin"));
        assert_eq!(info.version, None);

        // A symlinked state directory is not traversed.
        fs::remove_dir_all(root.join("home/alice/.config")).unwrap();
        fs::remove_dir_all(root.join("home/alice/.local/state/omarchy")).unwrap();
        fs::create_dir_all(root.join("elsewhere/current")).unwrap();
        fs::write(root.join("elsewhere/current/theme.name"), "leaked\n").unwrap();
        std::os::unix::fs::symlink(
            root.join("elsewhere"),
            root.join("home/alice/.local/state/omarchy"),
        )
        .unwrap();
        assert_eq!(collector.omarchy(&["/home".into()], &mut notes), None);

        // Sources outside /home do not select any user.
        fs::remove_file(root.join("home/alice/.local/state/omarchy")).unwrap();
        fs::create_dir_all(root.join("home/alice/.config/omarchy")).unwrap();
        assert_eq!(collector.omarchy(&["/etc".into()], &mut notes), None);

        // Several Omarchy users make the theme ambiguous.
        fs::create_dir_all(root.join("home/bob/.config/omarchy")).unwrap();
        write(root, "usr/share/omarchy/version", "3.1.0\n");
        let info = collector.omarchy(&["/".into()], &mut notes).unwrap();
        assert_eq!(info.version.as_deref(), Some("3.1.0"));
        assert_eq!(info.theme, None);
        assert!(notes.iter().any(|note| note.contains("several")));
    }

    #[tokio::test]
    async fn real_runner_enforces_timeout_and_reports_exit_codes() {
        let runner = SystemCommandRunner {
            timeout: Duration::from_millis(200),
        };
        let started = std::time::Instant::now();
        let outcome = runner.run(Path::new("/usr/bin/sleep"), &["30"]).await;
        assert!(matches!(outcome, CommandOutcome::Failed(reason) if reason.contains("timed out")));
        assert!(started.elapsed() < Duration::from_secs(5));
        let outcome = runner.run(Path::new("/usr/bin/false"), &[]).await;
        assert_eq!(
            outcome,
            CommandOutcome::Exited {
                code: Some(1),
                stdout: Vec::new()
            }
        );
        let outcome = runner
            .run(Path::new("/nonexistent/boxup-test-program"), &[])
            .await;
        assert!(
            matches!(outcome, CommandOutcome::Failed(reason) if reason.contains("could not start"))
        );
    }
}
