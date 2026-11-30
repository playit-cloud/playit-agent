use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6},
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use futures_util::future::join_all;
use playit_agent_core::{
    network::{
        origin_lookup::{OriginIp, OriginLookup, OriginResource, OriginTarget},
        outgoing_ipv4::outgoing_ipv4,
        udp::{
            packets::Packets, udp_channel::UdpChannel, udp_clients::UdpClients,
            udp_errors::udp_errors, udp_settings::UdpSettings,
        },
    },
    stats::AgentStats,
};
use playit_agent_proto::{
    PortProto,
    control_messages::UdpChannelDetails,
    udp_proto::{UDP_CHANNEL_ESTABLISH_ID, UdpFlow, UdpFlowExtension},
};
use tokio::{net::UdpSocket, time::timeout};

const TEST_TIMEOUT: Duration = Duration::from_secs(3);
const STRESS_TIMEOUT: Duration = Duration::from_secs(30);
const UDP_STRESS_PACKET_COUNT: usize = 100_000;
const UDP_STRESS_PACKET_SIZES: [usize; 4] = [32, 128, 512, 1300];
const UDP_STRESS_BATCH_SIZE: usize = 32;

#[tokio::test]
async fn nethernet_relays_nxs_stun_and_gameplay_in_both_directions_and_recovers_after_clear() {
    let tunnel_server = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind tunnel server");
    let origin_server = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind origin server");

    let tunnel_addr = tunnel_server.local_addr().expect("tunnel addr");
    let origin_addr = origin_server.local_addr().expect("origin addr");

    let lookup = Arc::new(OriginLookup::default());
    let tunnel = serde_json::from_value(serde_json::json!({
        "id": "00000000-0000-0000-0000-000000000000",
        "internal_id": 42,
        "name": "nethernet-test",
        "display_address": "public.example:44079",
        "port_type": "both",
        "port_count": 1,
        "tunnel_type": "nethernet",
        "tunnel_type_display": "NetherNet",
        "agent_config": {"fields": [
            {"name": "local_ip", "value": "127.0.0.1"},
            {"name": "local_port", "value": origin_addr.port().to_string()}
        ]},
        "disabled_reason": null
    }))
    .expect("tunnel config");
    lookup
        .update(std::iter::once(
            OriginResource::from_agent_tunnel(&tunnel).unwrap(),
        ))
        .await;

    let stats = AgentStats::new();
    let mut udp_clients = UdpClients::new(
        UdpSettings::default(),
        lookup,
        Packets::new(64),
        stats.clone(),
    );
    let mut udp_channel = UdpChannel::new(Packets::new(64))
        .await
        .expect("create udp channel");

    udp_channel
        .update_session(UdpChannelDetails {
            tunnel_addr,
            token: Arc::new(b"test-session-token".to_vec()),
        })
        .await;

    let (token_len, channel_addr, token_bytes) = recv_from_socket(&tunnel_server).await;
    assert_eq!(&token_bytes[..token_len], b"test-session-token");

    tunnel_server
        .send_to(&UDP_CHANNEL_ESTABLISH_ID.to_be_bytes(), channel_addr)
        .await
        .expect("send establish ack");

    let flow = test_flow();

    let origin_payload_1 =
        b"\x00\x01\x00\x14\x21\x12\xa4\x42abcdefghijkl\x00\x06\x00\x0dNXS1test:peer\0\0\0";
    send_tunneled_packet(&tunnel_server, channel_addr, flow, origin_payload_1).await;

    let (recv_flow_1, recv_packet_1) = timeout(TEST_TIMEOUT, udp_channel.recv())
        .await
        .expect("recv tunneled packet");
    assert_eq!(recv_flow_1, flow);
    udp_clients
        .handle_tunneled_packet(1_000, recv_flow_1, recv_packet_1)
        .await;

    let (origin_len_1, virtual_addr_1, origin_bytes_1) = recv_from_socket(&origin_server).await;
    assert_eq!(&origin_bytes_1[..origin_len_1], origin_payload_1);
    assert_eq!(stats.active_udp(), 1);

    let tunnel_reply_1 = b"reply from origin";
    origin_server
        .send_to(tunnel_reply_1, virtual_addr_1)
        .await
        .expect("origin send reply");

    let reply_1 = timeout(TEST_TIMEOUT, udp_clients.recv_origin_packet())
        .await
        .expect("recv origin reply");
    let (reply_flow_1, reply_packet_1) = udp_clients
        .dispatch_origin_packet(2_000, reply_1)
        .await
        .expect("dispatch origin reply");
    udp_channel.send(reply_flow_1, reply_packet_1).await;

    let (encap_flow_1, encap_payload_1, encap_source_1) =
        recv_tunneled_packet(&tunnel_server).await;
    assert_eq!(encap_source_1, channel_addr);
    assert_eq!(encap_flow_1, flow.flip());
    assert_eq!(encap_payload_1, tunnel_reply_1);

    let flow_after_server_change = with_client_server_id(flow, 8);
    let origin_payload_after_server_change = b"packet after tunnel server change";
    send_tunneled_packet(
        &tunnel_server,
        channel_addr,
        flow_after_server_change,
        origin_payload_after_server_change,
    )
    .await;

    let (changed_flow, changed_packet) = timeout(TEST_TIMEOUT, udp_channel.recv())
        .await
        .expect("recv packet after tunnel server change");
    udp_clients
        .handle_tunneled_packet(3_000, changed_flow, changed_packet)
        .await;

    let (changed_len, changed_virtual_addr, changed_bytes) = recv_from_socket(&origin_server).await;
    assert_eq!(changed_virtual_addr, virtual_addr_1);
    assert_eq!(
        &changed_bytes[..changed_len],
        origin_payload_after_server_change
    );
    assert_eq!(stats.active_udp(), 1);

    let reply_after_server_change = b"reply after tunnel server change";
    origin_server
        .send_to(reply_after_server_change, changed_virtual_addr)
        .await
        .expect("origin send reply after tunnel server change");

    let changed_reply = timeout(TEST_TIMEOUT, udp_clients.recv_origin_packet())
        .await
        .expect("recv origin reply after tunnel server change");
    let (changed_reply_flow, changed_reply_packet) = udp_clients
        .dispatch_origin_packet(4_000, changed_reply)
        .await
        .expect("dispatch origin reply after tunnel server change");
    assert_eq!(changed_reply_flow, flow_after_server_change.flip());
    assert_eq!(changed_reply_packet.as_ref(), reply_after_server_change);

    udp_clients.clear_old(100_000).await;
    assert_eq!(stats.active_udp(), 0);

    let origin_payload_2 = b"packet after clear";
    send_tunneled_packet(&tunnel_server, channel_addr, flow, origin_payload_2).await;

    let (recv_flow_2, recv_packet_2) = timeout(TEST_TIMEOUT, udp_channel.recv())
        .await
        .expect("recv tunneled packet after clear");
    assert_eq!(recv_flow_2, flow);
    udp_clients
        .handle_tunneled_packet(101_000, recv_flow_2, recv_packet_2)
        .await;

    let (origin_len_2, virtual_addr_2, origin_bytes_2) = recv_from_socket(&origin_server).await;
    assert_eq!(&origin_bytes_2[..origin_len_2], origin_payload_2);
    assert!(virtual_addr_2.ip().is_loopback());
    assert_eq!(stats.active_udp(), 1);

    let tunnel_reply_2 = b"reply after clear";
    origin_server
        .send_to(tunnel_reply_2, virtual_addr_2)
        .await
        .expect("origin send second reply");

    let reply_2 = timeout(TEST_TIMEOUT, udp_clients.recv_origin_packet())
        .await
        .expect("recv origin reply after clear");
    let (reply_flow_2, reply_packet_2) = udp_clients
        .dispatch_origin_packet(102_000, reply_2)
        .await
        .expect("dispatch origin reply after clear");
    udp_channel.send(reply_flow_2, reply_packet_2).await;

    let (encap_flow_2, encap_payload_2, encap_source_2) =
        recv_tunneled_packet(&tunnel_server).await;
    assert_eq!(encap_source_2, channel_addr);
    assert_eq!(encap_flow_2, flow.flip());
    assert_eq!(encap_payload_2, tunnel_reply_2);
}

#[tokio::test]
async fn encapsulated_udp_tunnel_supports_ipv6_origin_addresses() {
    let tunnel_server = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind tunnel server");
    let origin_server = UdpSocket::bind(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0))
        .await
        .expect("bind origin server");

    let tunnel_addr = tunnel_server.local_addr().expect("tunnel addr");
    let origin_addr = origin_server.local_addr().expect("origin addr");

    let lookup = Arc::new(OriginLookup::default());
    lookup
        .update(std::iter::once(OriginResource {
            tunnel_id: 42,
            proto: PortProto::Udp,
            target: OriginTarget::Port {
                ip: OriginIp::IpAddress(IpAddr::V6(Ipv6Addr::LOCALHOST)),
                port: origin_addr.port(),
            },
            port_count: 0,
            proxy_protocol: None,
        }))
        .await;

    let stats = AgentStats::new();
    let mut udp_clients = UdpClients::new(
        UdpSettings::default(),
        lookup,
        Packets::new(64),
        stats.clone(),
    );
    let mut udp_channel = UdpChannel::new(Packets::new(64))
        .await
        .expect("create udp channel");

    udp_channel
        .update_session(UdpChannelDetails {
            tunnel_addr,
            token: Arc::new(b"test-session-token".to_vec()),
        })
        .await;

    let (token_len, channel_addr, token_bytes) = recv_from_socket(&tunnel_server).await;
    assert_eq!(&token_bytes[..token_len], b"test-session-token");

    tunnel_server
        .send_to(&UDP_CHANNEL_ESTABLISH_ID.to_be_bytes(), channel_addr)
        .await
        .expect("send establish ack");

    let flow = test_flow();
    let origin_payload = b"packet to ipv6 origin";
    send_tunneled_packet(&tunnel_server, channel_addr, flow, origin_payload).await;

    let (recv_flow, recv_packet) = timeout(TEST_TIMEOUT, udp_channel.recv())
        .await
        .expect("recv tunneled packet");
    assert_eq!(recv_flow, flow);
    udp_clients
        .handle_tunneled_packet(1_000, recv_flow, recv_packet)
        .await;

    let (origin_len, virtual_addr, origin_bytes) = recv_from_socket(&origin_server).await;
    assert_eq!(&origin_bytes[..origin_len], origin_payload);
    assert!(virtual_addr.is_ipv6());
    assert_eq!(stats.active_udp(), 1);

    let tunnel_reply = b"reply from ipv6 origin";
    origin_server
        .send_to(tunnel_reply, virtual_addr)
        .await
        .expect("origin send reply");

    let reply = timeout(TEST_TIMEOUT, udp_clients.recv_origin_packet())
        .await
        .expect("recv origin reply");
    let (reply_flow, reply_packet) = udp_clients
        .dispatch_origin_packet(2_000, reply)
        .await
        .expect("dispatch origin reply");
    udp_channel.send(reply_flow, reply_packet).await;

    let (encap_flow, encap_payload, encap_source) = recv_tunneled_packet(&tunnel_server).await;
    assert_eq!(encap_source, channel_addr);
    assert_eq!(encap_flow, flow.flip());
    assert_eq!(encap_payload, tunnel_reply);
}

#[tokio::test]
async fn encapsulated_udp_tunnel_isolates_multiple_parallel_flows_and_recovers_them_after_clear() {
    let tunnel_server = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind tunnel server");
    let origin_server = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind origin server");

    let tunnel_addr = tunnel_server.local_addr().expect("tunnel addr");
    let origin_addr = origin_server.local_addr().expect("origin addr");

    let lookup = Arc::new(OriginLookup::default());
    lookup
        .update(std::iter::once(OriginResource {
            tunnel_id: 42,
            proto: PortProto::Udp,
            target: OriginTarget::Port {
                ip: OriginIp::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                port: origin_addr.port(),
            },
            port_count: 0,
            proxy_protocol: None,
        }))
        .await;

    let stats = AgentStats::new();
    let mut udp_clients = UdpClients::new(
        UdpSettings::default(),
        lookup,
        Packets::new(128),
        stats.clone(),
    );
    let mut udp_channel = UdpChannel::new(Packets::new(128))
        .await
        .expect("create udp channel");

    udp_channel
        .update_session(UdpChannelDetails {
            tunnel_addr,
            token: Arc::new(b"test-session-token".to_vec()),
        })
        .await;

    let (token_len, channel_addr, token_bytes) = recv_from_socket(&tunnel_server).await;
    assert_eq!(&token_bytes[..token_len], b"test-session-token");

    tunnel_server
        .send_to(&UDP_CHANNEL_ESTABLISH_ID.to_be_bytes(), channel_addr)
        .await
        .expect("send establish ack");

    let cases = vec![
        FlowCase::new(
            0,
            flow_with_source(Ipv4Addr::new(198, 51, 100, 10), 41_000),
            b"flow-0 inbound".to_vec(),
            b"flow-0 outbound".to_vec(),
        ),
        FlowCase::new(
            1,
            flow_with_source(Ipv4Addr::new(198, 51, 100, 11), 41_001),
            b"flow-1 inbound".to_vec(),
            b"flow-1 outbound".to_vec(),
        ),
        FlowCase::new(
            2,
            flow_with_source(Ipv4Addr::new(198, 51, 100, 12), 41_002),
            b"flow-2 inbound".to_vec(),
            b"flow-2 outbound".to_vec(),
        ),
    ];

    let first_virtual_addrs = drive_parallel_flows(
        &tunnel_server,
        &origin_server,
        channel_addr,
        &mut udp_channel,
        &mut udp_clients,
        &cases,
        1_000,
        2_000,
    )
    .await;

    assert_eq!(first_virtual_addrs.len(), cases.len());
    assert_eq!(stats.active_udp(), cases.len() as u32);
    assert_unique_virtual_addrs(&first_virtual_addrs);

    udp_clients.clear_old(100_000).await;
    assert_eq!(stats.active_udp(), 0);

    let second_virtual_addrs = drive_parallel_flows(
        &tunnel_server,
        &origin_server,
        channel_addr,
        &mut udp_channel,
        &mut udp_clients,
        &cases,
        101_000,
        102_000,
    )
    .await;

    assert_eq!(second_virtual_addrs.len(), cases.len());
    assert_unique_virtual_addrs(&second_virtual_addrs);
    assert_eq!(stats.active_udp(), cases.len() as u32);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "stress/perf test; run with -- --ignored --nocapture"]
async fn udp_tunnel_stress_reports_bitrate_by_packet_size() {
    let tunnel_server = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind tunnel server");
    let origin_server = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind origin server");

    let tunnel_addr = tunnel_server.local_addr().expect("tunnel addr");
    let origin_addr = origin_server.local_addr().expect("origin addr");

    let lookup = Arc::new(OriginLookup::default());
    lookup
        .update(std::iter::once(OriginResource {
            tunnel_id: 42,
            proto: PortProto::Udp,
            target: OriginTarget::Port {
                ip: OriginIp::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                port: origin_addr.port(),
            },
            port_count: 0,
            proxy_protocol: None,
        }))
        .await;

    let stats = AgentStats::new();
    let mut udp_clients = UdpClients::new(
        UdpSettings::default(),
        lookup,
        Packets::new(4096),
        stats.clone(),
    );
    let mut udp_channel = UdpChannel::new(Packets::new(4096))
        .await
        .expect("create udp channel");

    udp_channel
        .update_session(UdpChannelDetails {
            tunnel_addr,
            token: Arc::new(b"test-session-token".to_vec()),
        })
        .await;

    let (token_len, channel_addr, token_bytes) = recv_from_socket(&tunnel_server).await;
    assert_eq!(&token_bytes[..token_len], b"test-session-token");

    tunnel_server
        .send_to(&UDP_CHANNEL_ESTABLISH_ID.to_be_bytes(), channel_addr)
        .await
        .expect("send establish ack");

    let flow = test_flow();
    let virtual_addr = establish_virtual_client(
        &tunnel_server,
        &origin_server,
        channel_addr,
        &mut udp_channel,
        &mut udp_clients,
        flow,
    )
    .await;

    println!(
        "udp stress: packets_per_size={}, flow_footer_bytes={}",
        UDP_STRESS_PACKET_COUNT,
        flow.footer_len()
    );

    for size in UDP_STRESS_PACKET_SIZES {
        let inbound_payload = vec![size as u8; size];
        let outbound_payload = vec![(size as u8).wrapping_add(1); size];

        let inbound = measure_tunnel_to_origin_bitrate(
            &tunnel_server,
            &origin_server,
            channel_addr,
            virtual_addr,
            &mut udp_channel,
            &mut udp_clients,
            &stats,
            flow,
            &inbound_payload,
        )
        .await;

        let outbound = measure_origin_to_tunnel_bitrate(
            &origin_server,
            &tunnel_server,
            virtual_addr,
            channel_addr,
            &mut udp_channel,
            &mut udp_clients,
            &stats,
            flow,
            &outbound_payload,
        )
        .await;

        println!(
            "udp stress size={}B tunnel->origin payload_mbps={:.2} tunnel_wire_mbps={:.2} elapsed_ms={} origin->tunnel payload_mbps={:.2} tunnel_wire_mbps={:.2} elapsed_ms={}",
            size,
            inbound.payload_mbps,
            inbound.tunnel_wire_mbps,
            inbound.elapsed.as_millis(),
            outbound.payload_mbps,
            outbound.tunnel_wire_mbps,
            outbound.elapsed.as_millis(),
        );
    }
}

/// An address of this machine that isn't loopback. The route lookup sends nothing.
fn machine_ipv4() -> Ipv4Addr {
    outgoing_ipv4().expect("these tests need a network interface with an IPv4 route")
}

/// Serializes the tests that make the address lookup fail: they share a process-wide counter.
static NO_ADDRESS_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn no_outgoing_ipv4_count() -> u64 {
    serde_json::to_value(udp_errors()).expect("serialize errors")["origin_no_outgoing_ipv4"]
        .as_u64()
        .expect("counter")
}

async fn clients_for_tunnel(
    tunnel_type: Option<&str>,
    local_ip: &str,
    local_port: u16,
    port_count: u16,
    outgoing: impl Fn() -> std::io::Result<Ipv4Addr> + Send + Sync + 'static,
) -> (UdpClients, AgentStats) {
    let fields = serde_json::json!([
        {"name": "local_ip", "value": local_ip},
        {"name": "local_port", "value": local_port.to_string()}
    ]);
    clients_for_tunnel_with_fields(tunnel_type, fields, port_count, outgoing).await
}

async fn clients_for_tunnel_with_fields(
    tunnel_type: Option<&str>,
    fields: serde_json::Value,
    port_count: u16,
    outgoing: impl Fn() -> std::io::Result<Ipv4Addr> + Send + Sync + 'static,
) -> (UdpClients, AgentStats) {
    let tunnel = serde_json::from_value(serde_json::json!({
        "id": "00000000-0000-0000-0000-000000000000",
        "internal_id": 42,
        "name": "test",
        "display_address": "public.example:44079",
        "port_type": "both",
        "port_count": port_count,
        "tunnel_type": tunnel_type,
        "tunnel_type_display": "test",
        "agent_config": {"fields": fields},
        "disabled_reason": null
    }))
    .expect("tunnel config");
    let lookup = Arc::new(OriginLookup::default());
    lookup
        .update(std::iter::once(
            OriginResource::from_agent_tunnel(&tunnel).expect("resource"),
        ))
        .await;
    let stats = AgentStats::new();
    let clients = UdpClients::new(
        UdpSettings::default(),
        lookup,
        Packets::new(64),
        stats.clone(),
    )
    .with_outgoing_ipv4_lookup(outgoing);
    (clients, stats)
}

async fn bind_origin(ip: IpAddr) -> UdpSocket {
    UdpSocket::bind((ip, 0)).await.expect("bind origin server")
}

async fn handle_payload(clients: &mut UdpClients, flow: UdpFlow, payload: &[u8]) {
    let mut packet = Packets::new(1).allocate().expect("packet");
    packet.full_slice_mut()[..payload.len()].copy_from_slice(payload);
    packet.set_len(payload.len()).expect("packet len");
    clients.handle_tunneled_packet(1_000, flow, packet).await;
}

/// The first datagram `origin` holds must be the one sent here, so nothing arrived before it.
async fn assert_nothing_received(origin: &UdpSocket) {
    let sender = bind_origin(origin.local_addr().unwrap().ip()).await;
    sender
        .send_to(b"sentinel", origin.local_addr().unwrap())
        .await
        .expect("send sentinel");
    let (len, _, bytes) = recv_from_socket(origin).await;
    assert_eq!(&bytes[..len], b"sentinel");
}

#[tokio::test]
async fn nethernet_with_signaling_loopback_udp_reaches_the_outgoing_address_and_replies_return() {
    let machine = machine_ipv4();
    for local_ip in ["127.0.0.1", "::1", "::ffff:127.0.0.1", "localhost"] {
        let tunnel_server = bind_origin(Ipv4Addr::LOCALHOST.into()).await;
        let origin = bind_origin(machine.into()).await;
        let (mut clients, _) = clients_for_tunnel(
            Some("nethernet-with-signaling"),
            local_ip,
            origin.local_addr().unwrap().port(),
            1,
            move || Ok(machine),
        )
        .await;
        let mut channel = UdpChannel::new(Packets::new(64))
            .await
            .expect("create udp channel");
        channel
            .update_session(UdpChannelDetails {
                tunnel_addr: tunnel_server.local_addr().unwrap(),
                token: Arc::new(b"test-session-token".to_vec()),
            })
            .await;
        let (_, channel_addr, _) = recv_from_socket(&tunnel_server).await;
        tunnel_server
            .send_to(&UDP_CHANNEL_ESTABLISH_ID.to_be_bytes(), channel_addr)
            .await
            .expect("send establish ack");

        let flow = test_flow();
        send_tunneled_packet(&tunnel_server, channel_addr, flow, b"ice check").await;
        let (recv_flow, packet) = timeout(TEST_TIMEOUT, channel.recv())
            .await
            .expect("recv tunneled packet");
        clients
            .handle_tunneled_packet(1_000, recv_flow, packet)
            .await;

        let (len, source, bytes) = recv_from_socket(&origin).await;
        assert_eq!(&bytes[..len], b"ice check", "{local_ip}");
        assert!(!source.ip().is_loopback(), "source was {source}");

        origin.send_to(b"ice reply", source).await.expect("reply");
        let reply = timeout(TEST_TIMEOUT, clients.recv_origin_packet())
            .await
            .expect("recv origin reply");
        let (reply_flow, reply) = clients
            .dispatch_origin_packet(2_000, reply)
            .await
            .expect("dispatch origin reply");
        channel.send(reply_flow, reply).await;
        let (flow_back, payload, _) = recv_tunneled_packet(&tunnel_server).await;
        assert_eq!(flow_back, flow.flip());
        assert_eq!(payload, b"ice reply");
    }
}

#[tokio::test]
async fn nethernet_with_signaling_ipv6_clients_reach_the_outgoing_ipv4_address() {
    let machine = machine_ipv4();
    let origin = bind_origin(machine.into()).await;
    let (mut clients, _) = clients_for_tunnel(
        Some("nethernet-with-signaling"),
        "127.0.0.1",
        origin.local_addr().unwrap().port(),
        1,
        move || Ok(machine),
    )
    .await;
    let flow = UdpFlow::V6 {
        src: ("2001:db8::10".parse().unwrap(), 41_000),
        dst: ("2001:db8::7".parse().unwrap(), 19_132),
        extension: test_flow().extension().copied(),
    };

    handle_payload(&mut clients, flow, b"from ipv6").await;

    let (len, source, bytes) = recv_from_socket(&origin).await;
    assert_eq!(&bytes[..len], b"from ipv6");
    origin.send_to(b"reply", source).await.expect("reply");
    let reply = timeout(TEST_TIMEOUT, clients.recv_origin_packet())
        .await
        .expect("recv origin reply");
    let (reply_flow, _) = clients
        .dispatch_origin_packet(2_000, reply)
        .await
        .expect("dispatch origin reply");
    assert_eq!(reply_flow, flow.flip());
}

#[tokio::test]
async fn nethernet_with_signaling_keeps_the_port_offset_at_the_outgoing_address() {
    let machine = machine_ipv4();
    let origin = bind_origin(machine.into()).await;
    let (mut clients, _) = clients_for_tunnel(
        Some("nethernet-with-signaling"),
        "127.0.0.1",
        origin.local_addr().unwrap().port() - 1,
        2,
        move || Ok(machine),
    )
    .await;
    let mut flow = test_flow();
    if let UdpFlow::V4 {
        extension: Some(extension),
        ..
    } = &mut flow
    {
        extension.port_offset = 1;
    }

    handle_payload(&mut clients, flow, b"second port").await;

    let (len, _, bytes) = recv_from_socket(&origin).await;
    assert_eq!(&bytes[..len], b"second port");
}

#[tokio::test]
async fn nethernet_with_signaling_non_loopback_target_is_used_as_configured() {
    let machine = machine_ipv4();
    let origin = bind_origin(machine.into()).await;
    let (mut clients, _) = clients_for_tunnel(
        Some("nethernet-with-signaling"),
        &machine.to_string(),
        origin.local_addr().unwrap().port(),
        1,
        || panic!("a configured address must not be replaced"),
    )
    .await;

    handle_payload(&mut clients, test_flow(), b"configured").await;

    let (len, _, bytes) = recv_from_socket(&origin).await;
    assert_eq!(&bytes[..len], b"configured");
}

#[tokio::test]
async fn nethernet_and_ordinary_udp_loopback_targets_are_still_sent_to_loopback() {
    for tunnel_type in [Some("nethernet"), Some("minecraft-bedrock"), None] {
        let origin = bind_origin(Ipv4Addr::LOCALHOST.into()).await;
        let (mut clients, _) = clients_for_tunnel(
            tunnel_type,
            "127.0.0.1",
            origin.local_addr().unwrap().port(),
            1,
            || panic!("other tunnel types must not be redirected"),
        )
        .await;

        handle_payload(&mut clients, test_flow(), b"loopback").await;

        let (len, source, bytes) = recv_from_socket(&origin).await;
        assert_eq!(&bytes[..len], b"loopback", "{tunnel_type:?}");
        assert!(source.ip().is_loopback());
    }
}

#[tokio::test]
async fn nethernet_with_signaling_loopback_udp_stays_on_loopback_when_routing_is_turned_off() {
    let origin = bind_origin(Ipv4Addr::LOCALHOST.into()).await;
    let (mut clients, _) = clients_for_tunnel_with_fields(
        Some("nethernet-with-signaling"),
        serde_json::json!([
            {"name": "local_ip", "value": "127.0.0.1"},
            {"name": "local_port", "value": origin.local_addr().unwrap().port().to_string()},
            {"name": "route_udp_to_outgoing_ip4", "value": "false"}
        ]),
        1,
        || panic!("routing is turned off"),
    )
    .await;

    handle_payload(&mut clients, test_flow(), b"loopback").await;

    let (len, source, bytes) = recv_from_socket(&origin).await;
    assert_eq!(&bytes[..len], b"loopback");
    assert!(source.ip().is_loopback());
}

#[tokio::test]
async fn nethernet_with_signaling_without_outgoing_ipv4_drops_and_counts_until_a_packet_finds_one()
{
    let _guard = NO_ADDRESS_TESTS.lock().await;
    let machine = machine_ipv4();
    let origin = bind_origin(machine.into()).await;
    let port = origin.local_addr().unwrap().port();
    let loopback = UdpSocket::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .expect("bind the same port on loopback");
    let calls = Arc::new(AtomicUsize::new(0));
    let (mut clients, stats) = clients_for_tunnel(
        Some("nethernet-with-signaling"),
        "127.0.0.1",
        port,
        1,
        move || match calls.fetch_add(1, Ordering::Relaxed) {
            0 | 1 => Err(std::io::ErrorKind::NetworkUnreachable.into()),
            _ => Ok(machine),
        },
    )
    .await;

    let before = no_outgoing_ipv4_count();
    handle_payload(&mut clients, test_flow(), b"dropped 1").await;
    handle_payload(&mut clients, test_flow(), b"dropped 2").await;
    assert_eq!(no_outgoing_ipv4_count() - before, 2);
    assert_eq!(stats.active_udp(), 0);
    assert_nothing_received(&loopback).await;

    handle_payload(&mut clients, test_flow(), b"retried").await;
    let (len, _, bytes) = recv_from_socket(&origin).await;
    assert_eq!(&bytes[..len], b"retried");
    assert_eq!(no_outgoing_ipv4_count() - before, 2);
}

#[tokio::test]
async fn nethernet_with_signaling_rejects_a_loopback_or_unspecified_outgoing_address() {
    let _guard = NO_ADDRESS_TESTS.lock().await;
    for bad in [Ipv4Addr::LOCALHOST, Ipv4Addr::UNSPECIFIED] {
        let origin = bind_origin(Ipv4Addr::LOCALHOST.into()).await;
        let (mut clients, stats) = clients_for_tunnel(
            Some("nethernet-with-signaling"),
            "127.0.0.1",
            origin.local_addr().unwrap().port(),
            1,
            move || Ok(bad),
        )
        .await;

        let before = no_outgoing_ipv4_count();
        handle_payload(&mut clients, test_flow(), b"dropped").await;
        assert_eq!(no_outgoing_ipv4_count() - before, 1, "{bad}");
        assert_eq!(stats.active_udp(), 0);
        assert_nothing_received(&origin).await;
    }
}

#[tokio::test]
async fn nethernet_with_signaling_logs_each_outage_once() {
    let _guard = NO_ADDRESS_TESTS.lock().await;
    #[derive(Clone, Default)]
    struct Log(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let machine = machine_ipv4();
    let calls = Arc::new(AtomicUsize::new(0));
    let (mut clients, _) = clients_for_tunnel(
        Some("nethernet-with-signaling"),
        "127.0.0.1",
        // Nothing is listening: only the log matters.
        bind_origin(machine.into())
            .await
            .local_addr()
            .unwrap()
            .port(),
        1,
        move || match calls.fetch_add(1, Ordering::Relaxed) {
            3 => Ok(machine),
            _ => Err(std::io::ErrorKind::NetworkUnreachable.into()),
        },
    )
    .await;

    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .finish();
    let _subscriber = tracing::subscriber::set_default(subscriber);
    let lines = || {
        String::from_utf8(log.0.lock().unwrap().clone())
            .unwrap()
            .matches("no outgoing IPv4 address")
            .count()
    };

    for id in 0..3 {
        handle_payload(
            &mut clients,
            flow_with_source(Ipv4Addr::LOCALHOST, id),
            b"x",
        )
        .await;
    }
    assert_eq!(lines(), 1);
    // The address comes back for one flow, then is lost again.
    for id in 3..7 {
        handle_payload(
            &mut clients,
            flow_with_source(Ipv4Addr::LOCALHOST, id),
            b"x",
        )
        .await;
    }
    assert_eq!(lines(), 2);
}

fn test_flow() -> UdpFlow {
    flow_with_source(Ipv4Addr::new(198, 51, 100, 10), 41_000)
}

fn flow_with_source(src_ip: Ipv4Addr, src_port: u16) -> UdpFlow {
    UdpFlow::V4 {
        src: SocketAddrV4::new(src_ip, src_port),
        dst: SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 25_565),
        frag: None,
        extension: Some(UdpFlowExtension {
            client_server_id: NonZeroU64::new(7).expect("nonzero client server id"),
            tunnel_id: NonZeroU64::new(42).expect("nonzero tunnel id"),
            port_offset: 0,
        }),
    }
}

fn with_client_server_id(mut flow: UdpFlow, client_server_id: u64) -> UdpFlow {
    let client_server_id = NonZeroU64::new(client_server_id).expect("nonzero client server id");
    match &mut flow {
        UdpFlow::V4 {
            extension: Some(extension),
            ..
        }
        | UdpFlow::V6 {
            extension: Some(extension),
            ..
        } => extension.client_server_id = client_server_id,
        _ => panic!("flow has no extension"),
    }
    flow
}

struct FlowCase {
    id: usize,
    flow: UdpFlow,
    inbound_payload: Vec<u8>,
    outbound_payload: Vec<u8>,
}

impl FlowCase {
    fn new(id: usize, flow: UdpFlow, inbound_payload: Vec<u8>, outbound_payload: Vec<u8>) -> Self {
        Self {
            id,
            flow,
            inbound_payload,
            outbound_payload,
        }
    }
}

async fn drive_parallel_flows(
    tunnel_server: &UdpSocket,
    origin_server: &UdpSocket,
    channel_addr: std::net::SocketAddr,
    udp_channel: &mut UdpChannel,
    udp_clients: &mut UdpClients,
    cases: &[FlowCase],
    tunnel_ts: u64,
    origin_ts: u64,
) -> HashMap<usize, std::net::SocketAddr> {
    join_all(cases.iter().map(|case| {
        send_tunneled_packet(
            tunnel_server,
            channel_addr,
            case.flow,
            &case.inbound_payload,
        )
    }))
    .await;

    for _ in 0..cases.len() {
        let (recv_flow, recv_packet) = timeout(TEST_TIMEOUT, udp_channel.recv())
            .await
            .expect("recv tunneled packet");
        udp_clients
            .handle_tunneled_packet(tunnel_ts, recv_flow, recv_packet)
            .await;
    }

    let inbound_by_payload: HashMap<Vec<u8>, &FlowCase> = cases
        .iter()
        .map(|case| (case.inbound_payload.clone(), case))
        .collect();

    let mut virtual_addrs = HashMap::new();
    for _ in 0..cases.len() {
        let (len, virtual_addr, bytes) = recv_from_socket(origin_server).await;
        let payload = bytes[..len].to_vec();
        let case = inbound_by_payload
            .get(&payload)
            .expect("unexpected inbound payload at origin");
        assert_eq!(virtual_addrs.insert(case.id, virtual_addr), None);
    }

    join_all(cases.iter().map(|case| async {
        let virtual_addr = *virtual_addrs
            .get(&case.id)
            .expect("missing virtual addr for case");
        origin_server
            .send_to(&case.outbound_payload, virtual_addr)
            .await
            .expect("origin send reply");
    }))
    .await;

    for _ in 0..cases.len() {
        let reply = timeout(TEST_TIMEOUT, udp_clients.recv_origin_packet())
            .await
            .expect("recv origin reply");
        let (reply_flow, reply_packet) = udp_clients
            .dispatch_origin_packet(origin_ts, reply)
            .await
            .expect("dispatch origin reply");
        udp_channel.send(reply_flow, reply_packet).await;
    }

    let cases_by_outbound: HashMap<Vec<u8>, &FlowCase> = cases
        .iter()
        .map(|case| (case.outbound_payload.clone(), case))
        .collect();

    let mut seen_flow_ids = Vec::new();
    for _ in 0..cases.len() {
        let (encap_flow, encap_payload, encap_source) = recv_tunneled_packet(tunnel_server).await;
        assert_eq!(encap_source, channel_addr);

        let case = cases_by_outbound
            .get(&encap_payload)
            .expect("unexpected outbound payload at tunnel");
        assert_eq!(encap_flow, case.flow.flip());
        seen_flow_ids.push(case.id);
    }

    seen_flow_ids.sort_unstable();
    assert_eq!(
        seen_flow_ids,
        cases.iter().map(|case| case.id).collect::<Vec<_>>()
    );

    virtual_addrs
}

fn assert_unique_virtual_addrs(addrs: &HashMap<usize, std::net::SocketAddr>) {
    let mut seen = Vec::new();
    for addr in addrs.values().copied() {
        assert!(
            !seen.contains(&addr),
            "duplicate virtual client address observed: {addr}"
        );
        seen.push(addr);
    }
}

async fn establish_virtual_client(
    tunnel_server: &UdpSocket,
    origin_server: &UdpSocket,
    channel_addr: std::net::SocketAddr,
    udp_channel: &mut UdpChannel,
    udp_clients: &mut UdpClients,
    flow: UdpFlow,
) -> std::net::SocketAddr {
    let warmup_payload = b"udp-stress-warmup";
    send_tunneled_packet(tunnel_server, channel_addr, flow, warmup_payload).await;

    let (recv_flow, recv_packet) = timeout(TEST_TIMEOUT, udp_channel.recv())
        .await
        .expect("recv warmup tunneled packet");
    assert_eq!(recv_flow, flow);
    udp_clients
        .handle_tunneled_packet(1_000, recv_flow, recv_packet)
        .await;

    let (len, virtual_addr, bytes) = recv_from_socket(origin_server).await;
    assert_eq!(&bytes[..len], warmup_payload);
    virtual_addr
}

async fn measure_tunnel_to_origin_bitrate(
    tunnel_server: &UdpSocket,
    origin_server: &UdpSocket,
    channel_addr: std::net::SocketAddr,
    virtual_addr: std::net::SocketAddr,
    udp_channel: &mut UdpChannel,
    udp_clients: &mut UdpClients,
    stats: &AgentStats,
    flow: UdpFlow,
    payload: &[u8],
) -> ThroughputResult {
    let expected_bytes = UDP_STRESS_PACKET_COUNT * payload.len();
    let expected_tunnel_bytes = UDP_STRESS_PACKET_COUNT * (payload.len() + flow.footer_len());
    let before = stats.snapshot();
    let start = Instant::now();

    timeout(STRESS_TIMEOUT, async {
        let mut processed = 0usize;
        while processed < UDP_STRESS_PACKET_COUNT {
            let batch = UDP_STRESS_BATCH_SIZE.min(UDP_STRESS_PACKET_COUNT - processed);

            for _ in 0..batch {
                send_tunneled_packet(tunnel_server, channel_addr, flow, payload).await;
            }

            for i in 0..batch {
                let (recv_flow, recv_packet) = udp_channel.recv().await;
                assert_eq!(recv_flow, flow);
                udp_clients
                    .handle_tunneled_packet(10_000 + (processed + i) as u64, recv_flow, recv_packet)
                    .await;
            }

            for _ in 0..batch {
                let (len, source, bytes) = recv_from_socket(origin_server).await;
                assert_eq!(source, virtual_addr);
                assert_eq!(&bytes[..len], payload);
            }

            processed += batch;
        }
    })
    .await
    .expect("tunnel to origin stress timed out");

    let elapsed = start.elapsed();
    let after = stats.snapshot();
    assert_eq!(after.bytes_in - before.bytes_in, expected_bytes as u64);

    ThroughputResult::new(elapsed, expected_bytes, expected_tunnel_bytes)
}

async fn measure_origin_to_tunnel_bitrate(
    origin_server: &UdpSocket,
    tunnel_server: &UdpSocket,
    virtual_addr: std::net::SocketAddr,
    channel_addr: std::net::SocketAddr,
    udp_channel: &mut UdpChannel,
    udp_clients: &mut UdpClients,
    stats: &AgentStats,
    flow: UdpFlow,
    payload: &[u8],
) -> ThroughputResult {
    let expected_bytes = UDP_STRESS_PACKET_COUNT * payload.len();
    let expected_tunnel_bytes = UDP_STRESS_PACKET_COUNT * (payload.len() + flow.footer_len());
    let before = stats.snapshot();
    let start = Instant::now();

    timeout(STRESS_TIMEOUT, async {
        let mut processed = 0usize;
        while processed < UDP_STRESS_PACKET_COUNT {
            let batch = UDP_STRESS_BATCH_SIZE.min(UDP_STRESS_PACKET_COUNT - processed);

            for _ in 0..batch {
                origin_server
                    .send_to(payload, virtual_addr)
                    .await
                    .expect("origin send stress packet");
            }

            for i in 0..batch {
                let recv = udp_clients.recv_origin_packet().await;
                let (reply_flow, reply_packet) = udp_clients
                    .dispatch_origin_packet(20_000 + (processed + i) as u64, recv)
                    .await
                    .expect("dispatch origin stress packet");
                assert_eq!(reply_flow, flow.flip());
                udp_channel.send(reply_flow, reply_packet).await;
            }

            for _ in 0..batch {
                let (encap_flow, encap_payload, encap_source) =
                    recv_tunneled_packet(tunnel_server).await;
                assert_eq!(encap_source, channel_addr);
                assert_eq!(encap_flow, flow.flip());
                assert_eq!(encap_payload, payload);
            }

            processed += batch;
        }
    })
    .await
    .expect("origin to tunnel stress timed out");

    let elapsed = start.elapsed();
    let after = stats.snapshot();
    assert_eq!(after.bytes_out - before.bytes_out, expected_bytes as u64);

    ThroughputResult::new(elapsed, expected_bytes, expected_tunnel_bytes)
}

struct ThroughputResult {
    elapsed: Duration,
    payload_mbps: f64,
    tunnel_wire_mbps: f64,
}

impl ThroughputResult {
    fn new(elapsed: Duration, payload_bytes: usize, tunnel_wire_bytes: usize) -> Self {
        let seconds = elapsed.as_secs_f64().max(f64::EPSILON);

        Self {
            elapsed,
            payload_mbps: (payload_bytes as f64 * 8.0) / seconds / 1_000_000.0,
            tunnel_wire_mbps: (tunnel_wire_bytes as f64 * 8.0) / seconds / 1_000_000.0,
        }
    }
}

async fn send_tunneled_packet(
    socket: &UdpSocket,
    target: std::net::SocketAddr,
    flow: UdpFlow,
    payload: &[u8],
) {
    let mut packet = Vec::with_capacity(payload.len() + flow.footer_len());
    packet.extend_from_slice(payload);
    packet.resize(payload.len() + flow.footer_len(), 0);
    assert!(flow.write_to(&mut packet[payload.len()..]));

    socket
        .send_to(&packet, target)
        .await
        .expect("send tunneled packet");
}

async fn recv_tunneled_packet(socket: &UdpSocket) -> (UdpFlow, Vec<u8>, std::net::SocketAddr) {
    loop {
        let (len, source, buf) = recv_from_socket(socket).await;
        if &buf[..len] == b"test-session-token" {
            socket
                .send_to(&UDP_CHANNEL_ESTABLISH_ID.to_be_bytes(), source)
                .await
                .expect("acknowledge session keepalive");
            continue;
        }
        let flow = UdpFlow::from_tail(&buf[..len]).expect("parse flow footer");
        let payload = buf[..len - flow.footer_len()].to_vec();
        return (flow, payload, source);
    }
}

async fn recv_from_socket(socket: &UdpSocket) -> (usize, std::net::SocketAddr, [u8; 2048]) {
    let mut buf = [0u8; 2048];
    let (len, source) = timeout(TEST_TIMEOUT, socket.recv_from(&mut buf))
        .await
        .expect("udp receive timeout")
        .expect("udp receive");
    (len, source, buf)
}
