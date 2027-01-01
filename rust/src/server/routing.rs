//! Domain + path routing (§2).

use std::collections::HashMap;

use crate::config::TunnelCfg;

/// A routable tunnel entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteEntry {
    pub tunnel: String,
    pub client_id: String,
    pub mode: String,
    pub path_prefix: String,
    pub local: String,
}

impl RouteEntry {
    /// SNI passthrough: end-to-end TLS, no termination at the edge.
    pub fn is_tcp(&self) -> bool {
        self.mode.eq_ignore_ascii_case("tcp")
    }

    /// Terminate TLS at the edge, then pass the bytes through untouched.
    pub fn is_https(&self) -> bool {
        self.mode.eq_ignore_ascii_case("https")
    }

    /// Terminate TLS and forward at L7 (h2/h1, XFF, path routing).
    pub fn is_http(&self) -> bool {
        self.mode.eq_ignore_ascii_case("http")
    }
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

/// `path_prefix` match on path segment boundaries: `/api` matches `/api` and
/// `/api/x` but not `/apifoo`.
fn path_matches(prefix: &str, path: &str) -> bool {
    if prefix.is_empty() || prefix == "/" {
        return true;
    }
    let p = prefix.trim_end_matches('/');
    if path == p {
        return true;
    }
    path.starts_with(p) && path.as_bytes().get(p.len()) == Some(&b'/')
}

#[derive(Debug, Default, Clone)]
pub struct RouteTable {
    exact: HashMap<String, Vec<RouteEntry>>,
    wildcard: HashMap<String, Vec<RouteEntry>>,
}

impl RouteTable {
    pub fn build(tunnels: &[TunnelCfg]) -> RouteTable {
        let mut exact: HashMap<String, Vec<RouteEntry>> = HashMap::new();
        let mut wildcard: HashMap<String, Vec<RouteEntry>> = HashMap::new();
        for t in tunnels {
            // `mode=port` tunnels own an exclusive port and never take part in
            // the 8443 SNI/Host routing table.
            if !t.enabled || t.is_port() {
                continue;
            }
            let entry = RouteEntry {
                tunnel: t.name.clone(),
                client_id: t.client_id.clone(),
                mode: t.mode.to_ascii_lowercase(),
                path_prefix: t.path_prefix.clone(),
                local: t.local.clone(),
            };
            for d in &t.domains {
                let host = normalize_host(d);
                if host.is_empty() {
                    continue;
                }
                if host.starts_with("*.") {
                    wildcard.entry(host).or_default().push(entry.clone());
                } else {
                    exact.entry(host).or_default().push(entry.clone());
                }
            }
        }
        let sort = |m: &mut HashMap<String, Vec<RouteEntry>>| {
            for list in m.values_mut() {
                // Longest path prefix first.
                list.sort_by(|a, b| b.path_prefix.len().cmp(&a.path_prefix.len()));
                list.dedup_by(|a, b| a.tunnel == b.tunnel && a.path_prefix == b.path_prefix);
            }
        };
        sort(&mut exact);
        sort(&mut wildcard);
        RouteTable { exact, wildcard }
    }

    fn best<'a>(list: &'a [RouteEntry], path: &str) -> Option<&'a RouteEntry> {
        list.iter().find(|e| {
            // `path_prefix` only applies to mode=http (§10 ruling 10).
            !e.is_http() || path_matches(&e.path_prefix, path)
        })
    }

    /// Route `(host, path)` → best tunnel. Exact domain wins over wildcards;
    /// within a domain the longest matching `path_prefix` wins.
    pub fn lookup(&self, host: &str, path: &str) -> Option<&RouteEntry> {
        let host = normalize_host(host);
        if host.is_empty() {
            return None;
        }
        if let Some(list) = self.exact.get(&host) {
            if let Some(e) = Self::best(list, path) {
                return Some(e);
            }
        }
        for cand in wildcard_candidates(&host) {
            if let Some(list) = self.wildcard.get(&cand) {
                if let Some(e) = Self::best(list, path) {
                    return Some(e);
                }
            }
        }
        None
    }

    /// All entries registered for a host (exact first, then wildcards).
    pub fn entries_for_host(&self, host: &str) -> Vec<&RouteEntry> {
        let host = normalize_host(host);
        let mut out: Vec<&RouteEntry> = Vec::new();
        if let Some(list) = self.exact.get(&host) {
            out.extend(list.iter());
        }
        for cand in wildcard_candidates(&host) {
            if let Some(list) = self.wildcard.get(&cand) {
                out.extend(list.iter());
            }
        }
        out
    }

    /// Does any tunnel claim this host?
    pub fn has_host(&self, host: &str) -> bool {
        !self.entries_for_host(host).is_empty()
    }

    pub fn is_empty(&self) -> bool {
        self.exact.is_empty() && self.wildcard.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tunnel(name: &str, mode: &str, domains: &[&str], prefix: &str) -> TunnelCfg {
        TunnelCfg {
            name: name.into(),
            client_id: "home".into(),
            mode: mode.into(),
            proto: None,
            domains: domains.iter().map(|s| s.to_string()).collect(),
            path_prefix: prefix.into(),
            local: "127.0.0.1:1".into(),
            enabled: true,
            bind_port: None,
            bind_addr: None,
        }
    }

    #[test]
    fn normalizes_hosts() {
        assert_eq!(normalize_host("App.Example.COM:8443"), "app.example.com");
        assert_eq!(normalize_host("app.example.com."), "app.example.com");
        assert_eq!(normalize_host("[::1]:8080"), "::1");
        assert_eq!(normalize_host("localhost"), "localhost");
    }

    #[test]
    fn exact_domain_and_longest_prefix() {
        let table = RouteTable::build(&[
            tunnel("root", "http", &["app.example.com"], "/"),
            tunnel("api", "http", &["app.example.com"], "/api"),
            tunnel("api2", "http", &["app.example.com"], "/api/v2"),
            tunnel("other", "http", &["other.example.com"], "/"),
        ]);
        assert_eq!(table.lookup("app.example.com", "/").unwrap().tunnel, "root");
        assert_eq!(
            table
                .lookup("APP.example.com:443", "/api/x")
                .unwrap()
                .tunnel,
            "api"
        );
        assert_eq!(
            table.lookup("app.example.com", "/api/v2/x").unwrap().tunnel,
            "api2"
        );
        assert_eq!(
            table.lookup("other.example.com", "/").unwrap().tunnel,
            "other"
        );
        assert!(table.lookup("unknown.example.com", "/").is_none());
        // segment boundary: /api does not match /apifoo
        assert_eq!(
            table.lookup("app.example.com", "/apifoo").unwrap().tunnel,
            "root"
        );
        assert_eq!(
            table.lookup("app.example.com", "/api").unwrap().tunnel,
            "api"
        );
    }

    #[test]
    fn wildcard_longest_suffix_wins() {
        let table = RouteTable::build(&[
            tunnel("wide", "http", &["*.example.com"], "/"),
            tunnel("narrow", "http", &["*.b.example.com"], "/"),
        ]);
        // wildcard matches exactly one left label: *.b.example.com wins for x.b.example.com
        assert_eq!(
            table.lookup("x.b.example.com", "/").unwrap().tunnel,
            "narrow"
        );
        // a wildcard covers exactly one left label ...
        assert_eq!(table.lookup("c.example.com", "/").unwrap().tunnel, "wide");
        // ... so two labels deep does not match *.example.com
        assert!(table.lookup("x.c.example.com", "/").is_none());
        assert!(table.lookup("deep.x.c.example.com", "/").is_none());
        // apex does not match the wildcard
        assert!(table.lookup("example.com", "/").is_none());
        // exact beats wildcard
        let table2 = RouteTable::build(&[
            tunnel("wide", "http", &["*.example.com"], "/"),
            tunnel("exact", "http", &["x.b.example.com"], "/"),
        ]);
        assert_eq!(
            table2.lookup("x.b.example.com", "/").unwrap().tunnel,
            "exact"
        );
    }

    #[test]
    fn path_prefix_only_applies_to_http_mode() {
        let table = RouteTable::build(&[
            tunnel("web", "https", &["app.example.com"], "/only"),
            tunnel("raw", "tcp", &["raw.example.com"], "/x"),
        ]);
        assert_eq!(
            table.lookup("app.example.com", "/other").unwrap().tunnel,
            "web"
        );
        assert_eq!(table.lookup("raw.example.com", "/").unwrap().tunnel, "raw");
    }

    #[test]
    fn disabled_tunnels_are_not_routed() {
        let mut t = tunnel("web", "http", &["app.example.com"], "/");
        t.enabled = false;
        let table = RouteTable::build(&[t]);
        assert!(table.lookup("app.example.com", "/").is_none());
    }

    #[test]
    fn tcp_tunnels_route_on_host_alone() {
        let table = RouteTable::build(&[tunnel("ssh", "tcp", &["ssh.example.com"], "")]);
        let e = table.lookup("ssh.example.com", "/").unwrap();
        assert_eq!(e.tunnel, "ssh");
        assert!(e.is_tcp());
        assert!(!table.entries_for_host("ssh.example.com").is_empty());
    }
}
