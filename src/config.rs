use crate::control::Endpoint;
use clap::Parser;
use serde::Deserialize;
use std::ffi::OsString;
use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tsubasa_core::{NodeConfig, ServerEndpoint};

pub const VERSION: &str = match option_env!("YAMABIKO_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// Local SOCKS5 and HTTP proxy. Accepts Go-style -config, -check and -version too.
#[derive(Parser)]
#[command(disable_version_flag = true)]
pub struct Args {
    /// Show the client and wire protocol versions
    #[arg(short = 'V', long)]
    pub version: bool,
    /// Yamabiko TOML or one tsubasa:// link. Use - for standard input.
    #[arg(short, long, value_name = "FILE", conflicts_with = "server")]
    config: Option<PathBuf>,
    /// Server address. Use TSUBASA_PASSWORD to supply the password.
    #[arg(long, value_name = "HOST:PORT")]
    server: Option<String>,
    /// Mixed SOCKS5/HTTP listener (default 127.0.0.1:1080)
    #[arg(long, visible_alias = "listen", value_name = "127.0.0.1:PORT")]
    socks_listen: Option<SocketAddrV4>,
    /// Local status endpoint (unix:PATH or 127.0.0.1:PORT), empty disables it
    #[arg(long)]
    control: Option<String>,
    /// Session rotation interval (e.g. 10m, 0 disables it)
    #[arg(long)]
    hop: Option<String>,
    /// Number of UDP paths (1..8)
    #[arg(long)]
    paths: Option<usize>,
    /// Enable FEC, or disable it with -fec=false
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true)]
    fec: Option<bool>,
    #[arg(long, value_parser = ["udp", "tcp", "auto"])]
    transport: Option<String>,
    /// Check settings without opening any network connections
    #[arg(long)]
    pub check: bool,
    /// Show settings, tunnel throughput, loss, RTT and Linux CPU/UDP counters
    #[arg(short, long)]
    verbose: bool,
}

// Go's flag package accepts both -name=value and -name value. Never rewrite
// values (including file names), non-Unicode paths or the stdin marker.
fn normalize(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut value = false;
    args.into_iter()
        .enumerate()
        .map(|(i, arg)| {
            if i == 0 || std::mem::take(&mut value) {
                return arg;
            }
            let Some(s) = arg.to_str() else {
                return arg;
            };
            let name = s.trim_start_matches('-');
            value = matches!(
                name,
                "config"
                    | "c"
                    | "server"
                    | "listen"
                    | "socks-listen"
                    | "paths"
                    | "transport"
                    | "control"
                    | "hop"
            );
            if s.starts_with('-') && !s.starts_with("--") && name.len() > 1 {
                format!("-{s}").into()
            } else {
                arg
            }
        })
        .collect()
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
struct FileConfig {
    mode: Option<String>,
    control: Option<String>,
    hop: Option<String>,
    nodes: Vec<String>,
    exits: Vec<String>,
    active: Option<String>,
    server: Option<String>,
    password: Option<String>,
    socks_listen: Option<SocketAddrV4>,
    transport: Option<String>,
    paths: Option<usize>,
    look: Option<String>,
    look_name: Option<String>,
    keepalive: Option<String>,
    reorder: Option<bool>,
    renew_flows: Option<bool>,
    verbose: bool,
    fec: Fec,
    obfs: Obfs,
    apps: Apps,
    server_ports: Vec<u16>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Fec {
    enabled: bool,
    gen: Option<usize>,
    min: Option<usize>,
    target: Option<f64>,
    harq: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Apps {
    #[serde(rename = "smart-dns")]
    smart_dns: Option<Ipv4Addr>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Obfs {
    enabled: bool,
    prefix: String,
}

pub struct Settings {
    pub node: NodeConfig,
    pub exits: Vec<String>,
    pub control: Option<Endpoint>,
    pub hop: Option<Duration>,
    pub port: u16,
    pub verbose: bool,
}

impl Args {
    pub fn parse_cli() -> Self {
        Self::parse_from(normalize(std::env::args_os()))
    }

    pub fn load(mut self) -> Result<Settings, String> {
        let cfg = if self.server.is_some() {
            FileConfig::default()
        } else {
            let path = self.config.clone().unwrap_or_else(|| {
                let local = PathBuf::from("yamabiko.toml");
                if local.exists() || cfg!(windows) {
                    local
                } else {
                    "/etc/tsubasa/yamabiko.toml".into()
                }
            });
            if path.as_os_str() == "-" {
                read_config(io::stdin().lock())?
            } else {
                self.config = Some(path.clone());
                read_config(
                    std::fs::File::open(&path)
                        .map_err(|e| format!("无法打开配置文件 {}，{e}", path.display()))?,
                )?
            }
        };
        let password = match std::env::var("TSUBASA_PASSWORD") {
            Ok(s) if !s.is_empty() => Some(s),
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err("TSUBASA_PASSWORD 需要 UTF-8".into())
            }
            _ => None,
        };
        self.resolve(cfg, password)
    }

    fn resolve(self, cfg: FileConfig, password: Option<String>) -> Result<Settings, String> {
        if cfg.mode.as_deref().is_some_and(|m| m != "proxy") {
            return Err("本程序仅支持 proxy 模式".into());
        }
        let listen = self
            .socks_listen
            .or(cfg.socks_listen)
            .unwrap_or(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1080));
        if *listen.ip() != Ipv4Addr::LOCALHOST || listen.port() == 0 {
            return Err("socks-listen 仅支持 127.0.0.1 和非零端口".into());
        }
        let (mut node, exits) = cfg.select(self.server.as_deref())?;
        let base = self
            .config
            .as_deref()
            .and_then(Path::parent)
            .unwrap_or(Path::new("."));
        let control = Endpoint::parse(self.control.or(cfg.control).as_deref().unwrap_or(""), base)?;
        if matches!(control, Some(Endpoint::Tcp(addr)) if addr == std::net::SocketAddr::V4(listen))
        {
            return Err("control 与 socks-listen 不能使用相同端口".into());
        }
        let hop = hop_interval(
            self.hop.or(cfg.hop).as_deref().unwrap_or(""),
            !node.look.is_empty(),
        )?;
        if node.password.is_empty() {
            node.password = password
                .or(cfg.password)
                .filter(|p| !p.is_empty())
                .ok_or("请设置 TSUBASA_PASSWORD 或配置节点密码")?;
        }
        if let Some(ip) = cfg.apps.smart_dns {
            node.dns = vec![ip.to_string()];
        }
        if node.ports.is_empty() && !cfg.server_ports.is_empty() {
            node.ports = cfg
                .server_ports
                .iter()
                .map(u16::to_string)
                .collect::<Vec<_>>()
                .join(",");
            tsubasa_core::parse_ports(&node.ports)
                .map_err(|_| "server-ports 应为最多 8 个不重复的非零端口")?;
        }
        if let Some(transport) = self.transport {
            node.transport = transport;
        }
        if !matches!(node.transport.as_str(), "auto" | "udp" | "tcp")
            || (node.transport == "tcp" && !node.ports.is_empty())
        {
            return Err("仅支持 auto、udp 和 tcp，tcp 不支持 ports".into());
        }
        tsubasa_core::parse_port_range(&node.port_hop).map_err(|_| "跳端口范围无效")?;
        node.paths = self.paths.or(cfg.paths).unwrap_or(node.paths);
        if !(1..=8).contains(&node.paths) {
            return Err("paths 取值范围为 1 到 8".into());
        }
        node.fec_enabled = self.fec.unwrap_or(cfg.fec.enabled);
        node.fec_gen = cfg.fec.gen.unwrap_or(node.fec_gen);
        node.fec_min = cfg.fec.min.unwrap_or(node.fec_min);
        node.fec_harq = cfg.fec.harq.unwrap_or(node.fec_harq);
        node.fec_target = cfg.fec.target.unwrap_or(node.fec_target);
        if !(1..=128).contains(&node.fec_gen)
            || node.fec_min > 32
            || !(node.fec_target > 0. && node.fec_target < 1.)
        {
            return Err(
                "请检查 fec.gen (1..128)、fec.min (0..32) 和 fec.target (0..1 开区间)".into(),
            );
        }
        node.reorder = cfg.reorder.unwrap_or(node.reorder);
        node.renew_flows = cfg.renew_flows.unwrap_or(node.renew_flows);
        if let Some(value) = cfg.keepalive {
            let seconds = tsubasa_core::parse_duration_seconds(&value, -1.);
            if !seconds.is_finite() || seconds < 0. {
                return Err("keepalive 时间无效".into());
            }
            node.keepalive = value;
        }
        Ok(Settings {
            node,
            exits,
            control,
            hop,
            port: listen.port(),
            verbose: self.verbose || cfg.verbose,
        })
    }
}

fn hop_interval(value: &str, look: bool) -> Result<Option<Duration>, String> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(look.then_some(Duration::from_secs(15 * 60)));
    }
    let interval = humantime::parse_duration(value).map_err(|_| "hop 需要时长（例如 10m）或 0")?;
    if interval.is_zero() {
        return Ok(None);
    }
    if interval < Duration::from_secs(1) || interval.as_nanos() > i64::MAX as u128 {
        return Err("hop 超出范围，请使用至少 1s 的时长或 0".into());
    }
    Ok(Some(interval))
}

fn read_config(input: impl Read) -> Result<FileConfig, String> {
    const MAX: u64 = 1024 * 1024;
    let mut raw = String::new();
    input
        .take(MAX + 1)
        .read_to_string(&mut raw)
        .map_err(|e| e.to_string())?;
    if raw.len() > MAX as usize {
        return Err("配置超过 1 MiB".into());
    }
    let text = raw.trim();
    if text.starts_with("tsubasa://") && text.lines().count() == 1 {
        return Ok(FileConfig {
            nodes: vec![text.into()],
            ..Default::default()
        });
    }
    // TOML diagnostics can include the entire source line, including passwords.
    toml::from_str(text).map_err(|err| {
        let line = err.span().map_or(1, |span| {
            1 + text.as_bytes()[..span.start]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
        });
        format!("TOML 第 {line} 行附近存在语法错误或不支持的配置项")
    })
}

impl FileConfig {
    fn select(&self, server: Option<&str>) -> Result<(NodeConfig, Vec<String>), String> {
        let server = server.or(self.server.as_deref());
        if usize::from(server.is_some())
            + usize::from(!self.nodes.is_empty())
            + usize::from(!self.exits.is_empty())
            != 1
        {
            return Err("请指定 server、exits 或 nodes 其中一项".into());
        }
        let mut candidates = Vec::new();
        for uri in &self.nodes {
            if !uri.starts_with("tsubasa://") || uri.lines().count() != 1 {
                return Err("nodes 需要 tsubasa:// 链接".into());
            }
            let mut node = NodeConfig::parse_import(uri, "").map_err(|_| "节点链接或参数无效")?;
            let url = url::Url::parse(uri).map_err(|_| "节点链接无效")?;
            node.paths = match url
                .query_pairs()
                .find(|(k, _)| k.eq_ignore_ascii_case("paths"))
            {
                Some((_, v)) => v.parse().map_err(|_| "节点 paths 无效")?,
                None => 1,
            };
            candidates.push(node);
        }
        for exit in &self.exits {
            let (name, addr) = exit
                .split_once('=')
                .filter(|(n, _)| !n.trim().is_empty())
                .ok_or("exits 格式为 名称=主机:端口")?;
            candidates.push(self.direct(name.trim(), addr.trim())?);
        }
        if let Some(addr) = server {
            candidates.push(self.direct("default", addr)?);
        }
        let exits = candidates.iter().map(|node| node.name.clone()).collect();
        candidates
            .into_iter()
            .find(|n| self.active.as_ref().is_none_or(|name| name == &n.name))
            .map(|node| (node, exits))
            .ok_or_else(|| "找不到 active 指定的节点".into())
    }

    fn direct(&self, name: &str, addr: &str) -> Result<NodeConfig, String> {
        let ep = ServerEndpoint::parse(addr).ok_or("server 格式为 主机:端口")?;
        if ep.to_socket_addr().is_none()
            && !ep
                .host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        {
            return Err("服务器主机名无效".into());
        }
        let mut node = NodeConfig::empty_template();
        node.server = ep.to_string();
        node.name = name.into();
        node.paths = 1;
        node.transport = self.transport.clone().unwrap_or_else(|| "udp".into());
        node.look = self.look.clone().unwrap_or_default();
        node.look_name = self.look_name.clone().unwrap_or_default();
        if !matches!(node.look.as_str(), "" | "quic" | "tls") {
            return Err("look 仅支持 quic 或 tls".into());
        }
        node.hello_browser = node.look == "quic";
        node.obfs_enabled = self.obfs.enabled && node.look.is_empty();
        node.obfs_prefix = self.obfs.prefix.clone();
        Ok(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(args: &[&str]) -> Args {
        Args::try_parse_from(normalize(args.iter().map(OsString::from))).unwrap()
    }
    #[test]
    fn official_proxy_file_and_flags() {
        let raw = r#"mode = "proxy"
exits = ["home=localhost:15300", "backup=localhost:15301"]
active = "backup"
socks-listen = "127.0.0.1:3080"
password = "file"
paths = 3
server-ports = [443, 8443]
[apps]
smart-dns = "9.9.9.9"
[fec]
enabled = true
[obfs]
enabled = true"#;
        let args = parse(&["client", "-config", "yamabiko.toml", "-check", "-v"]);
        assert!(args.check && args.verbose);
        let cfg = args
            .resolve(read_config(raw.as_bytes()).unwrap(), Some("env".into()))
            .unwrap();
        assert_eq!(cfg.node.server, "localhost:15301");
        assert_eq!(cfg.node.password, "env");
        assert_eq!(cfg.port, 3080);
        assert_eq!(cfg.node.paths, 3);
        assert_eq!(cfg.node.ports, "443,8443");
        assert_eq!(cfg.node.dns, ["9.9.9.9"]);
        assert!(cfg.node.fec_enabled && cfg.node.obfs_enabled);
    }
    #[test]
    fn session_and_control_options() {
        let settings = parse(&[
            "client",
            "-config",
            "dir/client.toml",
            "-hop=10m",
            "-control",
            "unix:client.sock",
        ])
        .resolve(
            read_config(&b"server='localhost:15300'\npassword='test'\nhop='0'\ncontrol=''"[..])
                .unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(settings.hop, Some(Duration::from_secs(600)));
        assert_eq!(
            settings.control,
            Some(Endpoint::Unix(PathBuf::from("dir").join("client.sock")))
        );
        assert_eq!(hop_interval("", false).unwrap(), None);
        assert_eq!(
            hop_interval("", true).unwrap(),
            Some(Duration::from_secs(900))
        );
        assert_eq!(hop_interval("0", true).unwrap(), None);
    }
    #[test]
    fn direct_cli() {
        let args = parse(&[
            "client",
            "-server=localhost:15300",
            "-listen",
            "127.0.0.1:1234",
            "-fec",
            "-paths",
            "2",
        ]);
        let cfg = args
            .resolve(FileConfig::default(), Some("test".into()))
            .unwrap();
        assert_eq!(cfg.port, 1234);
        assert_eq!(cfg.node.paths, 2);
        assert!(cfg.node.fec_enabled);
    }
    #[test]
    fn uri_and_overrides() {
        let args = parse(&["client", "-config=-", "-fec=false", "-paths=2"]);
        let raw = b"tsubasa://test@localhost:15300?transport=udp&paths=4\r\n";
        let cfg = args.resolve(read_config(&raw[..]).unwrap(), None).unwrap();
        assert_eq!(cfg.node.paths, 2);
        assert!(!cfg.node.fec_enabled);
        assert_eq!(cfg.port, 1080);
    }
    #[test]
    fn rejects_invalid_inputs_without_echoing_credentials() {
        for raw in [
            "",
            "tsubasa://localhost:15300",
            "tsubasa://test@example.org:42?transport=test",
            "tsubasa://test@example.org:42?transport=faketcp",
            "tsubasa://test@example.org:42\nsecond",
            "server='host:42'\npassword='test'\npaths=9",
            "server='host:42'\npassword='test'\nsocks-listen='0.0.0.0:88'",
            "password='test'\nunknown=true",
        ] {
            let result =
                read_config(raw.as_bytes()).and_then(|cfg| parse(&["client"]).resolve(cfg, None));
            assert!(!result.err().unwrap().contains("test"));
        }
    }
}
