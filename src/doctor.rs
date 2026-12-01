//! Aggregated read-only health checks. The doctor never contacts the
//! repository: it reads the cached index, local state files, timer state and
//! file metadata. Checks it cannot read with the current privileges are
//! reported as skipped instead of failing.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::audit::{SourceAudit, printable};
use crate::config::Config;
use crate::domain::{JobRecord, JobState};
use crate::index::{Index, IndexSummary};
use crate::jobs::LocalLock;
use crate::system::{CommandOutcome, CommandRunner, SystemCommandRunner};

const CHECK_MAX_AGE_DAYS: i64 = 45;
const REHEARSAL_MAX_AGE_DAYS: i64 = 100;
const BUNDLE_MAX_AGE_DAYS: i64 = 180;
const INDEX_FRESH_HOURS: i64 = 24;
const MAX_RESTORE_RECORDS: usize = 1_000;
const MAX_RESTORE_RECORD_BYTES: u64 = 4 * 1024 * 1024;
const MAX_MARKER_BYTES: u64 = 64 * 1024;
const MAX_KNOWN_HOSTS_BYTES: u64 = 1024 * 1024;

/// Ordered so that the most severe finding is the maximum.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// The check needs data this process may not read.
    Skipped,
    Ok,
    Warn,
    Error,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skipped => "skipped",
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Skipped => "SKIP",
            Self::Ok => "OK",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DoctorScope {
    /// The full profile was readable.
    Full,
    /// Only the secret-free browse descriptor was available.
    Browse,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DoctorCheck {
    pub id: String,
    pub title: String,
    pub severity: Severity,
    pub message: String,
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DoctorReport {
    pub host: String,
    pub scope: DoctorScope,
    pub generated_at: DateTime<Utc>,
    pub severity: Severity,
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    pub fn has_errors(&self) -> bool {
        self.checks
            .iter()
            .any(|check| check.severity == Severity::Error)
    }

    fn count(&self, severity: Severity) -> usize {
        self.checks
            .iter()
            .filter(|check| check.severity == severity)
            .count()
    }
}

/// Everything the doctor evaluates. Callers gather privileged facts (timer
/// state, source audit) so the evaluation itself stays deterministic.
pub struct DoctorInput<'a> {
    pub host: &'a str,
    pub repository_location: &'a str,
    pub index_path: &'a Path,
    pub state_dir: &'a Path,
    pub due_hours: u64,
    /// `Some(true)` when a backup timer is enabled, `None` if unknown.
    pub backup_timer: Option<bool>,
    /// Present when the full profile is readable.
    pub profile: Option<ProfileInput<'a>>,
    /// Installed system profile used in hints for checks that need root.
    pub system_profile: Option<&'a Path>,
    pub now: DateTime<Utc>,
}

pub struct ProfileInput<'a> {
    pub config: &'a Config,
    /// Required owner of credential files: root for system profiles.
    pub credential_owner: u32,
    pub audit: &'a SourceAudit,
}

pub fn run_doctor(input: &DoctorInput<'_>) -> DoctorReport {
    let history = load_history(input.index_path);
    let mut checks = vec![
        timer_check(input),
        last_backup_check(input, &history),
        latest_attempt_check(input, &history),
        job_check(
            input,
            &history,
            JobKind {
                id: "repository_check",
                title: "Repository check",
                max_age_days: CHECK_MAX_AGE_DAYS,
                missing: "No repository check has been recorded",
                hint: format!(
                    "Run 'boxup check' or enable boxup-check@{}.timer",
                    input.host
                ),
            },
            |history| (&history.check_latest, &history.check_success),
        ),
        job_check(
            input,
            &history,
            JobKind {
                id: "restore_rehearsal",
                title: "Restore rehearsal",
                max_age_days: REHEARSAL_MAX_AGE_DAYS,
                missing: "No restore rehearsal has been recorded",
                hint: format!(
                    "Run 'boxup rehearse' or enable boxup-rehearse@{}.timer",
                    input.host
                ),
            },
            |history| (&history.rehearsal_latest, &history.rehearsal_success),
        ),
        index_check(input, &history),
        restore_records_check(input),
        recovery_bundle_check(input),
    ];
    match &input.profile {
        Some(profile) => {
            checks.push(sources_check(profile.audit));
            checks.extend(credential_checks(profile));
        }
        None => {
            let hint = full_checks_hint(input);
            checks.push(DoctorCheck {
                id: "sources".into(),
                title: "Backup sources".into(),
                severity: Severity::Skipped,
                message: "Requires the root-only profile".into(),
                hint: hint.clone(),
            });
            checks.push(DoctorCheck {
                id: "credentials".into(),
                title: "Credentials".into(),
                severity: Severity::Skipped,
                message: "Requires the root-only profile and credentials".into(),
                hint,
            });
        }
    }
    let severity = checks
        .iter()
        .map(|check| check.severity)
        .max()
        .unwrap_or(Severity::Ok)
        .max(Severity::Ok);
    DoctorReport {
        host: input.host.to_owned(),
        scope: if input.profile.is_some() {
            DoctorScope::Full
        } else {
            DoctorScope::Browse
        },
        generated_at: input.now,
        severity,
        checks,
    }
}

/// Bounded `systemctl is-enabled` for the fixed backup timers of `host`.
/// Returns `None` when systemd could not be asked.
pub async fn backup_timer_enabled(host: &str) -> Option<bool> {
    let runner = SystemCommandRunner {
        timeout: Duration::from_secs(10),
    };
    let mut answered = false;
    for unit in [
        format!("boxup-backup-desktop@{host}.timer"),
        format!("boxup-backup-server@{host}.timer"),
    ] {
        match runner
            .run(
                Path::new("/usr/bin/systemctl"),
                &["is-enabled", "--quiet", unit.as_str()],
            )
            .await
        {
            CommandOutcome::Exited { code: Some(0), .. } => return Some(true),
            CommandOutcome::Exited { code: Some(_), .. } => answered = true,
            _ => {}
        }
    }
    answered.then_some(false)
}

fn check(
    id: &str,
    title: &str,
    severity: Severity,
    message: impl Into<String>,
    hint: Option<String>,
) -> DoctorCheck {
    DoctorCheck {
        id: id.into(),
        title: title.into(),
        severity,
        message: message.into(),
        hint,
    }
}

fn full_checks_hint(input: &DoctorInput<'_>) -> Option<String> {
    input.system_profile.map(|path| {
        format!(
            "Run 'boxup --config {} doctor' for all checks",
            path.display()
        )
    })
}

struct History {
    summary: IndexSummary,
    check_latest: Option<JobRecord>,
    check_success: Option<JobRecord>,
    rehearsal_latest: Option<JobRecord>,
    rehearsal_success: Option<JobRecord>,
}

/// `Ok(None)` means the index does not exist yet.
fn load_history(path: &Path) -> std::result::Result<Option<History>, String> {
    if !Index::exists(path) {
        return Ok(None);
    }
    let load = || -> Result<History> {
        let index = Index::open_read_only(path)?;
        Ok(History {
            summary: index.summary()?,
            check_latest: index.latest_job("check")?,
            check_success: index.last_success_job("check")?,
            rehearsal_latest: index.latest_job("rehearsal")?,
            rehearsal_success: index.last_success_job("rehearsal")?,
        })
    };
    load().map(Some).map_err(|error| {
        let message = format!("{error:#}");
        if message.contains("locked") || message.contains("busy") {
            "the index is busy; retry shortly".into()
        } else if message.to_ascii_lowercase().contains("permission denied") {
            "the index is not readable by this user".into()
        } else {
            "the index could not be read".into()
        }
    })
}

fn timer_check(input: &DoctorInput<'_>) -> DoctorCheck {
    let (severity, message) = match input.backup_timer {
        Some(true) => (Severity::Ok, "Automatic backups are enabled"),
        Some(false) => (Severity::Warn, "Automatic backups are disabled"),
        None => (
            Severity::Warn,
            "The backup timer state could not be determined",
        ),
    };
    check(
        "backup_timer",
        "Backup timer",
        severity,
        message,
        (severity != Severity::Ok).then(|| {
            "Run 'boxup automation enable' after a successful backup and restore test".into()
        }),
    )
}

fn last_backup_check(
    input: &DoctorInput<'_>,
    history: &std::result::Result<Option<History>, String>,
) -> DoctorCheck {
    let (threshold, source) = match &input.profile {
        Some(profile) => (
            profile.config.retention.require_backup_within_hours,
            "retention.require_backup_within_hours",
        ),
        None => (
            input.due_hours.saturating_mul(2).max(48),
            "twice the schedule interval",
        ),
    };
    let hint = Some(format!(
        "Run 'boxup backup' and inspect 'boxup status'; journalctl -u 'boxup-backup-*@{}' shows scheduled runs",
        input.host
    ));
    let title = "Last successful backup";
    let job = match history {
        Err(reason) => {
            return check(
                "last_backup",
                title,
                Severity::Warn,
                format!("Backup history is unavailable: {reason}"),
                None,
            );
        }
        Ok(None) => None,
        Ok(Some(history)) => history.summary.last_backup.as_ref(),
    };
    let Some(finished) = job.and_then(|job| job.finished_at) else {
        return check(
            "last_backup",
            title,
            Severity::Error,
            "No successful backup has been recorded",
            hint,
        );
    };
    let age = input.now - finished;
    if age < -chrono::Duration::minutes(5) {
        return check(
            "last_backup",
            title,
            Severity::Warn,
            "The last successful backup has a timestamp in the future",
            Some("Check the system clock".into()),
        );
    }
    let archive = job
        .and_then(|job| job.archive_name.as_deref())
        .map(|name| format!(" ({name})"))
        .unwrap_or_default();
    if age > chrono::Duration::hours(i64::try_from(threshold).unwrap_or(i64::MAX / 7200)) {
        check(
            "last_backup",
            title,
            Severity::Error,
            format!(
                "Last successful backup {} ago{archive}, older than {threshold} h ({source})",
                age_text(age)
            ),
            hint,
        )
    } else {
        check(
            "last_backup",
            title,
            Severity::Ok,
            format!("Last successful backup {} ago{archive}", age_text(age)),
            None,
        )
    }
}

fn latest_attempt_check(
    input: &DoctorInput<'_>,
    history: &std::result::Result<Option<History>, String>,
) -> DoctorCheck {
    let title = "Latest backup attempt";
    let latest = match history {
        Ok(Some(history)) => history.summary.latest_backup.as_ref(),
        Ok(None) => None,
        Err(reason) => {
            return check(
                "latest_backup_attempt",
                title,
                Severity::Skipped,
                format!("Backup history is unavailable: {reason}"),
                None,
            );
        }
    };
    let Some(job) = latest else {
        return check(
            "latest_backup_attempt",
            title,
            Severity::Skipped,
            "No backup attempt has been recorded",
            None,
        );
    };
    match job.state {
        JobState::Succeeded => check(
            "latest_backup_attempt",
            title,
            Severity::Ok,
            format!(
                "The latest backup attempt succeeded{}",
                job.message
                    .as_deref()
                    .map(|message| format!(" ({message})"))
                    .unwrap_or_default()
            ),
            None,
        ),
        JobState::Failed => check(
            "latest_backup_attempt",
            title,
            Severity::Warn,
            format!(
                "The latest backup attempt failed {} ago: {}",
                age_text(input.now - job.finished_at.unwrap_or(job.started_at)),
                job.message.as_deref().unwrap_or("no details recorded")
            ),
            Some(format!(
                "Inspect 'boxup status' and journalctl -u 'boxup-backup-*@{}', then run 'boxup backup'",
                input.host
            )),
        ),
        JobState::Running => running_check("latest_backup_attempt", title, input),
    }
}

fn running_check(id: &str, title: &str, input: &DoctorInput<'_>) -> DoctorCheck {
    match LocalLock::is_held(input.state_dir) {
        Ok(true) => check(id, title, Severity::Ok, "An operation is running now", None),
        Ok(false) => check(
            id,
            title,
            Severity::Warn,
            "The latest attempt was interrupted before it finished",
            Some("Run the operation again and keep the machine powered on".into()),
        ),
        Err(_) => check(
            id,
            title,
            Severity::Warn,
            "The latest attempt is still marked as running; whether it is active is unknown",
            None,
        ),
    }
}

struct JobKind {
    id: &'static str,
    title: &'static str,
    max_age_days: i64,
    missing: &'static str,
    hint: String,
}

fn job_check(
    input: &DoctorInput<'_>,
    history: &std::result::Result<Option<History>, String>,
    kind: JobKind,
    select: impl Fn(&History) -> (&Option<JobRecord>, &Option<JobRecord>),
) -> DoctorCheck {
    let (latest, success) = match history {
        Err(reason) => {
            return check(
                kind.id,
                kind.title,
                Severity::Warn,
                format!("Job history is unavailable: {reason}"),
                None,
            );
        }
        Ok(None) => (None, None),
        Ok(Some(history)) => {
            let (latest, success) = select(history);
            (latest.as_ref(), success.as_ref())
        }
    };
    let Some(latest) = latest else {
        return check(
            kind.id,
            kind.title,
            Severity::Warn,
            kind.missing,
            Some(kind.hint),
        );
    };
    if latest.state == JobState::Failed {
        return check(
            kind.id,
            kind.title,
            Severity::Error,
            format!(
                "The latest run failed {} ago: {}",
                age_text(input.now - latest.finished_at.unwrap_or(latest.started_at)),
                latest.message.as_deref().unwrap_or("no details recorded")
            ),
            Some(kind.hint),
        );
    }
    if latest.state == JobState::Running && success.is_none() {
        return running_check(kind.id, kind.title, input);
    }
    let Some(finished) = success.and_then(|job| job.finished_at) else {
        return check(
            kind.id,
            kind.title,
            Severity::Warn,
            kind.missing,
            Some(kind.hint),
        );
    };
    let age = input.now - finished;
    if age > chrono::Duration::days(kind.max_age_days) {
        check(
            kind.id,
            kind.title,
            Severity::Warn,
            format!(
                "Last successful run {} ago, older than {} days",
                age_text(age),
                kind.max_age_days
            ),
            Some(kind.hint),
        )
    } else {
        check(
            kind.id,
            kind.title,
            Severity::Ok,
            format!("Last successful run {} ago", age_text(age)),
            None,
        )
    }
}

fn index_check(
    input: &DoctorInput<'_>,
    history: &std::result::Result<Option<History>, String>,
) -> DoctorCheck {
    let title = "Browsing index";
    let hint = Some(format!(
        "Run 'boxup index refresh' or enable boxup-index@{}.timer",
        input.host
    ));
    let history = match history {
        Ok(Some(history)) => history,
        Ok(None) => {
            return check(
                "index",
                title,
                Severity::Warn,
                "The local browsing index does not exist",
                hint,
            );
        }
        Err(reason) => {
            return check("index", title, Severity::Warn, reason.clone(), None);
        }
    };
    let status = &history.summary.status;
    if status.schema_version > 0 && status.schema_version < crate::index::INDEX_SCHEMA_VERSION {
        return check(
            "index",
            title,
            Severity::Warn,
            "The index uses an older storage format; the next index refresh converts it",
            hint,
        );
    }
    if !status.is_complete() {
        return check(
            "index",
            title,
            Severity::Warn,
            "The index is incomplete; browsing falls back to live repository access",
            hint,
        );
    }
    if status.repository_location.as_deref() != Some(input.repository_location) {
        return check(
            "index",
            title,
            Severity::Warn,
            "The index belongs to another repository location",
            hint,
        );
    }
    let refreshed = status.refreshed_at.expect("complete index has a timestamp");
    let age = input.now - refreshed;
    if age < -chrono::Duration::minutes(5) {
        return check(
            "index",
            title,
            Severity::Warn,
            "The index refresh time is in the future",
            Some("Check the system clock, then refresh the index".into()),
        );
    }
    let includes_latest_backup = history
        .summary
        .last_backup
        .as_ref()
        .and_then(|job| job.finished_at)
        .is_none_or(|finished| refreshed >= finished);
    if includes_latest_backup || age <= chrono::Duration::hours(INDEX_FRESH_HOURS) {
        check(
            "index",
            title,
            Severity::Ok,
            format!("Complete, refreshed {} ago", age_text(age)),
            None,
        )
    } else {
        check(
            "index",
            title,
            Severity::Warn,
            format!(
                "Refreshed {} ago and does not include the latest backup",
                age_text(age)
            ),
            hint,
        )
    }
}

fn restore_records_check(input: &DoctorInput<'_>) -> DoctorCheck {
    let id = "interrupted_restores";
    let title = "Interrupted restores";
    let directory = input.state_dir.join("restores");
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return check(id, title, Severity::Ok, "No restore records", None);
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return check(
                id,
                title,
                Severity::Skipped,
                "Restore records are readable only by root",
                full_checks_hint(input),
            );
        }
        Err(error) => {
            return check(
                id,
                title,
                Severity::Warn,
                format!("Restore records could not be listed: {}", error.kind()),
                None,
            );
        }
    };
    let (mut total, mut prepared, mut publishing, mut partial, mut invalid) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    for entry in entries.flatten().take(MAX_RESTORE_RECORDS) {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        total += 1;
        let state = fs::symlink_metadata(&path)
            .ok()
            .filter(|metadata| {
                metadata.is_file()
                    && !metadata.file_type().is_symlink()
                    && metadata.len() <= MAX_RESTORE_RECORD_BYTES
            })
            .and_then(|_| fs::read(&path).ok())
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|value| value.get("state")?.as_str().map(str::to_owned));
        match state.as_deref() {
            Some("prepared") => prepared += 1,
            Some("publishing") => publishing += 1,
            Some("partial") => partial += 1,
            Some(_) => {}
            None => invalid += 1,
        }
    }
    let hint = Some(
        "Run 'boxup restores' to reconcile interrupted records, then verify the affected paths before restoring again"
            .into(),
    );
    if publishing > 0 {
        check(
            id,
            title,
            Severity::Error,
            format!(
                "{publishing} restore(s) were interrupted while publishing; live paths may be mixed"
            ),
            hint,
        )
    } else if prepared > 0 || partial > 0 || invalid > 0 {
        let mut parts = Vec::new();
        if partial > 0 {
            parts.push(format!(
                "{partial} restore(s) were only partly applied after an interruption; undo or redo them with 'boxup restores'"
            ));
        }
        if prepared > 0 {
            parts.push(format!(
                "{prepared} prepared restore(s) were never published"
            ));
        }
        if invalid > 0 {
            parts.push(format!("{invalid} record(s) could not be read"));
        }
        check(id, title, Severity::Warn, parts.join("; "), hint)
    } else {
        check(
            id,
            title,
            Severity::Ok,
            format!("{total} restore record(s), none interrupted"),
            None,
        )
    }
}

#[derive(Deserialize)]
struct BundleMarker {
    created_at: DateTime<Utc>,
    sha256: String,
    recipients: u32,
}

fn recovery_bundle_check(input: &DoctorInput<'_>) -> DoctorCheck {
    let id = "recovery_bundle";
    let title = "Recovery bundle";
    let hint = Some(
        "Run 'boxup recovery bundle create' for at least two independent recipients, verify it with each identity and store it outside the repository"
            .into(),
    );
    let path = input.state_dir.join("recovery-bundle.json");
    let marker = match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return check(
                id,
                title,
                Severity::Warn,
                "No recovery bundle has been recorded",
                hint,
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return check(
                id,
                title,
                Severity::Skipped,
                "The recovery bundle record is readable only by root",
                full_checks_hint(input),
            );
        }
        Err(error) => Err(error.kind().to_string()),
        Ok(metadata)
            if !metadata.is_file()
                || metadata.file_type().is_symlink()
                || metadata.len() > MAX_MARKER_BYTES =>
        {
            Err("not a small regular file".into())
        }
        Ok(_) => match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<BundleMarker>(&bytes)
                .map_err(|_| "invalid record".to_owned()),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                return check(
                    id,
                    title,
                    Severity::Skipped,
                    "The recovery bundle record is readable only by root",
                    full_checks_hint(input),
                );
            }
            Err(error) => Err(error.kind().to_string()),
        },
    };
    let marker = match marker {
        Ok(marker)
            if marker.sha256.len() == 64
                && marker.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            marker
        }
        Ok(_) => {
            return check(
                id,
                title,
                Severity::Warn,
                "The recovery bundle record has an invalid checksum",
                hint,
            );
        }
        Err(reason) => {
            return check(
                id,
                title,
                Severity::Warn,
                format!("The recovery bundle record is unusable: {reason}"),
                hint,
            );
        }
    };
    let age = input.now - marker.created_at;
    let digest = &marker.sha256[..12];
    if age < -chrono::Duration::minutes(5) {
        check(
            id,
            title,
            Severity::Warn,
            "The recovery bundle record is dated in the future",
            hint,
        )
    } else if age > chrono::Duration::days(BUNDLE_MAX_AGE_DAYS) {
        check(
            id,
            title,
            Severity::Warn,
            format!(
                "The recovery bundle is {} old, older than {BUNDLE_MAX_AGE_DAYS} days",
                age_text(age)
            ),
            hint,
        )
    } else if marker.recipients < 2 {
        check(
            id,
            title,
            Severity::Warn,
            format!(
                "The recovery bundle is encrypted for only {} recipient(s)",
                marker.recipients
            ),
            hint,
        )
    } else {
        check(
            id,
            title,
            Severity::Ok,
            format!(
                "Created {} ago for {} recipients (sha256 {digest}...)",
                age_text(age),
                marker.recipients
            ),
            None,
        )
    }
}

fn sources_check(audit: &SourceAudit) -> DoctorCheck {
    let summary = &audit.summary;
    let hint = Some("Run 'boxup audit sources' for details".to_owned());
    let mut problems = Vec::new();
    if summary.absent > 0 {
        problems.push(format!(
            "{} configured source(s) are missing and the next backup will fail",
            summary.absent
        ));
    }
    if summary.skipped_mounts > 0 {
        problems.push(format!(
            "{} mount(s) below a source are skipped by one_file_system",
            summary.skipped_mounts
        ));
    }
    if summary.uncovered_mounts > 0 {
        problems.push(format!(
            "{} persistent mount(s) are not covered by any source",
            summary.uncovered_mounts
        ));
    }
    if summary.symlinks + summary.unreadable > 0 {
        problems.push(format!(
            "{} source(s) are symlinks or unreadable",
            summary.symlinks + summary.unreadable
        ));
    }
    if problems.is_empty() && audit.severity > Severity::Ok {
        problems.extend(audit.notes.first().cloned());
    }
    if problems.is_empty() {
        check(
            "sources",
            "Backup sources",
            Severity::Ok,
            format!(
                "All {} source(s) are present; no persistent mount is left out",
                summary.sources
            ),
            None,
        )
    } else {
        check(
            "sources",
            "Backup sources",
            audit.severity.max(Severity::Warn),
            problems.join("; "),
            hint,
        )
    }
}

fn credential_checks(profile: &ProfileInput<'_>) -> Vec<DoctorCheck> {
    let repository = &profile.config.repository;
    let mut checks = vec![
        secret_check(
            "passphrase_file",
            "Repository passphrase file",
            &repository.passphrase_file,
            profile.credential_owner,
        ),
        secret_check(
            "ssh_key",
            "Routine SSH key",
            &repository.ssh_key,
            profile.credential_owner,
        ),
    ];
    if let Some(path) = &repository.maintenance_ssh_key {
        checks.push(secret_check(
            "maintenance_ssh_key",
            "Maintenance SSH key",
            path,
            profile.credential_owner,
        ));
    }
    checks.push(known_hosts_check(profile));
    checks
}

fn owner_text(owner: u32) -> String {
    if owner == 0 {
        "root".into()
    } else {
        format!("uid {owner}")
    }
}

/// Inspects metadata only; secret contents are never read.
fn secret_check(id: &str, title: &str, path: &Path, owner: u32) -> DoctorCheck {
    let hint = Some(format!(
        "Provide {} as a regular file owned by {} with mode 0600",
        path.display(),
        owner_text(owner)
    ));
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => check(
            id,
            title,
            Severity::Skipped,
            "Not readable by this user",
            None,
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            check(id, title, Severity::Error, "The file is missing", hint)
        }
        Err(error) => check(
            id,
            title,
            Severity::Error,
            format!("The file could not be inspected: {}", error.kind()),
            hint,
        ),
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => check(
            id,
            title,
            Severity::Error,
            "Not a regular file; symlinks are refused",
            hint,
        ),
        Ok(metadata) if metadata.uid() != owner => check(
            id,
            title,
            Severity::Error,
            format!(
                "Owned by uid {} instead of {}",
                metadata.uid(),
                owner_text(owner)
            ),
            hint,
        ),
        Ok(metadata) if metadata.mode() & 0o077 != 0 => check(
            id,
            title,
            Severity::Error,
            format!(
                "Mode {:04o} grants group or other access",
                metadata.mode() & 0o7777
            ),
            hint,
        ),
        Ok(metadata) if metadata.len() == 0 => {
            check(id, title, Severity::Error, "The file is empty", hint)
        }
        Ok(metadata) => check(
            id,
            title,
            Severity::Ok,
            format!("Present with mode {:04o}", metadata.mode() & 0o7777),
            None,
        ),
    }
}

fn known_hosts_check(profile: &ProfileInput<'_>) -> DoctorCheck {
    let (id, title) = ("known_hosts", "Pinned SSH host key");
    let path = &profile.config.repository.known_hosts;
    let hint = Some(format!(
        "Write the independently verified host key to {} (owned by {}, not writable by others)",
        path.display(),
        owner_text(profile.credential_owner)
    ));
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return check(
                id,
                title,
                Severity::Skipped,
                "Not readable by this user",
                None,
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return check(id, title, Severity::Error, "The file is missing", hint);
        }
        Err(error) => {
            return check(
                id,
                title,
                Severity::Error,
                format!("The file could not be inspected: {}", error.kind()),
                hint,
            );
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return check(
            id,
            title,
            Severity::Error,
            "Not a regular file; symlinks are refused",
            hint,
        );
    }
    if metadata.uid() != profile.credential_owner || metadata.mode() & 0o022 != 0 {
        return check(
            id,
            title,
            Severity::Error,
            format!(
                "Owned by uid {} with mode {:04o}; it must be owned by {} and not writable by others",
                metadata.uid(),
                metadata.mode() & 0o7777,
                owner_text(profile.credential_owner)
            ),
            hint,
        );
    }
    if metadata.len() > MAX_KNOWN_HOSTS_BYTES {
        return check(
            id,
            title,
            Severity::Warn,
            "The file is unexpectedly large",
            hint,
        );
    }
    let text = match fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return check(
                id,
                title,
                Severity::Skipped,
                "Not readable by this user",
                None,
            );
        }
        Err(error) => {
            return check(
                id,
                title,
                Severity::Error,
                format!("The file could not be read: {}", error.kind()),
                hint,
            );
        }
    };
    let entries = known_host_entries(&text);
    if entries.is_empty() {
        return check(
            id,
            title,
            Severity::Error,
            "No host key is pinned; SSH connections will be refused",
            hint,
        );
    }
    let Some(names) = repository_host_names(
        &profile.config.repository.location,
        profile.config.repository.ssh_port,
    ) else {
        return check(
            id,
            title,
            Severity::Ok,
            format!("{} pinned host key(s)", entries.len()),
            None,
        );
    };
    let matched = entries.iter().any(|hosts| {
        hosts
            .split(',')
            .any(|host| names.contains(&host.to_owned()))
    });
    let hashed = entries.iter().any(|hosts| hosts.starts_with("|1|"));
    if matched {
        check(
            id,
            title,
            Severity::Ok,
            format!("A host key is pinned for {}", names[0]),
            None,
        )
    } else if hashed {
        check(
            id,
            title,
            Severity::Ok,
            format!(
                "{} pinned host key(s); hashed entries cannot be matched to {}",
                entries.len(),
                names[0]
            ),
            None,
        )
    } else {
        check(
            id,
            title,
            Severity::Warn,
            format!("No pinned host key names {}", names[0]),
            hint,
        )
    }
}

/// Host fields of non-revoked known_hosts entries.
fn known_host_entries(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let mut hosts = fields.next()?;
            if hosts.starts_with('@') {
                if hosts == "@revoked" {
                    return None;
                }
                hosts = fields.next()?;
            }
            let _key_type = fields.next()?;
            let _key = fields.next()?;
            Some(hosts.to_owned())
        })
        .collect()
}

/// Names under which OpenSSH looks up the repository host in known_hosts.
fn repository_host_names(location: &str, configured_port: u16) -> Option<Vec<String>> {
    let (host, url_port) = if let Some(rest) = location.strip_prefix("ssh://") {
        let authority = rest.split('/').next()?;
        let authority = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        if let Some(bracketed) = authority.strip_prefix('[') {
            let (host, port) = bracketed.split_once(']')?;
            (
                host,
                port.strip_prefix(':').and_then(|port| port.parse().ok()),
            )
        } else {
            match authority.split_once(':') {
                Some((host, port)) => (host, port.parse::<u16>().ok()),
                None => (authority, None),
            }
        }
    } else {
        let (prefix, _) = location.split_once(':')?;
        if prefix.contains('/') {
            return None;
        }
        (
            prefix.rsplit_once('@').map_or(prefix, |(_, host)| host),
            None,
        )
    };
    if host.is_empty() {
        return None;
    }
    let mut names = Vec::new();
    for port in [Some(configured_port), url_port].into_iter().flatten() {
        let name = if port == 22 {
            host.to_owned()
        } else {
            format!("[{host}]:{port}")
        };
        if !names.contains(&name) {
            names.push(name);
        }
    }
    Some(names)
}

fn age_text(age: chrono::Duration) -> String {
    let minutes = age.num_minutes().max(0);
    if minutes < 60 {
        format!("{minutes} min")
    } else if minutes < 48 * 60 {
        format!("{} h", minutes / 60)
    } else {
        format!("{} days", minutes / (24 * 60))
    }
}

pub fn render_text(report: &DoctorReport) -> String {
    let mut output = format!(
        "Boxup doctor for {} ({})\n\n",
        printable(&report.host),
        match report.scope {
            DoctorScope::Full => "full checks",
            DoctorScope::Browse => "browse descriptor; privileged checks skipped",
        }
    );
    let width = report
        .checks
        .iter()
        .map(|check| check.title.chars().count())
        .max()
        .unwrap_or(0);
    for check in &report.checks {
        output.push_str(&format!(
            "  {:<5}  {:<width$}  {}\n",
            check.severity.label(),
            check.title,
            printable(&check.message)
        ));
        if let Some(hint) = &check.hint {
            output.push_str(&format!(
                "  {:<5}  {:<width$}  -> {}\n",
                "",
                "",
                printable(hint)
            ));
        }
    }
    output.push_str(&format!(
        "\nResult: {} ({} ok, {} warn, {} error, {} skipped)\n",
        report.severity.as_str(),
        report.count(Severity::Ok),
        report.count(Severity::Warn),
        report.count(Severity::Error),
        report.count(Severity::Skipped)
    ));
    output
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use super::*;
    use crate::audit::tests::config_with_sources;
    use crate::system::MountTable;

    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        config: Config,
    }

    fn fixture() -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        fs::create_dir_all(root.join("source")).unwrap();
        let mut config = config_with_sources(vec![root.join("source")]);
        config.backup.state_dir = root.join("state");
        config.index.path = root.join("index/index.sqlite3");
        config.repository.location = "ssh://backup@backup.example:23/./repo".into();
        config.repository.ssh_port = 23;
        config.repository.passphrase_file = root.join("passphrase");
        config.repository.ssh_key = root.join("ssh_key");
        config.repository.maintenance_ssh_key = None;
        config.repository.known_hosts = root.join("known_hosts");
        fs::create_dir_all(&config.backup.state_dir).unwrap();
        for path in [
            &config.repository.passphrase_file,
            &config.repository.ssh_key,
        ] {
            fs::write(path, "not-a-real-secret").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        fs::write(
            &config.repository.known_hosts,
            "# pinned\n[backup.example]:23 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITEST\n",
        )
        .unwrap();
        fs::set_permissions(
            &config.repository.known_hosts,
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        Fixture {
            _temp: temp,
            root,
            config,
        }
    }

    fn evaluate(
        fixture: &Fixture,
        full: bool,
        timer: Option<bool>,
        now: DateTime<Utc>,
    ) -> DoctorReport {
        let audit = crate::audit::audit_sources(&fixture.config, &MountTable::default());
        let input = DoctorInput {
            host: &fixture.config.host.id,
            repository_location: &fixture.config.repository.location,
            index_path: &fixture.config.index.path,
            state_dir: &fixture.config.backup.state_dir,
            due_hours: 24,
            backup_timer: timer,
            profile: full.then(|| ProfileInput {
                config: &fixture.config,
                credential_owner: nix::unistd::Uid::effective().as_raw(),
                audit: &audit,
            }),
            system_profile: Some(Path::new("/etc/boxup/desktop.toml")),
            now,
        };
        run_doctor(&input)
    }

    fn severity(report: &DoctorReport, id: &str) -> Severity {
        report
            .checks
            .iter()
            .find(|check| check.id == id)
            .unwrap_or_else(|| panic!("missing check {id}"))
            .severity
    }

    fn record_job(index: &Index, kind: &str, success: bool) {
        let job = index.start_job(kind).unwrap();
        if kind == "backup" && success {
            index
                .set_job_archive(
                    job,
                    "desktop-20261001T000000000000000Z-1",
                    &"a".repeat(64),
                    true,
                )
                .unwrap();
        }
        index
            .finish_job(job, success, (!success).then_some("failed: test"))
            .unwrap();
    }

    fn write_marker(fixture: &Fixture, created_at: DateTime<Utc>, recipients: u32) {
        fs::write(
            fixture.config.backup.state_dir.join("recovery-bundle.json"),
            serde_json::to_vec(&serde_json::json!({
                "created_at": created_at,
                "sha256": "ab".repeat(32),
                "recipients": recipients,
            }))
            .unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn empty_state_reports_missing_backup_and_history() {
        let fixture = fixture();
        let report = evaluate(&fixture, true, Some(false), crate::domain::utc_now());
        assert_eq!(severity(&report, "backup_timer"), Severity::Warn);
        assert_eq!(severity(&report, "last_backup"), Severity::Error);
        assert_eq!(
            severity(&report, "latest_backup_attempt"),
            Severity::Skipped
        );
        assert_eq!(severity(&report, "repository_check"), Severity::Warn);
        assert_eq!(severity(&report, "restore_rehearsal"), Severity::Warn);
        assert_eq!(severity(&report, "index"), Severity::Warn);
        assert_eq!(severity(&report, "interrupted_restores"), Severity::Ok);
        assert_eq!(severity(&report, "recovery_bundle"), Severity::Warn);
        assert_eq!(severity(&report, "sources"), Severity::Ok);
        assert_eq!(severity(&report, "passphrase_file"), Severity::Ok);
        assert_eq!(severity(&report, "ssh_key"), Severity::Ok);
        assert_eq!(severity(&report, "known_hosts"), Severity::Ok);
        assert!(
            report
                .checks
                .iter()
                .all(|check| check.id != "maintenance_ssh_key")
        );
        assert_eq!(report.scope, DoctorScope::Full);
        assert_eq!(report.severity, Severity::Error);
        assert!(report.has_errors());
    }

    #[test]
    fn healthy_history_and_aging_thresholds() {
        let fixture = fixture();
        let index = Index::open(&fixture.config.index.path).unwrap();
        record_job(&index, "backup", true);
        record_job(&index, "check", true);
        record_job(&index, "rehearsal", true);
        write_marker(&fixture, crate::domain::utc_now(), 2);
        let now = crate::domain::utc_now();
        let report = evaluate(&fixture, true, Some(true), now);
        for id in [
            "backup_timer",
            "last_backup",
            "latest_backup_attempt",
            "repository_check",
            "restore_rehearsal",
            "recovery_bundle",
        ] {
            assert_eq!(severity(&report, id), Severity::Ok, "{id}");
        }
        // The index has no completed refresh in this fixture.
        assert_eq!(severity(&report, "index"), Severity::Warn);
        let message = &report
            .checks
            .iter()
            .find(|check| check.id == "last_backup")
            .unwrap()
            .message;
        assert!(message.contains("desktop-20261001T000000000000000Z-1"));

        // Sixty days later: backup and check are stale, rehearsal still recent.
        let later = now + chrono::Duration::days(60);
        let report = evaluate(&fixture, true, Some(true), later);
        assert_eq!(severity(&report, "last_backup"), Severity::Error);
        assert_eq!(severity(&report, "repository_check"), Severity::Warn);
        assert_eq!(severity(&report, "restore_rehearsal"), Severity::Ok);
        assert_eq!(severity(&report, "recovery_bundle"), Severity::Ok);
        let much_later = now + chrono::Duration::days(200);
        let report = evaluate(&fixture, true, Some(true), much_later);
        assert_eq!(severity(&report, "restore_rehearsal"), Severity::Warn);
        assert_eq!(severity(&report, "recovery_bundle"), Severity::Warn);

        // Failures of the latest attempts are reported.
        record_job(&index, "backup", false);
        record_job(&index, "check", false);
        record_job(&index, "rehearsal", false);
        let report = evaluate(&fixture, true, Some(true), now);
        assert_eq!(severity(&report, "last_backup"), Severity::Ok);
        assert_eq!(severity(&report, "latest_backup_attempt"), Severity::Warn);
        assert_eq!(severity(&report, "repository_check"), Severity::Error);
        assert_eq!(severity(&report, "restore_rehearsal"), Severity::Error);

        // A running record without the lock is an interrupted attempt.
        index.start_job("backup").unwrap();
        let report = evaluate(&fixture, true, Some(true), now);
        assert_eq!(severity(&report, "latest_backup_attempt"), Severity::Warn);
        let _lock = LocalLock::acquire(
            &fixture.config.backup.state_dir,
            crate::jobs::LockMode::Exclusive,
        )
        .unwrap();
        let report = evaluate(&fixture, true, Some(true), now);
        assert_eq!(severity(&report, "latest_backup_attempt"), Severity::Ok);
    }

    #[test]
    fn restore_records_and_bundle_marker_are_evaluated() {
        let fixture = fixture();
        let restores = fixture.config.backup.state_dir.join("restores");
        fs::create_dir_all(&restores).unwrap();
        fs::write(restores.join("a.json"), r#"{"state":"applied"}"#).unwrap();
        fs::write(restores.join("ignored.tmp"), "x").unwrap();
        let report = evaluate(&fixture, true, Some(true), crate::domain::utc_now());
        assert_eq!(severity(&report, "interrupted_restores"), Severity::Ok);
        fs::write(restores.join("p.json"), r#"{"state":"partial"}"#).unwrap();
        let report = evaluate(&fixture, true, Some(true), crate::domain::utc_now());
        assert_eq!(severity(&report, "interrupted_restores"), Severity::Warn);
        fs::write(restores.join("b.json"), r#"{"state":"prepared"}"#).unwrap();
        fs::write(restores.join("c.json"), "not json").unwrap();
        let report = evaluate(&fixture, true, Some(true), crate::domain::utc_now());
        assert_eq!(severity(&report, "interrupted_restores"), Severity::Warn);
        fs::write(restores.join("d.json"), r#"{"state":"publishing"}"#).unwrap();
        let report = evaluate(&fixture, true, Some(true), crate::domain::utc_now());
        assert_eq!(severity(&report, "interrupted_restores"), Severity::Error);

        write_marker(&fixture, crate::domain::utc_now(), 1);
        let report = evaluate(&fixture, true, Some(true), crate::domain::utc_now());
        assert_eq!(severity(&report, "recovery_bundle"), Severity::Warn);
        fs::write(
            fixture.config.backup.state_dir.join("recovery-bundle.json"),
            r#"{"created_at":"2026-01-01T00:00:00Z","sha256":"xyz","recipients":2}"#,
        )
        .unwrap();
        let report = evaluate(&fixture, true, Some(true), crate::domain::utc_now());
        assert_eq!(severity(&report, "recovery_bundle"), Severity::Warn);
    }

    #[test]
    fn credentials_are_checked_by_metadata_and_browse_mode_skips_them() {
        let fixture = fixture();
        let report = evaluate(&fixture, false, Some(true), crate::domain::utc_now());
        assert_eq!(report.scope, DoctorScope::Browse);
        assert_eq!(severity(&report, "credentials"), Severity::Skipped);
        assert_eq!(severity(&report, "sources"), Severity::Skipped);
        let skipped = report
            .checks
            .iter()
            .find(|check| check.id == "credentials")
            .unwrap();
        assert!(
            skipped
                .hint
                .as_deref()
                .unwrap()
                .contains("/etc/boxup/desktop.toml")
        );

        fs::set_permissions(
            &fixture.config.repository.passphrase_file,
            fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        fs::remove_file(&fixture.config.repository.ssh_key).unwrap();
        std::os::unix::fs::symlink(
            &fixture.config.repository.passphrase_file,
            &fixture.config.repository.ssh_key,
        )
        .unwrap();
        fs::write(&fixture.config.repository.known_hosts, "# nothing pinned\n").unwrap();
        let mut config = fixture.config.clone();
        config.repository.maintenance_ssh_key = Some(fixture.root.join("missing_key"));
        config.backup.sources.push(fixture.root.join("absent"));
        let fixture = Fixture { config, ..fixture };
        let report = evaluate(&fixture, true, None, crate::domain::utc_now());
        assert_eq!(severity(&report, "backup_timer"), Severity::Warn);
        assert_eq!(severity(&report, "passphrase_file"), Severity::Error);
        assert_eq!(severity(&report, "ssh_key"), Severity::Error);
        assert_eq!(severity(&report, "maintenance_ssh_key"), Severity::Error);
        assert_eq!(severity(&report, "known_hosts"), Severity::Error);
        assert_eq!(severity(&report, "sources"), Severity::Error);
        let rendered = render_text(&report);
        assert!(rendered.contains("ERROR"));
        assert!(!rendered.contains("not-a-real-secret"));

        fs::write(
            &fixture.config.repository.known_hosts,
            "other.example ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITEST\n",
        )
        .unwrap();
        let report = evaluate(&fixture, true, Some(true), crate::domain::utc_now());
        assert_eq!(severity(&report, "known_hosts"), Severity::Warn);
    }

    #[test]
    fn repository_host_names_follow_openssh_known_hosts_rules() {
        assert_eq!(
            repository_host_names("ssh://u@box.example:23/./repo", 23).unwrap(),
            ["[box.example]:23"]
        );
        assert_eq!(
            repository_host_names("ssh://u@box.example/./repo", 22).unwrap(),
            ["box.example"]
        );
        assert_eq!(
            repository_host_names("u@box.example:repo", 2222).unwrap(),
            ["[box.example]:2222"]
        );
        assert_eq!(repository_host_names("/srv/borg/repo", 22), None);
        assert_eq!(
            known_host_entries("@revoked a ssh-ed25519 K\n@cert-authority b ssh-ed25519 K\nbad\n"),
            ["b"]
        );
    }

    #[test]
    fn report_round_trips_through_json() {
        let fixture = fixture();
        let report = evaluate(&fixture, false, Some(true), crate::domain::utc_now());
        let json = serde_json::to_string(&report).unwrap();
        let parsed: DoctorReport = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, report);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["scope"], "browse");
        assert!(
            value["checks"]
                .as_array()
                .unwrap()
                .iter()
                .all(|check| check["severity"].is_string())
        );
    }
}
