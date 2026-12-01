use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::sync::atomic::Ordering;

use super::*;
use crate::recovery::fake_backend::{FakeBackend, test_profile};

const ARCHIVE: &str = "test-20261024T000000000000000Z-12";

fn set(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn inventory() -> serde_json::Value {
    serde_json::json!({
        "archive": ARCHIVE,
        "sources": ["/home"],
        "system": {
            "packages": {
                "manager": "pacman",
                "explicit": ["base", "hyprland", "yay-bin", "$(rm -rf ~)", "-oops"],
                "foreign": ["yay-bin", "walker-bin", "bad name"],
            },
            "flatpaks": [
                "com.spotify.Client",
                {"application": "org.gimp.GIMP"},
                {"ref": "app/md.obsidian.Obsidian/x86_64/stable"},
                "evil;id",
            ],
        }
    })
}

fn archived() -> ArchivedPackages {
    parse_inventory(
        ARCHIVE,
        InventorySource::Local,
        &serde_json::to_vec(&inventory()).unwrap(),
    )
    .unwrap()
}

fn current() -> CurrentPackages {
    CurrentPackages {
        manager: Some(PackageManager::Pacman),
        explicit: set(&["base", "firefox", "paru-bin"]),
        foreign: set(&["paru-bin"]),
        installed: set(&["base", "firefox", "paru-bin", "glibc"]),
        flatpaks: Some(set(&["com.spotify.Client", "org.example.Extra"])),
        notes: Vec::new(),
    }
}

#[test]
fn inventory_package_lists_are_parsed_and_absence_is_tolerated() {
    let parsed = archived();
    let packages = parsed.packages.as_ref().unwrap();
    assert_eq!(packages.manager, Some(PackageManager::Pacman));
    assert_eq!(packages.explicit.len(), 5);
    assert_eq!(packages.foreign, ["yay-bin", "walker-bin", "bad name"]);
    assert_eq!(
        parsed.flatpaks.as_deref().unwrap(),
        [
            "com.spotify.Client",
            "org.gimp.GIMP",
            "md.obsidian.Obsidian",
            "evil;id"
        ]
    );

    for older in [
        serde_json::json!({"archive": ARCHIVE, "sources": []}),
        serde_json::json!({"system": null}),
        serde_json::json!({"system": {"packages": null, "flatpaks": null}}),
    ] {
        let parsed = parse_inventory(
            ARCHIVE,
            InventorySource::Archive,
            &serde_json::to_vec(&older).unwrap(),
        )
        .unwrap();
        assert!(parsed.packages.is_none());
        assert!(parsed.flatpaks.is_none());
    }
    let unknown = serde_json::json!({"system": {"packages": {"manager": null, "explicit": ["a"]}}});
    let parsed = parse_inventory(
        ARCHIVE,
        InventorySource::Local,
        &serde_json::to_vec(&unknown).unwrap(),
    )
    .unwrap();
    assert_eq!(parsed.packages.unwrap().manager, None);

    for malformed in [
        serde_json::json!([]),
        serde_json::json!({"system": {"packages": {"explicit": "base"}}}),
        serde_json::json!({"system": {"packages": {"explicit": [1]}}}),
        serde_json::json!({"system": {"flatpaks": "org.a.B"}}),
    ] {
        assert!(
            parse_inventory(
                ARCHIVE,
                InventorySource::Local,
                &serde_json::to_vec(&malformed).unwrap()
            )
            .is_err()
        );
    }
    assert!(parse_inventory(ARCHIVE, InventorySource::Local, b"not json").is_err());
}

#[test]
fn package_names_use_a_strict_shell_safe_charset() {
    for name in [
        "base",
        "lib32-glibc",
        "gtk+",
        "qt6-base",
        "python-pyfuse3",
        "r8168@x",
        "a.b_c",
    ] {
        assert!(
            valid_package_name(Some(PackageManager::Pacman), name),
            "{name}"
        );
    }
    for name in [
        "", "-oops", ".hidden", "bad name", "$(id)", "a;b", "a\nb", "a/b", "ä", "a*",
    ] {
        assert!(
            !valid_package_name(Some(PackageManager::Pacman), name),
            "{name}"
        );
        assert!(!valid_package_name(None, name), "{name}");
    }
    for name in ["libc6", "g++", "libc6:i386", "python3.12", "0ad"] {
        assert!(
            valid_package_name(Some(PackageManager::Dpkg), name),
            "{name}"
        );
    }
    for name in ["Upper", "a", "-a", "a_b", "libc6:", "libc6:I386", "a@b"] {
        assert!(
            !valid_package_name(Some(PackageManager::Dpkg), name),
            "{name}"
        );
    }
    for id in [
        "com.spotify.Client",
        "org.gnome.Calculator",
        "io.github._x.App-1",
    ] {
        assert!(valid_flatpak_id(id), "{id}");
    }
    for id in [
        "spotify",
        "org.example",
        "org..a.b",
        "org.0ad.Game",
        "evil;id",
        "a.b.c d",
        "-a.b.c",
    ] {
        assert!(!valid_flatpak_id(id), "{id}");
    }
}

#[test]
fn diff_reports_missing_and_extra_packages_and_skips_unsafe_names() {
    let diff = diff_packages("test", &archived(), &current());
    assert!(diff.packages_recorded);
    assert!(diff.same_manager());
    assert_eq!(diff.native.missing, ["hyprland"]);
    assert_eq!(diff.native.extra, ["firefox"]);
    assert_eq!(diff.foreign.missing, ["walker-bin", "yay-bin"]);
    assert_eq!(diff.foreign.extra, ["paru-bin"]);
    let flatpaks = diff.flatpaks.as_ref().unwrap();
    assert_eq!(flatpaks.missing, ["md.obsidian.Obsidian", "org.gimp.GIMP"]);
    assert_eq!(flatpaks.extra, ["org.example.Extra"]);
    assert_eq!(diff.skipped.len(), 4);
    assert!(diff.skipped.iter().all(|name| !name.contains('\n')));
    assert!(
        diff.notes
            .iter()
            .any(|note| note.contains("4 recorded names"))
    );
    let json = serde_json::to_value(&diff).unwrap();
    assert_eq!(json["native"]["missing"][0], "hyprland");
}

#[test]
fn script_installs_repository_packages_and_lists_aur_packages_as_comments() {
    let diff = diff_packages("test", &archived(), &current());
    let script = render_script(&diff, chrono::DateTime::UNIX_EPOCH).unwrap();
    assert!(script.starts_with("#!/bin/sh\n"));
    assert!(script.contains("Boxup never installs packages"));
    assert!(script.contains("sudo pacman -S --needed \\\n  hyprland\n"));
    assert!(script.contains("flatpak install \\\n  md.obsidian.Obsidian \\\n  org.gimp.GIMP\n"));
    assert!(script.contains("#   walker-bin\n#   yay-bin\n"));
    assert!(script.contains("AUR helper"));
    assert!(script.contains("#   firefox\n"));
    for unsafe_name in ["rm -rf", "-oops", "bad name", "evil;id"] {
        assert!(!script.contains(unsafe_name), "{unsafe_name}");
    }
    let commands: Vec<&str> = script
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    for line in &commands {
        assert!(
            *line == "set -eu"
                || line.starts_with("sudo pacman -S --needed")
                || line.starts_with("flatpak install")
                || line.starts_with("  "),
            "{line}"
        );
        assert!(
            !line.contains("yay-bin") && !line.contains("walker-bin"),
            "{line}"
        );
    }

    // Different package managers: repository names are reference comments only.
    let mut debian = current();
    debian.manager = Some(PackageManager::Dpkg);
    debian.installed.clear();
    let mismatch = diff_packages("test", &archived(), &debian);
    assert!(!mismatch.same_manager());
    assert!(mismatch.notes.iter().any(|note| note.contains("dpkg")));
    let script = render_script(&mismatch, chrono::DateTime::UNIX_EPOCH).unwrap();
    assert!(!script.contains("sudo"));
    assert!(script.contains("#   hyprland\n"));

    // Older archives without package lists.
    let older = ArchivedPackages {
        archive: ARCHIVE.into(),
        source: InventorySource::Archive,
        packages: None,
        flatpaks: None,
    };
    let diff = diff_packages("test", &older, &current());
    assert!(!diff.packages_recorded);
    assert!(diff.is_empty());
    let script = render_script(&diff, chrono::DateTime::UNIX_EPOCH).unwrap();
    assert!(script.contains("no package list"));
    assert!(!script.contains("sudo"));
    assert!(render_text(&diff).contains("no package list"));

    // The renderer re-validates names even if a diff was built elsewhere.
    let mut forged = diff_packages("test", &archived(), &current());
    forged.native.missing.push("x; reboot".into());
    assert!(render_script(&forged, chrono::DateTime::UNIX_EPOCH).is_err());
    let mut forged = diff_packages("test", &archived(), &current());
    forged.archive = "../escape".into();
    assert!(render_script(&forged, chrono::DateTime::UNIX_EPOCH).is_err());
}

fn home() -> (tempfile::TempDir, HomeBinding) {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let path = root.join("home");
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let home = HomeBinding::from_directory(&path).unwrap();
    (temp, home)
}

#[test]
fn script_file_is_private_and_never_replaced_or_followed() {
    let (temp, home) = home();
    let path = write_script(&home, "test", ARCHIVE, "#!/bin/sh\n").unwrap();
    assert_eq!(
        path,
        home.path
            .join(format!("Restored/Boxup/test/packages-{ARCHIVE}.sh"))
    );
    let metadata = fs::symlink_metadata(&path).unwrap();
    assert_eq!(metadata.mode() & 0o777, 0o600);
    assert_eq!(metadata.uid(), home.uid);
    for directory in ["Restored", "Restored/Boxup", "Restored/Boxup/test"] {
        assert_eq!(
            fs::symlink_metadata(home.path.join(directory))
                .unwrap()
                .mode()
                & 0o777,
            0o700
        );
    }
    assert!(write_script(&home, "test", ARCHIVE, "replaced").is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "#!/bin/sh\n");

    let outside = temp.path().join("outside.sh");
    let other = "test-20261025T000000000000000Z-1";
    symlink(
        &outside,
        path.with_file_name(format!("packages-{other}.sh")),
    )
    .unwrap();
    assert!(write_script(&home, "test", other, "x").is_err());
    assert!(!outside.exists());
    assert!(write_script(&home, "test", "../escape", "x").is_err());
    assert!(write_script(&home, "../escape", ARCHIVE, "x").is_err());

    let (temp, linked) = self::home();
    let target = temp.path().join("target");
    fs::create_dir(&target).unwrap();
    symlink(&target, linked.path.join("Restored")).unwrap();
    assert!(write_script(&linked, "test", ARCHIVE, "x").is_err());
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
}

#[tokio::test]
async fn archived_inventory_comes_from_the_local_copy_or_a_live_restore() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let config = test_profile(&root, false);
    let path = inventory_path(&config, ARCHIVE).unwrap();
    assert_eq!(
        path,
        config
            .backup
            .state_dir
            .join(format!("inventory/{ARCHIVE}.json"))
    );
    assert!(inventory_path(&config, "../escape").is_err());

    let mut backend = FakeBackend::new(ARCHIVE);
    backend.add(&path, &serde_json::to_vec(&inventory()).unwrap());

    // No local copy: a live-validated restore into a private sibling of staging.
    assert!(read_local_inventory(&config, ARCHIVE).unwrap().is_none());
    let archived = load_archived(&backend, &config, ARCHIVE).await.unwrap();
    assert_eq!(archived.source, InventorySource::Archive);
    assert_eq!(
        archived.packages.unwrap().manager,
        Some(PackageManager::Pacman)
    );
    assert_eq!(backend.extracted.load(Ordering::SeqCst), 1);
    let leftovers: Vec<_> = fs::read_dir(config.restore.staging_dir.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".boxup-packages-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    assert!(
        load_archived(&backend, &config, "test-missing")
            .await
            .is_err()
    );

    // The local copy is preferred and read without contacting the archive.
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({"archive": ARCHIVE})).unwrap(),
    )
    .unwrap();
    let archived = load_archived(&backend, &config, ARCHIVE).await.unwrap();
    assert_eq!(archived.source, InventorySource::Local);
    assert!(archived.packages.is_none());
    assert_eq!(backend.extracted.load(Ordering::SeqCst), 1);

    // A symlinked local copy is refused rather than followed.
    let outside = root.join("outside.json");
    fs::write(&outside, serde_json::to_vec(&inventory()).unwrap()).unwrap();
    let linked = "test-20261025T000000000000000Z-1";
    symlink(&outside, path.with_file_name(format!("{linked}.json"))).unwrap();
    assert!(read_local_inventory(&config, linked).is_err());
}
