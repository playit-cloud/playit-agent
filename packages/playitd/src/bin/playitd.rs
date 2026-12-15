#![cfg_attr(target_os = "windows", windows_subsystem = "console")]

use std::path::PathBuf;

use clap::{CommandFactory, Parser};
use playitd::{
    DaemonOptions, IpcMode, VersionDetails, default_secret_path, load_version_overrides,
};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(name = "playitd")]
struct Cli {
    /// Inline secret key for the daemon
    #[arg(long, conflicts_with = "secret_path")]
    secret: Option<String>,

    /// Path to the daemon secret file
    #[arg(long, conflicts_with = "secret")]
    secret_path: Option<PathBuf>,

    /// How clients connect to the daemon
    #[arg(long, value_enum, default_value_t = IpcMode::Socket)]
    ipc: IpcMode,

    /// Override the IPC socket or named pipe path
    #[arg(long)]
    socket_path: Option<String>,

    /// Path to write daemon logs to
    #[arg(short = 'l', long)]
    log_path: Option<PathBuf>,

    /// Directory for TLS certificates of HTTPS tunnels that playit terminates (default:
    /// `certs` beside the secret file)
    #[arg(long)]
    cert_dir: Option<PathBuf>,

    /// Overrides platform registration to be docker
    #[arg(long)]
    platform_docker: bool,

    /// JSON or YAML file containing version overrides
    #[arg(long)]
    version_overrides: Option<PathBuf>,

    /// Run as the installed Windows service (used by the service control manager)
    #[cfg(target_os = "windows")]
    #[arg(long, hide = true)]
    windows_service: bool,
}

impl Cli {
    /// Parses the arguments and rejects option combinations clap cannot express.
    fn try_parse_args<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let cli = Self::try_parse_from(args)?;
        if cli.ipc == IpcMode::Stdio {
            if cli.socket_path.is_some() {
                return Err(Self::stdio_conflict("--socket-path"));
            }
            #[cfg(target_os = "windows")]
            if cli.windows_service {
                return Err(Self::stdio_conflict("--windows-service"));
            }
        }
        Ok(cli)
    }

    fn stdio_conflict(flag: &str) -> clap::Error {
        Self::command().error(
            clap::error::ErrorKind::ArgumentConflict,
            format!("--ipc stdio cannot be used with {flag}"),
        )
    }
}

fn main() -> std::process::ExitCode {
    let cli = Cli::try_parse_args(std::env::args_os()).unwrap_or_else(|error| error.exit());

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("playitd failed to start tokio: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };

    let version = match runtime.block_on(resolve_version(&cli)) {
        Ok(version) => version,
        Err(error) => {
            eprintln!("playitd version error: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };

    #[cfg(target_os = "windows")]
    if cli.windows_service {
        // The service host builds its own runtime on the service thread.
        drop(runtime);
        let options = playitd::windows::service_host::service_options(version);
        return match playitd::windows::service_host::run(options) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                std::process::ExitCode::FAILURE
            }
        };
    }

    let shutdown = CancellationToken::new();
    let options = DaemonOptions {
        secret: cli.secret.clone(),
        secret_path: if cli.secret.is_some() {
            None
        } else {
            Some(cli.secret_path.unwrap_or_else(default_secret_path))
        },
        ipc: cli.ipc,
        socket_path: cli.socket_path,
        log_path: cli.log_path,
        cert_dir: cli.cert_dir,
        platform_docker: cli.platform_docker,
        version,
        shutdown: Some(shutdown.clone()),
    };

    let result = runtime.block_on(async move {
        if let Err(error) = install_shutdown_handler(shutdown) {
            eprintln!("Could not install the shutdown signal handler: {error}");
            return std::process::ExitCode::FAILURE;
        }

        match playitd::run_daemon(options).await {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("playitd error: {error}");
                std::process::ExitCode::FAILURE
            }
        }
    });
    // DNS lookups can outlive cancellation when the network is unavailable.
    runtime.shutdown_timeout(std::time::Duration::from_secs(1));
    result
}

fn install_shutdown_handler(shutdown: CancellationToken) -> std::io::Result<()> {
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    tokio::spawn(async move {
        #[cfg(unix)]
        let signal = tokio::select! {
            result = tokio::signal::ctrl_c() => result.map(|_| "SIGINT"),
            _ = terminate.recv() => Ok("SIGTERM"),
        };
        #[cfg(not(unix))]
        let signal = tokio::signal::ctrl_c().await.map(|_| "Ctrl+C");

        match signal {
            Ok(signal) => tracing::info!(signal, "Received shutdown signal, shutting down"),
            Err(error) => tracing::error!(%error, "Shutdown signal handler failed"),
        }
        shutdown.cancel();
    });
    Ok(())
}

async fn resolve_version(cli: &Cli) -> Result<VersionDetails, String> {
    let mut version = VersionDetails::from_cargo_package()?;
    if let Some(path) = cli.version_overrides.as_deref() {
        version.apply_overrides(load_version_overrides(path).await?);
    }
    Ok(version)
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::error::ErrorKind;

    #[test]
    fn stdio_ipc_refuses_a_socket_path() {
        let error = Cli::try_parse_args(["playitd", "--ipc", "stdio", "--socket-path", "x.sock"])
            .err()
            .expect("--ipc stdio with --socket-path was accepted");
        assert_eq!(error.kind(), ErrorKind::ArgumentConflict);

        assert!(Cli::try_parse_args(["playitd", "--socket-path", "x.sock"]).is_ok());
        assert!(Cli::try_parse_args(["playitd", "--ipc", "stdio"]).is_ok());
    }
}
