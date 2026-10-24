use std::os::unix::fs::symlink;

use super::fake_backend::{FakeBackend, test_profile};
use super::*;

const SECRET_MARKERS: [&str; 3] = ["correct horse", "fake routine", "fake maintenance"];

fn tools_available() -> bool {
    [AGE, "/usr/bin/age-keygen", TAR, SHA256SUM]
        .iter()
        .all(|tool| Path::new(tool).is_file())
}

/// Throwaway Age identity generated for this test only.
fn identity(directory: &Path, name: &str) -> (PathBuf, String) {
    let path = directory.join(name);
    let status = Command::new("/usr/bin/age-keygen")
        .env_clear()
        .arg("-o")
        .arg(&path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    let output = Command::new("/usr/bin/age-keygen")
        .env_clear()
        .arg("-y")
        .arg(&path)
        .output()
        .unwrap();
    assert!(output.status.success());
    let recipient = String::from_utf8(output.stdout).unwrap().trim().to_owned();
    assert!(recipient.starts_with("age1"));
    (path, recipient)
}

fn private_file(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn private_dir(path: &Path) -> PathBuf {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    path.to_path_buf()
}

fn me() -> u32 {
    Uid::effective().as_raw()
}

struct Setup {
    _temp: tempfile::TempDir,
    root: PathBuf,
    config: Config,
    first: PathBuf,
    second: PathBuf,
    recipients: PathBuf,
    out_dir: PathBuf,
}

fn setup() -> Setup {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let config = test_profile(&root, true);
    let inventory = private_dir(&config.backup.state_dir.join("inventory"));
    fs::write(
        inventory.join("test-20261023T000000000000000Z-7.json"),
        "{\"archive\":\"old\"}",
    )
    .unwrap();
    fs::write(
        inventory.join("test-20261024T000000000000000Z-12.json"),
        "{\"archive\":\"newest\"}",
    )
    .unwrap();
    let keys = private_dir(&root.join("keys"));
    let (first, first_recipient) = identity(&keys, "first.txt");
    let (second, second_recipient) = identity(&keys, "second.txt");
    let recipients = root.join("recipients.txt");
    private_file(
        &recipients,
        &format!("# local and offline recovery keys\n{first_recipient}\n\n{second_recipient}\n"),
    );
    let out_dir = private_dir(&root.join("out"));
    Setup {
        _temp: temp,
        root,
        config,
        first,
        second,
        recipients,
        out_dir,
    }
}

fn request(setup: &Setup, out: &Path) -> BundleRequest {
    BundleRequest {
        recipients_files: vec![setup.recipients.clone()],
        out: out.to_path_buf(),
        owner: me(),
    }
}

fn verify_request(setup: &Setup, bundle: &Path, identity: &Path) -> VerifyRequest {
    VerifyRequest {
        bundle: bundle.to_path_buf(),
        identity: identity.to_path_buf(),
        work_base: setup.root.join("verify-cache/boxup"),
        marker_state_dir: Some(setup.config.backup.state_dir.clone()),
    }
}

fn leftovers(directory: &Path) -> Vec<String> {
    match fs::read_dir(directory) {
        Ok(entries) => entries
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn age_recipient(fill: char) -> String {
    format!("age1{}", fill.to_string().repeat(58))
}

fn ssh_recipient() -> String {
    format!("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI{}", "B".repeat(43))
}

#[test]
fn recipients_accept_only_public_keys_and_never_echo_content() {
    let parsed = parse_recipients(
        "test",
        &format!(
            "# comment\n\n{}\n{} user@laptop\n",
            age_recipient('q'),
            ssh_recipient()
        ),
    )
    .unwrap();
    assert_eq!(parsed, [age_recipient('q'), ssh_recipient()]);

    let secret = "AGE-SECRET-KEY-1QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ";
    for text in [
        format!("{}\n{secret}\n", age_recipient('q')),
        format!("{}\n{}\n", age_recipient('q'), secret.to_lowercase()),
        "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaA==\n-----END OPENSSH PRIVATE KEY-----\n"
            .into(),
        "AGE-PLUGIN-YUBIKEY-1QQQQQQ\n".into(),
    ] {
        let error = format!("{:#}", parse_recipients("test", &text).unwrap_err());
        assert!(error.contains("private key"), "{error}");
        assert!(
            !error.contains("QQQQ") && !error.contains("b3Bl"),
            "{error}"
        );
    }
    for line in [
        "age1short",
        "age1QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ",
        "ssh-dss AAAAB3NzaC1kc3MAAACBAP",
        "ssh-ed25519 AAAAB3NzaC1yc2EAAAADAQABAAABAQ",
        "ssh-ed25519",
        "not a recipient",
    ] {
        let error = format!("{:#}", parse_recipients("test", line).unwrap_err());
        assert!(error.contains("line 1"), "{error}");
        assert!(!error.contains(line), "{error}");
    }
}

#[test]
fn recipient_files_need_two_distinct_recipients_and_safe_files() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let single = root.join("single");
    private_file(&single, &format!("{}\n", age_recipient('q')));
    let duplicate = root.join("duplicate");
    private_file(&duplicate, &format!("{}\n", age_recipient('q')));
    let two = root.join("two");
    private_file(
        &two,
        &format!("{}\n{}\n", age_recipient('p'), ssh_recipient()),
    );

    assert!(load_recipients(std::slice::from_ref(&single), me()).is_err());
    assert!(load_recipients(&[single.clone(), duplicate.clone()], me()).is_err());
    let recipients = load_recipients(std::slice::from_ref(&two), me()).unwrap();
    assert_eq!(recipients.len(), 2);
    assert_eq!(recipients.summary(), "1 age, 1 ssh-ed25519");
    assert_eq!(
        load_recipients(&[single.clone(), two.clone()], me())
            .unwrap()
            .len(),
        3
    );

    let link = root.join("link");
    symlink(&two, &link).unwrap();
    assert!(load_recipients(&[link], me()).is_err());
    let writable = root.join("writable");
    private_file(
        &writable,
        &format!("{}\n{}\n", age_recipient('p'), ssh_recipient()),
    );
    fs::set_permissions(&writable, fs::Permissions::from_mode(0o666)).unwrap();
    assert!(load_recipients(&[writable], me()).is_err());
    assert!(load_recipients(&[root.join("missing")], me()).is_err());
    assert!(load_recipients(&[], me()).is_err());
}

#[tokio::test]
async fn bundle_round_trip_records_marker_and_verifies_with_each_recipient() {
    if !tools_available() {
        eprintln!("skipping: age, age-keygen, tar or sha256sum is unavailable");
        return;
    }
    let setup = setup();
    let backend = FakeBackend::new("test-archive");
    let out = setup.out_dir.join("test.boxup-recovery.age");

    let summary = create_bundle(&backend, &setup.config, &request(&setup, &out))
        .await
        .unwrap();

    assert_eq!(summary.path, out);
    assert_eq!(summary.recipients, 2);
    assert_eq!(summary.items, ItemRole::ALL);
    assert_eq!(
        backend.exported.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    let metadata = fs::symlink_metadata(&out).unwrap();
    assert!(metadata.is_file());
    assert_eq!(metadata.mode() & 0o777, 0o600);
    let bundle = fs::read(&out).unwrap();
    assert!(bundle.starts_with(b"age-encryption.org/v1\n"));
    for secret in SECRET_MARKERS {
        assert!(!String::from_utf8_lossy(&bundle).contains(secret));
    }

    let state = &setup.config.backup.state_dir;
    let marker_text = fs::read_to_string(marker_path(state)).unwrap();
    let marker_json: serde_json::Value = serde_json::from_str(&marker_text).unwrap();
    let keys: Vec<&str> = marker_json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys.len(), 4);
    for key in ["created_at", "sha256", "recipients", "path"] {
        assert!(keys.contains(&key), "{key}");
    }
    assert_eq!(marker_json["recipients"], 2);
    assert_eq!(marker_json["path"], out.display().to_string());
    assert_eq!(marker_json["sha256"], summary.sha256);
    assert!(DateTime::parse_from_rfc3339(marker_json["created_at"].as_str().unwrap()).is_ok());
    assert_eq!(
        fs::symlink_metadata(marker_path(state)).unwrap().mode() & 0o777,
        0o644
    );
    assert!(leftovers(&state.join(WORK_DIR)).is_empty());

    for identity in [&setup.first, &setup.second] {
        let report = verify_bundle(&verify_request(&setup, &out, identity)).unwrap();
        assert!(report.ok, "{:?}", report.problems);
        assert_eq!(report.marker, MarkerComparison::Matches);
        assert_eq!(report.sha256, summary.sha256);
        assert_eq!(report.host_id.as_deref(), Some("test"));
        let roles: Vec<ItemRole> = report.items.iter().map(|item| item.role).collect();
        assert_eq!(roles, ItemRole::ALL);
        assert!(
            report
                .items
                .iter()
                .all(|item| item.present && item.hash_matches)
        );
        let serialized = serde_json::to_string(&report).unwrap();
        for secret in SECRET_MARKERS {
            assert!(!serialized.contains(secret));
        }
        assert!(leftovers(&setup.root.join("verify-cache/boxup")).is_empty());
    }

    // The newest inventory is bundled; check through a decrypted copy.
    let work = private_dir(&setup.root.join("inspect"));
    let (bundle_file, _) = open_regular(&out, MAX_BUNDLE_BYTES).unwrap();
    decrypt_archive(bundle_file, &setup.first, &work.join("bundle.tar")).unwrap();
    let mut inventory = Vec::new();
    read_bundle_archive(
        File::open(work.join("bundle.tar")).unwrap(),
        MAX_ARCHIVE_BYTES,
        |name, data| {
            if name == "inventory.json" {
                data.read_to_end(&mut inventory)?;
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(inventory, b"{\"archive\":\"newest\"}");
    wipe_tree(&work).unwrap();
    assert!(!work.exists());
}

#[tokio::test]
async fn bundle_output_is_never_overwritten_or_followed() {
    if !tools_available() {
        eprintln!("skipping: age, age-keygen, tar or sha256sum is unavailable");
        return;
    }
    let setup = setup();
    let backend = FakeBackend::new("test-archive");
    let out = setup.out_dir.join("bundle.age");
    let first = create_bundle(&backend, &setup.config, &request(&setup, &out))
        .await
        .unwrap();
    let before = fs::read(&out).unwrap();

    assert!(
        create_bundle(&backend, &setup.config, &request(&setup, &out))
            .await
            .is_err()
    );
    assert_eq!(fs::read(&out).unwrap(), before);
    assert_eq!(
        read_marker(&setup.config.backup.state_dir)
            .unwrap()
            .unwrap()
            .sha256,
        first.sha256
    );

    let target = setup.root.join("elsewhere");
    let link = setup.out_dir.join("link.age");
    symlink(&target, &link).unwrap();
    assert!(
        create_bundle(&backend, &setup.config, &request(&setup, &link))
            .await
            .is_err()
    );
    assert!(!target.exists());

    let linked_dir = setup.root.join("linked-dir");
    symlink(&setup.out_dir, &linked_dir).unwrap();
    assert!(
        create_bundle(
            &backend,
            &setup.config,
            &request(&setup, &linked_dir.join("new.age"))
        )
        .await
        .is_err()
    );

    let shared = setup.root.join("shared");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
    for out in [
        shared.join("bundle.age"),
        setup.config.backup.state_dir.join("bundle.age"),
        setup.config.restore.staging_dir.join("bundle.age"),
        setup.root.join("missing/bundle.age"),
        PathBuf::from("relative.age"),
    ] {
        assert!(
            create_bundle(&backend, &setup.config, &request(&setup, &out))
                .await
                .is_err(),
            "{}",
            out.display()
        );
        assert!(!out.exists(), "{}", out.display());
    }

    let mut single = request(&setup, &setup.out_dir.join("single.age"));
    let only = setup.root.join("only.txt");
    private_file(&only, &format!("{}\n", age_recipient('q')));
    single.recipients_files = vec![only];
    assert!(
        create_bundle(&backend, &setup.config, &single)
            .await
            .is_err()
    );
    assert!(!setup.out_dir.join("single.age").exists());
    assert!(leftovers(&setup.config.backup.state_dir.join(WORK_DIR)).is_empty());

    // A bundle inside a backup source is allowed but reported.
    let source = private_dir(&setup.root.join("data"));
    let summary = create_bundle(
        &backend,
        &setup.config,
        &request(&setup, &source.join("inside.age")),
    )
    .await
    .unwrap();
    assert_eq!(summary.warnings.len(), 1);
}

#[tokio::test]
async fn tampered_or_foreign_bundles_fail_verification() {
    if !tools_available() {
        eprintln!("skipping: age, age-keygen, tar or sha256sum is unavailable");
        return;
    }
    let setup = setup();
    let backend = FakeBackend::new("test-archive");
    let out = setup.out_dir.join("bundle.age");
    create_bundle(&backend, &setup.config, &request(&setup, &out))
        .await
        .unwrap();

    let mut bytes = fs::read(&out).unwrap();
    let middle = bytes.len() / 2 + 40;
    bytes[middle] ^= 0x01;
    let tampered = setup.out_dir.join("tampered.age");
    private_file(&tampered, "");
    fs::write(&tampered, &bytes).unwrap();
    assert!(verify_bundle(&verify_request(&setup, &tampered, &setup.first)).is_err());
    assert!(leftovers(&setup.root.join("verify-cache/boxup")).is_empty());

    let keys = setup.root.join("keys");
    let (stranger, _) = identity(&keys, "stranger.txt");
    assert!(verify_bundle(&verify_request(&setup, &out, &stranger)).is_err());

    // An intact bundle that differs from the local record is reported.
    let state = &setup.config.backup.state_dir;
    let mut marker = read_marker(state).unwrap().unwrap();
    marker.sha256 = "0".repeat(64);
    write_marker(state, &marker).unwrap();
    let report = verify_bundle(&verify_request(&setup, &out, &setup.first)).unwrap();
    assert_eq!(report.marker, MarkerComparison::Differs);
    assert!(!report.ok);

    let mut without_marker = verify_request(&setup, &out, &setup.first);
    without_marker.marker_state_dir = None;
    let report = verify_bundle(&without_marker).unwrap();
    assert_eq!(report.marker, MarkerComparison::Unavailable);
    assert!(report.ok, "{:?}", report.problems);
}

/// A ustar header written by hand, for archives `tar` would never produce.
fn header(name: &str, typeflag: u8, size: u64, link: &str) -> [u8; 512] {
    let mut header = [0_u8; 512];
    header[..name.len()].copy_from_slice(name.as_bytes());
    header[100..108].copy_from_slice(b"0000600\0");
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    header[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    header[136..148].copy_from_slice(b"00000000000\0");
    header[156] = typeflag;
    header[157..157 + link.len()].copy_from_slice(link.as_bytes());
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    header[148..156].copy_from_slice(b"        ");
    let sum: u64 = header.iter().map(|byte| u64::from(*byte)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    header
}

fn archive(members: &[([u8; 512], &[u8])]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (header, data) in members {
        bytes.extend_from_slice(header);
        bytes.extend_from_slice(data);
        bytes.resize(bytes.len().div_ceil(512) * 512, 0);
    }
    bytes.resize(bytes.len() + 1024, 0);
    bytes
}

fn read_names(bytes: &[u8]) -> Result<Vec<String>> {
    read_bundle_archive(bytes, 1024 * 1024, |_, data| {
        io::copy(data, &mut io::sink())?;
        Ok(())
    })
}

#[test]
fn archive_reader_extracts_only_expected_regular_members() {
    let valid = archive(&[
        (header("MANIFEST.json", b'0', 2, ""), b"{}"),
        (header("passphrase", 0, 3, ""), b"abc"),
    ]);
    assert_eq!(read_names(&valid).unwrap(), ["MANIFEST.json", "passphrase"]);

    let mut checksum = header("passphrase", b'0', 1, "");
    checksum[0] = b'P';
    let mut truncated = archive(&[(header("passphrase", b'0', 600, ""), &[1; 600])]);
    truncated.truncate(700);
    let mut trailing = valid.clone();
    trailing.push(1);
    let rejected: Vec<(&str, Vec<u8>)> = vec![
        (
            "traversal",
            archive(&[(header("../passphrase", b'0', 1, ""), b"x")]),
        ),
        (
            "absolute",
            archive(&[(header("/passphrase", b'0', 1, ""), b"x")]),
        ),
        (
            "nested",
            archive(&[(header("dir/passphrase", b'0', 1, ""), b"x")]),
        ),
        ("dot", archive(&[(header("..", b'0', 1, ""), b"x")])),
        (
            "unexpected",
            archive(&[(header("evil.sh", b'0', 1, ""), b"x")]),
        ),
        (
            "hard link",
            archive(&[(header("passphrase", b'1', 0, "known_hosts"), b"")]),
        ),
        (
            "symlink",
            archive(&[(header("passphrase", b'2', 0, "/etc/shadow"), b"")]),
        ),
        (
            "character device",
            archive(&[(header("passphrase", b'3', 0, ""), b"")]),
        ),
        (
            "block device",
            archive(&[(header("passphrase", b'4', 0, ""), b"")]),
        ),
        (
            "directory",
            archive(&[(header("passphrase", b'5', 0, ""), b"")]),
        ),
        ("fifo", archive(&[(header("passphrase", b'6', 0, ""), b"")])),
        ("pax", archive(&[(header("passphrase", b'x', 1, ""), b"x")])),
        (
            "gnu long name",
            archive(&[(header("passphrase", b'L', 1, ""), b"x")]),
        ),
        (
            "duplicate",
            archive(&[
                (header("passphrase", b'0', 1, ""), b"x"),
                (header("passphrase", b'0', 1, ""), b"y"),
            ]),
        ),
        ("checksum", archive(&[(checksum, b"x")])),
        ("truncated", truncated),
        ("trailing", trailing),
        ("no end marker", header("passphrase", b'0', 0, "").to_vec()),
    ];
    for (case, bytes) in rejected {
        assert!(read_names(&bytes).is_err(), "{case}");
    }
    let mut calls = 0;
    let unexpected = archive(&[(header("../passphrase", b'0', 1, ""), b"x")]);
    let _ = read_bundle_archive(unexpected.as_slice(), 1024, |_, _| {
        calls += 1;
        Ok(())
    });
    assert_eq!(calls, 0);
    let large = archive(&[(header("passphrase", b'0', 600, ""), &[1; 600])]);
    assert!(
        read_bundle_archive(large.as_slice(), 512, |_, data| {
            io::copy(data, &mut io::sink())?;
            Ok(())
        })
        .is_err()
    );
}

#[test]
fn archive_reader_accepts_gnu_tar_output() {
    if !Path::new(TAR).is_file() {
        eprintln!("skipping: tar is unavailable");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let content = private_dir(&root.join("content"));
    private_file(&content.join(MANIFEST_FILE), "{}");
    private_file(&content.join("known_hosts"), "host key\n");
    let output = Command::new(TAR)
        .env_clear()
        .args(["--create", "--format=ustar", "--numeric-owner", "--owner=0"])
        .args(["--group=0", "--no-recursion", "--file=-", "--directory"])
        .arg(&content)
        .args(["--", MANIFEST_FILE, "known_hosts"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let mut known_hosts = Vec::new();
    let names = read_bundle_archive(output.stdout.as_slice(), 1024 * 1024, |name, data| {
        if name == "known_hosts" {
            data.read_to_end(&mut known_hosts)?;
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(names, [MANIFEST_FILE, "known_hosts"]);
    assert_eq!(known_hosts, b"host key\n");
}

#[test]
fn status_reads_the_marker_without_following_links() {
    let temp = tempfile::tempdir().unwrap();
    let state = fs::canonicalize(temp.path()).unwrap();
    assert!(read_marker(&state).unwrap().is_none());
    assert!(!bundle_status(&state).unwrap().recorded);

    let bundle = state.join("bundle.age");
    let marker = BundleMarker {
        created_at: utc_now() - chrono::Duration::hours(2),
        sha256: "ab".repeat(32),
        recipients: 2,
        path: bundle.clone(),
    };
    write_marker(&state, &marker).unwrap();
    let status = bundle_status(&state).unwrap();
    assert!(status.recorded);
    assert_eq!(status.marker.as_ref(), Some(&marker));
    assert!(status.age_seconds.unwrap() >= 7200);
    assert_eq!(status.path_exists, Some(false));
    fs::write(&bundle, "x").unwrap();
    assert_eq!(bundle_status(&state).unwrap().path_exists, Some(true));
    let json = serde_json::to_value(bundle_status(&state).unwrap()).unwrap();
    assert_eq!(json["recipients"], 2);
    assert_eq!(json["recorded"], true);

    let other = tempfile::tempdir().unwrap();
    let linked = fs::canonicalize(other.path()).unwrap();
    symlink(marker_path(&state), marker_path(&linked)).unwrap();
    assert!(read_marker(&linked).is_err());
    fs::write(marker_path(&state), "{\"not\": \"a marker\"}").unwrap();
    assert!(read_marker(&state).is_err());
}
