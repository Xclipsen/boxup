use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use serde_json::json;

use super::omarchy::{
    LinkTarget, LiveEntry, Viewer, classify_link, has_access_acl, read_public_file, searchable_by,
    visible_entry,
};
use super::*;
use crate::restore::test_support::{FakeArchive, FakeEntry, config, extractions, path_of};
use crate::restore::{HomeBinding, RestoreScope, restore_in_place};

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    prefix: String,
    config: Config,
    archive: FakeArchive,
}

fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let home = root.join("home/alice");
    fs::create_dir_all(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let mut config = config(&root);
    config.restore.max_files = 1000;
    config.restore.max_bytes = 10_000_000;
    Fixture {
        _temp: temp,
        prefix: path_of(&home),
        root,
        home,
        config,
        archive: FakeArchive::new(),
    }
}

impl Fixture {
    /// Like the brokers, bound to the home owner.
    fn context(&self) -> ItemContext {
        ItemContext::new(&self.prefix)
            .unwrap()
            .with_proc_root(self.root.join("no-proc"))
            .with_process_owner(fs::metadata(&self.home).unwrap().uid())
    }

    fn add(&mut self, relative: &str, entry: FakeEntry) {
        self.archive.add(&self.home.join(relative), entry);
    }

    fn path(&self, relative: &str) -> String {
        format!("{}/{relative}", self.prefix)
    }

    async fn resolve(&self, id: &str) -> Result<ResolvedItem> {
        self.resolve_with(id, &self.context()).await
    }

    async fn resolve_with(&self, id: &str, context: &ItemContext) -> Result<ResolvedItem> {
        resolve_live(&self.archive, &self.config, "test-archive", id, context).await
    }
}

fn json_file(value: serde_json::Value) -> FakeEntry {
    FakeEntry::File(serde_json::to_vec(&value).unwrap())
}

fn codes(item: &ResolvedItem) -> Vec<&str> {
    item.notes.iter().map(|note| note.code.as_str()).collect()
}

fn enable_argv(item: &ResolvedItem) -> Option<Vec<String>> {
    item.post_actions.iter().find_map(|action| match action {
        PostAction::OmarchyPluginEnable { argv, .. } => Some(argv.clone()),
        _ => None,
    })
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[tokio::test]
async fn plugin_folder_resolves_with_its_bar_placement_and_restores_without_shell_json() {
    let mut f = fixture();
    f.add(
        ".config/omarchy/plugins/acme.weather/manifest.json",
        json_file(json!({"id": "acme.weather", "name": "Weather"})),
    );
    f.add(
        ".config/omarchy/plugins/acme.weather/Widget.qml",
        FakeEntry::File(b"Item {}".to_vec()),
    );
    f.add(
        ".config/omarchy/shell.json",
        json_file(json!({
            "version": 1,
            "bar": {"layout": {
                "left": [{"id": "omarchy.menu"}],
                "right": [{"id": "omarchy.tray"}, "other.widget", {"id": "acme.weather", "units": "metric"}]
            }},
            "plugins": [{"id": "other.service"}]
        })),
    );

    let item = f.resolve("omarchy-plugin:acme.weather").await.unwrap();

    assert_eq!(item.kind, ItemKind::OmarchyPlugin);
    assert_eq!(item.label, "acme.weather");
    assert_eq!(
        item.description,
        "Omarchy shell plugin \u{201c}Weather\u{201d}"
    );
    assert_eq!(item.snapshot_id, "a".repeat(64));
    assert_eq!(item.paths, [f.path(".config/omarchy/plugins/acme.weather")]);
    assert!(codes(&item).contains(&"widget_settings"));
    assert_eq!(item.post_actions.len(), 2);
    assert_eq!(
        serde_json::to_value(&item.post_actions[0]).unwrap(),
        json!({
            "type": "omarchy_plugin_rescan",
            "description": "Rescan Omarchy shell plugins so the restored plugin code is loaded.",
            "argv": ["omarchy-shell", "shell", "rescanPlugins"]
        })
    );
    let enable = serde_json::to_value(&item.post_actions[1]).unwrap();
    assert_eq!(enable["type"], "omarchy_plugin_enable");
    assert_eq!(enable["plugin"], "acme.weather");
    assert_eq!(enable["section"], "right");
    assert_eq!(enable["index"], 2);
    assert_eq!(
        enable["argv"],
        json!([
            "omarchy",
            "plugin",
            "enable",
            "acme.weather",
            "right",
            "--index",
            "2"
        ])
    );

    let home = HomeBinding::from_directory(&f.home).unwrap();
    let request = item.in_place_request(RestoreScope::Session, Some(home.clone()), home.uid, None);
    assert_eq!(request.item.as_deref(), Some("omarchy-plugin:acme.weather"));
    restore_in_place(&f.archive, &f.config, &request, |_| {})
        .await
        .unwrap();
    assert!(
        f.home
            .join(".config/omarchy/plugins/acme.weather/Widget.qml")
            .is_file()
    );
    assert!(!f.home.join(".config/omarchy/shell.json").exists());
}

fn add_plugin_repository(f: &mut Fixture, link_target: &str) {
    let repository = "workspace/omarchy-plugins";
    f.add(
        &format!("{repository}/.git/HEAD"),
        FakeEntry::File(b"ref: refs/heads/main\n".to_vec()),
    );
    f.add(
        &format!("{repository}/install"),
        FakeEntry::Executable(b"#!/bin/sh\n".to_vec()),
    );
    f.add(
        &format!("{repository}/plugins/la.clock/manifest.json"),
        json_file(json!({"id": "la.clock", "name": "My Clock"})),
    );
    f.add(
        ".config/omarchy/plugins/la.clock",
        FakeEntry::Symlink(link_target.to_owned()),
    );
    f.add(
        ".config/omarchy/shell.json",
        json_file(json!({"bar": {"layout": {"center": [{"id": "la.clock"}]}}})),
    );
}

#[tokio::test]
async fn linked_plugin_includes_its_repository_folder_and_offers_the_install_script() {
    let mut f = fixture();
    let target = format!("/{}", f.path("workspace/omarchy-plugins/plugins/la.clock"));
    add_plugin_repository(&mut f, &target);
    let install = f.home.join("workspace/omarchy-plugins/install");
    fs::create_dir_all(install.parent().unwrap()).unwrap();
    fs::write(&install, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&install, fs::Permissions::from_mode(0o700)).unwrap();

    let item = f.resolve("omarchy-plugin:la.clock").await.unwrap();

    assert_eq!(
        item.paths,
        [
            f.path(".config/omarchy/plugins/la.clock"),
            f.path("workspace/omarchy-plugins/plugins/la.clock"),
        ]
    );
    let install = install.display().to_string();
    let repository = f
        .home
        .join("workspace/omarchy-plugins")
        .display()
        .to_string();
    assert_eq!(
        item.post_actions[0],
        PostAction::RunInstallScript {
            description: item.post_actions[0].description().to_owned(),
            argv: vec![install.clone()],
            path: install,
            repository,
        }
    );
    assert!(matches!(
        item.post_actions[1],
        PostAction::OmarchyPluginRescan { .. }
    ));
    assert_eq!(
        enable_argv(&item).unwrap(),
        strings(&[
            "omarchy", "plugin", "enable", "la.clock", "center", "--index", "0"
        ])
    );
    let codes = codes(&item);
    assert!(codes.contains(&"link_target_included"));
    assert!(codes.contains(&"git_working_tree"));
    assert!(!codes.contains(&"plugin_id_unverified"));
    assert!(item.paths.iter().all(|path| !path.ends_with("shell.json")));
}

#[tokio::test]
async fn relative_plugin_link_resolves_and_missing_live_install_script_is_only_a_note() {
    let mut f = fixture();
    add_plugin_repository(
        &mut f,
        "../../../workspace/omarchy-plugins/plugins/la.clock",
    );

    let item = f.resolve("omarchy-plugin:la.clock").await.unwrap();

    assert!(
        item.paths
            .contains(&f.path("workspace/omarchy-plugins/plugins/la.clock"))
    );
    assert!(
        !item
            .post_actions
            .iter()
            .any(|action| matches!(action, PostAction::RunInstallScript { .. }))
    );
    let note = item
        .notes
        .iter()
        .find(|note| note.code == "install_script_unavailable")
        .unwrap();
    assert!(
        note.message
            .contains(&format!("path:{}", f.path("workspace/omarchy-plugins")))
    );
}

#[tokio::test]
async fn plugin_linked_outside_home_restores_only_the_link_and_warns_when_missing() {
    let mut f = fixture();
    f.add(
        ".config/omarchy/plugins/vendor-panel",
        FakeEntry::Symlink("/opt/boxup-items-test-absent/vendor-panel".into()),
    );
    f.add(
        ".config/omarchy/shell.json",
        json_file(json!({"bar": {"layout": {"right": [{"id": "vendor-panel"}]}}})),
    );

    let item = f.resolve("omarchy-plugin:vendor-panel").await.unwrap();

    assert_eq!(item.paths, [f.path(".config/omarchy/plugins/vendor-panel")]);
    let codes = codes(&item);
    assert!(codes.contains(&"link_target_outside_home"));
    assert!(codes.contains(&"link_target_missing"));
    assert!(codes.contains(&"plugin_id_unverified"));
    assert_eq!(
        enable_argv(&item).unwrap(),
        strings(&[
            "omarchy",
            "plugin",
            "enable",
            "vendor-panel",
            "right",
            "--index",
            "0"
        ])
    );
}

#[tokio::test]
async fn missing_link_targets_are_reported_only_where_the_user_could_look() {
    let mut f = fixture();
    let owner = fs::metadata(&f.home).unwrap().uid();
    // A private directory standing in for /root: the test user owns it, so
    // a context for another viewer models an unprivileged caller.
    let private = f.root.join("private");
    fs::create_dir(&private).unwrap();
    fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
    f.add(
        ".config/omarchy/plugins/outside",
        FakeEntry::Symlink(private.join("absent-plugin").display().to_string()),
    );
    // Home targets that are not archived; `escape` is a live link out of
    // the home into the private directory.
    symlink(&private, f.home.join("escape")).unwrap();
    f.add(
        ".config/omarchy/plugins/escaped",
        FakeEntry::Symlink(f.home.join("escape/absent-plugin").display().to_string()),
    );
    fs::create_dir(f.home.join("real")).unwrap();
    f.add(
        ".config/omarchy/plugins/inside",
        FakeEntry::Symlink(f.home.join("real/absent-plugin").display().to_string()),
    );

    let other = f.context().with_process_owner(owner + 1);
    let item = f
        .resolve_with("omarchy-plugin:outside", &other)
        .await
        .unwrap();
    assert!(codes(&item).contains(&"link_target_outside_home"));
    assert!(!codes(&item).contains(&"link_target_missing"));
    // The owner of the private directory may look and gets the note.
    let item = f.resolve("omarchy-plugin:outside").await.unwrap();
    assert!(codes(&item).contains(&"link_target_missing"));

    // Root never follows the live link out of the home.
    let item = f.resolve("omarchy-plugin:escaped").await.unwrap();
    assert!(codes(&item).contains(&"link_target_not_archived"));
    assert!(!codes(&item).contains(&"link_target_missing"));
    let item = f.resolve("omarchy-plugin:inside").await.unwrap();
    assert!(codes(&item).contains(&"link_target_not_archived"));
    assert!(codes(&item).contains(&"link_target_missing"));
}

#[test]
fn live_lookups_disclose_only_what_the_viewer_could_inspect() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let owner = fs::metadata(&root).unwrap().uid();
    let private = root.join("private");
    fs::create_dir(&private).unwrap();
    fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
    let file = private.join("file");
    fs::write(&file, "x").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o750)).unwrap();
    symlink(&private, root.join("link")).unwrap();
    symlink(&file, private.join("file-link")).unwrap();
    let me = Some(Viewer {
        uid: owner,
        groups: None,
    });
    let other = Some(Viewer {
        uid: owner + 1,
        groups: None,
    });

    assert_eq!(
        visible_entry(&file, me),
        LiveEntry::Present {
            regular: true,
            mode: 0o750
        }
    );
    assert!(matches!(
        visible_entry(&private, me),
        LiveEntry::Present { regular: false, .. }
    ));
    assert_eq!(
        visible_entry(&private.join("absent"), me),
        LiveEntry::Absent
    );
    assert_eq!(
        visible_entry(&private.join("absent/deeper"), me),
        LiveEntry::Absent
    );
    assert_eq!(
        visible_entry(&file.join("below-a-file"), me),
        LiveEntry::Absent
    );
    // Another user cannot search the private directory: nothing is disclosed.
    for path in [&file, &private.join("absent")] {
        assert_eq!(visible_entry(path, other), LiveEntry::Unknown);
        assert_eq!(visible_entry(path, None), LiveEntry::Unknown);
    }
    // Links are never followed, neither on the way nor at the end.
    assert_eq!(
        visible_entry(&root.join("link/file"), me),
        LiveEntry::Unknown
    );
    assert_eq!(
        visible_entry(&root.join("link/absent"), me),
        LiveEntry::Unknown
    );
    assert_eq!(
        visible_entry(&private.join("file-link"), me),
        LiveEntry::Unknown
    );
    // Only absolute, normalized paths are looked up.
    assert_eq!(
        visible_entry(Path::new("relative/path"), me),
        LiveEntry::Unknown
    );
    assert_eq!(
        visible_entry(&private.join("../private/file"), me),
        LiveEntry::Unknown
    );
    assert_eq!(visible_entry(Path::new("/"), me), LiveEntry::Unknown);
}

fn world_searchable(path: &Path) -> bool {
    path.ancestors()
        .all(|path| fs::File::open(path).is_ok_and(|directory| searchable_by(&directory, None)))
}

/// Give `path` an access ACL with a named-user entry, as `setfacl -m u:UID:---`
/// would. Returns false where the filesystem has no ACL support.
fn set_named_user_acl(path: &Path, uid: u32) -> bool {
    const UNDEFINED: u32 = u32::MAX;
    let mut value = 2u32.to_le_bytes().to_vec();
    for (tag, permissions, id) in [
        (0x01u16, 7u16, UNDEFINED), // owner
        (0x02, 0, uid),             // named user
        (0x04, 5, UNDEFINED),       // owning group
        (0x10, 5, UNDEFINED),       // mask
        (0x20, 5, UNDEFINED),       // other
    ] {
        value.extend(tag.to_le_bytes());
        value.extend(permissions.to_le_bytes());
        value.extend(id.to_le_bytes());
    }
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: both strings are NUL-terminated and the value buffer is valid
    // for its length.
    let result = unsafe {
        libc::setxattr(
            name.as_ptr(),
            c"system.posix_acl_access".as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };
    if result == 0 {
        return true;
    }
    let error = std::io::Error::last_os_error();
    assert_eq!(error.raw_os_error(), Some(libc::EOPNOTSUPP), "{error}");
    false
}

#[test]
fn viewer_groups_come_from_the_user_database() {
    let euid = nix::unistd::geteuid();
    let context = ItemContext::new("home/alice")
        .unwrap()
        .with_process_owner(euid.as_raw());
    // Unknown groups until the broker supplies them.
    assert!(context.viewer().unwrap().groups.is_none());
    if let Some(groups) = user_groups(euid.as_raw()) {
        let user = nix::unistd::User::from_uid(euid).unwrap().unwrap();
        assert!(groups.contains(&user.gid.as_raw()));
        let context = context.with_viewer_groups(groups.clone());
        assert_eq!(context.viewer().unwrap().groups, Some(groups.as_slice()));
    }
}

#[test]
fn group_members_get_group_permissions_and_acls_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("shared");
    fs::create_dir(&directory).unwrap();
    let metadata = fs::metadata(&directory).unwrap();
    let (owner, group) = (metadata.uid(), metadata.gid());
    let stranger = owner.wrapping_add(1);
    let member: &[u32] = &[group.wrapping_add(7), group];
    let outsider: &[u32] = &[group.wrapping_add(1)];
    let viewer = |uid, groups| Some(Viewer { uid, groups });
    // Opened once: the checks read the current mode from the descriptor.
    let opened = fs::File::open(&directory).unwrap();
    let searchable = |mode, viewer| {
        fs::set_permissions(&directory, fs::Permissions::from_mode(mode)).unwrap();
        searchable_by(&opened, viewer)
    };

    // Group denied, others allowed: members get the group class.
    assert!(!searchable(0o705, viewer(stranger, Some(member))));
    assert!(searchable(0o705, viewer(stranger, Some(outsider))));
    assert!(searchable(0o705, viewer(owner, Some(member))));
    // Unknown membership and everyone need both classes.
    assert!(!searchable(0o705, viewer(stranger, None)));
    assert!(!searchable(0o705, None));
    // Group allowed, others denied.
    assert!(searchable(0o750, viewer(stranger, Some(member))));
    assert!(!searchable(0o750, viewer(stranger, Some(outsider))));
    assert!(!searchable(0o750, viewer(stranger, None)));
    assert!(searchable(0o755, viewer(stranger, None)));
    assert!(searchable(0o755, None));
    // The owner gets the owner class, even where others may search.
    assert!(!searchable(0o055, viewer(owner, Some(member))));

    // An ACL may deny a named user or group that the mode bits would allow:
    // nobody but the owner gets a disclosure through such a directory.
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!has_access_acl(&opened));
    if set_named_user_acl(&directory, owner) {
        assert!(has_access_acl(&opened));
        assert!(!searchable_by(&opened, viewer(stranger, Some(outsider))));
        assert!(!searchable_by(&opened, viewer(stranger, Some(member))));
        assert!(!searchable_by(&opened, None));
        assert!(searchable_by(&opened, viewer(owner, None)));
        let file = directory.join("public.json");
        fs::write(&file, "{}").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_public_file(&file, 1024).unwrap().is_none());
    }
}

fn public_package() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let plugin = root.join("pkg/vendor-panel");
    fs::create_dir_all(&plugin).unwrap();
    for directory in [&root, &root.join("pkg"), &plugin] {
        fs::set_permissions(directory, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let manifest = plugin.join("manifest.json");
    fs::write(&manifest, br#"{"id": "vendor.panel", "name": "Vendor"}"#).unwrap();
    fs::set_permissions(&manifest, fs::Permissions::from_mode(0o644)).unwrap();
    (temp, plugin)
}

#[tokio::test]
async fn package_plugin_uses_the_public_live_manifest_id() {
    let (_package, plugin) = public_package();
    let mut f = fixture();
    f.add(
        ".config/omarchy/plugins/vendor-panel",
        FakeEntry::Symlink(plugin.display().to_string()),
    );
    f.add(
        ".config/omarchy/shell.json",
        json_file(json!({"bar": {"layout": {"right": [{"id": "vendor.panel"}]}}})),
    );

    let item = f.resolve("omarchy-plugin:vendor-panel").await.unwrap();

    assert_eq!(item.paths, [f.path(".config/omarchy/plugins/vendor-panel")]);
    assert!(!codes(&item).contains(&"link_target_missing"));
    if world_searchable(&plugin) {
        assert_eq!(
            enable_argv(&item).unwrap(),
            strings(&[
                "omarchy",
                "plugin",
                "enable",
                "vendor.panel",
                "right",
                "--index",
                "0"
            ])
        );
        assert!(codes(&item).contains(&"plugin_id"));
    } else {
        // A private temporary directory is not public; the folder name is used.
        assert!(codes(&item).contains(&"plugin_id_unverified"));
        assert!(enable_argv(&item).is_none());
    }
}

#[test]
fn public_file_reader_refuses_private_files_fifos_and_oversized_files() {
    let (_package, plugin) = public_package();
    let manifest = plugin.join("manifest.json");
    if world_searchable(&plugin) {
        assert!(read_public_file(&manifest, 1024).unwrap().is_some());
    }
    assert!(read_public_file(&manifest, 4).unwrap().is_none());
    let private = plugin.join("private.json");
    fs::write(&private, "{}").unwrap();
    fs::set_permissions(&private, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(read_public_file(&private, 1024).unwrap().is_none());
    // Readable by others but not by the group: not every user may read it.
    fs::set_permissions(&private, fs::Permissions::from_mode(0o604)).unwrap();
    assert!(read_public_file(&private, 1024).unwrap().is_none());
    let hidden = plugin.join("group-denied");
    fs::create_dir(&hidden).unwrap();
    fs::write(hidden.join("manifest.json"), "{}").unwrap();
    fs::set_permissions(
        hidden.join("manifest.json"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o705)).unwrap();
    assert!(
        read_public_file(&hidden.join("manifest.json"), 1024)
            .unwrap()
            .is_none()
    );
    let fifo = plugin.join("fifo.json");
    let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `name` is a valid NUL-terminated path and the mode has no invalid bits.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
    assert!(read_public_file(&fifo, 1024).unwrap().is_none());
    assert!(
        read_public_file(&plugin.join("absent.json"), 1024)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn unusable_shell_json_yields_a_note_instead_of_an_enable_action() {
    let cases: Vec<(&str, FakeEntry)> = vec![
        ("malformed", FakeEntry::File(b"{\"bar\": [".to_vec())),
        ("not an object", FakeEntry::File(b"[1, 2]".to_vec())),
        (
            "oversized",
            FakeEntry::File(vec![b' '; SHELL_JSON_MAX_BYTES as usize + 1]),
        ),
        ("directory", FakeEntry::Directory),
    ];
    for (case, shell) in cases {
        let mut f = fixture();
        f.add(
            ".config/omarchy/plugins/acme.weather/manifest.json",
            json_file(json!({"id": "acme.weather"})),
        );
        f.add(".config/omarchy/shell.json", shell);

        let item = f.resolve("omarchy-plugin:acme.weather").await.unwrap();

        assert!(enable_argv(&item).is_none(), "{case}");
        assert!(codes(&item).contains(&"shell_config_unreadable"), "{case}");
        assert!(
            item.post_actions
                .iter()
                .any(|action| matches!(action, PostAction::OmarchyPluginRescan { .. })),
            "{case}"
        );
        assert!(
            f.config
                .restore
                .staging_dir
                .read_dir()
                .unwrap()
                .next()
                .is_none(),
            "{case}"
        );
    }
}

#[tokio::test]
async fn shell_json_states_map_to_enable_suggestions() {
    let cases = [
        (
            json!({"plugins": [{"id": "acme.weather"}]}),
            Some(strings(&["omarchy", "plugin", "enable", "acme.weather"])),
            None,
        ),
        (
            json!({"bar": {"id": "acme.weather", "layout": {}}}),
            Some(strings(&["omarchy", "plugin", "enable", "acme.weather"])),
            None,
        ),
        (
            json!({"bar": {"layout": {"left": "invalid", "tray": [{"id": "acme.weather"}]}}}),
            Some(strings(&[
                "omarchy",
                "plugin",
                "enable",
                "acme.weather",
                "tray",
                "--index",
                "0",
            ])),
            None,
        ),
        (
            json!({"plugins": [{"id": "other"}], "bar": {"layout": {"right": []}}}),
            None,
            Some("plugin_not_enabled"),
        ),
    ];
    for (shell, expected, note) in cases {
        let mut f = fixture();
        f.add(
            ".config/omarchy/plugins/acme.weather/manifest.json",
            json_file(json!({"id": "acme.weather"})),
        );
        f.add(".config/omarchy/shell.json", json_file(shell.clone()));
        let item = f.resolve("omarchy-plugin:acme.weather").await.unwrap();
        assert_eq!(enable_argv(&item), expected, "{shell}");
        if let Some(note) = note {
            assert!(codes(&item).contains(&note), "{shell}");
        }
    }

    let mut f = fixture();
    f.add(
        ".config/omarchy/plugins/acme.weather/manifest.json",
        json_file(json!({"id": "acme.weather"})),
    );
    let item = f.resolve("omarchy-plugin:acme.weather").await.unwrap();
    assert!(codes(&item).contains(&"shell_config_missing"));
    assert!(enable_argv(&item).is_none());
}

#[tokio::test]
async fn theme_includes_backgrounds_and_offers_an_optional_theme_switch() {
    let mut f = fixture();
    f.add(
        ".config/omarchy/themes/fuji-rail/colors.toml",
        FakeEntry::File(b"accent = \"#fff\"".to_vec()),
    );
    f.add(
        ".config/omarchy/backgrounds/fuji-rail/1.png",
        FakeEntry::File(b"png".to_vec()),
    );
    f.add(
        ".config/omarchy/themes/plain/colors.toml",
        FakeEntry::File(b"x".to_vec()),
    );

    let item = f.resolve("omarchy-theme:fuji-rail").await.unwrap();
    assert_eq!(item.kind, ItemKind::OmarchyTheme);
    assert_eq!(
        item.paths,
        [
            f.path(".config/omarchy/backgrounds/fuji-rail"),
            f.path(".config/omarchy/themes/fuji-rail"),
        ]
    );
    assert_eq!(
        serde_json::to_value(&item.post_actions).unwrap(),
        json!([{
            "type": "omarchy_theme_set",
            "description": "Optionally switch the desktop to the restored theme fuji-rail.",
            "argv": ["omarchy", "theme", "set", "fuji-rail"],
            "theme": "fuji-rail"
        }])
    );

    let plain = f.resolve("omarchy-theme:plain").await.unwrap();
    assert_eq!(plain.paths, [f.path(".config/omarchy/themes/plain")]);
    assert_eq!(
        plain.missing_paths,
        [f.path(".config/omarchy/backgrounds/plain")]
    );
    assert!(f.resolve("omarchy-theme:absent").await.is_err());
}

#[tokio::test]
async fn omarchy_parts_carry_reload_and_restart_suggestions() {
    let mut f = fixture();
    f.add(
        ".config/hypr/hyprland.conf",
        FakeEntry::File(b"source = x".to_vec()),
    );
    f.add(".config/omarchy/shell.json", json_file(json!({})));
    f.add(
        ".config/omarchy/bar/modules/clock.json",
        FakeEntry::File(b"{}".to_vec()),
    );

    let hyprland = f.resolve("omarchy:hyprland").await.unwrap();
    assert_eq!(hyprland.kind, ItemKind::OmarchyConfig);
    assert_eq!(hyprland.paths, [f.path(".config/hypr")]);
    assert_eq!(
        hyprland.post_actions[0].argv().unwrap(),
        strings(&["hyprctl", "reload"])
    );

    let shell = f.resolve("omarchy:shell").await.unwrap();
    assert_eq!(
        shell.paths,
        [
            f.path(".config/omarchy/bar"),
            f.path(".config/omarchy/shell.json"),
        ]
    );
    assert_eq!(
        shell.missing_paths,
        [
            f.path(".config/omarchy/shell.toml"),
            f.path(".config/omarchy/bar.json"),
        ]
    );
    assert!(shell.post_actions[0].argv().is_none());
    let hint = serde_json::to_value(&shell.post_actions[0]).unwrap();
    assert_eq!(hint["type"], "hint");
    assert!(hint.get("argv").is_none());
    assert!(f.resolve("omarchy:hooks").await.is_err());
}

#[tokio::test]
async fn discovery_lists_cached_plugins_themes_catalog_and_custom_items() {
    let mut f = fixture();
    f.add(
        ".config/omarchy/plugins/acme.weather/manifest.json",
        FakeEntry::File(b"{}".to_vec()),
    );
    let linked = format!("/{}", f.path("workspace/plugins/la.clock"));
    f.add(
        ".config/omarchy/plugins/la.clock",
        FakeEntry::Symlink(linked),
    );
    f.add(
        ".config/omarchy/plugins/vendor-panel",
        FakeEntry::Symlink("/opt/vendor/panel".into()),
    );
    f.add(".config/omarchy/plugins/bad name", FakeEntry::Directory);
    f.add(
        ".config/omarchy/plugins/README",
        FakeEntry::File(b"x".to_vec()),
    );
    f.add(
        ".config/omarchy/themes/fuji-rail/colors.toml",
        FakeEntry::File(b"x".to_vec()),
    );
    f.add(
        ".config/omarchy/backgrounds/fuji-rail/1.png",
        FakeEntry::File(b"x".to_vec()),
    );
    f.add(".config/hypr/hyprland.conf", FakeEntry::File(b"x".to_vec()));
    f.add(".gitconfig", FakeEntry::File(b"[user]".to_vec()));
    f.add("Documents/Projects/a.txt", FakeEntry::File(b"x".to_vec()));
    let index = Index::open(f.root.join("items-index.sqlite3")).unwrap();
    index.refresh(&f.archive).await.unwrap();
    let custom = parse_custom_items(
        "[[item]]\nname = \"projects\"\npaths = [\"Documents/Projects\", \"Missing\"]\n\
         [[item]]\nname = \"empty\"\npaths = [\"Nothing\"]\n",
        &f.prefix,
    )
    .unwrap();
    let context = f.context().with_custom_items(custom).unwrap();

    let items = discover_cached(&index, "/test", "test-archive", &context).unwrap();

    let find = |id: &str| items.iter().find(|item| item.id == id);
    let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(
        &ids[..3],
        [
            "omarchy-plugin:acme.weather",
            "omarchy-plugin:la.clock",
            "omarchy-plugin:vendor-panel",
        ]
    );
    assert!(
        !ids.iter()
            .any(|id| id.contains("README") || id.contains("bad"))
    );
    assert_eq!(
        find("omarchy-plugin:la.clock").unwrap().notes[0].code,
        "link_target"
    );
    assert_eq!(
        find("omarchy-plugin:vendor-panel").unwrap().notes[0].code,
        "link_target_outside_home"
    );
    let theme = find("omarchy-theme:fuji-rail").unwrap();
    assert_eq!(theme.present_paths, 2);
    assert!(find("omarchy:hyprland").is_some());
    assert!(find("omarchy:shell").is_none());
    let git = find("app:git").unwrap();
    assert_eq!((git.present_paths, git.paths.len()), (1, 2));
    assert!(find("app:firefox").is_none());
    assert_eq!(find("custom:projects").unwrap().present_paths, 1);
    assert_eq!(find("custom:empty").unwrap().present_paths, 0);
    let summary = serde_json::to_value(git).unwrap();
    assert_eq!(summary["kind"], "app");
    for key in [
        "id",
        "label",
        "description",
        "paths",
        "present_paths",
        "notes",
        "requires_closed",
    ] {
        assert!(summary.get(key).is_some(), "{key}");
    }

    assert!(discover_cached(&index, "/other", "test-archive", &context).is_err());
    assert!(discover_cached(&index, "/test", "absent", &context).is_err());
    assert_eq!(extractions(&f.archive), 0);
}

#[tokio::test]
async fn item_ids_are_validated_strictly_before_any_archive_access() {
    let f = fixture();
    let long_name = format!("omarchy-plugin:{}", "a".repeat(129));
    let long_path = format!("path:{}", "a/".repeat(2100));
    for id in [
        "",
        "plugin",
        "unknown:x",
        "omarchy-plugin:",
        "omarchy-plugin:../x",
        "omarchy-plugin:a/b",
        "omarchy-plugin:.hidden",
        "omarchy-plugin:-rf",
        "omarchy-plugin:a..b",
        "omarchy-plugin:a\nb",
        "omarchy-theme:a b",
        "omarchy-theme:a/../b",
        "path:/home/alice",
        "path:home/../etc",
        "path:",
        "path:home//alice",
        "path:home/alice/",
        "path:home/\u{7}",
        "app:",
        "app:nope",
        "app:../ssh",
        "omarchy:nope",
        "custom:missing",
        "custom:../x",
        long_name.as_str(),
        long_path.as_str(),
    ] {
        assert!(f.resolve(id).await.is_err(), "{id:?}");
    }
    assert_eq!(extractions(&f.archive), 0);
    for name in ["la.clock", "a", "x_y-z.1"] {
        validate_item_name("test", name).unwrap();
    }
    for name in ["", ".a", "-a", "a..b", "a b", "a/b", "ä"] {
        assert!(validate_item_name("test", name).is_err(), "{name:?}");
    }
}

#[tokio::test]
async fn generic_path_items_resolve_literally() {
    let mut f = fixture();
    f.add("Documents/report.txt", FakeEntry::File(b"x".to_vec()));
    f.add("Documents/link", FakeEntry::Symlink("report.txt".into()));
    f.add("Documents/a*", FakeEntry::File(b"x".to_vec()));

    let file = f
        .resolve(&format!("path:{}", f.path("Documents/report.txt")))
        .await
        .unwrap();
    assert_eq!(file.kind, ItemKind::Path);
    assert_eq!(file.label, "report.txt");
    assert_eq!(file.description, "File");
    assert_eq!(file.paths, [f.path("Documents/report.txt")]);

    let folder = f
        .resolve(&format!("path:{}", f.path("Documents")))
        .await
        .unwrap();
    assert_eq!(folder.description, "Folder");

    let link = f
        .resolve(&format!("path:{}", f.path("Documents/link")))
        .await
        .unwrap();
    assert_eq!(codes(&link), ["symlink"]);

    let literal = f
        .resolve(&format!("path:{}", f.path("Documents/a*")))
        .await
        .unwrap();
    assert_eq!(literal.paths, [f.path("Documents/a*")]);

    assert!(
        f.resolve(&format!("path:{}", f.path("Documents/absent")))
            .await
            .is_err()
    );
    let protected = path_of(&f.config.backup.state_dir.join("last-success.json"));
    assert!(f.resolve(&format!("path:{protected}")).await.is_err());
}

#[tokio::test]
async fn catalog_items_skip_protected_paths_and_report_running_applications() {
    let mut f = fixture();
    f.add(".gitconfig", FakeEntry::File(b"[user]".to_vec()));
    f.add(".config/git/ignore", FakeEntry::File(b"*.o".to_vec()));
    f.add(".ssh/config", FakeEntry::File(b"Host x".to_vec()));
    f.add(
        ".mozilla/firefox/profiles.ini",
        FakeEntry::File(b"[General]".to_vec()),
    );
    f.config
        .restore
        .denied_paths
        .push(f.home.join(".gitconfig"));
    f.config.repository.ssh_key = f.home.join(".ssh/boxup_ed25519");

    let git = f.resolve("app:git").await.unwrap();
    assert_eq!(git.paths, [f.path(".config/git")]);
    let note = git
        .notes
        .iter()
        .find(|note| note.code == "protected_path")
        .unwrap();
    assert_eq!(note.path.as_deref(), Some(f.path(".gitconfig").as_str()));
    assert!(f.resolve("app:ssh").await.is_err());

    let proc_root = f.root.join("proc");
    fs::create_dir_all(proc_root.join("4242")).unwrap();
    fs::write(proc_root.join("4242/comm"), "firefox\n").unwrap();
    let context = f.context().with_proc_root(&proc_root);
    let firefox = f.resolve_with("app:firefox", &context).await.unwrap();
    assert_eq!(firefox.kind, ItemKind::App);
    assert_eq!(firefox.requires_closed, ["firefox", "firefox-bin"]);
    assert_eq!(firefox.running_apps, ["firefox"]);
    let codes = codes(&firefox);
    assert!(codes.contains(&"application_running"));
    assert!(codes.contains(&"close_application"));

    let resolved = serde_json::to_value(&firefox).unwrap();
    for key in [
        "id",
        "kind",
        "label",
        "description",
        "snapshot",
        "snapshot_id",
        "paths",
        "missing_paths",
        "notes",
        "post_actions",
        "requires_closed",
        "running_apps",
    ] {
        assert!(resolved.get(key).is_some(), "{key}");
    }
    assert_eq!(resolved["notes"][0]["level"], "warning");
}

#[tokio::test]
async fn custom_items_resolve_present_paths_and_report_missing_ones() {
    let mut f = fixture();
    f.add("Documents/Projects/a.txt", FakeEntry::File(b"x".to_vec()));
    let custom = parse_custom_items(
        "[[item]]\nname = \"projects\"\nlabel = \"Projects\"\n\
         paths = [\"Documents/Projects\", \"Missing\"]\nrequires_closed = [\"myapp\"]\n",
        &f.prefix,
    )
    .unwrap();
    let context = f.context().with_custom_items(custom).unwrap();

    let item = f.resolve_with("custom:projects", &context).await.unwrap();

    assert_eq!(item.kind, ItemKind::Custom);
    assert_eq!(item.label, "Projects");
    assert_eq!(item.paths, [f.path("Documents/Projects")]);
    assert_eq!(item.missing_paths, [f.path("Missing")]);
    assert_eq!(item.requires_closed, ["myapp"]);
    assert!(item.post_actions.is_empty());
}

#[test]
fn custom_item_files_are_parsed_strictly() {
    let prefix = "home/alice";
    let items = parse_custom_items(
        "version = 1\n\
         [[item]]\nname = \"projects\"\nlabel = \" Projects \"\ndescription = \"Work\"\n\
         paths = [\"Documents/Projects\", \".config/my app\", \"Documents/Projects\"]\n\
         requires_closed = [\"myapp\"]\n\
         [[item]]\nname = \"notes\"\npaths = [\"Notes\"]\n",
        prefix,
    )
    .unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].id, "custom:projects");
    assert_eq!(items[0].label, "Projects");
    assert_eq!(items[0].description, "Work");
    assert_eq!(
        items[0].paths,
        ["home/alice/Documents/Projects", "home/alice/.config/my app"]
    );
    assert_eq!(items[0].requires_closed, ["myapp"]);
    assert_eq!(items[1].label, "notes");
    assert_eq!(items[1].description, "Custom item");
    assert!(items.iter().all(|item| item.post_actions.is_empty()));

    let item = |body: &str| format!("[[item]]\nname = \"x\"\n{body}\n");
    let too_many = format!(
        "paths = [{}]",
        (0..17)
            .map(|n| format!("\"p{n}\""))
            .collect::<Vec<_>>()
            .join(", ")
    );
    for text in [
        item("paths = [\"/etc/shadow\"]"),
        item("paths = [\"~/x\"]"),
        item("paths = [\"Documents/*.pdf\"]"),
        item("paths = [\"Documents/file?\"]"),
        item("paths = [\"a/../b\"]"),
        item("paths = [\"a//b\"]"),
        item("paths = [\"\"]"),
        item("paths = []"),
        item(&too_many),
        item("paths = [\"a\"]\ncommand = \"rm -rf ~\""),
        item("paths = [\"a\"]\npost_actions = []"),
        item("paths = [\"a\"]\nrequires_closed = [\"rm -rf\"]"),
        item("paths = [\"a\"]\nlabel = \"bad\\u0007\""),
        "version = 2\n".to_owned(),
        "[[item]]\nname = \"../x\"\npaths = [\"a\"]\n".to_owned(),
        format!("{}{}", item("paths = [\"a\"]"), item("paths = [\"b\"]")),
        format!("# {}\n", "x".repeat(MAX_CUSTOM_ITEMS_BYTES)),
        "not toml".to_owned(),
    ] {
        assert!(parse_custom_items(&text, prefix).is_err(), "{text:?}");
    }
    assert!(parse_custom_items("", "/home/alice").is_err());
    assert!(parse_custom_items("", prefix).unwrap().is_empty());
}

#[test]
fn custom_items_must_stay_inside_the_home_prefix() {
    let items =
        parse_custom_items("[[item]]\nname = \"x\"\npaths = [\"a\"]\n", "home/bob").unwrap();
    assert!(
        ItemContext::new("home/alice")
            .unwrap()
            .with_custom_items(items)
            .is_err()
    );
    assert!(ItemContext::new("/home/alice").is_err());
    assert!(ItemContext::new("home/../alice").is_err());
}

#[test]
fn custom_item_file_is_loaded_without_following_links() {
    let f = fixture();
    let home = HomeBinding::from_directory(&f.home).unwrap();
    assert!(load_custom_items(&home).unwrap().is_empty());

    let directory = f.home.join(".config/boxup");
    fs::create_dir_all(&directory).unwrap();
    assert!(load_custom_items(&home).unwrap().is_empty());
    let file = directory.join("items.toml");
    fs::write(
        &file,
        "[[item]]\nname = \"docs\"\npaths = [\"Documents\"]\n",
    )
    .unwrap();
    let items = load_custom_items(&home).unwrap();
    assert_eq!(items[0].paths, [f.path("Documents")]);

    fs::remove_file(&file).unwrap();
    let elsewhere = f.root.join("elsewhere.toml");
    fs::write(&elsewhere, "[[item]]\nname = \"x\"\npaths = [\"a\"]\n").unwrap();
    symlink(&elsewhere, &file).unwrap();
    assert!(load_custom_items(&home).is_err());

    fs::remove_file(&file).unwrap();
    let name = std::ffi::CString::new(file.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `name` is a valid NUL-terminated path and the mode has no invalid bits.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    assert!(load_custom_items(&home).is_err());

    fs::remove_file(&file).unwrap();
    fs::remove_dir(&directory).unwrap();
    symlink(f.root.join("elsewhere"), &directory).unwrap();
    assert!(load_custom_items(&home).is_err());
}

#[test]
fn running_apps_scan_a_proc_tree_by_truncated_process_name_and_owner() {
    let temp = tempfile::tempdir().unwrap();
    let proc_root = temp.path();
    for (pid, comm) in [
        ("1", "firefox\n"),
        ("22", "zen-bin\n"),
        ("333", "a-very-long-pr\n"),
        ("4444", "a-very-long-pro\n"),
        ("self", "firefox\n"),
    ] {
        fs::create_dir(proc_root.join(pid)).unwrap();
        fs::write(proc_root.join(pid).join("comm"), comm).unwrap();
    }
    fs::create_dir(proc_root.join("55")).unwrap();
    fs::write(proc_root.join("cmdline"), "x").unwrap();

    assert_eq!(
        running_apps(
            proc_root,
            &[
                "firefox",
                "zen-bin",
                "code",
                "a-very-long-process-name",
                "bad name"
            ],
        ),
        ["a-very-long-process-name", "firefox", "zen-bin"]
    );
    let uid = fs::metadata(proc_root.join("1")).unwrap().uid();
    assert_eq!(
        running_apps_owned_by(proc_root, &["firefox"], Some(uid)),
        ["firefox"]
    );
    assert!(running_apps_owned_by(proc_root, &["firefox"], Some(uid.wrapping_add(1))).is_empty());
    assert!(running_apps(&proc_root.join("absent"), &["firefox"]).is_empty());
    assert!(running_apps(proc_root, &[]).is_empty());
}

#[test]
fn link_targets_are_resolved_lexically_and_confined() {
    let link = "home/a/.config/omarchy/plugins/x";
    let home = "home/a";
    assert_eq!(
        classify_link(link, "/home/a/ws/x", home),
        LinkTarget::Home("home/a/ws/x".into())
    );
    assert_eq!(
        classify_link(link, "../../../ws/./x", home),
        LinkTarget::Home("home/a/ws/x".into())
    );
    assert_eq!(
        classify_link(link, "y", home),
        LinkTarget::Home("home/a/.config/omarchy/plugins/y".into())
    );
    assert_eq!(
        classify_link(link, "/opt/pkg/x", home),
        LinkTarget::Outside("opt/pkg/x".into())
    );
    assert_eq!(
        classify_link(link, "../../../../b/x", home),
        LinkTarget::Outside("home/b/x".into())
    );
    for target in [
        "",
        "/",
        ".",
        "..",
        "/home/a",
        "/home/a/.config",
        "x/..",
        "../../../../../../../../x",
        "bad\ntarget",
    ] {
        assert_eq!(
            classify_link(link, target, home),
            LinkTarget::Invalid,
            "{target:?}"
        );
    }
}
