//! Per-tunnel counters, the global stats store and the history file writer.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::config::TunnelSnapshot;

/// History samples append to `<data_dir>/stats-history/` every 60 s.
const HISTORY_INTERVAL: Duration = Duration::from_secs(60);
/// Daily files older than this many days are deleted on rotation/startup.
const HISTORY_KEEP_DAYS: u64 = 30;
/// File prefix: `stats-YYYYMMDD.jsonl` (UTC day).
const HISTORY_PREFIX: &str = "stats-";
const HISTORY_SUFFIX: &str = ".jsonl";

#[derive(Debug, Default)]
pub struct TunnelStats {
    /// Bytes received from the public side (browser) and forwarded inward.
    pub rx_bytes: AtomicU64,
    /// Bytes sent back to the public side.
    pub tx_bytes: AtomicU64,
    pub requests: AtomicU64,
    pub errors: AtomicU64,
    /// 503 `upstream busy` (per-tunnel quota wait expired), separate from 502.
    pub busy: AtomicU64,
    pub active_streams: AtomicI64,
    /// Reported by the client via `STATS`.
    pub dial_errors: AtomicU64,
    /// Domain L7: upstream connections taken from the reuse pool vs. requests
    /// that had to borrow a fresh work connection (C5).
    pub reuse_hits: AtomicU64,
    pub reuse_misses: AtomicU64,
    /// Relays on this tunnel per primitive (C5).
    pub splice_conns: AtomicU64,
    pub copy_conns: AtomicU64,
    /// `kind=port` transport reported in the snapshot (`"udp"` or empty/TCP).
    proto: Mutex<String>,
}

impl TunnelStats {
    pub fn snapshot(&self, online: bool, error: &str) -> TunnelSnapshot {
        TunnelSnapshot {
            rx_bytes: self.rx_bytes.load(Ordering::Relaxed),
            tx_bytes: self.tx_bytes.load(Ordering::Relaxed),
            requests: self.requests.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed) + self.dial_errors.load(Ordering::Relaxed),
            busy: self.busy.load(Ordering::Relaxed),
            active_streams: self.active_streams.load(Ordering::Relaxed).max(0) as u32,
            online,
            error: error.to_string(),
            reuse_hits: self.reuse_hits.load(Ordering::Relaxed),
            reuse_misses: self.reuse_misses.load(Ordering::Relaxed),
            splice_conns: self.splice_conns.load(Ordering::Relaxed),
            copy_conns: self.copy_conns.load(Ordering::Relaxed),
            proto: self.proto.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            waiters: 0,
            wait_ms_max: 0.0,
            wait_timeouts: 0,
            starve_events: 0,
            starved: false,
            starve_since_ms: 0,
        }
    }

    /// Record the `kind=port` transport (`""` for TCP / non-port tunnels).
    pub fn set_proto(&self, proto: &str) {
        *self.proto.lock().unwrap_or_else(|e| e.into_inner()) = proto.to_string();
    }
}

impl crate::relay::ByteCounter for TunnelStats {
    fn add_rx(&self, n: u64) {
        self.rx_bytes.fetch_add(n, Ordering::Relaxed);
    }

    fn add_tx(&self, n: u64) {
        self.tx_bytes.fetch_add(n, Ordering::Relaxed);
    }

    fn add_path(&self, splice: bool) {
        if splice {
            self.splice_conns.fetch_add(1, Ordering::Relaxed);
        } else {
            self.copy_conns.fetch_add(1, Ordering::Relaxed);
        }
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

    /// Sum of splice/copy relays over every tunnel (the C5 `relay` block).
    pub fn path_totals(&self) -> (u64, u64) {
        let map = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
        map.values().fold((0u64, 0u64), |(sp, cp), st| {
            (
                sp + st.splice_conns.load(Ordering::Relaxed),
                cp + st.copy_conns.load(Ordering::Relaxed),
            )
        })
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

// ---------------------------------------------------------------------------
// stats history (60 s cumulative append, UTC daily files, 30 day retention)
// ---------------------------------------------------------------------------

/// Unix seconds → `(year, month, day)` in UTC (civil_from_days algorithm).
fn utc_ymd(ts: u64) -> (i64, u32, u32) {
    let days = (ts / 86_400) as i64;
    // Shift so day 0 is 1970-01-01 (Howard Hinnant's civil_from_days).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

fn history_file_name(ts: u64) -> String {
    let (y, m, d) = utc_ymd(ts);
    format!("{HISTORY_PREFIX}{y:04}{m:02}{d:02}{HISTORY_SUFFIX}")
}

fn history_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("stats-history")
}

fn ensure_history_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let meta = std::fs::metadata(dir)?;
    let mut perm = meta.permissions();
    perm.set_mode(0o700);
    std::fs::set_permissions(dir, perm)
}

/// Delete `stats-YYYYMMDD.jsonl` files older than [`HISTORY_KEEP_DAYS`].
fn purge_history(dir: &Path, now_ts: u64) -> usize {
    let cutoff = history_file_name(now_ts.saturating_sub(HISTORY_KEEP_DAYS * 86_400));
    let mut removed = 0;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(HISTORY_PREFIX)
                && name.ends_with(HISTORY_SUFFIX)
                && name.as_ref() < cutoff.as_str()
                && std::fs::remove_file(entry.path()).is_ok()
            {
                removed += 1;
            }
        }
    }
    removed
}

fn append_history_line(dir: &Path, file_name: &str, line: &str) -> std::io::Result<()> {
    let path = dir.join(file_name);
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)?;
    let meta = std::fs::metadata(&path)?;
    let mut perm = meta.permissions();
    if perm.mode() & 0o777 != 0o600 {
        perm.set_mode(0o600);
        std::fs::set_permissions(&path, perm)?;
    }
    f.write_all(line.as_bytes())?;
    f.write_all(b"\n")
}

/// Spawn the 60 s history writer. `data_dir` is the control socket's parent
/// directory; when `PIERCE_STATS=0` the task exits without writing anything.
pub fn spawn_stats_history(
    state: Arc<crate::server::ServerState>,
    data_dir: PathBuf,
    cancel: CancellationToken,
) {
    if !crate::tuning::stats_enabled() {
        tracing::info!("stats history disabled (PIERCE_STATS=0)");
        return;
    }
    tokio::spawn(async move {
        let dir = history_dir(&data_dir);
        if let Err(e) = ensure_history_dir(&dir) {
            tracing::warn!(dir = %dir.display(), error = %e, "stats history dir unavailable");
            return;
        }
        purge_history(&dir, crate::util::now_unix());
        let mut ticker = tokio::time::interval(HISTORY_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {}
            }
            let snap = state.snapshot();
            let day = history_file_name(snap.ts);
            let purge_day = history_file_name(snap.ts.saturating_sub(HISTORY_KEEP_DAYS * 86_400));
            if purge_day < day {
                let removed = purge_history(&dir, snap.ts);
                if removed > 0 {
                    tracing::debug!(removed, "stats history retention purge");
                }
            }
            let mut tunnels = serde_json::Map::new();
            for (name, t) in &snap.tunnels {
                tunnels.insert(
                    name.clone(),
                    serde_json::json!({
                        "rx": t.rx_bytes,
                        "tx": t.tx_bytes,
                        "req": t.requests,
                        "err": t.errors,
                        "busy": t.busy,
                    }),
                );
            }
            let borrow_timeouts: u64 = snap.clients.values().map(|c| c.borrow_timeouts).sum();
            let line = serde_json::json!({
                "ts": snap.ts,
                "tunnels": tunnels,
                "srv": {
                    "rejected": snap.rejected,
                    "borrow_timeouts": borrow_timeouts,
                    "conns": snap.active_streams,
                },
            });
            let line = line.to_string();
            if let Err(e) = append_history_line(&dir, &day, &line) {
                tracing::warn!(file = %day, error = %e, "stats history append failed");
            }
        }
    });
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
