//! Fixed host operations a broker may trigger. Tests substitute a fake.
//!
//! The calls are synchronous: `systemctl start --no-block` only queues a job,
//! and a broker process serves exactly one request.

use std::process::{Command, Stdio};

use anyhow::{Result, ensure};

use crate::config::validate_id;

pub trait SystemOps: Send + Sync {
    /// Queue a fixed unit without waiting for the job to finish.
    fn start_unit(&self, unit: &str) -> Result<()>;
    fn unit_enabled(&self, unit: &str) -> bool;
    /// Run the fixed automation helper for `host`.
    fn set_automation(&self, host: &str, enabled: bool) -> Result<()>;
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

    fn set_automation(&self, host: &str, enabled: bool) -> Result<()> {
        validate_id("host", host)?;
        let status = Command::new("/usr/lib/boxup/setup-automation")
            .args([host, if enabled { "enable" } else { "disable" }])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        ensure!(
            status.success(),
            "automation helper rejected the requested state"
        );
        Ok(())
    }
}
