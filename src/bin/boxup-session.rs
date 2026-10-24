//! Passwordless desktop-session broker. Polkit starts it as root for the
//! active local session without authentication; it serves only the profile's
//! administrator-provisioned desktop user and confines every restore to that
//! user's own home. See `boxup::broker` and docs/PROTOCOL.md.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use boxup::broker::{
    Broker, BrokerScope, SESSION_LOCK_DIR, SUDOERS_DIR, SessionRequestLock, Systemd,
    authorize_desktop_user, bind_session_home, failure_response, invalid_request_response,
    parse_pkexec_uid, read_request, validate_profile_path, write_response,
};
use boxup::ui::{UiEnvelope, UiRequest, validate_request};
use boxup::{BorgBackend, Config};
use clap::Parser;
use nix::unistd::{Uid, User};

const LOG_IDENTIFIER: &str = "boxup-session";

#[derive(Parser)]
#[command(
    name = "boxup-session",
    version,
    about = "Boxup desktop-session broker confined to the caller's home"
)]
struct Cli {
    #[arg(long, value_name = "FILE")]
    config: PathBuf,
}

#[tokio::main(worker_threads = 2)]
async fn main() {
    let cli = Cli::parse();
    let response = match read_request(std::io::stdin()) {
        Ok(request) => {
            let request_id = request.request_id.clone();
            let action = request.action.name();
            match handle(&cli, request).await {
                Ok(response) => response,
                Err(error) => failure_response(LOG_IDENTIFIER, &request_id, action, &error),
            }
        }
        Err(error) => invalid_request_response(&error),
    };
    write_response(&response);
}

async fn handle(cli: &Cli, request: UiRequest) -> Result<UiEnvelope> {
    ensure!(
        Uid::effective().is_root(),
        "boxup-session must run as root through pkexec"
    );
    validate_request(&request)?;
    let config_path = validate_profile_path(&cli.config)?;
    let config = Config::load(&config_path)?;
    config.validate_system_profile(&config_path)?;
    let profile = config_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .context("profile filename is not UTF-8")?;
    ensure!(
        profile == config.host.id,
        "profile filename must equal host.id"
    );

    // pkexec is the only trust anchor for the caller; root itself is refused
    // so an administrator always uses the administrator broker.
    let uid = parse_pkexec_uid(std::env::var_os("PKEXEC_UID").as_deref())
        .filter(|uid| *uid != 0)
        .context("boxup-session requires a non-root PKEXEC_UID")?;
    authorize_desktop_user(Path::new(SUDOERS_DIR), profile, uid, 0)?;
    // One repository request per desktop user at a time, held until the
    // response is ready; a concurrent one is answered with `busy`. Cached
    // reads stay concurrent so a panel can refresh while a restore runs.
    let _request_lock = request
        .action
        .uses_repository()
        .then(|| SessionRequestLock::acquire(Path::new(SESSION_LOCK_DIR), uid, 0))
        .transpose()?;
    let user = User::from_uid(Uid::from_raw(uid))?.context("the calling user does not exist")?;
    let home = bind_session_home(&user.dir, uid)?;

    let scope = BrokerScope::Session { home, uid };
    Broker::new(&config, scope, &Systemd)
        .handle(&BorgBackend::new(&config), request)
        .await
}
