use std::error::Error;
use std::fmt::{Display, Formatter};
use std::io::IsTerminal;
use std::sync::LazyLock;
use std::time::Duration;

use clap::{Parser, Subcommand};
use client::{
    AttachMode, CliTarget, ensure_service_waiting_for_secret, provision_service_secret,
    run_account_login_url_command, run_attach_command, run_auto_command, run_reset_command,
    run_secret_path_command, run_start_command, run_status_command, run_stop_command,
};
use playit_agent_core::agent_control::platform::current_platform;
use playit_agent_core::agent_control::version::{help_register_version, register_platform};
use rand::Rng;
use service::ServiceManagerMode;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

use playit_agent_core::agent_control::errors::SetupError;
use playit_agent_core::utils::now_milli;
use playit_api_client::http_client::HttpClientError;
use playit_api_client::{PlayitApi, api::*};
use playitd::VersionDetails;

use crate::signal_handle::get_signal_handle;
use crate::ui::{ConsoleUi, UISettings};

pub static API_BASE: LazyLock<String> =
    LazyLock::new(|| dotenv::var("API_BASE").unwrap_or("https://api.playit.gg".to_string()));

mod client;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "windows")]
mod portable;
mod service;
pub mod signal_handle;
pub mod ui;
pub mod util;

#[derive(Parser)]
#[command(name = "playit-cli")]
struct Cli {
    /// Prints logs to stdout
    #[arg(short = 's', long)]
    stdout: bool,

    /// Override the IPC socket or named pipe used to reach playitd
    #[arg(long)]
    socket_path: Option<String>,

    #[cfg(target_os = "linux")]
    #[arg(long, conflicts_with = "openrc")]
    systemd: bool,

    #[cfg(target_os = "linux")]
    #[arg(long, conflicts_with = "systemd")]
    openrc: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Print version information
    Version,

    /// Attach to a running playitd service
    Attach {
        /// Print logs to stdout instead of using TUI
        #[arg(short = 's', long)]
        stdout: bool,
    },

    /// Start the installed playitd service
    Start,

    /// Stop the installed playitd service
    Stop,

    /// Show the status of the installed playitd service
    Status,

    /// Stop the background service and remove it from login items. Keeps the secret key
    #[cfg(target_os = "macos")]
    Uninstall,

    /// Removes the secret key on your system so the playit agent can be set up again
    Reset,

    /// Shows the file path where the playit secret can be found
    SecretPath,

    /// Link playit to your account with a code from https://playit.gg/account/agents/link
    Setup {
        /// The code shown on playit.gg. Asked for when left out
        code: Option<String>,
    },

    /// Account management commands
    Account {
        #[command(subcommand)]
        command: AccountCommands,
    },

    /// Setting up a new playit agent
    #[command(
        about = "Setting up a new playit agent",
        long_about = "Provides a URL that can be visited to claim the agent and generate a secret key"
    )]
    Claim {
        #[command(subcommand)]
        command: ClaimCommands,
    },
}

#[derive(Subcommand)]
enum AccountCommands {
    /// Generates a link to allow user to login
    LoginUrl,
}

#[derive(Subcommand)]
enum ClaimCommands {
    /// Generates a random claim code
    Generate,

    /// Print a claim URL given the code and options
    Url {
        /// Claim code
        claim_code: String,

        /// Name for the agent
        #[arg(long, default_value = "from-cli")]
        name: String,

        /// The agent type
        #[arg(long, default_value = "self-managed")]
        r#type: String,
    },

    /// Exchanges the claim for the secret key
    Exchange {
        /// Claim code (see "claim generate")
        claim_code: String,

        /// Number of seconds to wait (0=infinite)
        #[arg(long, default_value = "0")]
        wait: u32,
    },
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run_cli().await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error}");
            pause_before_closing_console();
            std::process::ExitCode::FAILURE
        }
    }
}

/// Windows closes a console it created for us (Start menu, tray, double-click) the moment
/// we exit, so errors would vanish before anyone can read them.
fn pause_before_closing_console() {
    #[cfg(target_os = "windows")]
    if playitd::windows::owns_console_window() {
        eprintln!();
        eprintln!("Press Enter to close this window.");
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
    }
}

async fn run_cli() -> Result<std::process::ExitCode, CliError> {
    let cli = Cli::parse();

    /* register docker */
    {
        let platform = current_platform();

        register_platform(platform);

        help_register_version(
            env!("CARGO_PKG_VERSION"),
            "308943e8-faef-4835-a2ba-270351f72aa3",
        );
    }

    let target = CliTarget::from_socket_path(cli.socket_path.clone());
    let service_manager = service_manager_mode(&cli);
    let attach_stdout = matches!(&cli.command, Some(Commands::Attach { stdout: true, .. }));
    let stdout_mode = cli.stdout || attach_stdout;
    let attach_mode = if stdout_mode {
        AttachMode::Stdout
    } else {
        AttachMode::Interactive
    };

    let _guard = if stdout_mode {
        Some(init_stdout_tracing())
    } else {
        None
    };

    let mut console = ConsoleUi::new(UISettings { auto_answer: None });

    match cli.command {
        None => {
            run_auto_command(&mut console, &target, attach_mode, service_manager).await?;
        }
        Some(Commands::Attach { stdout }) => {
            let attach_mode = if cli.stdout || stdout {
                AttachMode::Stdout
            } else {
                AttachMode::Interactive
            };
            run_attach_command(&target, attach_mode).await?;
        }
        Some(Commands::Start) => {
            run_start_command(&mut console, &target, service_manager).await?;
        }
        Some(Commands::Stop) => {
            run_stop_command(&target, service_manager).await?;
        }
        Some(Commands::Status) => {
            run_status_command(&target).await?;
        }
        Some(Commands::Version) => println!("{}", env!("CARGO_PKG_VERSION")),
        Some(Commands::Setup { code }) => {
            run_setup_flow(&mut console, &target, service_manager, code).await?;
        }
        #[cfg(target_os = "macos")]
        Some(Commands::Uninstall) => {
            playitd::macos::uninstall_launch_agent().map_err(|error| {
                CliError::ServiceError(format!("Failed to uninstall the service: {error}"))
            })?;
            println!("Removed the playit background service.");
            let secret_path = playitd::macos_launch_agent_secret_path();
            if secret_path.exists() {
                println!("Your secret key is still in {}", secret_path.display());
            }
        }
        Some(Commands::Reset) => {
            run_reset_command(&target).await?;
        }
        Some(Commands::SecretPath) => {
            run_secret_path_command(&target).await?;
        }
        Some(Commands::Account { ref command }) => match command {
            AccountCommands::LoginUrl => {
                run_account_login_url_command(&target).await?;
            }
        },
        Some(Commands::Claim { command }) => match command {
            ClaimCommands::Generate => {
                console.write_screen(claim_generate()).await;
            }
            ClaimCommands::Url { claim_code, .. } => {
                console
                    .write_screen(claim_url(&claim_code)?.to_string())
                    .await;
            }
            ClaimCommands::Exchange { claim_code, wait } => {
                let secret_key =
                    claim_exchange(&mut console, &claim_code, ClaimAgentType::SelfManaged, wait)
                        .await?;
                console.write_screen(secret_key).await;
            }
        },
    }

    Ok(std::process::ExitCode::SUCCESS)
}

#[cfg(target_os = "linux")]
fn service_manager_mode(cli: &Cli) -> ServiceManagerMode {
    match (cli.systemd, cli.openrc) {
        (true, false) => ServiceManagerMode::Systemd,
        (false, true) => ServiceManagerMode::OpenRc,
        (false, false) => ServiceManagerMode::None,
        (true, true) => unreachable!("clap conflicts_with prevents this"),
    }
}

#[cfg(target_os = "windows")]
fn service_manager_mode(_cli: &Cli) -> ServiceManagerMode {
    ServiceManagerMode::WindowsService
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn service_manager_mode(_cli: &Cli) -> ServiceManagerMode {
    ServiceManagerMode::Native
}

fn init_stdout_tracing() -> tracing_appender::non_blocking::WorkerGuard {
    let log_filter =
        EnvFilter::try_from_env("PLAYIT_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let (non_blocking, guard) = tracing_appender::non_blocking(std::io::stdout());
    tracing_subscriber::fmt()
        .with_ansi(current_platform() == Platform::Linux)
        .with_writer(non_blocking)
        .with_env_filter(log_filter)
        .init();
    guard
}

pub async fn run_setup_flow(
    console: &mut ConsoleUi,
    target: &CliTarget,
    service_manager: ServiceManagerMode,
    code: Option<String>,
) -> Result<(), CliError> {
    ensure_service_waiting_for_secret(console, target, service_manager).await?;

    let key = link_agent(console, code, std::io::stdin().is_terminal()).await?;
    provision_service_secret(console, target, &key, service_manager).await?;

    console
        .write_screen("playit setup is complete. The background service is ready.")
        .await;
    Ok(())
}

const LINK_PAGE_URL: &str = "https://playit.gg/account/agents/link";
const ENTER_CODE_PROMPT: &str = "Enter the code from playit.gg: ";

/// Trades a link code for a secret key, then waits for the user to approve it in the
/// browser. The key does not authenticate until then.
async fn link_agent(
    console: &mut ConsoleUi,
    code: Option<String>,
    interactive: bool,
) -> Result<String, CliError> {
    let mut code = code.filter(|code| !code.is_empty());
    if code.is_none() {
        if !interactive {
            return Err(CliError::LinkCodeMissing);
        }
        console
            .write_screen(format!("Get a setup code at:\n{LINK_PAGE_URL}"))
            .await;
        open_in_browser(LINK_PAGE_URL);
    }

    let version = VersionDetails::from_cargo_package().map_err(CliError::ServiceError)?;
    let api = PlayitApi::create(API_BASE.to_string(), None);
    let mut prompt = ENTER_CODE_PROMPT.to_string();

    let linked = loop {
        let code = match code.take() {
            Some(code) => code,
            None => console.read_line(prompt.clone()).await?,
        };
        if code.is_empty() {
            continue;
        }

        let request = version
            .link_submit_request(code)
            .map_err(CliError::ServiceError)?;
        match api.v1_agents_link_submit(request).await {
            Ok(linked) => break linked,
            Err(ApiError::Fail(error)) => {
                let message = refused_link_code_message(error, interactive)?;
                prompt = format!("{message}\n{ENTER_CODE_PROMPT}");
            }
            Err(error) => return Err(error.into()),
        }
    };

    console
        .write_screen(format!(
            "Approve this program in your browser:\n{}",
            linked.approval_url
        ))
        .await;
    open_in_browser(&linked.approval_url);

    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;

        let status = api
            .v1_agents_link_status(ReqAgentsLinkStatusV1 {
                agent_secret_key: linked.agent_secret_key.clone(),
            })
            .await;
        match status {
            Ok(response) => match response.status {
                AgentLinkStatus::Pending => {}
                AgentLinkStatus::Approved => return Ok(linked.agent_secret_key),
                AgentLinkStatus::Rejected => return Err(CliError::AgentLinkRejected),
                AgentLinkStatus::Expired => return Err(CliError::AgentLinkExpired),
            },
            Err(ApiError::Fail(AgentLinkStatusError::AgentNotFound)) => {
                return Err(CliError::AgentLinkRemoved);
            }
            // Approval can take hours, so errors are retried until the status is final.
            Err(_) => {}
        }
    }
}

/// What to show before asking for another code, or the error that ends setup when a new code
/// cannot help or there is no terminal to ask at.
fn refused_link_code_message(
    error: AgentLinkSubmitError,
    interactive: bool,
) -> Result<String, CliError> {
    let message = match error {
        AgentLinkSubmitError::CodeNotFound => {
            "That code was not found. Check it and try again.".to_string()
        }
        AgentLinkSubmitError::CodeExpired => {
            format!("That code has expired. Get a new one at {LINK_PAGE_URL}")
        }
        AgentLinkSubmitError::CodeAlreadyUsed => {
            format!("That code was already used. Get a new one at {LINK_PAGE_URL}")
        }
        AgentLinkSubmitError::AgentVersionNotFound => {
            return Err(CliError::AgentVersionNotRegistered);
        }
    };
    if !interactive {
        return Err(CliError::LinkCodeRefused(message));
    }
    Ok(message)
}

fn open_in_browser(url: &str) {
    #[cfg(target_os = "windows")]
    if let Err(error) = playitd::windows::open_url(url) {
        tracing::warn!(%error, "failed to open the link in the browser");
    }

    #[cfg(target_os = "macos")]
    if let Err(error) = std::process::Command::new("open").arg(url).status() {
        tracing::warn!(%error, "failed to open the link in the browser");
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let _ = url;
}

pub fn claim_generate() -> String {
    let mut buffer = [0u8; 5];
    rand::rng().fill(&mut buffer);
    hex::encode(&buffer)
}

pub fn claim_url(code: &str) -> Result<String, CliError> {
    if hex::decode(code).is_err() {
        return Err(CliError::InvalidClaimCode);
    }

    Ok(format!("https://playit.gg/claim/{}", code,))
}

pub async fn claim_exchange(
    console: &mut ConsoleUi,
    claim_code: &str,
    agent_type: ClaimAgentType,
    wait_sec: u32,
) -> Result<String, CliError> {
    let api = PlayitApi::create(API_BASE.to_string(), None);

    let end_at = if wait_sec == 0 {
        u64::MAX
    } else {
        now_milli() + (wait_sec as u64) * 1000
    };

    {
        let _close_guard = get_signal_handle().close_guard();
        let mut last_message = "Preparing setup...".to_string();

        loop {
            let setup_res = api
                .claim_setup(ReqClaimSetup {
                    code: claim_code.to_string(),
                    agent_type,
                    version: format!("playit {}", env!("CARGO_PKG_VERSION")),
                })
                .await;

            let setup = match setup_res {
                Ok(v) => v,
                Err(error) => {
                    tracing::error!(?error, "Failed loading claim setup");
                    console
                        .write_screen(format!("{}\n\nError: {:?}", last_message, error))
                        .await;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };

            last_message = match setup {
                ClaimSetupResponse::WaitingForUserVisit => {
                    format!(
                        "Open this link to finish setting up playit:\n{}",
                        claim_url(claim_code)?
                    )
                }
                ClaimSetupResponse::WaitingForUser => {
                    format!(
                        "Approve this program in your browser:\n{}",
                        claim_url(claim_code)?
                    )
                }
                ClaimSetupResponse::UserAccepted => {
                    console
                        .write_screen("Program approved. Finishing setup...")
                        .await;
                    break;
                }
                ClaimSetupResponse::UserRejected => {
                    console
                        .write_screen("Setup was not approved in the browser.")
                        .await;
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    return Err(CliError::AgentClaimRejected);
                }
            };

            console.write_screen(&last_message).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    let secret_key = loop {
        match api
            .claim_exchange(ReqClaimExchange {
                code: claim_code.to_string(),
            })
            .await
        {
            Ok(res) => break res.secret_key,
            Err(ApiError::Fail(status)) => {
                let msg = format!(
                    "Waiting for claim code \"{}\" to be approved: {:?}",
                    claim_code, status
                );
                console.write_screen(msg).await;
            }
            Err(error) => return Err(error.into()),
        };

        if now_milli() > end_at {
            console
                .write_screen("Setup timed out before the program was approved.")
                .await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            return Err(CliError::TimedOut);
        }

        tokio::time::sleep(Duration::from_secs(2)).await;
    };

    Ok(secret_key)
}

#[derive(Debug)]
pub enum CliError {
    InvalidClaimCode,
    NotImplemented,
    MissingSecret,
    MalformedSecret,
    InvalidSecret,
    RenderError(std::io::Error),
    SecretFileLoadError,
    SecretFileWriteError(std::io::Error),
    SecretFilePathMissing,
    InvalidPortType,
    InvalidPortCount,
    InvalidMappingOverride,
    AgentClaimRejected,
    LinkCodeMissing,
    LinkCodeRefused(String),
    AgentVersionNotRegistered,
    AgentLinkRejected,
    AgentLinkExpired,
    AgentLinkRemoved,
    InvalidConfigFile,
    TunnelNotFound(Uuid),
    TimedOut,
    AnswerNotProvided,
    TunnelOverwrittenAlready(Uuid),
    ResourceNotFoundAfterCreate(Uuid),
    RequestError(HttpClientError),
    ApiError(ApiResponseError),
    ApiFail(String),
    TunnelSetupError(SetupError),
    ServiceError(String),
    IpcError(String),
}

impl Error for CliError {}

impl Display for CliError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ServiceError(message)
            | Self::IpcError(message)
            | Self::ApiFail(message)
            | Self::LinkCodeRefused(message) => write!(f, "{message}"),
            Self::LinkCodeMissing => write!(
                f,
                "Get a setup code at {LINK_PAGE_URL}, then run `playit setup <CODE>`."
            ),
            Self::AgentVersionNotRegistered => write!(
                f,
                "This version of playit is not registered with playit.gg. Update playit, then run setup again."
            ),
            Self::AgentLinkRejected => write!(f, "Setup was not approved in the browser."),
            Self::AgentLinkExpired => write!(
                f,
                "Setup was not approved within 24 hours. Get a new code at {LINK_PAGE_URL}, then run setup again."
            ),
            Self::AgentLinkRemoved => write!(
                f,
                "This program was removed from your playit account before it was approved. Run setup again."
            ),
            _ => write!(f, "{:?}", self),
        }
    }
}

impl<F: serde::Serialize> From<ApiError<F, HttpClientError>> for CliError {
    fn from(e: ApiError<F, HttpClientError>) -> Self {
        match e {
            ApiError::ApiError(e) => CliError::ApiError(e),
            ApiError::ClientError(e) => CliError::RequestError(e),
            ApiError::Fail(fail) => CliError::ApiFail(serde_json::to_string(&fail).unwrap()),
        }
    }
}

impl From<ApiErrorNoFail<HttpClientError>> for CliError {
    fn from(e: ApiErrorNoFail<HttpClientError>) -> Self {
        match e {
            ApiErrorNoFail::ApiError(e) => CliError::ApiError(e),
            ApiErrorNoFail::ClientError(e) => CliError::RequestError(e),
        }
    }
}

impl From<SetupError> for CliError {
    fn from(e: SetupError) -> Self {
        CliError::TunnelSetupError(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_service_manager_mode_defaults_to_none() {
        let cli = Cli::try_parse_from(["playit-cli"]).unwrap();

        assert_eq!(service_manager_mode(&cli), ServiceManagerMode::None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_service_manager_mode_accepts_systemd() {
        let cli = Cli::try_parse_from(["playit-cli", "--systemd"]).unwrap();

        assert_eq!(service_manager_mode(&cli), ServiceManagerMode::Systemd);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_service_manager_mode_accepts_openrc() {
        let cli = Cli::try_parse_from(["playit-cli", "--openrc"]).unwrap();

        assert_eq!(service_manager_mode(&cli), ServiceManagerMode::OpenRc);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_service_manager_flags_conflict() {
        let error = match Cli::try_parse_from(["playit-cli", "--systemd", "--openrc"]) {
            Ok(_) => panic!("expected --systemd and --openrc to conflict"),
            Err(error) => error,
        };

        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn refused_link_code_asks_again_only_when_a_new_code_can_help() {
        use AgentLinkSubmitError::*;

        // At a terminal, a code problem asks for another code.
        for error in [CodeNotFound, CodeExpired, CodeAlreadyUsed] {
            assert!(refused_link_code_message(error, true).is_ok(), "{error:?}");
        }

        // Without a terminal, every refusal ends setup with the message.
        for error in [CodeNotFound, CodeExpired, CodeAlreadyUsed] {
            assert!(
                matches!(
                    refused_link_code_message(error, false),
                    Err(CliError::LinkCodeRefused(_))
                ),
                "{error:?}"
            );
        }

        // An unregistered version needs an update, not a new code.
        for interactive in [true, false] {
            assert!(matches!(
                refused_link_code_message(AgentVersionNotFound, interactive),
                Err(CliError::AgentVersionNotRegistered)
            ));
        }
    }

    #[tokio::test]
    async fn setup_without_a_code_or_terminal_explains_how_to_pass_one() {
        let mut console = ConsoleUi::new(UISettings { auto_answer: None });

        for code in [None, Some(String::new())] {
            let error = link_agent(&mut console, code, false).await.unwrap_err();
            assert_eq!(
                error.to_string(),
                "Get a setup code at https://playit.gg/account/agents/link, then run `playit setup <CODE>`."
            );
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_service_manager_mode_uses_windows_service() {
        let cli = Cli::try_parse_from(["playit-cli"]).unwrap();

        assert_eq!(
            service_manager_mode(&cli),
            ServiceManagerMode::WindowsService
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_does_not_accept_linux_service_manager_flags() {
        assert!(Cli::try_parse_from(["playit-cli", "--systemd"]).is_err());
        assert!(Cli::try_parse_from(["playit-cli", "--openrc"]).is_err());
    }
}
