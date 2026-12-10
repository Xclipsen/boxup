//! Shared fixtures for restore tests: a profile rooted in a temporary
//! directory and an in-memory archive that extracts like Borg.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Result, bail};
use async_trait::async_trait;
use futures::stream;

use super::archive_path_matches;
use crate::backend::{Backend, DiffStream, FileStream};
use crate::config::*;
use crate::domain::{
    ArchiveItem, BackupResult, CreateRequest, DiffEntry, FileType, RepositoryIdentity, Snapshot,
};

pub fn path_of(path: &Path) -> String {
    path.strip_prefix("/").unwrap().to_str().unwrap().to_owned()
}

pub fn config(root: &Path) -> Config {
    Config {
        source_path: None,
        version: 1,
        host: HostConfig { id: "test".into() },
        repository: RepositoryConfig {
            location: root.join("repo").display().to_string(),
            passphrase_file: root.join("secret"),
            ssh_key: root.join("key"),
            maintenance_ssh_key: None,
            known_hosts: root.join("known_hosts"),
            ssh_port: 22,
            borg_path: "/usr/bin/borg".into(),
            remote_path: "borg-1.4".into(),
            lock_wait_seconds: 1,
        },
        backup: BackupConfig {
            sources: vec!["/home".into()],
            excludes: vec![],
            one_file_system: true,
            exclude_caches: true,
            compression: "lz4".into(),
            upload_rate_kib: None,
            state_dir: root.join("state"),
            cache_dir: root.join("cache"),
        },
        retention: RetentionConfig {
            keep_daily: 1,
            keep_weekly: 1,
            keep_monthly: 1,
            require_backup_within_hours: 24,
        },
        restore: RestoreConfig {
            staging_dir: root.join("staging"),
            denied_paths: vec!["/etc/boxup".into()],
            max_files: 10,
            max_bytes: 1024,
        },
        index: IndexConfig {
            max_bytes: crate::config::default_index_max_bytes(),
            path: root.join("index.sqlite3"),
        },
        schedule: ScheduleConfig {
            mode: ScheduleMode::Due,
            due_hours: 20,
            calendar: None,
        },
        notifications: NotificationsConfig {
            enabled: false,
            discord_webhook_file: None,
            ..Default::default()
        },
        docker: DockerConfig {
            enabled: false,
            staging_dir: None,
            stop_containers: vec![],
            stop_all_stateful: false,
            stage_mounts: vec![],
            postgres_users: BTreeMap::new(),
            stop_services: vec![],
            service_paths: vec![],
            min_free_bytes: 1,
            docker_path: "/usr/bin/docker".into(),
            rsync_path: "/usr/bin/rsync".into(),
            systemctl_path: "/usr/bin/systemctl".into(),
        },
    }
}

pub fn archive_item(path: &str, kind: FileType, size: u64) -> ArchiveItem {
    ArchiveItem {
        path: path.into(),
        kind,
        size,
        mtime: None,
        mode: None,
        uid: None,
        gid: None,
        user: None,
        group: None,
        link_target: None,
        health: None,
    }
}

#[derive(Debug, Clone)]
pub enum FakeEntry {
    Directory,
    File(Vec<u8>),
    Symlink(String),
    /// A regular file with the owner execute bit set.
    Executable(Vec<u8>),
}

/// One-snapshot archive. `extract` materializes selected entries and creates
/// unselected parents with default metadata, as Borg does.
pub struct FakeArchive {
    pub entries: BTreeMap<String, (FakeEntry, u32)>,
    pub extracted: AtomicUsize,
    pub corrupt_extraction: bool,
}

impl FakeArchive {
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            extracted: AtomicUsize::new(0),
            corrupt_extraction: false,
        }
    }

    fn uid() -> u32 {
        nix::unistd::Uid::effective().as_raw()
    }

    /// Add `path` and every missing ancestor directory.
    pub fn add(&mut self, path: &Path, entry: FakeEntry) {
        self.add_owned(path, entry, Self::uid());
    }

    pub fn add_owned(&mut self, path: &Path, entry: FakeEntry, uid: u32) {
        let relative = path_of(path);
        let mut ancestor = Path::new(&relative).parent();
        while let Some(parent) = ancestor.filter(|parent| !parent.as_os_str().is_empty()) {
            self.entries
                .entry(parent.to_str().unwrap().to_owned())
                .or_insert((FakeEntry::Directory, Self::uid()));
            ancestor = parent.parent();
        }
        self.entries.insert(relative, (entry, uid));
    }

    pub fn item(path: &str, entry: &FakeEntry, uid: u32) -> ArchiveItem {
        let (kind, size, mode, link_target) = match entry {
            FakeEntry::Directory => (FileType::Directory, 0, "drwx------", None),
            FakeEntry::File(content) => (FileType::File, content.len() as u64, "-rw-------", None),
            FakeEntry::Executable(content) => {
                (FileType::File, content.len() as u64, "-rwx------", None)
            }
            FakeEntry::Symlink(target) => {
                (FileType::Symlink, 0, "lrwxrwxrwx", Some(target.clone()))
            }
        };
        ArchiveItem {
            path: path.into(),
            kind,
            size,
            mtime: None,
            mode: Some(mode.into()),
            uid: Some(uid),
            gid: Some(nix::unistd::Gid::effective().as_raw()),
            user: None,
            group: None,
            link_target,
            health: None,
        }
    }
}

#[async_trait]
impl Backend for FakeArchive {
    async fn preflight(&self) -> Result<()> {
        Ok(())
    }

    async fn repository_exists(&self) -> Result<bool> {
        Ok(true)
    }

    async fn init_repository(&self) -> Result<()> {
        bail!("not used")
    }

    async fn repository_identity(&self) -> Result<RepositoryIdentity> {
        Ok(RepositoryIdentity {
            id: "f".repeat(64),
            location: "/test".into(),
        })
    }

    async fn list_snapshots(&self) -> Result<Vec<Snapshot>> {
        Ok(vec![Snapshot {
            id: "a".repeat(64),
            name: "test-archive".into(),
            start: chrono::DateTime::UNIX_EPOCH,
            end: None,
            hostname: None,
            username: None,
        }])
    }

    async fn list_files(&self, _snapshot: &str, _path: Option<&str>) -> Result<FileStream> {
        let items: Vec<Result<ArchiveItem>> = self
            .entries
            .iter()
            .map(|(path, (entry, uid))| Ok(Self::item(path, entry, *uid)))
            .collect();
        Ok(Box::pin(stream::iter(items)))
    }

    async fn create(&self, _request: &CreateRequest) -> Result<BackupResult> {
        bail!("not used")
    }

    async fn extract(&self, _snapshot: &str, paths: &[String], destination: &Path) -> Result<()> {
        self.extracted.fetch_add(1, Ordering::SeqCst);
        for (path, (entry, _)) in &self.entries {
            if !paths
                .iter()
                .any(|selected| archive_path_matches(path, selected))
            {
                continue;
            }
            let target = destination.join(path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            match entry {
                FakeEntry::Directory => {
                    fs::create_dir_all(&target)?;
                    fs::set_permissions(&target, fs::Permissions::from_mode(0o700))?;
                }
                FakeEntry::File(content) => {
                    fs::write(&target, content)?;
                    fs::set_permissions(&target, fs::Permissions::from_mode(0o600))?;
                }
                FakeEntry::Executable(content) => {
                    fs::write(&target, content)?;
                    fs::set_permissions(&target, fs::Permissions::from_mode(0o700))?;
                }
                FakeEntry::Symlink(link) => symlink(link, &target)?,
            }
        }
        if self.corrupt_extraction {
            fs::write(destination.join("unexpected"), "corrupt")?;
        }
        Ok(())
    }

    async fn mount(&self, _snapshot: &str, _target: &Path) -> Result<()> {
        bail!("not used")
    }

    async fn umount(&self, _target: &Path) -> Result<()> {
        bail!("not used")
    }

    async fn diff(&self, _a: &str, _b: &str, _path: Option<&str>) -> Result<DiffStream> {
        Ok(Box::pin(stream::empty::<Result<DiffEntry>>()))
    }

    async fn prune(&self, _prefix: &str, _keep: (u32, u32, u32), _dry_run: bool) -> Result<()> {
        bail!("not used")
    }

    async fn compact(&self) -> Result<()> {
        bail!("not used")
    }

    async fn check(&self, _verify_data: bool) -> Result<()> {
        bail!("not used")
    }

    async fn key_export(&self, _destination: &Path) -> Result<()> {
        bail!("not used")
    }
}

/// Count of extraction calls, for asserting that refused restores never extract.
pub fn extractions(archive: &FakeArchive) -> usize {
    archive.extracted.load(Ordering::SeqCst)
}
