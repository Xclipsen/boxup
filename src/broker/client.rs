//! Invoke an installed broker: argv only, one JSON request on stdin and one
//! protocol envelope on stdout.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::ui::{UI_PROTOCOL_VERSION, UiEnvelope};

pub const SESSION_BROKER: &str = "/usr/lib/boxup/boxup-session";
pub const ADMIN_BROKER: &str = "/usr/lib/boxup/boxup-remote";
const PKEXEC: &str = "/usr/bin/pkexec";
const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerKind {
    /// Passwordless, confined to the caller's home.
    Session,
    /// Administrator authentication, bound to `restore_home`.
    Admin,
}

/// A broker refused or failed a request. `code` is the protocol error code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message} ({code})")]
pub struct BrokerFailure {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerCommand {
    pub kind: BrokerKind,
    pub profile: PathBuf,
    /// Bound restore home of the administrator broker.
    pub restore_home: PathBuf,
    /// Start through pkexec; false when the caller already is root.
    pub elevate: bool,
}

impl BrokerCommand {
    pub fn argv(&self) -> Vec<OsString> {
        let mut argv = Vec::new();
        if self.elevate {
            argv.push(OsString::from(PKEXEC));
        }
        match self.kind {
            BrokerKind::Session => {
                argv.push(SESSION_BROKER.into());
                argv.push("--config".into());
                argv.push(self.profile.clone().into());
            }
            BrokerKind::Admin => {
                argv.push(ADMIN_BROKER.into());
                argv.push("--config".into());
                argv.push(self.profile.clone().into());
                argv.push("--restore-home".into());
                argv.push(self.restore_home.clone().into());
            }
        }
        argv
    }

    /// Send `action` (an object with an `action` field) and return the
    /// response data, or a [`BrokerFailure`] for an error envelope.
    pub async fn call(&self, action: Value) -> Result<Value> {
        let request_id = new_request_id();
        let request = request_bytes(&request_id, action)?;
        let argv = self.argv();
        let mut child = Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .context("failed to start the Boxup broker")?;
        let mut stdin = child.stdin.take().context("broker stdin is unavailable")?;
        stdin.write_all(&request).await?;
        stdin.shutdown().await?;
        drop(stdin);
        let output = child
            .wait_with_output()
            .await
            .context("failed to wait for the Boxup broker")?;
        if output.stdout.iter().all(u8::is_ascii_whitespace) {
            match output.status.code() {
                Some(126) => bail!("authentication was dismissed or not authorized"),
                Some(127) => bail!("authentication failed or the broker could not be started"),
                _ => bail!("the Boxup broker returned no response"),
            }
        }
        parse_response(&output.stdout, &request_id)
    }
}

/// Short IDs keep generated restore directory names within their limits.
pub fn new_request_id() -> String {
    let nanos = crate::domain::utc_now().timestamp_subsec_nanos();
    format!("cli-{:x}{:x}", std::process::id(), nanos)
}

/// Add the protocol version and request ID to an action object.
pub fn request_bytes(request_id: &str, action: Value) -> Result<Vec<u8>> {
    let Value::Object(mut fields) = action else {
        bail!("broker action must be a JSON object");
    };
    ensure!(
        fields.get("action").is_some_and(Value::is_string),
        "broker action has no action name"
    );
    fields.insert("protocol".into(), UI_PROTOCOL_VERSION.into());
    fields.insert("request_id".into(), request_id.into());
    Ok(serde_json::to_vec(&Value::Object(fields))?)
}

pub fn parse_response(output: &[u8], request_id: &str) -> Result<Value> {
    ensure!(
        output.len() <= MAX_RESPONSE_BYTES,
        "the Boxup broker response is too large"
    );
    let envelope: UiEnvelope =
        serde_json::from_slice(output).context("the Boxup broker returned invalid JSON")?;
    ensure!(
        envelope.protocol == UI_PROTOCOL_VERSION,
        "the Boxup broker uses an incompatible protocol"
    );
    if let Some(error) = envelope.error.filter(|_| !envelope.ok) {
        return Err(BrokerFailure {
            code: error.code,
            message: error.message,
        }
        .into());
    }
    ensure!(
        envelope.ok,
        "the Boxup broker reported an unspecified failure"
    );
    // Parse failures are answered with request ID "invalid"; anything else
    // must echo our request.
    ensure!(
        envelope.request_id == request_id,
        "the Boxup broker answered another request"
    );
    envelope.data.context("the Boxup broker returned no data")
}

/// The protocol error code of a broker failure, if `error` is one.
pub fn failure_code(error: &anyhow::Error) -> Option<&str> {
    error
        .downcast_ref::<BrokerFailure>()
        .map(|failure| failure.code.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_and_admin_brokers_use_fixed_argv_without_a_shell() {
        let session = BrokerCommand {
            kind: BrokerKind::Session,
            profile: "/etc/boxup/desktop.toml".into(),
            restore_home: "/home/alice".into(),
            elevate: true,
        };
        assert_eq!(
            session.argv(),
            [
                "/usr/bin/pkexec",
                "/usr/lib/boxup/boxup-session",
                "--config",
                "/etc/boxup/desktop.toml"
            ]
            .map(OsString::from)
        );
        let admin = BrokerCommand {
            kind: BrokerKind::Admin,
            elevate: false,
            ..session
        };
        assert_eq!(
            admin.argv(),
            [
                "/usr/lib/boxup/boxup-remote",
                "--config",
                "/etc/boxup/desktop.toml",
                "--restore-home",
                "/home/alice"
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn requests_carry_protocol_and_a_valid_request_id() {
        let id = new_request_id();
        assert!(crate::config::validate_id("request", &id).is_ok());
        assert!(id.len() <= 39, "restore directory names must stay short");
        let bytes = request_bytes(&id, json!({"action": "restores"})).unwrap();
        let request: crate::ui::UiRequest = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(request.protocol, UI_PROTOCOL_VERSION);
        assert_eq!(request.request_id, id);
        assert!(request_bytes(&id, json!(["restores"])).is_err());
        assert!(request_bytes(&id, json!({"id": "x"})).is_err());
    }

    #[test]
    fn responses_are_matched_and_errors_keep_their_code() {
        let ok = json!({"protocol": 1, "request_id": "cli-1", "ok": true, "data": {"x": 1}});
        assert_eq!(
            parse_response(ok.to_string().as_bytes(), "cli-1").unwrap(),
            json!({"x": 1})
        );
        assert!(parse_response(ok.to_string().as_bytes(), "cli-2").is_err());
        let refused = json!({"protocol": 1, "request_id": "cli-1", "ok": false,
            "error": {"code": "admin_required", "message": "needs admin"}});
        let error = parse_response(refused.to_string().as_bytes(), "cli-1").unwrap_err();
        assert_eq!(failure_code(&error), Some("admin_required"));
        let future = json!({"protocol": 2, "request_id": "cli-1", "ok": true, "data": {}});
        assert!(parse_response(future.to_string().as_bytes(), "cli-1").is_err());
        assert!(parse_response(b"not json", "cli-1").is_err());
    }
}
