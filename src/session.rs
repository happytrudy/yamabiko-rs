use std::sync::Arc;
use std::time::Duration;
use tokio::time::{sleep, Instant};
use tsubasa_core::{link::jittered_duration, TsubasaEngine};

fn traffic(engine: &TsubasaEngine) -> (u64, u64) {
    let s = engine.telemetry_snapshot().stats;
    (s.bytes_up, s.bytes_down)
}

// Session rotation is independent of the server port range in a share link.
pub async fn rotate(engine: &Arc<TsubasaEngine>, every: Option<Duration>, verbose: bool) {
    let Some(every) = every else { return };
    let mut baseline = (0, 0);
    loop {
        sleep(jittered_duration(every)).await;
        let mut last = traffic(engine);
        if last == baseline {
            continue;
        }
        // Prefer a two-second rest. Continuous transfers defer the hop by at most one interval.
        let deadline = Instant::now() + every;
        while Instant::now() < deadline {
            sleep(Duration::from_secs(2).min(deadline.saturating_duration_since(Instant::now())))
                .await;
            let current = traffic(engine);
            if current == last {
                break;
            }
            last = current;
        }
        baseline = last;
        if verbose {
            eprintln!("hop: 正在轮换隧道会话");
        }
        // The core establishes a replacement before retiring the old transport and
        // keeps the native stream connection when the peer still supports streams.
        engine.handle_network_path_change();
    }
}

pub async fn report(engine: &TsubasaEngine, verbose: bool) {
    if !verbose {
        return;
    }
    let mut last = traffic(engine);
    let mut at = Instant::now();
    let mut idle = true;
    #[cfg(target_os = "linux")]
    let mut host = crate::linux::Sample::read();
    loop {
        sleep(Duration::from_secs(1)).await;
        let t = engine.telemetry_snapshot();
        let now = Instant::now();
        let seconds = (now - at).as_secs_f64();
        let scale = 8e-6 / seconds;
        #[cfg(target_os = "linux")]
        let previous = std::mem::replace(&mut host, crate::linux::Sample::read());
        at = now;
        let s = t.stats;
        let current = (s.bytes_up, s.bytes_down);
        if idle && current == last {
            continue;
        }
        idle = current == last;
        let up = s.bytes_up.saturating_sub(last.0) as f64 * scale;
        let down = s.bytes_down.saturating_sub(last.1) as f64 * scale;
        last = current;
        #[cfg(target_os = "linux")]
        let system = host.delta(&previous, seconds);
        #[cfg(not(target_os = "linux"))]
        let system = "";
        let stream = engine.stream_stats().map_or_else(String::new, |x| {
            format!(" streams={} lost={} pto={}", x.streams, x.lost, x.ptos)
        });
        eprintln!(
            "{} down={down:.2}Mbps up={up:.2}Mbps rtt={:.1}ms loss={:.2}% recovered={}{}{system}",
            t.transport, s.rtt_ms, s.loss_pct, s.recovered, stream
        );
    }
}
