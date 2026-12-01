//! Minimal in-memory backend for recovery and package tests: one snapshot of
//! regular files, Borg-like extraction and a fake repokey export.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Result, bail, ensure};
use async_trait::async_trait;
use futures::stream;

use crate::backend::{Backend, DiffStream, FileStream};
use crate::domain::{
    ArchiveItem, BackupResult, CreateRequest, DiffEntry, FileType, RepositoryIdentity, Snapshot,
};

pub(crate) const FAKE_REPOKEY: &[u8] = b"BORG_KEY 0123456789abcdef\nZmFrZSB0ZXN0IGtleQ==\n";

pub(crate) struct FakeBackend {
    pub snapshot: String,
    pub files: BTreeMap<String, Vec<u8>>,
    pub extracted: AtomicUsize,
    pub exported: AtomicUsize,
}

impl FakeBackend {
    pub fn new(snapshot: &str) -> Self {
        Self {
            snapshot: snapshot.into(),
            files: BTreeMap::new(),
            extracted: AtomicUsize::new(0),
            exported: AtomicUsize::new(0),
        }
    }

    /// Add a regular file at an absolute path of the archived system.
    pub fn add(&mut self, path: &Path, content: &[u8]) {
        let relative = path.strip_prefix("/").unwrap().to_str().unwrap().to_owned();
        self.files.insert(relative, content.to_vec());
    }

    fn directories(&self) -> BTreeSet<String> {
        let mut directories = BTreeSet::new();
        for path in self.files.keys() {
            let mut parent = Path::new(path).parent();
            while let Some(directory) = parent.filter(|value| !value.as_os_str().is_empty()) {
                directories.insert(directory.to_str().unwrap().to_owned());
                parent = directory.parent();
            }
        }
        directories
    }

    fn item(path: &str, kind: FileType, size: u64) -> ArchiveItem {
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
}

fn selected(path: &str, selection: &str) -> bool {
    path == selection
        || path
            .strip_prefix(selection)
            .is_some_and(|rest| rest.starts_with('/'))
}

#[async_trait]
impl Backend for FakeBackend {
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
            name: self.snapshot.clone(),
            start: chrono::DateTime::UNIX_EPOCH,
            end: None,
            hostname: None,
            username: None,
        }])
    }

    async fn list_files(&self, snapshot: &str, _path: Option<&str>) -> Result<FileStream> {
        ensure!(snapshot == self.snapshot, "unknown snapshot");
        let mut items: Vec<Result<ArchiveItem>> = self
            .directories()
            .into_iter()
            .map(|path| Ok(Self::item(&path, FileType::Directory, 0)))
            .collect();
        items.extend(
            self.files
                .iter()
                .map(|(path, content)| Ok(Self::item(path, FileType::File, content.len() as u64))),
        );
        Ok(Box::pin(stream::iter(items)))
    }

    async fn create(&self, _request: &CreateRequest) -> Result<BackupResult> {
        bail!("not used")
    }

    async fn extract(&self, snapshot: &str, paths: &[String], destination: &Path) -> Result<()> {
        ensure!(snapshot == self.snapshot, "unknown snapshot");
        self.extracted.fetch_add(1, Ordering::SeqCst);
        for (path, content) in &self.files {
            if paths.iter().any(|selection| selected(path, selection)) {
                let target = destination.join(path);
                fs::create_dir_all(target.parent().unwrap())?;
                fs::write(target, content)?;
            }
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

    async fn key_export(&self, destination: &Path) -> Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        self.exported.fetch_add(1, Ordering::SeqCst);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(destination)?;
        file.write_all(FAKE_REPOKEY)?;
        Ok(())
    }
}

/// Write a minimal valid profile rooted in `root` and load it.
pub(crate) fn test_profile(root: &Path, maintenance: bool) -> crate::Config {
    use std::os::unix::fs::PermissionsExt;
    for (name, content) in [
        ("passphrase", "correct horse battery staple\n"),
        (
            "routine_key",
            "-----BEGIN OPENSSH PRIVATE KEY-----\nfake routine\n-----END OPENSSH PRIVATE KEY-----\n",
        ),
        (
            "maintenance_key",
            "-----BEGIN OPENSSH PRIVATE KEY-----\nfake maintenance\n-----END OPENSSH PRIVATE KEY-----\n",
        ),
        (
            "known_hosts",
            "[backup.example]:23 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFakeHostKeyForTestsOnly\n",
        ),
    ] {
        let path = root.join(name);
        fs::write(&path, content).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let maintenance = if maintenance {
        format!(
            "maintenance_ssh_key = \"{}\"\n",
            root.join("maintenance_key").display()
        )
    } else {
        String::new()
    };
    let profile = format!(
        r#"version = 1

[host]
id = "test"

[repository]
location = "ssh://backup@backup.example:23/./boxup/test/repository"
passphrase_file = "{root}/passphrase"
ssh_key = "{root}/routine_key"
{maintenance}known_hosts = "{root}/known_hosts"

[backup]
sources = ["{root}/data"]
state_dir = "{root}/state"
cache_dir = "{root}/cache"

[retention]

[restore]
staging_dir = "{root}/staging"
max_files = 1000
max_bytes = 100000000

[index]
path = "{root}/index/index.sqlite3"

[schedule]

[notifications]

[docker]
"#,
        root = root.display()
    );
    let path = root.join("profile.toml");
    fs::write(&path, profile).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    crate::Config::load(&path).unwrap()
}
