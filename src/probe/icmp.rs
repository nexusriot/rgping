use std::io::{Read, Write};
use std::net::SocketAddr;
use std::time::Instant;

use socket2::{Domain, Protocol, Socket, Type};

use super::process::brief;
use super::tcp::resolve;
use super::{Family, Outcome, ProbeOptions};

pub const ECHO_REQUEST_V4: u8 = 8;
pub const ECHO_REPLY_V4: u8 = 0;
pub const ECHO_REQUEST_V6: u8 = 128;
pub const ECHO_REPLY_V6: u8 = 129;

const HEADER_LEN: usize = 8;
const MAGIC: &[u8; 6] = b"RGPING";
const DEFAULT_PAYLOAD: usize = 56;
const RECV_BUF: usize = 1500;

/// What a received packet turned out to be.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    /// Our echo reply, matched on sequence and payload magic.
    Ours,
    /// An ICMP error naming the failure, e.g. destination unreachable.
    IcmpError { icmp_type: u8, code: u8 },
    /// Somebody else's traffic; a raw socket sees all of it.
    NotOurs,
}

/// Internet checksum (RFC 1071).
pub fn checksum(data: &[u8]) -> u16 {
    let mut sum = 0u32;
    let mut chunks = data.chunks_exact(2);
    for c in &mut chunks {
        sum += u16::from_be_bytes([c[0], c[1]]) as u32;
    }
    if let [last] = chunks.remainder() {
        sum += (*last as u32) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Build an echo request. ICMPv6 checksums are left to the kernel, which is
/// required to compute them for `IPPROTO_ICMPV6` sockets.
pub fn build_echo(v6: bool, ident: u16, seq: u16, payload_len: usize) -> Vec<u8> {
    let mut pkt = vec![0u8; HEADER_LEN + payload_len];
    pkt[0] = if v6 { ECHO_REQUEST_V6 } else { ECHO_REQUEST_V4 };
    pkt[1] = 0;
    pkt[4..6].copy_from_slice(&ident.to_be_bytes());
    pkt[6..8].copy_from_slice(&seq.to_be_bytes());

    let body = &mut pkt[HEADER_LEN..];
    for (i, b) in body.iter_mut().enumerate() {
        *b = if i < MAGIC.len() {
            MAGIC[i]
        } else {
            (i % 256) as u8
        };
    }

    if !v6 {
        let sum = checksum(&pkt);
        pkt[2..4].copy_from_slice(&sum.to_be_bytes());
    }
    pkt
}

/// Classify a received packet, stripping the IPv4 header a raw socket includes.
///
/// Matching ignores the identifier: Linux rewrites it on `SOCK_DGRAM` ICMP
/// sockets, so the sequence number plus our payload magic is what identifies
/// our own traffic.
pub fn parse_reply(buf: &[u8], v6: bool, seq: u16) -> Reply {
    let icmp = strip_ip_header(buf, v6);
    if icmp.len() < HEADER_LEN {
        return Reply::NotOurs;
    }
    let icmp_type = icmp[0];
    let code = icmp[1];
    let expected_reply = if v6 { ECHO_REPLY_V6 } else { ECHO_REPLY_V4 };
    let expected_request = if v6 { ECHO_REQUEST_V6 } else { ECHO_REQUEST_V4 };

    if icmp_type == expected_reply {
        let got_seq = u16::from_be_bytes([icmp[6], icmp[7]]);
        let magic_ok = icmp.len() >= HEADER_LEN + MAGIC.len()
            && &icmp[HEADER_LEN..HEADER_LEN + MAGIC.len()] == MAGIC;
        if got_seq == seq && magic_ok {
            return Reply::Ours;
        }
        return Reply::NotOurs;
    }

    if icmp_type == expected_request {
        return Reply::NotOurs;
    }

    Reply::IcmpError { icmp_type, code }
}

fn strip_ip_header(buf: &[u8], v6: bool) -> &[u8] {
    if v6 || buf.is_empty() {
        return buf;
    }
    // A raw IPv4 socket hands back the IP header; a datagram socket does not.
    if buf[0] >> 4 == 4 {
        let ihl = (buf[0] & 0x0f) as usize * 4;
        if ihl >= 20 && buf.len() > ihl {
            return &buf[ihl..];
        }
    }
    buf
}

pub fn describe_icmp_error(v6: bool, icmp_type: u8, code: u8) -> String {
    let text = if v6 {
        match (icmp_type, code) {
            (1, 0) => "no route to destination",
            (1, 1) => "administratively prohibited",
            (1, 3) => "address unreachable",
            (1, 4) => "port unreachable",
            (2, _) => "packet too big",
            (3, 0) => "hop limit exceeded",
            _ => "ICMPv6 error",
        }
    } else {
        match (icmp_type, code) {
            (3, 0) => "destination network unreachable",
            (3, 1) => "destination host unreachable",
            (3, 3) => "destination port unreachable",
            (3, 13) => "administratively prohibited",
            (11, _) => "TTL exceeded in transit",
            _ => "ICMP error",
        }
    };
    format!("{text} (type {icmp_type} code {code})")
}

/// Talk ICMP directly instead of shelling out to `ping`.
pub struct IcmpProbe {
    host: String,
    ident: u16,
    seq: u16,
}

impl IcmpProbe {
    pub fn new(host: String) -> Self {
        Self {
            host,
            ident: (std::process::id() & 0xffff) as u16,
            seq: 0,
        }
    }

    pub async fn probe(&mut self, opts: &ProbeOptions) -> Outcome {
        let addr = match resolve(&self.host, 0, opts.family).await {
            Ok(addr) => addr,
            Err(e) => return Outcome::Error(e),
        };
        self.seq = self.seq.wrapping_add(1);

        let ident = self.ident;
        let seq = self.seq;
        let opts = opts.clone();
        match tokio::task::spawn_blocking(move || echo_once(addr, ident, seq, &opts)).await {
            Ok(outcome) => outcome,
            Err(e) => Outcome::Error(brief(&e.to_string(), 72)),
        }
    }
}

/// Open the most privilege-frugal ICMP socket the system will allow.
fn open_socket(v6: bool) -> std::io::Result<Socket> {
    let (domain, protocol) = if v6 {
        (Domain::IPV6, Protocol::ICMPV6)
    } else {
        (Domain::IPV4, Protocol::ICMPV4)
    };
    Socket::new(domain, Type::DGRAM, Some(protocol))
        .or_else(|_| Socket::new(domain, Type::RAW, Some(protocol)))
}

fn echo_once(addr: SocketAddr, ident: u16, seq: u16, opts: &ProbeOptions) -> Outcome {
    let v6 = addr.is_ipv6();
    let mut socket = match open_socket(v6) {
        Ok(s) => s,
        Err(e) => {
            return Outcome::Error(format!(
                "cannot open an ICMP socket ({e}); grant CAP_NET_RAW \
                 (setcap cap_net_raw+ep $(which rgping)) or widen \
                 net.ipv4.ping_group_range, or use --backend system"
            ))
        }
    };

    if let Err(e) = configure(&socket, v6, opts) {
        return Outcome::Error(brief(&e.to_string(), 72));
    }
    if let Err(e) = socket.set_read_timeout(Some(opts.timeout)) {
        return Outcome::Error(brief(&e.to_string(), 72));
    }

    let payload = opts.payload_size.unwrap_or(DEFAULT_PAYLOAD);
    let packet = build_echo(v6, ident, seq, payload);

    let started = Instant::now();
    if let Err(e) = socket.connect(&addr.into()) {
        return Outcome::Error(brief(&e.to_string(), 72));
    }
    if let Err(e) = socket.write_all(&packet) {
        return Outcome::Error(brief(&e.to_string(), 72));
    }

    let mut buf = [0u8; RECV_BUF];
    loop {
        let remaining = opts.timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Outcome::Timeout;
        }
        if socket.set_read_timeout(Some(remaining)).is_err() {
            return Outcome::Timeout;
        }
        match socket.read(&mut buf) {
            Ok(0) => return Outcome::Timeout,
            Ok(n) => match parse_reply(&buf[..n], v6, seq) {
                Reply::Ours => return Outcome::Reply(started.elapsed().as_secs_f64() * 1000.0),
                Reply::IcmpError { icmp_type, code } => {
                    return Outcome::Error(describe_icmp_error(v6, icmp_type, code))
                }
                Reply::NotOurs => continue,
            },
            Err(e) if is_timeout(&e) => return Outcome::Timeout,
            Err(e) => return Outcome::Error(brief(&e.to_string(), 72)),
        }
    }
}

fn configure(socket: &Socket, v6: bool, opts: &ProbeOptions) -> std::io::Result<()> {
    if let Some(ttl) = opts.ttl {
        if v6 {
            socket.set_unicast_hops_v6(ttl)?;
        } else {
            socket.set_ttl_v4(ttl)?;
        }
    }
    if let Some(iface) = &opts.interface {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            socket.bind_device(Some(iface.as_bytes()))?;
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let _ = iface;
            return Err(std::io::Error::other(
                "--interface is not supported by the native ICMP backend here",
            ));
        }
    }
    Ok(())
}

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// Whether this process can open an ICMP socket at all, so the CLI can refuse
/// `--backend icmp` up front instead of graphing a wall of failures.
pub fn availability_error(family: Family) -> Option<String> {
    let v6 = family == Family::V6;
    match open_socket(v6) {
        Ok(_) => None,
        Err(e) => Some(format!(
            "the native ICMP backend cannot open a socket ({e}). Grant the \
             capability with `sudo setcap cap_net_raw+ep $(which rgping)`, widen \
             `net.ipv4.ping_group_range`, or drop --backend icmp to use the \
             system ping"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn checksum_of_a_packet_including_its_own_checksum_is_zero() {
        let pkt = build_echo(false, 0x1234, 7, 56);
        assert_eq!(checksum(&pkt), 0, "RFC 1071 self-verification");
    }

    #[test]
    fn checksum_handles_odd_lengths() {
        assert_eq!(checksum(&[0x00]), 0xffff);
        assert_eq!(checksum(&[0xff, 0xff]), 0x0000);
        assert_eq!(checksum(&[]), 0xffff);
    }

    #[test]
    fn echo_request_has_the_right_header_fields() {
        let pkt = build_echo(false, 0xabcd, 42, 56);
        assert_eq!(pkt.len(), HEADER_LEN + 56);
        assert_eq!(pkt[0], ECHO_REQUEST_V4);
        assert_eq!(pkt[1], 0);
        assert_eq!(u16::from_be_bytes([pkt[4], pkt[5]]), 0xabcd);
        assert_eq!(u16::from_be_bytes([pkt[6], pkt[7]]), 42);
        assert_eq!(&pkt[HEADER_LEN..HEADER_LEN + 6], MAGIC);
    }

    #[test]
    fn icmpv6_leaves_the_checksum_to_the_kernel() {
        let pkt = build_echo(true, 1, 1, 16);
        assert_eq!(pkt[0], ECHO_REQUEST_V6);
        assert_eq!(&pkt[2..4], &[0, 0]);
    }

    /// Turn a request into the reply the peer would send back.
    fn as_reply(mut pkt: Vec<u8>, v6: bool) -> Vec<u8> {
        pkt[0] = if v6 { ECHO_REPLY_V6 } else { ECHO_REPLY_V4 };
        pkt
    }

    #[test]
    fn our_own_reply_is_recognised() {
        let reply = as_reply(build_echo(false, 7, 99, 56), false);
        assert_eq!(parse_reply(&reply, false, 99), Reply::Ours);
    }

    #[test]
    fn a_reply_to_a_different_sequence_is_ignored() {
        let reply = as_reply(build_echo(false, 7, 99, 56), false);
        assert_eq!(parse_reply(&reply, false, 98), Reply::NotOurs);
    }

    #[test]
    fn a_reply_without_our_magic_belongs_to_another_process() {
        let mut reply = as_reply(build_echo(false, 7, 99, 56), false);
        reply[HEADER_LEN] = b'X';
        assert_eq!(
            parse_reply(&reply, false, 99),
            Reply::NotOurs,
            "a raw socket sees every process's ICMP traffic"
        );
    }

    #[test]
    fn a_raw_socket_reply_behind_an_ip_header_is_still_matched() {
        let mut framed = vec![0u8; 20];
        framed[0] = 0x45;
        framed.extend_from_slice(&as_reply(build_echo(false, 7, 5, 56), false));
        assert_eq!(parse_reply(&framed, false, 5), Reply::Ours);
    }

    #[test]
    fn an_ip_header_with_options_is_skipped_by_its_ihl() {
        let mut framed = vec![0u8; 24];
        framed[0] = 0x46;
        framed.extend_from_slice(&as_reply(build_echo(false, 7, 5, 56), false));
        assert_eq!(parse_reply(&framed, false, 5), Reply::Ours);
    }

    #[test]
    fn our_own_outgoing_echo_is_not_mistaken_for_a_reply() {
        let request = build_echo(false, 7, 5, 56);
        assert_eq!(parse_reply(&request, false, 5), Reply::NotOurs);
    }

    #[test]
    fn icmp_errors_are_reported_rather_than_looking_like_loss() {
        let mut pkt = vec![0u8; 20];
        pkt[0] = 0x45;
        pkt.extend_from_slice(&[3, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            parse_reply(&pkt, false, 1),
            Reply::IcmpError {
                icmp_type: 3,
                code: 1
            }
        );
        assert!(describe_icmp_error(false, 3, 1).contains("host unreachable"));
        assert!(describe_icmp_error(false, 11, 0).contains("TTL exceeded"));
        assert!(describe_icmp_error(true, 1, 4).contains("port unreachable"));
    }

    #[test]
    fn truncated_packets_are_ignored() {
        assert_eq!(parse_reply(&[], false, 1), Reply::NotOurs);
        assert_eq!(parse_reply(&[0, 0, 0], false, 1), Reply::NotOurs);
    }

    #[test]
    fn ipv6_replies_skip_ip_header_stripping() {
        let reply = as_reply(build_echo(true, 7, 3, 16), true);
        assert_eq!(parse_reply(&reply, true, 3), Reply::Ours);
    }

    #[tokio::test]
    async fn an_unavailable_socket_explains_how_to_enable_it() {
        // Whether this environment permits ICMP sockets is not ours to decide;
        // either way the user must get an actionable message, never silence.
        match availability_error(Family::V4) {
            Some(msg) => {
                assert!(msg.contains("setcap"), "{msg}");
                assert!(msg.contains("--backend"), "{msg}");
            }
            None => {
                let mut p = IcmpProbe::new("127.0.0.1".into());
                let opts = ProbeOptions {
                    timeout: Duration::from_millis(1500),
                    ..Default::default()
                };
                assert!(matches!(p.probe(&opts).await, Outcome::Reply(_)));
            }
        }
    }
}
