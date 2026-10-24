//! Administrator broker. Started through Polkit `auth_admin` or as an SSH
//! forced command; see `boxup::broker` and docs/PROTOCOL.md.

use std::path::PathBuf;

use anyhow::{Result, ensure};
use boxup::broker::{
    Broker, BrokerScope, Systemd, bind_admin_restore_home, failure_response,
    invalid_request_response, read_request, validate_profile_path, write_response,
};
use boxup::ui::{UiEnvelope, UiRequest, validate_request};
use boxup::{BorgBackend, Config};
use clap::Parser;
use nix::unistd::{Uid, User};

const LOG_IDENTIFIER: &str = "boxup-remote";

#[derive(Parser)]
#[command(name = "boxup-remote", version, about = "Restricted Boxup UI broker")]
struct Cli {
    #[arg(long, value_name = "FILE")]
    config: PathBuf,
    #[arg(long, value_name = "DIRECTORY")]
    restore_home: PathBuf,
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
    ensure!(Uid::effective().is_root(), "boxup-remote must run as root");
    validate_request(&request)?;
    let config_path = validate_profile_path(&cli.config)?;
    let config = Config::load(&config_path)?;
    config.validate_system_profile(&config_path)?;
    // pkexec sets the authenticated caller, whose client chose
    // `--restore-home`: it must be that caller's passwd home. An SSH forced
    // command has no caller, keeps its fixed home and records root.
    let (restore_home, requested_by) = bind_admin_restore_home(
        &cli.restore_home,
        std::env::var_os("PKEXEC_UID").as_deref(),
        |uid| Ok(User::from_uid(Uid::from_raw(uid))?.map(|user| user.dir)),
    )?;
    let scope = BrokerScope::Admin {
        restore_home,
        requested_by,
    };
    Broker::new(&config, scope, &Systemd)
        .handle(&BorgBackend::new(&config), request)
        .await
}
