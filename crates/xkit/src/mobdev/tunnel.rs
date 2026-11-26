//! The developer tunnel's datapath.
//!
//! After the CDTunnel handshake the stream stops carrying bytes and starts
//! carrying *IPv6 packets*: a 40-byte header, then the payload length bytes 4
//! and 5 name. A kernel tunnel would need root, which this host does not give,
//! so the TCP/IP stack runs in this process (smoltcp): a userspace tunnel.
//!
//! Measured on iPhone 13 / iOS 27.0: the handshake hands the device `fd..::1`,
//! the host `fd..::2`, mtu 16000, and RSD on 62022.
//!
//! The device's TCP stack negotiates TCP timestamps on this link (measured:
//! the SYN-ACK carries the kind-8 option) and refuses segments that drop the
//! option. smoltcp has no timestamps, so the option is added on the way out
//! and stripped on the way in, at the device boundary: smoltcp builds and
//! parses plain TCP, and every frame crossing the tunnel carries what the
//! device expects.

use std::io::{Read, Write};

use smoltcp::time::Instant;
use std::time::{Duration, Instant as Wall};

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device as DeviceTrait, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpEndpoint, Ipv6Address, Ipv6Cidr};

use super::services::TunnelParams;
use super::Stream;
use crate::{Error, Result};

/// An IPv6 header is fixed at 40 bytes; the payload length is bytes 4 and 5.
const IPV6_HEADER: usize = 40;

/// smoltcp has no ephemeral allocation; every connection takes the next free
/// dynamic port, so the device sees a fresh 4-tuple each time.
const FIRST_LOCAL_PORT: u16 = 49152;

/// Each connection's send and receive buffer. The buffer is the TCP window,
/// and the window is what a bulk transfer waits on: 64 KiB is four segments
/// of this link's MTU. smoltcp scales the advertised window to fit. Measured
/// on iPhone 13 / iOS 27.2.1, see the device workflow guide: 2 MiB moves an
/// AFC upload at ~30 MB/s, and 4 MiB is no faster.
const SOCKET_BUFFER: usize = 2 << 20;

/// The tunnel stream as a network device: one IPv6 packet per frame.
///
/// The device drops host packets above its size limit and can hold a received
/// packet until the host sends one, so a frame is never coalesced with the
/// next.
pub struct Device {
    stream: Stream,
    rx: Vec<u8>,
    pending: Vec<u8>,
    mtu: usize,
    started: Wall,
    /// The peer's last clock, echoed in every segment we send.
    peer_ts: u32,
    /// The last frame received, for measuring what answers.
    debug_frame: Vec<u8>,
}

impl Device {
    pub fn new(mut stream: Stream, mtu: usize) -> Device {
        // A poll that finds nothing has to return; this timeout is the idle
        // tick of the whole stack.
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(1)));
        Device {
            stream,
            rx: vec![0; mtu + IPV6_HEADER],
            pending: Vec::new(),
            mtu,
            started: Wall::now(),
            peer_ts: 0,
            debug_frame: Vec::new(),
        }
    }

    /// Read one IPv6 packet. `None` means nothing arrived, which is how the
    /// interface's poll loop learns to move on.
    fn read_packet(&mut self) -> Option<usize> {
        // USB/TLS reads can split a packet at any byte. Preserve partial
        // headers/bodies across idle timeouts, and retain coalesced packets.
        let length = loop {
            if self.pending.len() >= IPV6_HEADER {
                let payload = u16::from_be_bytes([self.pending[4], self.pending[5]]) as usize;
                if self.pending[0] >> 4 != 6 || payload > self.mtu {
                    self.pending.clear();
                    return None;
                }
                let length = IPV6_HEADER + payload;
                if self.pending.len() >= length {
                    break length;
                }
            }
            let mut chunk = [0u8; 8192];
            match self.stream.read(&mut chunk) {
                Ok(0) | Err(_) => return None,
                Ok(n) => self.pending.extend_from_slice(&chunk[..n]),
            }
        };
        let mut packet: Vec<u8> = self.pending.drain(..length).collect();
        if let Some(ts) = strip_timestamp(&mut packet) {
            self.peer_ts = ts;
        }
        let len = packet.len();
        self.debug_frame = packet.clone();
        self.rx[..len].copy_from_slice(&packet);
        Some(len)
    }
}

impl DeviceTrait for Device {
    type RxToken<'a>
        = Rx<'a>
    where
        Self: 'a;
    type TxToken<'a>
        = Tx<'a>
    where
        Self: 'a;

    fn receive(&mut self, _at: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let len = self.read_packet()?;
        let Device {
            rx,
            stream,
            started,
            peer_ts,
            ..
        } = self;
        Some((
            Rx {
                buf: &mut rx[..len],
            },
            Tx {
                stream,
                started,
                peer_ts,
            },
        ))
    }

    fn transmit(&mut self, _at: Instant) -> Option<Self::TxToken<'_>> {
        let Device {
            stream,
            started,
            peer_ts,
            ..
        } = self;
        Some(Tx {
            stream,
            started,
            peer_ts,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        // Leave room for the timestamp option injected after smoltcp builds
        // each TCP frame, so the result stays within the negotiated MTU.
        caps.max_transmission_unit = self.mtu.saturating_sub(12);
        // No burst limit. One clamps the advertised window to that many
        // segments, for NICs with a few fixed receive buffers; this link is a
        // stream, and `pending` keeps whatever arrives.
        caps
    }
}

pub struct Rx<'a> {
    buf: &'a mut [u8],
}

impl RxToken for Rx<'_> {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(self.buf)
    }
}

pub struct Tx<'a> {
    stream: &'a mut Stream,
    started: &'a mut Wall,
    peer_ts: &'a mut u32,
}

impl TxToken for Tx<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let result = f(&mut buf);
        let now = u32::try_from(self.started.elapsed().as_millis()).unwrap_or(u32::MAX);
        append_timestamp(&mut buf, now, *self.peer_ts);
        // A failed write is a lost packet; the stack retransmits.
        let _ = self.stream.write_all(&buf);
        let _ = self.stream.flush();
        result
    }
}

/// The offset of the TCP header, if this frame is a plain TCP/IPv6 packet.
fn tcp_offset(packet: &[u8]) -> Option<usize> {
    if packet.len() < IPV6_HEADER + 20 || packet[6] != 6 {
        return None;
    }
    Some(IPV6_HEADER)
}

/// Add the timestamp option smoltcp cannot: NOP NOP + kind 8 + TSval + the
/// peer's clock echoed back, then the lengths and the checksum are fixed.
fn append_timestamp(packet: &mut Vec<u8>, tsval: u32, tsecho: u32) {
    let Some(tcp) = tcp_offset(packet) else {
        return;
    };
    let doff = (packet[tcp + 12] >> 4) as usize * 4;
    let end = tcp + doff;
    let mut option = vec![0x01, 0x01, 0x08, 0x0a];
    option.extend_from_slice(&tsval.to_be_bytes());
    option.extend_from_slice(&tsecho.to_be_bytes());
    packet.splice(end..end, option);
    packet[tcp + 12] += 3 << 4;
    let payload = u16::from_be_bytes([packet[4], packet[5]]) as usize + 12;
    packet[4..6].copy_from_slice(&(payload as u16).to_be_bytes());
    recompute_tcp_checksum(packet);
}

/// Remove a `NOP NOP + kind 8` block and hand back the peer's clock.
fn strip_timestamp(packet: &mut Vec<u8>) -> Option<u32> {
    let tcp = tcp_offset(packet)?;
    let doff = (packet[tcp + 12] >> 4) as usize * 4;
    if doff < 32 || tcp + doff > packet.len() {
        return None;
    }
    let end = tcp + doff;
    let mut at = tcp + 20;
    while at + 12 <= end {
        if packet[at] == 1 && packet[at + 1] == 1 && packet[at + 2] == 8 && packet[at + 3] == 10 {
            let tsval = u32::from_be_bytes([
                packet[at + 4],
                packet[at + 5],
                packet[at + 6],
                packet[at + 7],
            ]);
            packet.drain(at..at + 12);
            packet[tcp + 12] -= 3 << 4;
            let payload = u16::from_be_bytes([packet[4], packet[5]]) as usize - 12;
            packet[4..6].copy_from_slice(&(payload as u16).to_be_bytes());
            recompute_tcp_checksum(packet);
            return Some(tsval);
        }
        at += 1;
    }
    None
}

/// TCP's checksum over the IPv6 pseudo-header, which RFC 8200 makes mandatory.
fn recompute_tcp_checksum(packet: &mut [u8]) {
    let tcp = tcp_offset(packet).expect("checked by the caller");
    let payload = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    packet[tcp + 16..tcp + 18].copy_from_slice(&[0, 0]);
    let mut sum: u32 = 0;
    for word in (8..40).step_by(2) {
        sum += u16::from_be_bytes([packet[word], packet[word + 1]]) as u32;
    }
    sum += payload as u32 + 6;
    let mut at = tcp;
    while at < tcp + payload {
        let word = if at + 1 < tcp + payload {
            u16::from_be_bytes([packet[at], packet[at + 1]]) as u32
        } else {
            (packet[at] as u32) << 8
        };
        sum += word;
        at += 2;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    let checksum = !(sum as u16);
    packet[tcp + 16..tcp + 18].copy_from_slice(&checksum.to_be_bytes());
}

/// The first packet, which exists only to make the device send.
fn write_probe(stream: &mut Stream, gateway: &Ipv6Address, host: &Ipv6Address) {
    let mut packet = vec![0u8; IPV6_HEADER];
    packet[0] = 0x60;
    packet[6] = 255; // no next header
    packet[8..24].copy_from_slice(&gateway.octets());
    packet[24..40].copy_from_slice(&host.octets());
    packet[7] = 64;
    let _ = stream.write_all(&packet);
    let _ = stream.flush();
}

/// A TCP stack on the tunnel: the two ends the handshake named, and no route
/// anywhere else.
pub struct Net {
    device: Device,
    iface: Interface,
    sockets: SocketSet<'static>,
    gateway: Ipv6Address,
    /// The local port the next connection takes.
    next_port: u16,
}

impl Net {
    pub fn open(params: &TunnelParams, stream: Stream) -> Result<Net> {
        let gateway = params.server_address.parse::<Ipv6Address>().map_err(|_| {
            Error::msg(format!(
                "the device address {} is not IPv6",
                params.server_address
            ))
        })?;
        let host = params.client_address.parse::<Ipv6Address>().map_err(|_| {
            Error::msg(format!(
                "the host address {} is not IPv6",
                params.client_address
            ))
        })?;
        let mtu = usize::from(params.mtu).clamp(1280, 65535);
        let mut device = Device::new(stream, mtu);
        let mut config = Config::new(HardwareAddress::Ip);
        config.random_seed = 0x5eed;
        let mut iface = Interface::new(config, &mut device, Instant::now());
        iface.update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::Ipv6(Ipv6Cidr::new(host, 64)));
        });
        iface
            .routes_mut()
            .add_default_ipv6_route(gateway)
            .map_err(|_| Error::msg("the tunnel interface already has a default route"))?;
        // The device holds its packets until the host sends one.
        write_probe(&mut device.stream, &gateway, &host);
        Ok(Net {
            device,
            iface,
            sockets: SocketSet::new(vec![]),
            gateway,
            next_port: FIRST_LOCAL_PORT,
        })
    }

    /// Connect to a port on the device through the tunnel.
    pub fn connect(&mut self, port: u16) -> Result<Conn<'_>> {
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0u8; SOCKET_BUFFER]),
            tcp::SocketBuffer::new(vec![0u8; SOCKET_BUFFER]),
        );
        socket.set_nagle_enabled(false);
        let handle = self.sockets.add(socket);
        // Every connection takes its own local port: a connect that reuses
        // the port of a session the device is still closing is a 4-tuple it
        // drops without an answer (measured: the third connect of one tunnel
        // session stalls in SYN-SENT).
        let local = self.next_port;
        self.next_port = if self.next_port == u16::MAX {
            FIRST_LOCAL_PORT
        } else {
            self.next_port + 1
        };
        let remote = IpEndpoint::new(IpAddress::Ipv6(self.gateway), port);
        self.iface
            .poll(Instant::now(), &mut self.device, &mut self.sockets);
        {
            let socket = self.sockets.get_mut::<tcp::Socket>(handle);
            socket
                .connect(self.iface.context(), remote, local)
                .map_err(|e| Error::msg(format!("the tunnel refused the connect: {e}")))?;
        }
        let deadline = Wall::now() + Duration::from_secs(10);
        loop {
            self.iface
                .poll(Instant::now(), &mut self.device, &mut self.sockets);
            let state = self.sockets.get::<tcp::Socket>(handle).state();
            if state == tcp::State::Established {
                break;
            }
            if state == tcp::State::Closed || Wall::now() > deadline {
                self.sockets.get_mut::<tcp::Socket>(handle).abort();
                self.sockets.remove(handle);
                return Err(Error::msg(format!(
                    "the tunnel did not open port {port}: {state}"
                )));
            }
        }
        Ok(Conn {
            net: self,
            handle,
            read_timeout: Duration::from_secs(10),
        })
    }
}

/// A TCP connection carried by the tunnel. Every read pumps the stack, since
/// no thread is doing it.
pub struct Conn<'a> {
    net: &'a mut Net,
    handle: SocketHandle,
    read_timeout: Duration,
}

// openssl prints the stream inside a handshake failure's message.
impl std::fmt::Debug for Conn<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Conn").finish_non_exhaustive()
    }
}

impl Drop for Conn<'_> {
    fn drop(&mut self) {
        // Hand the connection back: close it, pump the FIN out, and remove
        // the socket. A connection that is only forgotten stays open on the
        // device's side -- the tunnel's daemon limits how many it proxies at
        // once, and the next SYN is dropped without an answer (measured: the
        // third connect of one tunnel session stalls in SYN-SENT).
        self.net.sockets.get_mut::<tcp::Socket>(self.handle).close();
        for _ in 0..40 {
            let _ =
                self.net
                    .iface
                    .poll(Instant::now(), &mut self.net.device, &mut self.net.sockets);
        }
        let _ = self.net.sockets.remove(self.handle);
    }
}

impl Conn<'_> {
    pub fn set_read_timeout(&mut self, timeout: Duration) {
        self.read_timeout = timeout;
    }
    /// Nonblocking operations for a local debugger's duplex relay. An empty
    /// live receive buffer is WouldBlock; only a peer FIN is EOF.
    pub fn try_read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.pump();
        match self
            .net
            .sockets
            .get_mut::<tcp::Socket>(self.handle)
            .recv_slice(buf)
        {
            Ok(0) => Err(std::io::ErrorKind::WouldBlock.into()),
            Ok(n) => Ok(n),
            Err(tcp::RecvError::Finished) => Ok(0),
            Err(tcp::RecvError::InvalidState) => Err(std::io::ErrorKind::ConnectionReset.into()),
        }
    }

    pub fn try_write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.pump();
        match self
            .net
            .sockets
            .get_mut::<tcp::Socket>(self.handle)
            .send_slice(buf)
        {
            Ok(0) => Err(std::io::ErrorKind::WouldBlock.into()),
            Ok(n) => Ok(n),
            Err(_) => Err(std::io::ErrorKind::BrokenPipe.into()),
        }
    }
    pub(crate) fn pump(&mut self) {
        self.net
            .iface
            .poll(Instant::now(), &mut self.net.device, &mut self.net.sockets);
    }

    /// Pump for a while, so the device's answer arrives.
    pub fn pump_ms(&mut self, ms: u64) {
        let until = Wall::now() + Duration::from_millis(ms);
        while Wall::now() < until {
            self.pump();
        }
    }

    /// The last frame the device sent, for measuring.
    pub fn debug_frame(&self) -> &[u8] {
        &self.net.device.debug_frame
    }
}

impl Read for Conn<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let deadline = Wall::now() + self.read_timeout;
        loop {
            self.pump();
            match self
                .net
                .sockets
                .get_mut::<tcp::Socket>(self.handle)
                .recv_slice(buf)
            {
                Ok(n) if n > 0 => return Ok(n),
                Err(tcp::RecvError::Finished) => return Ok(0),
                Err(tcp::RecvError::InvalidState) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "the device closed the tunnel connection",
                    ));
                }
                _ => {
                    if Wall::now() > deadline {
                        if self.read_timeout >= Duration::from_secs(1)
                            && std::env::var_os("XTOOL_RSD_DEBUG").is_some()
                        {
                            let socket = self.net.sockets.get::<tcp::Socket>(self.handle);
                            eprintln!(
                                "tunnel: read timeout state={} tx={} rx={}",
                                socket.state(),
                                socket.send_queue(),
                                socket.recv_queue()
                            );
                        }
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "the tunnel sent nothing",
                        ));
                    }
                }
            }
        }
    }
}

impl Write for Conn<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let deadline = Wall::now() + Duration::from_secs(10);
        loop {
            self.pump();
            match self
                .net
                .sockets
                .get_mut::<tcp::Socket>(self.handle)
                .send_slice(buf)
            {
                Ok(n) if n > 0 => return Ok(n),
                Ok(_) => {
                    if Wall::now() > deadline {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "the tunnel send buffer stayed full",
                        ));
                    }
                }
                Err(error) => {
                    if Wall::now() > deadline {
                        // The smoltcp reason is one measurement, the last
                        // frame the device sent is the other: a RST answers
                        // "why is the socket not open".
                        let last = &self.net.device.debug_frame;
                        let shown = &last[..last.len().min(72)];
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::WriteZero,
                            format!("the tunnel write failed: {error}; last frame {shown:02x?}"),
                        ));
                    }
                }
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.pump();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmented_tunnel_packets_survive_idle_timeouts_and_coalescing() {
        let (host, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut device = Device::new(Stream::plain(host).unwrap(), 1280);
        let mut packet = vec![0u8; 44];
        packet[0] = 0x60;
        packet[6] = 17;
        packet[4..6].copy_from_slice(&4u16.to_be_bytes());
        packet[40..].copy_from_slice(b"test");
        peer.write_all(&packet[..13]).unwrap();
        assert!(device.read_packet().is_none());
        peer.write_all(&packet[13..]).unwrap();
        peer.write_all(&packet).unwrap();
        assert_eq!(device.read_packet(), Some(44));
        assert_eq!(device.debug_frame, packet);
        assert_eq!(device.read_packet(), Some(44));
        assert_eq!(device.debug_frame, packet);
    }

    /// A TCP/IPv6 packet: 40-byte header, 20-byte TCP header, no options.
    fn packet() -> Vec<u8> {
        let mut p = vec![0u8; IPV6_HEADER + 20];
        p[0] = 0x60;
        p[6] = 6;
        p[4..6].copy_from_slice(&20u16.to_be_bytes());
        p[IPV6_HEADER + 12] = 5 << 4; // data offset 20
        p
    }

    #[test]
    fn the_timestamp_option_grows_the_header_and_the_payload() {
        let mut p = packet();
        append_timestamp(&mut p, 7, 3);
        assert_eq!(p[IPV6_HEADER + 12] >> 4, 8, "data offset 32");
        assert_eq!(
            u16::from_be_bytes([p[4], p[5]]) as usize,
            32,
            "the payload grew by the option"
        );
        assert_eq!(&p[IPV6_HEADER + 20..IPV6_HEADER + 24], &[1, 1, 8, 10]);
        assert_eq!(
            &p[IPV6_HEADER + 24..IPV6_HEADER + 28],
            &7u32.to_be_bytes(),
            "our clock"
        );
        assert_eq!(
            &p[IPV6_HEADER + 28..IPV6_HEADER + 32],
            &3u32.to_be_bytes(),
            "the peer's clock echoed"
        );
    }

    #[test]
    fn the_option_is_taken_back_off_on_the_way_in() {
        let mut p = packet();
        append_timestamp(&mut p, 99, 5);
        assert_eq!(strip_timestamp(&mut p), Some(99));
        assert_eq!(p[IPV6_HEADER + 12] >> 4, 5, "data offset back to 20");
        assert_eq!(u16::from_be_bytes([p[4], p[5]]) as usize, 20);
        assert_eq!(p.len(), IPV6_HEADER + 20);
    }

    #[test]
    fn a_packet_without_the_option_is_left_alone() {
        let mut p = packet();
        assert_eq!(strip_timestamp(&mut p), None);
        assert_eq!(p.len(), IPV6_HEADER + 20);
    }
}
