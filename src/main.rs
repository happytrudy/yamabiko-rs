mod config;
mod netstack;

// Compile only the upstream proxy, without the Windows service or GUI.
#[allow(dead_code, clippy::all)]
#[path = "../yamabiko-slugger/windows/crates/yamabiko-daemon/src/proxy.rs"]
mod proxy;

use config::Args;
use netstack::UserspaceNetStack;
use proxy::LocalProxyServer;
use std::io;
use std::process::ExitCode;
use std::sync::Arc;
use tokio::runtime::Handle;
use tsubasa_core::{derive_psk_hex, RoutingPolicy, TsubasaEngine};

fn run(args: Args) -> Result<(), String> {
    if args.version {
        println!(
            "yamabiko-rs {} (wire v{})",
            config::VERSION,
            tsubasa_core::PROTOCOL_VERSION
        );
        return Ok(());
    }
    let check = args.check;
    let config::Settings {
        node,
        port,
        verbose,
    } = args.load()?;
    if verbose {
        eprintln!(
            "transport={} paths={} fec={}",
            node.transport, node.paths, node.fec_enabled
        );
    }
    if check {
        println!("配置检查通过");
        return Ok(());
    }
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let config = node.to_tunnel_config(derive_psk_hex(&node.password), "", RoutingPolicy::Global);
    drop(node);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    runtime.block_on(serve(config, port, verbose))
}

async fn serve(config: tsubasa_core::TunnelConfig, port: u16, verbose: bool) -> Result<(), String> {
    let rt = Handle::current();
    let engine = TsubasaEngine::new(rt.clone());
    let proxy = LocalProxyServer::new();
    let outbound = Arc::clone(&engine);
    let stack = UserspaceNetStack::start(
        &config.tun_addr,
        config.tun_mtu,
        &rt,
        Arc::new(move |packets| outbound.push_packets(packets)),
    );
    let inbound = Arc::clone(&stack);
    let rule = config.is_rule_mode();
    let dns = config.dns.clone();
    let service = async {
        engine
            .start(
                config,
                Arc::new(move |packets| inbound.inject_inbound(packets)),
            )
            .await
            .map_err(|e| format!("隧道连接失败，{e}"))?;
        if verbose {
            eprintln!(
                "connected via {}, native streams={}",
                engine.telemetry_snapshot().transport,
                engine.streams_available()
            );
        }
        let bound = proxy
            .start(
                port,
                port,
                Arc::clone(&stack),
                Arc::clone(&engine),
                &dns,
                rule,
                &rt,
            )
            .await?;
        if bound.socks_port != port || bound.http_port != port {
            return Err(format!(
                "无法监听 127.0.0.1:{port}，请用 --port 指定其他端口"
            ));
        }
        eprintln!("SOCKS5 / HTTP proxy listening on 127.0.0.1:{port}");
        std::future::pending::<Result<(), String>>().await
    };
    let result = tokio::select! {
        result = service => result,
        signal = shutdown() => signal.map_err(|e| e.to_string()),
    };
    proxy.stop().await;
    engine.stop();
    stack.stop();
    result
}

async fn shutdown() -> io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = term.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

fn main() -> ExitCode {
    match run(Args::parse_cli()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("yamabiko-rs: {e}");
            ExitCode::FAILURE
        }
    }
}

// Upstream proxy tests serialize changes to the process-wide routing rules.
#[cfg(test)]
mod control {
    pub static SHARED_RULES_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
}
