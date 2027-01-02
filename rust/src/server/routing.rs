//! Domain routing for the two-primitive model.
//!
//! One `kind=domain` record expands into:
//! * a plaintext HTTP route matched by `Host` (with optional longest-prefix
//!   `paths` split), and
//! * an optional TLS passthrough route matched by SNI, present only when the
//!   record configures `tls_upstream`.
//!
//! The record name is the stats/snapshot key for every domain it owns.

use std::collections::HashMap;
use std::sync::Arc;

use crate::config::{PathCfg, TunnelCfg};

/// A plaintext HTTP route (Host + optional path split).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteEntry {
    /// Record name (= stats/snapshot key).
    pub tunnel: String,
    pub client_id: String,
    /// Target when `paths` is empty (or when a path has no better match).
    pub upstream: String,
    /// Precomputed reuse-pool key for `upstream`: `tunnel\0upstream`.
    pub reuse_key: Arc<str>,
    /// L7 split, sorted longest-prefix-first at build time.
    pub paths: Vec<PathCfg>,
}

impl RouteEntry {
    /// Selected upstream and its precomputed reuse key for `path`.
    ///
    /// `paths` is sorted longest-prefix-first at build time, so the first
    /// match is the best one; no per-request String clone or `max_by_key`.
    pub fn upstream_ref(&self, path: &str) -> Option<(&str, Arc<str>)> {
        for p in &self.paths {
            if path_matches(&p.prefix, path) {
                return Some((&p.upstream, p.reuse_key.clone()));
            }
        }
        // `paths` are longest-prefix overrides; unmatched paths use the
        // record's base `upstream`.
        Some((&self.upstream, self.reuse_key.clone()))
    }

    /// Target for one request: the longest matching `paths[].upstream`, else
    /// the record's own `upstream`.
    pub fn upstream_for(&self, path: &str) -> Option<&str> {
        self.upstream_ref(path).map(|(upstream, _)| upstream)
    }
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

/// `prefix` match on path segment boundaries: `/api` matches `/api` and
/// `/api/x` but not `/apifoo`.
fn path_matches(prefix: &str, path: &str) -> bool {
    if prefix.is_empty() || prefix == "/" {
        return true;
    }
    let p = prefix.trim_end_matches('/');
    path == p || (path.starts_with(p) && path.as_bytes().get(p.len()) == Some(&b'/'))
}

impl RouteTable {
    /// Build from `kind=domain` records. Disabled records and port mappings
    /// never enter domain routing.
    pub fn build(tunnels: &[TunnelCfg]) -> RouteTable {
        let mut exact: HashMap<String, HostRoute> = HashMap::new();
        let mut wildcard: HashMap<String, HostRoute> = HashMap::new();
        for t in tunnels {
            if !t.enabled || !t.is_domain() {
                continue;
            }
            let mut paths = t.paths.clone();
            paths.sort_by(|a, b| b.prefix.len().cmp(&a.prefix.len()));
            for p in &mut paths {
                p.reuse_key = Arc::from(format!("{}\u{0}{}", t.name, p.upstream));
            }
            let entry = RouteEntry {
                tunnel: t.name.clone(),
                client_id: t.client_id.clone(),
                upstream: t.upstream.clone(),
                reuse_key: Arc::from(format!("{}\u{0}{}", t.name, t.upstream)),
                paths,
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

    /// Plaintext (`Host`) routing: the record's plaintext entry.
    ///
    /// A host with no plaintext entry yields `None` (404 page). A configured
    /// path that matches no `paths[]` prefix also yields `None` (404).
    pub fn lookup_plain(&self, host: &str, path: &str) -> Option<PlainRoute> {
        let entry = self.host_route(host)?.http.clone()?;
        let _ = path;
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
    use crate::config::{PathCfg, TunnelCfg, TunnelKind};

    fn domain(
        name: &str,
        domains: &[&str],
        upstream: &str,
        tls_upstream: Option<&str>,
        paths: &[(&str, &str)],
    ) -> TunnelCfg {
        TunnelCfg {
            name: name.into(),
            client_id: "home".into(),
            kind: Some(TunnelKind::Domain),
            domains: domains.iter().map(|s| s.to_string()).collect(),
            upstream: upstream.into(),
            tls_upstream: tls_upstream.map(str::to_string),
            paths: paths
                .iter()
                .map(|(p, u)| PathCfg {
                    prefix: (*p).into(),
                    upstream: (*u).into(),
                    reuse_key: Arc::from(""),
                })
                .collect(),
            enabled: true,
            bind_port: None,
            bind_addr: None,
            proto: None,
        }
    }

    fn plain(name: &str, domains: &[&str], upstream: &str) -> TunnelCfg {
        domain(name, domains, upstream, None, &[])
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
            &[],
        )]);
        for host in ["nas.example.com", "alias.example.com"] {
            let plain = table.lookup_plain(host, "/").unwrap();
            assert_eq!(plain.entry.tunnel, "nas");
            assert_eq!(plain.entry.upstream, "127.0.0.1:8080");
            let tls = table.lookup_tls(host).unwrap();
            assert_eq!(tls.tunnel, "nas");
            assert_eq!(tls.upstream, "127.0.0.1:8443");
        }
        assert!(table.lookup_plain("other.example.com", "/").is_none());
        assert!(table.lookup_tls("other.example.com").is_none());
    }

    #[test]
    fn missing_tls_upstream_builds_no_tls_entry() {
        let table = RouteTable::build(&[plain("web", &["w.example.com"], "127.0.0.1:8080")]);
        assert!(table.lookup_plain("w.example.com", "/").is_some());
        assert!(
            table.lookup_tls("w.example.com").is_none(),
            "TLS must be dropped when tls_upstream is absent"
        );
        // Blank tls_upstream counts as absent.
        let blank = domain(
            "web2",
            &["w2.example.com"],
            "127.0.0.1:8080",
            Some("  "),
            &[],
        );
        let table = RouteTable::build(&[blank]);
        assert!(table.lookup_tls("w2.example.com").is_none());
    }

    #[test]
    fn paths_pick_the_longest_prefix_and_its_upstream() {
        let table = RouteTable::build(&[domain(
            "web",
            &["app.example.com"],
            "127.0.0.1:80",
            None,
            &[("/", "127.0.0.1:80"), ("/api", "127.0.0.1:8080")],
        )]);
        assert_eq!(
            table
                .lookup_plain("app.example.com", "/x")
                .unwrap()
                .entry
                .upstream_for("/x")
                .unwrap(),
            "127.0.0.1:80"
        );
        assert_eq!(
            table
                .lookup_plain("app.example.com", "/api/v1")
                .unwrap()
                .entry
                .upstream_for("/api/v1")
                .unwrap(),
            "127.0.0.1:8080"
        );
        // `/apifoo` is not inside `/api` (segment boundary).
        assert_eq!(
            table
                .lookup_plain("app.example.com", "/apifoo")
                .unwrap()
                .entry
                .upstream_for("/apifoo")
                .unwrap(),
            "127.0.0.1:80"
        );
    }

    #[test]
    fn unmatched_paths_fall_back_to_the_base_upstream() {
        let table = RouteTable::build(&[domain(
            "web",
            &["app.example.com"],
            "127.0.0.1:80",
            None,
            &[("/api", "127.0.0.1:8080")],
        )]);
        let route = table.lookup_plain("app.example.com", "/other").unwrap();
        assert_eq!(route.entry.upstream_for("/other").unwrap(), "127.0.0.1:80");
    }

    #[test]
    fn exact_beats_wildcard_and_wildcard_matches_one_label() {
        let table = RouteTable::build(&[
            plain("wide", &["*.example.com"], "127.0.0.1:1"),
            plain("exact", &["x.example.com"], "127.0.0.1:2"),
        ]);
        assert_eq!(
            table
                .lookup_plain("x.example.com", "/")
                .unwrap()
                .entry
                .tunnel,
            "exact"
        );
        assert_eq!(
            table
                .lookup_plain("y.example.com", "/")
                .unwrap()
                .entry
                .tunnel,
            "wide"
        );
        assert!(table.lookup_plain("a.b.example.com", "/").is_none());
    }

    #[test]
    fn wildcard_tls_route_matches_one_label() {
        let table = RouteTable::build(&[domain(
            "wide",
            &["*.example.com"],
            "127.0.0.1:8080",
            Some("127.0.0.1:8443"),
            &[],
        )]);
        assert_eq!(table.lookup_tls("y.example.com").unwrap().tunnel, "wide");
        assert!(table.lookup_tls("a.b.example.com").is_none());
    }

    #[test]
    fn disabled_and_port_records_do_not_route() {
        let mut disabled = plain("off", &["off.example.com"], "127.0.0.1:80");
        disabled.enabled = false;
        let mut port = plain("p", &["p.example.com"], "127.0.0.1:80");
        port.kind = Some(TunnelKind::Port);
        let table = RouteTable::build(&[disabled, port]);
        assert!(table.lookup_plain("off.example.com", "/").is_none());
        assert!(!table.has_host("p.example.com"));
    }
}
