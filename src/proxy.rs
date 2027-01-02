use crate::netstack::UserspaceNetStack;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tsubasa_core::TsubasaEngine;

// Upstream's SOCKS dispatcher rejects every command other than CONNECT.
// Keep its private routing, HTTP parser and TCP relays accessible to our dispatcher.
#[allow(dead_code, clippy::all)]
mod upstream {
    include!("../yamabiko-slugger/windows/crates/yamabiko-daemon/src/proxy.rs");

    impl LocalProxyServer {
        pub(super) fn configure(
            &self,
            stack: Arc<UserspaceNetStack>,
            engine: Arc<TsubasaEngine>,
            dns: &[String],
        ) {
            let mut state = self.state.lock();
            state.engine = Some(engine);
            state.netstack = Some(stack);
            state.rule_mode = false;
            let servers: Vec<_> = dns.iter().filter_map(|ip| ip.parse().ok()).collect();
            if !servers.is_empty() {
                state.remote_dns = servers;
            }
        }

        pub(super) async fn dispatch(
            self: &Arc<Self>,
            mut client: TcpStream,
        ) -> std::io::Result<()> {
            let first = tokio::time::timeout(Duration::from_secs(10), client.read_u8()).await??;
            if first != 5 {
                self.handle_http(client, first).await;
                return Ok(());
            }
            let Some((command, host, port)) =
                tokio::time::timeout(Duration::from_secs(10), super::request(&mut client))
                    .await??
            else {
                return Ok(());
            };
            if command == 3 {
                let engine = self.state.lock().engine.clone().expect("configured engine");
                return crate::udp::associate(client, &host, port, engine).await;
            }
            let direct = match self.resolve_outbound(&host, port).await {
                Err(_) => return super::reply(&mut client, 4, None).await,
                Ok(OutboundTarget::Blocked) => return super::reply(&mut client, 2, None).await,
                Ok(OutboundTarget::Stream(stream)) => {
                    if let Err(e) = super::reply(&mut client, 0, None).await {
                        stream.close();
                        return Err(e);
                    }
                    relay_stream(client, stream, None, None).await;
                    return Ok(());
                }
                Ok(OutboundTarget::TunnelV4(ip)) => {
                    let stack = self
                        .state
                        .lock()
                        .netstack
                        .clone()
                        .expect("configured network stack");
                    let Ok(stream) = stack.connect_tcp(ip, port).await else {
                        return super::reply(&mut client, 5, None).await;
                    };
                    super::reply(&mut client, 0, None).await?;
                    relay_tunnel(client, stream, None).await;
                    return Ok(());
                }
                Ok(OutboundTarget::DirectV4(ip)) => std::net::IpAddr::V4(ip),
                Ok(OutboundTarget::DirectV6(ip)) => std::net::IpAddr::V6(ip),
            };
            let Ok(Ok(remote)) =
                tokio::time::timeout(Duration::from_secs(10), TcpStream::connect((direct, port)))
                    .await
            else {
                return super::reply(&mut client, 5, None).await;
            };
            let _ = remote.set_nodelay(true);
            super::reply(&mut client, 0, None).await?;
            relay_direct(client, remote).await;
            Ok(())
        }
    }
}

pub async fn listen(
    port: u16,
    stack: Arc<UserspaceNetStack>,
    engine: Arc<TsubasaEngine>,
    dns: &[String],
) -> io::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    let proxy = upstream::LocalProxyServer::new();
    proxy.configure(stack, engine, dns);
    eprintln!("SOCKS5 / HTTP proxy listening on 127.0.0.1:{port}");
    // Dropping the listener future on shutdown cancels all associated sessions.
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (client, _) = accepted?;
                let _ = client.set_nodelay(true);
                let proxy = Arc::clone(&proxy);
                clients.spawn(async move { let _ = proxy.dispatch(client).await; });
            }
            _ = clients.join_next(), if !clients.is_empty() => {}
        }
    }
}

pub(crate) async fn reply(
    client: &mut TcpStream,
    code: u8,
    bound: Option<SocketAddrV4>,
) -> io::Result<()> {
    let mut buf = [5, code, 0, 1, 0, 0, 0, 0, 0, 0];
    if let Some(addr) = bound {
        buf[4..8].copy_from_slice(&addr.ip().octets());
        buf[8..].copy_from_slice(&addr.port().to_be_bytes());
    }
    client.write_all(&buf).await
}

async fn request(client: &mut TcpStream) -> io::Result<Option<(u8, String, u16)>> {
    let count = client.read_u8().await? as usize;
    let mut buf = [0; 255];
    client.read_exact(&mut buf[..count]).await?;
    if !buf[..count].contains(&0) {
        client.write_all(&[5, 0xff]).await?;
        return Ok(None);
    }
    client.write_all(&[5, 0]).await?;
    let mut header = [0; 4];
    client.read_exact(&mut header).await?;
    let [5, command @ (1 | 3), 0, atyp] = header else {
        reply(client, 7, None).await?;
        return Ok(None);
    };
    let host = match atyp {
        1 => Ipv4Addr::from(client.read_u32().await?).to_string(),
        4 => Ipv6Addr::from(client.read_u128().await?).to_string(),
        3 => {
            let n = client.read_u8().await? as usize;
            client.read_exact(&mut buf[..n]).await?;
            let Some(name) = domain(&buf[..n]) else {
                reply(client, 8, None).await?;
                return Ok(None);
            };
            name.to_owned()
        }
        _ => {
            reply(client, 8, None).await?;
            return Ok(None);
        }
    };
    Ok(Some((command, host, client.read_u16().await?)))
}

pub(crate) fn domain(raw: &[u8]) -> Option<&str> {
    let name = std::str::from_utf8(raw).ok()?;
    (!name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b)))
    .then_some(name)
}
