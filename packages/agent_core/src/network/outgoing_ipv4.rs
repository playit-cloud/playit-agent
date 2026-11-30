use std::{
    io,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
};

/// A public address, used only to ask the OS for a route. Nothing is sent to it.
const ROUTE_PROBE: (Ipv4Addr, u16) = (Ipv4Addr::new(1, 1, 1, 1), 53);

/// The IPv4 address this machine currently uses for outgoing traffic.
///
/// Connecting a UDP socket makes the OS choose a source address without sending a packet.
pub fn outgoing_ipv4() -> io::Result<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.connect(ROUTE_PROBE)?;
    match socket.local_addr()? {
        SocketAddr::V4(addr) => Ok(*addr.ip()),
        SocketAddr::V6(_) => Err(io::ErrorKind::AddrNotAvailable.into()),
    }
}
