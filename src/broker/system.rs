//! Fixed host operations a broker may trigger. Tests substitute a fake.
//!
//! The calls are synchronous: `systemctl start --no-block` only queues a job,
//! and a broker process serves exactly one request.

use std::process::{Command, Stdio};

use anyhow::{Result, ensure};

use crate::config::validate_id;
use crate::ui::UiRefusal;

/// Exit status of `setup-automation HOST enable --unless-admin-disabled`
/// while an administrator's disable is recorded.
pub const AUTOMATION_ADMIN_DISABLED_STATUS: i32 = 3;

/// One run of the automation helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutomationChange {
    /// Administrator enable; lifts a recorded administrator disable.
    Enable,
    /// Session enable: the helper refuses, under its own lock, while an
    /// administrator's disable is recorded.
    EnableUnlessAdminDisabled,
    /// Administrator disable; recorded before the timers stop.
    Disable,
}

impl AutomationChange {
    /// The helper's fixed arguments after the host.
    pub fn args(self) -> &'static [&'static str] {
        match self {
            Self::Enable => &["enable"],
            Self::EnableUnlessAdminDisabled => &["enable", "--unless-admin-disabled"],
            Self::Disable => &["disable"],
        }
    }
}

pub trait SystemOps: Send + Sync {
    /// Queue a fixed unit without waiting for the job to finish.
    fn start_unit(&self, unit: &str) -> Result<()>;
    fn unit_enabled(&self, unit: &str) -> bool;
    /// Run the fixed automation helper for `host`. A refused session enable
    /// fails with [`UiRefusal::AdminRequired`].
    fn set_automation(&self, host: &str, change: AutomationChange) -> Result<()>;
}

/// The real host: `/usr/bin/systemctl` and `/usr/lib/boxup/setup-automation`.
pub struct Systemd;

impl SystemOps for Systemd {
    fn start_unit(&self, unit: &str) -> Result<()> {
        let status = Command::new("/usr/bin/systemctl")
            .args(["start", "--no-block", unit])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        ensure!(status.success(), "systemd rejected the requested operation");
        Ok(())
    }

    fn unit_enabled(&self, unit: &str) -> bool {
        Command::new("/usr/bin/systemctl")
            .args(["is-enabled", "--quiet", unit])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn set_automation(&self, host: &str, change: AutomationChange) -> Result<()> {
        validate_id("host", host)?;
        let status = Command::new("/usr/lib/boxup/setup-automation")
            .arg(host)
            .args(change.args())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if change == AutomationChange::EnableUnlessAdminDisabled
            && status.code() == Some(AUTOMATION_ADMIN_DISABLED_STATUS)
        {
            return Err(anyhow::Error::new(UiRefusal::AdminRequired)
                .context("an administrator disabled automation"));
        }
        ensure!(
            status.success(),
            "automation helper rejected the requested state"
        );
        Ok(())
    }
}
