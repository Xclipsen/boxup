use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Value, json};

use super::*;
use crate::restore::test_support::{FakeArchive, FakeEntry, config, extractions, path_of};

#[derive(Default)]
struct FakeSystem {
    enabled: Vec<String>,
    started: Mutex<Vec<String>>,
    automation: Mutex<Vec<(String, bool)>>,
}

impl SystemOps for FakeSystem {
    fn start_unit(&self, unit: &str) -> Result<()> {
        self.started.lock().unwrap().push(unit.to_owned());
        Ok(())
    }

    fn unit_enabled(&self, unit: &str) -> bool {
        self.enabled.iter().any(|enabled| enabled == unit)
    }

    fn set_automation(&self, host: &str, enabled: bool) -> Result<()> {
        self.automation
            .lock()
            .unwrap()
            .push((host.to_owned(), enabled));
        Ok(())
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    home: HomeBinding,
    config: Config,
    system: FakeSystem,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let home_path = root.join("home");
        fs::create_dir(&home_path).unwrap();
        fs::set_permissions(&home_path, fs::Permissions::from_mode(0o700)).unwrap();
        let home = HomeBinding::from_directory(&home_path).unwrap();
        let mut config = config(&root);
        config.restore.max_files = 1000;
        config.restore.max_bytes = 1_000_000;
        Self {
            _temp: temp,
            root,
            home,
            config,
            system: FakeSystem::default(),
        }
    }

    fn session(&self) -> Broker<'_> {
        let scope = BrokerScope::Session {
            home: self.home.clone(),
            uid: self.home.uid,
        };
        Broker::new(&self.config, scope, &self.system)
    }

    fn admin(&self, requested_by: u32) -> Broker<'_> {
        let scope = BrokerScope::Admin {
            restore_home: self.home.clone(),
            requested_by,
        };
        Broker::new(&self.config, scope, &self.system)
    }
}

fn request(request_id: &str, action: Value) -> UiRequest {
    let mut value = action;
    value["protocol"] = json!(UI_PROTOCOL_VERSION);
    value["request_id"] = json!(request_id);
    serde_json::from_value(value).unwrap()
}

async fn call(
    broker: &Broker<'_>,
    archive: &FakeArchive,
    request_id: &str,
    action: Value,
) -> UiEnvelope {
    match broker.handle(archive, request(request_id, action)).await {
        Ok(envelope) => envelope,
        Err(error) => failure_envelope(request_id, &error),
    }
}

async fn data(
    broker: &Broker<'_>,
    archive: &FakeArchive,
    request_id: &str,
    action: Value,
) -> Value {
    let envelope = call(broker, archive, request_id, action).await;
    assert!(envelope.ok, "request failed: {:?}", envelope.error);
    assert_eq!(envelope.request_id, request_id);
    envelope.data.unwrap()
}

async fn error_code(broker: &Broker<'_>, archive: &FakeArchive, action: Value) -> String {
    let envelope = call(broker, archive, "refused", action).await;
    assert!(!envelope.ok, "request unexpectedly succeeded");
    envelope.error.unwrap().code
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

#[tokio::test]
async fn hello_reports_scope_home_and_only_wired_actions() {
    let fixture = Fixture::new();
    let archive = FakeArchive::new();
    for (broker, scope) in [(fixture.session(), "session"), (fixture.admin(0), "admin")] {
        let hello = data(&broker, &archive, "hello", json!({"action": "hello"})).await;
        assert_eq!(hello["scope"], scope);
        assert_eq!(hello["host"], "test");
        assert_eq!(hello["protocol"], UI_PROTOCOL_VERSION);
        assert_eq!(hello["home"], json!(fixture.home.path));
        let capabilities: Vec<String> =
            serde_json::from_value(hello["capabilities"].clone()).unwrap();
        for action in [
            "restore_copy",
            "restore_plan",
            "restore_replace",
            "restores",
        ] {
            assert!(capabilities.iter().any(|capability| capability == action));
        }
        for action in [
            "items",
            "item_plan",
            "item_restore",
            "search",
            "versions",
            "preview",
        ] {
            assert!(!capabilities.iter().any(|capability| capability == action));
        }
    }
}

#[tokio::test]
async fn unwired_actions_are_typed_unsupported_in_both_scopes() {
    let fixture = Fixture::new();
    let archive = FakeArchive::new();
    let actions = [
        json!({"action": "items", "snapshot": "test-archive"}),
        json!({"action": "item_plan", "snapshot": "test-archive", "item": "path:x"}),
        json!({"action": "item_restore", "snapshot": "test-archive", "item": "path:x",
            "confirmation": "replace"}),
        json!({"action": "search", "query": "notes"}),
        json!({"action": "versions", "path": "home/x"}),
        json!({"action": "preview", "snapshot": "test-archive", "path": "home/x"}),
    ];
    for broker in [fixture.session(), fixture.admin(0)] {
        for action in &actions {
            assert_eq!(
                error_code(&broker, &archive, action.clone()).await,
                "unsupported_action"
            );
        }
    }
}

#[tokio::test]
async fn requests_are_validated_before_dispatch() {
    let fixture = Fixture::new();
    let archive = FakeArchive::new();
    let broker = fixture.session();
    let mut future = request("future", json!({"action": "hello"}));
    future.protocol = UI_PROTOCOL_VERSION + 1;
    let error = broker.handle(&archive, future).await.unwrap_err();
    assert_eq!(broker_error(&error).0, "unsupported_version");

    let mut injected = request("ok", json!({"action": "hello"}));
    injected.request_id = "bad id\n".into();
    let error = broker.handle(&archive, injected).await.unwrap_err();
    assert_eq!(broker_error(&error).0, "invalid_request");

    for action in [
        json!({"action": "restore_copy", "snapshot": "test-archive"}),
        json!({"action": "restore_copy", "snapshot": "test-archive", "path": "a", "paths": ["b"]}),
        json!({"action": "restore_undo", "id": "../escape"}),
    ] {
        assert_eq!(
            error_code(&broker, &archive, action).await,
            "invalid_request"
        );
    }
    assert!(read_request(&b"{"[..]).is_err());
    let oversized = vec![b' '; MAX_REQUEST_BYTES as usize + 1];
    assert!(read_request(&oversized[..]).is_err());
    let parsed =
        read_request(&br#"{"protocol":1,"request_id":"r1","action":"restores"}"#[..]).unwrap();
    assert!(matches!(parsed.action, UiAction::Restores));
    // Parameters of an action are never ignored, and actions are a closed set.
    for unknown in [
        &br#"{"protocol":1,"request_id":"r1","action":"restore_copy","snapshot":"s","path":"p","to":"/etc"}"#[..],
        br#"{"protocol":1,"request_id":"r1","action":"restore_undo","id":"x","scope":"admin"}"#,
        br#"{"protocol":1,"request_id":"r1","action":"shell"}"#,
    ] {
        assert!(read_request(unknown).is_err());
    }
    assert_eq!(extractions(&archive), 0);
}

#[tokio::test]
async fn status_and_jobs_use_only_fixed_units() {
    let mut fixture = Fixture::new();
    fixture.system.enabled = vec!["boxup-backup-desktop@test.timer".into()];
    let archive = FakeArchive::new();
    let broker = fixture.session();
    let status = data(&broker, &archive, "status", json!({"action": "status"})).await;
    assert_eq!(status["automatic_backups"], true);
    assert_eq!(status["background_indexing"], false);
    assert_eq!(status["health"], "unconfigured");
    for action in ["backup_start", "index_refresh_start"] {
        let accepted = data(&broker, &archive, action, json!({"action": action})).await;
        assert_eq!(accepted["accepted"], true);
    }
    assert_eq!(
        *fixture.system.started.lock().unwrap(),
        ["boxup-backup-now@test.service", "boxup-index@test.service"]
    );
}

#[tokio::test]
async fn sessions_may_enable_but_never_disable_automation() {
    let fixture = Fixture::new();
    let archive = FakeArchive::new();
    let session = fixture.session();
    assert_eq!(
        error_code(
            &session,
            &archive,
            json!({"action": "automation_set", "enabled": false})
        )
        .await,
        "admin_required"
    );
    assert!(fixture.system.automation.lock().unwrap().is_empty());
    let enabled = data(
        &session,
        &archive,
        "enable",
        json!({"action": "automation_set", "enabled": true}),
    )
    .await;
    assert_eq!(enabled["enabled"], true);
    data(
        &fixture.admin(0),
        &archive,
        "disable",
        json!({"action": "automation_set", "enabled": false}),
    )
    .await;
    assert_eq!(
        *fixture.system.automation.lock().unwrap(),
        [("test".to_owned(), true), ("test".to_owned(), false)]
    );
}

#[tokio::test]
async fn session_restores_refuse_paths_outside_the_home_before_borg() {
    let fixture = Fixture::new();
    let outside = fixture.root.join("etc/hosts");
    let mut archive = FakeArchive::new();
    archive.add(&outside, FakeEntry::File(b"hosts".to_vec()));
    let inside = fixture.home.path.join("notes.txt");
    archive.add(&inside, FakeEntry::File(b"notes".to_vec()));
    let broker = fixture.session();
    let selections = [
        json!({"path": path_of(&outside)}),
        json!({"paths": [path_of(&inside), path_of(&outside)]}),
        json!({"path": path_of(&fixture.home.path)}),
        json!({"path": format!("/{}", path_of(&fixture.root.join("srv/other-home")))}),
    ];
    for selection in selections {
        for action in ["restore_copy", "restore_plan", "restore_replace"] {
            let mut request = selection.clone();
            request["action"] = json!(action);
            request["snapshot"] = json!("test-archive");
            request["confirmation"] = json!("replace");
            if action != "restore_replace" {
                request.as_object_mut().unwrap().remove("confirmation");
            }
            assert_eq!(
                error_code(&broker, &archive, request).await,
                "admin_required"
            );
        }
    }
    assert_eq!(extractions(&archive), 0);
    assert!(!fixture.home.restored_root("test").exists());
    assert!(!outside.exists());
}

#[tokio::test]
async fn session_copy_is_published_below_restored_for_the_caller() {
    let fixture = Fixture::new();
    let notes = fixture.home.path.join("Documents/notes");
    let mut archive = FakeArchive::new();
    archive.add(
        &notes.join("todo.txt"),
        FakeEntry::File(b"remember".to_vec()),
    );
    archive.add(&notes.join("link"), FakeEntry::Symlink("todo.txt".into()));
    let broker = fixture.session();
    let result: CopyResult = serde_json::from_value(
        data(
            &broker,
            &archive,
            "copy-1",
            json!({"action": "restore_copy", "snapshot": "test-archive",
                "path": format!("/{}", path_of(&notes))}),
        )
        .await,
    )
    .unwrap();

    let container = fixture.home.restored_root("test");
    assert_eq!(result.destination.parent(), Some(container.as_path()));
    assert!(
        result
            .destination
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .ends_with("-copy-1")
    );
    assert_eq!(result.snapshot_id, "a".repeat(64));
    assert_eq!(result.bytes, 8);
    for directory in [
        fixture.home.path.join("Restored"),
        fixture.home.path.join("Restored/Boxup"),
        container.clone(),
    ] {
        let metadata = fs::metadata(directory).unwrap();
        assert_eq!(metadata.uid(), fixture.home.uid);
        assert_eq!(metadata.mode() & 0o777, 0o700);
    }
    let restored = result.destination.join(path_of(&notes));
    let file = restored.join("todo.txt");
    assert_eq!(read(&file), "remember");
    let metadata = fs::metadata(&file).unwrap();
    assert_eq!(metadata.uid(), fixture.home.uid);
    assert_eq!(metadata.mode() & 0o777, 0o600);
    assert_eq!(fs::metadata(&restored).unwrap().mode() & 0o777, 0o700);
    assert_eq!(
        fs::metadata(&result.destination).unwrap().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::read_link(restored.join("link")).unwrap(),
        Path::new("todo.txt")
    );
    // The live data is never touched by a copy.
    assert!(!notes.exists());
}

#[tokio::test]
async fn session_copy_refuses_archived_files_of_other_users() {
    let fixture = Fixture::new();
    let shared = fixture.home.path.join("shared");
    let mut archive = FakeArchive::new();
    archive.add(&shared.join("mine"), FakeEntry::File(b"mine".to_vec()));
    archive.add_owned(
        &shared.join("theirs"),
        FakeEntry::File(b"theirs".to_vec()),
        fixture.home.uid + 1,
    );
    let action = json!({"action": "restore_copy", "snapshot": "test-archive",
        "path": path_of(&shared)});
    assert_eq!(
        error_code(&fixture.session(), &archive, action.clone()).await,
        "admin_required"
    );
    assert_eq!(extractions(&archive), 0);
    assert_eq!(
        fs::read_dir(fixture.home.restored_root("test"))
            .unwrap()
            .count(),
        0
    );
    // An administrator copy is not confined to the caller's files.
    let copied: CopyResult =
        serde_json::from_value(data(&fixture.admin(0), &archive, "admin-copy", action).await)
            .unwrap();
    let theirs = copied.destination.join(path_of(&shared)).join("theirs");
    assert_eq!(read(&theirs), "theirs");
    assert_eq!(fs::metadata(theirs).unwrap().uid(), fixture.home.uid);
}

#[tokio::test]
async fn replace_history_round_trips_through_the_protocol() {
    let fixture = Fixture::new();
    let settings = fixture.home.path.join(".config/app/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(&settings, "current").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&settings, FakeEntry::File(b"archived".to_vec()));
    let broker = fixture.session();
    let selection = path_of(settings.parent().unwrap());

    let plan = data(
        &broker,
        &archive,
        "plan-1",
        json!({"action": "restore_plan", "snapshot": "test-archive", "path": selection}),
    )
    .await;
    assert_eq!(plan["entries"][0]["action"], "replace");
    assert_eq!(read(&settings), "current");

    assert_eq!(
        error_code(
            &broker,
            &archive,
            json!({"action": "restore_replace", "snapshot": "test-archive",
                "path": selection, "confirmation": "yes"}),
        )
        .await,
        "confirmation_required"
    );
    let applied: RestoreSummary = serde_json::from_value(
        data(
            &broker,
            &archive,
            "replace-1",
            json!({"action": "restore_replace", "snapshot": "test-archive",
                "paths": [selection], "confirmation": "Replace", "label": "App settings"}),
        )
        .await,
    )
    .unwrap();
    assert_eq!(applied.state, RecordState::Applied);
    assert!(applied.can_undo && !applied.can_redo && applied.can_discard);
    assert_eq!(applied.label.as_deref(), Some("App settings"));
    assert_eq!(applied.requested_by, fixture.home.uid);
    assert!(applied.id.ends_with("-replace-1"));
    assert!(
        applied
            .kept_root
            .starts_with(fixture.home.restored_root("test"))
    );
    assert_eq!(applied.entries[0].target, settings.parent().unwrap());
    assert_eq!(applied.entries[0].previous, EntryKind::Directory);
    assert_eq!(read(&settings), "archived");
    assert_eq!(
        read(&applied.entries[0].kept.join("settings.json")),
        "current"
    );

    let listed = data(&broker, &archive, "list-1", json!({"action": "restores"})).await;
    let listed: Vec<RestoreSummary> = serde_json::from_value(listed["restores"].clone()).unwrap();
    assert_eq!(listed.as_slice(), std::slice::from_ref(&applied));

    let undone: RestoreSummary = serde_json::from_value(
        data(
            &broker,
            &archive,
            "undo-1",
            json!({"action": "restore_undo", "id": applied.id}),
        )
        .await,
    )
    .unwrap();
    assert_eq!(undone.state, RecordState::Undone);
    assert!(!undone.can_undo && undone.can_redo);
    assert_eq!(read(&settings), "current");

    let redone: RestoreSummary = serde_json::from_value(
        data(
            &broker,
            &archive,
            "redo-1",
            json!({"action": "restore_redo", "id": applied.id}),
        )
        .await,
    )
    .unwrap();
    assert_eq!(redone.state, RecordState::Applied);
    assert_eq!(read(&settings), "archived");

    let discarded: RestoreSummary = serde_json::from_value(
        data(
            &broker,
            &archive,
            "discard-1",
            json!({"action": "restore_discard", "id": applied.id}),
        )
        .await,
    )
    .unwrap();
    assert_eq!(discarded.state, RecordState::Discarded);
    assert!(!discarded.can_undo && !discarded.can_redo && !discarded.can_discard);
    assert_eq!(discarded.kept_bytes, 0);
    assert!(!applied.kept_root.exists());
    assert_eq!(read(&settings), "archived");
    assert_eq!(
        error_code(
            &broker,
            &archive,
            json!({"action": "restore_undo", "id": applied.id})
        )
        .await,
        "restore_history"
    );
}

#[tokio::test]
async fn sessions_see_and_change_only_their_own_restores() {
    let fixture = Fixture::new();
    let file = fixture.home.path.join("notes.txt");
    fs::write(&file, "current").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&file, FakeEntry::File(b"archived".to_vec()));
    let stranger = fixture.home.uid + 1;
    let admin = fixture.admin(stranger);
    let record: RestoreSummary = serde_json::from_value(
        data(
            &admin,
            &archive,
            "admin-1",
            json!({"action": "restore_replace", "snapshot": "test-archive",
                "path": path_of(&file), "confirmation": "replace"}),
        )
        .await,
    )
    .unwrap();
    assert_eq!(record.requested_by, stranger);

    let session = fixture.session();
    let listed = data(&session, &archive, "list", json!({"action": "restores"})).await;
    assert_eq!(listed["restores"], json!([]));
    for action in ["restore_undo", "restore_redo", "restore_discard"] {
        assert_eq!(
            error_code(
                &session,
                &archive,
                json!({"action": action, "id": record.id})
            )
            .await,
            "admin_required"
        );
    }
    assert_eq!(read(&file), "archived");
    let listed = data(&admin, &archive, "list", json!({"action": "restores"})).await;
    assert_eq!(listed["restores"].as_array().unwrap().len(), 1);
}

#[test]
fn restore_summaries_hide_staging_and_expose_available_changes() {
    use crate::restore::journal::{RECORD_VERSION, RecordEntry};
    let now = crate::domain::utc_now();
    let mut record = RestoreRecord {
        version: RECORD_VERSION,
        id: "20261024T000000Z-x".into(),
        host: "test".into(),
        requested_by: 1000,
        created_at: now,
        updated_at: now,
        snapshot: "test-archive".into(),
        snapshot_id: "a".repeat(64),
        item: None,
        label: None,
        state: RecordState::Partial,
        files: 1,
        bytes: 1,
        kept_root: "/home/a/Restored/Boxup/test/before-x".into(),
        staging: "/var/lib/boxup-restore/test/inplace-secret".into(),
        kept_bytes: 1,
        entries: vec![RecordEntry {
            archive_path: "home/a/x".into(),
            target: "/home/a/x".into(),
            kept: "/home/a/Restored/Boxup/test/before-x/home/a/x".into(),
            staged: "/var/lib/boxup-restore/test/inplace-secret/home/a/x".into(),
            staged_inode: (1, 2),
            previous: EntryKind::File,
            state: EntryState::Published,
        }],
    };
    let summary = RestoreSummary::from(&record);
    assert!(summary.can_undo && !summary.can_redo && summary.can_discard);
    let text = serde_json::to_string(&summary).unwrap();
    assert!(!text.contains("inplace-secret") && !text.contains("staged"));
    record.state = RecordState::Failed;
    let summary = RestoreSummary::from(&record);
    assert!(!summary.can_undo && !summary.can_redo && summary.can_discard);
}

#[test]
fn restore_targets_stay_below_the_bound_home() {
    let target = restore_target(Path::new("/root"), "vps", "restore", "request-1")
        .expect("valid restore target");
    assert!(target.starts_with("/root/Restored/Boxup/vps"));
    assert!(restore_target(Path::new("/root"), "../vps", "restore", "request-1").is_err());
    assert!(restore_target(Path::new("/root"), "vps", "restore", "../request").is_err());
}

#[test]
fn restore_home_must_be_a_canonical_real_directory() {
    let directory = tempfile::tempdir().expect("temporary restore home");
    let canonical = fs::canonicalize(directory.path()).unwrap();
    assert_eq!(
        HomeBinding::from_directory(&canonical)
            .expect("canonical directory")
            .path,
        canonical
    );
    let link = canonical.with_extension("link");
    symlink(&canonical, &link).expect("temporary symlink");
    assert!(HomeBinding::from_directory(&link).is_err());
    fs::remove_file(link).expect("remove temporary symlink");
    fs::set_permissions(&canonical, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(HomeBinding::from_directory(&canonical).is_err());
}

fn bound_home(path: &Path) -> HomeBinding {
    HomeBinding::from_directory(&fs::canonicalize(path).unwrap()).unwrap()
}

#[test]
fn restore_containers_are_accessible_without_rewriting_previous_results() {
    let home = tempfile::tempdir().unwrap();
    let existing = home.path().join("Restored/Boxup/test/previous");
    fs::create_dir_all(&existing).unwrap();
    fs::set_permissions(&existing, fs::Permissions::from_mode(0o750)).unwrap();
    let previous = existing.join("file");
    fs::write(&previous, "previous result").unwrap();
    fs::set_permissions(&previous, fs::Permissions::from_mode(0o640)).unwrap();
    let binding = bound_home(home.path());
    let container = prepare_restore_containers(&binding, "test").unwrap();
    assert_eq!(container, binding.restored_root("test"));
    for relative in ["Restored", "Restored/Boxup", "Restored/Boxup/test"] {
        let metadata = fs::metadata(home.path().join(relative)).unwrap();
        assert_eq!(metadata.uid(), binding.uid);
        assert_eq!(metadata.mode() & 0o777, 0o700);
    }
    assert_eq!(fs::metadata(existing).unwrap().mode() & 0o777, 0o750);
    assert_eq!(fs::metadata(previous).unwrap().mode() & 0o777, 0o640);
}

#[test]
fn restore_containers_reject_symlinks_and_writable_directories() {
    for depth in 0..3 {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let parts = ["Restored", "Boxup", "test"];
        let mut parent = home.path().to_path_buf();
        for part in &parts[..depth] {
            parent.push(part);
            fs::create_dir(&parent).unwrap();
        }
        symlink(outside.path(), parent.join(parts[depth])).unwrap();
        assert!(prepare_restore_containers(&bound_home(home.path()), "test").is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("Restored");
    fs::create_dir(&path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o777)).unwrap();
    let binding = bound_home(home.path());
    assert!(prepare_restore_containers(&binding, "test").is_err());
    assert!(prepare_restore_containers(&binding, "../escape").is_err());
}

#[test]
fn user_copies_are_readable_without_following_links() {
    let home = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let protected = outside.path().join("untouched");
    fs::write(&protected, "outside").unwrap();
    fs::set_permissions(&protected, fs::Permissions::from_mode(0o400)).unwrap();
    let copy = home.path().join("copy");
    fs::create_dir(&copy).unwrap();
    let file = copy.join("read-only");
    fs::write(&file, "restored").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o4500)).unwrap();
    let link = copy.join("link");
    symlink(&protected, &link).unwrap();
    let binding = bound_home(home.path());
    normalize_user_copy(&copy, &binding).unwrap();
    assert_eq!(fs::metadata(&file).unwrap().mode() & 0o7777, 0o700);
    assert_eq!(fs::metadata(&file).unwrap().uid(), binding.uid);
    assert_eq!(fs::metadata(&protected).unwrap().mode() & 0o777, 0o400);
    assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
}

#[test]
fn restore_failures_report_stage_and_errno_without_internal_data() {
    let error = anyhow::Error::new(std::io::Error::from_raw_os_error(libc::EACCES))
        .context("internal diagnostic path")
        .context(RestoreStep::Destination);
    assert_eq!(broker_error(&error).0, "restore_destination");
    let log = failure_diagnostic("request-1", "restore_copy", broker_error(&error).0, &error);
    assert!(log.contains("stage=destination preparation errno=Some(13)"));
    assert!(!log.contains("internal diagnostic path"));
    let log = failure_diagnostic(
        "bad\ninjected",
        "restore_copy",
        "restore_destination",
        &error,
    );
    assert!(!log.contains('\n'));
    let busy = anyhow::anyhow!("another Boxup operation holds an internal path")
        .context(RestoreStep::Restore);
    assert_eq!(broker_error(&busy).0, "busy");
    // The innermost recorded step wins over the generic restore step.
    let access = at_step(
        anyhow::anyhow!("chown failed").context(RestoreStep::Access),
        RestoreStep::Restore,
    );
    assert_eq!(broker_error(&access).0, "restore_permissions");
    let refused = anyhow::Error::new(UiRefusal::AdminRequired).context(RestoreStep::Restore);
    assert_eq!(
        broker_error(&refused),
        (
            "admin_required",
            "This action needs administrator authentication."
        )
    );
}

#[test]
fn public_errors_do_not_expose_internal_details() {
    let internal = anyhow::anyhow!("repository secret at /etc/boxup/private");
    assert_eq!(
        public_error_message(&internal),
        "The Boxup operation failed. Inspect the host logs for details."
    );
    let envelope = failure_envelope("r1", &internal);
    assert!(
        !serde_json::to_string(&envelope)
            .unwrap()
            .contains("/etc/boxup")
    );
}

#[test]
fn pkexec_uid_must_be_a_plain_number() {
    use std::ffi::OsStr;
    assert_eq!(parse_pkexec_uid(Some(OsStr::new("1000"))), Some(1000));
    assert_eq!(parse_pkexec_uid(Some(OsStr::new("0"))), Some(0));
    for invalid in ["", "-1", "+1", " 1000", "1000\n", "0x10", "99999999999"] {
        assert_eq!(parse_pkexec_uid(Some(OsStr::new(invalid))), None);
    }
    assert_eq!(parse_pkexec_uid(None), None);
}

#[test]
fn session_homes_must_belong_to_the_caller() {
    let home = tempfile::tempdir().unwrap();
    let path = fs::canonicalize(home.path()).unwrap();
    let uid = fs::metadata(&path).unwrap().uid();
    assert_eq!(bind_session_home(&path, uid).unwrap().uid, uid);
    assert!(bind_session_home(&path, uid + 1).is_err());
}

#[test]
fn desktop_user_rule_must_be_a_protected_regular_file() {
    let sudoers = tempfile::tempdir().unwrap();
    let directory = sudoers.path();
    let owner = nix::unistd::Uid::effective().as_raw();
    let uid = 1000;
    let refused = |profile: &str, uid: u32, owner: u32| {
        let error = authorize_desktop_user(directory, profile, uid, owner).unwrap_err();
        assert_eq!(classify_error(&error), "admin_required");
    };

    // Missing rule.
    refused("desktop", uid, owner);
    let rule = desktop_user_rule(directory, "desktop", uid).unwrap();
    assert_eq!(rule, directory.join("boxup-backup-desktop-1000"));
    fs::write(&rule, "alice ALL=(root) NOPASSWD: ...\n").unwrap();
    fs::set_permissions(&rule, fs::Permissions::from_mode(0o440)).unwrap();
    authorize_desktop_user(directory, "desktop", uid, owner).unwrap();

    // Another UID, another profile and invalid profile names have no rule.
    refused("desktop", uid + 1, owner);
    refused("server", uid, owner);
    refused("../desktop", uid, owner);
    // Wrong owner.
    refused("desktop", uid, owner + 1);
    // Writable by others.
    fs::set_permissions(&rule, fs::Permissions::from_mode(0o460)).unwrap();
    refused("desktop", uid, owner);
    fs::set_permissions(&rule, fs::Permissions::from_mode(0o440)).unwrap();
    // A writable rule directory proves nothing.
    fs::set_permissions(directory, fs::Permissions::from_mode(0o777)).unwrap();
    refused("desktop", uid, owner);
    fs::set_permissions(directory, fs::Permissions::from_mode(0o755)).unwrap();

    // Symlinked or non-regular rules.
    fs::remove_file(&rule).unwrap();
    let elsewhere = directory.join("elsewhere");
    fs::write(&elsewhere, "rule").unwrap();
    symlink(&elsewhere, &rule).unwrap();
    refused("desktop", uid, owner);
    fs::remove_file(&rule).unwrap();
    fs::create_dir(&rule).unwrap();
    refused("desktop", uid, owner);

    // A symlinked rule directory.
    let linked = sudoers.path().with_extension("link");
    symlink(directory, &linked).unwrap();
    let error = authorize_desktop_user(&linked, "desktop", uid, owner).unwrap_err();
    assert_eq!(classify_error(&error), "admin_required");
    fs::remove_file(linked).unwrap();
}

#[test]
fn profiles_must_be_installed_system_profiles() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("desktop.toml");
    fs::write(&profile, "").unwrap();
    assert!(validate_profile_path(&profile).is_err());
    // Refused before touching the filesystem.
    assert!(validate_profile_path(Path::new("/etc/boxup/../boxup/desktop.toml")).is_err());
}
