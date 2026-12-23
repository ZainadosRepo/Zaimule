//! Passerelle NAT sortante (0 port ouvert) pour le mode **Point d'Accès Virtuel Nintendo WFC**
//! (`ZaimuleAP`) de **Zaimule Phase 4**.
//!
//! - Ne lie **aucun port d'écoute** sur la machine ni sur la box du joueur : ouvre uniquement
//!   des sockets UDP / TCP sortants éphémères vers le serveur DNS/WFC choisi par l'utilisateur.
//! - Traduit les paquets IPv4 UDP & TCP émis par le contrôleur Wi-Fi ARM7 de la Nintendo DS
//!   (`nds_core::wifi`) et réinjecte les réponses IPv4 (sommes de contrôle IP/UDP/TCP recalculées)
//!   dans le tampon circulaire RX 802.11b de la console.
//! - N'atteint que des adresses publiques : une ROM ne peut pas viser cette machine ni le réseau
//!   local, sauf le serveur WFC que le joueur a lui-même saisi.
//! - Borné strictement en mémoire (max 16 flux UDP, max 16 sessions TCP, expiration 30 s).

use std::collections::{HashMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, UdpSocket};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

const MAX_UDP_FLOWS: usize = 16;
const MAX_TCP_FLOWS: usize = 16;
const FLOW_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TCP_CONNECT_WINDOW: Duration = Duration::from_secs(10);
const MAX_TCP_CONNECTS_PER_WINDOW: usize = 32;
const MAX_INBOUND_IP_QUEUE: usize = 64;
const MAX_TCP_SEGMENT_PAYLOAD: usize = 1360;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FlowKey {
    ds_ip: [u8; 4],
    ds_port: u16,
    remote_ip: [u8; 4],
    remote_port: u16,
}

struct UdpFlow {
    socket: UdpSocket,
    last_active: Instant,
}

enum TcpLink {
    Connecting(oneshot::Receiver<io::Result<TcpStream>>),
    Open(TcpStream),
}

struct TcpFlow {
    link: TcpLink,
    initial_seq: u32,
    my_seq: u32,
    peer_seq: u32,
    fin_sent: bool,
    last_active: Instant,
}

struct GatewayInner {
    wfc_server: Option<Ipv4Addr>,
    udp_flows: HashMap<FlowKey, UdpFlow>,
    tcp_flows: HashMap<FlowKey, TcpFlow>,
    recent_connects: VecDeque<Instant>,
    inbound_ip: VecDeque<Vec<u8>>,
    ip_ident: u16,
    next_seq_seed: u32,
    forwarded_out: u64,
    forwarded_in: u64,
}

impl Default for GatewayInner {
    fn default() -> Self {
        Self {
            wfc_server: None,
            udp_flows: HashMap::new(),
            tcp_flows: HashMap::new(),
            recent_connects: VecDeque::new(),
            inbound_ip: VecDeque::with_capacity(32),
            ip_ident: 1,
            next_seq_seed: 0x4E44_5301,
            forwarded_out: 0,
            forwarded_in: 0,
        }
    }
}

/// Passerelle NAT sortante non-bloquante pour le trafic IPv4 externe du Point d'Accès Virtuel DS.
#[derive(Default)]
pub struct NdsWfcGateway {
    inner: Mutex<GatewayInner>,
}

impl NdsWfcGateway {
    pub fn new() -> Self {
        Self::default()
    }

    /// Autorise le serveur WFC saisi par le joueur, même s'il est sur cette machine ou son réseau.
    pub fn set_wfc_server(&self, server: Option<[u8; 4]>) {
        let server = server.map(Ipv4Addr::from);
        if let Ok(mut g) = self.inner.lock() {
            if g.wfc_server != server {
                g.wfc_server = server;
                g.clear_flows();
            }
        }
    }

    /// Ferme immédiatement tous les sockets NAT actifs et vide les files d'attente.
    pub fn reset(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.clear_flows();
        }
    }

    /// Transmet un paquet IPv4 sortant émis par la Nintendo DS (UDP ou TCP) vers sa cible distante.
    pub fn submit_outbound_ipv4(&self, ip: &[u8]) {
        if ip.len() < 20 || (ip[0] >> 4) != 4 {
            return;
        }
        let ihl = usize::from(ip[0] & 0x0F) * 4;
        let total_len = usize::from(u16::from_be_bytes([ip[2], ip[3]])).min(ip.len());
        if ihl < 20 || total_len < ihl {
            return;
        }
        let proto = ip[9];
        let src_ip = [ip[12], ip[13], ip[14], ip[15]];
        let dst_ip = [ip[16], ip[17], ip[18], ip[19]];
        let l4 = &ip[ihl..total_len];

        let Ok(mut g) = self.inner.lock() else {
            return;
        };
        let now = Instant::now();
        g.prune_idle(now);

        match proto {
            17 if l4.len() >= 8 => {
                let ds_port = u16::from_be_bytes([l4[0], l4[1]]);
                let remote_port = u16::from_be_bytes([l4[2], l4[3]]);
                let payload = &l4[8..];
                g.handle_outbound_udp(
                    FlowKey {
                        ds_ip: src_ip,
                        ds_port,
                        remote_ip: dst_ip,
                        remote_port,
                    },
                    payload,
                    now,
                );
            }
            6 if l4.len() >= 20 => {
                let ds_port = u16::from_be_bytes([l4[0], l4[1]]);
                let remote_port = u16::from_be_bytes([l4[2], l4[3]]);
                let seq = u32::from_be_bytes([l4[4], l4[5], l4[6], l4[7]]);
                let data_off = usize::from((l4[12] >> 4) & 0x0F) * 4;
                if data_off < 20 || data_off > l4.len() {
                    return;
                }
                let flags = l4[13];
                let payload = &l4[data_off..];
                g.handle_outbound_tcp(
                    FlowKey {
                        ds_ip: src_ip,
                        ds_port,
                        remote_ip: dst_ip,
                        remote_port,
                    },
                    seq,
                    flags,
                    payload,
                    now,
                );
            }
            _ => {}
        }
    }

    /// Sondage non-bloquant de tous les sockets NAT actifs et récupération des paquets IPv4 entrants.
    pub fn poll_inbound_ipv4(&self) -> Vec<Vec<u8>> {
        let Ok(mut g) = self.inner.lock() else {
            return Vec::new();
        };
        let now = Instant::now();
        g.poll_sockets(now);
        g.prune_idle(now);
        g.inbound_ip.drain(..).collect()
    }
}

impl GatewayInner {
    fn clear_flows(&mut self) {
        self.udp_flows.clear();
        self.tcp_flows.clear();
        self.inbound_ip.clear();
    }

    fn is_allowed_destination(&self, ip: Ipv4Addr) -> bool {
        is_public_ipv4(ip) || self.wfc_server == Some(ip)
    }

    fn next_ip_id(&mut self) -> u16 {
        let id = self.ip_ident;
        self.ip_ident = self.ip_ident.wrapping_add(1);
        id
    }

    fn push_inbound(&mut self, pkt: Vec<u8>) {
        if self.inbound_ip.len() >= MAX_INBOUND_IP_QUEUE {
            let _ = self.inbound_ip.pop_front();
        }
        self.inbound_ip.push_back(pkt);
        self.forwarded_in = self.forwarded_in.saturating_add(1);
    }

    fn prune_idle(&mut self, now: Instant) {
        self.udp_flows
            .retain(|_, f| now.duration_since(f.last_active) <= FLOW_IDLE_TIMEOUT);
        self.tcp_flows
            .retain(|_, f| now.duration_since(f.last_active) <= FLOW_IDLE_TIMEOUT);
    }

    fn handle_outbound_udp(&mut self, key: FlowKey, payload: &[u8], now: Instant) {
        if !self.udp_flows.contains_key(&key) {
            if !self.is_allowed_destination(Ipv4Addr::from(key.remote_ip)) {
                return;
            }
            if self.udp_flows.len() >= MAX_UDP_FLOWS {
                return;
            }
            let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
                return;
            };
            if sock.set_nonblocking(true).is_err() {
                return;
            }
            let target = SocketAddrV4::new(Ipv4Addr::from(key.remote_ip), key.remote_port);
            if sock.connect(target).is_err() {
                return;
            }
            self.udp_flows.insert(
                key,
                UdpFlow {
                    socket: sock,
                    last_active: now,
                },
            );
        }
        if let Some(flow) = self.udp_flows.get_mut(&key) {
            if flow.socket.send(payload).is_ok() {
                flow.last_active = now;
                self.forwarded_out = self.forwarded_out.saturating_add(1);
            }
        }
    }

    fn handle_outbound_tcp(
        &mut self,
        key: FlowKey,
        seq: u32,
        flags: u8,
        payload: &[u8],
        now: Instant,
    ) {
        let syn = (flags & 0x02) != 0;
        let fin = (flags & 0x01) != 0;
        let rst = (flags & 0x04) != 0;

        if rst {
            self.tcp_flows.remove(&key);
            return;
        }

        if syn {
            let peer_seq = seq.wrapping_add(1);
            if let Some(flow) = self.tcp_flows.get(&key) {
                if flow.peer_seq == peer_seq {
                    // SYN retransmis : la connexion en cours répondra, celle établie répète son SYN-ACK.
                    if matches!(flow.link, TcpLink::Open(_)) {
                        let initial_seq = flow.initial_seq;
                        let syn_ack = self.wrap_tcp_ipv4(key, initial_seq, peer_seq, 0x12, &[]);
                        self.push_inbound(syn_ack);
                    }
                    return;
                }
            } else if self.tcp_flows.len() >= MAX_TCP_FLOWS {
                return;
            }
            let remote_ip = Ipv4Addr::from(key.remote_ip);
            if !self.is_allowed_destination(remote_ip) {
                let rst_pkt = self.wrap_tcp_ipv4(key, 0, peer_seq, 0x14, &[]);
                self.push_inbound(rst_pkt);
                return;
            }
            // Un RST libère un flux : sans limite de débit, une ROM pourrait inonder un hôte de SYN.
            self.recent_connects
                .retain(|t| now.duration_since(*t) < TCP_CONNECT_WINDOW);
            if self.recent_connects.len() >= MAX_TCP_CONNECTS_PER_WINDOW {
                return;
            }
            self.recent_connects.push_back(now);
            let target = SocketAddr::V4(SocketAddrV4::new(remote_ip, key.remote_port));
            let initial_seq = self.next_seq_seed;
            self.next_seq_seed = self.next_seq_seed.wrapping_add(0x0001_0000);
            self.tcp_flows.insert(
                key,
                TcpFlow {
                    link: TcpLink::Connecting(spawn_connect(target)),
                    initial_seq,
                    my_seq: initial_seq.wrapping_add(1),
                    peer_seq,
                    fin_sent: false,
                    last_active: now,
                },
            );
            return;
        }

        let mut ack_to_send: Option<(u32, u32, u8)> = None;
        let mut remove_flow = false;
        if let Some(flow) = self.tcp_flows.get_mut(&key) {
            flow.last_active = now;
            if let TcpLink::Open(stream) = &mut flow.link {
                if !payload.is_empty() {
                    match stream.write_all(payload) {
                        Ok(()) => {
                            flow.peer_seq = seq.wrapping_add(payload.len() as u32);
                            self.forwarded_out = self.forwarded_out.saturating_add(1);
                            ack_to_send = Some((flow.my_seq, flow.peer_seq, 0x10));
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                        Err(_) => {
                            remove_flow = true;
                            ack_to_send = Some((flow.my_seq, flow.peer_seq, 0x14));
                        }
                    }
                }
            }
            if fin {
                flow.peer_seq = seq.wrapping_add(payload.len() as u32 + 1);
                if let TcpLink::Open(stream) = &flow.link {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                }
                ack_to_send = Some((flow.my_seq, flow.peer_seq, 0x11));
                remove_flow = true;
            }
        }
        if remove_flow {
            self.tcp_flows.remove(&key);
        }
        if let Some((my_seq, peer_seq, fl)) = ack_to_send {
            let pkt = self.wrap_tcp_ipv4(key, my_seq, peer_seq, fl, &[]);
            self.push_inbound(pkt);
        }
    }

    fn poll_sockets(&mut self, now: Instant) {
        let mut buf = [0u8; MAX_TCP_SEGMENT_PAYLOAD];

        // 1. Sondage non-bloquant des flux UDP
        let mut udp_ready: Vec<(FlowKey, Vec<u8>)> = Vec::new();
        for (&key, flow) in &mut self.udp_flows {
            for _ in 0..4 {
                match flow.socket.recv(&mut buf) {
                    Ok(n) if n > 0 => {
                        flow.last_active = now;
                        udp_ready.push((key, buf[..n].to_vec()));
                    }
                    _ => break,
                }
            }
        }
        for (key, data) in udp_ready {
            let pkt = self.wrap_udp_ipv4(key, &data);
            self.push_inbound(pkt);
        }

        // 2. Sondage non-bloquant des flux TCP
        let mut tcp_ready: Vec<(FlowKey, u32, u32, u8, Vec<u8>)> = Vec::new();
        let mut closed_keys: Vec<FlowKey> = Vec::new();
        for (&key, flow) in &mut self.tcp_flows {
            if flow.fin_sent {
                continue;
            }
            let stream = match &mut flow.link {
                TcpLink::Open(stream) => stream,
                TcpLink::Connecting(rx) => {
                    match rx.try_recv() {
                        Err(oneshot::error::TryRecvError::Empty) => {}
                        Ok(Ok(stream)) => {
                            let _ = stream.set_nodelay(true);
                            flow.link = TcpLink::Open(stream);
                            flow.last_active = now;
                            tcp_ready.push((
                                key,
                                flow.initial_seq,
                                flow.peer_seq,
                                0x12,
                                Vec::new(),
                            ));
                        }
                        Ok(Err(_)) | Err(oneshot::error::TryRecvError::Closed) => {
                            tcp_ready.push((key, 0, flow.peer_seq, 0x14, Vec::new()));
                            closed_keys.push(key);
                        }
                    }
                    continue;
                }
            };
            match stream.read(&mut buf) {
                Ok(0) => {
                    flow.fin_sent = true;
                    tcp_ready.push((key, flow.my_seq, flow.peer_seq, 0x11, Vec::new()));
                    flow.my_seq = flow.my_seq.wrapping_add(1);
                    closed_keys.push(key);
                }
                Ok(n) => {
                    flow.last_active = now;
                    let seg_seq = flow.my_seq;
                    flow.my_seq = flow.my_seq.wrapping_add(n as u32);
                    tcp_ready.push((key, seg_seq, flow.peer_seq, 0x18, buf[..n].to_vec()));
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => {
                    tcp_ready.push((key, flow.my_seq, flow.peer_seq, 0x14, Vec::new()));
                    closed_keys.push(key);
                }
            }
        }
        for key in closed_keys {
            self.tcp_flows.remove(&key);
        }
        for (key, my_seq, peer_seq, flags, data) in tcp_ready {
            let pkt = self.wrap_tcp_ipv4(key, my_seq, peer_seq, flags, &data);
            self.push_inbound(pkt);
        }
    }

    fn wrap_udp_ipv4(&mut self, key: FlowKey, payload: &[u8]) -> Vec<u8> {
        let udp_len = (8 + payload.len()) as u16;
        let mut udp = Vec::with_capacity(usize::from(udp_len));
        udp.extend_from_slice(&key.remote_port.to_be_bytes());
        udp.extend_from_slice(&key.ds_port.to_be_bytes());
        udp.extend_from_slice(&udp_len.to_be_bytes());
        udp.extend_from_slice(&[0x00, 0x00]);
        udp.extend_from_slice(payload);
        let chk = transport_checksum(key.remote_ip, key.ds_ip, 17, &udp);
        let chk = if chk == 0 { 0xFFFF } else { chk };
        udp[6..8].copy_from_slice(&chk.to_be_bytes());
        self.build_ipv4(key.remote_ip, key.ds_ip, 17, &udp)
    }

    fn wrap_tcp_ipv4(
        &mut self,
        key: FlowKey,
        seq: u32,
        ack: u32,
        flags: u8,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut tcp = Vec::with_capacity(20 + payload.len());
        tcp.extend_from_slice(&key.remote_port.to_be_bytes());
        tcp.extend_from_slice(&key.ds_port.to_be_bytes());
        tcp.extend_from_slice(&seq.to_be_bytes());
        tcp.extend_from_slice(&ack.to_be_bytes());
        tcp.push(0x50);
        tcp.push(flags);
        tcp.extend_from_slice(&4096u16.to_be_bytes());
        tcp.extend_from_slice(&[0x00, 0x00]);
        tcp.extend_from_slice(&[0x00, 0x00]);
        tcp.extend_from_slice(payload);
        let chk = transport_checksum(key.remote_ip, key.ds_ip, 6, &tcp);
        tcp[16..18].copy_from_slice(&chk.to_be_bytes());
        self.build_ipv4(key.remote_ip, key.ds_ip, 6, &tcp)
    }

    fn build_ipv4(&mut self, src: [u8; 4], dst: [u8; 4], proto: u8, payload: &[u8]) -> Vec<u8> {
        let total_len = (20 + payload.len()) as u16;
        let id = self.next_ip_id();
        let mut ip = Vec::with_capacity(usize::from(total_len));
        ip.push(0x45);
        ip.push(0x00);
        ip.extend_from_slice(&total_len.to_be_bytes());
        ip.extend_from_slice(&id.to_be_bytes());
        ip.extend_from_slice(&0x4000u16.to_be_bytes());
        ip.push(64);
        ip.push(proto);
        ip.extend_from_slice(&[0x00, 0x00]);
        ip.extend_from_slice(&src);
        ip.extend_from_slice(&dst);
        let chk = ipv4_checksum(&ip[..20]);
        ip[10..12].copy_from_slice(&chk.to_be_bytes());
        ip.extend_from_slice(payload);
        ip
    }
}

/// Établit la connexion hors du chemin de frame, qui ne fait que consulter le résultat.
fn spawn_connect(target: SocketAddr) -> oneshot::Receiver<io::Result<TcpStream>> {
    let (mut tx, rx) = oneshot::channel();
    tauri::async_runtime::spawn(async move {
        let connect =
            tokio::time::timeout(TCP_CONNECT_TIMEOUT, tokio::net::TcpStream::connect(target));
        tokio::select! {
            // Flux abandonné (RST, expiration, changement de mode) : fermer le socket en attente.
            () = tx.closed() => {}
            res = connect => {
                let stream = res
                    .map_err(io::Error::from)
                    .and_then(|connected| connected)
                    .and_then(tokio::net::TcpStream::into_std);
                let _ = tx.send(stream);
            }
        }
    });
    rx
}

/// `Ipv4Addr::is_global` n'est pas stable : exclut les plages locales, réservées et de diffusion.
fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let shared_cgnat = a == 100 && (64..=127).contains(&b);
    let ietf_protocol = a == 192 && b == 0 && c == 0;
    let benchmarking = a == 198 && (b == 18 || b == 19);
    !(a == 0
        || a >= 240
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_documentation()
        || shared_cgnat
        || ietf_protocol
        || benchmarking)
}

fn ipv4_checksum(data: &[u8]) -> u16 {
    let mut sum = 0u32;
    for &pair in data.as_chunks::<2>().0 {
        sum += u32::from(u16::from_be_bytes(pair));
    }
    if data.len() & 1 != 0 {
        sum += u32::from(data[data.len() - 1]) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

fn transport_checksum(src: [u8; 4], dst: [u8; 4], proto: u8, seg: &[u8]) -> u16 {
    let mut sum = 0u32;
    sum += u32::from(u16::from_be_bytes([src[0], src[1]]));
    sum += u32::from(u16::from_be_bytes([src[2], src[3]]));
    sum += u32::from(u16::from_be_bytes([dst[0], dst[1]]));
    sum += u32::from(u16::from_be_bytes([dst[2], dst[3]]));
    sum += u32::from(proto);
    sum += seg.len() as u32;
    for &pair in seg.as_chunks::<2>().0 {
        sum += u32::from(u16::from_be_bytes(pair));
    }
    if seg.len() & 1 != 0 {
        sum += u32::from(seg[seg.len() - 1]) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outbound_wfc_nat_gateway_roundtrips_udp_datagram_without_listening_ports() {
        let echo_server = UdpSocket::bind("127.0.0.1:0").expect("bind local udp echo");
        let port = echo_server.local_addr().unwrap().port();
        echo_server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let server_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            let (n, peer) = echo_server.recv_from(&mut buf).expect("recv udp");
            let mut reply = b"WFC:".to_vec();
            reply.extend_from_slice(&buf[..n]);
            echo_server.send_to(&reply, peer).expect("send echo");
        });

        let gw = NdsWfcGateway::new();
        gw.set_wfc_server(Some([127, 0, 0, 1]));
        let mut inner = GatewayInner::default();
        let out_pkt = inner.wrap_udp_ipv4(
            FlowKey {
                ds_ip: [127, 0, 0, 1],
                ds_port: port,
                remote_ip: [10, 64, 0, 11],
                remote_port: 55123,
            },
            b"PING",
        );
        gw.submit_outbound_ipv4(&out_pkt);

        let resp_ip = poll_one(&gw);
        server_thread.join().unwrap();

        assert!(gw.poll_inbound_ipv4().is_empty());
        assert_eq!(&resp_ip[12..16], &[127, 0, 0, 1]);
        assert_eq!(&resp_ip[16..20], &[10, 64, 0, 11]);
        assert_eq!(&resp_ip[28..], b"WFC:PING");
    }

    const DS_IP: [u8; 4] = [10, 64, 0, 11];
    const DS_PORT: u16 = 55123;

    /// Paquet TCP émis par la console vers `server:port`.
    fn ds_tcp(server: [u8; 4], port: u16, seq: u32, ack: u32, flags: u8, data: &[u8]) -> Vec<u8> {
        let key = FlowKey {
            ds_ip: server,
            ds_port: port,
            remote_ip: DS_IP,
            remote_port: DS_PORT,
        };
        GatewayInner::default().wrap_tcp_ipv4(key, seq, ack, flags, data)
    }

    /// Rend un seul paquet et laisse les suivants en file : un ACK et une réponse arrivent souvent ensemble.
    fn poll_one(gw: &NdsWfcGateway) -> Vec<u8> {
        for _ in 0..600 {
            {
                let mut inner = gw.inner.lock().unwrap();
                inner.poll_sockets(Instant::now());
                if let Some(pkt) = inner.inbound_ip.pop_front() {
                    return pkt;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("aucun paquet entrant");
    }

    fn tcp_seq(pkt: &[u8]) -> u32 {
        u32::from_be_bytes([pkt[24], pkt[25], pkt[26], pkt[27]])
    }

    #[test]
    fn rom_cannot_reach_local_services() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let tcp_port = listener.local_addr().unwrap().port();
        let udp_server = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp_server.set_nonblocking(true).unwrap();
        let udp_port = udp_server.local_addr().unwrap().port();

        let gw = NdsWfcGateway::new();
        gw.set_wfc_server(Some([192, 168, 1, 50]));
        gw.submit_outbound_ipv4(&ds_tcp([127, 0, 0, 1], tcp_port, 100, 0, 0x02, &[]));
        let udp = GatewayInner::default().wrap_udp_ipv4(
            FlowKey {
                ds_ip: [127, 0, 0, 1],
                ds_port: udp_port,
                remote_ip: DS_IP,
                remote_port: DS_PORT,
            },
            b"PING",
        );
        gw.submit_outbound_ipv4(&udp);

        let refused = gw.poll_inbound_ipv4();
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0][33], 0x14);
        let inner = gw.inner.lock().unwrap();
        assert!(inner.tcp_flows.is_empty() && inner.udp_flows.is_empty());
        drop(inner);
        std::thread::sleep(Duration::from_millis(50));
        assert!(listener.accept().is_err());
        assert!(udp_server.recv(&mut [0u8; 16]).is_err());
    }

    #[test]
    fn only_public_ipv4_ranges_are_reachable_by_default() {
        for ip in [
            "0.0.0.0",
            "10.13.13.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.0.0.1",
            "192.168.1.1",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
        ] {
            assert!(!is_public_ipv4(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "100.128.0.1", "167.235.229.36", "172.32.0.1"] {
            assert!(is_public_ipv4(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn tcp_connects_off_the_frame_path_and_survives_syn_retransmits() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4];
            sock.read_exact(&mut buf).unwrap();
            sock.write_all(b"PONG").unwrap();
            buf
        });

        let ip = [127, 0, 0, 1];
        let gw = NdsWfcGateway::new();
        gw.set_wfc_server(Some(ip));
        let syn = ds_tcp(ip, port, 100, 0, 0x02, &[]);
        gw.submit_outbound_ipv4(&syn);
        gw.submit_outbound_ipv4(&syn);
        {
            // La trame rend la main avant la fin de la connexion, et le SYN répété n'en ouvre pas d'autre.
            let inner = gw.inner.lock().unwrap();
            assert_eq!(inner.tcp_flows.len(), 1);
            assert!(inner
                .tcp_flows
                .values()
                .all(|f| matches!(f.link, TcpLink::Connecting(_))));
            assert!(inner.inbound_ip.is_empty());
        }

        let syn_ack = poll_one(&gw);
        assert_eq!(syn_ack[33], 0x12);
        gw.submit_outbound_ipv4(&syn);
        let repeated = poll_one(&gw);
        assert_eq!(repeated[33], 0x12);
        assert_eq!(tcp_seq(&repeated), tcp_seq(&syn_ack));

        let ack = tcp_seq(&syn_ack).wrapping_add(1);
        gw.submit_outbound_ipv4(&ds_tcp(ip, port, 101, ack, 0x18, b"PING"));
        assert_eq!(poll_one(&gw)[33], 0x10);
        let reply = poll_one(&gw);
        assert_eq!(&reply[40..], b"PONG");
        assert_eq!(tcp_seq(&reply), ack);
        assert_eq!(&server.join().unwrap(), b"PING");
    }

    #[test]
    fn refused_connection_resets_the_console() {
        // Port réservé mais jamais écouté : libéré, un autre processus pourrait le reprendre.
        let reserved = tokio::net::TcpSocket::new_v4().unwrap();
        reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = reserved.local_addr().unwrap().port();
        let ip = [127, 0, 0, 1];
        let gw = NdsWfcGateway::new();
        gw.set_wfc_server(Some(ip));
        gw.submit_outbound_ipv4(&ds_tcp(ip, port, 100, 0, 0x02, &[]));
        assert_eq!(poll_one(&gw)[33], 0x14);
        assert!(gw.inner.lock().unwrap().tcp_flows.is_empty());
    }

    #[test]
    fn syn_rst_loops_are_rate_limited() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let ip = [127, 0, 0, 1];
        let gw = NdsWfcGateway::new();
        gw.set_wfc_server(Some(ip));
        for seq in 0..MAX_TCP_CONNECTS_PER_WINDOW as u32 {
            gw.submit_outbound_ipv4(&ds_tcp(ip, port, seq, 0, 0x02, &[]));
            assert_eq!(gw.inner.lock().unwrap().tcp_flows.len(), 1);
            gw.submit_outbound_ipv4(&ds_tcp(ip, port, seq, 0, 0x04, &[]));
        }
        gw.submit_outbound_ipv4(&ds_tcp(ip, port, 9999, 0, 0x02, &[]));
        assert!(gw.inner.lock().unwrap().tcp_flows.is_empty());
    }
}
