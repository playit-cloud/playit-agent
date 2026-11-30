use std::{
    collections::HashMap,
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use governor::{DefaultDirectRateLimiter, Quota, RateLimiter};
use playit_api_client::api::ProxyProtocol;
use slab::Slab;
use tokio::{
    net::UdpSocket,
    sync::mpsc::{Receiver, channel},
};

use crate::network::{
    lan_address::LanAddress,
    origin_lookup::{OriginLookup, OriginResource},
    outgoing_ipv4::outgoing_ipv4,
    proxy_protocol::{ProxyProtocolHeader, UDP_PROXY_PROTOCOL_MAX_LEN},
};
use crate::stats::AgentStats;
use playit_agent_proto::udp_proto::{UdpFlow, UdpFlowExtension};

use super::{
    packets::{PACKET_LEN, Packet, Packets},
    udp_errors::udp_errors,
    udp_receiver::{UdpReceivedPacket, UdpReceiver, UdpReceiverSetup},
    udp_settings::UdpSettings,
};

pub struct UdpClients {
    lookup: Arc<OriginLookup>,

    virtual_client_lookup: HashMap<UdpClientKey, usize>,
    virtual_clients: Slab<Client>,
    next_client_generation: AtomicU32,
    setup: UdpReceiverSetup,
    rx: Receiver<UdpReceivedPacket>,

    new_client_limiter: DefaultDirectRateLimiter,
    stats: AgentStats,

    outgoing_ipv4: OutgoingIpv4Lookup,
    /* set while the lookup is failing, so an outage is logged once and not per packet */
    outgoing_ipv4_failed: bool,
}

type OutgoingIpv4Lookup = Box<dyn Fn() -> io::Result<Ipv4Addr> + Send + Sync>;

struct Client {
    id: u64,
    key: UdpClientKey,
    socket: Arc<UdpSocket>,
    target_addr: SocketAddr,
    port_offset: u16,
    flow: UdpFlow,
    proxy_datagram: Option<ProxyDatagram>,

    /* when dropped, rx task get killed */
    receiver: UdpReceiver,

    from_tunnel_ts: u64,
    from_origin_ts: u64,
}

struct ProxyDatagram {
    header_len: usize,
    buffer: Vec<u8>,
}

impl ProxyDatagram {
    fn new(flow: &UdpFlow) -> Self {
        let mut buffer = Vec::with_capacity(PACKET_LEN + UDP_PROXY_PROTOCOL_MAX_LEN);
        ProxyProtocolHeader::from_udp_flow(flow)
            .write_v2_udp(&mut buffer)
            .expect("failed to write proxy protocol header to Vec");
        Self {
            header_len: buffer.len(),
            buffer,
        }
    }

    fn encode(&mut self, payload: &[u8]) -> &[u8] {
        self.buffer.truncate(self.header_len);
        self.buffer.extend_from_slice(payload);
        &self.buffer
    }
}

impl Client {
    async fn send_to_origin(&mut self, payload: &[u8]) -> std::io::Result<usize> {
        let datagram = match &mut self.proxy_datagram {
            Some(proxy) => proxy.encode(payload),
            None => payload,
        };
        self.socket.send_to(datagram, self.target_addr).await
    }
}

#[derive(Debug, PartialEq, Eq, Hash, Clone)]
struct UdpClientKey {
    source_addr: SocketAddr,
    destination_addr: SocketAddr,
    tunnel_id: u64,
}

impl UdpClientKey {
    pub async fn create_socket(
        &self,
        special_lan: bool,
        target_addr: SocketAddr,
    ) -> std::io::Result<UdpSocket> {
        LanAddress::udp_socket(special_lan, self.source_addr, target_addr, self.tunnel_id).await
    }
}

fn build_quota(settings: &UdpSettings) -> Quota {
    let rate = NonZeroU32::new(settings.new_client_ratelimit).unwrap_or_else(|| {
        tracing::warn!("invalid udp new client rate limit of 0, clamping to 1");
        NonZeroU32::MIN
    });
    let burst = NonZeroU32::new(settings.new_client_ratelimit_burst).unwrap_or_else(|| {
        tracing::warn!("invalid udp new client burst of 0, clamping to 1");
        NonZeroU32::MIN
    });

    Quota::per_second(rate).allow_burst(burst)
}

fn pack_client_id(slot: u32, generation: u32) -> u64 {
    ((generation as u64) << 32) | (slot as u64)
}

fn unpack_slot(id: u64) -> usize {
    (id as u32) as usize
}

impl UdpClients {
    pub fn new(
        settings: UdpSettings,
        lookup: Arc<OriginLookup>,
        packets: Packets,
        stats: AgentStats,
    ) -> Self {
        let (origin_tx, origin_rx) = channel(2048);

        UdpClients {
            lookup,
            virtual_client_lookup: HashMap::new(),
            virtual_clients: Slab::with_capacity(2048),
            next_client_generation: AtomicU32::new(1),
            setup: UdpReceiverSetup {
                output: origin_tx,
                packets,
            },
            rx: origin_rx,
            new_client_limiter: RateLimiter::direct(build_quota(&settings)),
            stats,
            outgoing_ipv4: Box::new(outgoing_ipv4),
            outgoing_ipv4_failed: false,
        }
    }

    /// Replaces how this machine's outgoing IPv4 address is found.
    pub fn with_outgoing_ipv4_lookup(
        mut self,
        lookup: impl Fn() -> io::Result<Ipv4Addr> + Send + Sync + 'static,
    ) -> Self {
        self.outgoing_ipv4 = Box::new(lookup);
        self
    }

    pub async fn clear_old(&mut self, now_ms: u64) {
        let mut to_remove = Vec::new();

        for (slot, client) in self.virtual_clients.iter_mut() {
            let receiver_closed = client.receiver.is_closed();
            let since_origin = now_ms.saturating_sub(client.from_origin_ts);
            let since_tunnel = now_ms.saturating_sub(client.from_tunnel_ts);

            let remove = {
                receiver_closed
                ||
                /* both haven't seen action in over 1m */
                60_000 < since_tunnel && 60_000 < since_origin
                /* either side has no traffic in 1.5m */
                || 90_000 < since_tunnel
                || 90_000 < since_origin
            };

            if remove {
                to_remove.push(slot);
            }
        }

        to_remove.sort_unstable();
        to_remove.reverse();

        for slot in to_remove {
            let client = self.virtual_clients.remove(slot);
            let removed = self.virtual_client_lookup.remove(&client.key).unwrap();
            assert_eq!(removed, slot);
            client.receiver.shutdown().await;
        }

        // Update active UDP count
        self.stats.set_udp(self.virtual_clients.len() as u32);
    }

    pub async fn recv_origin_packet(&mut self) -> UdpReceivedPacket {
        self.rx
            .recv()
            .await
            .expect("should never close with local reference")
    }

    pub async fn dispatch_origin_packet(
        &mut self,
        now_ms: u64,
        packet: UdpReceivedPacket,
    ) -> Option<(UdpFlow, Packet)> {
        let Some(client) = self.virtual_clients.get_mut(unpack_slot(packet.rx_id)) else {
            udp_errors().origin_client_missing.inc();
            return None;
        };

        if client.id != packet.rx_id {
            udp_errors().origin_reject_bad_id.inc();
            return None;
        }

        if packet.from != client.target_addr {
            udp_errors().origin_reject_addr_differ.inc();
            return None;
        }

        let port_offset = client.port_offset;

        client.from_origin_ts = now_ms;

        // Track bytes going out (from origin to tunnel)
        let packet_len = packet.packet.len() as u64;
        self.stats.add_bytes_out(packet_len);

        let mut flow = client.flow;
        match &mut flow {
            UdpFlow::V4 {
                src,
                extension: Some(ext),
                ..
            } => {
                *src = SocketAddrV4::new(*src.ip(), src.port() + port_offset);
                ext.port_offset = port_offset;
            }
            UdpFlow::V6 {
                src,
                extension: Some(ext),
                ..
            } => {
                src.1 += port_offset;
                ext.port_offset = port_offset;
            }
            _ => unreachable!(),
        }

        Some((flow, packet.packet))
    }

    pub async fn handle_tunneled_packet(&mut self, now_ms: u64, flow: UdpFlow, packet: Packet) {
        let Some(extension) = flow.extension().copied() else {
            return;
        };
        let Some(origin) = self.lookup.lookup(extension.tunnel_id.get(), false).await else {
            return;
        };

        let key = UdpClientKey {
            source_addr: flow.src(),
            destination_addr: flow.dst(),
            tunnel_id: extension.tunnel_id.get(),
        };

        if self.live_client(&key).is_some() {
            if let Some(&slot) = self.virtual_client_lookup.get(&key) {
                self.forward_to_client(now_ms, slot, extension, &packet)
                    .await;
            }
            return;
        }
        if let Some(&slot) = self.virtual_client_lookup.get(&key) {
            self.remove_client(&key, slot);
        }
        if self.new_client_limiter.check().is_err() {
            udp_errors().new_client_ratelimit.inc();
            return;
        }
        let Some(mut target_addr) = origin.resolve_local(extension.port_offset).await else {
            return;
        };
        if origin.udp_needs_outgoing_ipv4(target_addr) {
            let Some(ip) = self.find_outgoing_ipv4(key.tunnel_id) else {
                udp_errors().origin_no_outgoing_ipv4.inc();
                return;
            };
            target_addr = SocketAddr::from((ip, target_addr.port()));
        }
        self.create_client(now_ms, key, flow, extension, packet, &origin, target_addr)
            .await;
    }

    /// Asks for the address on every new flow, because it can change while the agent runs.
    fn find_outgoing_ipv4(&mut self, tunnel_id: u64) -> Option<Ipv4Addr> {
        let result = (self.outgoing_ipv4)();
        if let Ok(ip) = result
            && !ip.is_loopback()
            && !ip.is_unspecified()
        {
            self.outgoing_ipv4_failed = false;
            return Some(ip);
        }

        if !self.outgoing_ipv4_failed {
            self.outgoing_ipv4_failed = true;
            tracing::error!(
                ?result,
                tunnel_id,
                "no outgoing IPv4 address for this machine; dropping new UDP flows to the local Bedrock server until there is one"
            );
        }
        None
    }

    /// The client at this address, while its socket is still open.
    fn live_client(&mut self, key: &UdpClientKey) -> Option<&Client> {
        let slot = *self.virtual_client_lookup.get(key)?;
        let client = self.virtual_clients.get_mut(slot)?;
        if client.receiver.is_closed() {
            return None;
        }
        Some(client)
    }

    /// Sends a packet from the tunnel to the local server through the client's
    /// own UDP socket, so the server's reply comes back to that same client.
    async fn forward_to_client(
        &mut self,
        now_ms: u64,
        slot: usize,
        extension: UdpFlowExtension,
        packet: &Packet,
    ) {
        let Some(client) = self.virtual_clients.get_mut(slot) else {
            return;
        };
        client.from_tunnel_ts = now_ms;
        client
            .flow
            .update_client_server_id(extension.client_server_id);
        if client.send_to_origin(packet.as_ref()).await.is_err() {
            udp_errors().origin_send_io_error.inc();
        }
        // Track bytes coming in (from tunnel to origin)
        self.stats.add_bytes_in(packet.len() as u64);
    }

    fn remove_client(&mut self, key: &UdpClientKey, slot: usize) {
        self.virtual_client_lookup.remove(key);
        if self.virtual_clients.get(slot).is_some() {
            self.virtual_clients.remove(slot);
        }
        self.stats.set_udp(self.virtual_clients.len() as u32);
    }

    /// Opens the local socket for a new client and sends it this first packet.
    #[allow(clippy::too_many_arguments)]
    async fn create_client(
        &mut self,
        now_ms: u64,
        key: UdpClientKey,
        flow: UdpFlow,
        extension: UdpFlowExtension,
        packet: Packet,
        origin: &OriginResource,
        target_addr: SocketAddr,
    ) {
        let special_lan = matches!(target_addr, SocketAddr::V4(addr) if addr.ip().is_loopback())
            && origin.proxy_protocol.is_none();

        let socket = match key.create_socket(special_lan, target_addr).await {
            Ok(socket) => Arc::new(socket),
            Err(error) => {
                tracing::error!(
                    ?error,
                    target_addr = %target_addr,
                    source_addr = %key.source_addr,
                    tunnel_id = key.tunnel_id,
                    "failed to open local UDP socket for tunnel traffic"
                );
                return;
            }
        };

        let entry = self.virtual_clients.vacant_entry();
        let slot = entry.key();
        let slot = u32::try_from(slot).expect("udp client slot overflow");
        let generation = self.next_client_generation.fetch_add(1, Ordering::Relaxed);
        let id = pack_client_id(slot, generation);

        let receiver = self.setup.create(id, socket.clone());

        let mut client_flow = flow.flip();
        match &mut client_flow {
            UdpFlow::V4 {
                src,
                extension: Some(ext),
                ..
            } => {
                if extension.port_offset != 0 {
                    assert!(extension.port_offset <= src.port());
                    *src = SocketAddrV4::new(*src.ip(), src.port() - extension.port_offset);
                }
                ext.port_offset = 0;
            }
            UdpFlow::V6 {
                src,
                extension: Some(ext),
                ..
            } => {
                if extension.port_offset != 0 {
                    assert!(extension.port_offset <= src.1);
                    src.1 -= extension.port_offset;
                }
                ext.port_offset = 0;
            }
            _ => unreachable!(),
        }

        let proxy_datagram = match origin.proxy_protocol {
            Some(ProxyProtocol::ProxyProtocolV2Pkt) => Some(ProxyDatagram::new(&flow)),
            Some(ProxyProtocol::ProxyProtocolV1) => {
                udp_errors().origin_v1_proxy_protocol.inc();
                None
            }
            Some(ProxyProtocol::ProxyProtocolV2) | None => None,
        };
        let mut client = Client {
            id,
            key: key.clone(),
            socket,
            target_addr,
            port_offset: extension.port_offset,
            receiver,
            flow: client_flow,
            proxy_datagram,
            from_tunnel_ts: now_ms,
            from_origin_ts: now_ms,
        };

        if origin.proxy_protocol == Some(ProxyProtocol::ProxyProtocolV2) {
            let mut header = Vec::with_capacity(UDP_PROXY_PROTOCOL_MAX_LEN);
            ProxyProtocolHeader::from_udp_flow(&flow)
                .write_v2_udp(&mut header)
                .expect("failed to write proxy protocol header to Vec");
            if client.socket.send_to(&header, target_addr).await.is_err() {
                udp_errors().origin_send_io_error.inc();
            }
        }

        if client.send_to_origin(packet.as_ref()).await.is_err() {
            udp_errors().origin_send_io_error.inc();
        }

        self.virtual_client_lookup.insert(
            key,
            usize::try_from(slot).expect("udp client slot overflow"),
        );
        entry.insert(client);

        // Update active UDP count for new client
        self.stats.set_udp(self.virtual_clients.len() as u32);
    }
}

#[cfg(test)]
mod tests {
    use std::{num::NonZeroU64, sync::Mutex};

    use super::*;

    fn flow(src_port: u16) -> UdpFlow {
        UdpFlow::V4 {
            src: SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), src_port),
            dst: SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 19132),
            frag: None,
            extension: Some(UdpFlowExtension {
                client_server_id: NonZeroU64::new(7).unwrap(),
                tunnel_id: NonZeroU64::new(42).unwrap(),
                port_offset: 0,
            }),
        }
    }

    fn packet(packets: &Packets) -> Packet {
        let mut packet = packets.allocate().unwrap();
        packet.set_len(1).unwrap();
        packet
    }

    fn tunnel(local_port: u16) -> playit_api_client::api::AgentTunnelV1 {
        serde_json::from_value(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000000",
            "internal_id": 42,
            "name": "test",
            "display_address": "public.example:44079",
            "port_type": "both",
            "port_count": 1,
            "tunnel_type": "nethernet-with-signaling",
            "tunnel_type_display": "test",
            "agent_config": {"fields": [
                {"name": "local_ip", "value": "127.0.0.1"},
                {"name": "local_port", "value": local_port.to_string()}
            ]},
            "disabled_reason": null
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn each_flow_keeps_the_outgoing_address_that_was_current_when_it_opened() {
        let first = outgoing_ipv4().expect("this test needs a network interface with a route");
        let origin = UdpSocket::bind((first, 0)).await.unwrap();
        let port = origin.local_addr().unwrap().port();
        // Stands in for the new address: an ordinary socket may not send to broadcast, so
        // nothing leaves the machine.
        let second = Ipv4Addr::BROADCAST;
        let lookup = Arc::new(OriginLookup::default());
        lookup
            .update(std::iter::once(
                OriginResource::from_agent_tunnel(&tunnel(port)).unwrap(),
            ))
            .await;

        let current = Arc::new(Mutex::new(first));
        let packets = Packets::new(16);
        let mut clients = UdpClients::new(
            UdpSettings::default(),
            lookup,
            packets.clone(),
            AgentStats::new(),
        )
        .with_outgoing_ipv4_lookup({
            let current = current.clone();
            move || Ok(*current.lock().unwrap())
        });

        clients
            .handle_tunneled_packet(1_000, flow(1), packet(&packets))
            .await;
        *current.lock().unwrap() = second;
        clients
            .handle_tunneled_packet(2_000, flow(2), packet(&packets))
            .await;
        clients
            .handle_tunneled_packet(3_000, flow(1), packet(&packets))
            .await;

        let mut targets: Vec<_> = clients
            .virtual_clients
            .iter()
            .map(|(_, client)| (client.key.source_addr.port(), client.target_addr))
            .collect();
        targets.sort();
        assert_eq!(
            targets,
            [
                (1, SocketAddr::from((first, port))),
                (2, SocketAddr::from((second, port))),
            ]
        );
    }
}
