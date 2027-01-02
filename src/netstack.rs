#[allow(clippy::all)]
#[path = "../yamabiko-slugger/windows/crates/yamabiko-daemon/src/netstack.rs"]
mod upstream;

use std::net::Ipv4Addr;
use std::sync::{Arc, OnceLock};
use tokio::runtime::Handle;
pub use upstream::TunnelTcpStream;

type SendPackets = Arc<dyn Fn(&[Vec<u8>]) + Send + Sync>;

// The upstream smoltcp loop ticks every 5 ms. Native streams and direct
// connections need neither this timer nor a virtual IP interface.
pub struct UserspaceNetStack {
    inner: OnceLock<Option<Arc<upstream::UserspaceNetStack>>>,
    addr: String,
    mtu: usize,
    rt: Handle,
    send: SendPackets,
}

impl UserspaceNetStack {
    pub fn start(addr: &str, mtu: usize, rt: &Handle, send: SendPackets) -> Arc<Self> {
        Arc::new(Self {
            inner: OnceLock::new(),
            addr: addr.into(),
            mtu,
            rt: rt.clone(),
            send,
        })
    }

    fn get(&self) -> Option<&Arc<upstream::UserspaceNetStack>> {
        self.inner
            .get_or_init(|| {
                Some(upstream::UserspaceNetStack::start(
                    &self.addr,
                    self.mtu,
                    &self.rt,
                    self.send.clone(),
                ))
            })
            .as_ref()
    }

    pub async fn connect_tcp(&self, ip: Ipv4Addr, port: u16) -> Result<TunnelTcpStream, String> {
        self.get()
            .ok_or("网络栈已停止")?
            .connect_tcp(ip, port)
            .await
    }

    pub async fn query_dns(&self, ip: Ipv4Addr, query: Vec<u8>) -> Option<Vec<u8>> {
        self.get()?.query_dns(ip, query).await
    }

    pub fn inject_inbound(&self, packets: Vec<Vec<u8>>) {
        // Only outbound requests create sockets. No IP packet has a consumer before then.
        if let Some(Some(stack)) = self.inner.get() {
            stack.inject_inbound(packets);
        }
    }

    pub fn stop(&self) {
        // Seal an unused stack so late proxy tasks cannot spawn it after shutdown.
        if let Some(stack) = self.inner.get_or_init(|| None) {
            stack.stop();
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn starts_only_on_demand_and_never_after_stop() {
    let new =
        || UserspaceNetStack::start("10.9.0.42/24", 1280, &Handle::current(), Arc::new(|_| {}));
    let idle = new();
    idle.inject_inbound(vec![vec![0; 20]]);
    assert!(idle.inner.get().is_none());
    idle.stop();
    assert!(idle.get().is_none());
    let active = new();
    assert!(Arc::ptr_eq(active.get().unwrap(), active.get().unwrap()));
    active.stop();
}
