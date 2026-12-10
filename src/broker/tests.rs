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
    automation: Mutex<Vec<(String, AutomationChange)>>,
    /// Like `setup-automation` while its disabled marker exists.
    admin_disabled: std::sync::atomic::AtomicBool,
}

impl SystemOps for FakeSystem {
    fn start_unit(&self, unit: &str) -> Result<()> {
        self.started.lock().unwrap().push(unit.to_owned());
        Ok(())
    }

    fn unit_enabled(&self, unit: &str) -> bool {
        self.enabled.iter().any(|enabled| enabled == unit)
    }

    fn set_automation(&self, host: &str, change: AutomationChange) -> Result<()> {
        use std::sync::atomic::Ordering;
        self.automation
            .lock()
            .unwrap()
            .push((host.to_owned(), change));
        match change {
            AutomationChange::EnableUnlessAdminDisabled
                if self.admin_disabled.load(Ordering::SeqCst) =>
            {
                Err(anyhow::Error::new(UiRefusal::AdminRequired)
                    .context("an administrator disabled automation"))
            }
            AutomationChange::Enable => {
                self.admin_disabled.store(false, Ordering::SeqCst);
                Ok(())
            }
            AutomationChange::Disable => {
                self.admin_disabled.store(true, Ordering::SeqCst);
                Ok(())
            }
            AutomationChange::EnableUnlessAdminDisabled => Ok(()),
        }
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
async fn hello_reports_scope_home_and_all_actions() {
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
            "items",
            "item_plan",
            "item_restore",
            "search",
            "versions",
            "preview",
            "pause_set",
        ] {
            assert!(capabilities.iter().any(|capability| capability == action));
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
async fn sessions_may_pause_for_a_bounded_while_and_resume() {
    let mut fixture = Fixture::new();
    fixture.system.enabled = vec!["boxup-backup-desktop@test.timer".into()];
    fs::create_dir_all(&fixture.config.backup.state_dir).unwrap();
    let archive = FakeArchive::new();
    let session = fixture.session();
    for minutes in [721, 100_000] {
        assert_eq!(
            error_code(
                &session,
                &archive,
                json!({"action": "pause_set", "minutes": minutes})
            )
            .await,
            "invalid_request"
        );
    }
    let paused = data(
        &session,
        &archive,
        "pause",
        json!({"action": "pause_set", "minutes": 30}),
    )
    .await;
    let until = paused["paused_until"].as_str().unwrap().to_owned();
    let status = data(&session, &archive, "status", json!({"action": "status"})).await;
    assert_eq!(status["paused_until"], until.as_str());
    // Pausing starts and stops no unit: running jobs stop themselves.
    assert!(fixture.system.started.lock().unwrap().is_empty());

    let resumed = data(
        &session,
        &archive,
        "resume",
        json!({"action": "pause_set", "minutes": 0}),
    )
    .await;
    assert_eq!(resumed, json!({"paused_until": null, "catch_up": true}));
    let status = data(&session, &archive, "status", json!({"action": "status"})).await;
    assert_eq!(status["paused_until"], Value::Null);
    assert_eq!(
        *fixture.system.started.lock().unwrap(),
        ["boxup-backup-due@test.service"]
    );
}

#[tokio::test]
async fn resuming_without_automation_starts_nothing() {
    let fixture = Fixture::new();
    fs::create_dir_all(&fixture.config.backup.state_dir).unwrap();
    let archive = FakeArchive::new();
    let resumed = data(
        &fixture.admin(0),
        &archive,
        "resume",
        json!({"action": "pause_set", "minutes": 0}),
    )
    .await;
    assert_eq!(resumed["catch_up"], false);
    assert!(fixture.system.started.lock().unwrap().is_empty());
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
        [
            (
                "test".to_owned(),
                AutomationChange::EnableUnlessAdminDisabled
            ),
            ("test".to_owned(), AutomationChange::Disable)
        ]
    );
}

#[tokio::test]
async fn sessions_may_not_re_enable_automation_an_administrator_disabled() {
    let fixture = Fixture::new();
    let archive = FakeArchive::new();
    let enable = json!({"action": "automation_set", "enabled": true});
    let disable = json!({"action": "automation_set", "enabled": false});

    // The broker does not inspect the marker itself: the helper decides
    // under the lock that serializes every automation change, and its
    // refusal is reported as admin_required.
    data(&fixture.admin(0), &archive, "admin-disable", disable).await;
    assert_eq!(
        error_code(&fixture.session(), &archive, enable.clone()).await,
        "admin_required"
    );

    // An administrator enables with the plain mode, which lifts the
    // decision; afterwards the session may enable again.
    data(&fixture.admin(0), &archive, "admin-enable", enable.clone()).await;
    data(&fixture.session(), &archive, "session-enable", enable).await;
    assert_eq!(
        *fixture.system.automation.lock().unwrap(),
        [
            ("test".to_owned(), AutomationChange::Disable),
            (
                "test".to_owned(),
                AutomationChange::EnableUnlessAdminDisabled
            ),
            ("test".to_owned(), AutomationChange::Enable),
            (
                "test".to_owned(),
                AutomationChange::EnableUnlessAdminDisabled
            ),
        ]
    );
}

#[test]
fn automation_helper_arguments_are_fixed() {
    assert_eq!(AutomationChange::Enable.args(), ["enable"]);
    assert_eq!(
        AutomationChange::EnableUnlessAdminDisabled.args(),
        ["enable", "--unless-admin-disabled"]
    );
    assert_eq!(AutomationChange::Disable.args(), ["disable"]);
    // The helper's refusal status is the one the broker maps.
    assert!(
        include_str!("../../scripts/setup-automation.sh").contains(&format!(
            "\nadmin_disabled_status={AUTOMATION_ADMIN_DISABLED_STATUS}\n"
        ))
    );
}

#[test]
fn session_requests_of_one_user_never_overlap() {
    let temp = tempfile::tempdir().unwrap();
    let owner = nix::unistd::Uid::effective().as_raw();
    let directory = temp.path().join("boxup-session");
    let first = SessionRequestLock::acquire(&directory, 1000, owner).unwrap();
    let metadata = fs::symlink_metadata(&directory).unwrap();
    assert!(metadata.is_dir());
    assert_eq!(metadata.mode() & 0o777, 0o700);
    let lock = fs::symlink_metadata(directory.join("1000.lock")).unwrap();
    assert!(lock.is_file());
    assert_eq!(lock.mode() & 0o077, 0);

    let busy = SessionRequestLock::acquire(&directory, 1000, owner).unwrap_err();
    assert_eq!(classify_error(&busy), "busy");
    assert_eq!(broker_error(&busy).0, "busy");
    // Other users are independent; the lock is free again after the request.
    let other = SessionRequestLock::acquire(&directory, 1001, owner).unwrap();
    drop((first, other));
    drop(SessionRequestLock::acquire(&directory, 1000, owner).unwrap());

    // The directory must be private and owned by the trusted owner.
    assert!(SessionRequestLock::acquire(&directory, 1000, owner + 1).is_err());
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(SessionRequestLock::acquire(&directory, 1000, owner).is_err());
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    // Links are never followed: neither the directory nor the lock file.
    let linked = temp.path().join("linked");
    symlink(&directory, &linked).unwrap();
    assert!(SessionRequestLock::acquire(&linked, 1000, owner).is_err());
    let target = temp.path().join("target");
    symlink(&target, directory.join("1002.lock")).unwrap();
    assert!(SessionRequestLock::acquire(&directory, 1002, owner).is_err());
    assert!(!target.exists());
}

#[test]
fn pkexec_restore_home_must_be_the_callers_passwd_home() {
    use std::ffi::OsStr;
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let home = root.join("alice");
    let elsewhere = root.join("bob");
    for directory in [&home, &elsewhere] {
        fs::create_dir(directory).unwrap();
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let uid = fs::metadata(&home).unwrap().uid();
    let linked = root.join("linked");
    symlink(&home, &linked).unwrap();

    let bound = bind_pkexec_restore_home(&home, uid, &home).unwrap();
    assert_eq!(bound.path, home);
    let error = bind_pkexec_restore_home(&elsewhere, uid, &home).unwrap_err();
    assert_eq!(classify_error(&error), "invalid_request");
    // Neither a link to the home nor a home of another user is accepted.
    assert!(bind_pkexec_restore_home(&linked, uid, &home).is_err());
    assert!(bind_pkexec_restore_home(&home, uid + 1, &home).is_err());

    let passwd = |expected: u32, directory: &Path| {
        let directory = directory.to_owned();
        move |caller: u32| Ok((caller == expected).then_some(directory))
    };
    let uid_text = uid.to_string();
    let pkexec = OsStr::new(&uid_text);
    let (bound, requested_by) =
        bind_admin_restore_home(&home, Some(pkexec), passwd(uid, &home)).unwrap();
    assert_eq!((bound.path, requested_by), (home.clone(), uid));
    assert!(bind_admin_restore_home(&elsewhere, Some(pkexec), passwd(uid, &home)).is_err());
    // Unknown callers and malformed PKEXEC_UID values are refused.
    assert!(bind_admin_restore_home(&home, Some(pkexec), passwd(uid + 1, &home)).is_err());
    assert!(bind_admin_restore_home(&home, Some(OsStr::new("x")), passwd(uid, &home)).is_err());
    // An SSH forced command has no caller and keeps its fixed home.
    let (bound, requested_by) =
        bind_admin_restore_home(&elsewhere, None, |_| unreachable!()).unwrap();
    assert_eq!((bound.path, requested_by), (elsewhere, 0));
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

impl Fixture {
    /// Build a fresh browse index of `archive` for the fake repository.
    async fn index(&mut self, archive: &FakeArchive) {
        self.config.repository.location = "/test".into();
        Index::open(&self.config.index.path)
            .unwrap()
            .refresh(archive)
            .await
            .unwrap();
    }

    /// Archive path of `relative` below the bound home.
    fn archived(&self, relative: &str) -> String {
        path_of(&self.home.path.join(relative))
    }

    fn custom_items(&self, text: &str) {
        let file = self.home.path.join(crate::items::CUSTOM_ITEMS_FILE);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }
}

/// Scan `proc_root` instead of `/proc` for running applications.
fn with_proc_root<'a>(mut broker: Broker<'a>, proc_root: &Path) -> Broker<'a> {
    broker.proc_root = Some(proc_root.to_owned());
    broker
}

fn find<'a>(items: &'a Value, id: &str) -> Option<&'a Value> {
    items
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == id)
}

fn kinds(actions: &Value) -> Vec<&str> {
    actions
        .as_array()
        .unwrap()
        .iter()
        .map(|action| action["type"].as_str().unwrap())
        .collect()
}

fn add_plugin(fixture: &Fixture, archive: &mut FakeArchive) {
    let home = &fixture.home.path;
    archive.add(
        &home.join(".config/omarchy/plugins/acme.weather/manifest.json"),
        FakeEntry::File(br#"{"id": "acme.weather", "name": "Weather"}"#.to_vec()),
    );
    archive.add(
        &home.join(".config/omarchy/plugins/acme.weather/Widget.qml"),
        FakeEntry::File(b"Item {}".to_vec()),
    );
    archive.add(
        &home.join(".config/omarchy/shell.json"),
        FakeEntry::File(br#"{"bar": {"layout": {"right": [{"id": "acme.weather"}]}}}"#.to_vec()),
    );
}

#[tokio::test]
async fn items_lists_cached_suggestions_and_flags_unreadable_custom_items() {
    let mut fixture = Fixture::new();
    let mut archive = FakeArchive::new();
    add_plugin(&fixture, &mut archive);
    let home = fixture.home.path.clone();
    archive.add(
        &home.join(".gitconfig"),
        FakeEntry::File(b"[user]".to_vec()),
    );
    archive.add(
        &home.join("Documents/Projects/a.txt"),
        FakeEntry::File(b"x".to_vec()),
    );
    fixture.index(&archive).await;
    fixture.custom_items("[[item]]\nname = \"bad name\"\npaths = [\"Documents\"]\n");
    let action = json!({"action": "items", "snapshot": "test-archive"});

    for broker in [fixture.session(), fixture.admin(0)] {
        let listed = data(&broker, &archive, "items-1", action.clone()).await;
        assert_eq!(listed["source"], "cache");
        assert_eq!(listed["snapshot"], "test-archive");
        assert_eq!(listed["notes"].as_array().unwrap().len(), 1);
        assert_eq!(listed["notes"][0]["code"], "custom_items_unreadable");
        assert_eq!(listed["notes"][0]["level"], "warning");
        let items = &listed["items"];
        let plugin = find(items, "omarchy-plugin:acme.weather").unwrap();
        assert_eq!(plugin["kind"], "omarchy_plugin");
        assert_eq!(
            plugin["paths"],
            json!([fixture.archived(".config/omarchy/plugins/acme.weather")])
        );
        assert_eq!(plugin["present_paths"], 1);
        assert_eq!(plugin["requires_closed"], json!([]));
        let git = find(items, "app:git").unwrap();
        assert_eq!(git["kind"], "app");
        assert_eq!(git["present_paths"], 1);
        assert!(
            items
                .as_array()
                .unwrap()
                .iter()
                .all(|item| !item["id"].as_str().unwrap().starts_with("custom:"))
        );
    }

    // A readable item file adds its items without a note.
    fixture.custom_items(
        "[[item]]\nname = \"projects\"\nlabel = \"Projects\"\npaths = [\"Documents/Projects\"]\n",
    );
    let listed = data(&fixture.session(), &archive, "items-2", action).await;
    assert_eq!(listed["notes"], json!([]));
    let custom = find(&listed["items"], "custom:projects").unwrap();
    assert_eq!(custom["kind"], "custom");
    assert_eq!(custom["label"], "Projects");
    assert_eq!(custom["present_paths"], 1);
    assert!(find(&listed["items"], "omarchy-plugin:acme.weather").is_some());

    // Discovery reads only the cache: no Borg extraction, and a snapshot the
    // cache does not know is refused.
    let envelope = call(
        &fixture.session(),
        &archive,
        "items-3",
        json!({"action": "items", "snapshot": "absent"}),
    )
    .await;
    assert!(!envelope.ok);
    assert_eq!(extractions(&archive), 0);
}

#[tokio::test]
async fn item_plan_resolves_paths_and_plugins_live_without_changing_files() {
    let fixture = Fixture::new();
    let home = fixture.home.path.clone();
    let notes = home.join("Documents/notes.txt");
    fs::create_dir_all(notes.parent().unwrap()).unwrap();
    fs::create_dir_all(home.join(".config/omarchy/plugins")).unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&notes, FakeEntry::File(b"archived".to_vec()));
    add_plugin(&fixture, &mut archive);
    let session = with_proc_root(fixture.session(), &fixture.root.join("no-proc"));
    let plan_of =
        |item: String| json!({"action": "item_plan", "snapshot": "test-archive", "item": item});

    let plan = data(
        &session,
        &archive,
        "plan-path",
        plan_of(format!("path:{}", path_of(&notes))),
    )
    .await;
    let item = &plan["item"];
    assert_eq!(item["id"], format!("path:{}", path_of(&notes)));
    assert_eq!(item["kind"], "path");
    assert_eq!(item["label"], "notes.txt");
    assert_eq!(item["description"], "File");
    assert_eq!(item["snapshot"], "test-archive");
    assert_eq!(item["snapshot_id"], "a".repeat(64));
    assert_eq!(item["paths"], json!([path_of(&notes)]));
    assert_eq!(item["missing_paths"], json!([]));
    assert_eq!(item["post_actions"], json!([]));
    assert_eq!(item["running_apps"], json!([]));
    assert_eq!(plan["plan"]["snapshot"], "test-archive");
    assert_eq!(plan["plan"]["snapshot_id"], "a".repeat(64));
    let entry = &plan["plan"]["entries"][0];
    assert_eq!(entry["archive_path"], path_of(&notes));
    assert_eq!(entry["target"], json!(notes));
    assert_eq!(entry["action"], "create");

    let plugin = home.join(".config/omarchy/plugins/acme.weather");
    let plan = data(
        &session,
        &archive,
        "plan-plugin",
        plan_of("omarchy-plugin:acme.weather".into()),
    )
    .await;
    let item = &plan["item"];
    assert_eq!(item["kind"], "omarchy_plugin");
    assert_eq!(item["label"], "acme.weather");
    assert_eq!(item["paths"], json!([path_of(&plugin)]));
    assert_eq!(
        kinds(&item["post_actions"]),
        ["omarchy_plugin_rescan", "omarchy_plugin_enable"]
    );
    assert_eq!(
        item["post_actions"][1]["argv"],
        json!([
            "omarchy",
            "plugin",
            "enable",
            "acme.weather",
            "right",
            "--index",
            "0"
        ])
    );
    let entry = &plan["plan"]["entries"][0];
    assert_eq!(entry["target"], json!(plugin));
    assert_eq!(entry["action"], "create");

    // Planning never publishes anything.
    assert!(!notes.exists());
    assert!(!plugin.exists());
    assert!(!fixture.home.restored_root("test").exists());
}

#[tokio::test]
async fn items_missing_from_the_snapshot_are_typed_not_in_snapshot() {
    let fixture = Fixture::new();
    let mut archive = FakeArchive::new();
    archive.add(
        &fixture.home.path.join("present.txt"),
        FakeEntry::File(b"x".to_vec()),
    );
    let items = [
        format!("path:{}", fixture.archived("absent.txt")),
        "omarchy-plugin:missing".to_owned(),
        "omarchy-theme:missing".to_owned(),
        "app:git".to_owned(),
    ];
    for broker in [fixture.session(), fixture.admin(0)] {
        for item in &items {
            for action in [
                json!({"action": "item_plan", "snapshot": "test-archive", "item": item}),
                json!({"action": "item_restore", "snapshot": "test-archive", "item": item,
                    "confirmation": "replace"}),
            ] {
                assert_eq!(
                    error_code(&broker, &archive, action).await,
                    "not_in_snapshot",
                    "{item}"
                );
            }
        }
    }
    assert_eq!(extractions(&archive), 0);
}

#[tokio::test]
async fn malformed_or_unknown_item_ids_are_invalid_requests() {
    let fixture = Fixture::new();
    let archive = FakeArchive::new();
    for item in [
        "unknown:x",
        "custom:missing",
        "app:not-an-app",
        "omarchy:nothing",
        "no-prefix",
        "omarchy-plugin:../x",
    ] {
        for broker in [fixture.session(), fixture.admin(0)] {
            assert_eq!(
                error_code(
                    &broker,
                    &archive,
                    json!({"action": "item_plan", "snapshot": "test-archive", "item": item}),
                )
                .await,
                "invalid_request",
                "{item}"
            );
        }
    }
    assert_eq!(extractions(&archive), 0);
}

#[tokio::test]
async fn session_items_are_confined_to_the_callers_home() {
    let fixture = Fixture::new();
    let outside = fixture.root.join("etc/hosts");
    let mut archive = FakeArchive::new();
    archive.add(&outside, FakeEntry::File(b"hosts".to_vec()));
    archive.add(&fixture.home.path, FakeEntry::Directory);
    let item = format!("path:{}", path_of(&outside));
    let plan = json!({"action": "item_plan", "snapshot": "test-archive", "item": item});
    let restore = json!({"action": "item_restore", "snapshot": "test-archive", "item": item,
        "confirmation": "replace"});
    let session = fixture.session();
    assert_eq!(
        error_code(&session, &archive, plan.clone()).await,
        "admin_required"
    );
    assert_eq!(
        error_code(&session, &archive, restore).await,
        "admin_required"
    );
    // The home itself is not strictly below the home either.
    assert_eq!(
        error_code(
            &session,
            &archive,
            json!({"action": "item_plan", "snapshot": "test-archive",
                "item": format!("path:{}", path_of(&fixture.home.path))}),
        )
        .await,
        "admin_required"
    );
    assert_eq!(extractions(&archive), 0);
    assert!(!outside.exists());

    // An administrator may plan the same item.
    let planned = data(&fixture.admin(0), &archive, "admin-plan", plan).await;
    assert_eq!(planned["item"]["paths"], json!([path_of(&outside)]));
    assert!(!outside.exists());
}

#[tokio::test]
async fn item_restore_requires_confirmation_and_records_the_item() {
    let fixture = Fixture::new();
    let plugin = fixture
        .home
        .path
        .join(".config/omarchy/plugins/acme.weather");
    fs::create_dir_all(&plugin).unwrap();
    fs::write(plugin.join("Widget.qml"), "current").unwrap();
    let mut archive = FakeArchive::new();
    add_plugin(&fixture, &mut archive);
    let session = with_proc_root(fixture.session(), &fixture.root.join("no-proc"));
    let restore = |confirmation: &str| {
        json!({"action": "item_restore", "snapshot": "test-archive",
            "item": "omarchy-plugin:acme.weather", "confirmation": confirmation})
    };
    for confirmation in ["", "yes", "replac", "replace now"] {
        assert_eq!(
            error_code(&session, &archive, restore(confirmation)).await,
            "confirmation_required",
            "{confirmation:?}"
        );
    }
    assert_eq!(extractions(&archive), 0);
    assert_eq!(read(&plugin.join("Widget.qml")), "current");

    let restored = data(&session, &archive, "item-1", restore("Replace")).await;
    let summary: RestoreSummary = serde_json::from_value(restored["restore"].clone()).unwrap();
    assert_eq!(summary.state, RecordState::Applied);
    assert_eq!(summary.item.as_deref(), Some("omarchy-plugin:acme.weather"));
    assert_eq!(summary.label.as_deref(), Some("acme.weather"));
    assert_eq!(summary.requested_by, fixture.home.uid);
    assert!(summary.id.ends_with("-item-1"));
    assert!(summary.can_undo);
    assert_eq!(summary.entries[0].target, plugin);
    assert_eq!(
        kinds(&restored["post_actions"]),
        ["omarchy_plugin_rescan", "omarchy_plugin_enable"]
    );
    assert_eq!(
        restored["post_actions"][0]["argv"],
        json!(["omarchy-shell", "shell", "rescanPlugins"])
    );
    assert!(restored["notes"].is_array());
    assert_eq!(read(&plugin.join("Widget.qml")), "Item {}");
    assert_eq!(read(&summary.entries[0].kept.join("Widget.qml")), "current");
    // shell.json is never replaced by a plugin item.
    assert!(
        !fixture
            .home
            .path
            .join(".config/omarchy/shell.json")
            .exists()
    );

    // The history shows the item and undo brings the previous version back.
    let listed = data(&session, &archive, "list", json!({"action": "restores"})).await;
    assert_eq!(listed["restores"][0]["item"], "omarchy-plugin:acme.weather");
    assert_eq!(listed["restores"][0]["label"], "acme.weather");
    data(
        &session,
        &archive,
        "undo",
        json!({"action": "restore_undo", "id": summary.id}),
    )
    .await;
    assert_eq!(read(&plugin.join("Widget.qml")), "current");
}

#[tokio::test]
async fn item_restore_waits_until_required_applications_are_closed() {
    let fixture = Fixture::new();
    let settings = fixture.home.path.join("Projects/app/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(&settings, "current").unwrap();
    let mut archive = FakeArchive::new();
    archive.add(&settings, FakeEntry::File(b"archived".to_vec()));
    fixture.custom_items(
        "[[item]]\nname = \"app\"\nlabel = \"App\"\npaths = [\"Projects/app\", \"Missing\"]\n\
         requires_closed = [\"myapp\", \"otherapp\"]\n",
    );
    let proc_root = fixture.root.join("proc");
    fs::create_dir_all(proc_root.join("4242")).unwrap();
    fs::write(proc_root.join("4242/comm"), "myapp\n").unwrap();
    // Only numeric process entries count.
    fs::create_dir_all(proc_root.join("self")).unwrap();
    fs::write(proc_root.join("self/comm"), "otherapp\n").unwrap();
    let session = with_proc_root(fixture.session(), &proc_root);

    let plan = data(
        &session,
        &archive,
        "plan",
        json!({"action": "item_plan", "snapshot": "test-archive", "item": "custom:app"}),
    )
    .await;
    let item = &plan["item"];
    assert_eq!(item["kind"], "custom");
    assert_eq!(item["paths"], json!([fixture.archived("Projects/app")]));
    assert_eq!(item["missing_paths"], json!([fixture.archived("Missing")]));
    assert_eq!(item["requires_closed"], json!(["myapp", "otherapp"]));
    assert_eq!(item["running_apps"], json!(["myapp"]));
    assert!(
        item["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|note| note["code"] == "application_running")
    );

    let restore = json!({"action": "item_restore", "snapshot": "test-archive",
        "item": "custom:app", "confirmation": "replace"});
    for broker in [&session, &with_proc_root(fixture.admin(0), &proc_root)] {
        assert_eq!(
            error_code(broker, &archive, restore.clone()).await,
            "apps_running"
        );
    }
    assert_eq!(extractions(&archive), 0);
    assert_eq!(read(&settings), "current");
    assert!(!fixture.home.restored_root("test").exists());

    fs::remove_file(proc_root.join("4242/comm")).unwrap();
    let restored = data(&session, &archive, "item-2", restore).await;
    assert_eq!(restored["restore"]["item"], "custom:app");
    assert_eq!(restored["restore"]["label"], "App");
    assert_eq!(restored["post_actions"], json!([]));
    assert_eq!(read(&settings), "archived");
}

#[tokio::test]
async fn search_and_versions_answer_from_the_cache_and_validate_input() {
    let mut fixture = Fixture::new();
    let notes = fixture.home.path.join("notes.txt");
    let other = fixture.home.path.join("Documents/notes-2.txt");
    let mut archive = FakeArchive::new();
    archive.add(&notes, FakeEntry::File(b"notes".to_vec()));
    archive.add(&other, FakeEntry::File(b"other notes".to_vec()));
    fixture.index(&archive).await;
    let session = fixture.session();

    let found = data(
        &session,
        &archive,
        "search-1",
        json!({"action": "search", "query": "notes"}),
    )
    .await;
    assert_eq!(found["source"], "cache");
    assert_eq!(found["offset"], 0);
    assert_eq!(found["limit"], 200);
    assert_eq!(found["total"], 2);
    assert_eq!(found["truncated"], false);
    assert_eq!(found["total_capped"], false);
    let mut paths: Vec<&str> = found["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    paths.sort_unstable();
    let mut expected = [path_of(&other), path_of(&notes)];
    expected.sort_unstable();
    assert_eq!(paths, expected);
    for key in ["snapshot", "path", "kind", "size", "mtime"] {
        assert!(found["entries"][0].get(key).is_some(), "{key}");
    }
    assert_eq!(found["entries"][0]["snapshot"], "test-archive");

    let paged = data(
        &session,
        &archive,
        "search-2",
        json!({"action": "search", "query": "notes", "all_snapshots": true, "limit": 1}),
    )
    .await;
    assert_eq!(paged["entries"].as_array().unwrap().len(), 1);
    assert_eq!(paged["truncated"], true);

    for invalid in [
        json!({"query": ""}),
        json!({"query": "   "}),
        json!({"query": "a".repeat(1025)}),
        json!({"query": "a\u{0}b"}),
        json!({"query": "notes", "limit": 0}),
        json!({"query": "notes", "limit": 501}),
        json!({"query": "notes", "offset": 1_000_001}),
    ] {
        let mut action = invalid.clone();
        action["action"] = json!("search");
        assert_eq!(
            error_code(&session, &archive, action).await,
            "invalid_request",
            "{invalid}"
        );
    }

    let versions = data(
        &session,
        &archive,
        "versions-1",
        json!({"action": "versions", "path": format!("/{}/", path_of(&notes))}),
    )
    .await;
    assert_eq!(versions["source"], "cache");
    assert_eq!(versions["path"], path_of(&notes));
    assert_eq!(versions["versions"].as_array().unwrap().len(), 1);
    let version = &versions["versions"][0];
    for key in [
        "type",
        "size",
        "mtime",
        "mode",
        "link_target",
        "first_snapshot",
        "last_snapshot",
        "first_seen",
        "last_seen",
        "snapshots",
        "deleted_after",
        "deleted_seen",
    ] {
        assert!(version.get(key).is_some(), "{key}");
    }
    assert_eq!(version["type"], "file");
    assert_eq!(version["size"], 5);
    assert_eq!(version["first_snapshot"], "test-archive");
    assert_eq!(version["snapshots"], 1);
    let absent = data(
        &session,
        &archive,
        "versions-2",
        json!({"action": "versions", "path": fixture.archived("absent")}),
    )
    .await;
    assert_eq!(absent["versions"], json!([]));
    for path in ["", "/", "home/../etc", "home//x", "home/./x", "a\u{0}b"] {
        assert_eq!(
            error_code(
                &session,
                &archive,
                json!({"action": "versions", "path": path})
            )
            .await,
            "invalid_request",
            "{path:?}"
        );
    }
    assert_eq!(extractions(&archive), 0);
}

#[tokio::test]
async fn cache_failures_of_search_are_not_reported_as_invalid_requests() {
    let fixture = Fixture::new();
    let archive = FakeArchive::new();
    fs::write(&fixture.config.index.path, "not an index").unwrap();
    let session = fixture.session();
    for action in [
        json!({"action": "search", "query": "notes"}),
        json!({"action": "versions", "path": "home/notes"}),
    ] {
        assert_eq!(
            error_code(&session, &archive, action.clone()).await,
            "operation_failed",
            "{action}"
        );
    }
    fs::remove_file(&fixture.config.index.path).unwrap();
    assert_eq!(
        error_code(
            &session,
            &archive,
            json!({"action": "search", "query": "notes"})
        )
        .await,
        "stale_index"
    );
}

#[tokio::test]
async fn preview_reads_small_archived_files_and_classifies_them() {
    let fixture = Fixture::new();
    let home = fixture.home.path.clone();
    let text = "grüße\n";
    let limit = MAX_PREVIEW_BYTES as usize;
    let mut archive = FakeArchive::new();
    archive.add(&home.join("notes.txt"), FakeEntry::File(text.into()));
    archive.add(&home.join("blob.bin"), FakeEntry::File(b"a\0b".to_vec()));
    archive.add(&home.join("latin1.txt"), FakeEntry::File(vec![0xff, b'a']));
    archive.add(&home.join("limit.txt"), FakeEntry::File(vec![b'a'; limit]));
    archive.add(
        &home.join("large.txt"),
        FakeEntry::File(vec![b'a'; limit + 1]),
    );
    archive.add(
        &home.join("Documents/inner.txt"),
        FakeEntry::File(b"x".to_vec()),
    );
    archive.add(&home.join("link"), FakeEntry::Symlink("notes.txt".into()));
    let session = fixture.session();
    let preview = |relative: &str| {
        json!({"action": "preview", "snapshot": "test-archive",
            "path": format!("/{}", fixture.archived(relative))})
    };

    assert_eq!(
        data(&session, &archive, "text", preview("notes.txt")).await,
        json!({"snapshot": "test-archive", "snapshot_id": "a".repeat(64),
            "path": fixture.archived("notes.txt"), "state": "text",
            "size": text.len(), "text": text})
    );
    for (relative, state, size) in [
        ("blob.bin", "binary", json!(3)),
        ("latin1.txt", "binary", json!(2)),
        ("large.txt", "too_large", json!(limit + 1)),
        ("Documents", "not_regular_file", json!(0)),
        ("link", "not_regular_file", json!(0)),
        ("absent.txt", "absent", Value::Null),
    ] {
        let result = data(&session, &archive, "preview", preview(relative)).await;
        assert_eq!(result["state"], state, "{relative}");
        assert_eq!(result["size"], size, "{relative}");
        assert_eq!(result["text"], Value::Null, "{relative}");
        assert_eq!(result["path"], fixture.archived(relative));
    }
    let at_limit = data(&session, &archive, "limit", preview("limit.txt")).await;
    assert_eq!(at_limit["state"], "text");
    assert_eq!(at_limit["text"].as_str().unwrap().len(), limit);
    // Only the four regular files within the limit were extracted.
    assert_eq!(extractions(&archive), 4);
    // A preview publishes nothing and leaves no scratch copy behind.
    assert!(!fixture.home.restored_root("test").exists());
    assert_eq!(
        fs::read_dir(&fixture.config.restore.staging_dir)
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn session_previews_stay_on_the_callers_own_files() {
    let fixture = Fixture::new();
    let outside = fixture.root.join("etc/hosts");
    let theirs = fixture.home.path.join("shared/theirs.txt");
    let mut archive = FakeArchive::new();
    archive.add(&outside, FakeEntry::File(b"hosts".to_vec()));
    archive.add_owned(
        &theirs,
        FakeEntry::File(b"theirs".to_vec()),
        fixture.home.uid + 1,
    );
    let preview = |path: &Path| json!({"action": "preview", "snapshot": "test-archive", "path": path_of(path)});
    let session = fixture.session();
    for path in [&outside, &fixture.home.path, &theirs] {
        assert_eq!(
            error_code(&session, &archive, preview(path)).await,
            "admin_required",
            "{}",
            path.display()
        );
    }
    assert_eq!(extractions(&archive), 0);

    let admin = fixture.admin(0);
    assert_eq!(
        data(&admin, &archive, "theirs", preview(&theirs)).await["text"],
        "theirs"
    );
    assert_eq!(
        data(&admin, &archive, "outside", preview(&outside)).await["text"],
        "hosts"
    );
    for broker in [&session, &admin] {
        for path in ["", "/", "home/../etc", "home//x", "home/./x"] {
            assert_eq!(
                error_code(
                    broker,
                    &archive,
                    json!({"action": "preview", "snapshot": "test-archive", "path": path}),
                )
                .await,
                "invalid_request",
                "{path:?}"
            );
        }
    }
}

#[tokio::test]
async fn only_administrators_remap_another_home_into_the_bound_home() {
    let fixture = Fixture::new();
    let hypr = fixture.home.path.join(".config/hypr");
    fs::create_dir_all(&hypr).unwrap();
    fs::write(hypr.join("hyprland.conf"), "current").unwrap();
    let mine = fixture.home.path.join("notes.txt");
    let old_owner = nix::unistd::Uid::effective().as_raw().wrapping_add(4242);
    let mut archive = FakeArchive::new();
    for directory in [
        "/home/olduser",
        "/home/olduser/.config",
        "/home/olduser/.config/hypr",
    ] {
        archive.add_owned(Path::new(directory), FakeEntry::Directory, old_owner);
    }
    archive.add_owned(
        Path::new("/home/olduser/.config/hypr/hyprland.conf"),
        FakeEntry::File(b"archived".to_vec()),
        old_owner,
    );
    archive.add(&mine, FakeEntry::File(b"notes".to_vec()));
    let selection = "home/olduser/.config/hypr";
    let request = |action: &str, path: &str, from_home: &str| {
        let mut request = json!({"action": action, "snapshot": "test-archive",
            "path": path, "from_home": from_home});
        if action == "restore_replace" {
            request["confirmation"] = json!("replace");
        }
        request
    };

    let session = fixture.session();
    let admin = fixture.admin(fixture.home.uid);
    for action in ["restore_plan", "restore_replace"] {
        // A session never remaps, even for a selection inside its own home.
        for path in [selection.to_owned(), path_of(&mine)] {
            assert_eq!(
                error_code(&session, &archive, request(action, &path, "home/olduser")).await,
                "admin_required",
                "{action} {path}"
            );
        }
        for from_home in [
            "",
            "etc",
            "home",
            "home/a/b",
            "/home/olduser",
            "home/../etc",
        ] {
            assert_eq!(
                error_code(&admin, &archive, request(action, selection, from_home)).await,
                "invalid_request",
                "{action} {from_home:?}"
            );
        }
    }
    assert_eq!(extractions(&archive), 0);
    assert_eq!(read(&hypr.join("hyprland.conf")), "current");

    let plan = data(
        &admin,
        &archive,
        "remap-plan",
        request("restore_plan", selection, "home/olduser"),
    )
    .await;
    assert_eq!(plan["entries"][0]["archive_path"], selection);
    assert_eq!(plan["entries"][0]["target"], json!(hypr));
    assert_eq!(plan["entries"][0]["action"], "replace");
    assert_eq!(read(&hypr.join("hyprland.conf")), "current");

    let applied: RestoreSummary = serde_json::from_value(
        data(
            &admin,
            &archive,
            "remap-1",
            request("restore_replace", selection, "home/olduser"),
        )
        .await,
    )
    .unwrap();
    assert_eq!(applied.state, RecordState::Applied);
    assert_eq!(applied.entries[0].archive_path, selection);
    assert_eq!(applied.entries[0].target, hypr);
    assert!(
        applied.entries[0]
            .kept
            .starts_with(fixture.home.restored_root("test"))
    );
    let restored = hypr.join("hyprland.conf");
    assert_eq!(read(&restored), "archived");
    assert_eq!(fs::metadata(&restored).unwrap().uid(), fixture.home.uid);
    assert_eq!(
        read(&applied.entries[0].kept.join("hyprland.conf")),
        "current"
    );
}

#[tokio::test]
async fn browse_compare_adds_live_metadata_confined_to_the_bound_home() {
    let mut fixture = Fixture::new();
    let home = fixture.home.path.clone();
    let mut archive = FakeArchive::new();
    archive.add(
        &home.join("changed.txt"),
        FakeEntry::File(b"archived".to_vec()),
    );
    archive.add(&home.join("gone.txt"), FakeEntry::File(b"x".to_vec()));
    archive.add(&home.join("kind"), FakeEntry::File(b"x".to_vec()));
    archive.add(
        &fixture.root.join("etc/hosts"),
        FakeEntry::File(b"hosts".to_vec()),
    );
    fs::write(home.join("changed.txt"), "changed live").unwrap();
    fs::create_dir(home.join("kind")).unwrap();
    fixture.index(&archive).await;
    let browse = |parent: &Path, compare: Option<bool>| {
        let mut action = json!({"action": "browse", "snapshot": "test-archive",
            "parent": path_of(parent)});
        if let Some(compare) = compare {
            action["compare"] = json!(compare);
        }
        action
    };
    let live_of = |page: &Value, path: &Path| {
        page["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["path"] == path_of(path))
            .unwrap()["live"]
            .clone()
    };

    for broker in [fixture.session(), fixture.admin(0)] {
        let page = data(&broker, &archive, "compare", browse(&home, Some(true))).await;
        assert_eq!(page["total"], 3);
        let changed = live_of(&page, &home.join("changed.txt"));
        assert_eq!(changed["state"], "changed");
        assert_eq!(changed["kind"], "file");
        assert_eq!(changed["size"], "changed live".len());
        assert!(changed["mtime"].is_string());
        assert_eq!(
            live_of(&page, &home.join("gone.txt")),
            json!({"state": "missing", "kind": null, "size": null, "mtime": null})
        );
        let kind = live_of(&page, &home.join("kind"));
        assert_eq!(kind["state"], "type_changed");
        assert_eq!(kind["kind"], "directory");

        // Entries outside the bound home are never inspected.
        let page = data(
            &broker,
            &archive,
            "outside",
            browse(&fixture.root, Some(true)),
        )
        .await;
        assert_eq!(
            live_of(&page, &fixture.root.join("etc"))["state"],
            "out_of_scope"
        );
        assert!(live_of(&page, &home)["state"].is_string());

        let plain = data(&broker, &archive, "plain", browse(&home, None)).await;
        assert!(
            plain["entries"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry.get("live").is_none())
        );
    }
    assert_eq!(extractions(&archive), 0);
}
