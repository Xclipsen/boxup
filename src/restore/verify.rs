use std::collections::HashSet;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};

use super::RestorePlan;
use crate::config::Config;
use crate::domain::FileType;

pub(super) fn verify_extracted_manifest(
    root: &Path,
    plan: &RestorePlan,
    config: &Config,
) -> Result<()> {
    let mut pending = vec![root.to_path_buf()];
    let mut files = 0_u64;
    let mut bytes = 0_u64;
    let mut observed = HashSet::new();
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let entry_path = entry.path();
            let metadata = fs::symlink_metadata(&entry_path)?;
            let kind = metadata.file_type();
            ensure!(
                kind.is_file() || kind.is_dir() || kind.is_symlink(),
                "extracted tree contains a special file: {}",
                entry_path.display()
            );
            files = files
                .checked_add(1)
                .context("restore file count overflow")?;
            if kind.is_file() {
                bytes = bytes
                    .checked_add(metadata.len())
                    .context("restore byte count overflow")?;
            }
            ensure!(
                files <= config.restore.max_files && bytes <= config.restore.max_bytes,
                "extracted tree exceeds restore limits"
            );
            let relative = entry_path.strip_prefix(root)?;
            let relative = relative
                .to_str()
                .context("extracted path is not UTF-8")?
                .to_owned();
            let actual_kind = if kind.is_file() {
                FileType::File
            } else if kind.is_dir() {
                FileType::Directory
            } else {
                FileType::Symlink
            };
            let link_target = if kind.is_symlink() {
                Some(
                    fs::read_link(&entry_path)?
                        .to_str()
                        .context("extracted symlink target is not UTF-8")?
                        .to_owned(),
                )
            } else {
                None
            };
            let (key, expected) = plan.manifest.get_key_value(&relative).with_context(|| {
                format!("extracted tree contains an unexpected path: {relative}")
            })?;
            ensure!(
                observed.insert(key.as_str()),
                "extracted tree contains a duplicate path"
            );
            ensure!(
                actual_kind == expected.kind,
                "extracted type differs for {relative}"
            );
            if actual_kind == FileType::File {
                ensure!(
                    metadata.len() == expected.size,
                    "extracted size differs for {relative}"
                );
            }
            if actual_kind == FileType::Symlink {
                ensure!(
                    link_target.as_deref() == expected.link_target.as_deref(),
                    "extracted symlink target differs for {relative}"
                );
            }
            if kind.is_dir() {
                pending.push(entry_path);
            }
        }
    }
    ensure!(
        observed.len() == plan.manifest.len(),
        "extracted manifest entry count differs from validated plan"
    );
    ensure!(
        files == plan.files,
        "extracted file count differs from validated plan"
    );
    ensure!(
        bytes == plan.bytes,
        "extracted byte count differs from validated plan"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::restore::add_synthetic_ancestors;
    use crate::restore::test_support::{archive_item, config};

    #[test]
    fn rejects_special_extracted_types() {
        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join("fifo");
        let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `path` is a valid NUL-terminated path and mode has no invalid bits.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let config = config(temp.path());
        let plan = RestorePlan {
            snapshot: "test".into(),
            snapshot_id: "a".repeat(64),
            paths: vec!["fifo".into()],
            files: 1,
            bytes: 0,
            manifest: BTreeMap::new(),
        };
        assert!(verify_extracted_manifest(temp.path(), &plan, &config).is_err());
    }

    #[test]
    fn extracted_manifest_must_match_plan_exactly() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("etc")).unwrap();
        fs::write(temp.path().join("etc/hosts"), "data").unwrap();
        let config = config(temp.path());
        let mut manifest = BTreeMap::new();
        manifest.insert("etc".into(), archive_item("etc", FileType::Directory, 0));
        manifest.insert(
            "etc/hosts".into(),
            archive_item("etc/hosts", FileType::File, 4),
        );
        let plan = RestorePlan {
            snapshot: "test".into(),
            snapshot_id: "a".repeat(64),
            paths: vec!["etc/hosts".into()],
            files: 2,
            bytes: 4,
            manifest,
        };
        verify_extracted_manifest(temp.path(), &plan, &config).unwrap();
        fs::write(temp.path().join("extra"), "unexpected").unwrap();
        assert!(verify_extracted_manifest(temp.path(), &plan, &config).is_err());
    }

    #[test]
    fn extracted_manifest_includes_deterministic_synthetic_ancestors() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("var/lib")).unwrap();
        fs::write(temp.path().join("var/lib/inventory.json"), "data").unwrap();
        let config = config(temp.path());
        let mut manifest = BTreeMap::new();
        manifest.insert(
            "var/lib".into(),
            archive_item("var/lib", FileType::Directory, 0),
        );
        manifest.insert(
            "var/lib/inventory.json".into(),
            archive_item("var/lib/inventory.json", FileType::File, 4),
        );
        let mut files = 2;
        add_synthetic_ancestors(
            &["var/lib/inventory.json".into()],
            &mut manifest,
            &mut files,
            config.restore.max_files,
        )
        .unwrap();
        let plan = RestorePlan {
            snapshot: "test".into(),
            snapshot_id: "a".repeat(64),
            paths: vec!["var/lib/inventory.json".into()],
            files,
            bytes: 4,
            manifest,
        };

        assert_eq!(plan.files, 3);
        assert_eq!(plan.manifest["var"].kind, FileType::Directory);
        verify_extracted_manifest(temp.path(), &plan, &config).unwrap();
    }
}
