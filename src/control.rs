use crate::config::VERSION;
use serde_json::json;
use std::io;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tsubasa_core::{TelemetrySnapshot, TsubasaEngine};

#[derive(Debug, PartialEq)]
pub enum Endpoint {
    Tcp(SocketAddr),
    Unix(PathBuf),
}

impl Endpoint {
    pub fn parse(raw: &str, base: &Path) -> Result<Option<Self>, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Ok(None);
        }
        if let Some(path) = raw.strip_prefix("unix:") {
            if path.is_empty() || path.contains('\0') {
                return Err("control 缺少有效的套接字路径".into());
            }
            return Ok(Some(Self::Unix(base.join(path))));
        }
        match raw.parse::<SocketAddr>() {
            Ok(addr) if addr.ip().is_loopback() && addr.port() != 0 => Ok(Some(Self::Tcp(addr))),
            _ => Err("control 需要 unix:路径 或本机回环地址和非零端口".into()),
        }
    }
}

#[cfg(unix)]
struct SocketFile {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
fn same_socket(path: &Path, dev: u64, ino: u64) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| m.file_type().is_socket() && m.dev() == dev && m.ino() == ino)
}

#[cfg(unix)]
impl Drop for SocketFile {
    fn drop(&mut self) {
        if same_socket(&self.path, self.dev, self.ino) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(unix)]
async fn recover_socket(path: &Path) -> io::Result<tokio::net::UnixListener> {
    use tokio::net::{UnixListener, UnixStream};
    // Serialize competing recoveries without leaving a lock file. Fail closed if
    // the filesystem does not support locking or another recovery is running.
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let lock = std::fs::File::open(dir)?;
    lock.try_lock()?;
    let original = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return UnixListener::bind(path),
        Err(e) => return Err(e),
    };
    // SAFETY: geteuid has no arguments or preconditions.
    if !original.file_type().is_socket() || original.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "保留已有文件、符号链接或其他用户的套接字",
        ));
    }
    // A newly bound socket may not yet be listening. Only two explicit refusals
    // qualify for removal. A timeout or any other error is inconclusive.
    for attempt in 0..2 {
        if attempt != 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        match tokio::time::timeout(Duration::from_millis(500), UnixStream::connect(path)).await {
            Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused => (),
            Ok(Err(e)) => return Err(e),
            Ok(Ok(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "控制套接字正在使用",
                ))
            }
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "控制套接字探测超时",
                ))
            }
        }
    }
    if !same_socket(path, original.dev(), original.ino()) {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "探测期间控制套接字已改变",
        ));
    }
    std::fs::remove_file(path)?;
    let listener = UnixListener::bind(path)?;
    eprintln!("control 已清理失效套接字 {}", path.display());
    Ok(listener)
}

#[cfg(unix)]
async fn bind_unix(path: PathBuf) -> io::Result<(tokio::net::UnixListener, SocketFile)> {
    let listener = match tokio::net::UnixListener::bind(&path) {
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => recover_socket(&path).await?,
        result => result?,
    };
    let meta = std::fs::symlink_metadata(&path)?;
    let file = SocketFile {
        path,
        dev: meta.dev(),
        ino: meta.ino(),
    };
    std::fs::set_permissions(&file.path, std::fs::Permissions::from_mode(0o600))?;
    Ok((listener, file))
}

pub async fn serve(endpoint: Option<Endpoint>, engine: Arc<TsubasaEngine>, exits: Vec<String>) {
    let Some(endpoint) = endpoint else { return };
    if let Err(e) = listen(endpoint, engine, exits.into()).await {
        eprintln!("[WARN] control 不可用，代理继续运行，{e}");
    }
}

async fn listen(
    endpoint: Endpoint,
    engine: Arc<TsubasaEngine>,
    exits: Arc<[String]>,
) -> io::Result<()> {
    let mut clients = JoinSet::new();
    match endpoint {
        Endpoint::Tcp(addr) => {
            let listener = TcpListener::bind(addr).await?;
            eprintln!("control http://{addr}/status");
            loop {
                let (socket, peer) = listener.accept().await?;
                if peer.ip().is_loopback() {
                    dispatch(&mut clients, socket, &engine, &exits);
                }
            }
        }
        #[cfg(unix)]
        Endpoint::Unix(path) => {
            let (listener, file) = bind_unix(path).await?;
            eprintln!("control unix:{}", file.path.display());
            loop {
                let (socket, _) = listener.accept().await?;
                dispatch(&mut clients, socket, &engine, &exits);
            }
        }
        #[cfg(not(unix))]
        Endpoint::Unix(_) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "本平台请使用 127.0.0.1:端口",
        )),
    }
}

fn dispatch<S>(
    clients: &mut JoinSet<()>,
    socket: S,
    engine: &Arc<TsubasaEngine>,
    exits: &Arc<[String]>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    while clients.try_join_next().is_some() {}
    if clients.len() >= 16 {
        return;
    }
    let engine = engine.clone();
    let exits = exits.clone();
    clients.spawn(async move {
        let _ =
            tokio::time::timeout(Duration::from_secs(5), respond(socket, &engine, &exits)).await;
    });
}

async fn respond(
    mut socket: impl AsyncRead + AsyncWrite + Unpin,
    engine: &TsubasaEngine,
    exits: &[String],
) -> io::Result<()> {
    let mut buf = vec![0; 8192];
    let mut used = 0;
    let (status, mime, body) = loop {
        let n = socket.read(&mut buf[used..]).await?;
        if n == 0 {
            return Ok(());
        }
        used += n;
        let mut headers = [httparse::EMPTY_HEADER; 48];
        let mut req = httparse::Request::new(&mut headers);
        match req.parse(&buf[..used]) {
            Ok(httparse::Status::Partial) if used < buf.len() => continue,
            Ok(httparse::Status::Complete(_)) => (),
            _ => break ("400 Bad Request", "text/plain", String::new()),
        }
        if req.headers.iter().any(|h| {
            let name = h.name.to_ascii_lowercase();
            name == "origin"
                || name == "referer"
                || name.starts_with("sec-fetch-")
                || (name == "host" && !local_host(h.value))
        }) {
            break ("403 Forbidden", "text/plain", String::new());
        }
        if req.method != Some("GET") {
            break ("405 Method Not Allowed", "text/plain", String::new());
        }
        let target = req.path.unwrap_or_default();
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let (mime, body) = match path {
            "/healthz" => ("text/plain", "ok\n".to_owned()),
            "/v1/about" => ("application/json", json!({"version": VERSION}).to_string()),
            "/metrics" => (
                "text/plain; version=0.0.4",
                metrics(&engine.telemetry_snapshot()),
            ),
            "/" | "/status" => {
                let t = engine.telemetry_snapshot();
                let mut status = json!({"active":t.active, "exits":exits});
                if !query.split('&').any(|v| v == "brief=1") {
                    let paths: Vec<_> = t
                        .paths
                        .iter()
                        .map(|p| {
                            json!({
                                "id":p.id, "dead":p.dead, "active":p.active, "rtt_ms":p.rtt_ms,
                                "sent":p.sent, "received":p.received, "loss":p.loss
                            })
                        })
                        .collect();
                    status["version"] = json!(VERSION);
                    status["transport"] = json!(t.transport);
                    status["uptime_s"] = json!(t.uptime_s);
                    status["stats"] = json!(t.stats);
                    status["stats"]["secured"] = json!(t.pq_secured);
                    status["paths"] = json!(paths);
                    if let Some(s) = engine.stream_stats() {
                        status["stream"] = json!({"streams":s.streams, "srtt_ms":s.srtt_ms, "lost":s.lost,
                            "ptos":s.ptos, "cwnd":s.cwnd, "inflight":s.inflight, "rebuilt":s.rebuilt});
                    }
                }
                ("application/json", status.to_string())
            }
            _ => break ("404 Not Found", "text/plain", String::new()),
        };
        break ("200 OK", mime, body);
    };
    let head = format!("HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\r\n", body.len());
    socket.write_all(head.as_bytes()).await?;
    socket.write_all(body.as_bytes()).await?;
    socket.shutdown().await
}

fn local_host(value: &[u8]) -> bool {
    let Ok(host) = std::str::from_utf8(value) else {
        return false;
    };
    let host = host
        .rsplit_once(':')
        .filter(|(_, port)| port.parse::<u16>().is_ok())
        .map_or(host, |(host, _)| host);
    host.eq_ignore_ascii_case("localhost")
        || host == "[::1]"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn metrics(t: &TelemetrySnapshot) -> String {
    let s = &t.stats;
    format!(
        concat!(
            "tsubasa_rtt_ms {}\n",
            "tsubasa_min_rtt_ms {}\n",
            "tsubasa_btlbw_mbps {}\n",
            "tsubasa_loss_ratio {}\n",
            "tsubasa_max_wire {}\n",
            "tsubasa_delivered_total {}\n",
            "tsubasa_recovered_total {}\n",
            "tsubasa_app_bytes_total{{direction=\"up\"}} {}\n",
            "tsubasa_app_bytes_total{{direction=\"down\"}} {}\n"
        ),
        s.rtt_ms,
        s.min_rtt_ms,
        s.btlbw_mbps,
        s.loss_pct / 100.,
        s.max_wire,
        s.delivered,
        s.recovered,
        s.bytes_up,
        s.bytes_down
    )
}

// Upstream proxy tests serialize changes to the process-wide routing rules.
#[cfg(test)]
pub static SHARED_RULES_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, DirBuilderExt};
    use std::os::unix::net::{UnixDatagram, UnixListener};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("yamabiko-{:x}", rand::random::<u64>()));
            fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn reclaim_stale_socket_and_leave_active_listener_alone() {
        let dir = TempDir::new();
        let path = dir.0.join("control.sock");
        drop(UnixListener::bind(&path).unwrap());
        let (listener, guard) = bind_unix(path.clone()).await.unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert!(bind_unix(path.clone()).await.is_err());
        assert!(same_socket(&path, guard.dev, guard.ino));
        tokio::net::UnixStream::connect(&path).await.unwrap();
        drop((listener, guard));
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn preserve_regular_file_symlink_and_datagram_socket() {
        let dir = TempDir::new();
        let path = dir.0.join("control.sock");
        fs::write(&path, "keep").unwrap();
        assert!(bind_unix(path.clone()).await.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"keep");
        let socket = dir.0.join("other.sock");
        drop(UnixListener::bind(&socket).unwrap());
        let link = dir.0.join("link");
        symlink(&socket, &link).unwrap();
        assert!(bind_unix(link.clone()).await.is_err());
        assert_eq!(fs::read_link(link).unwrap(), socket);
        let datagram = dir.0.join("dgram");
        let _live = UnixDatagram::bind(&datagram).unwrap();
        assert!(bind_unix(datagram.clone()).await.is_err());
        assert!(datagram.exists());
    }

    #[tokio::test]
    async fn preserve_replacement_during_probe_and_shutdown() {
        let dir = TempDir::new();
        let path = dir.0.join("control.sock");
        drop(UnixListener::bind(&path).unwrap());
        let (result, ()) = tokio::join!(biased; bind_unix(path.clone()), async {
            fs::rename(&path, dir.0.join("old")).unwrap();
            drop(UnixListener::bind(&path).unwrap());
        });
        assert!(result.is_err());
        let (listener, guard) = bind_unix(path.clone()).await.unwrap();
        fs::remove_file(&path).unwrap();
        let _replacement = UnixListener::bind(&path).unwrap();
        drop((listener, guard));
        assert!(path.exists());
    }
}
