//! Package lists recorded in archived inventories, compared with this system.
//!
//! Boxup never installs packages. `diff` reports what an archived system had
//! that this one lacks, and the optional script only lists commands that the
//! user reviews and runs. Every name is validated against a strict character
//! set before it is written into the script; other names are skipped.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use nix::fcntl::{OFlag, openat};
use nix::sys::stat::Mode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncReadExt;

use crate::backend::Backend;
use crate::config::{Config, validate_id};
use crate::restore::replace::HomeBinding;
use crate::restore::{create_directory_all_no_follow, open_directory_no_follow};

/// Directory below the profile state directory with per-archive inventories.
pub const INVENTORY_DIR: &str = "inventory";
const MAX_INVENTORY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_NAMES: usize = 200_000;
const MAX_NAME_BYTES: usize = 255;
const MAX_QUERY_OUTPUT: u64 = 16 * 1024 * 1024;
const QUERY_TIMEOUT: Duration = Duration::from_secs(120);
const PACMAN: &str = "/usr/bin/pacman";
const APT_MARK: &str = "/usr/bin/apt-mark";
const FLATPAK: &str = "/usr/bin/flatpak";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PackageManager {
    Pacman,
    Dpkg,
}

impl PackageManager {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pacman => "pacman",
            Self::Dpkg => "dpkg",
        }
    }
}

/// Where the archived inventory was read from.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InventorySource {
    /// The local copy below the profile state directory.
    Local,
    /// A live-validated copy extracted from the archive.
    Archive,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecordedPackages {
    pub manager: Option<PackageManager>,
    pub explicit: Vec<String>,
    pub foreign: Vec<String>,
}

/// Package lists of one archive. The fixed root helper prints this as JSON
/// for system profiles; the caller treats it as untrusted input.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchivedPackages {
    pub archive: String,
    pub source: InventorySource,
    /// `None` when the inventory predates package lists.
    pub packages: Option<RecordedPackages>,
    /// `None` when no Flatpak list was recorded.
    pub flatpaks: Option<Vec<String>>,
}

/// Extract `system.packages` and `system.flatpaks` from an inventory. Older
/// inventories without them yield `None` instead of an error.
pub fn parse_inventory(
    archive: &str,
    source: InventorySource,
    bytes: &[u8],
) -> Result<ArchivedPackages> {
    let value: Value =
        serde_json::from_slice(bytes).context("the archived inventory is not valid JSON")?;
    ensure!(
        value.is_object(),
        "the archived inventory is not a JSON object"
    );
    let system = value.get("system").filter(|system| !system.is_null());
    let packages = system
        .and_then(|system| system.get("packages"))
        .filter(|packages| !packages.is_null())
        .map(|packages| -> Result<RecordedPackages> {
            ensure!(
                packages.is_object(),
                "the archived package list is malformed"
            );
            let manager = match packages.get("manager") {
                Some(Value::String(name)) if name == "pacman" => Some(PackageManager::Pacman),
                Some(Value::String(name)) if name == "dpkg" => Some(PackageManager::Dpkg),
                _ => None,
            };
            Ok(RecordedPackages {
                manager,
                explicit: string_list(packages.get("explicit"))?,
                foreign: string_list(packages.get("foreign"))?,
            })
        })
        .transpose()?;
    let flatpaks = system
        .and_then(|system| system.get("flatpaks"))
        .filter(|flatpaks| !flatpaks.is_null())
        .map(flatpak_list)
        .transpose()?;
    Ok(ArchivedPackages {
        archive: archive.to_owned(),
        source,
        packages,
        flatpaks,
    })
}

fn string_list(value: Option<&Value>) -> Result<Vec<String>> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let items = value
        .as_array()
        .context("the archived package list is malformed")?;
    ensure!(
        items.len() <= MAX_NAMES,
        "the archived package list is too long"
    );
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .context("the archived package list contains a non-string entry")
        })
        .collect()
}

/// Flatpak entries are application IDs, or objects with `application`, `id`
/// or `ref` (`app/ID/ARCH/BRANCH`).
fn flatpak_list(value: &Value) -> Result<Vec<String>> {
    let items = value
        .as_array()
        .context("the archived Flatpak list is malformed")?;
    ensure!(
        items.len() <= MAX_NAMES,
        "the archived Flatpak list is too long"
    );
    Ok(items
        .iter()
        .filter_map(|item| match item {
            Value::String(id) => Some(id.clone()),
            Value::Object(fields) => ["application", "id"]
                .iter()
                .find_map(|key| fields.get(*key).and_then(Value::as_str))
                .map(str::to_owned)
                .or_else(|| {
                    fields
                        .get("ref")
                        .and_then(Value::as_str)
                        .and_then(|reference| reference.split('/').nth(1))
                        .map(str::to_owned)
                }),
            _ => None,
        })
        .collect())
}

/// `STATE/inventory/ARCHIVE.json`; also the archive path of the inventory.
pub fn inventory_path(config: &Config, archive: &str) -> Result<PathBuf> {
    validate_id("snapshot", archive)?;
    Ok(config
        .backup
        .state_dir
        .join(INVENTORY_DIR)
        .join(format!("{archive}.json")))
}

/// Read the local inventory copy, if it is still present.
pub fn read_local_inventory(config: &Config, archive: &str) -> Result<Option<Vec<u8>>> {
    let path = inventory_path(config, archive)?;
    let directory = path.parent().context("inventory path has no parent")?;
    let directory = match open_directory_no_follow(directory) {
        Ok(directory) => directory,
        Err(error)
            if error
                .chain()
                .filter_map(|cause| cause.downcast_ref::<nix::errno::Errno>())
                .any(|errno| *errno == nix::errno::Errno::ENOENT) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let name = path.file_name().context("inventory path has no name")?;
    let file = match openat(
        &directory,
        name,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        Mode::empty(),
    ) {
        Ok(descriptor) => File::from(descriptor),
        Err(nix::errno::Errno::ENOENT) => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("unusable inventory {}", path.display()));
        }
    };
    read_bounded(file, &path).map(Some)
}

fn read_bounded(file: File, path: &Path) -> Result<Vec<u8>> {
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_INVENTORY_BYTES,
        "inventory {} is not a bounded regular file",
        path.display()
    );
    let mut bytes = Vec::new();
    file.take(MAX_INVENTORY_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_INVENTORY_BYTES,
        "inventory {} is too large",
        path.display()
    );
    Ok(bytes)
}

/// Archived package lists of `archive`: the local inventory copy when it is
/// still kept, otherwise a live-validated copy restored from the archive into
/// a private directory beside the restore staging area.
pub async fn load_archived<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    archive: &str,
) -> Result<ArchivedPackages> {
    if let Some(bytes) = read_local_inventory(config, archive)? {
        return parse_inventory(archive, InventorySource::Local, &bytes);
    }
    backend.preflight().await?;
    let bytes = fetch_archived_inventory(backend, config, archive).await?;
    parse_inventory(archive, InventorySource::Archive, &bytes)
}

async fn fetch_archived_inventory<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    archive: &str,
) -> Result<Vec<u8>> {
    let inventory = inventory_path(config, archive)?;
    let selection = inventory
        .strip_prefix("/")?
        .to_str()
        .context("inventory path is not UTF-8")?
        .to_owned();
    create_directory_all_no_follow(&config.restore.staging_dir, Mode::from_bits_truncate(0o700))?;
    // A sibling of the staging directory shares its filesystem, so the
    // normal restore can publish with one rename, and it is not a protected
    // restore target. The directory is private and removed on drop.
    let parent = config
        .restore
        .staging_dir
        .parent()
        .context("restore staging has no parent")?;
    let work = tempfile::Builder::new()
        .prefix(".boxup-packages-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    let target = work.path().join("inventory");
    crate::restore::restore(
        backend,
        config,
        archive,
        std::slice::from_ref(&selection),
        &target,
    )
    .await
    .context("the inventory could not be restored from the archive")?;
    let path = target.join(&selection);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&path)
        .context("the restored inventory is unavailable")?;
    read_bounded(file, &path)
}

/// Packages of the running system, queried as the calling user.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CurrentPackages {
    pub manager: Option<PackageManager>,
    /// Explicitly installed packages (pacman `-Qqe`, `apt-mark showmanual`).
    pub explicit: BTreeSet<String>,
    /// Packages not from a configured repository (pacman `-Qqm`).
    pub foreign: BTreeSet<String>,
    /// Every installed package.
    pub installed: BTreeSet<String>,
    /// Installed Flatpak applications; `None` when Flatpak is unavailable.
    pub flatpaks: Option<BTreeSet<String>>,
    pub notes: Vec<String>,
}

/// Query pacman or apt, and Flatpak, without a shell. `home` lets Flatpak
/// find per-user installations.
pub async fn query_current(home: Option<&Path>) -> Result<CurrentPackages> {
    let mut current = CurrentPackages::default();
    if Path::new(PACMAN).is_file() {
        current.manager = Some(PackageManager::Pacman);
        current.installed = query_lines(PACMAN, &["-Qq"], None).await?;
        current.explicit = query_lines(PACMAN, &["-Qqe"], None).await?;
        current.foreign = query_lines(PACMAN, &["-Qqm"], None).await?;
    } else if Path::new(APT_MARK).is_file() {
        current.manager = Some(PackageManager::Dpkg);
        current.explicit = query_lines(APT_MARK, &["showmanual"], None).await?;
        current.installed = query_lines(APT_MARK, &["showauto"], None).await?;
        current.installed.extend(current.explicit.iter().cloned());
    }
    if Path::new(FLATPAK).is_file() {
        match query_lines(FLATPAK, &["list", "--app", "--columns=application"], home).await {
            Ok(applications) => current.flatpaks = Some(applications),
            Err(error) => {
                tracing::warn!("Flatpak applications could not be listed: {error:#}");
                current
                    .notes
                    .push("Flatpak applications could not be listed on this system.".into());
            }
        }
    }
    Ok(current)
}

/// Run a fixed query and collect its non-empty output lines. pacman exits
/// with status 1 when a filter matches nothing; that is an empty result.
async fn query_lines(
    program: &str,
    args: &[&str],
    home: Option<&Path>,
) -> Result<BTreeSet<String>> {
    let mut command = tokio::process::Command::new(program);
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(home) = home {
        command.env("HOME", home);
        if let Some(data) =
            std::env::var_os("XDG_DATA_HOME").filter(|value| Path::new(value).is_absolute())
        {
            command.env("XDG_DATA_HOME", data);
        }
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to run {program}"))?;
    let mut stdout = child.stdout.take().context("query output is unavailable")?;
    let run = async {
        let mut output = Vec::new();
        (&mut stdout)
            .take(MAX_QUERY_OUTPUT + 1)
            .read_to_end(&mut output)
            .await?;
        // A child still writing would otherwise block until the timeout.
        if output.len() as u64 > MAX_QUERY_OUTPUT {
            let _ = child.kill().await;
            anyhow::bail!("{program} returned too much output");
        }
        let status = child.wait().await?;
        anyhow::Ok((status, output))
    };
    let (status, output) = tokio::time::timeout(QUERY_TIMEOUT, run)
        .await
        .with_context(|| format!("{program} did not answer in time"))??;
    ensure!(
        output.len() as u64 <= MAX_QUERY_OUTPUT,
        "{program} returned too much output"
    );
    ensure!(
        status.success() || (status.code() == Some(1) && output.is_empty()),
        "{program} failed with {status}"
    );
    let text =
        String::from_utf8(output).with_context(|| format!("{program} output is not UTF-8"))?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Accept only names that are safe to place unquoted in a shell script.
/// pacman: letters, digits and `@._+-`, not starting with `-` or `.`.
/// dpkg: lowercase letters, digits and `+.-`, starting alphanumeric, with an
/// optional `:ARCH` qualifier.
pub fn valid_package_name(manager: Option<PackageManager>, name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_NAME_BYTES {
        return false;
    }
    let bytes = name.as_bytes();
    match manager {
        Some(PackageManager::Dpkg) => {
            let (package, architecture) = match name.split_once(':') {
                Some((package, architecture)) => (package, Some(architecture)),
                None => (name, None),
            };
            package.len() >= 2
                && package
                    .as_bytes()
                    .first()
                    .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
                && package.bytes().all(|byte| {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"+.-".contains(&byte)
                })
                && architecture.is_none_or(|architecture| {
                    !architecture.is_empty()
                        && architecture.bytes().all(|byte| {
                            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                        })
                })
        }
        _ => {
            !matches!(bytes[0], b'-' | b'.')
                && bytes
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"@._+-".contains(byte))
        }
    }
}

/// Reverse-DNS application IDs with at least three elements of letters,
/// digits, `_` and `-`, none starting with a digit or `-`.
pub fn valid_flatpak_id(id: &str) -> bool {
    let elements: Vec<&str> = id.split('.').collect();
    id.len() <= MAX_NAME_BYTES
        && elements.len() >= 3
        && elements.iter().all(|element| {
            element
                .as_bytes()
                .first()
                .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
                && element
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct SetDiff {
    /// Recorded in the archive, absent here.
    pub missing: Vec<String>,
    /// Explicitly installed here, not recorded in the archive.
    pub extra: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PackageDiff {
    pub host: String,
    pub archive: String,
    pub source: InventorySource,
    pub archived_manager: Option<PackageManager>,
    pub current_manager: Option<PackageManager>,
    pub packages_recorded: bool,
    /// Repository packages.
    pub native: SetDiff,
    /// Foreign packages, such as AUR packages.
    pub foreign: SetDiff,
    /// `None` when the archive recorded no Flatpak list.
    pub flatpaks: Option<SetDiff>,
    pub flatpak_available: bool,
    /// Recorded names rejected by validation, escaped for display.
    pub skipped: Vec<String>,
    pub notes: Vec<String>,
}

impl PackageDiff {
    pub fn is_empty(&self) -> bool {
        self.native.missing.is_empty()
            && self.foreign.missing.is_empty()
            && self
                .flatpaks
                .as_ref()
                .is_none_or(|flatpaks| flatpaks.missing.is_empty())
    }

    /// Whether repository packages can be installed with this system's
    /// package manager under their recorded names.
    pub fn same_manager(&self) -> bool {
        self.current_manager.is_some()
            && self
                .archived_manager
                .is_none_or(|manager| Some(manager) == self.current_manager)
    }
}

/// Compare recorded package lists with this system.
pub fn diff_packages(
    host: &str,
    archived: &ArchivedPackages,
    current: &CurrentPackages,
) -> PackageDiff {
    let archived_manager = archived
        .packages
        .as_ref()
        .and_then(|packages| packages.manager);
    let rules = archived_manager.or(current.manager);
    let mut skipped = BTreeSet::new();
    let mut accept = |names: &[String], valid: &dyn Fn(&str) -> bool| -> BTreeSet<String> {
        names
            .iter()
            .filter(|name| {
                let ok = valid(name);
                if !ok {
                    skipped.insert(escape(name));
                }
                ok
            })
            .cloned()
            .collect()
    };
    let package_rule = |name: &str| valid_package_name(rules, name);
    let (explicit, foreign) = match &archived.packages {
        Some(packages) => (
            accept(&packages.explicit, &package_rule),
            accept(&packages.foreign, &package_rule),
        ),
        None => (BTreeSet::new(), BTreeSet::new()),
    };
    let recorded_flatpaks = archived
        .flatpaks
        .as_ref()
        .map(|flatpaks| accept(flatpaks, &valid_flatpak_id));

    let mut notes = Vec::new();
    let mut native = SetDiff::default();
    let mut foreign_diff = SetDiff::default();
    if archived.packages.is_some() {
        let recorded: BTreeSet<&String> = explicit.union(&foreign).collect();
        native.missing = explicit
            .difference(&foreign)
            .filter(|name| !current.installed.contains(*name))
            .cloned()
            .collect();
        foreign_diff.missing = foreign
            .iter()
            .filter(|name| !current.installed.contains(*name))
            .cloned()
            .collect();
        for name in &current.explicit {
            if recorded.contains(name) || !valid_package_name(current.manager, name) {
                continue;
            }
            if current.foreign.contains(name) {
                foreign_diff.extra.push(name.clone());
            } else {
                native.extra.push(name.clone());
            }
        }
    } else {
        notes.push(
            "This archive's inventory has no package list; it was created before Boxup recorded packages."
                .into(),
        );
    }
    match (archived_manager, current.manager) {
        (Some(archived), Some(current)) if archived != current => notes.push(format!(
            "The archive was recorded with {}, but this system uses {}; package names may differ.",
            archived.as_str(),
            current.as_str()
        )),
        (_, None) => notes
            .push("No supported package manager (pacman or apt) was found on this system.".into()),
        _ => {}
    }
    let flatpaks = recorded_flatpaks.map(|recorded| {
        let installed = current.flatpaks.clone().unwrap_or_default();
        SetDiff {
            missing: recorded.difference(&installed).cloned().collect(),
            extra: installed
                .iter()
                .filter(|id| !recorded.contains(*id) && valid_flatpak_id(id))
                .cloned()
                .collect(),
        }
    });
    if flatpaks.is_some() && current.flatpaks.is_none() {
        notes.push("Flatpak is not available on this system.".into());
    }
    notes.extend(current.notes.iter().cloned());
    if !skipped.is_empty() {
        notes.push(format!(
            "{} recorded names were skipped because they contain unexpected characters.",
            skipped.len()
        ));
    }
    PackageDiff {
        host: host.to_owned(),
        archive: archived.archive.clone(),
        source: archived.source,
        archived_manager,
        current_manager: current.manager,
        packages_recorded: archived.packages.is_some(),
        native,
        foreign: foreign_diff,
        flatpaks,
        flatpak_available: current.flatpaks.is_some(),
        skipped: skipped.into_iter().collect(),
        notes,
    }
}

fn escape(name: &str) -> String {
    name.chars().take(80).flat_map(char::escape_debug).collect()
}

/// A shell script the user reviews and runs. Boxup never executes it.
pub fn render_script(diff: &PackageDiff, generated_at: DateTime<Utc>) -> Result<String> {
    let package_rule = diff.archived_manager.or(diff.current_manager);
    for name in diff.native.missing.iter().chain(&diff.foreign.missing) {
        ensure!(
            valid_package_name(package_rule, name),
            "refusing to write an unvalidated package name"
        );
    }
    let flatpaks = diff
        .flatpaks
        .as_ref()
        .map(|flatpaks| flatpaks.missing.as_slice())
        .unwrap_or_default();
    for id in flatpaks {
        ensure!(
            valid_flatpak_id(id),
            "refusing to write an unvalidated Flatpak ID"
        );
    }
    validate_id("host", &diff.host)?;
    validate_id("snapshot", &diff.archive)?;

    let mut script = format!(
        "#!/bin/sh\n\
         # Boxup package plan for host {host}, archive {archive}.\n\
         # Generated by Boxup {version} at {time}.\n\
         #\n\
         # Boxup never installs packages. Review every command below, delete what\n\
         # you do not want, and run the rest yourself, for example with: sh FILE\n\
         set -eu\n",
        host = diff.host,
        archive = diff.archive,
        version = env!("CARGO_PKG_VERSION"),
        time = generated_at.format("%Y-%m-%dT%H:%M:%SZ"),
    );
    if !diff.packages_recorded {
        script.push_str(
            "\n# This archive's inventory has no package list; it predates package inventories.\n",
        );
    }
    if !diff.native.missing.is_empty() {
        let count = diff.native.missing.len();
        match (diff.same_manager(), diff.current_manager) {
            (true, Some(PackageManager::Pacman)) => {
                script.push_str(&format!(
                    "\n# Repository packages missing on this system ({count}).\n"
                ));
                push_command(&mut script, "sudo pacman -S --needed", &diff.native.missing);
            }
            (true, Some(PackageManager::Dpkg)) => {
                script.push_str(&format!(
                    "\n# Repository packages missing on this system ({count}).\n"
                ));
                push_command(&mut script, "sudo apt-get install", &diff.native.missing);
            }
            _ => {
                let recorded = diff
                    .archived_manager
                    .map_or("an unknown package manager", PackageManager::as_str);
                script.push_str(&format!(
                    "\n# Repository packages recorded with {recorded} ({count}). They cannot be\n\
                     # installed with this system's package manager under the same names,\n\
                     # so they are listed for reference only:\n"
                ));
                push_comment(&mut script, &diff.native.missing);
            }
        }
    }
    if !diff.foreign.missing.is_empty() {
        script.push_str(&format!(
            "\n# AUR and other foreign packages missing on this system ({}).\n\
             # Boxup does not install them. Review each PKGBUILD and install the ones\n\
             # you still need with your AUR helper:\n",
            diff.foreign.missing.len()
        ));
        push_comment(&mut script, &diff.foreign.missing);
    }
    if !flatpaks.is_empty() {
        script.push_str(&format!(
            "\n# Flatpak applications missing on this system ({}).\n",
            flatpaks.len()
        ));
        if diff.flatpak_available {
            push_command(&mut script, "flatpak install", flatpaks);
        } else {
            script.push_str("# Flatpak is not installed here; install it first, then run:\n");
            script.push_str("# flatpak install");
            for id in flatpaks {
                script.push(' ');
                script.push_str(id);
            }
            script.push('\n');
        }
    }
    let extra: Vec<&String> = diff
        .native
        .extra
        .iter()
        .chain(&diff.foreign.extra)
        .collect();
    if !extra.is_empty() {
        script.push_str(&format!(
            "\n# Installed explicitly here but not recorded in the archive ({}), for reference:\n",
            extra.len()
        ));
        for name in extra {
            script.push_str("#   ");
            script.push_str(name);
            script.push('\n');
        }
    }
    if !diff.skipped.is_empty() {
        script.push_str(&format!(
            "\n# {} recorded names were skipped because they contain unexpected characters.\n",
            diff.skipped.len()
        ));
    }
    if diff.is_empty() {
        script.push_str("\n# Nothing recorded in the archive is missing on this system.\n");
    }
    Ok(script)
}

fn push_command(script: &mut String, command: &str, names: &[String]) {
    script.push_str(command);
    for name in names {
        script.push_str(" \\\n  ");
        script.push_str(name);
    }
    script.push('\n');
}

fn push_comment(script: &mut String, names: &[String]) {
    for name in names {
        script.push_str("#   ");
        script.push_str(name);
        script.push('\n');
    }
}

/// Write `~/Restored/Boxup/HOST/packages-ARCHIVE.sh` with mode 0600. Parent
/// directories are created privately without following links; an existing
/// file or symlink is never replaced.
pub fn write_script(
    home: &HomeBinding,
    host: &str,
    archive: &str,
    content: &str,
) -> Result<PathBuf> {
    validate_id("snapshot", archive)?;
    let directory = home.prepare_restored_root(host)?;
    let path = directory.join(format!("packages-{archive}.sh"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .with_context(|| format!("refusing to replace {}", path.display()))?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    Ok(path)
}

/// Human-readable summary for the CLI. Contains only validated or escaped names.
pub fn render_text(diff: &PackageDiff) -> String {
    let mut text = format!(
        "Archive: {} (inventory: {})\n",
        diff.archive,
        match diff.source {
            InventorySource::Local => "local copy",
            InventorySource::Archive => "read from the archive",
        }
    );
    text.push_str(&format!(
        "Package manager: archived {}, this system {}\n",
        diff.archived_manager
            .map_or("unknown", PackageManager::as_str),
        diff.current_manager.map_or("none", PackageManager::as_str)
    ));
    let mut section = |title: &str, names: &[String]| {
        if names.is_empty() {
            return;
        }
        text.push_str(&format!("{title} ({}):\n", names.len()));
        for name in names {
            text.push_str("  ");
            text.push_str(name);
            text.push('\n');
        }
    };
    section("Missing repository packages", &diff.native.missing);
    section("Missing AUR/foreign packages", &diff.foreign.missing);
    if let Some(flatpaks) = &diff.flatpaks {
        section("Missing Flatpak applications", &flatpaks.missing);
    }
    section("Installed here but not archived", &diff.native.extra);
    section(
        "Foreign packages installed here but not archived",
        &diff.foreign.extra,
    );
    if let Some(flatpaks) = &diff.flatpaks {
        section(
            "Flatpak applications installed here but not archived",
            &flatpaks.extra,
        );
    }
    section("Skipped recorded names", &diff.skipped);
    if diff.packages_recorded && diff.is_empty() {
        text.push_str("Nothing recorded in the archive is missing on this system.\n");
    }
    for note in &diff.notes {
        text.push_str("Note: ");
        text.push_str(note);
        text.push('\n');
    }
    text
}

#[cfg(test)]
mod tests;
