//! Tokio side of the window: keeps a live subscription to playitd and runs commands that
//! need the network or their own IPC connection. Results flow back to GPUI as events.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use playit_api_client::PlayitApi;
use playit_api_client::api::{
    AgentLinkStatus, AgentLinkStatusError, AgentLinkSubmitError, ApiError, ReqAgentsLinkStatusV1,
};
use playit_ipc::ipc::IpcClient;
use playit_ipc::model::{ServiceUpdate, SubscribeResponse};
use playitd::VersionDetails;
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;

const RECONNECT_DELAY: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum BackendEvent {
    Subscribed(Box<SubscribeResponse>),
    Update(ServiceUpdate),
    /// playitd didn't answer, so the window is asking the OS to start the installed service.
    StartingService,
    Unreachable {
        error: String,
        /// Why starting the installed service failed, when the window tried.
        start_error: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupStep {
    EnterCode(Option<CodeError>),
    CheckingCode,
    WaitingForApproval { url: String, reconnecting: bool },
    Approved,
    UpdateRequired,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeError {
    Invalid,
    NotFound,
    Expired,
    AlreadyUsed,
    Unavailable,
}

#[derive(Debug)]
pub enum UiCommand {
    SubmitLinkCode {
        code: String,
        updates: UnboundedSender<SetupStep>,
        finish: oneshot::Receiver<()>,
    },
    ResetSecret,
    /// Open the guest account's one-click login link, which the daemon creates on request.
    OpenGuestLogin,
    /// Skip the remaining reconnect delay and try the daemon again now. Where starting the
    /// service needs no password, this also starts it if it still isn't running.
    Reconnect,
    /// Start the installed service, which may ask for an administrator password.
    StartService,
    /// Add this user to the playit group, which asks for an administrator password.
    #[cfg(target_os = "linux")]
    GrantAccess,
}

/// Results of commands the window has to act on, like opening a link or showing an error.
#[derive(Debug)]
pub enum CommandOutcome {
    OpenUrl(String),
    Failed(String),
}

/// Starting the Linux service needs root, so systemd asks for a password. There the window
/// starts it only when the user presses Start service; on Windows and macOS it needs none.
pub const START_NEEDS_PASSWORD: bool = cfg!(target_os = "linux");

/// Wakes the subscription loop early. `start_service` asks it to also try starting the
/// installed service: when the user asks, and, where that needs no password, at launch and on
/// each retry. Once connected it is cleared, so a service the user stops later stays stopped.
struct Reconnect {
    notify: Notify,
    start_service: AtomicBool,
}

pub fn spawn(
    runtime: &tokio::runtime::Handle,
    socket_path: String,
    manage_service: bool,
    events: UnboundedSender<BackendEvent>,
    commands: UnboundedReceiver<UiCommand>,
    outcomes: UnboundedSender<CommandOutcome>,
) {
    let reconnect = Arc::new(Reconnect {
        notify: Notify::new(),
        start_service: AtomicBool::new(manage_service && !START_NEEDS_PASSWORD),
    });
    runtime.spawn(run_subscription(
        socket_path.clone(),
        manage_service,
        events,
        reconnect.clone(),
    ));
    runtime.spawn(run_commands(socket_path, commands, outcomes, reconnect));
}

async fn run_subscription(
    socket_path: String,
    manage_service: bool,
    events: UnboundedSender<BackendEvent>,
    reconnect: Arc<Reconnect>,
) {
    let mut start_error = None;
    loop {
        let mut connected = false;
        let error = match subscribe(&socket_path, &events, &mut connected).await {
            Ok(()) => return,
            Err(error) => error,
        };
        if connected {
            reconnect.start_service.store(false, Ordering::Relaxed);
            start_error = None;
        }

        if manage_service && reconnect.start_service.swap(false, Ordering::Relaxed) {
            if events.send(BackendEvent::StartingService).is_err() {
                return;
            }
            start_error = start_installed_service(&socket_path).await.err();
            if start_error.is_none() {
                continue;
            }
        }

        let event = BackendEvent::Unreachable {
            error,
            start_error: start_error.clone(),
        };
        if events.send(event).is_err() {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(RECONNECT_DELAY) => {}
            _ = reconnect.notify.notified() => {}
        }
    }
}

/// Asks the OS to start the installed playit service and waits until it answers.
#[cfg(not(target_os = "linux"))]
async fn start_installed_service(_socket_path: &str) -> Result<(), String> {
    playitd::manager::ensure_installed_service_running()
        .await
        .map_err(|error| error.to_string())
}

/// Asks systemd to start the playit service and waits until it answers. The shared helper
/// runs `sudo`, which would ask for a password on whatever terminal launched the window, so
/// this asks systemd directly; desktops show their own polkit password dialog.
#[cfg(target_os = "linux")]
async fn start_installed_service(socket_path: &str) -> Result<(), String> {
    const START_TIMEOUT: Duration = Duration::from_secs(30);

    let output = tokio::process::Command::new("systemctl")
        .args(["start", "playit"])
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|error| format!("Could not run systemctl: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = stderr.trim();
        return Err(if reason.is_empty() {
            format!("`systemctl start playit` failed ({})", output.status)
        } else {
            reason.to_string()
        });
    }

    let deadline = tokio::time::Instant::now() + START_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        if IpcClient::is_running(socket_path).await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(format!(
        "The playit service started but didn't answer within {} seconds",
        START_TIMEOUT.as_secs()
    ))
}

/// Adds the current user to the playit group through pkexec, which shows the desktop's own
/// password dialog. playitd reads group membership from the account database on each
/// connection, so the window can connect right after, without logging out. `Err(None)` means
/// the user closed the password dialog.
#[cfg(target_os = "linux")]
async fn join_playit_group() -> Result<(), Option<String>> {
    const GROUP: &str = "playit";
    // pkexec looks programs up in the caller's PATH, which often leaves out the sbin folders.
    const USERMOD_PATHS: [&str; 3] = ["/usr/sbin/usermod", "/sbin/usermod", "/usr/bin/usermod"];

    let uid = playitd::unix_account::effective_uid();
    let username = playitd::unix_account::username_by_uid(uid)
        .ok_or_else(|| Some(format!("Could not find the name of user {uid}")))?;
    let usermod = USERMOD_PATHS
        .into_iter()
        .find(|path| std::path::Path::new(path).exists())
        .ok_or_else(|| {
            Some(
                "usermod isn't installed, so add your user to the playit group from a terminal"
                    .to_string(),
            )
        })?;

    let output = tokio::process::Command::new("pkexec")
        .args([usermod, "-a", "-G", GROUP, &username])
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|error| Some(format!("Could not run pkexec: {error}")))?;
    match output.status.code() {
        Some(0) => Ok(()),
        // pkexec exits 126 when the password dialog is dismissed.
        Some(126) => Err(None),
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let reason = stderr.trim();
            Err(Some(if reason.is_empty() {
                format!(
                    "Adding {username} to the playit group failed ({})",
                    output.status
                )
            } else {
                format!("Adding {username} to the playit group failed: {reason}")
            }))
        }
    }
}

/// Streams updates until the connection drops, setting `connected` once playitd answers.
/// Returns `Ok` only once the window is gone.
async fn subscribe(
    socket_path: &str,
    events: &UnboundedSender<BackendEvent>,
    connected: &mut bool,
) -> Result<(), String> {
    let mut client = IpcClient::connect_with_path(socket_path)
        .await
        .map_err(|error| error.to_string())?;
    let snapshot = client
        .subscribe()
        .await
        .map_err(|error| error.to_string())?;
    *connected = true;
    if events
        .send(BackendEvent::Subscribed(Box::new(snapshot)))
        .is_err()
    {
        return Ok(());
    }

    loop {
        let update = client
            .recv_update()
            .await
            .map_err(|error| format!("Connection lost: {error}"))?;
        if events.send(BackendEvent::Update(update)).is_err() {
            return Ok(());
        }
    }
}

async fn run_commands(
    socket_path: String,
    mut commands: UnboundedReceiver<UiCommand>,
    outcomes: UnboundedSender<CommandOutcome>,
    reconnect: Arc<Reconnect>,
) {
    while let Some(command) = commands.recv().await {
        match command {
            UiCommand::SubmitLinkCode {
                code,
                updates,
                finish,
            } => {
                tokio::spawn(run_setup(socket_path.clone(), code, updates, finish));
            }
            UiCommand::ResetSecret => {
                let socket_path = socket_path.clone();
                let outcomes = outcomes.clone();
                tokio::spawn(async move {
                    if let Err(error) = reset_secret(&socket_path).await {
                        let _ = outcomes.send(CommandOutcome::Failed(error));
                    }
                });
            }
            UiCommand::Reconnect => {
                if !START_NEEDS_PASSWORD {
                    reconnect.start_service.store(true, Ordering::Relaxed);
                }
                reconnect.notify.notify_one();
            }
            UiCommand::StartService => {
                reconnect.start_service.store(true, Ordering::Relaxed);
                reconnect.notify.notify_one();
            }
            #[cfg(target_os = "linux")]
            UiCommand::GrantAccess => {
                let outcomes = outcomes.clone();
                let reconnect = reconnect.clone();
                tokio::spawn(async move {
                    match join_playit_group().await {
                        Ok(()) => reconnect.notify.notify_one(),
                        Err(Some(error)) => {
                            let _ = outcomes.send(CommandOutcome::Failed(error));
                        }
                        Err(None) => {}
                    }
                });
            }
            UiCommand::OpenGuestLogin => {
                let socket_path = socket_path.clone();
                let outcomes = outcomes.clone();
                tokio::spawn(async move {
                    let _ = outcomes.send(match account_login_url(&socket_path).await {
                        Ok(url) => CommandOutcome::OpenUrl(url),
                        Err(error) => CommandOutcome::Failed(error),
                    });
                });
            }
        }
    }
}

async fn reset_secret(socket_path: &str) -> Result<(), String> {
    let mut client = IpcClient::connect_with_path(socket_path)
        .await
        .map_err(|error| format!("Could not reach playit: {error}"))?;
    let response = client
        .reset_secret()
        .await
        .map_err(|error| format!("Failed to reset secret: {error}"))?;
    if response.accepted {
        Ok(())
    } else {
        Err(response
            .message
            .unwrap_or_else(|| "playitd rejected the reset request".to_string()))
    }
}

async fn account_login_url(socket_path: &str) -> Result<String, String> {
    let mut client = IpcClient::connect_with_path(socket_path)
        .await
        .map_err(|error| format!("Could not reach playit: {error}"))?;
    client
        .get_account_login_url()
        .await
        .map(|response| response.login_url)
        .map_err(|error| format!("Could not open your playit account: {error}"))
}

/// Links this computer with a code from playit.gg and hands its secret to the daemon,
/// mirroring `playit setup` in the CLI.
async fn run_setup(
    socket_path: String,
    code: String,
    updates: UnboundedSender<SetupStep>,
    finish: oneshot::Receiver<()>,
) {
    // Each attempt has its own receiver. Going back closes it, including during a request.
    let result = tokio::select! {
        _ = updates.closed() => return,
        result = link_agent(code, &updates) => result,
    };
    let secret = match result {
        Ok(secret) => secret,
        Err(step) => {
            let _ = updates.send(step);
            return;
        }
    };
    if confirm_approval(&updates, finish).await
        && let Err(error) = provision_secret(&socket_path, &secret).await
    {
        let _ = updates.send(SetupStep::Failed(error));
    }
}

/// Approval can race with "Use another code". Wait for the window to accept
/// this attempt before writing its secret to the daemon.
async fn confirm_approval(
    updates: &UnboundedSender<SetupStep>,
    finish: oneshot::Receiver<()>,
) -> bool {
    updates.send(SetupStep::Approved).is_ok() && finish.await.is_ok()
}

/// Trades the code for a secret key and waits for the user to approve it in the browser. The
/// key does not authenticate until then. `Err` is the step to show instead.
async fn link_agent(
    code: String,
    updates: &UnboundedSender<SetupStep>,
) -> Result<String, SetupStep> {
    let api_base = std::env::var("API_BASE").unwrap_or_else(|_| "https://api.playit.gg".into());
    let api = PlayitApi::create(api_base, None);
    let request = VersionDetails::from_cargo_package()
        .and_then(|version| version.link_submit_request(code))
        .map_err(SetupStep::Failed)?;

    let timeout = Duration::from_secs(15);
    let linked = match tokio::time::timeout(timeout, api.v1_agents_link_submit(request)).await {
        Ok(Ok(linked)) => linked,
        Ok(Err(ApiError::Fail(error))) => return Err(refused_code_step(error)),
        _ => return Err(SetupStep::EnterCode(Some(CodeError::Unavailable))),
    };
    let waiting = |reconnecting| {
        let _ = updates.send(SetupStep::WaitingForApproval {
            url: linked.approval_url.clone(),
            reconnecting,
        });
    };
    let mut reconnecting = false;
    waiting(false);
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let status = api.v1_agents_link_status(ReqAgentsLinkStatusV1 {
            agent_secret_key: linked.agent_secret_key.clone(),
        });
        let retrying = match tokio::time::timeout(timeout, status).await {
            Ok(Ok(response)) => match response.status {
                AgentLinkStatus::Pending => false,
                AgentLinkStatus::Approved => return Ok(linked.agent_secret_key),
                AgentLinkStatus::Rejected => {
                    return Err(SetupStep::Failed(
                        "This connection was declined in the browser.".into(),
                    ));
                }
                AgentLinkStatus::Expired => {
                    return Err(SetupStep::Failed(
                        "Approval expired. Get a new setup code to try again.".into(),
                    ));
                }
            },
            Ok(Err(ApiError::Fail(AgentLinkStatusError::AgentNotFound))) => {
                return Err(SetupStep::Failed(
                    "This computer was removed from your account before approval.".into(),
                ));
            }
            _ => true,
        };
        if retrying != reconnecting {
            reconnecting = retrying;
            waiting(reconnecting);
        }
    }
}

fn refused_code_step(error: AgentLinkSubmitError) -> SetupStep {
    let error = match error {
        AgentLinkSubmitError::CodeNotFound => CodeError::NotFound,
        AgentLinkSubmitError::CodeExpired => CodeError::Expired,
        AgentLinkSubmitError::CodeAlreadyUsed => CodeError::AlreadyUsed,
        AgentLinkSubmitError::AgentVersionNotFound => return SetupStep::UpdateRequired,
    };
    SetupStep::EnterCode(Some(error))
}

async fn provision_secret(socket_path: &str, secret: &str) -> Result<(), String> {
    let mut client = IpcClient::connect_with_path(socket_path)
        .await
        .map_err(|error| format!("Could not reach playit: {error}"))?;
    let response = client
        .set_secret(secret)
        .await
        .map_err(|error| format!("Failed to save the agent secret: {error}"))?;
    if response.accepted {
        Ok(())
    } else {
        Err(response
            .message
            .unwrap_or_else(|| "playitd rejected the secret".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn switching_codes_discards_an_approval_already_in_flight() {
        let (updates, mut steps) = tokio::sync::mpsc::unbounded_channel();
        let (confirm, finish) = oneshot::channel();
        let (accepted, ()) = tokio::join!(confirm_approval(&updates, finish), async {
            assert_eq!(steps.recv().await, Some(SetupStep::Approved));
            // The window discarded this attempt before applying the queued update.
            drop(confirm);
        });
        assert!(!accepted);
    }

    #[test]
    fn version_errors_offer_an_update_and_expired_codes_allow_reentry() {
        assert_eq!(
            refused_code_step(AgentLinkSubmitError::AgentVersionNotFound),
            SetupStep::UpdateRequired,
        );
        assert_eq!(
            refused_code_step(AgentLinkSubmitError::CodeExpired),
            SetupStep::EnterCode(Some(CodeError::Expired)),
        );
    }
}
