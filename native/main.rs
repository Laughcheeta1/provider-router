//! Native Provider Router executable entry point.

mod infrastructure;
mod presentation;

use std::{io::IsTerminal, path::PathBuf};

use anyhow::{Result, ensure};
use clap::Parser;
use provider_router::{application, domain};

use infrastructure::{documents, inference::LocalInference, profile::Profile, supervisor};
use presentation::{cli as commands, http, terminal};

#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Cli {
    /// Store settings and credentials in a dedicated account-private directory.
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    /// Stop Provider Router, remove its startup registration, and uninstall this executable.
    #[arg(long)]
    uninstall: bool,
    /// Also remove Provider Router data from the selected profile.
    #[arg(long, requires = "uninstall")]
    delete_user_data: bool,
    #[command(subcommand)]
    command: Option<commands::Command>,
}

fn main() -> Result<()> {
    if std::env::args_os().len() == 2
        && std::env::args_os()
            .nth(1)
            .is_some_and(|arg| arg == "--document-worker")
    {
        return documents::worker();
    }
    application()
}

#[tokio::main]
async fn application() -> Result<()> {
    let cli = Cli::parse();
    ensure!(
        !cli.uninstall || cli.command.is_none(),
        "--uninstall cannot be combined with a subcommand."
    );
    if cli.command.is_none() && !cli.uninstall {
        ensure!(
            std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
            "Open provider-router in an interactive terminal, or run provider-router --help."
        );
    }

    let profile_dir = Profile::directory(
        cli.data_dir
            .or_else(|| std::env::var_os("PROVIDER_ROUTER_DATA_DIR").map(PathBuf::from)),
    )?;
    if cli.uninstall {
        return infrastructure::installer::uninstall_app(profile_dir, cli.delete_user_data).await;
    }
    // The Windows package uninstaller may run after the public command has removed the profile.
    if matches!(cli.command, Some(commands::Command::InternalUninstall))
        && !profile_dir.join("router.json").try_exists()?
    {
        return Ok(());
    }
    let profile = Profile::open(Some(profile_dir))?;
    if !matches!(
        &cli.command,
        Some(
            commands::Command::Serve
                | commands::Command::InternalServe { .. }
                | commands::Command::InternalWorker
                | commands::Command::InternalHandoff
                | commands::Command::InternalInstall { .. }
                | commands::Command::InternalUninstall
        )
    ) {
        supervisor::forward_cli(&profile).await?;
    }
    match cli.command {
        Some(commands::Command::InternalWorker) => {
            supervisor::serve_worker(|shutdown| {
                http::router(LocalInference::new(profile, shutdown.clone()), shutdown)
            })
            .await
        }
        Some(command) => commands::execute(profile, command).await,
        None => terminal::run(profile, infrastructure::provider::Catalog::new()?).await,
    }
}
