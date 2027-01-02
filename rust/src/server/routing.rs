//! Domain + path routing for v3 line entries (spec v3 §3, §8.1).
//!
//! A host resolves to at most one `http` side and one `https` side line. There
//! is no implicit "prefer non-tcp then fall back" rule: plaintext only ever
//! serves `side=http`, TLS only ever serves `side=https`.

use std::collections::HashMap;
use std::sync::Arc;

use crate::config::{Backend, PathCfg, Side, TunnelCfg};

/// A routable site line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteEntry {
    /// Line name (= stats/snapshot key): site name, or `<site>#https`.
    pub tunnel: String,
    pub client_id: String,
    pub side: Side,
    pub backend: Backend,
    /// Target when `paths` is empty (or when a path has no better match).
    pub local: String,
    /// Precomputed reuse-pool key for `local`: `tunnel\0local`.
    pub reuse_key: Arc<str>,
    /// L7 split (`side=http`, or `side=https backend=plain`); ignored on the
    /// TLS passthrough path.
    pub paths: Vec<PathCfg>,
    /// Public entry ports this line serves; empty = every entry port of the
    /// side (spec v3 §8.1).
    pub ports: Vec<u16>,
    /// `side=http backend=tls`: SNI override for the upstream TLS handshake.
    pub tls_sni: Option<String>,
    /// `side=http backend=tls`: verify the upstream certificate (default true).
    pub tls_verify: bool,
    /// Line produced from a legacy v2 `mode` (default-cert fallback allowed).
    pub legacy: bool,
    /// The site declares an `https` side but it cannot be served (e.g. a
    /// `backend=plain` line without a managed certificate). Such an entry is a
    /// marker only: TLS must fail instead of falling back to `default_cert` +
    /// `Host` plaintext routing.
    pub tls_unavailable: bool,
}

impl RouteEntry {
    /// TLS passthrough: never terminate, never parse HTTP. Only the `https`
    /// side can passthrough; `side=http backend=tls` is an L7 line that opens
    /// a TLS connection to the intranet.
    pub fn backend_tls(&self) -> bool {
        self.side == Side::Https && matches!(self.backend, Backend::Tls)
    }

    /// `side=http backend=tls`: L7 forwarding re-encrypted to the intranet.
    pub fn outbound_tls(&self) -> bool {
        self.side == Side::Http && matches!(self.backend, Backend::Tls)
    }

    /// Does this line split by path (L7)?
    pub fn has_paths(&self) -> bool {
        !self.paths.is_empty()
    }

    /// Is this line active on the public entry port the connection arrived on?
    /// An empty `ports` list means every entry port of the side.
    pub fn serves_port(&self, port: u16) -> bool {
        self.ports.is_empty() || self.ports.contains(&port)
    }

    /// Selected upstream and its precomputed reuse key for `path`.
    ///
    /// `paths` is sorted longest-prefix-first at build time, so the first
    /// match is the best one; no per-request String clone or `max_by_key`.
    pub fn upstream_ref(&self, path: &str) -> Option<(&str, Arc<str>)> {
        if self.paths.is_empty() {
            return Some((&self.local, self.reuse_key.clone()));
        }
        for p in &self.paths {
            if path_matches(&p.prefix, path) {
                return Some((&p.local, p.reuse_key.clone()));
            }
        }
        None
    }

    /// Target for one request: the longest matching `paths[].local`, else the
    /// entry's own `local`.
    pub fn upstream_for(&self, path: &str) -> Option<&str> {
        self.upstream_ref(path).map(|(upstream, _)| upstream)
    }
}

/// Plaintext route: the `http` line. `handle_http` selects the per-path
/// upstream (and its precomputed reuse key) from the entry itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlainRoute {
    pub entry: RouteEntry,
}

/// Both sides of one host.
#[derive(Debug, Default, Clone)]
struct SiteRoute {
    http: Option<RouteEntry>,
    https: Option<RouteEntry>,
}

#[derive(Debug, Default, Clone)]
pub struct RouteTable {
    exact: HashMap<String, SiteRoute>,
    wildcard: HashMap<String, SiteRoute>,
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
    /// Build from routable line entries. `kind=port` and disabled lines never
    /// route. `unavailable_https` lines are inserted as TLS markers (see
    /// [`RouteTable::build_full`]).
    pub fn build(tunnels: &[TunnelCfg]) -> RouteTable {
        Self::build_full(tunnels, &[])
    }

    /// Build the routing table.
    ///
    /// `unavailable_https` are site lines whose `https` side is declared but
    /// cannot be served (e.g. `backend=plain` with no managed certificate).
    /// They are kept as markers so a TLS connection for that host fails
    /// instead of falling back to `default_cert` + `Host` plaintext routing.
    pub fn build_full(tunnels: &[TunnelCfg], unavailable_https: &[TunnelCfg]) -> RouteTable {
        let mut exact: HashMap<String, SiteRoute> = HashMap::new();
        let mut wildcard: HashMap<String, SiteRoute> = HashMap::new();
        for t in tunnels {
            if !t.enabled || !t.is_site() {
                continue;
            }
            let Some(side) = t.side() else {
                continue;
            };
            let mut paths = t.paths.clone();
            paths.sort_by(|a, b| b.prefix.len().cmp(&a.prefix.len()));
            for p in &mut paths {
                p.reuse_key = Arc::from(format!("{}\u{0}{}", t.name, p.local));
            }
            let entry = RouteEntry {
                tunnel: t.name.clone(),
                client_id: t.client_id.clone(),
                side,
                backend: t.backend.unwrap_or(Backend::Plain),
                local: t.local.clone(),
                reuse_key: Arc::from(format!("{}\u{0}{}", t.name, t.local)),
                paths,
                ports: t.ports.clone(),
                tls_sni: t
                    .tls_sni
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                tls_verify: t.tls_verify.unwrap_or(true),
                legacy: t.legacy,
                tls_unavailable: false,
            };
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
                match side {
                    Side::Http => {
                        if target.http.is_none() {
                            target.http = Some(entry.clone());
                        }
                    }
                    Side::Https => match (&target.https, entry.backend_tls()) {
                        // Passthrough beats a terminate line for the same host.
                        (_, true) => target.https = Some(entry.clone()),
                        (None, false) => target.https = Some(entry.clone()),
                        (Some(_), false) => {}
                    },
                }
            }
        }
        // Declared-but-unusable https sides become markers only: never replace
        // a routable side, and TLS lookups must see them to fail closed.
        for t in unavailable_https {
            if !t.enabled || !t.is_site() || t.side() != Some(Side::Https) {
                continue;
            }
            let mut paths = t.paths.clone();
            paths.sort_by(|a, b| b.prefix.len().cmp(&a.prefix.len()));
            for p in &mut paths {
                p.reuse_key = Arc::from(format!("{}\u{0}{}", t.name, p.local));
            }
            let entry = RouteEntry {
                tunnel: t.name.clone(),
                client_id: t.client_id.clone(),
                side: Side::Https,
                backend: t.backend.unwrap_or(Backend::Plain),
                local: t.local.clone(),
                reuse_key: Arc::from(format!("{}\u{0}{}", t.name, t.local)),
                paths,
                ports: t.ports.clone(),
                tls_sni: t
                    .tls_sni
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                tls_verify: t.tls_verify.unwrap_or(true),
                legacy: t.legacy,
                tls_unavailable: true,
            };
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
                if target.https.is_none() {
                    target.https = Some(entry.clone());
                }
            }
        }
        RouteTable { exact, wildcard }
    }

    fn site_for(&self, host: &str) -> Option<&SiteRoute> {
        let host = normalize_host(host);
        if host.is_empty() {
            return None;
        }
        if let Some(site) = self.exact.get(&host) {
            return Some(site);
        }
        for cand in wildcard_candidates(&host) {
            if let Some(site) = self.wildcard.get(&cand) {
                return Some(site);
            }
        }
        None
    }

    /// Plaintext (`Host`) routing: only the `side=http` line, and only when it
    /// serves the entry port the connection arrived on (`port`).
    ///
    /// The host having only an `https` line, no line, or an `http` line bound
    /// to other ports yields `None` (404): a plaintext request is never handed
    /// to a TLS-only site or to a site that does not serve this port.
    pub fn lookup_plain(&self, host: &str, path: &str, port: u16) -> Option<PlainRoute> {
        let entry = self.site_for(host)?.http.clone()?;
        if !entry.serves_port(port) {
            return None;
        }
        // A path that matches no path entry is a 404 (never fall back to the
        // entry's default local); the same rule `handle_http` applies.
        if entry.has_paths() && entry.upstream_for(path).is_none() {
            return None;
        }
        Some(PlainRoute { entry })
    }

    /// TLS (`SNI`) routing: only the `side=https` line, and only when it serves
    /// the entry port the connection arrived on (`port`).
    ///
    /// A line bound to other ports is treated as "this host has no site on this
    /// port" (`None`): the caller falls back to `default_cert` / disconnect.
    pub fn lookup_tls(&self, host: &str, port: u16) -> Option<RouteEntry> {
        let entry = self.site_for(host)?.https.clone()?;
        if entry.serves_port(port) {
            Some(entry)
        } else {
            None
        }
    }

    /// Does any site claim this host (either side)?
    pub fn has_host(&self, host: &str) -> bool {
        self.site_for(host).is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.exact.is_empty() && self.wildcard.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Backend, Side, TunnelCfg};

    fn site(
        name: &str,
        side: Side,
        backend: Backend,
        domains: &[&str],
        local: &str,
        paths: &[(&str, &str)],
    ) -> TunnelCfg {
        TunnelCfg {
            name: name.into(),
            client_id: "home".into(),
            kind: Some(crate::config::TunnelKind::Site),
            domains: domains.iter().map(|s| s.to_string()).collect(),
            side: Some(side),
            backend: Some(backend),
            local: local.into(),
            paths: paths
                .iter()
                .map(|(p, l)| PathCfg {
                    prefix: (*p).into(),
                    local: (*l).into(),
                    reuse_key: Arc::from(""),
                })
                .collect(),
            ports: Vec::new(),
            tls_verify: None,
            tls_sni: None,
            enabled: true,
            bind_port: None,
            bind_addr: None,
            proto: None,
            mode: String::new(),
            path_prefix: String::new(),
            legacy: false,
        }
    }

    fn http(name: &str, domains: &[&str], local: &str) -> TunnelCfg {
        site(name, Side::Http, Backend::Plain, domains, local, &[])
    }
    fn https_plain(name: &str, domains: &[&str], local: &str) -> TunnelCfg {
        site(name, Side::Https, Backend::Plain, domains, local, &[])
    }
    fn https_tls(name: &str, domains: &[&str], local: &str) -> TunnelCfg {
        site(name, Side::Https, Backend::Tls, domains, local, &[])
    }

    #[test]
    fn normalizes_hosts() {
        assert_eq!(normalize_host("App.Example.COM:8443"), "app.example.com");
        assert_eq!(normalize_host("app.example.com."), "app.example.com");
        assert_eq!(normalize_host("[::1]:8080"), "::1");
        assert_eq!(normalize_host("localhost"), "localhost");
    }

    #[test]
    fn plaintext_and_tls_sides_are_disjoint() {
        let table = RouteTable::build(&[
            http("web", &["app.example.com"], "127.0.0.1:80"),
            https_tls("raw#https", &["app.example.com"], "127.0.0.1:443"),
        ]);
        // Plaintext only ever takes the http side ...
        let plain = table.lookup_plain("app.example.com", "/", 80).unwrap();
        assert_eq!(plain.entry.tunnel, "web");
        assert_eq!(plain.entry.upstream_for("/").unwrap(), "127.0.0.1:80");
        // ... and TLS only the https side.
        let tls = table.lookup_tls("app.example.com", 443).unwrap();
        assert_eq!(tls.tunnel, "raw#https");
        assert!(tls.backend_tls());
    }

    #[test]
    fn https_only_site_returns_404_for_plaintext() {
        let table = RouteTable::build(&[https_tls("raw", &["r.example.com"], "127.0.0.1:443")]);
        assert!(table.lookup_plain("r.example.com", "/", 80).is_none());
        assert!(table.lookup_tls("r.example.com", 443).is_some());
    }

    #[test]
    fn http_only_site_has_no_tls_route() {
        let table = RouteTable::build(&[http("web", &["w.example.com"], "127.0.0.1:80")]);
        assert!(table.lookup_tls("w.example.com", 443).is_none());
    }

    #[test]
    fn paths_pick_the_longest_prefix_and_its_upstream() {
        let table = RouteTable::build(&[site(
            "web",
            Side::Http,
            Backend::Plain,
            &["app.example.com"],
            "127.0.0.1:80",
            &[("/", "127.0.0.1:80"), ("/api", "127.0.0.1:8080")],
        )]);
        assert_eq!(
            table
                .lookup_plain("app.example.com", "/x", 80)
                .unwrap()
                .entry
                .upstream_for("/x")
                .unwrap(),
            "127.0.0.1:80"
        );
        assert_eq!(
            table
                .lookup_plain("app.example.com", "/api/v1", 80)
                .unwrap()
                .entry
                .upstream_for("/api/v1")
                .unwrap(),
            "127.0.0.1:8080"
        );
        // `/apifoo` is not inside `/api` (segment boundary).
        assert_eq!(
            table
                .lookup_plain("app.example.com", "/apifoo", 80)
                .unwrap()
                .entry
                .upstream_for("/apifoo")
                .unwrap(),
            "127.0.0.1:80"
        );
    }

    #[test]
    fn paths_without_match_return_none() {
        let table = RouteTable::build(&[site(
            "web",
            Side::Http,
            Backend::Plain,
            &["app.example.com"],
            "127.0.0.1:80",
            &[("/api", "127.0.0.1:8080")],
        )]);
        assert!(table
            .lookup_plain("app.example.com", "/other", 80)
            .is_none());
    }

    #[test]
    fn exact_beats_wildcard_and_wildcard_matches_one_label() {
        let table = RouteTable::build(&[
            http("wide", &["*.example.com"], "127.0.0.1:1"),
            http("exact", &["x.example.com"], "127.0.0.1:2"),
        ]);
        assert_eq!(
            table
                .lookup_plain("x.example.com", "/", 80)
                .unwrap()
                .entry
                .tunnel,
            "exact"
        );
        assert_eq!(
            table
                .lookup_plain("y.example.com", "/", 80)
                .unwrap()
                .entry
                .tunnel,
            "wide"
        );
        assert!(table.lookup_plain("a.b.example.com", "/", 80).is_none());
    }

    #[test]
    fn tls_passthrough_wins_over_terminate_for_the_same_host() {
        let table = RouteTable::build(&[
            https_plain("term#https", &["app.example.com"], "127.0.0.1:80"),
            https_tls("raw#https", &["app.example.com"], "127.0.0.1:443"),
        ]);
        assert!(table
            .lookup_tls("app.example.com", 443)
            .unwrap()
            .backend_tls());
    }

    #[test]
    fn tls_line_serves_only_its_ports() {
        let mut tls = https_tls("raw#https", &["r.example.com"], "127.0.0.1:443");
        tls.ports = vec![443];
        let table = RouteTable::build(&[tls]);
        // On 443 the line matches.
        assert_eq!(
            table.lookup_tls("r.example.com", 443).unwrap().tunnel,
            "raw#https"
        );
        // On another TLS entry port (8443) the host has no site there.
        assert!(table.lookup_tls("r.example.com", 8443).is_none());
    }

    #[test]
    fn tls_line_with_empty_ports_serves_every_entry_port() {
        let table =
            RouteTable::build(&[https_plain("web#https", &["r.example.com"], "127.0.0.1:80")]);
        for port in [443, 8443, 9443] {
            assert!(
                table.lookup_tls("r.example.com", port).is_some(),
                "empty ports must match port {port}"
            );
        }
    }

    #[test]
    fn plaintext_line_serves_only_its_ports() {
        let mut web = http("web", &["app.example.com"], "127.0.0.1:80");
        web.ports = vec![80];
        let table = RouteTable::build(&[web]);
        assert_eq!(
            table
                .lookup_plain("app.example.com", "/", 80)
                .unwrap()
                .entry
                .tunnel,
            "web"
        );
        // On 8080 the host has no plaintext site -> 404.
        assert!(table.lookup_plain("app.example.com", "/", 8080).is_none());
    }

    #[test]
    fn plaintext_line_with_empty_ports_serves_every_entry_port() {
        let table = RouteTable::build(&[http("web", &["app.example.com"], "127.0.0.1:80")]);
        for port in [80, 8080, 8888] {
            assert!(
                table.lookup_plain("app.example.com", "/", port).is_some(),
                "empty ports must match port {port}"
            );
        }
    }

    #[test]
    fn declared_https_side_without_cert_is_a_tls_fail_marker() {
        // The site has a working plaintext side and a declared https side that
        // cannot be served (e.g. no managed certificate).
        let http = http("nas", &["nas.example.com"], "127.0.0.1:80");
        let mut https = https_plain("nas#https", &["nas.example.com"], "127.0.0.1:80");
        https.ports = vec![443];
        let table = RouteTable::build_full(&[http], &[https]);
        // Plaintext still works.
        assert_eq!(
            table
                .lookup_plain("nas.example.com", "/", 80)
                .unwrap()
                .entry
                .tunnel,
            "nas"
        );
        // TLS sees a marker and must fail closed (never fall back to Host).
        let marker = table
            .lookup_tls("nas.example.com", 443)
            .expect("declared https side must be visible to TLS routing");
        assert!(marker.tls_unavailable);
        assert_eq!(marker.tunnel, "nas#https");
        // The marker respects `ports`; on another TLS entry port the host is
        // simply not declared there.
        assert!(table.lookup_tls("nas.example.com", 8443).is_none());
    }

    #[test]
    fn routable_https_side_wins_over_the_fail_marker() {
        let routable = https_tls("raw#https", &["nas.example.com"], "127.0.0.1:443");
        let mut unavailable = https_plain("nas#https", &["nas.example.com"], "127.0.0.1:80");
        unavailable.ports = vec![443];
        let table = RouteTable::build_full(&[routable], &[unavailable]);
        let entry = table.lookup_tls("nas.example.com", 443).unwrap();
        assert!(!entry.tls_unavailable);
        assert!(entry.backend_tls());
        assert_eq!(entry.tunnel, "raw#https");
    }

    #[test]
    fn disabled_and_port_lines_do_not_route() {
        let mut disabled = http("off", &["off.example.com"], "127.0.0.1:80");
        disabled.enabled = false;
        let mut port = http("p", &["p.example.com"], "127.0.0.1:80");
        port.kind = Some(crate::config::TunnelKind::Port);
        let table = RouteTable::build(&[disabled, port]);
        assert!(table.lookup_plain("off.example.com", "/", 80).is_none());
        assert!(!table.has_host("p.example.com"));
    }
}
