//! Encrypted recovery bundles.
//!
//! A bundle collects what a fresh system needs to reconnect to an existing
//! repository: the exact profile, its credential files, the pinned
//! known_hosts file, a fresh repokey export and the latest local inventory,
//! plus a manifest with per-file SHA-256 hashes. The files are collected in a
//! private work directory on disk, archived with `tar` and streamed into
//! `age` for at least two independent public recipients.
//!
//! Secrets never appear in argv, logs or output: only file paths are passed to
//! subprocesses, and reports list item names, sizes and hashes. Work
//! directories are overwritten and removed on success and on failure.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use nix::fcntl::{OFlag, openat};
use nix::sys::stat::{Mode, fchmod};
use nix::unistd::{Gid, Uid, fchown};
use serde::{Deserialize, Serialize};

use crate::backend::Backend;
use crate::config::{Config, validate_absolute, validate_id};
use crate::domain::utc_now;
use crate::jobs::{LocalLock, LockMode};
use crate::restore::{
    create_directory_all_no_follow, ensure_no_symlink_components, open_directory_no_follow,
};

/// Record of the most recent bundle, below the profile state directory.
pub const MARKER_FILE: &str = "recovery-bundle.json";
pub const MANIFEST_FILE: &str = "MANIFEST.json";
pub const MANIFEST_FORMAT: &str = "boxup-recovery-bundle";
pub const MANIFEST_VERSION: u32 = 1;
/// Independent recipients required for every bundle.
pub const MIN_RECIPIENTS: usize = 2;

pub(crate) const WORK_DIR: &str = "recovery-work";
const AGE: &str = "/usr/bin/age";
const TAR: &str = "/usr/bin/tar";
const SHA256SUM: &str = "/usr/bin/sha256sum";
const SAFE_PATH: &str = "/usr/bin:/bin";
const MAX_RECIPIENTS_FILE_BYTES: u64 = 64 * 1024;
const MAX_RECIPIENTS: usize = 64;
const MAX_RECIPIENT_BYTES: usize = 16 * 1024;
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_MARKER_BYTES: u64 = 64 * 1024;
/// Upper bound of the decrypted archive accepted by `verify`.
const MAX_ARCHIVE_BYTES: u64 = 192 * 1024 * 1024;
/// Upper bound of the encrypted bundle accepted by `verify`.
const MAX_BUNDLE_BYTES: u64 = 256 * 1024 * 1024;

/// One file inside a bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemRole {
    Profile,
    Passphrase,
    RoutineSshKey,
    MaintenanceSshKey,
    KnownHosts,
    Repokey,
    Inventory,
}

impl ItemRole {
    pub const ALL: [Self; 7] = [
        Self::Profile,
        Self::Passphrase,
        Self::RoutineSshKey,
        Self::MaintenanceSshKey,
        Self::KnownHosts,
        Self::Repokey,
        Self::Inventory,
    ];

    /// Fixed, flat file name inside the bundle archive.
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Profile => "profile.toml",
            Self::Passphrase => "passphrase",
            Self::RoutineSshKey => "routine_ssh_key",
            Self::MaintenanceSshKey => "maintenance_ssh_key",
            Self::KnownHosts => "known_hosts",
            Self::Repokey => "repokey",
            Self::Inventory => "inventory.json",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Profile => "profile",
            Self::Passphrase => "Borg passphrase",
            Self::RoutineSshKey => "routine SSH key",
            Self::MaintenanceSshKey => "maintenance SSH key",
            Self::KnownHosts => "pinned known_hosts",
            Self::Repokey => "repokey export",
            Self::Inventory => "inventory",
        }
    }

    fn from_file_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|role| role.file_name() == name)
    }

    fn max_bytes(self) -> u64 {
        match self {
            Self::Passphrase | Self::RoutineSshKey | Self::MaintenanceSshKey => 64 * 1024,
            Self::Profile | Self::KnownHosts => 1024 * 1024,
            Self::Repokey => 16 * 1024 * 1024,
            Self::Inventory => 64 * 1024 * 1024,
        }
    }
}

/// `MANIFEST.json`, the first member of every bundle archive.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BundleManifest {
    pub format: String,
    pub version: u32,
    pub boxup_version: String,
    pub host_id: String,
    pub created_at: DateTime<Utc>,
    pub repository_location: String,
    /// Location of the profile on the system that created the bundle.
    pub profile_path: PathBuf,
    pub files: Vec<ManifestFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestFile {
    pub name: String,
    pub role: ItemRole,
    pub bytes: u64,
    pub sha256: String,
    /// Where the file was read from; absent for the fresh repokey export.
    pub original_path: Option<PathBuf>,
}

/// `STATE/recovery-bundle.json`. Contains no secrets.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BundleMarker {
    pub created_at: DateTime<Utc>,
    pub sha256: String,
    pub recipients: usize,
    pub path: PathBuf,
}

/// Validated public recipients, normalized to `age1...` or `TYPE BASE64`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipients {
    entries: Vec<String>,
}

impl Recipients {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Recipient kinds and counts, e.g. `2 age, 1 ssh-ed25519`.
    pub fn summary(&self) -> String {
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for entry in &self.entries {
            let kind = if entry.starts_with("age1") {
                "age"
            } else {
                entry.split(' ').next().unwrap_or("ssh")
            };
            match counts.iter_mut().find(|(name, _)| *name == kind) {
                Some((_, count)) => *count += 1,
                None => counts.push((kind, 1)),
            }
        }
        counts
            .iter()
            .map(|(kind, count)| format!("{count} {kind}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Read recipient files. Each must be a bounded regular non-symlink file
/// owned by root or `owner` and not writable by group or others, so nobody
/// else can add a recipient. Only public `age1...`, `ssh-ed25519` and
/// `ssh-rsa` recipients are accepted; private keys are rejected without
/// echoing any content.
pub fn load_recipients(files: &[PathBuf], owner: u32) -> Result<Recipients> {
    ensure!(
        !files.is_empty(),
        "at least one --recipients-file is required"
    );
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    for path in files {
        let label = path.display().to_string();
        let (mut file, metadata) = open_regular(path, MAX_RECIPIENTS_FILE_BYTES)
            .with_context(|| format!("unusable recipients file {label}"))?;
        ensure!(
            metadata.uid() == 0 || metadata.uid() == owner,
            "recipients file {label} must belong to you or root"
        );
        ensure!(
            metadata.mode() & 0o022 == 0,
            "recipients file {label} must not be writable by group or others"
        );
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_RECIPIENTS_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_RECIPIENTS_FILE_BYTES,
            "recipients file {label} is too large"
        );
        let text = String::from_utf8(bytes)
            .map_err(|_| anyhow::anyhow!("recipients file {label} is not UTF-8 text"))?;
        for recipient in parse_recipients(&label, &text)? {
            if seen.insert(recipient.clone()) {
                entries.push(recipient);
            }
        }
    }
    ensure!(
        entries.len() <= MAX_RECIPIENTS,
        "too many recipients (at most {MAX_RECIPIENTS})"
    );
    ensure!(
        entries.len() >= MIN_RECIPIENTS,
        "a recovery bundle needs at least {MIN_RECIPIENTS} distinct recipients, for example a \
         local Age key and an offline recovery key; found {}",
        entries.len()
    );
    Ok(Recipients { entries })
}

/// Parse one recipients file. Blank lines and `#` comments are ignored.
pub fn parse_recipients(label: &str, text: &str) -> Result<Vec<String>> {
    let upper = text.to_ascii_uppercase();
    ensure!(
        !upper.contains("AGE-SECRET-KEY-")
            && !upper.contains("AGE-PLUGIN-")
            && !upper.contains("PRIVATE KEY"),
        "recipients file {label} contains a private key or identity; use only public recipients"
    );
    let mut recipients = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let recipient = parse_recipient(line).with_context(|| {
            format!(
                "recipients file {label} line {} is not a public age or SSH recipient",
                number + 1
            )
        })?;
        recipients.push(recipient);
    }
    Ok(recipients)
}

fn parse_recipient(line: &str) -> Result<String> {
    ensure!(line.len() <= MAX_RECIPIENT_BYTES, "recipient is too long");
    if line.starts_with("age1") {
        // X25519 recipients have 62 characters; plugin and post-quantum
        // recipients are longer but use the same lowercase Bech32 alphabet.
        ensure!(
            line.len() >= 62
                && line
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit()),
            "invalid age recipient"
        );
        return Ok(line.to_owned());
    }
    let mut fields = line.split_ascii_whitespace();
    let kind = fields.next().context("empty recipient")?;
    let key = fields.next().context("SSH recipient has no key")?;
    let prefix = match kind {
        // Base64 of the length-prefixed key type inside the public key blob.
        "ssh-ed25519" => "AAAAC3NzaC1lZDI1NTE5",
        "ssh-rsa" => "AAAAB3NzaC1yc2E",
        _ => bail!("unsupported recipient type"),
    };
    ensure!(
        key.starts_with(prefix)
            && key.len() >= 68
            && key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=')),
        "invalid SSH public key"
    );
    Ok(format!("{kind} {key}"))
}

/// A bundle to create.
#[derive(Debug, Clone)]
pub struct BundleRequest {
    pub recipients_files: Vec<PathBuf>,
    pub out: PathBuf,
    /// Account that requested the bundle. When it differs from the effective
    /// user (the fixed root helper acting for a desktop user), the output
    /// directory must belong to it and the bundle is handed over to it.
    pub owner: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct BundleSummary {
    pub path: PathBuf,
    pub sha256: String,
    pub recipients: usize,
    pub recipient_kinds: String,
    pub created_at: DateTime<Utc>,
    pub items: Vec<ItemRole>,
    pub warnings: Vec<String>,
}

/// Create an encrypted recovery bundle and record it in
/// `STATE/recovery-bundle.json`. The caller must have completed the backend
/// preflight; the fresh repokey export is the only repository access.
pub async fn create_bundle<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    request: &BundleRequest,
) -> Result<BundleSummary> {
    require_tools(&[AGE, TAR, SHA256SUM])?;
    let recipients = load_recipients(&request.recipients_files, request.owner)?;
    let output = OutputLocation::validate(config, &request.out, request.owner)?;
    let profile = config
        .source_path
        .clone()
        .context("the profile was not loaded from a file")?;
    let state_dir = &config.backup.state_dir;
    create_directory_all_no_follow(state_dir, Mode::from_bits_truncate(0o700))?;
    // Exclusive: no backup may archive the plaintext work directory and no
    // second bundle may clean it up concurrently.
    let _lock = LocalLock::acquire(state_dir, LockMode::Exclusive)
        .context("another Boxup operation is running; retry when it has finished")?;
    let work_base = prepare_work_base(&state_dir.join(WORK_DIR), true)?;
    let work = WorkDir::create(&work_base, "bundle-")?;
    let content = work.path.join("content");
    fs::DirBuilder::new().mode(0o700).create(&content)?;

    let created_at =
        DateTime::from_timestamp(utc_now().timestamp(), 0).context("invalid current time")?;
    let mut sources: Vec<(ItemRole, Option<PathBuf>)> = vec![
        (ItemRole::Profile, Some(profile.clone())),
        (
            ItemRole::Passphrase,
            Some(config.repository.passphrase_file.clone()),
        ),
        (
            ItemRole::RoutineSshKey,
            Some(config.repository.ssh_key.clone()),
        ),
    ];
    if let Some(path) = &config.repository.maintenance_ssh_key {
        sources.push((ItemRole::MaintenanceSshKey, Some(path.clone())));
    }
    sources.push((
        ItemRole::KnownHosts,
        Some(config.repository.known_hosts.clone()),
    ));
    sources.push((ItemRole::Repokey, None));
    if let Some(path) = latest_inventory(&state_dir.join("inventory"), &config.host.id)? {
        sources.push((ItemRole::Inventory, Some(path)));
    }

    let mut files = Vec::with_capacity(sources.len());
    for (role, source) in &sources {
        let destination = content.join(role.file_name());
        match source {
            Some(source) => {
                copy_private(source, &destination, role.max_bytes())
                    .with_context(|| format!("failed to collect the {}", role.label()))?;
            }
            None => {
                backend
                    .key_export(&destination)
                    .await
                    .context("failed to export the repository key")?;
            }
        }
        let (file, metadata) = open_regular(&destination, role.max_bytes())
            .with_context(|| format!("collected {} is unusable", role.label()))?;
        ensure!(
            metadata.len() > 0,
            "the collected {} is empty",
            role.label()
        );
        files.push(ManifestFile {
            name: role.file_name().to_owned(),
            role: *role,
            bytes: metadata.len(),
            sha256: sha256_of(file)?,
            original_path: source.clone(),
        });
    }
    let manifest = BundleManifest {
        format: MANIFEST_FORMAT.into(),
        version: MANIFEST_VERSION,
        boxup_version: env!("CARGO_PKG_VERSION").into(),
        host_id: config.host.id.clone(),
        created_at,
        repository_location: config.repository.location.clone(),
        profile_path: profile,
        files,
    };
    write_private(
        &content.join(MANIFEST_FILE),
        &serde_json::to_vec_pretty(&manifest)?,
    )?;
    let recipients_file = work.path.join("recipients.txt");
    write_private(
        &recipients_file,
        format!("{}\n", recipients.entries.join("\n")).as_bytes(),
    )?;

    let mut names = vec![MANIFEST_FILE];
    names.extend(manifest.files.iter().map(|file| file.name.as_str()));
    let bundle = output.create()?;
    let result = (|| -> Result<String> {
        encrypt_archive(
            &content,
            &names,
            &recipients_file,
            bundle.file(),
            created_at.timestamp(),
        )?;
        bundle.file().sync_all()?;
        bundle.hand_over()?;
        let mut reader = bundle.file().try_clone()?;
        reader.rewind()?;
        let sha256 = sha256_of(reader)?;
        write_marker(
            state_dir,
            &BundleMarker {
                created_at,
                sha256: sha256.clone(),
                recipients: recipients.len(),
                path: output.path.clone(),
            },
        )?;
        Ok(sha256)
    })();
    let wiped = work.finish();
    let sha256 = match result {
        Ok(sha256) => sha256,
        Err(error) => {
            bundle.discard();
            return Err(error);
        }
    };
    bundle.keep();
    wiped.context("the bundle was written, but its work directory could not be wiped")?;
    Ok(BundleSummary {
        path: output.path,
        sha256,
        recipients: recipients.len(),
        recipient_kinds: recipients.summary(),
        created_at,
        items: manifest.files.iter().map(|file| file.role).collect(),
        warnings: output.warnings,
    })
}

/// Validated destination of a new bundle.
struct OutputLocation {
    path: PathBuf,
    parent: File,
    name: std::ffi::OsString,
    handover: Option<(u32, u32)>,
    warnings: Vec<String>,
}

impl OutputLocation {
    fn validate(config: &Config, out: &Path, owner: u32) -> Result<Self> {
        validate_absolute(out).context("the bundle path must be absolute and normalized")?;
        let parent_path = out.parent().context("the bundle path has no parent")?;
        let name = out
            .file_name()
            .context("the bundle path has no file name")?
            .to_os_string();
        let mut protected = vec![
            config.backup.state_dir.clone(),
            config.backup.cache_dir.clone(),
            config.restore.staging_dir.clone(),
            PathBuf::from("/etc/boxup"),
        ];
        if let Some(path) = config.index.path.parent() {
            protected.push(path.to_path_buf());
        }
        if let Some(path) = &config.docker.staging_dir {
            protected.push(path.clone());
        }
        for path in &protected {
            ensure!(
                !out.starts_with(path),
                "the bundle may not be written inside {}",
                path.display()
            );
        }
        ensure_no_symlink_components(parent_path)
            .context("the bundle directory must not traverse symlinks")?;
        let parent = open_directory_no_follow(parent_path)
            .context("the bundle directory does not exist or is unsafe")?;
        let metadata = parent.metadata()?;
        ensure!(
            metadata.mode() & 0o022 == 0,
            "the bundle directory must not be writable by group or others: {}",
            parent_path.display()
        );
        let effective = Uid::effective().as_raw();
        let handover = if owner == effective {
            ensure!(
                metadata.uid() == effective || metadata.uid() == 0,
                "the bundle directory must belong to you or root: {}",
                parent_path.display()
            );
            None
        } else {
            ensure!(
                metadata.uid() == owner,
                "the bundle directory must belong to the requesting user: {}",
                parent_path.display()
            );
            Some((owner, metadata.gid()))
        };
        ensure!(
            !exists_no_follow(out)?,
            "refusing to replace existing {}",
            out.display()
        );
        let warnings = config
            .backup
            .sources
            .iter()
            .filter(|source| out.starts_with(source))
            .map(|source| {
                format!(
                    "the bundle is inside backup source {}; future backups will contain it. \
                     Keep a copy outside this machine and the repository.",
                    source.display()
                )
            })
            .collect();
        Ok(Self {
            path: out.to_path_buf(),
            parent,
            name,
            handover,
            warnings,
        })
    }

    /// Create the bundle file exclusively with mode 0600, never following a link.
    fn create(&self) -> Result<OutputFile<'_>> {
        let descriptor = openat(
            &self.parent,
            self.name.as_os_str(),
            OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .with_context(|| format!("refusing to create {}", self.path.display()))?;
        let file = File::from(descriptor);
        fchmod(&file, Mode::from_bits_truncate(0o600))?;
        let metadata = file.metadata()?;
        Ok(OutputFile {
            location: self,
            file,
            identity: (metadata.dev(), metadata.ino()),
            keep: false,
        })
    }
}

struct OutputFile<'a> {
    location: &'a OutputLocation,
    file: File,
    identity: (u64, u64),
    keep: bool,
}

impl OutputFile<'_> {
    fn file(&self) -> &File {
        &self.file
    }

    fn hand_over(&self) -> Result<()> {
        if let Some((uid, gid)) = self.location.handover {
            fchown(
                &self.file,
                Some(Uid::from_raw(uid)),
                Some(Gid::from_raw(gid)),
            )?;
        }
        Ok(())
    }

    fn keep(mut self) {
        self.keep = true;
    }

    fn discard(self) {}
}

impl Drop for OutputFile<'_> {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        // Remove the incomplete bundle only if the name still refers to it.
        let path = &self.location.path;
        if fs::symlink_metadata(path)
            .is_ok_and(|metadata| (metadata.dev(), metadata.ino()) == self.identity)
        {
            let _ = fs::remove_file(path);
        }
    }
}

/// Stream `tar` of the fixed member names into `age` for the recipients.
fn encrypt_archive(
    content: &Path,
    names: &[&str],
    recipients_file: &Path,
    output: &File,
    mtime: i64,
) -> Result<()> {
    let mut tar = Command::new(TAR)
        .env_clear()
        .env("PATH", SAFE_PATH)
        .env("LC_ALL", "C")
        .args([
            "--create",
            "--format=ustar",
            "--numeric-owner",
            "--owner=0",
            "--group=0",
            "--mode=u=rw,go=",
            "--no-recursion",
        ])
        .arg(format!("--mtime=@{mtime}"))
        .arg("--file=-")
        .arg("--directory")
        .arg(content)
        .arg("--")
        .args(names)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to start tar")?;
    let archive = tar.stdout.take().context("tar output is unavailable")?;
    // The command, and with it the parent's copies of both pipe ends, is
    // dropped right after spawning so that either side sees the other exit.
    let age = Command::new(AGE)
        .env_clear()
        .env("PATH", SAFE_PATH)
        .arg("--encrypt")
        .arg("--recipients-file")
        .arg(recipients_file)
        .stdin(Stdio::from(archive))
        .stdout(Stdio::from(output.try_clone()?))
        .stderr(Stdio::piped())
        .spawn();
    let age = match age {
        Ok(age) => age,
        Err(error) => {
            let _ = tar.kill();
            let _ = tar.wait();
            return Err(error).context("failed to start age");
        }
    };
    let tar = tar.wait_with_output().context("failed to wait for tar")?;
    let age = age.wait_with_output().context("failed to wait for age")?;
    ensure!(
        age.status.success(),
        "age encryption failed: {}",
        diagnostic(&age.stderr)
    );
    ensure!(
        tar.status.success(),
        "tar failed: {}",
        diagnostic(&tar.stderr)
    );
    Ok(())
}

/// Newest local inventory of this host, by its fixed-width timestamp name.
fn latest_inventory(directory: &Path, host: &str) -> Result<Option<PathBuf>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let prefix = format!("{host}-");
    let mut newest: Option<String> = None;
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        if !stem.starts_with(&prefix) || validate_id("inventory", stem).is_err() {
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path())?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            continue;
        }
        if newest.as_ref().is_none_or(|current| name > *current) {
            newest = Some(name);
        }
    }
    Ok(newest.map(|name| directory.join(name)))
}

/// Result of comparing a bundle with the local record.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MarkerComparison {
    Matches,
    Differs,
    Unavailable,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerifiedItem {
    pub role: ItemRole,
    pub name: String,
    pub label: &'static str,
    pub present: bool,
    pub bytes: Option<u64>,
    pub hash_matches: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerifyReport {
    pub bundle: PathBuf,
    pub sha256: String,
    pub marker: MarkerComparison,
    pub host_id: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub boxup_version: Option<String>,
    pub repository_location: Option<String>,
    pub profile_path: Option<PathBuf>,
    pub items: Vec<VerifiedItem>,
    pub problems: Vec<String>,
    pub ok: bool,
}

#[derive(Debug, Clone)]
pub struct VerifyRequest {
    pub bundle: PathBuf,
    pub identity: PathBuf,
    /// Private, disk-backed directory below which a temporary work directory is
    /// created, normally `${XDG_CACHE_HOME:-~/.cache}/boxup`.
    pub work_base: PathBuf,
    /// State directory holding the local record, when one is known.
    pub marker_state_dir: Option<PathBuf>,
}

/// Default parent of verification work directories.
pub fn default_verify_base() -> Result<PathBuf> {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(Ok)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".cache"))
                .context("HOME is unavailable for the verification work directory")
        })?;
    Ok(cache.join("boxup"))
}

/// Decrypt a bundle with `identity` into a private work directory, check the
/// archive structure and every manifest hash, compare the bundle hash with
/// the local record and wipe the work directory. Contents are never printed.
/// Decryption and archive-format failures are errors; content mismatches are
/// reported with `ok == false`.
pub fn verify_bundle(request: &VerifyRequest) -> Result<VerifyReport> {
    require_tools(&[AGE, SHA256SUM])?;
    let bundle_path = &request.bundle;
    let (mut bundle, _) = open_regular(bundle_path, MAX_BUNDLE_BYTES)
        .with_context(|| format!("unusable bundle {}", bundle_path.display()))?;
    let identity = fs::symlink_metadata(&request.identity).with_context(|| {
        format!(
            "identity file {} is unavailable",
            request.identity.display()
        )
    })?;
    ensure!(
        identity.is_file() && !identity.file_type().is_symlink(),
        "the identity must be a regular non-symlink file"
    );
    ensure!(
        request.identity.is_absolute(),
        "the identity path must be absolute"
    );
    // The clone shares the file offset; rewind before decrypting.
    let sha256 = sha256_of(bundle.try_clone()?)?;
    bundle.rewind()?;
    let marker = match &request.marker_state_dir {
        Some(state_dir) => match read_marker(state_dir) {
            Ok(Some(marker)) if marker.sha256 == sha256 => MarkerComparison::Matches,
            Ok(Some(_)) => MarkerComparison::Differs,
            Ok(None) | Err(_) => MarkerComparison::Unavailable,
        },
        None => MarkerComparison::Unavailable,
    };

    let base = prepare_work_base(&request.work_base, false)?;
    let work = WorkDir::create(&base, "verify-")?;
    let result = inspect_bundle(&work.path, bundle, &request.identity);
    let wiped = work.finish();
    let mut report = result?;
    wiped.context("the verification work directory could not be wiped")?;
    report.bundle = bundle_path.clone();
    report.sha256 = sha256;
    report.marker = marker;
    if marker == MarkerComparison::Differs {
        report.problems.push(
            "the bundle hash differs from the most recently recorded bundle on this system".into(),
        );
    }
    report.ok = report.problems.is_empty();
    Ok(report)
}

fn inspect_bundle(work: &Path, bundle: File, identity: &Path) -> Result<VerifyReport> {
    let archive_path = work.join("bundle.tar");
    decrypt_archive(bundle, identity, &archive_path)?;
    let content = work.join("content");
    fs::DirBuilder::new().mode(0o700).create(&content)?;
    let (archive, _) = open_regular(&archive_path, MAX_ARCHIVE_BYTES)?;
    let members = read_bundle_archive(
        io::BufReader::new(archive),
        MAX_ARCHIVE_BYTES,
        |name, data| {
            let mut file = create_private(&content.join(name))?;
            io::copy(data, &mut file)?;
            file.sync_all()?;
            Ok(())
        },
    )
    .context("the decrypted bundle is not a valid Boxup archive")?;
    ensure!(
        members.iter().any(|name| name == MANIFEST_FILE),
        "the bundle has no {MANIFEST_FILE}"
    );
    let (manifest_file, _) = open_regular(&content.join(MANIFEST_FILE), MAX_MANIFEST_BYTES)?;
    let manifest: BundleManifest =
        serde_json::from_reader(manifest_file).context("the bundle manifest is not valid JSON")?;
    ensure!(
        manifest.format == MANIFEST_FORMAT && manifest.version == MANIFEST_VERSION,
        "unsupported bundle manifest format or version"
    );

    let mut problems = Vec::new();
    let mut items = Vec::new();
    let mut listed = BTreeSet::new();
    for file in &manifest.files {
        let role = ItemRole::from_file_name(&file.name).filter(|role| *role == file.role);
        let Some(role) = role else {
            problems.push("the manifest lists an unexpected file".into());
            continue;
        };
        if !listed.insert(role) {
            problems.push(format!("the manifest lists the {} twice", role.label()));
            continue;
        }
        let present = members.iter().any(|name| name == &file.name);
        let mut bytes = None;
        let mut hash_matches = false;
        if present {
            let (data, metadata) = open_regular(&content.join(&file.name), role.max_bytes())?;
            bytes = Some(metadata.len());
            hash_matches = metadata.len() == file.bytes && sha256_of(data)? == file.sha256;
            if !hash_matches {
                problems.push(format!(
                    "the {} does not match its manifest hash",
                    role.label()
                ));
            }
        } else {
            problems.push(format!("the {} is missing from the archive", role.label()));
        }
        items.push(VerifiedItem {
            role,
            name: file.name.clone(),
            label: role.label(),
            present,
            bytes,
            hash_matches,
        });
    }
    for name in &members {
        if name != MANIFEST_FILE && !manifest.files.iter().any(|file| &file.name == name) {
            problems.push(format!("the archive contains unlisted file {name}"));
        }
    }

    let profile = load_bundled_profile(&content, &manifest, &mut problems);
    let mut required = vec![
        ItemRole::Profile,
        ItemRole::Passphrase,
        ItemRole::RoutineSshKey,
        ItemRole::KnownHosts,
        ItemRole::Repokey,
    ];
    if profile
        .as_ref()
        .is_some_and(|config| config.repository.maintenance_ssh_key.is_some())
    {
        required.push(ItemRole::MaintenanceSshKey);
    }
    for role in required {
        if !items.iter().any(|item| item.role == role && item.present) {
            problems.push(format!("the bundle has no {}", role.label()));
        }
    }
    check_formats(&content, &items, &mut problems)?;

    Ok(VerifyReport {
        bundle: PathBuf::new(),
        sha256: String::new(),
        marker: MarkerComparison::Unavailable,
        host_id: Some(manifest.host_id),
        created_at: Some(manifest.created_at),
        boxup_version: Some(manifest.boxup_version),
        repository_location: Some(manifest.repository_location),
        profile_path: Some(manifest.profile_path),
        items,
        problems,
        ok: false,
    })
}

/// Parse the bundled profile and compare it with the manifest.
fn load_bundled_profile(
    content: &Path,
    manifest: &BundleManifest,
    problems: &mut Vec<String>,
) -> Option<Config> {
    let path = content.join(ItemRole::Profile.file_name());
    let mut text = String::new();
    let read = open_regular(&path, ItemRole::Profile.max_bytes()).and_then(|(file, _)| {
        Ok(file
            .take(ItemRole::Profile.max_bytes())
            .read_to_string(&mut text)?)
    });
    if read.is_err() {
        return None;
    }
    let config = match toml::from_str::<Config>(&text) {
        Ok(config) => config,
        Err(_) => {
            problems.push("the bundled profile is not a valid Boxup profile".into());
            return None;
        }
    };
    if config.validate().is_err() {
        problems.push("the bundled profile does not pass validation".into());
    }
    if config.host.id != manifest.host_id {
        problems.push("the bundled profile belongs to another host than the manifest".into());
    }
    if config.repository.location != manifest.repository_location {
        problems.push("the bundled profile names another repository than the manifest".into());
    }
    Some(config)
}

/// Shallow format checks that read secrets only in memory.
fn check_formats(content: &Path, items: &[VerifiedItem], problems: &mut Vec<String>) -> Result<()> {
    for item in items.iter().filter(|item| item.present) {
        let expected: &[u8] = match item.role {
            ItemRole::RoutineSshKey | ItemRole::MaintenanceSshKey => b"-----BEGIN ",
            ItemRole::Repokey => b"BORG_KEY ",
            _ => continue,
        };
        let (mut file, _) = open_regular(&content.join(&item.name), item.role.max_bytes())?;
        let mut head = vec![0_u8; expected.len()];
        let matches = file.read_exact(&mut head).is_ok() && head == expected;
        head.fill(0);
        if !matches {
            problems.push(format!(
                "the {} has an unexpected format",
                item.role.label()
            ));
        }
    }
    Ok(())
}

/// Decrypt with `age` into a new private file, bounded in size.
fn decrypt_archive(bundle: File, identity: &Path, destination: &Path) -> Result<()> {
    let mut output = create_private(destination)?;
    let mut age = Command::new(AGE)
        .env_clear()
        .env("PATH", SAFE_PATH)
        .arg("--decrypt")
        .arg("--identity")
        .arg(identity)
        .stdin(Stdio::from(bundle))
        .stdout(Stdio::piped())
        // age prompts for passphrase-protected identities on the terminal and
        // reports only generic errors; it never prints key material.
        .stderr(Stdio::inherit())
        .spawn()
        .context("failed to start age")?;
    let stdout = age.stdout.take().context("age output is unavailable")?;
    let copied = io::copy(&mut stdout.take(MAX_ARCHIVE_BYTES + 1), &mut output);
    let copied = match copied {
        Ok(copied) if copied <= MAX_ARCHIVE_BYTES => copied,
        result => {
            let _ = age.kill();
            let _ = age.wait();
            result?;
            bail!("the decrypted bundle exceeds {MAX_ARCHIVE_BYTES} bytes");
        }
    };
    let status = age.wait().context("failed to wait for age")?;
    ensure!(
        status.success(),
        "the bundle could not be decrypted with this identity, or it was modified"
    );
    ensure!(copied > 0, "the decrypted bundle is empty");
    output.sync_all()?;
    Ok(())
}

/// Strictly read a ustar archive as written by [`create_bundle`]: only
/// regular files with allow-listed flat names, no links, devices,
/// directories, extension headers, duplicates or trailing data. Each member's
/// data is passed to `sink` exactly once. Returns the member names.
pub(crate) fn read_bundle_archive<R, F>(
    mut reader: R,
    limit: u64,
    mut sink: F,
) -> Result<Vec<String>>
where
    R: Read,
    F: FnMut(&str, &mut dyn Read) -> Result<()>,
{
    let mut names = Vec::new();
    let mut total = 0_u64;
    loop {
        let mut header = [0_u8; 512];
        ensure!(
            read_block(&mut reader, &mut header)?,
            "the archive ends without an end marker"
        );
        if header.iter().all(|byte| *byte == 0) {
            let mut rest = [0_u8; 512];
            let mut trailing = 0_u64;
            loop {
                let count = reader.read(&mut rest)?;
                if count == 0 {
                    break;
                }
                trailing += count as u64;
                ensure!(
                    trailing <= 64 * 1024 && rest[..count].iter().all(|byte| *byte == 0),
                    "the archive contains data after its end marker"
                );
            }
            return Ok(names);
        }
        ensure!(
            &header[257..263] == b"ustar\0" && &header[263..265] == b"00",
            "unsupported archive member format"
        );
        let stored = parse_octal(&header[148..156]).context("invalid header checksum")?;
        let computed: u64 = header
            .iter()
            .enumerate()
            .map(|(position, byte)| {
                if (148..156).contains(&position) {
                    u64::from(b' ')
                } else {
                    u64::from(*byte)
                }
            })
            .sum();
        ensure!(stored == computed, "archive header checksum mismatch");
        ensure!(
            matches!(header[156], b'0' | 0),
            "archive member is not a regular file"
        );
        ensure!(
            header[157..257].iter().all(|byte| *byte == 0),
            "archive member has a link target"
        );
        ensure!(
            header[345..500].iter().all(|byte| *byte == 0),
            "archive member has a path prefix"
        );
        let name = header_name(&header[..100])?;
        ensure!(
            name == MANIFEST_FILE || ItemRole::from_file_name(&name).is_some(),
            "archive contains an unexpected member"
        );
        ensure!(
            !names.contains(&name),
            "archive contains a duplicate member"
        );
        let size = parse_octal(&header[124..136]).context("invalid member size")?;
        total = total.checked_add(size).context("archive size overflow")?;
        ensure!(total <= limit, "the archive exceeds {limit} bytes");
        let mut data = (&mut reader).take(size);
        sink(&name, &mut data)?;
        io::copy(&mut data, &mut io::sink())?;
        ensure!(data.limit() == 0, "archive member {name} is truncated");
        let padding = (512 - size % 512) % 512;
        let mut pad = vec![0_u8; padding as usize];
        reader
            .read_exact(&mut pad)
            .context("archive member padding is truncated")?;
        names.push(name);
    }
}

/// Fill `block` completely; `false` at a clean end of input.
fn read_block<R: Read>(reader: &mut R, block: &mut [u8; 512]) -> Result<bool> {
    let mut filled = 0;
    while filled < block.len() {
        let count = reader.read(&mut block[filled..])?;
        if count == 0 {
            ensure!(filled == 0, "the archive is truncated");
            return Ok(false);
        }
        filled += count;
    }
    Ok(true)
}

/// A flat, printable member name: no directories, `.` or `..`.
fn header_name(field: &[u8]) -> Result<String> {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    ensure!(
        field[end..].iter().all(|byte| *byte == 0),
        "archive member name is malformed"
    );
    let name = std::str::from_utf8(&field[..end]).context("archive member name is not UTF-8")?;
    ensure!(
        !name.is_empty()
            && name != "."
            && name != ".."
            && !name.contains('/')
            && name.bytes().all(|byte| byte.is_ascii_graphic()),
        "archive member name is unsafe"
    );
    Ok(name.to_owned())
}

fn parse_octal(field: &[u8]) -> Result<u64> {
    let text = std::str::from_utf8(field).context("numeric field is not ASCII")?;
    let digits = text.trim_matches(|value: char| value == ' ' || value == '\0');
    ensure!(
        !digits.is_empty() && digits.bytes().all(|byte| (b'0'..=b'7').contains(&byte)),
        "numeric field is not octal"
    );
    u64::from_str_radix(digits, 8).context("numeric field overflow")
}

/// Marker file below `state_dir`.
pub fn marker_path(state_dir: &Path) -> PathBuf {
    state_dir.join(MARKER_FILE)
}

/// Read the local bundle record without following links.
pub fn read_marker(state_dir: &Path) -> Result<Option<BundleMarker>> {
    let path = marker_path(state_dir);
    let file = match open_regular(&path, MAX_MARKER_BYTES) {
        Ok((file, _)) => file,
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|cause| cause.kind() == io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let marker: BundleMarker = serde_json::from_reader(file.take(MAX_MARKER_BYTES))
        .context("the recovery bundle record is not valid")?;
    ensure!(
        marker.sha256.len() == 64 && marker.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "the recovery bundle record has an invalid hash"
    );
    Ok(Some(marker))
}

/// Replace the record atomically. It holds no secrets and is readable by
/// accounts that may traverse the state directory, such as the browse user.
fn write_marker(state_dir: &Path, marker: &BundleMarker) -> Result<()> {
    let mut file = tempfile::Builder::new()
        .prefix(".recovery-bundle-")
        .tempfile_in(state_dir)?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    file.write_all(&serde_json::to_vec_pretty(marker)?)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    file.persist(marker_path(state_dir))
        .map_err(|error| error.error)
        .context("failed to record the recovery bundle")?;
    File::open(state_dir)?.sync_all()?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct BundleStatus {
    pub recorded: bool,
    #[serde(flatten)]
    pub marker: Option<BundleMarker>,
    pub age_seconds: Option<i64>,
    pub path_exists: Option<bool>,
}

pub fn bundle_status(state_dir: &Path) -> Result<BundleStatus> {
    let marker = read_marker(state_dir)?;
    Ok(BundleStatus {
        recorded: marker.is_some(),
        age_seconds: marker
            .as_ref()
            .map(|marker| (utc_now() - marker.created_at).num_seconds().max(0)),
        path_exists: marker
            .as_ref()
            .map(|marker| fs::symlink_metadata(&marker.path).is_ok_and(|meta| meta.is_file())),
        marker,
    })
}

impl BundleSummary {
    pub fn render_text(&self) -> String {
        let mut text = format!(
            "Recovery bundle written to {}\nSHA-256: {}\nEncrypted for {} recipients ({}).\nContents: {}\n",
            self.path.display(),
            self.sha256,
            self.recipients,
            self.recipient_kinds,
            self.items
                .iter()
                .map(|role| role.label())
                .collect::<Vec<_>>()
                .join(", ")
        );
        for warning in &self.warnings {
            text.push_str(&format!("Warning: {warning}\n"));
        }
        text.push_str(&format!(
            "Store copies apart from this machine and the repository, then check that each\n\
             recipient can decrypt it:\n  boxup recovery bundle verify {} --identity IDENTITY_FILE\n",
            self.path.display()
        ));
        text
    }
}

impl VerifyReport {
    pub fn render_text(&self) -> String {
        let comparison = match self.marker {
            MarkerComparison::Matches => "matches the bundle recorded on this system",
            MarkerComparison::Differs => "DIFFERS from the bundle recorded on this system",
            MarkerComparison::Unavailable => "no local record to compare",
        };
        let mut text = format!(
            "Bundle: {}\nSHA-256: {} ({comparison})\n",
            self.bundle.display(),
            self.sha256
        );
        let optional = [
            ("Host", self.host_id.clone()),
            ("Created", self.created_at.map(|value| value.to_rfc3339())),
            ("Created by Boxup", self.boxup_version.clone()),
            ("Repository", self.repository_location.clone()),
            (
                "Original profile",
                self.profile_path
                    .as_ref()
                    .map(|path| path.display().to_string()),
            ),
        ];
        for (label, value) in optional {
            if let Some(value) = value {
                text.push_str(&format!("{label}: {value}\n"));
            }
        }
        text.push_str("Contents:\n");
        for item in &self.items {
            let state = if item.present && item.hash_matches {
                "ok"
            } else if item.present {
                "MISMATCH"
            } else {
                "MISSING"
            };
            text.push_str(&format!(
                "  {state:<9} {:<21} {} bytes\n",
                item.label,
                item.bytes.unwrap_or(0)
            ));
        }
        if !self.problems.is_empty() {
            text.push_str("Problems:\n");
            for problem in &self.problems {
                text.push_str(&format!("  - {problem}\n"));
            }
        }
        text.push_str(if self.ok {
            "Result: verified; the decrypted copy was wiped.\n"
        } else {
            "Result: FAILED; the decrypted copy was wiped.\n"
        });
        text
    }
}

impl BundleStatus {
    pub fn render_text(&self) -> String {
        let Some(marker) = &self.marker else {
            return "No recovery bundle is recorded for this profile.\n\
                    Create one with: boxup recovery bundle create --recipients-file FILE --out PATH\n"
                .into();
        };
        let age = self.age_seconds.unwrap_or(0);
        format!(
            "Last recovery bundle: {} ({})\nCreated: {} ({} days {} hours ago)\nSHA-256: {}\nRecipients: {}\n",
            marker.path.display(),
            if self.path_exists == Some(true) {
                "present"
            } else {
                "not found at that path on this machine"
            },
            marker.created_at.to_rfc3339(),
            age / 86_400,
            age % 86_400 / 3600,
            marker.sha256,
            marker.recipients
        )
    }
}

/// Temporary private directory that is overwritten and removed on drop.
struct WorkDir {
    path: PathBuf,
    done: bool,
}

impl WorkDir {
    fn create(base: &Path, prefix: &str) -> Result<Self> {
        let path = tempfile::Builder::new()
            .prefix(prefix)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(base)
            .with_context(|| format!("failed to create a work directory in {}", base.display()))?
            .keep();
        Ok(Self { path, done: false })
    }

    fn finish(mut self) -> Result<()> {
        self.done = true;
        wipe_tree(&self.path)
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if !self.done {
            let _ = wipe_tree(&self.path);
        }
    }
}

/// Create or adopt a private directory owned by the effective user. With
/// `clean_stale`, leftover work directories of interrupted runs are wiped.
fn prepare_work_base(base: &Path, clean_stale: bool) -> Result<PathBuf> {
    validate_absolute(base)?;
    let parent = base.parent().context("work directory has no parent")?;
    if !exists_no_follow(parent)? {
        create_directory_all_no_follow(parent, Mode::from_bits_truncate(0o700))?;
    }
    // The parent may be the user's own symlinked cache directory; everything
    // below it is created and opened without following links.
    let parent = fs::canonicalize(parent)?;
    let base = parent.join(base.file_name().context("work directory has no name")?);
    create_directory_all_no_follow(&base, Mode::from_bits_truncate(0o700))?;
    let directory = open_directory_no_follow(&base)?;
    let metadata = directory.metadata()?;
    ensure!(
        metadata.uid() == Uid::effective().as_raw() && metadata.mode() & 0o022 == 0,
        "work directory {} must belong to you and not be writable by others",
        base.display()
    );
    if clean_stale {
        if metadata.mode() & 0o077 != 0 {
            fchmod(&directory, Mode::from_bits_truncate(0o700))?;
        }
        for entry in fs::read_dir(&base)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("bundle-"))
            {
                tracing::warn!("removing a stale recovery work directory");
                wipe_tree(&entry.path())?;
            }
        }
    }
    Ok(base)
}

/// Overwrite regular files with zeros (best effort; copy-on-write and flash
/// storage may retain old blocks), then remove the tree without following links.
fn wipe_tree(root: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if metadata.is_dir() {
        let mut pending = vec![root.to_path_buf()];
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(&directory)? {
                let path = entry?.path();
                let metadata = fs::symlink_metadata(&path)?;
                if metadata.is_dir() {
                    pending.push(path);
                } else if metadata.is_file() {
                    let _ = overwrite_with_zeros(&path, metadata.len());
                }
            }
        }
        fs::remove_dir_all(root).with_context(|| format!("failed to remove {}", root.display()))?;
    } else {
        if metadata.is_file() {
            let _ = overwrite_with_zeros(root, metadata.len());
        }
        fs::remove_file(root).with_context(|| format!("failed to remove {}", root.display()))?;
    }
    Ok(())
}

fn overwrite_with_zeros(path: &Path, length: u64) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let zeros = [0_u8; 64 * 1024];
    let mut remaining = length;
    while remaining > 0 {
        let count = remaining.min(zeros.len() as u64) as usize;
        file.write_all(&zeros[..count])?;
        remaining -= count as u64;
    }
    file.sync_all()?;
    Ok(())
}

/// Open a bounded regular file without following a final symlink or
/// blocking on a FIFO.
fn open_regular(path: &Path, limit: u64) -> Result<(File, fs::Metadata)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file(),
        "{} is not a regular file",
        path.display()
    );
    ensure!(
        metadata.len() <= limit,
        "{} exceeds {limit} bytes",
        path.display()
    );
    Ok((file, metadata))
}

fn exists_no_follow(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn create_private(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .with_context(|| format!("failed to create {}", path.display()))?;
    fchmod(&file, Mode::from_bits_truncate(0o600))?;
    Ok(file)
}

fn write_private(path: &Path, content: &[u8]) -> Result<()> {
    let mut file = create_private(path)?;
    file.write_all(content)?;
    file.sync_all()?;
    Ok(())
}

/// Copy a credential into a new mode-0600 file without printing it.
fn copy_private(source: &Path, destination: &Path, limit: u64) -> Result<u64> {
    let (file, _) = open_regular(source, limit)?;
    let mut output = create_private(destination)?;
    let copied = io::copy(&mut file.take(limit + 1), &mut output)?;
    ensure!(
        copied <= limit,
        "{} grew while being read",
        source.display()
    );
    output.sync_all()?;
    Ok(copied)
}

/// SHA-256 of an open file via `sha256sum` reading standard input.
fn sha256_of(file: File) -> Result<String> {
    let output = Command::new(SHA256SUM)
        .env_clear()
        .env("PATH", SAFE_PATH)
        .env("LC_ALL", "C")
        .stdin(Stdio::from(file))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .context("failed to run sha256sum")?;
    ensure!(output.status.success(), "sha256sum failed");
    let hash = output
        .stdout
        .get(..64)
        .and_then(|hash| std::str::from_utf8(hash).ok())
        .filter(|hash| hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .context("sha256sum returned unexpected output")?;
    Ok(hash.to_ascii_lowercase())
}

fn require_tools(tools: &[&str]) -> Result<()> {
    for tool in tools {
        ensure!(
            fs::metadata(tool).is_ok_and(|metadata| metadata.is_file()),
            "{tool} is required for recovery bundles; install the {} package",
            Path::new(tool)
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| if name == "sha256sum" {
                    "coreutils"
                } else {
                    name
                })
                .unwrap_or("missing")
        );
    }
    Ok(())
}

/// Bounded, printable excerpt of a tool's own diagnostics.
fn diagnostic(stderr: &[u8]) -> String {
    let text: String = String::from_utf8_lossy(&stderr[..stderr.len().min(512)])
        .chars()
        .map(|value| if value.is_control() { ' ' } else { value })
        .collect();
    let text = text.trim();
    if text.is_empty() {
        "no details".into()
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
pub(crate) mod fake_backend;

#[cfg(test)]
mod tests;
