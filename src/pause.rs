//! A bounded pause of Boxup's background work.
//!
//! The desktop session may defer backups and index refreshes for a while, for
//! a game or a presentation, but never switch them off: every pause ends at a
//! deadline at most [`MAX_PAUSE_MINUTES`] away, and a marker that is unreadable,
//! malformed or further away than that counts as no pause at all. While a
//! pause lasts, scheduled `due` and `index-due` runs skip, and backup and index
//! jobs that were running when it began stop themselves cleanly. A job started
//! explicitly during a pause runs.
//!
//! The marker is a mode-0644 file in the profile's root-owned state directory
//! holding only the RFC 3339 deadline, so the unprivileged status reader can
//! show it next to the activity signal.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Duration, Utc};

use crate::domain::utc_now;

/// File name of the marker in the profile's state directory.
pub const PAUSE_FILE: &str = "paused-until";
/// Longest pause one request may set. A caller that wants more renews it.
pub const MAX_PAUSE_MINUTES: u32 = 12 * 60;
const MAX_MARKER_BYTES: u64 = 128;
/// How often running jobs look for a pause that began after they started.
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// A job stopped, or did not start, because Boxup is paused. Scheduled runs
/// treat it as a skip, not as a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Boxup is paused until {until}")]
pub struct Paused {
    pub until: DateTime<Utc>,
}

/// Whether `error` is, or wraps, [`Paused`].
pub fn is_paused(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Paused>().is_some()
}

/// The deadline of the pause in effect at `now`, if any.
pub fn paused_until_at(state_dir: &Path, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let until = read_marker(&state_dir.join(PAUSE_FILE)).ok()??;
    (until > now && until <= now + Duration::minutes(MAX_PAUSE_MINUTES.into())).then_some(until)
}

/// The deadline of the pause in effect now, if any.
pub fn paused_until(state_dir: &Path) -> Option<DateTime<Utc>> {
    paused_until_at(state_dir, utc_now())
}

/// Fails with [`Paused`] while a pause is in effect.
pub fn ensure_not_paused(state_dir: &Path) -> Result<()> {
    match paused_until(state_dir) {
        Some(until) => Err(Paused { until }.into()),
        None => Ok(()),
    }
}

fn read_marker(path: &Path) -> Result<Option<DateTime<Utc>>> {
    let mut file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "pause marker must be a regular file");
    ensure!(
        metadata.len() <= MAX_MARKER_BYTES,
        "pause marker is too large"
    );
    let mut text = String::new();
    (&mut file)
        .take(MAX_MARKER_BYTES + 1)
        .read_to_string(&mut text)?;
    let until = DateTime::parse_from_rfc3339(text.trim())
        .context("pause marker holds no RFC 3339 time")?
        .with_timezone(&Utc);
    Ok(Some(until))
}

/// Pause for `minutes` from `now`, replacing any earlier pause, and return
/// the new deadline.
pub fn set_pause_at(state_dir: &Path, minutes: u32, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
    ensure!(
        (1..=MAX_PAUSE_MINUTES).contains(&minutes),
        "a pause lasts between 1 and {MAX_PAUSE_MINUTES} minutes"
    );
    let metadata = fs::symlink_metadata(state_dir)
        .with_context(|| format!("state directory {} is missing", state_dir.display()))?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "state directory must be a non-symlink directory"
    );
    let until = now + Duration::minutes(minutes.into());
    let mut file = tempfile::Builder::new()
        .prefix(".boxup-pause-")
        .tempfile_in(state_dir)?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    writeln!(file, "{}", until.to_rfc3339())?;
    file.as_file().sync_all()?;
    file.persist(state_dir.join(PAUSE_FILE))
        .map_err(|error| error.error)
        .context("failed to publish the pause marker")?;
    Ok(until)
}

/// Pause for `minutes` from now.
pub fn set_pause(state_dir: &Path, minutes: u32) -> Result<DateTime<Utc>> {
    set_pause_at(state_dir, minutes, utc_now())
}

/// End any pause. Returns whether one was in effect.
pub fn clear_pause(state_dir: &Path) -> Result<bool> {
    let active = paused_until(state_dir).is_some();
    match fs::remove_file(state_dir.join(PAUSE_FILE)) {
        Ok(()) => Ok(active),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Watches for a pause that begins while a job runs. A pause already in
/// effect when the watch starts does not count, so a job the user started
/// explicitly during a pause keeps running; renewing that pause does not
/// stop it either.
pub struct PauseWatch {
    receiver: tokio::sync::watch::Receiver<bool>,
    fired: Arc<AtomicBool>,
    state_dir: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl PauseWatch {
    pub fn start(state_dir: &Path) -> Self {
        Self::start_polling(state_dir, POLL_INTERVAL)
    }

    fn start_polling(state_dir: &Path, poll: std::time::Duration) -> Self {
        let (sender, receiver) = tokio::sync::watch::channel(false);
        let fired = Arc::new(AtomicBool::new(false));
        let task_fired = fired.clone();
        let task_dir = state_dir.to_path_buf();
        // Read before returning, so a pause that begins right after `start`
        // counts as new.
        let mut was_paused = paused_until(state_dir).is_some();
        let task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(poll);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let paused = paused_until(&task_dir).is_some();
                if paused && !was_paused {
                    task_fired.store(true, Ordering::SeqCst);
                    let _ = sender.send(true);
                    return;
                }
                was_paused = paused;
            }
        });
        Self {
            receiver,
            fired,
            state_dir: state_dir.to_path_buf(),
            task,
        }
    }

    /// Becomes `true` once a pause began; usable as a cancellation signal.
    pub fn receiver(&self) -> tokio::sync::watch::Receiver<bool> {
        self.receiver.clone()
    }

    /// Wait until a pause begins.
    pub async fn wait(&self) {
        let mut receiver = self.receiver.clone();
        if receiver.wait_for(|paused| *paused).await.is_err() {
            // The watcher ended without a pause; never resolve.
            std::future::pending::<()>().await;
        }
    }

    /// The pause that stopped the job, if one began while it ran.
    pub fn paused(&self) -> Option<Paused> {
        if !self.fired.load(Ordering::SeqCst) {
            return None;
        }
        Some(Paused {
            // The pause may already have been lifted again; report the moment
            // it was noticed rather than claiming it still lasts.
            until: paused_until(&self.state_dir).unwrap_or_else(utc_now),
        })
    }
}

impl Drop for PauseWatch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn a_pause_lasts_until_its_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let until = set_pause_at(dir.path(), 90, now()).unwrap();
        assert_eq!(until, now() + Duration::minutes(90));
        assert_eq!(paused_until_at(dir.path(), now()), Some(until));
        assert_eq!(
            paused_until_at(dir.path(), until - Duration::seconds(1)),
            Some(until)
        );
        assert_eq!(paused_until_at(dir.path(), until), None);
        let mode = fs::metadata(dir.path().join(PAUSE_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o644);
    }

    #[test]
    fn a_pause_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        assert!(set_pause_at(dir.path(), 0, now()).is_err());
        assert!(set_pause_at(dir.path(), MAX_PAUSE_MINUTES + 1, now()).is_err());
        set_pause_at(dir.path(), MAX_PAUSE_MINUTES, now()).unwrap();
        assert!(paused_until_at(dir.path(), now()).is_some());
        // A deadline beyond the bound, e.g. after the clock went back, is no pause.
        assert_eq!(
            paused_until_at(dir.path(), now() - Duration::minutes(1)),
            None
        );
    }

    #[test]
    fn unreadable_markers_are_no_pause() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(PAUSE_FILE);
        fs::write(&marker, "soon").unwrap();
        assert_eq!(paused_until_at(dir.path(), now()), None);
        fs::write(&marker, "x".repeat(200)).unwrap();
        assert_eq!(paused_until_at(dir.path(), now()), None);
        fs::remove_file(&marker).unwrap();
        let target = dir.path().join("target");
        fs::write(&target, (now() + Duration::minutes(5)).to_rfc3339()).unwrap();
        std::os::unix::fs::symlink(&target, &marker).unwrap();
        assert_eq!(paused_until_at(dir.path(), now()), None);
    }

    #[test]
    fn clearing_ends_the_pause() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!clear_pause(dir.path()).unwrap());
        set_pause(dir.path(), 5).unwrap();
        assert!(ensure_not_paused(dir.path()).is_err());
        assert!(is_paused(&ensure_not_paused(dir.path()).unwrap_err()));
        assert!(clear_pause(dir.path()).unwrap());
        assert!(ensure_not_paused(dir.path()).is_ok());
        assert!(!dir.path().join(PAUSE_FILE).exists());
    }

    #[tokio::test]
    async fn the_watch_fires_only_for_a_pause_that_begins_later() {
        let poll = std::time::Duration::from_millis(20);
        let dir = tempfile::tempdir().unwrap();
        set_pause(dir.path(), 5).unwrap();
        let watch = PauseWatch::start_polling(dir.path(), poll);
        // Renewing the pause the job started under does not stop it.
        tokio::time::sleep(poll * 3).await;
        set_pause(dir.path(), 10).unwrap();
        tokio::time::sleep(poll * 3).await;
        assert!(!*watch.receiver().borrow());
        assert_eq!(watch.paused(), None);
        // After a resume, a new pause stops it.
        clear_pause(dir.path()).unwrap();
        tokio::time::sleep(poll * 3).await;
        set_pause(dir.path(), 5).unwrap();
        tokio::time::timeout(poll * 50, watch.wait())
            .await
            .expect("the watch fires");
        assert!(*watch.receiver().borrow());
        assert!(watch.paused().is_some());
    }
}
