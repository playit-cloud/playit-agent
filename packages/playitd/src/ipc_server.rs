use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use interprocess::local_socket::{
    GenericFilePath, GenericNamespaced, ListenerOptions, ToFsName, ToNsName,
    tokio::{Listener, Stream, prelude::*},
};
#[cfg(target_os = "windows")]
use interprocess::os::windows::local_socket::ListenerOptionsExt;
use playit_agent_core::utils::now_milli;
use playit_api_client::PlayitApi;
use playit_ipc::endpoint::IpcEndpoint;
use playit_ipc::ipc::{
    EventEnvelope, HelloEnvelope, IPC_VERSION, IncomingRequestEnvelope, IpcError, IpcFrameReader,
    IpcFrameWriter, ResponseEnvelope, ServerEnvelope, ServiceRequest, ServiceRequestOrUnknown,
    ServiceResponse, framed_parts, get_default_socket_path, is_known_request_type, protocol_info,
    try_connect,
};
use playit_ipc::model::{
    AccountLoginUrlResponse, AgentLifecycle, CommandResponse, ConnectionStats, SecretPathResponse,
    ServiceError, ServiceErrorCode, ServiceStatus, ServiceUpdate, SubscribeResponse,
    SubscriptionSnapshot,
};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{RwLock, broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const ACCOUNT_AGENTS_URL: &str = "https://playit.gg/account/agents";
const ACCOUNT_UPGRADE_URL: &str = "https://playit.gg/account/upgrade";

#[derive(Default)]
pub struct StateCache {
    lifecycle: RwLock<AgentLifecycle>,
    status: RwLock<ServiceStatus>,
    stats: RwLock<ConnectionStats>,
}

impl StateCache {
    pub async fn set_lifecycle(&self, lifecycle: AgentLifecycle) {
        *self.lifecycle.write().await = lifecycle;
    }

    pub async fn lifecycle(&self) -> AgentLifecycle {
        self.lifecycle.read().await.clone()
    }

    pub async fn set_status(&self, status: ServiceStatus) {
        *self.status.write().await = status;
    }

    pub async fn status(&self) -> ServiceStatus {
        self.status.read().await.clone()
    }

    pub async fn set_stats(&self, stats: ConnectionStats) {
        *self.stats.write().await = stats;
    }

    pub async fn stats(&self) -> ConnectionStats {
        self.stats.read().await.clone()
    }

    pub async fn subscription_snapshot(&self) -> SubscriptionSnapshot {
        SubscriptionSnapshot {
            status: self.status().await,
            lifecycle: self.lifecycle().await,
            stats: self.stats().await,
        }
    }
}

pub struct SecretProvisionRequest {
    pub secret: String,
    pub response_tx: oneshot::Sender<Result<(), String>>,
}

pub struct IpcServer {
    event_tx: broadcast::Sender<ServiceUpdate>,
    socket_path: String,
    start_time: u64,
    cancel_token: CancellationToken,
    state_cache: Arc<StateCache>,
    secret_path: Option<PathBuf>,
    secret_provision_tx: Option<mpsc::Sender<SecretProvisionRequest>>,
    secret_reset_tx: Option<mpsc::Sender<()>>,
    secret_provision_error: ServiceError,
    secret_reset_error: ServiceError,
    api: RwLock<Option<PlayitApi>>,
    guest_login_cache: RwLock<Option<(String, u64)>>,
}

impl IpcServer {
    pub async fn new_with_sender(
        socket_path: Option<String>,
        cancel_token: CancellationToken,
        event_tx: broadcast::Sender<ServiceUpdate>,
        secret_path: Option<PathBuf>,
        secret_provision_tx: Option<mpsc::Sender<SecretProvisionRequest>>,
        secret_reset_tx: Option<mpsc::Sender<()>>,
        secret_provision_error: ServiceError,
        secret_reset_error: ServiceError,
    ) -> Result<Self, IpcError> {
        Ok(Self {
            event_tx,
            socket_path: socket_path.unwrap_or_else(|| get_default_socket_path().to_string()),
            start_time: now_milli(),
            cancel_token,
            state_cache: Arc::new(StateCache::default()),
            secret_path,
            secret_provision_tx,
            secret_reset_tx,
            secret_provision_error,
            secret_reset_error,
            api: RwLock::new(None),
            guest_login_cache: RwLock::new(None),
        })
    }

    pub fn event_sender(&self) -> broadcast::Sender<ServiceUpdate> {
        self.event_tx.clone()
    }

    pub fn state_cache(&self) -> Arc<StateCache> {
        self.state_cache.clone()
    }

    pub async fn set_api(&self, api: PlayitApi) {
        *self.api.write().await = Some(api);
    }

    pub async fn clear_api(&self) {
        *self.api.write().await = None;
        *self.guest_login_cache.write().await = None;
    }

    pub async fn bind_listener(&self) -> Result<Listener, IpcError> {
        let endpoint = IpcEndpoint::parse(self.socket_path.clone());

        if try_connect(&endpoint).await.is_ok() {
            return Err(IpcError::AlreadyRunning);
        }

        if !endpoint.is_windows_named_pipe() {
            if let Some(parent) = endpoint
                .filesystem_path()
                .and_then(Path::parent)
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Some(path) = endpoint.filesystem_path() {
                let _ = std::fs::remove_file(path);
            }
        }

        let listener = self.create_listener()?;

        #[cfg(target_os = "linux")]
        crate::linux::configure_socket_permissions(&self.socket_path)?;

        Ok(listener)
    }

    pub async fn run(self: Arc<Self>, listener: Listener) -> Result<(), IpcError> {
        loop {
            tokio::select! {
                accept_result = listener.accept() => {
                    match accept_result {
                        Ok(stream) => {
                            let server = self.clone();
                            tokio::spawn(async move {
                                if let Err(e) = server.handle_client(stream).await {
                                    if e.is_connection_closed() {
                                        tracing::debug!("Client disconnected: {e}");
                                    } else {
                                        tracing::warn!("Client connection error: {e}");
                                    }
                                }
                            });
                        }
                        Err(e) => {
                            tracing::error!("Accept error: {e}");
                            // Avoid tight-loop logging if the listener enters a persistent failure state.
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
                _ = self.cancel_token.cancelled() => {
                    tracing::info!("IPC server shutting down");
                    break;
                }
            }
        }

        Ok(())
    }

    /// Serves one client over the given pipes, normally the parent process's ends of stdin
    /// and stdout. When the client goes away the daemon shuts down, as on a stop request.
    pub async fn run_stdio<R, W>(&self, stdin: R, stdout: W) -> Result<(), IpcError>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let (reader, writer) = framed_parts(stdin, stdout);
        let result = self.serve_connection(reader, writer).await;
        if !self.cancel_token.is_cancelled() {
            tracing::info!("IPC stdio closed, initiating shutdown");
            self.cancel_token.cancel();
        }
        match result {
            Err(error) if error.is_connection_closed() => Ok(()),
            other => other,
        }
    }

    fn create_listener(&self) -> Result<Listener, IpcError> {
        let endpoint = IpcEndpoint::parse(self.socket_path.clone());
        match endpoint {
            IpcEndpoint::Namespaced(name) => {
                let name = name
                    .clone()
                    .to_ns_name::<GenericNamespaced>()
                    .map_err(|e| {
                        IpcError::BindFailed(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            e,
                        ))
                    })?;
                let listener = ListenerOptions::new().name(name);
                #[cfg(target_os = "windows")]
                let listener = listener.security_descriptor(
                    crate::windows::pipe_security_descriptor(&self.socket_path)?,
                );
                listener.create_tokio().map_err(IpcError::BindFailed)
            }
            IpcEndpoint::Filesystem(path) => {
                let name = path.clone().to_fs_name::<GenericFilePath>().map_err(|e| {
                    IpcError::BindFailed(std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
                })?;
                let listener = ListenerOptions::new().name(name);
                #[cfg(target_os = "windows")]
                let listener = listener.security_descriptor(
                    crate::windows::pipe_security_descriptor(&self.socket_path)?,
                );
                listener.create_tokio().map_err(IpcError::BindFailed)
            }
        }
    }

    async fn handle_client(&self, stream: Stream) -> Result<(), IpcError> {
        #[cfg(target_os = "linux")]
        let denial = crate::linux::peer_access_denial(&stream, &self.socket_path).await;
        let (reader, writer) = stream.split();
        let (reader, writer) = framed_parts(reader, writer);

        #[cfg(target_os = "linux")]
        if let Some(message) = denial {
            let mut writer = writer;
            // Sent in place of the hello, so the client learns why before it sends anything.
            let error = protocol_error(ServiceErrorCode::AccessDenied, message, false);
            return self
                .send_response(&mut writer, 0, ServiceResponse::Error(error))
                .await;
        }
        self.serve_connection(reader, writer).await
    }

    async fn serve_connection<R, W>(
        &self,
        mut reader: IpcFrameReader<R>,
        mut writer: IpcFrameWriter<W>,
    ) -> Result<(), IpcError>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut event_rx = self.event_tx.subscribe();
        let mut subscribed = false;

        self.send_hello(&mut writer).await?;

        loop {
            tokio::select! {
                read_result = reader.read_json::<IncomingRequestEnvelope>() => {
                    let envelope = read_result?;
                    let request_id = envelope.request_id;
                    let outcome = self.handle_request_envelope(envelope).await;

                    if outcome.subscribed {
                        subscribed = true;
                    }

                    self.send_response(&mut writer, request_id, outcome.response).await?;
                }
                event_result = event_rx.recv(), if subscribed => {
                    match event_result {
                        Ok(event) => self.send_event(&mut writer, event).await?,
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            tracing::debug!("Client lagged behind, some events dropped");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = self.cancel_token.cancelled() => break,
            }
        }

        Ok(())
    }

    async fn handle_request_envelope(&self, envelope: IncomingRequestEnvelope) -> RequestOutcome {
        match self.validate_request_envelope(envelope) {
            Ok(request) => self.handle_service_request(request).await,
            Err(response) => RequestOutcome::respond(response),
        }
    }

    fn validate_request_envelope(
        &self,
        envelope: IncomingRequestEnvelope,
    ) -> Result<ServiceRequest, ServiceResponse> {
        if envelope.ipc_version != IPC_VERSION {
            return Err(ServiceResponse::Error(protocol_error(
                ServiceErrorCode::UnsupportedProtocol,
                format!(
                    "unsupported IPC version {} (expected {})",
                    envelope.ipc_version, IPC_VERSION
                ),
                false,
            )));
        }

        match envelope.request {
            ServiceRequestOrUnknown::Known(request) => Ok(request),
            ServiceRequestOrUnknown::Unknown(unknown)
                if is_known_request_type(&unknown.type_name) =>
            {
                Err(ServiceResponse::Error(protocol_error(
                    ServiceErrorCode::InvalidRequest,
                    format!("invalid IPC request payload for {}", unknown.type_name),
                    false,
                )))
            }
            ServiceRequestOrUnknown::Unknown(unknown) => Err(ServiceResponse::Error(
                invalid_request_type_error(&unknown.type_name),
            )),
        }
    }

    async fn handle_service_request(&self, request: ServiceRequest) -> RequestOutcome {
        match request {
            ServiceRequest::Subscribe => RequestOutcome {
                response: self.subscribe_response().await,
                subscribed: true,
            },
            ServiceRequest::GetStatus => RequestOutcome::respond(self.status_response().await),
            ServiceRequest::GetState => {
                RequestOutcome::respond(ServiceResponse::State(self.state_cache.lifecycle().await))
            }
            ServiceRequest::Stop => {
                tracing::info!("Stop request received, initiating shutdown");
                self.cancel_token.cancel();
                RequestOutcome::respond(ServiceResponse::Stop(CommandResponse {
                    accepted: true,
                    message: Some("shutdown requested".to_string()),
                }))
            }
            ServiceRequest::SetSecret { secret } => {
                RequestOutcome::respond(self.set_secret_response(secret).await)
            }
            ServiceRequest::ResetSecret => {
                RequestOutcome::respond(self.reset_secret_response().await)
            }
            ServiceRequest::GetSecretPath => {
                RequestOutcome::respond(ServiceResponse::SecretPath(SecretPathResponse {
                    secret_path: self
                        .secret_path
                        .as_ref()
                        .map(|path| path.display().to_string()),
                }))
            }
            ServiceRequest::GetAccountLoginUrl => {
                RequestOutcome::respond(self.account_login_url_response().await)
            }
        }
    }

    async fn subscribe_response(&self) -> ServiceResponse {
        let snapshot = self.state_cache.subscription_snapshot().await;
        ServiceResponse::Subscribe(SubscribeResponse {
            protocol: protocol_info(),
            snapshot,
        })
    }

    async fn status_response(&self) -> ServiceResponse {
        let mut status = self.state_cache.status().await;
        let uptime_ms = now_milli().saturating_sub(self.start_time);
        status.uptime_secs = uptime_ms / 1000;
        ServiceResponse::Status(status)
    }

    async fn set_secret_response(&self, secret: String) -> ServiceResponse {
        let lifecycle = self.state_cache.lifecycle().await;
        if !matches!(lifecycle, AgentLifecycle::WaitingForSecret) {
            return ServiceResponse::Error(secret_provisioning_state_error(&lifecycle));
        }

        let Some(secret_provision_tx) = &self.secret_provision_tx else {
            return ServiceResponse::Error(self.secret_provision_error.clone());
        };

        let (response_tx, response_rx) = oneshot::channel();
        if secret_provision_tx
            .send(SecretProvisionRequest {
                secret,
                response_tx,
            })
            .await
            .is_err()
        {
            return ServiceResponse::Error(provisioning_unavailable_error());
        }

        match response_rx.await {
            Ok(Ok(())) => ServiceResponse::SetSecret(CommandResponse {
                accepted: true,
                message: Some("secret provisioned".to_string()),
            }),
            Ok(Err(message)) => ServiceResponse::Error(protocol_error(
                ServiceErrorCode::SecretWriteFailed,
                message,
                true,
            )),
            Err(_) => ServiceResponse::Error(provisioning_unavailable_error()),
        }
    }

    async fn reset_secret_response(&self) -> ServiceResponse {
        match self.reset_secret().await {
            Ok(message) => {
                tracing::info!("Secret reset, returning to setup");
                if let Some(secret_reset_tx) = &self.secret_reset_tx {
                    // A full buffer means a reset is already pending, which is equivalent.
                    let _ = secret_reset_tx.try_send(());
                }
                ServiceResponse::ResetSecret(CommandResponse {
                    accepted: true,
                    message: Some(message),
                })
            }
            Err(error) => ServiceResponse::Error(error),
        }
    }

    async fn account_login_url_response(&self) -> ServiceResponse {
        match self.get_account_login_url().await {
            Ok(login_url) => {
                ServiceResponse::AccountLoginUrl(AccountLoginUrlResponse { login_url })
            }
            Err(error) => ServiceResponse::Error(error),
        }
    }

    async fn send_response<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        writer: &mut IpcFrameWriter<W>,
        request_id: u64,
        response: ServiceResponse,
    ) -> Result<(), IpcError> {
        writer
            .write_json(&ServerEnvelope::Response(ResponseEnvelope {
                ipc_version: IPC_VERSION,
                request_id,
                response,
            }))
            .await
    }

    async fn send_hello<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        writer: &mut IpcFrameWriter<W>,
    ) -> Result<(), IpcError> {
        writer
            .write_json(&ServerEnvelope::Hello(HelloEnvelope {
                protocol: protocol_info(),
            }))
            .await
    }

    async fn send_event<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        writer: &mut IpcFrameWriter<W>,
        event: ServiceUpdate,
    ) -> Result<(), IpcError> {
        writer
            .write_json(&ServerEnvelope::Event(EventEnvelope {
                ipc_version: IPC_VERSION,
                event,
            }))
            .await
    }

    async fn reset_secret(&self) -> Result<String, ServiceError> {
        let Some(secret_path) = &self.secret_path else {
            return Err(self.secret_reset_error.clone());
        };

        match tokio::fs::remove_file(secret_path).await {
            Ok(()) => Ok(format!(
                "Deleted secret file at {}. playit is now waiting for setup.",
                secret_path.display()
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(format!(
                "Secret file was already absent at {}.",
                secret_path.display()
            )),
            Err(error) => Err(protocol_error(
                ServiceErrorCode::SecretWriteFailed,
                format!(
                    "Failed to delete secret file {}: {error}",
                    secret_path.display()
                ),
                true,
            )),
        }
    }

    async fn get_account_login_url(&self) -> Result<String, ServiceError> {
        {
            let cache = self.guest_login_cache.read().await;
            if let Some((link, ts)) = &*cache {
                if now_milli().saturating_sub(*ts) < 15_000 {
                    return Ok(link.clone());
                }
            }
        }

        let api = self.api.read().await.clone().ok_or_else(|| {
            protocol_error(
                ServiceErrorCode::InvalidRequest,
                "playitd is not ready to generate a login URL yet".to_string(),
                true,
            )
        })?;

        let session = api.login_guest().await.map_err(|error| {
            protocol_error(
                ServiceErrorCode::Internal,
                format!("Failed to create login URL: {error:?}"),
                true,
            )
        })?;

        let link = format!(
            "https://playit.gg/login/guest-account/{}",
            session.session_key
        );
        *self.guest_login_cache.write().await = Some((link.clone(), now_milli()));
        Ok(link)
    }
}

struct RequestOutcome {
    response: ServiceResponse,
    subscribed: bool,
}

impl RequestOutcome {
    fn respond(response: ServiceResponse) -> Self {
        Self {
            response,
            subscribed: false,
        }
    }
}

fn protocol_error(code: ServiceErrorCode, message: String, retryable: bool) -> ServiceError {
    ServiceError {
        code,
        message,
        retryable,
        details: None,
    }
}

fn provisioning_unavailable_error() -> ServiceError {
    protocol_error(
        ServiceErrorCode::ProvisioningUnavailable,
        "playitd is no longer waiting for secret provisioning".to_string(),
        true,
    )
}

fn invalid_request_type_error(request_type: &str) -> ServiceError {
    ServiceError {
        code: ServiceErrorCode::InvalidRequestType,
        message: format!("unknown IPC request type: {request_type}"),
        retryable: false,
        details: Some(json!({ "request_type": request_type })),
    }
}

fn over_limit_guidance() -> String {
    format!(
        "Delete unused agents: {ACCOUNT_AGENTS_URL}\nIncrease your agent limit: {ACCOUNT_UPGRADE_URL}"
    )
}

fn secret_provisioning_state_error(lifecycle: &AgentLifecycle) -> ServiceError {
    match lifecycle {
        AgentLifecycle::WaitingForSecret => protocol_error(
            ServiceErrorCode::ProvisioningUnavailable,
            "The playit service is not ready to save a secret yet. Try setup again in a few seconds."
                .to_string(),
            true,
        ),
        AgentLifecycle::HasInvalidSecret(error) => protocol_error(
            ServiceErrorCode::ProvisioningUnavailable,
            format!(
                "The playit service is not waiting for a new secret because its current secret is invalid: {}",
                error.message
            ),
            false,
        ),
        AgentLifecycle::DisabledOverLimit(error) => protocol_error(
            ServiceErrorCode::ProvisioningUnavailable,
            format!(
                "Setup is unavailable because this account is over the agent limit.\n{}\nReason: {}",
                over_limit_guidance(),
                error.message
            ),
            false,
        ),
        AgentLifecycle::Starting => protocol_error(
            ServiceErrorCode::ProvisioningUnavailable,
            "The playit service is still starting. Try setup again in a few seconds.".to_string(),
            true,
        ),
        AgentLifecycle::Running(_) => protocol_error(
            ServiceErrorCode::ProvisioningUnavailable,
            "The playit service already has a configured secret. Run `playit reset` before provisioning a new one."
                .to_string(),
            false,
        ),
        AgentLifecycle::Stopping => protocol_error(
            ServiceErrorCode::ProvisioningUnavailable,
            "The playit service is stopping and cannot accept setup right now.".to_string(),
            true,
        ),
        AgentLifecycle::Error(error) => protocol_error(
            ServiceErrorCode::ProvisioningUnavailable,
            format!(
                "The playit service reported an error and cannot accept setup right now: {}",
                error.message
            ),
            true,
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::{IpcServer, protocol_error, try_connect};
    use interprocess::local_socket::tokio::prelude::*;
    use playit_ipc::endpoint::IpcEndpoint;
    use playit_ipc::ipc::{
        IPC_VERSION, IpcClient, IpcError, RequestEnvelope, ServerEnvelope, ServiceRequest,
        ServiceResponse, framed_parts,
    };
    use playit_ipc::model::{AgentLifecycle, ServiceErrorCode, ServiceUpdate};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    fn test_socket_path(name: &str) -> String {
        // macOS's per-user temp dir is too long for a 104-byte socket path.
        let socket_dir = if cfg!(windows) {
            std::path::PathBuf::from(r"\\.\pipe\")
        } else if cfg!(target_os = "macos") {
            std::path::PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        socket_dir
            .join(format!(
                "playitd-ipc-{name}-{}-{}.sock",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ))
            .display()
            .to_string()
    }

    async fn spawn_test_server(
        name: &str,
    ) -> (
        Arc<IpcServer>,
        CancellationToken,
        tokio::task::JoinHandle<Result<(), IpcError>>,
        String,
    ) {
        let socket_path = test_socket_path(name);
        let cancel_token = CancellationToken::new();
        let server = new_test_server(Some(socket_path.clone()), cancel_token.clone()).await;
        let listener = server.bind_listener().await.unwrap();
        let handle = tokio::spawn(server.clone().run(listener));

        (server, cancel_token, handle, socket_path)
    }

    async fn new_test_server(
        socket_path: Option<String>,
        cancel_token: CancellationToken,
    ) -> Arc<IpcServer> {
        let (event_tx, _) = broadcast::channel(8);
        Arc::new(
            IpcServer::new_with_sender(
                socket_path,
                cancel_token,
                event_tx,
                None,
                None,
                None,
                protocol_error(
                    ServiceErrorCode::ProvisioningUnavailable,
                    "provisioning unavailable".to_string(),
                    false,
                ),
                protocol_error(
                    ServiceErrorCode::SecretWriteFailed,
                    "secret reset unavailable".to_string(),
                    false,
                ),
            )
            .await
            .unwrap(),
        )
    }

    async fn shutdown_server(
        cancel_token: CancellationToken,
        handle: tokio::task::JoinHandle<Result<(), IpcError>>,
    ) {
        cancel_token.cancel();
        let _ = handle.await.unwrap();
    }

    async fn connect_raw(
        socket_path: &str,
    ) -> (
        BufReader<interprocess::local_socket::tokio::RecvHalf>,
        BufWriter<interprocess::local_socket::tokio::SendHalf>,
    ) {
        let endpoint = IpcEndpoint::parse(socket_path);
        let stream = try_connect(&endpoint).await.unwrap();
        let (reader, writer) = stream.split();
        (BufReader::new(reader), BufWriter::new(writer))
    }

    async fn read_server_envelope<R: tokio::io::AsyncBufRead + Unpin>(
        reader: &mut R,
    ) -> ServerEnvelope {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        serde_json::from_str(line.trim()).unwrap()
    }

    #[tokio::test]
    async fn stop_disconnects_clients_while_the_host_process_stays_alive() {
        let (_server, cancel_token, handle, socket_path) = spawn_test_server("stop-clients").await;
        let mut subscriber = IpcClient::connect_with_path(&socket_path).await.unwrap();
        subscriber.subscribe().await.unwrap();
        let mut controller = IpcClient::connect_with_path(&socket_path).await.unwrap();

        assert!(controller.stop().await.unwrap().accepted);
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Err(error) = subscriber.recv_update().await {
                    return error.is_connection_closed();
                }
            }
        })
        .await;
        shutdown_server(cancel_token, handle).await;
        assert_eq!(closed, Ok(true), "shutdown left an IPC client connected");
    }

    #[tokio::test]
    async fn stdio_serves_the_socket_protocol_and_stdin_eof_shuts_down() {
        let cancel_token = CancellationToken::new();
        let server = new_test_server(None, cancel_token.clone()).await;
        let (parent_stdin, daemon_stdin) = tokio::io::duplex(4096);
        let (daemon_stdout, parent_stdout) = tokio::io::duplex(4096);
        let handle = tokio::spawn({
            let server = server.clone();
            async move { server.run_stdio(daemon_stdin, daemon_stdout).await }
        });
        let (mut reader, mut writer) = framed_parts(parent_stdout, parent_stdin);

        // Hello comes first, unprompted.
        let hello = reader.read_json::<ServerEnvelope>().await.unwrap();
        assert!(matches!(hello, ServerEnvelope::Hello(_)));

        // Subscribe answers with the current snapshot.
        writer
            .write_json(&RequestEnvelope {
                ipc_version: IPC_VERSION,
                request_id: 7,
                request: ServiceRequest::Subscribe,
            })
            .await
            .unwrap();
        match reader.read_json::<ServerEnvelope>().await.unwrap() {
            ServerEnvelope::Response(response) => {
                assert_eq!(response.request_id, 7);
                let ServiceResponse::Subscribe(subscribe) = response.response else {
                    panic!("expected subscribe response, got {:?}", response.response);
                };
                assert!(matches!(
                    subscribe.snapshot.lifecycle,
                    AgentLifecycle::Starting
                ));
            }
            other => panic!("expected response frame, got {other:?}"),
        }

        // A later state change is pushed as an event.
        server
            .event_sender()
            .send(ServiceUpdate::Lifecycle(AgentLifecycle::WaitingForSecret))
            .unwrap();
        match reader.read_json::<ServerEnvelope>().await.unwrap() {
            ServerEnvelope::Event(event) => assert!(matches!(
                event.event,
                ServiceUpdate::Lifecycle(AgentLifecycle::WaitingForSecret)
            )),
            other => panic!("expected event frame, got {other:?}"),
        }

        // The parent closing stdin shuts the daemon down cleanly.
        drop(writer);
        let result = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("stdio connection did not end after stdin closed")
            .unwrap();
        assert!(result.is_ok(), "stdin EOF reported an error: {result:?}");
        assert!(cancel_token.is_cancelled(), "stdin EOF did not shut down");
    }

    #[tokio::test]
    async fn server_writes_hello_immediately() {
        let (_server, cancel_token, handle, socket_path) = spawn_test_server("hello").await;
        let mut client = IpcClient::connect_with_path(&socket_path).await.unwrap();
        assert_eq!(client.server_protocol().ipc_version, IPC_VERSION);
        assert!(!client.server_protocol().capabilities.is_empty());
        let lifecycle = client.lifecycle().await.unwrap();
        assert!(matches!(lifecycle, AgentLifecycle::Starting));
        shutdown_server(cancel_token, handle).await;
    }

    #[tokio::test]
    async fn unknown_request_type_returns_error_and_connection_stays_open() {
        let (_server, cancel_token, handle, socket_path) = spawn_test_server("unknown-type").await;
        let (mut reader, mut writer) = connect_raw(&socket_path).await;

        let hello = read_server_envelope(&mut reader).await;
        assert!(matches!(hello, ServerEnvelope::Hello(_)));

        let unknown_request = serde_json::json!({
            "ipc_version": IPC_VERSION,
            "request_id": 1,
            "request": {
                "type": "future_request",
                "data": {"flag": true}
            }
        });
        writer
            .write_all(serde_json::to_string(&unknown_request).unwrap().as_bytes())
            .await
            .unwrap();
        writer.write_all(b"\n").await.unwrap();
        writer.flush().await.unwrap();

        let response = read_server_envelope(&mut reader).await;
        match response {
            ServerEnvelope::Response(response) => match response.response {
                ServiceResponse::Error(error) => {
                    assert!(matches!(error.code, ServiceErrorCode::InvalidRequestType));
                    assert_eq!(
                        error.details.unwrap()["request_type"],
                        serde_json::Value::String("future_request".to_string())
                    );
                }
                other => panic!("expected error response, got {other:?}"),
            },
            other => panic!("expected response frame, got {other:?}"),
        }

        let valid_request = serde_json::to_string(&RequestEnvelope {
            ipc_version: IPC_VERSION,
            request_id: 2,
            request: ServiceRequest::GetState,
        })
        .unwrap();
        writer.write_all(valid_request.as_bytes()).await.unwrap();
        writer.write_all(b"\n").await.unwrap();
        writer.flush().await.unwrap();

        let response = read_server_envelope(&mut reader).await;
        match response {
            ServerEnvelope::Response(response) => {
                assert_eq!(response.request_id, 2);
                assert!(matches!(
                    response.response,
                    ServiceResponse::State(AgentLifecycle::Starting)
                ));
            }
            other => panic!("expected response frame, got {other:?}"),
        }

        shutdown_server(cancel_token, handle).await;
    }

    #[tokio::test]
    async fn invalid_payload_for_known_request_returns_invalid_request() {
        let (_server, cancel_token, handle, socket_path) =
            spawn_test_server("invalid-payload").await;
        let (mut reader, mut writer) = connect_raw(&socket_path).await;

        let _ = read_server_envelope(&mut reader).await;

        let invalid_request = serde_json::json!({
            "ipc_version": IPC_VERSION,
            "request_id": 1,
            "request": {
                "type": "set_secret"
            }
        });
        writer
            .write_all(serde_json::to_string(&invalid_request).unwrap().as_bytes())
            .await
            .unwrap();
        writer.write_all(b"\n").await.unwrap();
        writer.flush().await.unwrap();

        let response = read_server_envelope(&mut reader).await;
        match response {
            ServerEnvelope::Response(response) => match response.response {
                ServiceResponse::Error(error) => {
                    assert!(matches!(error.code, ServiceErrorCode::InvalidRequest));
                    assert!(error.message.contains("set_secret"));
                }
                other => panic!("expected error response, got {other:?}"),
            },
            other => panic!("expected response frame, got {other:?}"),
        }

        shutdown_server(cancel_token, handle).await;
    }

    #[tokio::test]
    async fn mismatched_ipc_version_returns_unsupported_protocol() {
        let (_server, cancel_token, handle, socket_path) =
            spawn_test_server("version-mismatch").await;
        let (mut reader, mut writer) = connect_raw(&socket_path).await;

        let _ = read_server_envelope(&mut reader).await;

        let request = serde_json::to_string(&RequestEnvelope {
            ipc_version: IPC_VERSION + 1,
            request_id: 1,
            request: ServiceRequest::GetState,
        })
        .unwrap();
        writer.write_all(request.as_bytes()).await.unwrap();
        writer.write_all(b"\n").await.unwrap();
        writer.flush().await.unwrap();

        let response = read_server_envelope(&mut reader).await;
        match response {
            ServerEnvelope::Response(response) => match response.response {
                ServiceResponse::Error(error) => {
                    assert!(matches!(error.code, ServiceErrorCode::UnsupportedProtocol));
                }
                other => panic!("expected error response, got {other:?}"),
            },
            other => panic!("expected response frame, got {other:?}"),
        }

        shutdown_server(cancel_token, handle).await;
    }
}
