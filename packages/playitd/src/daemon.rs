use std::future::Future;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::ipc_server::{IpcServer, SecretProvisionRequest, StateCache};
use crate::logging::{IpcBroadcastLayer, log_rate_limit_filter};
use playit_agent_core::agent_control::errors::{SetupError, TimeoutSource};
use playit_agent_core::agent_control::platform::current_platform;
use playit_agent_core::agent_control::version::{help_register_version, register_platform};
use playit_agent_core::network::origin_lookup::{OriginLookup, OriginResource, OriginTarget};
use playit_agent_core::network::tcp::tcp_settings::TcpSettings;
use playit_agent_core::network::udp::udp_settings::UdpSettings;
use playit_agent_core::playit_agent::{PlayitAgent, PlayitAgentSettings};
use playit_agent_core::stats::AgentStats;
use playit_agent_core::tls::{CertManager, CertStatus, CertStore};
use playit_agent_core::utils::now_milli;
use playit_api_client::PlayitApi;
use playit_api_client::api::{
    AccountStatus, ApiResponseError, AuthError, Platform, PortType, ProtoRegisterError,
};
use playit_ipc::ipc::{IpcError, get_default_socket_path, protocol_info};
use playit_ipc::model::{
    AccountStatus as ServiceAccountStatus, AgentLifecycle, AgentState, CertificateState,
    ConnectionStats, NoticeState, PendingTunnelState, ServiceError, ServiceErrorCode, ServicePhase,
    ServiceStatus, ServiceUpdate, TunnelPortType, TunnelState,
};
use serde::Deserialize;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::{Layer, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;

pub const DEFAULT_VARIANT_ID: &str = "308943e8-faef-4835-a2ba-270351f72aa3";
const AGENT_LIMIT_RETRY_INTERVAL: Duration = Duration::from_secs(30);
const RETRY_DELAYS_SECS: [u64; 5] = [5, 10, 20, 40, 60];
/// An agent that ran at least this long before stopping resets the retry backoff.
const HEALTHY_AGENT_RUN: Duration = Duration::from_secs(300);
/// Starting the agent makes HTTP calls without their own timeout; a stalled connection
/// must become a retryable failure rather than an endless "Connecting".
const AGENT_START_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(any(target_os = "windows", target_os = "macos"))]
const LOG_MAX_FILE_SIZE_BYTES: u64 = 5 * 1024 * 1024;
#[cfg(any(target_os = "windows", target_os = "macos"))]
const LOG_MAX_TOTAL_FILES: usize = 3;
#[cfg(any(target_os = "windows", target_os = "macos"))]
const LOG_MAX_ROTATED_FILES: usize = LOG_MAX_TOTAL_FILES - 1;

/// How local clients reach the daemon's IPC protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum IpcMode {
    /// A unix socket or Windows named pipe that any permitted local client can connect to.
    Socket,
    /// One client, the parent process, over stdin and stdout. The daemon stops when stdin closes.
    Stdio,
}

#[derive(Debug, Clone)]
pub struct DaemonOptions {
    pub secret: Option<String>,
    pub secret_path: Option<PathBuf>,
    pub ipc: IpcMode,
    /// Ignored when `ipc` is `IpcMode::Stdio`.
    pub socket_path: Option<String>,
    pub log_path: Option<PathBuf>,
    /// Where TLS certificates for HTTPS tunnels are stored. Defaults to `certs` beside the
    /// secret file.
    pub cert_dir: Option<PathBuf>,
    pub platform_docker: bool,
    pub version: VersionDetails,
    /// Cancelling this token shuts the daemon down. IPC stop requests cancel it too.
    pub shutdown: Option<CancellationToken>,
}

impl Default for DaemonOptions {
    fn default() -> Self {
        Self {
            secret: None,
            secret_path: Some(crate::paths::default_secret_path()),
            ipc: IpcMode::Socket,
            socket_path: None,
            log_path: None,
            cert_dir: None,
            platform_docker: false,
            version: VersionDetails::from_cargo_package()
                .expect("Cargo package version must be a valid semver triplet"),
            shutdown: None,
        }
    }
}

#[derive(Debug, Clone)]
enum SecretSource {
    Inline { secret: String },
    File { path: PathBuf },
}

#[derive(Debug, Clone)]
enum LoadedSecret {
    Ready(String),
    Missing,
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RunningSummary {
    tunnel_count: usize,
    pending_tunnel_count: usize,
    disabled_tunnel_count: usize,
    account_status: &'static str,
}

impl RunningSummary {
    fn from_state(state: &AgentState) -> Self {
        Self {
            tunnel_count: state.tunnels.len(),
            pending_tunnel_count: state.pending_tunnels.len(),
            disabled_tunnel_count: state
                .tunnels
                .iter()
                .filter(|tunnel| tunnel.is_disabled)
                .count(),
            account_status: service_account_status_label(&state.account_status),
        }
    }
}

#[derive(Debug, Clone)]
pub struct VersionDetails {
    pub variant_id: String,
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl VersionDetails {
    pub fn from_cargo_package() -> Result<Self, String> {
        Self::from_version_string(env!("CARGO_PKG_VERSION"), DEFAULT_VARIANT_ID)
    }

    pub fn from_version_string(version: &str, variant_id: &str) -> Result<Self, String> {
        let mut parts = version.split('-').next().unwrap_or(version).split('.');
        let major = parts
            .next()
            .ok_or_else(|| format!("missing major version in {version}"))
            .and_then(parse_version_part)?;
        let minor = parts
            .next()
            .ok_or_else(|| format!("missing minor version in {version}"))
            .and_then(parse_version_part)?;
        let patch = parts
            .next()
            .ok_or_else(|| format!("missing patch version in {version}"))
            .and_then(parse_version_part)?;

        Ok(Self {
            variant_id: variant_id.to_string(),
            major,
            minor,
            patch,
        })
    }

    pub fn apply_overrides(&mut self, overrides: VersionOverrideFile) {
        if let Some(variant_id) = overrides.variant_id {
            self.variant_id = variant_id;
        }
        if let Some(major) = overrides.major {
            self.major = major;
        }
        if let Some(minor) = overrides.minor {
            self.minor = minor;
        }
        if let Some(patch) = overrides.patch {
            self.patch = patch;
        }
    }

    pub fn version_string(&self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct VersionOverrideFile {
    pub variant_id: Option<String>,
    pub major: Option<u32>,
    pub minor: Option<u32>,
    pub patch: Option<u32>,
}

#[derive(Debug)]
pub enum DaemonError {
    Ipc(IpcError),
    SecretError(String),
    SetupError(String),
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ipc(e) => write!(f, "IPC error: {e}"),
            Self::SecretError(e) => write!(f, "Secret error: {e}"),
            Self::SetupError(e) => write!(f, "Setup error: {e}"),
        }
    }
}

impl std::error::Error for DaemonError {}

impl From<IpcError> for DaemonError {
    fn from(e: IpcError) -> Self {
        Self::Ipc(e)
    }
}

pub async fn load_version_overrides(path: &Path) -> Result<VersionOverrideFile, String> {
    let content = tokio::fs::read_to_string(path).await.map_err(|error| {
        format!(
            "Failed to read version override file {}: {error}",
            path.display()
        )
    })?;

    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("json") => serde_json::from_str(&content)
            .map_err(|error| format!("Invalid JSON in {}: {error}", path.display())),
        Some("yaml") | Some("yml") => serde_yml::from_str(&content)
            .map_err(|error| format!("Invalid YAML in {}: {error}", path.display())),
        _ => Err(format!(
            "Unsupported version override file format for {}. Use .json, .yaml, or .yml",
            path.display()
        )),
    }
}

impl SecretSource {
    fn from_options(options: &DaemonOptions) -> Self {
        match options.secret.clone() {
            Some(secret) => Self::Inline { secret },
            None => Self::File {
                path: options
                    .secret_path
                    .clone()
                    .unwrap_or_else(crate::paths::default_secret_path),
            },
        }
    }

    fn secret_path(&self) -> Option<&Path> {
        match self {
            Self::Inline { .. } => None,
            Self::File { path } => Some(path.as_path()),
        }
    }

    fn allows_ipc_provisioning(&self) -> bool {
        matches!(self, Self::File { .. })
    }

    async fn load(&self) -> LoadedSecret {
        match self {
            Self::Inline { secret } => match validate_secret(secret.trim()) {
                Ok(secret) => LoadedSecret::Ready(secret),
                Err(error) => {
                    LoadedSecret::Invalid(format!("Invalid secret passed via --secret: {error}"))
                }
            },
            Self::File { path } => load_secret_from_path(path).await,
        }
    }

    fn secret_provision_error(&self) -> ServiceError {
        match self {
            Self::Inline { .. } => daemon_error(
                ServiceErrorCode::SecretPinned,
                "Secret provisioning is unavailable because playitd was started with --secret."
                    .to_string(),
                false,
            ),
            Self::File { .. } => daemon_error(
                ServiceErrorCode::ProvisioningUnavailable,
                "Secret provisioning is unavailable".to_string(),
                true,
            ),
        }
    }

    fn secret_reset_error(&self) -> ServiceError {
        match self {
            Self::Inline { .. } => daemon_error(
                ServiceErrorCode::SecretPinned,
                "Secret reset is unavailable because playitd was started with --secret."
                    .to_string(),
                false,
            ),
            Self::File { path } => daemon_error(
                ServiceErrorCode::SecretWriteFailed,
                format!("Failed to access secret file {}", path.display()),
                true,
            ),
        }
    }
}

pub async fn run_daemon(options: DaemonOptions) -> Result<(), DaemonError> {
    let secret_source = SecretSource::from_options(&options);
    let (secret_provision_tx, mut secret_rx) = if secret_source.allows_ipc_provisioning() {
        let (secret_tx, secret_rx) = mpsc::channel::<SecretProvisionRequest>(8);
        (Some(secret_tx), Some(secret_rx))
    } else {
        (None, None)
    };
    let (secret_reset_tx, mut secret_reset_rx) = mpsc::channel::<()>(1);
    let mut runtime = initialize_runtime(
        &options,
        &secret_source,
        secret_provision_tx,
        secret_reset_tx,
    )
    .await?;

    let result = run_agent_sessions(
        &mut runtime,
        &secret_source,
        &mut secret_rx,
        &mut secret_reset_rx,
    )
    .await;

    runtime.cancel_token.cancel();
    let has_secret = runtime.state_cache.status().await.has_secret;
    publish_stopping(&runtime, has_secret).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), await_ipc_shutdown(&mut runtime)).await;

    match &result {
        Ok(()) => tracing::info!("playitd shutdown complete"),
        Err(error) => tracing::error!(%error, "playitd stopped with an error"),
    }
    result
}

struct DaemonRuntime {
    start_time: u64,
    version_string: String,
    status_context: StatusContext,
    cancel_token: CancellationToken,
    ipc_server: Arc<IpcServer>,
    ipc_handle: Option<JoinHandle<()>>,
    state_cache: Arc<StateCache>,
    event_tx: broadcast::Sender<ServiceUpdate>,
    certs: CertManager,
    _log_guard: Option<WorkerGuard>,
}

/// Why an agent session (one secret, many connection attempts) ended.
enum SessionEnd {
    Shutdown,
    SecretReset,
}

/// Why a running agent stopped.
enum AgentExit {
    Shutdown,
    SecretReset,
    Stopped(String),
}

async fn initialize_runtime(
    options: &DaemonOptions,
    secret_source: &SecretSource,
    secret_provision_tx: Option<mpsc::Sender<SecretProvisionRequest>>,
    secret_reset_tx: mpsc::Sender<()>,
) -> Result<DaemonRuntime, DaemonError> {
    let start_time = now_milli();
    let (event_tx, _) = broadcast::channel::<ServiceUpdate>(256);
    let version_string = options.version.version_string();
    let platform = if options.platform_docker {
        Platform::Docker
    } else {
        current_platform()
    };
    let status_context = StatusContext {
        secret_path: secret_source
            .secret_path()
            .map(|path| path.display().to_string()),
        socket_path: match options.ipc {
            IpcMode::Socket => options
                .socket_path
                .clone()
                .unwrap_or_else(|| get_default_socket_path().to_string()),
            IpcMode::Stdio => "stdio".to_string(),
        },
        version: version_string.clone(),
        start_time,
    };

    let log_filter =
        EnvFilter::try_from_env("PLAYIT_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let use_ansi = options.log_path.is_none()
        && matches!(platform, Platform::Linux)
        && std::io::stderr().is_terminal();
    let log_guard = init_tracing(
        log_filter,
        use_ansi,
        event_tx.clone(),
        options.log_path.as_deref(),
    )
    .map_err(DaemonError::SetupError)?;

    register_platform(platform);

    let _ = help_register_version(&version_string, &options.version.variant_id);

    tracing::info!(
        socket_path = ?options.socket_path,
        secret_path = ?status_context.secret_path,
        version = %version_string,
        "Starting playitd"
    );

    let cancel_token = options.shutdown.clone().unwrap_or_default();

    let cert_dir = options
        .cert_dir
        .clone()
        .unwrap_or_else(|| crate::paths::default_cert_dir(secret_source.secret_path()));
    tracing::debug!(cert_dir = %cert_dir.display(), "TLS certificate directory");
    let certs = CertManager::new(CertStore::new(cert_dir));
    tokio::spawn(certs.clone().run(cancel_token.child_token()));

    let ipc_server = Arc::new(
        IpcServer::new_with_sender(
            options.socket_path.clone(),
            cancel_token.clone(),
            event_tx,
            secret_source.secret_path().map(PathBuf::from),
            secret_provision_tx,
            secret_source
                .allows_ipc_provisioning()
                .then_some(secret_reset_tx),
            secret_source.secret_provision_error(),
            secret_source.secret_reset_error(),
        )
        .await
        .map_err(DaemonError::Ipc)?,
    );

    let state_cache = ipc_server.state_cache();
    let event_tx = ipc_server.event_sender();
    let server = ipc_server.clone();
    let ipc_handle = match options.ipc {
        IpcMode::Socket => {
            let listener = ipc_server.bind_listener().await.map_err(DaemonError::Ipc)?;
            tokio::spawn(async move {
                if let Err(e) = server.run(listener).await {
                    tracing::error!("IPC server error: {e}");
                }
            })
        }
        IpcMode::Stdio => tokio::spawn(async move {
            if let Err(e) = server
                .run_stdio(tokio::io::stdin(), tokio::io::stdout())
                .await
            {
                tracing::error!("IPC stdio error: {e}");
            }
        }),
    };

    Ok(DaemonRuntime {
        start_time,
        version_string,
        status_context,
        cancel_token,
        ipc_server,
        ipc_handle: Some(ipc_handle),
        state_cache,
        event_tx,
        certs,
        _log_guard: log_guard,
    })
}

/// Runs agent sessions until shutdown. A secret reset ends the current session and
/// returns to waiting for setup instead of exiting the process.
async fn run_agent_sessions(
    runtime: &mut DaemonRuntime,
    secret_source: &SecretSource,
    secret_rx: &mut Option<mpsc::Receiver<SecretProvisionRequest>>,
    secret_reset_rx: &mut mpsc::Receiver<()>,
) -> Result<(), DaemonError> {
    loop {
        drain_secret_resets(secret_reset_rx);
        let Some(secret) = resolve_startup_secret(runtime, secret_source, secret_rx).await? else {
            tracing::info!("playitd shutdown before setup completed");
            return Ok(());
        };

        match run_agent_session(runtime, secret_source, secret_rx, secret_reset_rx, secret).await? {
            SessionEnd::Shutdown => return Ok(()),
            SessionEnd::SecretReset => {
                tracing::info!("Agent secret was reset; waiting for setup");
                runtime.ipc_server.clear_api().await;
            }
        }
    }
}

async fn resolve_startup_secret(
    runtime: &mut DaemonRuntime,
    secret_source: &SecretSource,
    secret_rx: &mut Option<mpsc::Receiver<SecretProvisionRequest>>,
) -> Result<Option<String>, DaemonError> {
    match secret_source.load().await {
        LoadedSecret::Ready(secret) => {
            publish_starting(runtime).await;
            Ok(Some(secret))
        }
        LoadedSecret::Missing => wait_for_startup_secret(runtime, secret_source, secret_rx).await,
        LoadedSecret::Invalid(error) => {
            let service_error = daemon_error(
                ServiceErrorCode::InvalidSecret,
                error.clone(),
                secret_source.allows_ipc_provisioning(),
            );
            publish_runtime_state(
                &runtime.state_cache,
                &runtime.event_tx,
                runtime.status_context.status(
                    ServicePhase::HasInvalidSecret,
                    false,
                    Some(service_error.clone()),
                ),
                AgentLifecycle::HasInvalidSecret(service_error),
            )
            .await;

            if !secret_source.allows_ipc_provisioning() {
                return Err(DaemonError::SecretError(error));
            }

            wait_for_startup_secret(runtime, secret_source, secret_rx).await
        }
    }
}

async fn wait_for_startup_secret(
    runtime: &mut DaemonRuntime,
    secret_source: &SecretSource,
    secret_rx: &mut Option<mpsc::Receiver<SecretProvisionRequest>>,
) -> Result<Option<String>, DaemonError> {
    let Some(secret_path) = secret_source.secret_path() else {
        return Err(DaemonError::SecretError(
            "No secret source available for startup".to_string(),
        ));
    };

    publish_runtime_state(
        &runtime.state_cache,
        &runtime.event_tx,
        runtime
            .status_context
            .status(ServicePhase::WaitingForSecret, false, None),
        AgentLifecycle::WaitingForSecret,
    )
    .await;

    wait_for_provisioned_secret(runtime, secret_path, secret_rx).await
}

async fn wait_for_provisioned_secret(
    runtime: &mut DaemonRuntime,
    secret_path: &Path,
    secret_rx: &mut Option<mpsc::Receiver<SecretProvisionRequest>>,
) -> Result<Option<String>, DaemonError> {
    let secret_rx = secret_rx
        .as_mut()
        .expect("file-backed secret mode must enable provisioning");

    let secret = wait_for_secret_provisioning(secret_path, secret_rx, &runtime.cancel_token)
        .await
        .map_err(DaemonError::SecretError)?;

    if secret.is_some() {
        publish_starting(runtime).await;
    }
    Ok(secret)
}

/// Keeps one secret connected. Transient failures (no network at boot, DNS, firewall,
/// the agent task dying) are retried with backoff while IPC stays available, so clients
/// always see a lifecycle state instead of a vanished daemon.
async fn run_agent_session(
    runtime: &mut DaemonRuntime,
    secret_source: &SecretSource,
    secret_rx: &mut Option<mpsc::Receiver<SecretProvisionRequest>>,
    secret_reset_rx: &mut mpsc::Receiver<()>,
    mut secret_code: String,
) -> Result<SessionEnd, DaemonError> {
    let lookup = Arc::new(OriginLookup::with_cert_manager(runtime.certs.clone()));
    let mut consecutive_failures: u32 = 0;

    loop {
        let api = PlayitApi::create(api_base(), Some(secret_code.clone()));
        runtime.ipc_server.set_api(api.clone()).await;

        let build = async {
            if let Ok(data) = api.v1_agents_rundata().await {
                lookup.update_from_run_data(&data).await;
            }

            let settings = PlayitAgentSettings {
                udp_settings: UdpSettings::default(),
                tcp_settings: TcpSettings::default(),
                api_url: api_base(),
                secret_key: secret_code.clone(),
            };
            PlayitAgent::new(settings, lookup.clone()).await
        };

        let build = async {
            tokio::time::timeout(AGENT_START_TIMEOUT, build)
                .await
                .unwrap_or_else(|_| {
                    Err(SetupError::Timeout(TimeoutSource {
                        file_name: file!(),
                        line_no: line!(),
                    }))
                })
        };
        let build_result = match interruptible(runtime, secret_reset_rx, build).await {
            Ok(result) => result,
            Err(end) => return Ok(end),
        };

        let runner = match build_result {
            Ok(runner) => runner,
            Err(error)
                if secret_source.allows_ipc_provisioning()
                    && is_invalid_agent_secret_error(&error) =>
            {
                tracing::warn!(?error, "configured agent secret is no longer valid");

                let service_error = daemon_error(
                    ServiceErrorCode::InvalidSecret,
                    "The configured playit secret is no longer valid. Run `playit setup` to provision a new secret.".to_string(),
                    true,
                );
                publish_runtime_state(
                    &runtime.state_cache,
                    &runtime.event_tx,
                    runtime.status_context.status(
                        ServicePhase::WaitingForSecret,
                        false,
                        Some(service_error),
                    ),
                    AgentLifecycle::WaitingForSecret,
                )
                .await;

                let secret_path = secret_source
                    .secret_path()
                    .expect("file-backed secret mode must provide a secret path");
                let Some(secret) =
                    wait_for_provisioned_secret(runtime, secret_path, secret_rx).await?
                else {
                    return Ok(SessionEnd::Shutdown);
                };
                drain_secret_resets(secret_reset_rx);
                secret_code = secret;
                consecutive_failures = 0;
                continue;
            }
            Err(error) if is_agent_disabled_over_limit_error(&error) => {
                tracing::warn!(
                    ?error,
                    "agent disabled because the account is over the agent limit"
                );

                let service_error = daemon_error(
                    ServiceErrorCode::AgentDisabledOverLimit,
                    agent_disabled_over_limit_message(),
                    true,
                );
                publish_runtime_state(
                    &runtime.state_cache,
                    &runtime.event_tx,
                    runtime.status_context.status(
                        ServicePhase::DisabledOverLimit,
                        true,
                        Some(service_error.clone()),
                    ),
                    AgentLifecycle::DisabledOverLimit(service_error),
                )
                .await;

                let wait = tokio::time::sleep(AGENT_LIMIT_RETRY_INTERVAL);
                if let Err(end) = interruptible(runtime, secret_reset_rx, wait).await {
                    return Ok(end);
                }
                continue;
            }
            Err(error) => {
                consecutive_failures += 1;
                let delay = retry_delay(consecutive_failures);
                let message = setup_error_user_message(&error);
                tracing::error!(
                    ?error,
                    %message,
                    retry_in_secs = delay.as_secs(),
                    "failed to start playit agent"
                );

                publish_retrying_error(runtime, message, delay).await;
                let wait = tokio::time::sleep(delay);
                if let Err(end) = interruptible(runtime, secret_reset_rx, wait).await {
                    return Ok(end);
                }
                continue;
            }
        };

        publish_runtime_state(
            &runtime.state_cache,
            &runtime.event_tx,
            runtime
                .status_context
                .status(ServicePhase::Running, true, None),
            AgentLifecycle::Starting,
        )
        .await;

        let started_at = Instant::now();
        match run_agent(runtime, runner, api, lookup.clone(), secret_reset_rx).await {
            AgentExit::Shutdown => return Ok(SessionEnd::Shutdown),
            AgentExit::SecretReset => return Ok(SessionEnd::SecretReset),
            AgentExit::Stopped(reason) => {
                if started_at.elapsed() >= HEALTHY_AGENT_RUN {
                    consecutive_failures = 0;
                }
                consecutive_failures += 1;
                let delay = retry_delay(consecutive_failures);
                tracing::error!(%reason, retry_in_secs = delay.as_secs(), "playit agent stopped unexpectedly");

                publish_retrying_error(
                    runtime,
                    format!("The playit agent stopped unexpectedly ({reason})."),
                    delay,
                )
                .await;
                let wait = tokio::time::sleep(delay);
                if let Err(end) = interruptible(runtime, secret_reset_rx, wait).await {
                    return Ok(end);
                }
            }
        }
    }
}

async fn run_agent(
    runtime: &DaemonRuntime,
    runner: PlayitAgent,
    api: PlayitApi,
    lookup: Arc<OriginLookup>,
    secret_reset_rx: &mut mpsc::Receiver<()>,
) -> AgentExit {
    let session_token = runtime.cancel_token.child_token();
    let stats = runner.stats();
    let agent_cancel = runner.cancellation_token();
    let mut agent_handle = tokio::spawn(runner.run());
    // Certificates can only be validated while the agent is connected to answer challenges.
    runtime.certs.set_active(true);
    let stats_handle = tokio::spawn(broadcast_stats(
        stats,
        runtime.event_tx.clone(),
        runtime.state_cache.clone(),
        session_token.clone(),
    ));
    let state_handle = tokio::spawn(broadcast_agent_state(
        api,
        lookup,
        runtime.event_tx.clone(),
        runtime.state_cache.clone(),
        session_token.clone(),
        runtime.start_time,
        runtime.version_string.clone(),
    ));

    let mut agent_finished = false;
    let exit = tokio::select! {
        _ = runtime.cancel_token.cancelled() => AgentExit::Shutdown,
        Some(()) = secret_reset_rx.recv() => AgentExit::SecretReset,
        result = &mut agent_handle => {
            agent_finished = true;
            if runtime.cancel_token.is_cancelled() {
                AgentExit::Shutdown
            } else {
                match result {
                    Ok(()) => AgentExit::Stopped("agent task exited".to_string()),
                    Err(error) => AgentExit::Stopped(format!("agent task failed: {error}")),
                }
            }
        }
    };

    session_token.cancel();
    agent_cancel.cancel();
    runtime.certs.set_active(false);

    if !agent_finished
        && tokio::time::timeout(Duration::from_secs(5), &mut agent_handle)
            .await
            .is_err()
    {
        tracing::warn!("playit agent did not stop within 5s, aborting it");
        agent_handle.abort();
    }
    let mut stats_handle = stats_handle;
    let mut state_handle = state_handle;
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        let _ = (&mut stats_handle).await;
        let _ = (&mut state_handle).await;
    })
    .await;
    // A status request stuck on the network must not publish this session's state later.
    stats_handle.abort();
    state_handle.abort();

    exit
}

/// Runs `future` unless the daemon is shut down or the secret is reset first.
async fn interruptible<F: Future>(
    runtime: &DaemonRuntime,
    secret_reset_rx: &mut mpsc::Receiver<()>,
    future: F,
) -> Result<F::Output, SessionEnd> {
    tokio::select! {
        output = future => Ok(output),
        _ = runtime.cancel_token.cancelled() => Err(SessionEnd::Shutdown),
        Some(()) = secret_reset_rx.recv() => Err(SessionEnd::SecretReset),
    }
}

fn drain_secret_resets(secret_reset_rx: &mut mpsc::Receiver<()>) {
    while secret_reset_rx.try_recv().is_ok() {}
}

fn retry_delay(consecutive_failures: u32) -> Duration {
    let index = (consecutive_failures.max(1) - 1) as usize;
    Duration::from_secs(RETRY_DELAYS_SECS[index.min(RETRY_DELAYS_SECS.len() - 1)])
}

async fn publish_retrying_error(runtime: &DaemonRuntime, message: String, delay: Duration) {
    let service_error = daemon_error(
        ServiceErrorCode::Internal,
        format!("{message} Retrying in {}s.", delay.as_secs()),
        true,
    );
    publish_runtime_state(
        &runtime.state_cache,
        &runtime.event_tx,
        runtime
            .status_context
            .status(ServicePhase::Error, true, Some(service_error.clone())),
        AgentLifecycle::Error(service_error),
    )
    .await;
}

async fn publish_starting(runtime: &DaemonRuntime) {
    publish_runtime_state(
        &runtime.state_cache,
        &runtime.event_tx,
        runtime
            .status_context
            .status(ServicePhase::Starting, true, None),
        AgentLifecycle::Starting,
    )
    .await;
}

async fn publish_stopping(runtime: &DaemonRuntime, has_secret: bool) {
    publish_runtime_state(
        &runtime.state_cache,
        &runtime.event_tx,
        runtime
            .status_context
            .status(ServicePhase::Stopping, has_secret, None),
        AgentLifecycle::Stopping,
    )
    .await;
}

async fn await_ipc_shutdown(runtime: &mut DaemonRuntime) {
    if let Some(handle) = runtime.ipc_handle.take() {
        let _ = handle.await;
    }
}

async fn broadcast_stats(
    stats: AgentStats,
    event_tx: broadcast::Sender<ServiceUpdate>,
    state_cache: Arc<StateCache>,
    cancel_token: CancellationToken,
) {
    let mut interval = tokio::time::interval(Duration::from_millis(100));

    loop {
        tokio::select! {
            biased;
            _ = cancel_token.cancelled() => break,
            _ = interval.tick() => {
                let snapshot = stats.snapshot();
                let stats = ConnectionStats {
                    bytes_in: snapshot.bytes_in,
                    bytes_out: snapshot.bytes_out,
                    active_tcp: snapshot.active_tcp,
                    active_udp: snapshot.active_udp,
                };
                state_cache.set_stats(stats.clone()).await;
                let _ = event_tx.send(ServiceUpdate::Stats(stats));
            }
        }
    }
}

async fn broadcast_agent_state(
    api: PlayitApi,
    lookup: Arc<OriginLookup>,
    event_tx: broadcast::Sender<ServiceUpdate>,
    state_cache: Arc<StateCache>,
    cancel_token: CancellationToken,
    start_time: u64,
    version_string: String,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(3));
    let mut guest_login_link: Option<(String, u64)> = None;
    let mut last_running_summary: Option<RunningSummary> = None;

    loop {
        tokio::select! {
            biased;
            _ = cancel_token.cancelled() => break,
            _ = interval.tick() => {
                let run_data = tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => break,
                    run_data = api.v1_agents_rundata() => run_data,
                };
                match run_data {
                    Ok(mut api_data) => {
                        lookup.update_from_run_data(&api_data).await;

                        let login_link = match api_data.permissions.account_status {
                            AccountStatus::Guest => {
                                get_cached_guest_login_link(&api, &mut guest_login_link).await
                            }
                            _ => None,
                        };

                        api_data.notices.sort_by_key(|n| n.priority);

                        let state = AgentState {
                            version: version_string.clone(),
                            tunnels: api_data
                                .tunnels
                                .iter()
                                .filter_map(|tunnel| {
                                    let origin = OriginResource::from_agent_tunnel(tunnel)?;
                                    let certificate = certificate_state(&origin.target, lookup.cert_manager());
                                    let destination = match origin.target {
                                        OriginTarget::Https {
                                            ip,
                                            http_port,
                                            https_port,
                                        } => format!("{ip} (http: {http_port}, https: {https_port})"),
                                        OriginTarget::HttpsTerminated {
                                            ip,
                                            http_port,
                                            https_port,
                                            ..
                                        } => match OriginTarget::terminated_upstream_port(http_port, https_port) {
                                            Some((_, port)) => format!("{ip}:{port}"),
                                            None => format!("{ip} (no local port set)"),
                                        },
                                        OriginTarget::Port { ip, port }
                                        | OriginTarget::NethernetWithSignaling { ip, port, .. } => format!("{ip}:{port}"),
                                    };

                                    Some(TunnelState {
                                        id: tunnel.id.to_string(),
                                        display_address: tunnel.display_address.clone(),
                                        destination,
                                        is_disabled: tunnel.disabled_reason.is_some(),
                                        disabled_reason: tunnel.disabled_reason.as_ref().map(|s| s.to_string()),
                                        certificate,
                                        name: Some(tunnel.name.clone()),
                                        tunnel_type: tunnel.tunnel_type.clone(),
                                        port_type: Some(tunnel_port_type(tunnel.port_type)),
                                        port_count: Some(tunnel.port_count),
                                    })
                                })
                                .collect(),
                            pending_tunnels: api_data
                                .pending
                                .iter()
                                .map(|p| PendingTunnelState {
                                    id: p.id.to_string(),
                                    status_msg: p.status_msg.clone(),
                                    name: Some(p.name.clone()),
                                    tunnel_type: p.tunnel_type.clone(),
                                    port_type: Some(tunnel_port_type(p.port_type)),
                                    port_count: Some(p.port_count),
                                })
                                .collect(),
                            notices: api_data
                                .notices
                                .iter()
                                .map(|n| NoticeState {
                                    priority: format!("{:?}", n.priority),
                                    message: n.message.to_string(),
                                    resolve_link: n.resolve_link.as_ref().map(|s| s.to_string()),
                                })
                                .collect(),
                            account_status: match api_data.permissions.account_status {
                                AccountStatus::Guest => ServiceAccountStatus::Guest,
                                AccountStatus::EmailNotVerified => ServiceAccountStatus::EmailNotVerified,
                                AccountStatus::Verified => ServiceAccountStatus::Verified,
                            },
                            agent_id: api_data.agent_id.to_string(),
                            login_link,
                            start_time,
                        };

                        let summary = RunningSummary::from_state(&state);
                        if last_running_summary.as_ref() != Some(&summary) {
                            if last_running_summary.is_none() {
                                tracing::info!(
                                    agent_id = %state.agent_id,
                                    tunnel_count = summary.tunnel_count,
                                    pending_tunnel_count = summary.pending_tunnel_count,
                                    disabled_tunnel_count = summary.disabled_tunnel_count,
                                    account_status = summary.account_status,
                                    "playit connected; tunnels loaded"
                                );
                            } else {
                                tracing::info!(
                                    agent_id = %state.agent_id,
                                    tunnel_count = summary.tunnel_count,
                                    pending_tunnel_count = summary.pending_tunnel_count,
                                    disabled_tunnel_count = summary.disabled_tunnel_count,
                                    account_status = summary.account_status,
                                    "playit tunnel state updated"
                                );
                            }
                            last_running_summary = Some(summary);
                        }

                        if cancel_token.is_cancelled() {
                            break;
                        }
                        let lifecycle = AgentLifecycle::Running(state);
                        state_cache.set_lifecycle(lifecycle.clone()).await;
                        let _ = event_tx.send(ServiceUpdate::Lifecycle(lifecycle));
                    }
                    Err(error) => tracing::error!(?error, "Failed to load agent data"),
                }
            }
        }
    }
}

/// The certificate progress to show for a tunnel that terminates TLS, or `None` for other tunnels.
fn certificate_state(
    target: &OriginTarget,
    certs: Option<&CertManager>,
) -> Option<CertificateState> {
    let OriginTarget::HttpsTerminated {
        domain,
        http_port,
        https_port,
        ..
    } = target
    else {
        return None;
    };

    let failed = |message: &str| CertificateState::Failed {
        message: message.to_string(),
        retry_at: 0,
    };
    let Some(domain) = domain else {
        return Some(failed(
            "the tunnel address is not a domain name Let's Encrypt can issue for",
        ));
    };
    if OriginTarget::terminated_upstream_port(*http_port, *https_port).is_none() {
        return Some(failed("set the HTTP or HTTPS port to a non-zero value"));
    }
    let Some(certs) = certs else {
        return Some(failed("this agent has no certificate directory"));
    };

    certs.status(domain).map(certificate_from_status)
}

fn certificate_from_status(status: CertStatus) -> CertificateState {
    match status {
        CertStatus::Preparing => CertificateState::Preparing,
        CertStatus::CheckingReachability => CertificateState::CheckingReachability,
        CertStatus::Requesting => CertificateState::Requesting,
        CertStatus::Validating => CertificateState::Validating,
        CertStatus::Issuing => CertificateState::Issuing,
        CertStatus::Ready {
            expires_at,
            renewing,
        } => CertificateState::Ready {
            expires_at,
            renewing,
        },
        CertStatus::Failed { message, retry_at } => CertificateState::Failed { message, retry_at },
    }
}

fn tunnel_port_type(port_type: PortType) -> TunnelPortType {
    match port_type {
        PortType::Tcp => TunnelPortType::Tcp,
        PortType::Udp => TunnelPortType::Udp,
        PortType::Both => TunnelPortType::Both,
    }
}

fn api_base() -> String {
    dotenv::var("API_BASE").unwrap_or_else(|_| "https://api.playit.gg".to_string())
}

async fn get_cached_guest_login_link(
    api: &PlayitApi,
    guest_login_link: &mut Option<(String, u64)>,
) -> Option<String> {
    let now = now_milli();
    match guest_login_link {
        Some((link, ts)) if now.saturating_sub(*ts) < 15_000 => Some(link.clone()),
        _ => match api.login_guest().await {
            Ok(session) => {
                let link = format!(
                    "https://playit.gg/login/guest-account/{}",
                    session.session_key
                );
                *guest_login_link = Some((link.clone(), now));
                Some(link)
            }
            Err(_) => None,
        },
    }
}

async fn load_secret_from_path(path: &Path) -> LoadedSecret {
    let content = match tokio::fs::read_to_string(path).await {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return LoadedSecret::Missing,
        Err(error) => {
            return LoadedSecret::Invalid(format!(
                "Failed to read secret file {}: {error}",
                path.display()
            ));
        }
    };

    match parse_secret_file(&content) {
        Ok(secret) => LoadedSecret::Ready(secret),
        Err(()) => LoadedSecret::Invalid(format!(
            "Invalid secret file at {}. Remove or replace it with a valid secret.",
            path.display()
        )),
    }
}

async fn wait_for_secret_provisioning(
    secret_path: &Path,
    provision_rx: &mut mpsc::Receiver<SecretProvisionRequest>,
    cancel_token: &CancellationToken,
) -> Result<Option<String>, String> {
    tracing::info!(
        secret_path = %secret_path.display(),
        "Waiting for frontend secret provisioning over IPC"
    );

    loop {
        tokio::select! {
            maybe_request = provision_rx.recv() => {
                let Some(request) = maybe_request else {
                    return Err("Secret provisioning channel closed".to_string());
                };

                let result = persist_secret_file(secret_path, &request.secret).await;
                let ack = result.as_ref().map(|_| ()).map_err(Clone::clone);
                let _ = request.response_tx.send(ack);

                match result {
                    Ok(()) => {
                        tracing::info!(secret_path = %secret_path.display(), "Secret provisioned successfully");
                        return Ok(Some(request.secret));
                    }
                    Err(error) => {
                        tracing::error!(secret_path = %secret_path.display(), "{error}");
                    }
                }
            }
            _ = cancel_token.cancelled() => {
                return Ok(None);
            }
        }
    }
}

async fn persist_secret_file(path: &Path, secret: &str) -> Result<(), String> {
    let secret = validate_secret(secret.trim())?;

    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        tokio::fs::create_dir_all(parent).await.map_err(|error| {
            format!(
                "Failed to create secret directory {}: {error}",
                parent.display()
            )
        })?;
    }

    let content = if path.extension().and_then(|ext| ext.to_str()) == Some("toml") {
        toml::to_string(&SecretConfig {
            secret_key: secret.clone(),
        })
        .map_err(|error| {
            format!(
                "Failed to serialize secret file {}: {error}",
                path.display()
            )
        })?
    } else {
        secret
    };

    secure_write_secret_file(path, content.as_bytes()).await
}

#[cfg(unix)]
async fn secure_write_secret_file(path: &Path, content: &[u8]) -> Result<(), String> {
    let path = path.to_path_buf();
    let content = content.to_vec();

    tokio::task::spawn_blocking(move || secure_write_secret_file_blocking(&path, &content))
        .await
        .map_err(|error| format!("Failed to join secret file writer task: {error}"))?
}

#[cfg(unix)]
fn secure_write_secret_file_blocking(path: &Path, content: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("playit.toml");
    let tmp_path = parent.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        now_milli()
    ));

    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)
            .map_err(|error| {
                format!(
                    "Failed to create temporary secret file {}: {error}",
                    tmp_path.display()
                )
            })?;

        file.write_all(content).map_err(|error| {
            format!(
                "Failed to write temporary secret file {}: {error}",
                tmp_path.display()
            )
        })?;
        file.sync_all().map_err(|error| {
            format!(
                "Failed to sync temporary secret file {}: {error}",
                tmp_path.display()
            )
        })?;
        drop(file);

        std::fs::rename(&tmp_path, path).map_err(|error| {
            format!(
                "Failed to replace secret file {} with {}: {error}",
                path.display(),
                tmp_path.display()
            )
        })?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(
            |error| {
                format!(
                    "Failed to set secret file permissions on {}: {error}",
                    path.display()
                )
            },
        )?;

        Ok(())
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }

    result
}

/// Writes to a temporary file and renames it over the secret so a crash never leaves a
/// truncated secret behind. The file inherits the directory ACL, which the Windows
/// service restricts to SYSTEM and Administrators.
#[cfg(not(unix))]
async fn secure_write_secret_file(path: &Path, content: &[u8]) -> Result<(), String> {
    let tmp_path = path.with_extension(format!("tmp-{}", std::process::id()));
    if let Err(error) = tokio::fs::write(&tmp_path, content).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(format!(
            "Failed to write secret file {}: {error}",
            tmp_path.display()
        ));
    }

    tokio::fs::rename(&tmp_path, path).await.map_err(|error| {
        let _ = std::fs::remove_file(&tmp_path);
        format!("Failed to write secret file {}: {error}", path.display())
    })
}

pub(crate) fn parse_secret_file(content: &str) -> Result<String, ()> {
    let trimmed = content.trim();
    if let Ok(secret) = validate_secret(trimmed) {
        return Ok(secret);
    }

    let config = toml::from_str::<SecretConfig>(content).map_err(|_| ())?;
    validate_secret(config.secret_key.trim()).map_err(|_| ())
}

fn validate_secret(secret: &str) -> Result<String, String> {
    if secret.is_empty() {
        return Err("The secret key must not be empty.".to_string());
    }
    hex::decode(secret)
        .map(|_| secret.to_string())
        .map_err(|_| {
            "The secret is not valid. It should be the key generated by playit setup.".to_string()
        })
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SecretConfig {
    secret_key: String,
}

fn parse_version_part(part: &str) -> Result<u32, String> {
    u32::from_str(part).map_err(|error| format!("Invalid version component {part}: {error}"))
}

struct StatusContext {
    secret_path: Option<String>,
    socket_path: String,
    version: String,
    start_time: u64,
}

impl StatusContext {
    fn status(
        &self,
        phase: ServicePhase,
        has_secret: bool,
        last_error: Option<ServiceError>,
    ) -> ServiceStatus {
        ServiceStatus {
            phase,
            pid: std::process::id(),
            uptime_secs: now_milli().saturating_sub(self.start_time) / 1000,
            version: self.version.clone(),
            socket_path: self.socket_path.clone(),
            secret_path: self.secret_path.clone(),
            has_secret,
            protocol: protocol_info(),
            last_error,
        }
    }
}

async fn publish_runtime_state(
    state_cache: &Arc<StateCache>,
    event_tx: &broadcast::Sender<ServiceUpdate>,
    status: ServiceStatus,
    lifecycle: AgentLifecycle,
) {
    state_cache.set_status(status.clone()).await;
    state_cache.set_lifecycle(lifecycle.clone()).await;
    let _ = event_tx.send(ServiceUpdate::Status(status));
    let _ = event_tx.send(ServiceUpdate::Lifecycle(lifecycle));
}

fn daemon_error(code: ServiceErrorCode, message: String, retryable: bool) -> ServiceError {
    ServiceError {
        code,
        message,
        retryable,
        details: None,
    }
}

fn service_account_status_label(status: &ServiceAccountStatus) -> &'static str {
    match status {
        ServiceAccountStatus::Unknown => "unknown",
        ServiceAccountStatus::Guest => "guest",
        ServiceAccountStatus::EmailNotVerified => "email_not_verified",
        ServiceAccountStatus::Verified => "verified",
    }
}

fn agent_disabled_over_limit_message() -> String {
    "This account is over the agent limit. Delete an unused agent or upgrade the account, then the service will retry."
        .to_string()
}

fn setup_error_user_message(error: &SetupError) -> String {
    match error {
        SetupError::FailedToConnect => {
            "Could not connect to playit tunnel servers. Check your internet connection, firewall, VPN, or DNS settings, then restart playit.".to_string()
        }
        SetupError::RequestError(_) => {
            "Could not reach the playit API. Check your internet connection or try again later.".to_string()
        }
        SetupError::ApiError(ApiResponseError::Auth(AuthError::InvalidAgentKey | AuthError::NoLongerValid)) => {
            "The configured playit secret is no longer valid. Run `playit setup` to provision a new secret.".to_string()
        }
        SetupError::ApiError(error) => {
            format!("The playit API rejected the agent startup request: {error}")
        }
        SetupError::ApiFail(payload)
            if matches!(
                serde_json::from_str::<ProtoRegisterError>(payload),
                Ok(ProtoRegisterError::AgentDisabledOverLimit)
            ) =>
        {
            agent_disabled_over_limit_message()
        }
        SetupError::ApiFail(_) => {
            "The playit API rejected the agent registration request. Check your account and tunnel configuration, then try again.".to_string()
        }
        SetupError::Timeout(_) => {
            "Timed out while connecting to playit. Check your network/firewall and try again.".to_string()
        }
        SetupError::IoError(error) => {
            format!("Could not open a required network socket: {error}")
        }
        SetupError::AttemptingToAuthWithOldFlow
        | SetupError::FailedToDecodeSignedAgentRegisterHex
        | SetupError::NoResponseFromAuthenticate
        | SetupError::RegisterInvalidSignature
        | SetupError::RegisterUnauthorized => {
            format!("Failed to start the playit agent: {error}")
        }
    }
}

fn is_invalid_agent_secret_error(error: &SetupError) -> bool {
    matches!(
        error,
        SetupError::ApiError(ApiResponseError::Auth(
            AuthError::InvalidAgentKey | AuthError::NoLongerValid
        ))
    )
}

fn parse_proto_register_error(error: &SetupError) -> Option<ProtoRegisterError> {
    match error {
        SetupError::ApiFail(payload) => serde_json::from_str(payload).ok(),
        _ => None,
    }
}

fn is_agent_disabled_over_limit_error(error: &SetupError) -> bool {
    matches!(
        parse_proto_register_error(error),
        Some(ProtoRegisterError::AgentDisabledOverLimit)
    )
}

fn init_tracing(
    log_filter: EnvFilter,
    use_ansi: bool,
    event_tx: broadcast::Sender<ServiceUpdate>,
    log_path: Option<&Path>,
) -> Result<Option<WorkerGuard>, String> {
    match log_path {
        Some(path) => {
            let writer = log_file_writer(path)?;
            let (non_blocking, guard) = tracing_appender::non_blocking(writer);

            tracing_subscriber::registry()
                .with(log_filter)
                .with(
                    IpcBroadcastLayer::new(event_tx)
                        .and_then(
                            tracing_subscriber::fmt::layer()
                                .with_ansi(use_ansi)
                                .with_writer(non_blocking),
                        )
                        .with_filter(log_rate_limit_filter()),
                )
                .try_init()
                .ok();

            Ok(Some(guard))
        }
        None => {
            tracing_subscriber::registry()
                .with(log_filter)
                .with(
                    IpcBroadcastLayer::new(event_tx)
                        .and_then(
                            tracing_subscriber::fmt::layer()
                                .with_ansi(use_ansi)
                                .with_writer(std::io::stderr),
                        )
                        .with_filter(log_rate_limit_filter()),
                )
                .try_init()
                .ok();

            Ok(None)
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn log_file_writer(path: &Path) -> Result<tracing_rolling_file::RollingFileAppenderBase, String> {
    rotating_log_file_writer_with_limits(path, LOG_MAX_FILE_SIZE_BYTES, LOG_MAX_ROTATED_FILES)
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn rotating_log_file_writer_with_limits(
    path: &Path,
    max_file_size_bytes: u64,
    max_rotated_files: usize,
) -> Result<tracing_rolling_file::RollingFileAppenderBase, String> {
    create_log_parent_dir(path)?;

    tracing_rolling_file::RollingFileAppenderBase::builder()
        .filename(path.display().to_string())
        .max_filecount(max_rotated_files)
        .condition_max_file_size(max_file_size_bytes)
        .build()
        .map_err(|error| {
            format!(
                "Failed to create log file writer {}: {error}",
                path.display()
            )
        })
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn log_file_writer(path: &Path) -> Result<tracing_appender::rolling::RollingFileAppender, String> {
    create_log_parent_dir(path)?;

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|file| file.to_str())
        .ok_or_else(|| format!("Invalid --log-path {}", path.display()))?;

    Ok(tracing_appender::rolling::never(parent, file_name))
}

fn create_log_parent_dir(path: &Path) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|error| {
        format!(
            "Failed to create log directory {}: {error}",
            parent.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::{
        DaemonOptions, RunningSummary, certificate_from_status, certificate_state, run_daemon,
        setup_error_user_message,
    };
    use playit_agent_core::agent_control::errors::{SetupError, TimeoutSource};
    use playit_agent_core::network::origin_lookup::{OriginIp, OriginTarget};
    use playit_agent_core::tls::{CertManager, CertStatus, CertStore};
    use playit_api_client::api::{ApiResponseError, AuthError, ProtoRegisterError};
    use playit_ipc::ipc::IpcClient;
    use playit_ipc::model::CertificateState;
    use playit_ipc::model::{
        AccountStatus as ServiceAccountStatus, AgentLifecycle, AgentState, ServicePhase,
        TunnelState,
    };

    fn terminated(domain: Option<&str>, http_port: u16, https_port: u16) -> OriginTarget {
        OriginTarget::HttpsTerminated {
            ip: OriginIp::IpAddress([127, 0, 0, 1].into()),
            domain: domain.map(str::to_string),
            http_port,
            https_port,
        }
    }

    fn failure_message(state: Option<CertificateState>) -> String {
        match state {
            Some(CertificateState::Failed { message, retry_at }) => {
                // Configuration problems aren't retried on a timer.
                assert_eq!(retry_at, 0);
                message
            }
            other => panic!("expected a failed certificate, got {other:?}"),
        }
    }

    #[test]
    fn certificate_state_is_none_for_tunnels_playit_does_not_terminate() {
        let certs = CertManager::new(CertStore::new(unique_test_path("certs", "d")));
        let ip = OriginIp::IpAddress([127, 0, 0, 1].into());
        let plain = OriginTarget::Port {
            ip: ip.clone(),
            port: 80,
        };
        let https = OriginTarget::Https {
            ip,
            http_port: 80,
            https_port: 443,
        };
        assert_eq!(certificate_state(&plain, Some(&certs)), None);
        assert_eq!(certificate_state(&https, Some(&certs)), None);
    }

    #[test]
    fn certificate_state_reports_configuration_problems() {
        let certs = CertManager::new(CertStore::new(unique_test_path("certs", "d")));
        assert!(
            failure_message(certificate_state(&terminated(None, 80, 0), Some(&certs)))
                .contains("not a domain name")
        );
        assert!(
            failure_message(certificate_state(
                &terminated(Some("site.example.com"), 0, 0),
                Some(&certs)
            ))
            .contains("non-zero")
        );
        assert!(
            failure_message(certificate_state(
                &terminated(Some("site.example.com"), 80, 0),
                None
            ))
            .contains("no certificate directory")
        );
    }

    #[test]
    fn certificate_state_follows_the_cert_manager() {
        let certs = CertManager::new(CertStore::new(unique_test_path("certs", "d")));
        let target = terminated(Some("site.example.com"), 0, 443);
        // The manager hasn't been told about the domain yet.
        assert_eq!(certificate_state(&target, Some(&certs)), None);
        certs.set_domains(["site.example.com".to_string()]);
        assert_eq!(
            certificate_state(&target, Some(&certs)),
            Some(CertificateState::Preparing)
        );
    }

    #[test]
    fn cert_statuses_map_to_certificate_states() {
        let cases = [
            (CertStatus::Preparing, CertificateState::Preparing),
            (
                CertStatus::CheckingReachability,
                CertificateState::CheckingReachability,
            ),
            (CertStatus::Requesting, CertificateState::Requesting),
            (CertStatus::Validating, CertificateState::Validating),
            (CertStatus::Issuing, CertificateState::Issuing),
            (
                CertStatus::Ready {
                    expires_at: 7,
                    renewing: true,
                },
                CertificateState::Ready {
                    expires_at: 7,
                    renewing: true,
                },
            ),
            (
                CertStatus::Failed {
                    message: "rate limited".into(),
                    retry_at: 9,
                },
                CertificateState::Failed {
                    message: "rate limited".into(),
                    retry_at: 9,
                },
            ),
        ];
        for (status, expected) in cases {
            assert_eq!(certificate_from_status(status), expected);
        }
    }

    fn unique_test_path(name: &str, extension: &str) -> std::path::PathBuf {
        // macOS's per-user temp dir is too long for a 104-byte socket path.
        let directory = if cfg!(windows) && extension == "sock" {
            std::path::PathBuf::from(r"\\.\pipe\")
        } else if cfg!(target_os = "macos") && extension == "sock" {
            std::path::PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        directory.join(format!(
            "playitd-{name}-{}-{}.{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            extension,
        ))
    }

    #[test]
    fn empty_keys_are_rejected_in_raw_and_toml_secrets() {
        assert!(super::validate_secret("").is_err());
        for content in ["", " \n\t", "secret_key = \"\"", "secret_key = \"   \""] {
            assert!(super::parse_secret_file(content).is_err());
        }
        assert_eq!(super::parse_secret_file("00\n"), Ok("00".to_string()));
    }

    #[test]
    fn setup_error_message_handles_connection_failure() {
        let message = setup_error_user_message(&SetupError::FailedToConnect);

        assert!(message.contains("Could not connect to playit tunnel servers"));
        assert!(message.contains("firewall"));
    }

    #[test]
    fn setup_error_message_handles_timeout() {
        let message = setup_error_user_message(&SetupError::Timeout(TimeoutSource {
            file_name: "test.rs",
            line_no: 1,
        }));

        assert!(message.contains("Timed out while connecting to playit"));
    }

    #[test]
    fn setup_error_message_handles_io_error() {
        let message = setup_error_user_message(&SetupError::IoError(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "address already in use",
        )));

        assert!(message.contains("Could not open a required network socket"));
        assert!(message.contains("address already in use"));
    }

    #[test]
    fn setup_error_message_handles_invalid_secret() {
        let message = setup_error_user_message(&SetupError::ApiError(ApiResponseError::Auth(
            AuthError::NoLongerValid,
        )));

        assert!(message.contains("secret is no longer valid"));
        assert!(message.contains("playit setup"));
    }

    #[test]
    fn setup_error_message_handles_agent_limit() {
        let payload = serde_json::to_string(&ProtoRegisterError::AgentDisabledOverLimit).unwrap();
        let message = setup_error_user_message(&SetupError::ApiFail(payload));

        assert!(message.contains("over the agent limit"));
    }

    #[test]
    fn running_summary_counts_tunnel_state() {
        let state = AgentState {
            account_status: ServiceAccountStatus::Verified,
            tunnels: vec![
                TunnelState {
                    is_disabled: false,
                    ..TunnelState::default()
                },
                TunnelState {
                    is_disabled: true,
                    ..TunnelState::default()
                },
            ],
            pending_tunnels: vec![Default::default()],
            ..AgentState::default()
        };

        let summary = RunningSummary::from_state(&state);

        assert_eq!(summary.tunnel_count, 2);
        assert_eq!(summary.pending_tunnel_count, 1);
        assert_eq!(summary.disabled_tunnel_count, 1);
        assert_eq!(summary.account_status, "verified");
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    #[test]
    fn rotating_log_file_writer_rotates_by_size_and_file_count() {
        use std::io::Write;

        let log_path = unique_test_path("rotating-log", "log");
        for suffix in ["", ".1", ".2", ".3"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", log_path.display()));
        }

        {
            let mut writer = super::rotating_log_file_writer_with_limits(&log_path, 64, 2).unwrap();
            for _ in 0..8 {
                writer
                    .write_all(b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ\n")
                    .unwrap();
            }
            writer.flush().unwrap();
        }

        let existing_log_files = ["", ".1", ".2", ".3"]
            .iter()
            .filter(|suffix| {
                std::path::PathBuf::from(format!("{}{suffix}", log_path.display())).exists()
            })
            .count();

        assert!(log_path.exists());
        assert!(std::path::PathBuf::from(format!("{}.1", log_path.display())).exists());
        assert!(existing_log_files <= 3);
        assert!(!std::path::PathBuf::from(format!("{}.3", log_path.display())).exists());

        for suffix in ["", ".1", ".2", ".3"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", log_path.display()));
        }
    }

    async fn wait_for_waiting_for_secret(socket_path: &str) -> IpcClient {
        let mut last_lifecycle = None;

        for _ in 0..50 {
            match IpcClient::connect_with_path(socket_path).await {
                Ok(mut client) => match client.lifecycle().await {
                    Ok(AgentLifecycle::WaitingForSecret) => return client,
                    Ok(lifecycle) => {
                        last_lifecycle = Some(format!("{lifecycle:?}"));
                    }
                    Err(error) => {
                        last_lifecycle = Some(format!("lifecycle error: {error}"));
                    }
                },
                Err(error) => {
                    last_lifecycle = Some(format!("connect error: {error}"));
                }
            }

            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        panic!(
            "daemon did not report WaitingForSecret over IPC; last observed state: {}",
            last_lifecycle.unwrap_or_else(|| "none".to_string())
        );
    }

    #[tokio::test]
    async fn unreachable_api_keeps_daemon_up_and_reset_returns_to_setup() {
        // Nothing listens on the discard port, so every agent start fails immediately.
        unsafe { std::env::set_var("API_BASE", "http://127.0.0.1:9") };

        let secret_path = unique_test_path("retry-secret", "toml");
        let socket_path = unique_test_path("retry-secret", "sock")
            .display()
            .to_string();
        std::fs::write(
            &secret_path,
            format!("secret_key = \"{}\"\n", "ab".repeat(32)),
        )
        .unwrap();

        let daemon_handle = tokio::spawn(run_daemon(DaemonOptions {
            secret: None,
            secret_path: Some(secret_path.clone()),
            socket_path: Some(socket_path.clone()),
            log_path: None,
            cert_dir: None,
            platform_docker: false,
            shutdown: None,
            ..DaemonOptions::default()
        }));

        let mut last_lifecycle = String::from("none");
        let mut client = None;
        for _ in 0..150 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let Ok(mut connected) = IpcClient::connect_with_path(&socket_path).await else {
                continue;
            };
            match connected.lifecycle().await {
                Ok(AgentLifecycle::Error(error)) => {
                    assert!(error.retryable);
                    assert!(error.message.contains("Retrying in"), "{}", error.message);
                    client = Some(connected);
                    break;
                }
                Ok(other) => last_lifecycle = format!("{other:?}"),
                Err(error) => last_lifecycle = format!("lifecycle error: {error}"),
            }
        }
        let mut client = client.unwrap_or_else(|| {
            panic!("daemon never reported a retrying error; last state: {last_lifecycle}")
        });
        assert!(
            !daemon_handle.is_finished(),
            "daemon exited instead of retrying"
        );

        let reset = client.reset_secret().await.unwrap();
        assert!(reset.accepted);
        assert!(!secret_path.exists());

        let mut client = wait_for_waiting_for_secret(&socket_path).await;
        assert!(!daemon_handle.is_finished(), "daemon exited after reset");

        assert!(client.stop().await.unwrap().accepted);
        let daemon_result = tokio::time::timeout(Duration::from_secs(5), daemon_handle)
            .await
            .expect("daemon did not stop after IPC stop request")
            .expect("daemon task panicked");
        assert!(daemon_result.is_ok());

        let _ = std::fs::remove_file(&socket_path);
    }

    #[tokio::test]
    async fn missing_file_secret_reports_waiting_for_secret() {
        let secret_path = unique_test_path("missing-secret", "toml");
        let socket_path = unique_test_path("missing-secret", "sock")
            .display()
            .to_string();
        let _ = std::fs::remove_file(&secret_path);
        let _ = std::fs::remove_file(&socket_path);

        let daemon_handle = tokio::spawn(run_daemon(DaemonOptions {
            secret: None,
            secret_path: Some(secret_path.clone()),
            socket_path: Some(socket_path.clone()),
            log_path: None,
            cert_dir: None,
            platform_docker: false,
            shutdown: None,
            ..DaemonOptions::default()
        }));

        let mut client = wait_for_waiting_for_secret(&socket_path).await;
        let status = client.status().await.unwrap();
        let expected_secret_path = secret_path.display().to_string();

        assert!(matches!(status.phase, ServicePhase::WaitingForSecret));
        assert!(!status.has_secret);
        assert_eq!(
            status.secret_path.as_deref(),
            Some(expected_secret_path.as_str())
        );

        let stop_response = client.stop().await.unwrap();
        assert!(stop_response.accepted);

        let daemon_result = tokio::time::timeout(Duration::from_secs(5), daemon_handle)
            .await
            .expect("daemon did not stop after IPC stop request")
            .expect("daemon task panicked");
        assert!(daemon_result.is_ok());

        let _ = std::fs::remove_file(&secret_path);
        let _ = std::fs::remove_file(&socket_path);
    }
}
