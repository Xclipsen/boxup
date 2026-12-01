use std::os::unix::fs::symlink;

use super::*;
use crate::restore::test_support::{FakeArchive, FakeEntry, config, extractions, path_of};

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    home: HomeBinding,
    config: Config,
}

fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let home_path = root.join("home");
    fs::create_dir(&home_path).unwrap();
    fs::set_permissions(&home_path, fs::Permissions::from_mode(0o700)).unwrap();
    let home = HomeBinding::from_directory(&home_path).unwrap();
    let mut config = config(&root);
    config.restore.max_files = 1000;
    config.restore.max_bytes = 1_000_000;
    Fixture {
        _temp: temp,
        root,
        home,
        config,
    }
}

fn request(fixture: &Fixture, paths: &[&Path], scope: RestoreScope) -> InPlaceRequest {
    InPlaceRequest {
        snapshot: "test-archive".into(),
        paths: paths.iter().map(|path| path_of(path)).collect(),
        scope,
        home: Some(fixture.home.clone()),
        requested_by: fixture.home.uid,
        record_seed: None,
        item: Some("path:test".into()),
        label: None,
        remap: None,
    }
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

#[tokio::test]
async fn replaces_a_directory_keeps_the_previous_version_and_swaps_back() {
    let fixture = fixture();
    let hypr = fixture.home.path.join(".config/hypr");
    fs::create_dir_all(&hypr).unwrap();
    fs::write(hypr.join("hyprland.conf"), "current").unwrap();
    fs::write(hypr.join("new-only"), "live only").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(
        &hypr.join("hyprland.conf"),
        FakeEntry::File(b"archived".to_vec()),
    );
    archive.add(
        &hypr.join("old-only"),
        FakeEntry::File(b"archive only".to_vec()),
    );

    let record = restore_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &[&hypr], RestoreScope::Session),
        |_| {},
    )
    .await
    .unwrap();

    assert_eq!(record.state, RecordState::Applied);
    assert_eq!(read(&hypr.join("hyprland.conf")), "archived");
    assert_eq!(read(&hypr.join("old-only")), "archive only");
    assert!(!hypr.join("new-only").exists());
    let kept = &record.entries[0].kept;
    assert!(kept.starts_with(fixture.home.restored_root("test")));
    assert_eq!(read(&kept.join("hyprland.conf")), "current");
    assert_eq!(read(&kept.join("new-only")), "live only");
    assert!(!record.staging.exists());

    let uid = fixture.home.uid;
    let undone = swap_restore(
        &fixture.config,
        &record.id,
        RecordState::Undone,
        RestoreScope::Session,
        uid,
        Some(&fixture.home),
    )
    .unwrap();
    assert_eq!(undone.state, RecordState::Undone);
    assert_eq!(read(&hypr.join("hyprland.conf")), "current");
    assert_eq!(read(&kept.join("hyprland.conf")), "archived");

    swap_restore(
        &fixture.config,
        &record.id,
        RecordState::Applied,
        RestoreScope::Session,
        uid,
        Some(&fixture.home),
    )
    .unwrap();
    assert_eq!(read(&hypr.join("hyprland.conf")), "archived");

    let history = list_restores(&fixture.config, Some(uid)).unwrap();
    assert_eq!(history.len(), 1);
    assert!(
        list_restores(&fixture.config, Some(uid + 1))
            .unwrap()
            .is_empty()
    );

    let discarded = discard_restore(
        &fixture.config,
        &record.id,
        RestoreScope::Session,
        uid,
        Some(&fixture.home),
    )
    .unwrap();
    assert_eq!(discarded.state, RecordState::Discarded);
    assert!(!record.kept_root.exists());
    assert_eq!(read(&hypr.join("hyprland.conf")), "archived");
    assert!(
        swap_restore(
            &fixture.config,
            &record.id,
            RecordState::Undone,
            RestoreScope::Session,
            uid,
            Some(&fixture.home),
        )
        .is_err()
    );
}

#[tokio::test]
async fn missing_parents_are_published_once_and_undo_removes_them() {
    let fixture = fixture();
    let plugins = fixture.home.path.join(".config/omarchy/plugins");
    let plugin = plugins.join("la.clock");
    fs::create_dir(fixture.home.path.join(".config")).unwrap();
    let mut archive = FakeArchive::new();
    archive.add(
        &plugin.join("manifest.json"),
        FakeEntry::File(b"{}".to_vec()),
    );
    archive.add(
        &plugins.join("other"),
        FakeEntry::File(b"unselected".to_vec()),
    );

    let record = restore_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &[&plugin], RestoreScope::Session),
        |_| {},
    )
    .await
    .unwrap();

    let omarchy = fixture.home.path.join(".config/omarchy");
    assert_eq!(record.entries.len(), 1);
    assert_eq!(record.entries[0].target, omarchy);
    assert_eq!(record.entries[0].previous, EntryKind::Absent);
    assert_eq!(read(&plugin.join("manifest.json")), "{}");
    assert!(!plugins.join("other").exists());
    let metadata = fs::symlink_metadata(&plugins).unwrap();
    assert_eq!(metadata.uid(), fixture.home.uid);
    assert_eq!(metadata.mode() & 0o777, 0o700);

    swap_restore(
        &fixture.config,
        &record.id,
        RecordState::Undone,
        RestoreScope::Session,
        fixture.home.uid,
        Some(&fixture.home),
    )
    .unwrap();
    assert!(!omarchy.exists());
    assert!(
        record.entries[0]
            .kept
            .join("plugins/la.clock/manifest.json")
            .is_file()
    );
}

#[tokio::test]
async fn symlinks_are_exchanged_never_followed_and_identical_links_are_skipped() {
    let fixture = fixture();
    let outside = fixture.root.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("untouched"), "outside").unwrap();
    let plugins = fixture.home.path.join(".config/omarchy/plugins");
    fs::create_dir_all(&plugins).unwrap();
    let source = fixture.home.path.join("workspace/plugins/la.clock");
    fs::create_dir_all(&source).unwrap();
    let same = plugins.join("la.clock");
    symlink(&source, &same).unwrap();
    let moved = plugins.join("la.tv-mode");
    symlink(&outside, &moved).unwrap();

    let mut archive = FakeArchive::new();
    archive.add(&same, FakeEntry::Symlink(source.display().to_string()));
    archive.add(
        &moved.join("manifest.json"),
        FakeEntry::File(b"tv".to_vec()),
    );

    let plan = plan_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &[&same, &moved], RestoreScope::Session),
    )
    .await
    .unwrap();
    let actions: Vec<_> = plan.entries.iter().map(|entry| entry.action).collect();
    assert_eq!(actions, [PlannedAction::Unchanged, PlannedAction::Replace]);

    let record = restore_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &[&same, &moved], RestoreScope::Session),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(record.entries.len(), 1);
    assert_eq!(read(&moved.join("manifest.json")), "tv");
    assert!(
        !fs::symlink_metadata(&moved)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(
        fs::symlink_metadata(&record.entries[0].kept)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(read(&outside.join("untouched")), "outside");
    assert!(!outside.join("manifest.json").exists());

    let error = restore_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &[&same], RestoreScope::Session),
        |_| {},
    )
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("already match"));
}

#[tokio::test]
async fn session_scope_refuses_other_paths_and_foreign_owners_before_extraction() {
    let fixture = fixture();
    let outside = fixture.root.join("etc/hosts");
    let mut archive = FakeArchive::new();
    archive.add(&outside, FakeEntry::File(b"hosts".to_vec()));
    let foreign = fixture.home.path.join("foreign");
    archive.add_owned(
        &foreign,
        FakeEntry::File(b"root".to_vec()),
        fixture.home.uid + 1,
    );
    let restored = fixture.home.restored_root("test").join("x");
    archive.add(&restored, FakeEntry::File(b"kept".to_vec()));

    for path in [&outside, &foreign, &restored] {
        assert!(
            restore_in_place(
                &archive,
                &fixture.config,
                &request(&fixture, &[path], RestoreScope::Session),
                |_| {},
            )
            .await
            .is_err()
        );
    }
    assert_eq!(extractions(&archive), 0);
    assert!(
        restore_in_place(
            &archive,
            &fixture.config,
            &request(
                &fixture,
                &[&fixture.home.path.clone()],
                RestoreScope::Session
            ),
            |_| {},
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn failed_verification_publishes_nothing() {
    let fixture = fixture();
    let file = fixture.home.path.join("notes.txt");
    fs::write(&file, "current").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&file, FakeEntry::File(b"archived".to_vec()));
    archive.corrupt_extraction = true;

    assert!(
        restore_in_place(
            &archive,
            &fixture.config,
            &request(&fixture, &[&file], RestoreScope::Session),
            |_| {},
        )
        .await
        .is_err()
    );
    assert_eq!(read(&file), "current");
    let history = list_restores(&fixture.config, None).unwrap();
    assert_eq!(history[0].state, RecordState::Failed);
    assert!(!history[0].staging.exists());
    assert!(!history[0].kept_root.exists());
}

#[tokio::test]
async fn failure_after_a_published_entry_reverts_the_whole_restore() {
    let fixture = fixture();
    let first = fixture.home.path.join("a.txt");
    let second = fixture.home.path.join("b.txt");
    fs::write(&first, "current a").unwrap();
    fs::write(&second, "current b").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&first, FakeEntry::File(b"archived a".to_vec()));
    archive.add(&second, FakeEntry::File(b"archived b".to_vec()));

    FAIL_PUBLISH_AT.with(|cell| cell.set(Some(1)));
    let result = restore_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &[&first, &second], RestoreScope::Session),
        |_| {},
    )
    .await;
    FAIL_PUBLISH_AT.with(|cell| cell.set(None));

    assert!(result.is_err());
    assert_eq!(read(&first), "current a");
    assert_eq!(read(&second), "current b");
    let record = &list_restores(&fixture.config, None).unwrap()[0];
    assert_eq!(record.state, RecordState::Failed);
    assert!(
        record
            .entries
            .iter()
            .all(|entry| entry.state == EntryState::Pending)
    );
}

fn exchange(first: &Path, second: &Path) {
    rename_at(
        &EntryAt::open(first, None).unwrap(),
        &EntryAt::open(second, None).unwrap(),
        RenameFlags::RENAME_EXCHANGE,
    )
    .unwrap();
}

/// A record of a publication that crashed right after the exchange of
/// `settings.json` and before the previous version was kept. `previous` is
/// what the record claims was live before.
fn crashed_publication(fixture: &Fixture, previous: EntryKind) -> RestoreRecord {
    crashed_publication_at(fixture, "settings.json", previous)
}

/// Like [`crashed_publication`], for a target at `relative` below the home.
fn crashed_publication_at(fixture: &Fixture, relative: &str, previous: EntryKind) -> RestoreRecord {
    let target = fixture.home.path.join(relative);
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::write(&target, "previous").unwrap();
    let staging = fixture.config.restore.staging_dir.join("inplace-crashed");
    fs::create_dir_all(&staging).unwrap();
    let staged = staging.join("settings.json");
    fs::write(&staged, "restored").unwrap();
    let staged_metadata = fs::symlink_metadata(&staged).unwrap();
    exchange(&staged, &target);
    let kept_root = fixture.home.restored_root("test").join("before-crash");
    fs::create_dir_all(&kept_root).unwrap();
    let kept = kept_root.join(path_of(&target));
    fs::create_dir_all(kept.parent().unwrap()).unwrap();
    let record = RestoreRecord {
        version: RECORD_VERSION,
        id: "20261024T000000Z-crash".into(),
        host: "test".into(),
        requested_by: fixture.home.uid,
        created_at: utc_now(),
        updated_at: utc_now(),
        snapshot: "test-archive".into(),
        snapshot_id: "a".repeat(64),
        item: None,
        label: None,
        state: RecordState::Publishing,
        files: 1,
        bytes: 8,
        kept_root,
        staging,
        kept_bytes: 0,
        entries: vec![RecordEntry {
            archive_path: path_of(&target),
            target,
            kept,
            staged,
            staged_inode: (staged_metadata.dev(), staged_metadata.ino()),
            previous,
            state: EntryState::Pending,
        }],
    };
    fs::create_dir_all(crate::restore::journal::records_dir(
        &fixture.config.backup.state_dir,
    ))
    .unwrap();
    crate::restore::journal::create_record(&fixture.config.backup.state_dir, &record).unwrap();
    record
}

#[tokio::test]
async fn interrupted_publication_is_reconciled_and_can_be_undone() {
    let fixture = fixture();
    let record = crashed_publication(&fixture, EntryKind::File);
    let (target, kept, staging) = (
        record.entries[0].target.clone(),
        record.entries[0].kept.clone(),
        record.staging.clone(),
    );

    let recovered = recover_interrupted_restores(&fixture.config).unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].state, RecordState::Partial);
    assert_eq!(read(&target), "restored");
    assert_eq!(read(&kept), "previous");
    assert!(!staging.exists());

    swap_restore(
        &fixture.config,
        &record.id,
        RecordState::Undone,
        RestoreScope::Session,
        fixture.home.uid,
        Some(&fixture.home),
    )
    .unwrap();
    assert_eq!(read(&target), "previous");
}

#[tokio::test]
async fn other_users_cannot_change_a_session_restore() {
    let fixture = fixture();
    let file = fixture.home.path.join("notes.txt");
    fs::write(&file, "current").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&file, FakeEntry::File(b"archived".to_vec()));
    let record = restore_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &[&file], RestoreScope::Session),
        |_| {},
    )
    .await
    .unwrap();
    let stranger = fixture.home.uid + 1;
    for result in [
        swap_restore(
            &fixture.config,
            &record.id,
            RecordState::Undone,
            RestoreScope::Session,
            stranger,
            Some(&fixture.home),
        ),
        discard_restore(
            &fixture.config,
            &record.id,
            RestoreScope::Session,
            stranger,
            Some(&fixture.home),
        ),
    ] {
        assert!(result.is_err());
    }
    assert_eq!(read(&file), "archived");
}

#[test]
fn publication_roots_refuse_symlinked_parents_and_file_parents() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let real = root.join("real");
    fs::create_dir(&real).unwrap();
    symlink(&real, root.join("link")).unwrap();
    fs::write(root.join("file"), "x").unwrap();
    for target in [root.join("link/child"), root.join("file/child")] {
        assert!(publication_roots(&[path_of(&target)]).is_err());
    }
    let missing = root.join("Bewerbungen");
    let selected = [missing.join("CV"), missing.join("Minijobs")].map(|path| path_of(&path));
    assert_eq!(publication_roots(&selected).unwrap(), [path_of(&missing)]);
}

#[test]
fn borg_modes_are_parsed_with_special_bits() {
    assert_eq!(parse_mode("drwxr-xr-x"), Some(0o755));
    assert_eq!(parse_mode("-rwsr-xr-x"), Some(0o4755));
    assert_eq!(parse_mode("drwxrwxrwt"), Some(0o1777));
    assert_eq!(parse_mode("-rw-r-S---"), Some(0o2640));
    assert_eq!(parse_mode("bogus"), None);
}

fn old_owner() -> u32 {
    nix::unistd::Uid::effective().as_raw().wrapping_add(4242)
}

/// Archive of another installation whose home `home/olduser` belongs to a
/// different uid. Every directory is added explicitly with that owner.
fn foreign_home_archive(directories: &[&str], files: &[(&str, &[u8])]) -> FakeArchive {
    let mut archive = FakeArchive::new();
    let owner = old_owner();
    archive.add_owned(Path::new("/home/olduser"), FakeEntry::Directory, owner);
    for directory in directories {
        archive.add_owned(
            &Path::new("/home/olduser").join(directory),
            FakeEntry::Directory,
            owner,
        );
    }
    for (file, content) in files {
        archive.add_owned(
            &Path::new("/home/olduser").join(file),
            FakeEntry::File(content.to_vec()),
            owner,
        );
    }
    archive
}

fn remap_request(fixture: &Fixture, paths: &[&str]) -> InPlaceRequest {
    InPlaceRequest {
        snapshot: "test-archive".into(),
        paths: paths.iter().map(|path| (*path).to_owned()).collect(),
        scope: RestoreScope::Admin,
        home: None,
        requested_by: 0,
        record_seed: None,
        item: None,
        label: None,
        remap: Some(HomeRemap {
            from: "home/olduser".into(),
            to: fixture.home.clone(),
        }),
    }
}

#[test]
fn home_remap_maps_only_paths_below_the_archived_home() {
    let fixture = fixture();
    let remap = HomeRemap {
        from: "home/olduser".into(),
        to: fixture.home.clone(),
    };
    remap.validate().unwrap();
    assert_eq!(
        remap.target_of("home/olduser/.config/hypr").unwrap(),
        fixture.home.path.join(".config/hypr")
    );
    assert_eq!(
        remap
            .archive_of(&fixture.home.path.join(".config/hypr"))
            .unwrap(),
        "home/olduser/.config/hypr"
    );
    for outside in [
        "home/olduser",
        "home/olduser2/x",
        "home/other/x",
        "etc/passwd",
    ] {
        assert!(remap.target_of(outside).is_err(), "{outside}");
    }
    assert!(remap.archive_of(&fixture.home.path).is_err());
    assert!(remap.archive_of(&fixture.root.join("outside")).is_err());
    for from in ["root", "home/a", "var/home/a"] {
        let candidate = HomeRemap {
            from: from.into(),
            to: fixture.home.clone(),
        };
        assert!(candidate.validate().is_ok(), "{from}");
    }
    for from in [
        "etc",
        "home",
        "home/a/b",
        "usr/home/a",
        "home/../etc",
        "/home/a",
        "",
    ] {
        let candidate = HomeRemap {
            from: from.into(),
            to: fixture.home.clone(),
        };
        assert!(candidate.validate().is_err(), "{from}");
    }
}

#[tokio::test]
async fn home_remap_replaces_into_the_new_home_and_undo_restores_it() {
    let fixture = fixture();
    let hypr = fixture.home.path.join(".config/hypr");
    fs::create_dir_all(&hypr).unwrap();
    fs::write(hypr.join("hyprland.conf"), "current").unwrap();
    let archive = foreign_home_archive(
        &[".config", ".config/hypr"],
        &[(".config/hypr/hyprland.conf", b"archived")],
    );
    let request = remap_request(&fixture, &["home/olduser/.config/hypr"]);

    let plan = plan_in_place(&archive, &fixture.config, &request)
        .await
        .unwrap();
    assert_eq!(plan.entries.len(), 1);
    assert_eq!(plan.entries[0].archive_path, "home/olduser/.config/hypr");
    assert_eq!(plan.entries[0].target, hypr);
    assert_eq!(plan.entries[0].action, PlannedAction::Replace);

    let record = restore_in_place(&archive, &fixture.config, &request, |_| {})
        .await
        .unwrap();
    assert_eq!(record.state, RecordState::Applied);
    assert_eq!(read(&hypr.join("hyprland.conf")), "archived");
    let metadata = fs::symlink_metadata(hypr.join("hyprland.conf")).unwrap();
    assert_eq!(metadata.uid(), fixture.home.uid);
    assert_eq!(metadata.gid(), fixture.home.gid);
    assert_eq!(metadata.mode() & 0o7777, 0o600);
    let entry = &record.entries[0];
    assert_eq!(entry.archive_path, "home/olduser/.config/hypr");
    assert_eq!(entry.target, hypr);
    assert!(entry.kept.starts_with(fixture.home.restored_root("test")));
    assert!(entry.kept.ends_with(path_of(&hypr)));
    assert_eq!(read(&entry.kept.join("hyprland.conf")), "current");

    swap_restore(
        &fixture.config,
        &record.id,
        RecordState::Undone,
        RestoreScope::Admin,
        0,
        None,
    )
    .unwrap();
    assert_eq!(read(&hypr.join("hyprland.conf")), "current");
}

#[tokio::test]
async fn home_remap_publishes_missing_parents_with_the_new_owner() {
    let fixture = fixture();
    let archive = foreign_home_archive(
        &[
            ".config",
            ".config/omarchy",
            ".config/omarchy/plugins",
            ".config/omarchy/plugins/la.clock",
        ],
        &[
            (".config/omarchy/plugins/la.clock/manifest.json", b"{}"),
            (".config/omarchy/plugins/other", b"unselected"),
        ],
    );
    let request = remap_request(&fixture, &["home/olduser/.config/omarchy/plugins/la.clock"]);

    let record = restore_in_place(&archive, &fixture.config, &request, |_| {})
        .await
        .unwrap();

    let config_dir = fixture.home.path.join(".config");
    assert_eq!(record.entries.len(), 1);
    assert_eq!(record.entries[0].archive_path, "home/olduser/.config");
    assert_eq!(record.entries[0].target, config_dir);
    assert_eq!(record.entries[0].previous, EntryKind::Absent);
    let plugin = config_dir.join("omarchy/plugins/la.clock");
    assert_eq!(read(&plugin.join("manifest.json")), "{}");
    assert!(!config_dir.join("omarchy/plugins/other").exists());
    for directory in [
        config_dir.clone(),
        config_dir.join("omarchy"),
        config_dir.join("omarchy/plugins"),
    ] {
        let metadata = fs::symlink_metadata(&directory).unwrap();
        assert_eq!(metadata.uid(), fixture.home.uid);
        assert_eq!(metadata.gid(), fixture.home.gid);
        assert_eq!(metadata.mode() & 0o777, 0o700);
    }

    swap_restore(
        &fixture.config,
        &record.id,
        RecordState::Undone,
        RestoreScope::Admin,
        0,
        None,
    )
    .unwrap();
    assert!(!config_dir.exists());
}

#[tokio::test]
async fn home_remap_refuses_foreign_owners_other_paths_and_session_scope() {
    let fixture = fixture();
    let mut archive = foreign_home_archive(&[".config", ".ssh"], &[(".config/app.conf", b"app")]);
    archive.add_owned(
        Path::new("/home/olduser/.ssh/authorized_keys"),
        FakeEntry::File(b"keys".to_vec()),
        old_owner().wrapping_add(1),
    );
    archive.add(
        Path::new("/home/other/file"),
        FakeEntry::File(b"x".to_vec()),
    );
    archive.add(Path::new("/etc/hosts"), FakeEntry::File(b"hosts".to_vec()));

    let mut cases = vec![
        // An entry of another owner below the selection.
        remap_request(&fixture, &["home/olduser/.ssh"]),
        // Paths outside the remapped home, including the home itself.
        remap_request(&fixture, &["home/other/file"]),
        remap_request(&fixture, &["etc/hosts"]),
        remap_request(&fixture, &["home/olduser"]),
        remap_request(&fixture, &["home/olduser/.config/app.conf", "etc/hosts"]),
    ];
    // Session scope never remaps.
    let mut session = remap_request(&fixture, &["home/olduser/.config/app.conf"]);
    session.scope = RestoreScope::Session;
    session.home = Some(fixture.home.clone());
    session.requested_by = fixture.home.uid;
    cases.push(session);
    // A system path cannot be declared a home.
    let mut system = remap_request(&fixture, &["etc/hosts"]);
    system.remap.as_mut().unwrap().from = "etc".into();
    cases.push(system);
    // The bound home must be the remap target.
    let other_home_path = fixture.root.join("other-home");
    fs::create_dir(&other_home_path).unwrap();
    fs::set_permissions(&other_home_path, fs::Permissions::from_mode(0o700)).unwrap();
    let mut mismatch = remap_request(&fixture, &["home/olduser/.config/app.conf"]);
    mismatch.home = Some(HomeBinding::from_directory(&other_home_path).unwrap());
    cases.push(mismatch);

    for request in &cases {
        assert!(
            restore_in_place(&archive, &fixture.config, request, |_| {})
                .await
                .is_err(),
            "{:?}",
            request.paths
        );
    }
    assert_eq!(extractions(&archive), 0);
    assert!(!fixture.home.path.join(".ssh").exists());
    assert!(!fixture.home.path.join(".config").exists());

    // The same archive restores a selection that belongs to the old owner.
    let record = restore_in_place(
        &archive,
        &fixture.config,
        &remap_request(&fixture, &["home/olduser/.config/app.conf"]),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(read(&fixture.home.path.join(".config/app.conf")), "app");
    assert_eq!(record.entries[0].target, fixture.home.path.join(".config"));
}

#[test]
fn restored_root_is_created_privately_without_following_links() {
    let first = fixture();
    let restored = first.home.prepare_restored_root("test").unwrap();
    assert_eq!(restored, first.home.restored_root("test"));
    let metadata = fs::symlink_metadata(&restored).unwrap();
    assert_eq!(metadata.mode() & 0o777, 0o700);
    assert!(first.home.prepare_restored_root("../escape").is_err());

    let other = fixture();
    let outside = other.root.join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, other.home.path.join("Restored")).unwrap();
    assert!(other.home.prepare_restored_root("test").is_err());
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

/// Simulated owners, devices, mounts and mount table for this test thread;
/// cleared on drop. Tests run unprivileged and cannot create the real thing.
struct Seams;

impl Seams {
    fn identity(&self, path: &Path, change: impl FnOnce(&mut crate::restore::fsops::FakeIdentity)) {
        let inode = fs::symlink_metadata(path).unwrap().ino();
        crate::restore::fsops::FAKE_IDENTITY.with(|fake| {
            change(fake.borrow_mut().entry(inode).or_default());
        });
    }

    fn owner(&self, path: &Path, uid: u32) {
        self.identity(path, |fake| fake.uid = Some(uid));
    }

    /// Another device number, as a btrfs subvolume or another filesystem has.
    fn device(&self, path: &Path, device: u64) {
        self.identity(path, |fake| fake.device = Some(device));
    }

    /// Another mount, as the root of a mount (including a bind mount) has.
    fn mount(&self, path: &Path, mount: u64) {
        self.identity(path, |fake| fake.mount = Some(mount));
    }

    fn mountinfo(&self, text: &str) {
        crate::restore::fsops::FAKE_MOUNTINFO.with(|fake| {
            *fake.borrow_mut() = Some(text.as_bytes().to_vec());
        });
    }
}

impl Drop for Seams {
    fn drop(&mut self) {
        crate::restore::fsops::FAKE_IDENTITY.with(|fake| fake.borrow_mut().clear());
        crate::restore::fsops::FAKE_MOUNTINFO.with(|fake| *fake.borrow_mut() = None);
    }
}

fn is_foreign_owner(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<crate::restore::ForeignOwner>()
        .is_some()
}

fn swap(fixture: &Fixture, id: &str, desired: RecordState) -> Result<RestoreRecord> {
    swap_restore(
        &fixture.config,
        id,
        desired,
        RestoreScope::Session,
        fixture.home.uid,
        Some(&fixture.home),
    )
}

#[test]
fn symlinked_ancestors_never_redirect_removal_or_counting() {
    let fixture = fixture();
    let uid = fixture.home.uid;
    let outside = fixture.root.join("outside");
    fs::create_dir_all(outside.join("victim")).unwrap();
    fs::write(outside.join("victim/file"), "outside").unwrap();
    let kept = fixture.home.path.join("kept");
    fs::create_dir(&kept).unwrap();
    symlink(&outside, kept.join("link")).unwrap();
    let through_link = kept.join("link/victim");

    for owner in [None, Some(uid)] {
        assert!(remove_tree_no_follow(&through_link.join("file"), owner).is_err());
        assert!(remove_tree_no_follow(&through_link, owner).is_err());
        assert!(remove_empty_tree_no_follow(&through_link, owner).is_err());
        assert!(tree_bytes(&through_link, owner).is_err());
    }
    assert_eq!(read(&outside.join("victim/file")), "outside");

    // Removing the tree that holds the link removes only the link.
    fs::write(kept.join("own"), "own").unwrap();
    assert_eq!(tree_bytes(&kept, Some(uid)).unwrap(), 3);
    remove_tree_no_follow(&kept, Some(uid)).unwrap();
    assert!(!kept.exists());
    assert_eq!(read(&outside.join("victim/file")), "outside");
}

#[tokio::test]
async fn discard_removes_links_in_kept_versions_without_following_them() {
    let fixture = fixture();
    let hypr = fixture.home.path.join(".config/hypr");
    fs::create_dir_all(&hypr).unwrap();
    fs::write(hypr.join("hyprland.conf"), "current").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(
        &hypr.join("hyprland.conf"),
        FakeEntry::File(b"archived".to_vec()),
    );
    let record = restore_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &[&hypr], RestoreScope::Session),
        |_| {},
    )
    .await
    .unwrap();
    // The owner replaces an ancestor inside the kept tree by a link to a
    // directory outside the home with the same layout.
    let outside = fixture.root.join("outside");
    fs::create_dir_all(outside.join("hypr")).unwrap();
    fs::write(outside.join("hypr/hyprland.conf"), "outside").unwrap();
    let kept_config = record.entries[0].kept.parent().unwrap();
    fs::remove_dir_all(kept_config).unwrap();
    symlink(&outside, kept_config).unwrap();

    let discarded = discard_restore(
        &fixture.config,
        &record.id,
        RestoreScope::Session,
        fixture.home.uid,
        Some(&fixture.home),
    )
    .unwrap();
    assert_eq!(discarded.state, RecordState::Discarded);
    assert!(!record.kept_root.exists());
    assert_eq!(read(&outside.join("hypr/hyprland.conf")), "outside");
    assert_eq!(read(&hypr.join("hyprland.conf")), "archived");
}

#[tokio::test]
async fn session_discard_refuses_kept_directories_of_another_owner() {
    let fixture = fixture();
    let app = fixture.home.path.join(".config/app");
    fs::create_dir_all(app.join("nested")).unwrap();
    fs::write(app.join("a.conf"), "current a").unwrap();
    fs::write(app.join("nested/b.conf"), "current b").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&app.join("a.conf"), FakeEntry::File(b"archived".to_vec()));
    let record = restore_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &[&app], RestoreScope::Session),
        |_| {},
    )
    .await
    .unwrap();
    let kept = record.entries[0].kept.clone();

    let seams = Seams;
    seams.owner(&kept.join("nested"), fixture.home.uid + 1);
    let error = discard_restore(
        &fixture.config,
        &record.id,
        RestoreScope::Session,
        fixture.home.uid,
        Some(&fixture.home),
    )
    .unwrap_err();
    assert!(is_foreign_owner(&error), "{error:#}");
    assert_eq!(read(&kept.join("a.conf")), "current a");
    assert_eq!(read(&kept.join("nested/b.conf")), "current b");
    assert_eq!(
        list_restores(&fixture.config, None).unwrap()[0].state,
        RecordState::Applied
    );

    discard_restore(&fixture.config, &record.id, RestoreScope::Admin, 0, None).unwrap();
    assert!(!record.kept_root.exists());
}

#[tokio::test]
async fn session_restores_require_owned_live_parents_and_targets() {
    let fixture = fixture();
    let config_dir = fixture.home.path.join(".config");
    let hypr = config_dir.join("hypr");
    fs::create_dir_all(&hypr).unwrap();
    fs::write(hypr.join("hyprland.conf"), "current").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(
        &hypr.join("hyprland.conf"),
        FakeEntry::File(b"archived".to_vec()),
    );
    let stranger = fixture.home.uid + 1;
    let session = request(&fixture, &[&hypr], RestoreScope::Session);

    for foreign in [&config_dir, &hypr] {
        let seams = Seams;
        seams.owner(foreign, stranger);
        let error = plan_in_place(&archive, &fixture.config, &session)
            .await
            .unwrap_err();
        assert!(is_foreign_owner(&error), "{error:#}");
        let error = restore_in_place(&archive, &fixture.config, &session, |_| {})
            .await
            .unwrap_err();
        assert!(is_foreign_owner(&error), "{error:#}");
        plan_in_place(
            &archive,
            &fixture.config,
            &request(&fixture, &[&hypr], RestoreScope::Admin),
        )
        .await
        .unwrap();
    }
    assert_eq!(extractions(&archive), 0);
    assert_eq!(read(&hypr.join("hyprland.conf")), "current");

    let record = restore_in_place(&archive, &fixture.config, &session, |_| {})
        .await
        .unwrap();
    let seams = Seams;
    seams.owner(record.entries[0].kept.parent().unwrap(), stranger);
    let error = swap(&fixture, &record.id, RecordState::Undone).unwrap_err();
    assert!(is_foreign_owner(&error), "{error:#}");
    assert_eq!(read(&hypr.join("hyprland.conf")), "archived");
    drop(seams);
    swap(&fixture, &record.id, RecordState::Undone).unwrap();
    assert_eq!(read(&hypr.join("hyprland.conf")), "current");
}

#[test]
fn private_directory_chain_adopts_only_directories_of_the_owner() {
    let fixture = fixture();
    let (uid, gid) = (fixture.home.uid, fixture.home.gid);
    let existing = fixture.home.path.join("Restored");
    fs::create_dir(&existing).unwrap();
    fs::set_permissions(&existing, fs::Permissions::from_mode(0o700)).unwrap();
    let seams = Seams;
    for foreign in [0, uid + 1] {
        seams.owner(&existing, foreign);
        assert!(
            private_directory_chain(&fixture.home.path, &["Restored", "Boxup"], (uid, gid))
                .is_err()
        );
        assert!(!existing.join("Boxup").exists());
    }
    // A root-owned directory is adopted only for root.
    seams.owner(&existing, 0);
    private_directory_chain(&fixture.home.path, &["Restored"], (0, gid)).unwrap();
    drop(seams);
    private_directory_chain(&fixture.home.path, &["Restored", "Boxup"], (uid, gid)).unwrap();
}

#[test]
fn recovery_scans_every_record_beyond_the_listing_limit() {
    let fixture = fixture();
    let state = &fixture.config.backup.state_dir;
    let directory = crate::restore::journal::records_dir(state);
    fs::create_dir_all(&directory).unwrap();
    let staging = fixture.config.restore.staging_dir.join("inplace-old");
    fs::create_dir_all(&staging).unwrap();
    let kept_root = fixture.home.restored_root("test").join("before-old");
    fs::create_dir_all(&kept_root).unwrap();
    let write = |id: String, state: RecordState| {
        let record = RestoreRecord {
            version: RECORD_VERSION,
            id: id.clone(),
            host: "test".into(),
            requested_by: fixture.home.uid,
            created_at: utc_now(),
            updated_at: utc_now(),
            snapshot: "test-archive".into(),
            snapshot_id: "a".repeat(64),
            item: None,
            label: None,
            state,
            files: 0,
            bytes: 0,
            kept_root: kept_root.clone(),
            staging: staging.clone(),
            kept_bytes: 0,
            entries: Vec::new(),
        };
        let path = directory.join(format!("{id}.json"));
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    };
    write("20200101T000000Z-old".into(), RecordState::Prepared);
    for index in 0..600 {
        write(
            format!("20261024T000000Z-n{index:04}"),
            RecordState::Applied,
        );
    }
    let listed = list_records(state).unwrap();
    assert_eq!(listed.len(), 500);
    assert!(
        listed
            .iter()
            .all(|record| record.id != "20200101T000000Z-old")
    );

    let recovered = recover_interrupted_restores(&fixture.config).unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].id, "20200101T000000Z-old");
    assert_eq!(recovered[0].state, RecordState::Failed);
    assert!(!staging.exists());
    // The empty kept directory of a restore that never published is removed.
    assert!(!kept_root.exists());
}

#[tokio::test]
async fn overlapping_restores_are_undone_and_redone_newest_first() {
    let fixture = fixture();
    let notes = fixture.home.path.join("notes");
    let file = notes.join("todo.txt");
    fs::create_dir(&notes).unwrap();
    fs::write(&file, "original").unwrap();
    let archive = |content: &[u8]| {
        let mut archive = FakeArchive::new();
        archive.add(&file, FakeEntry::File(content.to_vec()));
        archive
    };
    // A directory restore, then a restore of a file inside it.
    let first = restore_in_place(
        &archive(b"first"),
        &fixture.config,
        &request(&fixture, &[&notes], RestoreScope::Session),
        |_| {},
    )
    .await
    .unwrap();
    let second = restore_in_place(
        &archive(b"second"),
        &fixture.config,
        &request(&fixture, &[&file], RestoreScope::Session),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(read(&file), "second");

    let error = swap(&fixture, &first.id, RecordState::Undone).unwrap_err();
    assert!(
        format!("{error:#}").contains(&format!("undo the newer restore {} first", second.id)),
        "{error:#}"
    );
    assert_eq!(read(&file), "second");
    let undone = swap(&fixture, &second.id, RecordState::Undone).unwrap();
    assert_eq!(undone.kept_bytes, "second".len() as u64);
    assert_eq!(read(&file), "first");
    swap(&fixture, &first.id, RecordState::Undone).unwrap();
    assert_eq!(read(&file), "original");

    // Redo follows the same order.
    swap(&fixture, &second.id, RecordState::Applied).unwrap();
    assert!(swap(&fixture, &first.id, RecordState::Applied).is_err());
    assert_eq!(read(&file), "second");
    swap(&fixture, &second.id, RecordState::Undone).unwrap();
    swap(&fixture, &first.id, RecordState::Applied).unwrap();
    assert_eq!(read(&file), "first");
}

#[tokio::test]
async fn mount_points_in_live_targets_are_refused_and_never_crossed() {
    let fixture = fixture();
    let data = fixture.home.path.join("my data");
    fs::create_dir_all(data.join("mnt")).unwrap();
    fs::write(data.join("mnt/file"), "mounted").unwrap();
    fs::write(data.join("top"), "top").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&data.join("file"), FakeEntry::File(b"archived".to_vec()));
    let seams = Seams;
    let mount_point = data.join("mnt").display().to_string().replace(' ', "\\040");
    seams.mountinfo(&format!(
        "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n36 1 0:40 / {mount_point} rw - fuse.x x rw\n"
    ));
    for scope in [RestoreScope::Session, RestoreScope::Admin] {
        let request = request(&fixture, &[&data], scope);
        let error = plan_in_place(&archive, &fixture.config, &request)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("mount point"), "{error:#}");
        assert!(
            restore_in_place(&archive, &fixture.config, &request, |_| {})
                .await
                .is_err()
        );
    }
    assert_eq!(extractions(&archive), 0);

    // Removal and counting never enter another mount, also one on the same
    // device such as a bind mount.
    seams.mount(&data.join("mnt"), u64::MAX);
    assert_eq!(tree_bytes(&data, None).unwrap(), 3);
    let error = remove_tree_no_follow(&data, None).unwrap_err();
    assert!(format!("{error:#}").contains("mount point"), "{error:#}");
    assert_eq!(read(&data.join("mnt/file")), "mounted");
    assert_eq!(read(&data.join("top")), "top");
}

#[tokio::test]
async fn btrfs_subvolumes_in_kept_versions_are_counted_and_discarded() {
    let fixture = fixture();
    let app = fixture.home.path.join("app");
    fs::create_dir_all(app.join("subvolume")).unwrap();
    fs::write(app.join("a.conf"), "current a").unwrap();
    fs::write(app.join("subvolume/b.conf"), "current b").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&app.join("a.conf"), FakeEntry::File(b"archived".to_vec()));
    let record = restore_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &[&app], RestoreScope::Session),
        |_| {},
    )
    .await
    .unwrap();
    let kept = record.entries[0].kept.clone();

    // A nested subvolume has its own device number but is no mount.
    let seams = Seams;
    seams.device(&kept.join("subvolume"), u64::MAX);
    assert_eq!(tree_bytes(&kept, Some(fixture.home.uid)).unwrap(), 18);
    discard_restore(
        &fixture.config,
        &record.id,
        RestoreScope::Session,
        fixture.home.uid,
        Some(&fixture.home),
    )
    .unwrap();
    assert!(!record.kept_root.exists());
}

#[tokio::test]
async fn undo_redo_and_discard_refuse_mount_points() {
    let fixture = fixture();
    let data = fixture.home.path.join("data");
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("file"), "current").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&data.join("file"), FakeEntry::File(b"archived".to_vec()));
    let record = restore_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &[&data], RestoreScope::Session),
        |_| {},
    )
    .await
    .unwrap();
    let kept = record.entries[0].kept.clone();
    let mount_table = |mount_point: &Path| {
        format!(
            "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n36 1 0:40 / {} rw - fuse.x x rw\n",
            mount_point.display()
        )
    };

    let seams = Seams;
    fs::create_dir(data.join("mnt")).unwrap();
    seams.mountinfo(&mount_table(&data.join("mnt")));
    let error = swap(&fixture, &record.id, RecordState::Undone).unwrap_err();
    assert!(format!("{error:#}").contains("mount point"), "{error:#}");
    assert_eq!(read(&data.join("file")), "archived");
    fs::remove_dir(data.join("mnt")).unwrap();

    seams.mountinfo(&mount_table(&kept.join("mnt")));
    let error = swap(&fixture, &record.id, RecordState::Undone).unwrap_err();
    assert!(format!("{error:#}").contains("mount point"), "{error:#}");
    let error = discard_restore(
        &fixture.config,
        &record.id,
        RestoreScope::Session,
        fixture.home.uid,
        Some(&fixture.home),
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("mount point"), "{error:#}");
    assert_eq!(read(&kept.join("file")), "current");

    drop(seams);
    swap(&fixture, &record.id, RecordState::Undone).unwrap();
    assert_eq!(read(&data.join("file")), "current");
}

#[tokio::test]
async fn recovery_keeps_a_previous_version_the_record_did_not_expect() {
    let fixture = fixture();
    let record = crashed_publication(&fixture, EntryKind::Absent);
    let recovered = recover_interrupted_restores(&fixture.config).unwrap();
    assert_eq!(recovered[0].state, RecordState::Partial);
    assert_eq!(read(&record.entries[0].target), "restored");
    assert_eq!(read(&record.entries[0].kept), "previous");
    assert!(!record.staging.exists());
}

#[test]
fn recovery_keeps_the_previous_version_when_the_target_parent_was_replaced() {
    let fixture = fixture();
    let record = crashed_publication_at(&fixture, "app/settings.json", EntryKind::File);
    let entry = record.entries[0].clone();
    // Before recovery, the owner renames the target's parent away and puts a
    // symlink to another directory in its place.
    let app = fixture.home.path.join("app");
    let outside = fixture.root.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("settings.json"), "outside").unwrap();
    fs::rename(&app, fixture.home.path.join("app-moved")).unwrap();
    symlink(&outside, &app).unwrap();

    let recovered = recover_interrupted_restores(&fixture.config).unwrap();
    assert_eq!(recovered[0].state, RecordState::Partial);
    assert_eq!(recovered[0].entries[0].state, EntryState::Published);
    assert_eq!(read(&entry.kept), "previous");
    assert_eq!(
        read(&fixture.home.path.join("app-moved/settings.json")),
        "restored"
    );
    assert_eq!(read(&outside.join("settings.json")), "outside");
    assert!(!record.staging.exists());
}

#[test]
fn recovery_leaves_a_previous_version_in_staging_when_it_cannot_be_kept() {
    let fixture = fixture();
    let record = crashed_publication_at(&fixture, "app/settings.json", EntryKind::File);
    let entry = record.entries[0].clone();
    fs::remove_dir_all(&record.kept_root).unwrap();
    fs::rename(
        fixture.home.path.join("app"),
        fixture.home.path.join("app-moved"),
    )
    .unwrap();

    let recovered = recover_interrupted_restores(&fixture.config).unwrap();
    assert_eq!(recovered[0].state, RecordState::Partial);
    assert_eq!(recovered[0].entries[0].state, EntryState::Pending);
    assert_eq!(read(&entry.staged), "previous");
    // Later operations never delete it either.
    list_restores(&fixture.config, None).unwrap();
    assert_eq!(read(&entry.staged), "previous");
}

#[test]
fn recovery_removes_staging_only_from_a_staging_area_of_this_user() {
    let fixture = fixture();
    let record = crashed_publication(&fixture, EntryKind::File);
    // Swap the published tree back, as if the crash happened before the
    // exchange: staging holds only the archived copy.
    exchange(&record.entries[0].staged, &record.entries[0].target);
    let seams = Seams;
    seams.owner(
        record.staging.parent().unwrap(),
        fixture.home.uid.wrapping_add(1),
    );
    let recovered = recover_interrupted_restores(&fixture.config).unwrap();
    assert_eq!(recovered[0].state, RecordState::Failed);
    assert_eq!(read(&record.entries[0].staged), "restored");
    drop(seams);
    assert_eq!(read(&record.entries[0].target), "previous");
}

#[tokio::test]
async fn a_target_created_during_extraction_is_kept() {
    let fixture = fixture();
    let file = fixture.home.path.join("notes.txt");
    let mut archive = FakeArchive::new();
    archive.add(&file, FakeEntry::File(b"archived".to_vec()));
    let record = restore_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &[&file], RestoreScope::Session),
        |progress| {
            if progress.phase == RestorePhase::Extracting && !file.exists() {
                fs::write(&file, "written by an app").unwrap();
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(record.entries[0].previous, EntryKind::File);
    assert_eq!(read(&file), "archived");
    assert_eq!(read(&record.entries[0].kept), "written by an app");
}

#[tokio::test]
async fn undo_and_redo_refuse_a_deleted_kept_version() {
    let fixture = fixture();
    let file = fixture.home.path.join("notes.txt");
    fs::write(&file, "current").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&file, FakeEntry::File(b"archived".to_vec()));
    let record = restore_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &[&file], RestoreScope::Session),
        |_| {},
    )
    .await
    .unwrap();
    let kept = &record.entries[0].kept;

    fs::remove_file(kept).unwrap();
    let error = swap(&fixture, &record.id, RecordState::Undone).unwrap_err();
    assert!(format!("{error:#}").contains("is missing"), "{error:#}");
    assert_eq!(read(&file), "archived");

    fs::write(kept, "current").unwrap();
    swap(&fixture, &record.id, RecordState::Undone).unwrap();
    assert_eq!(read(&file), "current");
    fs::remove_file(kept).unwrap();
    assert!(swap(&fixture, &record.id, RecordState::Applied).is_err());
    assert_eq!(read(&file), "current");
}

#[tokio::test]
async fn a_failed_swap_back_never_loses_the_previous_version() {
    let fixture = fixture();
    let file = fixture.home.path.join("notes.txt");
    fs::write(&file, "current").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&file, FakeEntry::File(b"archived".to_vec()));
    let session = request(&fixture, &[&file], RestoreScope::Session);

    // The previous version is still kept and swapped back.
    FAIL_KEEP_AT.with(|cell| cell.set(Some((0, false))));
    let result = restore_in_place(&archive, &fixture.config, &session, |_| {}).await;
    FAIL_KEEP_AT.with(|cell| cell.set(None));
    assert!(result.is_err());
    assert_eq!(read(&file), "current");
    let record = &list_restores(&fixture.config, None).unwrap()[0];
    assert_eq!(record.state, RecordState::Failed);
    assert!(!record.staging.exists());
    assert!(!record.kept_root.exists());

    // When it cannot be kept, it stays in staging and the restore is partial.
    FAIL_KEEP_AT.with(|cell| cell.set(Some((0, true))));
    let result = restore_in_place(&archive, &fixture.config, &session, |_| {}).await;
    FAIL_KEEP_AT.with(|cell| cell.set(None));
    let error = result.unwrap_err();
    assert!(
        format!("{error:#}").contains("recorded as partial"),
        "{error:#}"
    );
    assert_eq!(read(&file), "archived");
    let record = &list_restores(&fixture.config, None).unwrap()[0];
    assert_eq!(record.state, RecordState::Partial);
    assert_eq!(read(&record.entries[0].staged), "current");
}

#[test]
fn history_operations_fail_fast_while_the_journal_is_busy() {
    let fixture = fixture();
    let _held = JournalLock::acquire(&fixture.config.backup.state_dir).unwrap();
    let error = list_restores(&fixture.config, None).unwrap_err();
    assert_eq!(crate::ui::classify_error(&error), "busy", "{error:#}");
}

#[tokio::test]
async fn session_plans_refuse_targets_whose_versions_cannot_stay_in_the_home() {
    let fixture = fixture();
    // A filesystem mounted by an administrator inside the home: its root is
    // root-owned, so an administrator restore can stage on it.
    let mounted = fixture.home.path.join("mounted");
    let directory = mounted.join("sub");
    fs::create_dir_all(&directory).unwrap();
    let file = directory.join("notes.txt");
    fs::write(&file, "current").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&file, FakeEntry::File(b"archived".to_vec()));
    let seams = Seams;
    seams.device(&mounted, u64::MAX);
    seams.owner(&mounted, 0);
    seams.device(&directory, u64::MAX);
    let error = plan_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &[&file], RestoreScope::Session),
    )
    .await
    .unwrap_err();
    assert_eq!(
        crate::ui::classify_error(&error),
        "admin_required",
        "{error:#}"
    );
}

#[tokio::test]
async fn targets_in_a_user_owned_subvolume_get_a_clear_refusal() {
    let fixture = fixture();
    // `btrfs subvolume create ~/vm`: another device, same mount, owned by the
    // user. No staging can be renamed into it, for any scope.
    let subvolume = fixture.home.path.join("vm");
    fs::create_dir(&subvolume).unwrap();
    let file = subvolume.join("notes.txt");
    fs::write(&file, "current").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&file, FakeEntry::File(b"archived".to_vec()));
    let seams = Seams;
    seams.device(&subvolume, u64::MAX);
    for scope in [RestoreScope::Session, RestoreScope::Admin] {
        let error = plan_in_place(
            &archive,
            &fixture.config,
            &request(&fixture, &[&file], scope),
        )
        .await
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("btrfs subvolume"), "{message}");
        assert!(message.contains("restore a copy"), "{message}");
        assert_ne!(crate::ui::classify_error(&error), "admin_required");
    }
    assert_eq!(read(&file), "current");
}

#[tokio::test]
async fn one_restore_publishes_a_bounded_number_of_paths() {
    let mut fixture = fixture();
    fixture.config.restore.max_files = 10_000;
    let mut archive = FakeArchive::new();
    let files: Vec<PathBuf> = (0..=MAX_RECORD_ENTRIES)
        .map(|index| fixture.home.path.join(format!("file-{index}")))
        .collect();
    for file in &files {
        archive.add(file, FakeEntry::File(b"x".to_vec()));
    }
    let paths: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
    let error = plan_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &paths, RestoreScope::Session),
    )
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("at most"), "{error:#}");
}

#[tokio::test]
async fn a_reused_record_id_is_refused_before_anything_is_created() {
    let fixture = fixture();
    let file = fixture.home.path.join("notes.txt");
    fs::write(&file, "current").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&file, FakeEntry::File(b"archived".to_vec()));
    let directory = crate::restore::journal::records_dir(&fixture.config.backup.state_dir);
    fs::create_dir_all(&directory).unwrap();
    let now = utc_now();
    for offset in 0..3 {
        let second = now + chrono::Duration::seconds(offset);
        let id = format!("{}-dup", second.format("%Y%m%dT%H%M%SZ"));
        fs::write(directory.join(format!("{id}.json")), "{}").unwrap();
    }
    let mut seeded = request(&fixture, &[&file], RestoreScope::Session);
    seeded.record_seed = Some("dup".into());
    let error = restore_in_place(&archive, &fixture.config, &seeded, |_| {})
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("already exists"), "{error:#}");
    assert_eq!(extractions(&archive), 0);
    assert!(!fixture.home.restored_root("test").exists());
    assert_eq!(read(&file), "current");
}

#[test]
fn walks_bound_depth_descriptors_and_names() {
    let fixture = fixture();
    let uid = Some(fixture.home.uid);
    // Deeper than the descriptors a walk holds: ancestors are reopened
    // through `..` on the way back up.
    let deep = fixture.home.path.join("deep");
    let mut directory = deep.clone();
    for level in 0..50 {
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join(format!("file-{level}")), "x").unwrap();
        directory.push("d");
    }
    assert_eq!(tree_bytes(&deep, uid).unwrap(), 50);
    remove_tree_no_follow(&deep, uid).unwrap();
    assert!(!deep.exists());

    // Deeper than the limit: refused before anything is removed.
    let too_deep = fixture.home.path.join("too-deep");
    let mut leaf = too_deep.clone();
    for _ in 0..crate::restore::fsops::MAX_WALK_DEPTH {
        leaf.push("d");
    }
    fs::create_dir_all(&leaf).unwrap();
    fs::write(leaf.join("file"), "kept").unwrap();
    let error = remove_tree_no_follow(&too_deep, uid).unwrap_err();
    assert!(
        format!("{error:#}").contains("directories deep"),
        "{error:#}"
    );
    assert!(tree_bytes(&too_deep, uid).is_err());
    assert_eq!(read(&leaf.join("file")), "kept");

    // More names than a walk holds at once.
    let wide = fixture.home.path.join("wide");
    fs::create_dir(&wide).unwrap();
    for index in 0..=crate::restore::fsops::MAX_PENDING_NAMES {
        fs::write(wide.join(index.to_string()), "").unwrap();
    }
    let error = remove_tree_no_follow(&wide, uid).unwrap_err();
    assert!(
        format!("{error:#}").contains("too many entries"),
        "{error:#}"
    );
    fs::remove_file(wide.join("0")).unwrap();
    remove_tree_no_follow(&wide, uid).unwrap();
    assert!(!wide.exists());
}

#[test]
fn mount_identity_comes_from_statx_or_fdinfo_alike() {
    use crate::restore::fsops::{fdinfo_mount_id, statx_mount_id};
    let fixture = fixture();
    let open = |path: &Path| fs::File::open(path).unwrap();
    let home = fdinfo_mount_id(&open(&fixture.home.path)).unwrap();
    assert_eq!(fdinfo_mount_id(&open(&fixture.root)).unwrap(), home);
    if let Some(statx) = statx_mount_id(&open(&fixture.home.path)).unwrap() {
        assert_eq!(statx, home);
    }
    assert_ne!(fdinfo_mount_id(&open(Path::new("/proc"))).unwrap(), home);
}

#[test]
fn existence_checks_never_follow_symlinks_in_the_middle() {
    let fixture = fixture();
    let real = fixture.root.join("real");
    fs::create_dir(&real).unwrap();
    fs::write(real.join("child"), "x").unwrap();
    let link = fixture.root.join("link");
    symlink(&real, &link).unwrap();
    assert!(exists_no_follow(&real.join("child")).unwrap());
    assert!(exists_no_follow(&link).unwrap());
    assert!(!exists_no_follow(&real.join("missing")).unwrap());
    assert!(!exists_no_follow(&fixture.root.join("missing/child")).unwrap());
    assert!(exists_no_follow(&link.join("child")).is_err());
    assert!(exists_no_follow(&real.join("child/below")).is_err());
}

#[tokio::test]
async fn history_stays_available_while_a_restore_extracts() {
    let fixture = fixture();
    let file = fixture.home.path.join("notes.txt");
    fs::write(&file, "current").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&file, FakeEntry::File(b"archived".to_vec()));
    let observed = std::cell::RefCell::new(None);
    let record = restore_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &[&file], RestoreScope::Session),
        |progress| {
            if progress.phase != RestorePhase::Extracting || observed.borrow().is_some() {
                return;
            }
            // Neither busy nor reconciled as if it had crashed.
            let listed = list_restores(&fixture.config, None).unwrap();
            let discard =
                discard_restore(&fixture.config, &listed[0].id, RestoreScope::Admin, 0, None)
                    .map(|_| ())
                    .map_err(|error| format!("{error:#}"));
            *observed.borrow_mut() = Some((listed[0].state, listed[0].staging.exists(), discard));
        },
    )
    .await
    .unwrap();
    let (state, staging_exists, discard) = observed.into_inner().unwrap();
    assert_eq!(state, RecordState::Prepared);
    assert!(staging_exists);
    assert!(discard.unwrap_err().contains("still in progress"));
    assert_eq!(record.state, RecordState::Applied);
    assert_eq!(read(&file), "archived");
    let records = crate::restore::journal::records_dir(&fixture.config.backup.state_dir);
    assert!(!records.join(format!("{}.lock", record.id)).exists());
}

#[tokio::test]
async fn an_undo_that_cannot_be_taken_back_records_which_version_is_live() {
    let fixture = fixture();
    let first = fixture.home.path.join("a.txt");
    let second = fixture.home.path.join("b.txt");
    fs::write(&first, "current a").unwrap();
    fs::write(&second, "current b").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&first, FakeEntry::File(b"archived a".to_vec()));
    archive.add(&second, FakeEntry::File(b"archived b".to_vec()));
    let record = restore_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &[&first, &second], RestoreScope::Session),
        |_| {},
    )
    .await
    .unwrap();
    let position = |target: &Path| {
        record
            .entries
            .iter()
            .position(|entry| entry.target == target)
            .unwrap()
    };
    let (at_first, at_second) = (position(&first), position(&second));
    assert!(at_first < at_second);
    let kept_first = record.entries[at_first].kept.clone();

    // Undo runs newest first: the second path is swapped, the first has no
    // kept version, and taking the second swap back fails as well.
    fs::remove_file(&kept_first).unwrap();
    FAIL_SWAP_BACK.with(|cell| cell.set(true));
    let result = swap(&fixture, &record.id, RecordState::Undone);
    FAIL_SWAP_BACK.with(|cell| cell.set(false));
    let error = result.unwrap_err();
    assert!(
        format!("{error:#}").contains("recorded as partial"),
        "{error:#}"
    );
    assert_eq!(read(&first), "archived a");
    assert_eq!(read(&second), "current b");
    let partial = load_record(&fixture.config.backup.state_dir, &record.id).unwrap();
    assert_eq!(partial.state, RecordState::Partial);
    assert_eq!(partial.entries[at_first].state, EntryState::Published);
    assert_eq!(partial.entries[at_second].state, EntryState::Reverted);

    // Redo continues from there and swaps only the second path forward.
    let redone = swap(&fixture, &record.id, RecordState::Applied).unwrap();
    assert_eq!(redone.state, RecordState::Applied);
    assert!(
        redone
            .entries
            .iter()
            .all(|entry| entry.state == EntryState::Published)
    );
    assert_eq!(read(&first), "archived a");
    assert_eq!(read(&second), "archived b");

    fs::write(&kept_first, "current a").unwrap();
    swap(&fixture, &record.id, RecordState::Undone).unwrap();
    assert_eq!(read(&first), "current a");
    assert_eq!(read(&second), "current b");
}

fn set_created_at(fixture: &Fixture, id: &str, created_at: chrono::DateTime<chrono::Utc>) {
    let path = crate::restore::journal::records_dir(&fixture.config.backup.state_dir)
        .join(format!("{id}.json"));
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    value["created_at"] = serde_json::to_value(created_at).unwrap();
    fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
}

#[tokio::test]
async fn overlap_order_follows_publication_not_the_clock() {
    let fixture = fixture();
    let notes = fixture.home.path.join("notes");
    let file = notes.join("todo.txt");
    fs::create_dir(&notes).unwrap();
    fs::write(&file, "original").unwrap();
    let archive = |content: &[u8]| {
        let mut archive = FakeArchive::new();
        archive.add(&file, FakeEntry::File(content.to_vec()));
        archive
    };
    let first = restore_in_place(
        &archive(b"first"),
        &fixture.config,
        &request(&fixture, &[&notes], RestoreScope::Session),
        |_| {},
    )
    .await
    .unwrap();
    let second = restore_in_place(
        &archive(b"second"),
        &fixture.config,
        &request(&fixture, &[&file], RestoreScope::Session),
        |_| {},
    )
    .await
    .unwrap();

    // The clock went backwards between both restores.
    set_created_at(
        &fixture,
        &second.id,
        first.created_at - chrono::Duration::hours(1),
    );
    let error = swap(&fixture, &first.id, RecordState::Undone).unwrap_err();
    assert!(
        format!("{error:#}").contains(&format!("undo the newer restore {} first", second.id)),
        "{error:#}"
    );

    // A record from before sequence numbers is older than every record that
    // has one, whatever its time says.
    let records = crate::restore::journal::records_dir(&fixture.config.backup.state_dir);
    fs::remove_file(records.join(format!("{}.seq", first.id))).unwrap();
    set_created_at(
        &fixture,
        &first.id,
        second.created_at + chrono::Duration::days(365),
    );
    assert!(swap(&fixture, &first.id, RecordState::Undone).is_err());
    swap(&fixture, &second.id, RecordState::Undone).unwrap();
    swap(&fixture, &first.id, RecordState::Undone).unwrap();
    assert_eq!(read(&file), "original");
}

/// Every directory at or below `root`.
fn directories(root: &Path) -> Vec<PathBuf> {
    let mut found = vec![root.to_path_buf()];
    let mut position = 0;
    while let Some(directory) = found.get(position).cloned() {
        for entry in fs::read_dir(&directory).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                found.push(entry.path());
            }
        }
        position += 1;
    }
    found
}

#[tokio::test]
async fn administrators_never_discard_directories_of_others_inside_a_home() {
    let fixture = fixture();
    let app = fixture.home.path.join(".config/app");
    fs::create_dir_all(app.join("nested")).unwrap();
    fs::write(app.join("a.conf"), "current a").unwrap();
    fs::write(app.join("nested/b.conf"), "current b").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&app.join("a.conf"), FakeEntry::File(b"archived".to_vec()));
    let record = restore_in_place(
        &archive,
        &fixture.config,
        &request(&fixture, &[&app], RestoreScope::Session),
        |_| {},
    )
    .await
    .unwrap();
    let kept = record.entries[0].kept.clone();

    // As seen by root: the kept tree belongs to the home owner, and the
    // owner moved a directory of a third user into it.
    let home_owner = fixture.home.uid.wrapping_add(4242);
    let seams = Seams;
    seams.owner(record.kept_root.parent().unwrap(), home_owner);
    for directory in directories(&record.kept_root) {
        seams.owner(&directory, home_owner);
    }
    seams.owner(&kept.join("nested"), home_owner.wrapping_add(1));
    let error =
        discard_restore(&fixture.config, &record.id, RestoreScope::Admin, 0, None).unwrap_err();
    assert!(is_foreign_owner(&error), "{error:#}");
    assert_eq!(read(&kept.join("a.conf")), "current a");
    assert_eq!(read(&kept.join("nested/b.conf")), "current b");

    seams.owner(&kept.join("nested"), home_owner);
    discard_restore(&fixture.config, &record.id, RestoreScope::Admin, 0, None).unwrap();
    assert!(!record.kept_root.exists());
}
