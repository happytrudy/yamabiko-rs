#[cfg(all(target_os = "linux", target_env = "musl"))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod config;
mod control;
#[cfg(target_os = "linux")]
mod linux;
mod netstack;
mod proxy;
mod session;
mod udp;

use config::Args;
use netstack::UserspaceNetStack;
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
        exits,
        control,
        hop,
    } = args.load()?;
    if verbose {
        eprintln!(
            "transport={} paths={} fec={}",
            node.transport, node.paths, node.fec_enabled
        );
        if let Some(every) = hop {
            eprintln!("hop={}", humantime::format_duration(every));
        }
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
    runtime.block_on(serve(config, port, verbose, hop, control, exits))
}

async fn serve(
    config: tsubasa_core::TunnelConfig,
    port: u16,
    verbose: bool,
    hop: Option<std::time::Duration>,
    control: Option<control::Endpoint>,
    exits: Vec<String>,
) -> Result<(), String> {
    let rt = Handle::current();
    let engine = TsubasaEngine::new(rt.clone());
    let outbound = Arc::clone(&engine);
    let stack = UserspaceNetStack::start(
        &config.tun_addr,
        config.tun_mtu,
        &rt,
        Arc::new(move |packets| outbound.push_packets(packets)),
    );
    let inbound = Arc::clone(&stack);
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
        let background = async {
            tokio::join!(
                control::serve(control, engine.clone(), exits),
                session::rotate(&engine, hop, verbose),
                session::report(&engine, verbose),
            );
            // Disabled or unavailable optional services must not stop the proxy.
            std::future::pending().await
        };
        tokio::select! {
            result = proxy::listen(port, stack.clone(), engine.clone(), &dns) =>
                result.map_err(|e| format!("本地代理 127.0.0.1:{port} 运行失败，{e}")),
            result = background => result,
        }
    };
    let result = tokio::select! {
        result = service => result,
        signal = shutdown() => signal.map_err(|e| e.to_string()),
    };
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
