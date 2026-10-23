//! End-to-end in-place restore against a real Borg 1.4 binary and a fresh
//! temporary repository. Skips when Borg 1.4 is unavailable.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use boxup::config::*;
use boxup::domain::CreateRequest;
use boxup::restore::journal::RecordState;
use boxup::restore::{
    HomeBinding, InPlaceRequest, RestoreScope, list_restores, restore_in_place, swap_restore,
};
use boxup::{Backend, BorgBackend};

fn borg_1_4() -> Option<PathBuf> {
    let borg = PathBuf::from("/usr/bin/borg");
    let output = std::process::Command::new(&borg)
        .arg("--version")
        .output()
        .ok()?;
    (output.status.success() && String::from_utf8_lossy(&output.stdout).contains("borg 1.4"))
        .then_some(borg)
}

fn profile(root: &Path, borg_path: PathBuf, home: &Path) -> Config {
    let passphrase = root.join("passphrase-fixture");
    fs::write(&passphrase, "test-passphrase\n").unwrap();
    fs::set_permissions(&passphrase, fs::Permissions::from_mode(0o600)).unwrap();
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
            borg_path,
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
            max_bytes: boxup::config::default_index_max_bytes(),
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

fn archive_path(path: &Path) -> String {
    path.strip_prefix("/").unwrap().display().to_string()
}

#[tokio::test]
async fn real_borg_in_place_restore_keeps_previous_versions_and_swaps_back() {
    let Some(borg) = borg_1_4() else { return };
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let home = root.join("home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let app = home.join(".config/app");
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join("settings.toml"), "version = 1\n").unwrap();
    let plugin_source = home.join("workspace/omarchy-plugins/plugins/la.clock");
    fs::create_dir_all(&plugin_source).unwrap();
    fs::write(plugin_source.join("manifest.json"), "{\"id\":\"la.clock\"}").unwrap();
    let plugins = home.join(".config/omarchy/plugins");
    fs::create_dir_all(&plugins).unwrap();
    let plugin_link = plugins.join("la.clock");
    symlink(&plugin_source, &plugin_link).unwrap();

    let config = profile(&root, borg.clone(), &home);
    config.validate().unwrap();
    let passphrase = fs::read(&config.repository.passphrase_file).unwrap();
    let mut init = std::process::Command::new(&borg)
        .args(["init", "--encryption=repokey-blake2"])
        .arg(root.join("repo"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("BORG_PASSPHRASE_FD", "0")
        .env("BORG_BASE_DIR", root.join("borg-init"))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    init.stdin.as_mut().unwrap().write_all(&passphrase).unwrap();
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

    // Damage the live state: edit one file, lose the plugin and its source.
    fs::write(app.join("settings.toml"), "version = 2\n").unwrap();
    fs::write(app.join("added-later"), "new").unwrap();
    fs::remove_file(&plugin_link).unwrap();
    fs::remove_dir_all(home.join("workspace")).unwrap();

    let binding = HomeBinding::from_directory(&home).unwrap();
    let request = InPlaceRequest {
        snapshot: "test-one".into(),
        paths: vec![
            archive_path(&app),
            archive_path(&plugin_link),
            archive_path(&plugin_source),
        ],
        scope: RestoreScope::Session,
        home: Some(binding.clone()),
        requested_by: binding.uid,
        record_seed: None,
        item: Some("omarchy-plugin:la.clock".into()),
        label: Some("Real Borg fixture".into()),
    };
    let record = restore_in_place(&backend, &config, &request, |_| {})
        .await
        .unwrap();

    assert_eq!(record.state, RecordState::Applied);
    assert_eq!(
        fs::read_to_string(app.join("settings.toml")).unwrap(),
        "version = 1\n"
    );
    assert!(!app.join("added-later").exists());
    assert_eq!(fs::read_link(&plugin_link).unwrap(), plugin_source);
    assert!(plugin_source.join("manifest.json").is_file());
    let kept_settings = record
        .entries
        .iter()
        .find(|entry| entry.target == app)
        .unwrap()
        .kept
        .join("settings.toml");
    assert_eq!(fs::read_to_string(&kept_settings).unwrap(), "version = 2\n");

    swap_restore(
        &config,
        &record.id,
        RecordState::Undone,
        RestoreScope::Session,
        binding.uid,
        Some(&binding),
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(app.join("settings.toml")).unwrap(),
        "version = 2\n"
    );
    assert!(app.join("added-later").exists());
    assert!(fs::symlink_metadata(&plugin_link).is_err());
    assert!(!home.join("workspace").exists());

    swap_restore(
        &config,
        &record.id,
        RecordState::Applied,
        RestoreScope::Session,
        binding.uid,
        Some(&binding),
    )
    .unwrap();
    assert_eq!(fs::read_link(&plugin_link).unwrap(), plugin_source);
    let history = list_restores(&config, Some(binding.uid)).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].item.as_deref(), Some("omarchy-plugin:la.clock"));
}
