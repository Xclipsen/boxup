//! Read-only comparison of the configured backup sources, exclusions and
//! `one_file_system` setting with the live mount table. Nothing is changed and
//! the repository is never contacted.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::doctor::Severity;
use crate::system::{IgnoreReason, MountEntry, MountTable, ignore_reason};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceAudit {
    pub host: String,
    pub one_file_system: bool,
    pub severity: Severity,
    pub sources: Vec<SourceFinding>,
    pub mounts: Vec<MountFinding>,
    pub summary: AuditSummary,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SourceStatus {
    Present,
    Absent,
    /// The source path is a symlink; Borg archives the link, not its target.
    Symlink,
    /// The source could not be inspected, usually for lack of permission.
    Unreadable,
}

impl SourceStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Absent => "absent",
            Self::Symlink => "symlink",
            Self::Unreadable => "unreadable",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceFinding {
    pub path: String,
    pub status: SourceStatus,
    /// `directory`, `file` or `other` for present sources.
    pub kind: Option<String>,
    /// Link text of a symlink source; never followed.
    pub link_target: Option<String>,
    /// Mount point of the filesystem that contains the source path.
    pub mount: Option<String>,
    pub fstype: Option<String>,
    pub subvolume: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum MountCategory {
    /// The mount point is itself a configured source.
    Source,
    /// Reached from a source above it without crossing a skipped boundary.
    Covered,
    /// Only configured sources inside the mount are backed up.
    Partial,
    /// A literal exclude pattern names the mount or one of its parents.
    Excluded,
    /// Below a source, but `one_file_system` stops at this filesystem boundary.
    Skipped,
    /// Persistent local mount that no source reaches.
    Uncovered,
    /// Pseudo, runtime, network, removable, FUSE, container, image or Boxup mount.
    Ignored,
}

impl MountCategory {
    fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Covered => "covered",
            Self::Partial => "partial",
            Self::Excluded => "excluded",
            Self::Skipped => "skipped",
            Self::Uncovered => "uncovered",
            Self::Ignored => "ignored",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MountFinding {
    pub target: String,
    pub source: String,
    pub fstype: String,
    pub subvolume: Option<String>,
    pub bind: bool,
    pub category: MountCategory,
    /// Why the mount would normally not be backed up, if applicable.
    pub reason: Option<IgnoreReason>,
    /// Configured sources that define the category.
    pub related_sources: Vec<String>,
    pub excluded_by: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuditSummary {
    pub sources: usize,
    pub present: usize,
    pub absent: usize,
    pub symlinks: usize,
    pub unreadable: usize,
    pub skipped_mounts: usize,
    pub uncovered_mounts: usize,
    pub excluded_mounts: usize,
    pub ignored_mounts: usize,
}

/// Audits against the mount table of the current process. A missing table is
/// reported as a note instead of failing so the source checks remain useful.
pub fn audit_current(config: &Config) -> SourceAudit {
    match MountTable::read_current() {
        Ok(table) => audit_sources(config, &table),
        Err(error) => {
            let mut audit = audit_sources(config, &MountTable::default());
            audit.notes.insert(
                0,
                format!("mount table unavailable; mounts were not audited: {error:#}"),
            );
            audit.severity = audit.severity.max(Severity::Warn);
            audit
        }
    }
}

pub fn audit_sources(config: &Config, table: &MountTable) -> SourceAudit {
    audit_sources_in(Path::new("/"), config, table)
}

/// `fs_root` prefixes the paths whose metadata is inspected; mount and source
/// paths keep their logical values. Tests point it at a fixture directory.
fn audit_sources_in(fs_root: &Path, config: &Config, table: &MountTable) -> SourceAudit {
    let visible = table.visible();
    let sources = &config.backup.sources;
    let one_file_system = config.backup.one_file_system;
    let internal = internal_paths(config);
    let source_findings: Vec<_> = sources
        .iter()
        .map(|source| {
            let physical = fs_root.join(source.strip_prefix("/").unwrap_or(source));
            inspect_source(source, &physical, containing(&visible, source))
        })
        .collect();
    // Absent or symlinked sources back up no data inside a mount.
    let present: Vec<&PathBuf> = sources
        .iter()
        .zip(&source_findings)
        .filter(|(_, finding)| finding.status == SourceStatus::Present)
        .map(|(source, _)| source)
        .collect();

    let mut mounts = Vec::new();
    for entry in &visible {
        let target = entry.target.as_path();
        let exact: Vec<&PathBuf> = sources.iter().filter(|source| *source == target).collect();
        let above: Vec<&PathBuf> = sources
            .iter()
            .filter(|source| target.starts_with(source) && source.as_path() != target)
            .collect();
        let covering: Vec<&PathBuf> = above
            .iter()
            .copied()
            .filter(|source| !one_file_system || reaches(&visible, source, target))
            .collect();
        let inside: Vec<&PathBuf> = present
            .iter()
            .copied()
            .filter(|source| {
                source.starts_with(target)
                    && source.as_path() != target
                    && containing(&visible, source).map(|mount| mount.target.as_path())
                        == Some(target)
            })
            .collect();
        let reason = ignore_reason(entry).or_else(|| {
            internal
                .iter()
                .any(|path| target.starts_with(path))
                .then_some(IgnoreReason::Internal)
        });
        let excluded_by = literal_exclude(&config.backup.excludes, target);
        let (category, related) = if !exact.is_empty() {
            (MountCategory::Source, exact)
        } else if !covering.is_empty() {
            if excluded_by.is_some() {
                (MountCategory::Excluded, covering)
            } else {
                (MountCategory::Covered, covering)
            }
        } else if !inside.is_empty() {
            (MountCategory::Partial, inside)
        } else if reason.is_some() {
            (MountCategory::Ignored, Vec::new())
        } else if excluded_by.is_some() {
            (MountCategory::Excluded, above)
        } else if !above.is_empty() {
            (MountCategory::Skipped, above)
        } else {
            (MountCategory::Uncovered, Vec::new())
        };
        mounts.push(MountFinding {
            target: lossy(target),
            source: entry.source.clone(),
            fstype: entry.fstype.clone(),
            subvolume: entry.subvolume(),
            bind: entry.is_bind(),
            category,
            reason,
            related_sources: related.into_iter().map(|path| lossy(path)).collect(),
            excluded_by: if matches!(category, MountCategory::Excluded) {
                excluded_by
            } else {
                None
            },
        });
    }

    let mut summary = AuditSummary {
        sources: source_findings.len(),
        ..Default::default()
    };
    for finding in &source_findings {
        match finding.status {
            SourceStatus::Present => summary.present += 1,
            SourceStatus::Absent => summary.absent += 1,
            SourceStatus::Symlink => summary.symlinks += 1,
            SourceStatus::Unreadable => summary.unreadable += 1,
        }
    }
    for finding in &mounts {
        match finding.category {
            MountCategory::Skipped => summary.skipped_mounts += 1,
            MountCategory::Uncovered => summary.uncovered_mounts += 1,
            MountCategory::Excluded => summary.excluded_mounts += 1,
            MountCategory::Ignored => summary.ignored_mounts += 1,
            _ => {}
        }
    }
    let severity = if summary.absent > 0 {
        Severity::Error
    } else if summary.symlinks
        + summary.unreadable
        + summary.skipped_mounts
        + summary.uncovered_mounts
        > 0
    {
        Severity::Warn
    } else {
        Severity::Ok
    };

    let mut notes = Vec::new();
    if table.skipped_lines > 0 {
        notes.push(format!(
            "{} mount table lines could not be parsed",
            table.skipped_lines
        ));
    }
    if one_file_system {
        notes.push(
            "Btrfs subvolumes nested inside a source without their own mount are also skipped by one_file_system and are not listed here"
                .into(),
        );
    }
    notes.push(
        "Only exclude patterns that name a literal path are evaluated; wildcard patterns are not"
            .into(),
    );
    SourceAudit {
        host: config.host.id.clone(),
        one_file_system,
        severity,
        sources: source_findings,
        mounts,
        summary,
        notes,
    }
}

fn containing<'a>(visible: &[&'a MountEntry], path: &Path) -> Option<&'a MountEntry> {
    visible
        .iter()
        .copied()
        .filter(|entry| path.starts_with(&entry.target))
        .max_by_key(|entry| entry.target.components().count())
}

/// True when Borg with `--one-file-system` reaches `target` from `source`: every
/// mount between them belongs to the same device as the source.
fn reaches(visible: &[&MountEntry], source: &Path, target: &Path) -> bool {
    let Some(base) = containing(visible, source).map(MountEntry::identity) else {
        return false;
    };
    visible
        .iter()
        .filter(|entry| {
            entry.target.starts_with(source)
                && entry.target != source
                && target.starts_with(&entry.target)
        })
        .all(|entry| entry.identity() == base)
}

fn inspect_source(source: &Path, physical: &Path, mount: Option<&MountEntry>) -> SourceFinding {
    let mut finding = SourceFinding {
        path: lossy(source),
        status: SourceStatus::Present,
        kind: None,
        link_target: None,
        mount: mount.map(|entry| lossy(&entry.target)),
        fstype: mount.map(|entry| entry.fstype.clone()),
        subvolume: mount.and_then(MountEntry::subvolume),
        error: None,
    };
    match fs::symlink_metadata(physical) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            finding.status = SourceStatus::Symlink;
            finding.link_target = fs::read_link(physical).ok().map(|target| lossy(&target));
        }
        Ok(metadata) => {
            finding.kind = Some(
                if metadata.is_dir() {
                    "directory"
                } else if metadata.is_file() {
                    "file"
                } else {
                    "other"
                }
                .into(),
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            finding.status = SourceStatus::Absent;
        }
        Err(error) => {
            finding.status = SourceStatus::Unreadable;
            finding.error = Some(error.to_string());
        }
    }
    finding
}

/// Boxup's own work areas. Paths that contain a configured source are never
/// treated as internal.
fn internal_paths(config: &Config) -> Vec<PathBuf> {
    let mut paths = vec![
        config.backup.state_dir.clone(),
        config.backup.cache_dir.clone(),
        config.restore.staging_dir.clone(),
        PathBuf::from("/var/lib/boxup-recovery"),
        PathBuf::from("/var/lib/boxup-restore"),
        PathBuf::from("/var/lib/boxup-index"),
    ];
    if let Some(parent) = config.index.path.parent() {
        paths.push(parent.to_path_buf());
    }
    if let Some(staging) = &config.docker.staging_dir {
        paths.push(staging.clone());
    }
    paths.retain(|path| {
        path != Path::new("/")
            && !config
                .backup
                .sources
                .iter()
                .any(|source| source.starts_with(path))
    });
    paths
}

/// Returns the first exclude pattern that names `target` or one of its parents
/// literally. Borg removes leading slashes; `pp:`, `fm:` and `sh:` without
/// wildcards match children as well, `pf:` matches only the exact path.
fn literal_exclude(excludes: &[String], target: &Path) -> Option<String> {
    let target = target.to_str()?.trim_start_matches('/');
    excludes
        .iter()
        .find(|pattern| {
            let (style, body) = match pattern.as_bytes() {
                [first, second, b':', ..]
                    if first.is_ascii_alphanumeric() && second.is_ascii_alphanumeric() =>
                {
                    (&pattern[..2], &pattern[3..])
                }
                _ => ("fm", pattern.as_str()),
            };
            let body = body.trim_start_matches('/').trim_end_matches('/');
            if body.is_empty() || body.contains(['*', '?', '[', ']']) {
                return false;
            }
            match style {
                "pf" => target == body,
                "pp" | "fm" | "sh" => {
                    target == body
                        || target
                            .strip_prefix(body)
                            .is_some_and(|rest| rest.starts_with('/'))
                }
                _ => false,
            }
        })
        .cloned()
}

fn lossy(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Replaces control characters so untrusted mount or path names cannot
/// inject terminal escape sequences.
pub fn printable(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() {
                '?'
            } else {
                character
            }
        })
        .collect()
}

fn filesystem_label(fstype: Option<&str>, subvolume: Option<&str>) -> String {
    match (fstype, subvolume) {
        (Some(fstype), Some(subvolume)) => format!("{fstype} {subvolume}"),
        (Some(fstype), None) => fstype.to_owned(),
        _ => "-".into(),
    }
}

pub fn render_text(audit: &SourceAudit) -> String {
    let mut output = String::new();
    output.push_str(&format!(
        "Source audit for {} (one_file_system: {})\n\nSources\n",
        printable(&audit.host),
        if audit.one_file_system { "on" } else { "off" }
    ));
    let width = audit
        .sources
        .iter()
        .map(|source| source.path.chars().count())
        .max()
        .unwrap_or(0);
    for source in &audit.sources {
        let detail = match source.status {
            SourceStatus::Present => format!(
                "{}{}",
                filesystem_label(source.fstype.as_deref(), source.subvolume.as_deref()),
                source
                    .mount
                    .as_deref()
                    .map(|mount| format!(" on {}", printable(mount)))
                    .unwrap_or_default()
            ),
            SourceStatus::Absent => {
                "missing; the next backup fails until it exists or is removed from backup.sources"
                    .into()
            }
            SourceStatus::Symlink => format!(
                "-> {}; only the link itself is archived",
                printable(source.link_target.as_deref().unwrap_or("?"))
            ),
            SourceStatus::Unreadable => format!(
                "could not be inspected ({})",
                printable(source.error.as_deref().unwrap_or("unknown error"))
            ),
        };
        output.push_str(&format!(
            "  {:<10} {:<width$}  {}\n",
            source.status.as_str(),
            printable(&source.path),
            detail
        ));
    }

    let relevant: Vec<_> = audit
        .mounts
        .iter()
        .filter(|mount| mount.category != MountCategory::Ignored)
        .collect();
    output.push_str("\nMounts\n");
    if relevant.is_empty() {
        output.push_str("  (no persistent local mounts)\n");
    }
    let width = relevant
        .iter()
        .map(|mount| mount.target.chars().count())
        .max()
        .unwrap_or(0);
    let filesystem_width = relevant
        .iter()
        .map(|mount| {
            filesystem_label(Some(&mount.fstype), mount.subvolume.as_deref())
                .chars()
                .count()
        })
        .max()
        .unwrap_or(0);
    for mount in relevant {
        let sources = mount
            .related_sources
            .iter()
            .map(|source| printable(source))
            .collect::<Vec<_>>()
            .join(", ");
        let detail = match mount.category {
            MountCategory::Source => "configured source".to_owned(),
            MountCategory::Covered => format!("backed up through {sources}"),
            MountCategory::Partial => format!("only {sources} inside it is backed up"),
            MountCategory::Excluded => format!(
                "excluded by {}",
                printable(mount.excluded_by.as_deref().unwrap_or("?"))
            ),
            MountCategory::Skipped => {
                format!("below {sources}, but one_file_system skips it; not backed up")
            }
            MountCategory::Uncovered => "not below any source; not backed up".to_owned(),
            MountCategory::Ignored => String::new(),
        };
        output.push_str(&format!(
            "  {:<10} {:<width$}  {:<filesystem_width$}  {}{}\n",
            mount.category.as_str(),
            printable(&mount.target),
            printable(&filesystem_label(
                Some(&mount.fstype),
                mount.subvolume.as_deref()
            )),
            detail,
            if mount.bind { " (bind mount)" } else { "" }
        ));
    }
    let mut ignored = BTreeMap::new();
    for mount in &audit.mounts {
        if mount.category == MountCategory::Ignored {
            if let Some(reason) = mount.reason {
                *ignored.entry(reason).or_insert(0usize) += 1;
            }
        }
    }
    if !ignored.is_empty() {
        output.push_str(&format!(
            "\nIgnored {} mounts ({}); use --json for details\n",
            audit.summary.ignored_mounts,
            ignored
                .iter()
                .map(|(reason, count)| format!("{} {count}", reason.as_str()))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    for note in &audit.notes {
        output.push_str(&format!("Note: {}\n", printable(note)));
    }
    let summary = &audit.summary;
    output.push_str(&format!(
        "\nResult: {} ({} absent, {} symlinked, {} unreadable sources; {} skipped, {} uncovered mounts)\n",
        audit.severity.as_str(),
        summary.absent,
        summary.symlinks,
        summary.unreadable,
        summary.skipped_mounts,
        summary.uncovered_mounts
    ));
    if summary.skipped_mounts + summary.uncovered_mounts > 0 {
        output.push_str(
            "Hint: add important mounts to backup.sources, or acknowledge a deliberate gap with a literal exclude such as \"pp:var/log\".\n",
        );
    }
    output
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn config_with_sources(sources: Vec<PathBuf>) -> Config {
        let mut config: Config = toml::from_str(include_str!("../examples/desktop.toml")).unwrap();
        config.backup.sources = sources;
        config.backup.excludes.clear();
        config
    }

    fn mountinfo(lines: &[(&str, &str, &str, &str, &str)]) -> MountTable {
        let mut text = String::new();
        for (position, (device, fs_root, target, fstype, super_options)) in lines.iter().enumerate()
        {
            text.push_str(&format!(
                "{} 1 {device} {fs_root} {} rw,relatime - {fstype} /dev/test {super_options}\n",
                position + 10,
                target.replace(' ', "\\040")
            ));
        }
        MountTable::parse(text.as_bytes())
    }

    fn finding<'a>(audit: &'a SourceAudit, target: &str) -> &'a MountFinding {
        audit
            .mounts
            .iter()
            .find(|mount| mount.target == target)
            .unwrap_or_else(|| panic!("no mount finding for {target}"))
    }

    #[test]
    fn classifies_sources_and_nested_skipped_and_uncovered_mounts() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for directory in ["srv/data", "home/alice"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        std::os::unix::fs::symlink("/elsewhere", root.join("srv/link")).unwrap();
        let table = mountinfo(&[
            ("0:35", "/@", "/", "btrfs", "rw,subvolid=256,subvol=/@"),
            ("0:24", "/", "/proc", "proc", "rw"),
            (
                "0:35",
                "/@data",
                "/srv/data",
                "btrfs",
                "rw,subvolid=300,subvol=/@data",
            ),
            ("8:1", "/", "/srv/data/vault", "ext4", "rw"),
            (
                "0:35",
                "/@data/same",
                "/srv/data/same",
                "btrfs",
                "rw,subvolid=300,subvol=/@data",
            ),
            (
                "0:35",
                "/@log",
                "/var/log",
                "btrfs",
                "rw,subvolid=258,subvol=/@log",
            ),
            (
                "0:35",
                "/@pkg",
                "/var/cache/pacman/pkg",
                "btrfs",
                "rw,subvolid=259,subvol=/@pkg",
            ),
            (
                "0:35",
                "/@home",
                "/home",
                "btrfs",
                "rw,subvolid=257,subvol=/@home",
            ),
            ("0:50", "/", "/home/alice/My Share", "nfs4", "rw"),
            (
                "0:35",
                "/@index",
                "/var/lib/boxup-index",
                "btrfs",
                "rw,subvolid=260,subvol=/@index",
            ),
        ]);
        let mut config = config_with_sources(vec![
            "/srv/data".into(),
            "/home/alice".into(),
            "/srv/missing".into(),
            "/srv/link".into(),
        ]);
        config.backup.excludes = vec!["pp:var/cache/pacman/pkg".into()];
        let audit = audit_sources_in(root, &config, &table);

        let statuses: Vec<_> = audit.sources.iter().map(|source| source.status).collect();
        assert_eq!(
            statuses,
            [
                SourceStatus::Present,
                SourceStatus::Present,
                SourceStatus::Absent,
                SourceStatus::Symlink
            ]
        );
        assert_eq!(audit.sources[0].mount.as_deref(), Some("/srv/data"));
        assert_eq!(audit.sources[0].kind.as_deref(), Some("directory"));
        assert_eq!(audit.sources[0].subvolume.as_deref(), Some("/@data"));
        assert_eq!(audit.sources[1].mount.as_deref(), Some("/home"));
        assert_eq!(audit.sources[3].link_target.as_deref(), Some("/elsewhere"));

        assert_eq!(finding(&audit, "/srv/data").category, MountCategory::Source);
        let vault = finding(&audit, "/srv/data/vault");
        assert_eq!(vault.category, MountCategory::Skipped);
        assert_eq!(vault.related_sources, ["/srv/data"]);
        // A bind mount of the same subvolume keeps the same device.
        let same = finding(&audit, "/srv/data/same");
        assert_eq!(same.category, MountCategory::Covered);
        assert!(same.bind);
        assert_eq!(
            finding(&audit, "/var/log").category,
            MountCategory::Uncovered
        );
        let pkg = finding(&audit, "/var/cache/pacman/pkg");
        assert_eq!(pkg.category, MountCategory::Excluded);
        assert_eq!(pkg.excluded_by.as_deref(), Some("pp:var/cache/pacman/pkg"));
        assert_eq!(finding(&audit, "/home").category, MountCategory::Partial);
        let share = finding(&audit, "/home/alice/My Share");
        assert_eq!(share.category, MountCategory::Ignored);
        assert_eq!(share.reason, Some(IgnoreReason::Network));
        assert_eq!(finding(&audit, "/proc").reason, Some(IgnoreReason::Pseudo));
        let index = finding(&audit, "/var/lib/boxup-index");
        assert_eq!(index.category, MountCategory::Ignored);
        assert_eq!(index.reason, Some(IgnoreReason::Internal));
        // Absent and symlinked sources keep the root filesystem uncovered.
        assert_eq!(finding(&audit, "/").category, MountCategory::Uncovered);

        assert_eq!(audit.severity, Severity::Error);
        assert_eq!(audit.summary.absent, 1);
        assert_eq!(audit.summary.symlinks, 1);
        assert_eq!(audit.summary.skipped_mounts, 1);
        assert_eq!(audit.summary.uncovered_mounts, 2);
        assert_eq!(audit.summary.excluded_mounts, 1);
        assert_eq!(audit.summary.ignored_mounts, 3);

        let text = render_text(&audit);
        assert!(text.contains("one_file_system skips it"));
        assert!(text.contains("missing; the next backup fails"));
        assert!(text.contains("Ignored 3 mounts (pseudo 1, network 1, internal 1)"));
        let json = serde_json::to_value(&audit).unwrap();
        assert_eq!(json["sources"][2]["status"], "absent");
        assert_eq!(json["mounts"][3]["category"], "skipped");
        let parsed: SourceAudit = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, audit);
    }

    #[test]
    fn root_source_skips_separate_subvolumes_unless_listed_or_crossing_is_allowed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("var")).unwrap();
        let table = MountTable::parse(crate::system::tests::DESKTOP_MOUNTINFO.as_bytes());
        let config = config_with_sources(vec!["/".into(), "/home".into()]);
        let audit = audit_sources_in(root, &config, &table);
        let category = |target: &str| finding(&audit, target).category;
        assert_eq!(category("/"), MountCategory::Source);
        assert_eq!(category("/home"), MountCategory::Source);
        assert_eq!(category("/var/log"), MountCategory::Skipped);
        assert_eq!(category("/var/cache/pacman/pkg"), MountCategory::Skipped);
        assert_eq!(category("/boot"), MountCategory::Skipped);
        assert_eq!(category("/proc"), MountCategory::Ignored);
        assert_eq!(category("/run/media/alice/My Disk"), MountCategory::Ignored);
        assert_eq!(audit.severity, Severity::Warn);

        let mut config = config_with_sources(vec!["/var".into()]);
        config.backup.one_file_system = false;
        config.backup.excludes = vec!["/var/log/".into(), "sh:**/pkg".into()];
        let audit = audit_sources_in(root, &config, &table);
        let category = |target: &str| finding(&audit, target).category;
        assert_eq!(category("/var/cache/pacman/pkg"), MountCategory::Covered);
        assert_eq!(category("/var/log"), MountCategory::Excluded);
        assert_eq!(category("/"), MountCategory::Partial);
        assert_eq!(category("/home"), MountCategory::Uncovered);
    }

    #[test]
    fn literal_excludes_follow_borg_prefix_rules() {
        let target = Path::new("/var/cache/pacman/pkg");
        let matches = |pattern: &str| literal_exclude(&[pattern.to_owned()], target).is_some();
        assert!(matches("pp:var/cache"));
        assert!(matches("pp:/var/cache/pacman/pkg/"));
        assert!(matches("/var/cache/pacman"));
        assert!(matches("pf:var/cache/pacman/pkg"));
        assert!(!matches("pf:var/cache"));
        assert!(!matches("pp:var/cache/pac"));
        assert!(!matches("sh:var/cache/*"));
        assert!(!matches("re:^var/cache"));
    }

    #[test]
    fn missing_mount_table_still_reports_sources() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("data")).unwrap();
        let config = config_with_sources(vec!["/data".into()]);
        let audit = audit_sources_in(temp.path(), &config, &MountTable::default());
        assert_eq!(audit.sources[0].status, SourceStatus::Present);
        assert_eq!(audit.sources[0].mount, None);
        assert!(audit.mounts.is_empty());
        assert_eq!(audit.severity, Severity::Ok);
        assert_eq!(printable("a\u{1b}[31mb\n"), "a?[31mb?");
    }
}
