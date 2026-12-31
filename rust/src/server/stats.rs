//! Per-tunnel counters and the global stats store.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::config::TunnelSnapshot;

#[derive(Debug, Default)]
pub struct TunnelStats {
    /// Bytes received from the public side (browser) and forwarded inward.
    pub rx_bytes: AtomicU64,
    /// Bytes sent back to the public side.
    pub tx_bytes: AtomicU64,
    pub requests: AtomicU64,
    pub errors: AtomicU64,
    pub active_streams: AtomicI64,
    /// Reported by the client via `STATS`.
    pub dial_errors: AtomicU64,
}

impl TunnelStats {
    pub fn snapshot(&self, online: bool, error: &str) -> TunnelSnapshot {
        TunnelSnapshot {
            rx_bytes: self.rx_bytes.load(Ordering::Relaxed),
            tx_bytes: self.tx_bytes.load(Ordering::Relaxed),
            requests: self.requests.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed) + self.dial_errors.load(Ordering::Relaxed),
            active_streams: self.active_streams.load(Ordering::Relaxed).max(0) as u32,
            online,
            error: error.to_string(),
        }
    }
}

impl crate::relay::ByteCounter for TunnelStats {
    fn add_rx(&self, n: u64) {
        self.rx_bytes.fetch_add(n, Ordering::Relaxed);
    }

    fn add_tx(&self, n: u64) {
        self.tx_bytes.fetch_add(n, Ordering::Relaxed);
    }
}

/// Keeps `active_streams` accurate for as long as the stream lives.
pub struct StreamGuard {
    stats: Arc<TunnelStats>,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.stats.active_streams.fetch_sub(1, Ordering::Relaxed);
    }
}

impl TunnelStats {
    pub fn stream_guard(self: &Arc<Self>) -> StreamGuard {
        self.active_streams.fetch_add(1, Ordering::Relaxed);
        StreamGuard {
            stats: self.clone(),
        }
    }
}

#[derive(Default)]
pub struct StatsStore {
    tunnels: Mutex<HashMap<String, Arc<TunnelStats>>>,
}

impl StatsStore {
    pub fn get_or_create(&self, name: &str) -> Arc<TunnelStats> {
        let mut map = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(name.to_string())
            .or_insert_with(|| Arc::new(TunnelStats::default()))
            .clone()
    }

    pub fn get(&self, name: &str) -> Option<Arc<TunnelStats>> {
        self.tunnels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
    }

    /// Ensure every configured tunnel has a counter and drop removed ones.
    pub fn sync(&self, names: &[String]) {
        let mut map = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|k, _| names.iter().any(|n| n == k));
        for n in names {
            map.entry(n.clone())
                .or_insert_with(|| Arc::new(TunnelStats::default()));
        }
    }

    /// `meta(name)` returns `(online, error)` for that tunnel.
    pub fn snapshot(
        &self,
        meta: &dyn Fn(&str) -> (bool, String),
    ) -> BTreeMap<String, TunnelSnapshot> {
        let map = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = BTreeMap::new();
        for (name, st) in map.iter() {
            let (online, error) = meta(name);
            out.insert(name.clone(), st.snapshot(online, &error));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_and_stream_guard() {
        let store = StatsStore::default();
        store.sync(&["web1".to_string()]);
        let st = store.get_or_create("web1");
        st.rx_bytes.fetch_add(10, Ordering::Relaxed);
        st.tx_bytes.fetch_add(20, Ordering::Relaxed);
        st.requests.fetch_add(1, Ordering::Relaxed);
        {
            let _g = st.stream_guard();
            assert_eq!(st.active_streams.load(Ordering::Relaxed), 1);
        }
        assert_eq!(st.active_streams.load(Ordering::Relaxed), 0);
        let snap = store.snapshot(&|_| (true, String::new()));
        let t = snap.get("web1").unwrap();
        assert_eq!(t.rx_bytes, 10);
        assert_eq!(t.tx_bytes, 20);
        assert_eq!(t.requests, 1);
        assert_eq!(t.active_streams, 0);
        assert!(t.online);
        assert_eq!(t.error, "");

        // sync drops removed tunnels but keeps counters of retained ones.
        store.sync(&["web2".to_string()]);
        assert!(store.get("web1").is_none());
        assert!(store.get("web2").is_some());
    }
}
