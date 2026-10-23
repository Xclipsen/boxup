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

#[tokio::test]
async fn interrupted_publication_is_reconciled_and_can_be_undone() {
    let fixture = fixture();
    let target = fixture.home.path.join("settings.json");
    fs::write(&target, "previous").unwrap();
    let staging = fixture.config.restore.staging_dir.join("inplace-crashed");
    fs::create_dir_all(&staging).unwrap();
    let staged = staging.join("settings.json");
    fs::write(&staged, "restored").unwrap();
    let staged_metadata = fs::symlink_metadata(&staged).unwrap();
    // Simulate a crash right after the exchange and before the kept move.
    rename_exchange(&staged, &target).unwrap();
    let kept_root = fixture.home.restored_root("test").join("before-crash");
    fs::create_dir_all(&kept_root).unwrap();
    let kept = kept_root.join(path_of(&target));
    fs::create_dir_all(kept.parent().unwrap()).unwrap();
    let mut record = RestoreRecord {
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
        kept_root: kept_root.clone(),
        staging: staging.clone(),
        kept_bytes: 0,
        entries: vec![RecordEntry {
            archive_path: path_of(&target),
            target: target.clone(),
            kept: kept.clone(),
            staged: staged.clone(),
            staged_inode: (staged_metadata.dev(), staged_metadata.ino()),
            previous: EntryKind::File,
            state: EntryState::Pending,
        }],
    };
    fs::create_dir_all(crate::restore::journal::records_dir(
        &fixture.config.backup.state_dir,
    ))
    .unwrap();
    crate::restore::journal::create_record(&fixture.config.backup.state_dir, &record).unwrap();
    record.state = RecordState::Publishing;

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
