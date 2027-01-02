//! Domain routing for the two-primitive model.
//!
//! One `kind=domain` record expands into:
//! * a plaintext HTTP route matched by `Host`, and
//! * an optional TLS passthrough route matched by SNI, present only when the
//!   record configures `tls_upstream`.
//!
//! The record name is the stats/snapshot key for every domain it owns.

use std::collections::HashMap;
use std::sync::Arc;

use crate::config::TunnelCfg;

/// A plaintext HTTP route (Host -> upstream).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteEntry {
    /// Record name (= stats/snapshot key).
    pub tunnel: String,
    pub client_id: String,
    /// Intranet plaintext target.
    pub upstream: String,
    /// Precomputed reuse-pool key for `upstream`: `tunnel\0upstream`.
    pub reuse_key: Arc<str>,
    /// Optional per-tunnel upstream quota; absent = use the global default.
    pub upstream_max: Option<u32>,
}

/// A TLS passthrough route (SNI -> `tls_upstream`), never decrypted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsRoute {
    /// Record name (= stats/snapshot key).
    pub tunnel: String,
    pub client_id: String,
    /// Intranet TLS target; bytes are relayed untouched.
    pub upstream: String,
}

/// Plaintext route wrapper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlainRoute {
    pub entry: RouteEntry,
}

/// Both primitives of one host.
#[derive(Debug, Default, Clone)]
struct HostRoute {
    http: Option<RouteEntry>,
    tls: Option<TlsRoute>,
}

#[derive(Debug, Default, Clone)]
pub struct RouteTable {
    exact: HashMap<String, HostRoute>,
    wildcard: HashMap<String, HostRoute>,
}

/// Strip a `:port` suffix and lowercase the host. Handles IPv6 literals.
pub fn normalize_host(host: &str) -> String {
    let h = host.trim();
    let h = if let Some(rest) = h.strip_prefix('[') {
        match rest.find(']') {
            Some(i) => &rest[..i],
            None => rest,
        }
    } else {
        match h.rfind(':') {
            Some(i) if !h[i + 1..].contains(':') => &h[..i],
            _ => h,
        }
    };
    h.trim_end_matches('.').to_ascii_lowercase()
}

/// Wildcard `*.example.com` matches exactly one left label (§10 ruling 10),
/// so a host has at most one wildcard candidate.
fn wildcard_candidates(host: &str) -> Vec<String> {
    match host.split_once('.') {
        Some((_, rest)) if !rest.is_empty() => vec![format!("*.{rest}")],
        _ => Vec::new(),
    }
}

impl RouteTable {
    /// Build from `kind=domain` records. Disabled records and port mappings
    /// never enter domain routing.
    pub fn build(tunnels: &[TunnelCfg]) -> RouteTable {
        let mut exact: HashMap<String, HostRoute> = HashMap::new();
        let mut wildcard: HashMap<String, HostRoute> = HashMap::new();
        for t in tunnels {
            if !t.is_domain() {
                continue;
            }
            let entry = RouteEntry {
                tunnel: t.name.clone(),
                client_id: t.client_id.clone(),
                upstream: t.upstream.clone(),
                reuse_key: Arc::from(format!("{}\u{0}{}", t.name, t.upstream)),
                upstream_max: t.upstream_max.filter(|&n| n > 0),
            };
            let tls_route = t.tls_upstream_target().map(|upstream| TlsRoute {
                tunnel: t.name.clone(),
                client_id: t.client_id.clone(),
                upstream: upstream.to_string(),
            });
            for d in &t.domains {
                let host = normalize_host(d);
                if host.is_empty() {
                    continue;
                }
                let target = if host.starts_with("*.") {
                    wildcard.entry(host).or_default()
                } else {
                    exact.entry(host).or_default()
                };
                if target.http.is_none() {
                    target.http = Some(entry.clone());
                }
                if let Some(tls) = &tls_route {
                    if target.tls.is_none() {
                        target.tls = Some(tls.clone());
                    }
                }
            }
        }
        RouteTable { exact, wildcard }
    }

    fn host_route(&self, host: &str) -> Option<&HostRoute> {
        let host = normalize_host(host);
        if host.is_empty() {
            return None;
        }
        if let Some(route) = self.exact.get(&host) {
            return Some(route);
        }
        for cand in wildcard_candidates(&host) {
            if let Some(route) = self.wildcard.get(&cand) {
                return Some(route);
            }
        }
        None
    }

    /// Plaintext (`Host`) routing: the record's plaintext entry. A host with
    /// no plaintext entry yields `None` (404 page).
    pub fn lookup_plain(&self, host: &str) -> Option<PlainRoute> {
        let entry = self.host_route(host)?.http.clone()?;
        Some(PlainRoute { entry })
    }

    /// TLS (`SNI`) routing: present only when the matching record configured
    /// `tls_upstream`; otherwise TLS is dropped by the caller.
    pub fn lookup_tls(&self, host: &str) -> Option<TlsRoute> {
        self.host_route(host)?.tls.clone()
    }

    /// Does any record claim this host?
    pub fn has_host(&self, host: &str) -> bool {
        self.host_route(host).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{TunnelCfg, TunnelKind};

    fn domain(
        name: &str,
        domains: &[&str],
        upstream: &str,
        tls_upstream: Option<&str>,
    ) -> TunnelCfg {
        TunnelCfg {
            name: name.into(),
            client_id: "home".into(),
            kind: Some(TunnelKind::Domain),
            domains: domains.iter().map(|s| s.to_string()).collect(),
            upstream: upstream.into(),
            tls_upstream: tls_upstream.map(str::to_string),
            bind_port: None,
            bind_addr: None,
            proto: None,
            upstream_max: None,
        }
    }

    fn plain(name: &str, domains: &[&str], upstream: &str) -> TunnelCfg {
        domain(name, domains, upstream, None)
    }

    #[test]
    fn normalizes_hosts() {
        assert_eq!(normalize_host("App.Example.COM:8443"), "app.example.com");
        assert_eq!(normalize_host("app.example.com."), "app.example.com");
        assert_eq!(normalize_host("[::1]:8080"), "::1");
        assert_eq!(normalize_host("localhost"), "localhost");
    }

    #[test]
    fn one_record_expands_plaintext_and_tls_for_all_its_domains() {
        let table = RouteTable::build(&[domain(
            "nas",
            &["nas.example.com", "alias.example.com"],
            "127.0.0.1:8080",
            Some("127.0.0.1:8443"),
        )]);
        for host in ["nas.example.com", "alias.example.com"] {
            let plain = table.lookup_plain(host).unwrap();
            assert_eq!(plain.entry.tunnel, "nas");
            assert_eq!(plain.entry.upstream, "127.0.0.1:8080");
            let tls = table.lookup_tls(host).unwrap();
            assert_eq!(tls.tunnel, "nas");
            assert_eq!(tls.upstream, "127.0.0.1:8443");
        }
        assert!(table.lookup_plain("other.example.com").is_none());
        assert!(table.lookup_tls("other.example.com").is_none());
    }

    #[test]
    fn missing_tls_upstream_builds_no_tls_entry() {
        let table = RouteTable::build(&[plain("web", &["w.example.com"], "127.0.0.1:8080")]);
        assert!(table.lookup_plain("w.example.com").is_some());
        assert!(
            table.lookup_tls("w.example.com").is_none(),
            "TLS must be dropped when tls_upstream is absent"
        );
        // Blank tls_upstream counts as absent.
        let blank = domain("web2", &["w2.example.com"], "127.0.0.1:8080", Some("  "));
        let table = RouteTable::build(&[blank]);
        assert!(table.lookup_tls("w2.example.com").is_none());
    }

    #[test]
    fn exact_beats_wildcard_and_wildcard_matches_one_label() {
        let table = RouteTable::build(&[
            plain("wide", &["*.example.com"], "127.0.0.1:1"),
            plain("exact", &["x.example.com"], "127.0.0.1:2"),
        ]);
        assert_eq!(
            table.lookup_plain("x.example.com").unwrap().entry.tunnel,
            "exact"
        );
        assert_eq!(
            table.lookup_plain("y.example.com").unwrap().entry.tunnel,
            "wide"
        );
        assert!(table.lookup_plain("a.b.example.com").is_none());
    }

    #[test]
    fn wildcard_tls_route_matches_one_label() {
        let table = RouteTable::build(&[domain(
            "wide",
            &["*.example.com"],
            "127.0.0.1:8080",
            Some("127.0.0.1:8443"),
        )]);
        assert_eq!(table.lookup_tls("y.example.com").unwrap().tunnel, "wide");
        assert!(table.lookup_tls("a.b.example.com").is_none());
    }

    #[test]
    fn port_records_do_not_route() {
        let mut port = plain("p", &["p.example.com"], "127.0.0.1:80");
        port.kind = Some(TunnelKind::Port);
        let table = RouteTable::build(&[port]);
        assert!(!table.has_host("p.example.com"));
    }
}
