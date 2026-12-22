use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use playit_agent_proto::control_feed::{ControlFeed, NewClient};
use playit_agent_proto::control_messages::{ControlResponse, UdpChannelDetails};

use crate::agent_control::errors::TryTimeoutHelper;
use crate::agent_control::established_control::EstablishedControl;
use crate::utils::now_milli;

use super::address_selector::AddressSelector;
use super::connected_control::ConnectedControl;
use super::errors::SetupError;
use super::{AuthResource, PacketIO};

pub struct MaintainedControl<I: PacketIO, A: AuthResource> {
    control: EstablishedControl<A, I>,
    last_keep_alive: u64,
    last_ping: u64,
    last_pong: u64,
    last_udp_auth: u64,
    last_control_targets: Vec<SocketAddr>,
}

impl<I: PacketIO, A: AuthResource> MaintainedControl<I, A> {
    pub async fn setup(io: I, auth: A) -> Result<Self, SetupError> {
        let addresses = auth.get_control_addresses().await?;
        let setup = AddressSelector::new(addresses.clone(), io)
            .connect_to_first()
            .try_timeout(Duration::from_secs(10))
            .await?;

        let control_channel = setup
            .auth_into_established(auth)
            .try_timeout(Duration::from_secs(10))
            .await?;

        Ok(MaintainedControl {
            control: control_channel,
            last_keep_alive: 0,
            last_ping: 0,
            last_pong: 0,
            last_udp_auth: 0,
            last_control_targets: addresses,
        })
    }

    pub async fn reload_control_addr<E: Into<SetupError>, C: Future<Output = Result<I, E>>>(
        &mut self,
        create_io: C,
    ) -> Result<bool, SetupError> {
        let addresses = self
            .control
            .auth
            .get_control_addresses()
            .try_timeout(Duration::from_secs(5))
            .await?;

        /* an expired session can be stuck on a dead NAT mapping. Only a new socket gets a new mapping. */
        let expired = self.control.is_expired().is_some();
        if !expired && self.last_control_targets == addresses {
            return Ok(false);
        }

        let new_io = async { create_io.await.map_err(|e| e.into()) }
            .try_timeout(Duration::from_secs(5))
            .await?;

        let connected = AddressSelector::new(addresses.clone(), new_io)
            .connect_to_first()
            .try_timeout(Duration::from_secs(10))
            .await?;

        let updated = self
            .replace_connection(connected, expired)
            .try_timeout(Duration::from_secs(5))
            .await?;

        self.last_control_targets = addresses;
        Ok(updated)
    }

    pub async fn replace_connection(
        &mut self,
        mut connected: ConnectedControl<I>,
        force: bool,
    ) -> Result<bool, SetupError> {
        if !force
            && self.control.conn.pong_latest.client_addr.ip()
                == connected.pong_latest.client_addr.ip()
            && self.control.conn.pong_latest.tunnel_addr == connected.pong_latest.tunnel_addr
        {
            return Ok(false);
        }

        let registered = connected
            .authenticate(&self.control.auth)
            .try_timeout(Duration::from_secs(10))
            .await?;

        tracing::info!(old = %self.control.conn.pong_latest.tunnel_addr, new = %connected.pong_latest.tunnel_addr, "update control address");
        connected.reset_established(&mut self.control, registered);

        Ok(true)
    }

    pub async fn send_udp_session_auth(&mut self, now_ms: u64, min_wait_ms: u64) -> bool {
        if now_ms < self.last_udp_auth + min_wait_ms {
            return false;
        }

        self.last_udp_auth = now_ms;
        if let Err(error) = self
            .control
            .send_setup_udp_channel(1)
            .try_timeout(Duration::from_secs(5))
            .await
        {
            tracing::error!(?error, "failed to send setup udp channel request");
        }

        true
    }

    pub async fn update(&mut self) -> Option<TunnelControlEvent> {
        if let Some(reason) = self.control.is_expired() {
            tracing::warn!(?reason, "control session expired; reconnecting");

            if let Err(error) = self
                .control
                .authenticate()
                .try_timeout(Duration::from_secs(5))
                .await
            {
                tracing::error!(?error, "failed to authenticate");
                tokio::time::sleep(Duration::from_secs(2)).await;
                return None;
            }
        }

        let now = now_milli();
        if now - self.last_ping > 1_000 {
            self.last_ping = now;

            if let Err(error) = self
                .control
                .send_ping(200, now)
                .try_timeout(Duration::from_secs(1))
                .await
            {
                tracing::error!(?error, "failed to send ping");
            }
        }

        let time_till_expire = self.control.get_expire_at().max(now) - now;
        tracing::trace!(time_till_expire, "time till expire");

        /* keep alive every 60s or every 10s if expiring soon */
        let interval = if time_till_expire < 30_000 {
            10_000
        } else {
            60_000
        };

        if interval < now - self.last_keep_alive {
            self.last_keep_alive = now;

            tracing::debug!(time_till_expire, "send KeepAlive");
            if let Err(error) = self
                .control
                .send_keep_alive(100)
                .try_timeout(Duration::from_secs(1))
                .await
            {
                tracing::error!(?error, "failed to send KeepAlive");
            }
        }

        let mut timeouts = 0;

        for _ in 0..30 {
            match tokio::time::timeout(Duration::from_millis(100), self.control.recv_feed_msg())
                .await
            {
                Ok(Ok(ControlFeed::NewClient(new_client))) => {
                    return Some(TunnelControlEvent::NewClient(new_client));
                }
                Ok(Ok(ControlFeed::NewClientOld(new_client))) => {
                    return Some(TunnelControlEvent::NewClient(new_client.into()));
                }
                Ok(Ok(ControlFeed::Response(msg))) => match msg.content {
                    ControlResponse::UdpChannelDetails(details) => {
                        return Some(TunnelControlEvent::UdpChannelDetails(details));
                    }
                    ControlResponse::Unauthorized => {
                        tracing::debug!("session no longer authorized");
                        self.control.set_expired();
                    }
                    ControlResponse::Pong(pong) => {
                        self.last_pong = now_milli();

                        if pong.client_addr != self.control.pong_at_auth.client_addr {
                            tracing::debug!(
                                new_client = %pong.client_addr,
                                old_client = %self.control.pong_at_auth.client_addr,
                                "client ip changed"
                            );
                        }
                    }
                    msg => {
                        tracing::debug!(?msg, "got response");
                    }
                },
                Ok(Err(error)) => {
                    tracing::error!(?error, "failed to parse response");
                }
                Err(_) => {
                    timeouts += 1;

                    if timeouts >= 10 {
                        tracing::trace!("feed recv timeout");
                        break;
                    }
                }
            }
        }

        if self.last_pong != 0 && now_milli() - self.last_pong > 6_000 {
            tracing::warn!("timeout waiting for pong");

            self.last_pong = 0;
            self.control.set_expired();
        }

        None
    }
}

pub enum TunnelControlEvent {
    NewClient(NewClient),
    UdpChannelDetails(UdpChannelDetails),
}

#[cfg(test)]
mod test {
    use message_encoding::MessageEncoding;
    use playit_agent_proto::AgentSessionId;
    use playit_agent_proto::control_messages::{AgentRegistered, ControlRequest, Pong};
    use playit_agent_proto::rpc::ControlRpcMessage;
    use tokio::net::UdpSocket;

    use super::*;
    use crate::agent_control::SignedAgentKey;

    #[derive(Clone)]
    struct FakeAuth {
        server_addr: SocketAddr,
    }

    impl AuthResource for FakeAuth {
        async fn authenticate(&self, _pong: &Pong) -> Result<SignedAgentKey, SetupError> {
            /* the fake server registers any request that is not a ping, so a keep alive will do */
            let mut bytes = Vec::new();
            ControlRequest::AgentKeepAlive(session_id()).write_to(&mut bytes)?;
            Ok(SignedAgentKey {
                key: hex::encode(bytes),
            })
        }

        async fn get_control_addresses(&self) -> Result<Vec<SocketAddr>, SetupError> {
            Ok(vec![self.server_addr])
        }
    }

    fn session_id() -> AgentSessionId {
        AgentSessionId {
            session_id: 1,
            account_id: 1,
            agent_id: 1,
        }
    }

    /// Answers each ping with a pong and each other request with a registered session.
    async fn start_fake_server() -> SocketAddr {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let tunnel_addr = socket.local_addr().unwrap();

        tokio::spawn(async move {
            let mut buffer = [0u8; 2048];
            loop {
                let (len, client_addr) = socket.recv_from(&mut buffer).await.unwrap();
                let request =
                    ControlRpcMessage::<ControlRequest>::read_from(&mut &buffer[..len]).unwrap();

                let now = now_milli();
                let expires_at = now + 90_000;
                let content = match request.content {
                    ControlRequest::Ping(ping) => ControlResponse::Pong(Pong {
                        request_now: ping.now,
                        server_now: now,
                        server_id: 1,
                        data_center_id: 1,
                        client_addr,
                        tunnel_addr,
                        session_expire_at: Some(expires_at),
                    }),
                    _ => ControlResponse::AgentRegistered(AgentRegistered {
                        id: session_id(),
                        expires_at,
                    }),
                };

                let mut response = Vec::new();
                ControlFeed::Response(ControlRpcMessage {
                    request_id: request.request_id,
                    content,
                })
                .write_to(&mut response)
                .unwrap();
                socket.send_to(&response, client_addr).await.unwrap();
            }
        });

        tunnel_addr
    }

    #[tokio::test]
    async fn expired_session_moves_to_new_socket_when_control_addresses_are_unchanged() {
        let auth = FakeAuth {
            server_addr: start_fake_server().await,
        };
        let old_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let old_addr = old_socket.local_addr().unwrap();
        let mut control = MaintainedControl::setup(old_socket, auth).await.unwrap();

        /* a live session keeps its socket */
        let replaced = control
            .reload_control_addr(UdpSocket::bind("127.0.0.1:0"))
            .await
            .unwrap();
        assert!(!replaced);
        assert_eq!(control.control.pong_at_auth.client_addr, old_addr);

        /* an expired session registers from the new socket */
        control.control.set_expired();
        let new_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let new_addr = new_socket.local_addr().unwrap();
        let replaced = control
            .reload_control_addr(async { Ok::<_, SetupError>(new_socket) })
            .await
            .unwrap();
        assert!(replaced);
        assert_eq!(control.control.pong_at_auth.client_addr, new_addr);
        assert_eq!(control.control.is_expired(), None);
    }
}
