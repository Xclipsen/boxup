//! End-to-end CLI restores of a user-owned profile against a fresh temporary
//! Borg 1.4 repository. Skips when Borg 1.4 is unavailable.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use boxup::config::*;
use boxup::domain::CreateRequest;
use boxup::{Backend, BorgBackend};

const BORG: &str = "/usr/bin/borg";

fn borg_1_4_available() -> bool {
    Command::new(BORG)
        .arg("--version")
        .output()
        .is_ok_and(|output| {
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("borg 1.4")
        })
}

fn private(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn profile(root: &Path, home: &Path) -> Config {
    let passphrase = root.join("passphrase-fixture");
    fs::write(&passphrase, "test-passphrase\n").unwrap();
    private(&passphrase, 0o600);
    Config {
        source_path: None,
        version: 1,
        host: HostConfig { id: "test".into() },
        repository: RepositoryConfig {
            location: root.join("repo").display().to_string(),
            passphrase_file: passphrase,
            ssh_key: root.join("key"),
            maintenance_ssh_key: None,
            known_hosts: root.join("known_hosts"),
            ssh_port: 22,
            borg_path: BORG.into(),
            remote_path: "borg-1.4".into(),
            lock_wait_seconds: 1,
        },
        backup: BackupConfig {
            sources: vec![home.to_path_buf()],
            excludes: vec![],
            one_file_system: true,
            exclude_caches: false,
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
            denied_paths: vec![],
            max_files: 1000,
            max_bytes: 10_000_000,
        },
        index: IndexConfig {
            max_bytes: default_index_max_bytes(),
            path: root.join("index.sqlite3"),
        },
        schedule: ScheduleConfig {
            mode: ScheduleMode::Due,
            due_hours: 24,
            calendar: None,
        },
        notifications: NotificationsConfig {
            enabled: false,
            discord_webhook_file: None,
        },
        docker: DockerConfig {
            enabled: false,
            staging_dir: None,
            stop_containers: vec![],
            stop_all_stateful: false,
            stage_mounts: vec![],
            postgres_users: Default::default(),
            stop_services: vec![],
            service_paths: vec![],
            min_free_bytes: 1,
            docker_path: "/usr/bin/docker".into(),
            rsync_path: "/usr/bin/rsync".into(),
            systemctl_path: "/usr/bin/systemctl".into(),
        },
    }
}

struct Cli {
    config: PathBuf,
    home: PathBuf,
}

impl Cli {
    fn run(&self, args: &[&str]) -> Output {
        let output = Command::new(env!("CARGO_BIN_EXE_boxup"))
            .arg("--config")
            .arg(&self.config)
            .args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "boxup {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn json(&self, args: &[&str]) -> serde_json::Value {
        serde_json::from_slice(&self.run(args).stdout).unwrap()
    }
}

#[tokio::test]
async fn user_profile_restores_copy_replace_and_undo_through_the_cli() {
    if !borg_1_4_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let home = root.join("home");
    let notes = home.join("notes");
    fs::create_dir_all(&notes).unwrap();
    private(&home, 0o700);
    let todo = notes.join("todo.txt");
    fs::write(&todo, "archived").unwrap();

    let config = profile(&root, &home);
    config.validate().unwrap();
    let config_path = root.join("profile.toml");
    fs::write(&config_path, toml::to_string(&config).unwrap()).unwrap();
    let mut init = Command::new(BORG)
        .args(["init", "--encryption=repokey-blake2"])
        .arg(&config.repository.location)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("BORG_PASSPHRASE_FD", "0")
        .env("BORG_BASE_DIR", root.join("borg-init"))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    init.stdin
        .as_mut()
        .unwrap()
        .write_all(&fs::read(&config.repository.passphrase_file).unwrap())
        .unwrap();
    assert!(init.wait().unwrap().success());
    let backend = BorgBackend::new(&config);
    backend.preflight().await.unwrap();
    backend
        .create(&CreateRequest {
            archive_name: "test-one".into(),
            sources: vec![home.clone()],
            excludes: vec![],
            one_file_system: true,
            exclude_caches: false,
            compression: "lz4".into(),
            upload_rate_kib: None,
        })
        .await
        .unwrap();

    let cli = Cli {
        config: config_path.clone(),
        home: home.clone(),
    };
    let selection = notes.display().to_string();

    // Without --to: a safe copy below ~/Restored/Boxup/HOST.
    let copy = cli.run(&["restore", "test-one", &selection]);
    assert!(String::from_utf8_lossy(&copy.stdout).contains("Restored"));
    let container = home.join("Restored/Boxup/test");
    let copies: Vec<_> = fs::read_dir(&container)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(copies.len(), 1);
    let archive_relative = todo.strip_prefix("/").unwrap();
    assert_eq!(
        fs::read_to_string(copies[0].join(archive_relative)).unwrap(),
        "archived"
    );

    // In place: the live version is kept and can be swapped back and forth.
    fs::write(&todo, "current").unwrap();
    let replaced = cli.run(&["restore", "test-one", &selection, "--in-place", "--yes"]);
    let replaced = String::from_utf8_lossy(&replaced.stdout);
    assert!(replaced.contains("replace"), "{replaced}");
    assert!(replaced.contains("restores undo"), "{replaced}");
    assert_eq!(fs::read_to_string(&todo).unwrap(), "archived");

    let history = cli.json(&["restores", "--json"]);
    let history = history.as_array().unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0]["state"], "applied");
    let id = history[0]["id"].as_str().unwrap().to_owned();
    let kept_root = PathBuf::from(history[0]["kept_root"].as_str().unwrap());
    assert!(kept_root.starts_with(&container));

    cli.run(&["restores", "undo", &id]);
    assert_eq!(fs::read_to_string(&todo).unwrap(), "current");
    cli.run(&["restores", "redo", &id]);
    assert_eq!(fs::read_to_string(&todo).unwrap(), "archived");
    let discarded = cli.json(&["restores", "discard", &id, "--json"]);
    assert_eq!(discarded["state"], "discarded");
    assert!(!kept_root.exists());
    assert_eq!(fs::read_to_string(&todo).unwrap(), "archived");

    // Non-interactive replacement without --yes is refused before Borg.
    let refused = Command::new(env!("CARGO_BIN_EXE_boxup"))
        .arg("--config")
        .arg(&config_path)
        .args(["restore", "test-one", &selection, "--in-place"])
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert_eq!(
        cli.json(&["restores", "--json"]).as_array().unwrap().len(),
        1
    );
}
