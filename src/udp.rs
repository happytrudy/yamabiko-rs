//! RFC 1928 UDP relay. The TCP connection owns the association and every flow.
use crate::proxy::{domain, reply};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::task::JoinHandle;
use tokio::time::{self, Instant};
use tsubasa_core::{StreamError, TsubasaEngine, TsubasaStream};

const MAX_PACKET: usize = 65507;
const MAX_TARGETS: usize = 64;
const IDLE: Duration = Duration::from_secs(120);
static ASSOCIATIONS: Semaphore = Semaphore::const_new(128);
static FLOWS: Semaphore = Semaphore::const_new(1024);

pub async fn associate(
    mut control: TcpStream,
    host: &str,
    port: u16,
    engine: Arc<TsubasaEngine>,
) -> io::Result<()> {
    let peer = control.peer_addr()?.ip();
    if !valid_source(host, peer) {
        return reply(&mut control, 2, None).await;
    }
    if !engine.streams_available() {
        return reply(&mut control, 7, None).await;
    }
    let Ok(_permit) = ASSOCIATIONS.try_acquire() else {
        return reply(&mut control, 1, None).await;
    };
    let Ok(socket) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await else {
        return reply(&mut control, 1, None).await;
    };
    let SocketAddr::V4(bound) = socket.local_addr()? else {
        unreachable!()
    };
    reply(&mut control, 0, Some(bound)).await?;
    let mut end = [0];
    tokio::select! {
        biased;
        result = control.read(&mut end) => result.map(|_| ()),
        result = relay(Arc::new(socket), SocketAddr::new(peer,port), &engine) => result,
    }
}

fn valid_source(host: &str, peer: IpAddr) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_unspecified() || ip.to_canonical() == peer)
}

// The original header is both the flow key and the reply header. Parse without
// allocating on the common path. Unsupported SOCKS fragmentation is dropped.
fn split_packet(packet: &[u8]) -> Option<(&[u8], &[u8])> {
    let [0, 0, 0, atyp, rest @ ..] = packet else {
        return None;
    };
    let size = match atyp {
        1 => 4,
        4 => 16,
        3 => {
            let len = *rest.first()? as usize;
            domain(rest.get(1..1 + len)?)?;
            len + 1
        }
        _ => return None,
    };
    let (header, payload) = packet.split_at_checked(6 + size)?;
    if header.ends_with(&[0, 0]) {
        return None;
    }
    Some((header, payload))
}

async fn relay(
    socket: Arc<UdpSocket>,
    mut source: SocketAddr,
    engine: &TsubasaEngine,
) -> io::Result<()> {
    let mut flows: HashMap<Vec<u8>, Flow> = HashMap::new();
    let mut buf = vec![0; MAX_PACKET];
    let mut reap = time::interval(Duration::from_secs(5));
    reap.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        let (n, from) = tokio::select! {
            received = socket.recv_from(&mut buf) => received?,
            _ = reap.tick(), if !flows.is_empty() => {
                flows.retain(|_, flow| flow.live());
                continue;
            }
        };
        if from.ip() != source.ip() || (source.port() != 0 && source != from) {
            continue;
        }
        let Some((header, payload)) = split_packet(&buf[..n]) else {
            continue;
        };
        // A zero port in ASSOCIATE means the first valid packet establishes it.
        source = from;
        if let Some(flow) = flows.get(header).filter(|flow| flow.live()) {
            if !flow.send(payload).await {
                flows.remove(header);
            }
        } else {
            flows.remove(header);
            if flows.len() >= MAX_TARGETS {
                continue;
            }
            let Some(flow) = Flow::open(engine, header, socket.clone(), source).await else {
                continue;
            };
            if flow.send(payload).await {
                flows.insert(header.to_vec(), flow);
            }
        }
    }
}

enum Endpoint {
    Local(UdpSocket),
    Tunnel(TsubasaStream),
}

impl Endpoint {
    async fn open(engine: &TsubasaEngine, header: &[u8]) -> Option<Self> {
        let end = header.len() - 2;
        let port = u16::from_be_bytes(header[end..].try_into().ok()?);
        let host = match header[3] {
            1 => Ipv4Addr::from(<[u8; 4]>::try_from(&header[4..end]).ok()?).to_string(),
            4 => Ipv6Addr::from(<[u8; 16]>::try_from(&header[4..end]).ok()?).to_string(),
            3 => domain(&header[5..end])?.to_owned(),
            _ => return None,
        };
        let ip = if host.eq_ignore_ascii_case("localhost") {
            Some(IpAddr::V4(Ipv4Addr::LOCALHOST))
        } else {
            host.parse::<IpAddr>().ok().map(|ip| ip.to_canonical())
        };
        let target = if let Some(ip) = ip {
            let addr = SocketAddr::new(ip, port);
            if ip.is_loopback() {
                let socket = UdpSocket::bind(SocketAddr::new(
                    if ip.is_ipv4() {
                        Ipv4Addr::LOCALHOST.into()
                    } else {
                        Ipv6Addr::LOCALHOST.into()
                    },
                    0,
                ))
                .await
                .ok()?;
                socket.connect(addr).await.ok()?;
                return Some(Self::Local(socket));
            }
            addr.to_string()
        } else {
            format!("{host}:{port}")
        };
        // The Go relay resolves hostnames and owns a connected socket per stream.
        // Never fall back to a direct connection when the tunnel fails.
        engine
            .open_stream(&format!("udp:{target}"))
            .ok()
            .map(Self::Tunnel)
    }

    async fn receive(&self, packet: &mut Vec<u8>, header_len: usize) -> Option<usize> {
        match self {
            Self::Local(socket) => {
                packet.resize(MAX_PACKET + header_len, 0);
                let n = socket.recv(&mut packet[header_len..]).await.ok()?;
                Some(header_len + n)
            }
            Self::Tunnel(stream) => {
                let bytes = stream.read_datagram(None).await.ok()?;
                if bytes.is_empty() {
                    return None;
                }
                packet.truncate(header_len);
                packet.extend_from_slice(&bytes);
                Some(packet.len())
            }
        }
    }
}

struct Flow {
    endpoint: Arc<Endpoint>,
    active: Arc<Mutex<Instant>>,
    reader: JoinHandle<()>,
    _permit: SemaphorePermit<'static>,
}

impl Flow {
    async fn open(
        engine: &TsubasaEngine,
        header: &[u8],
        socket: Arc<UdpSocket>,
        source: SocketAddr,
    ) -> Option<Self> {
        let permit = FLOWS.try_acquire().ok()?;
        let endpoint = Arc::new(Endpoint::open(engine, header).await?);
        let active = Arc::new(Mutex::new(Instant::now()));
        let remote = endpoint.clone();
        let received = active.clone();
        let mut packet = header.to_vec();
        let reader = tokio::spawn(async move {
            let header_len = packet.len();
            while let Some(n) = remote.receive(&mut packet, header_len).await {
                if n > MAX_PACKET {
                    continue;
                }
                if socket.send_to(&packet[..n], source).await.is_err() {
                    break;
                }
                *received.lock() = Instant::now();
            }
        });
        Some(Self {
            endpoint,
            active,
            reader,
            _permit: permit,
        })
    }

    fn live(&self) -> bool {
        !self.reader.is_finished() && self.active.lock().elapsed() < IDLE
    }

    async fn send(&self, payload: &[u8]) -> bool {
        match self.endpoint.as_ref() {
            Endpoint::Local(socket) => {
                if socket.send(payload).await.is_err() {
                    return false;
                }
            }
            Endpoint::Tunnel(stream) => match stream.send_datagram(payload) {
                Ok(()) => (),
                Err(StreamError::DatagramTooLarge) => return true,
                Err(_) => return false,
            },
        }
        *self.active.lock() = Instant::now();
        true
    }
}

impl Drop for Flow {
    fn drop(&mut self) {
        self.reader.abort();
        if let Endpoint::Tunnel(stream) = self.endpoint.as_ref() {
            stream.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_boundaries_and_address_types() {
        for header in [
            &b"\0\0\0\x01\xc0\0\x02\x01\0\x35"[..],
            &b"\0\0\0\x03\x0bexample.org\x01\xbb"[..],
            &b"\0\0\0\x04\x20\x01\x0d\xb8\0\0\0\0\0\0\0\0\0\0\0\x01\0\x35"[..],
        ] {
            for n in 0..header.len() {
                assert!(split_packet(&header[..n]).is_none());
            }
            let packet = [header, b"hello"].concat();
            let (key, payload) = split_packet(&packet).unwrap();
            assert_eq!(key, header);
            assert_eq!(payload, b"hello");
        }
    }

    #[test]
    fn rejects_invalid_datagrams_and_sources() {
        let mut header = *b"\0\0\0\x01\x7f\0\0\x01\0\x35";
        for idx in [0, 1, 2, 3, 9] {
            let old = header[idx];
            header[idx] = if idx == 9 { 0 } else { 0x80 };
            assert!(split_packet(&header).is_none());
            header[idx] = old;
        }
        assert!(split_packet(b"\0\0\0\x03\0\0\x35").is_none());
        assert!(split_packet(b"\0\0\0\x03\x03a:b\0\x35").is_none());
        let peer = IpAddr::V4(Ipv4Addr::LOCALHOST);
        for addr in ["127.0.0.1", "0.0.0.0", "::", "::ffff:127.0.0.1"] {
            assert!(valid_source(addr, peer));
        }
        assert!(!valid_source("127.0.0.2", peer));
        assert!(!valid_source("example.org", peer));
    }

    #[tokio::test]
    async fn idle_flow_expires_and_reader_is_cancelled() {
        let engine = TsubasaEngine::new(tokio::runtime::Handle::current());
        let relay = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
        let client = relay.local_addr().unwrap();
        let flow = Flow::open(
            &engine,
            b"\0\0\0\x01\x7f\0\0\x01\0\x35",
            relay.clone(),
            client,
        )
        .await
        .unwrap();
        assert!(flow.live());
        *flow.active.lock() = Instant::now() - IDLE;
        assert!(!flow.live());
        let reader = flow.reader.abort_handle();
        drop(flow);
        time::timeout(Duration::from_secs(1), async {
            while !reader.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(Arc::strong_count(&relay), 1);
    }
}
