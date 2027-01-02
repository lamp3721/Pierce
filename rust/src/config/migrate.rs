//! Legacy site/line wire-format migration into the two primitives.

use std::collections::HashMap;
use std::sync::Arc;

use serde::Deserialize;

use super::{default_true, deserialize_port_proto, PathCfg, PortProto, TunnelCfg, TunnelKind};

// ---------------------------------------------------------------------------
// Wire compatibility + one-time migration of legacy site/line input.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
struct PathCfgRaw {
    #[serde(default)]
    prefix: String,
    #[serde(default)]
    upstream: Option<String>,
    #[serde(default)]
    local: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum LegacySide {
    Http,
    Https,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum LegacyBackend {
    Plain,
    Tls,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct TunnelCfgRaw {
    #[serde(default)]
    name: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    domains: Vec<String>,
    #[serde(default)]
    upstream: Option<String>,
    #[serde(default)]
    local: Option<String>,
    #[serde(default)]
    tls_upstream: Option<String>,
    #[serde(default)]
    paths: Vec<PathCfgRaw>,
    // --- legacy v3 line fields (migrated below; never kept) ---
    #[serde(default)]
    side: Option<LegacySide>,
    #[serde(default)]
    backend: Option<LegacyBackend>,
    #[serde(default)]
    tls_verify: Option<bool>,
    #[serde(default)]
    tls_sni: Option<String>,
    #[serde(default)]
    ports: Option<serde_json::Value>,
    // --- current fields ---
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    bind_port: Option<u16>,
    #[serde(default)]
    bind_addr: Option<String>,
    #[serde(default, deserialize_with = "deserialize_port_proto")]
    proto: Option<PortProto>,
    // --- legacy v2 mode fields ---
    #[serde(default)]
    mode: String,
    #[serde(default)]
    path_prefix: String,
}

impl TunnelCfgRaw {
    fn convert_paths(paths: Vec<PathCfgRaw>) -> Vec<PathCfg> {
        paths
            .into_iter()
            .map(|p| PathCfg {
                prefix: p.prefix,
                upstream: p.upstream.or(p.local).unwrap_or_default(),
                reuse_key: Arc::from(""),
            })
            .collect()
    }

    fn warn_removed_fields(&self, action: &str) {
        if self.tls_verify.is_some() || self.tls_sni.is_some() {
            tracing::warn!(
                tunnel = %self.name,
                action,
                "tls_verify/tls_sni were removed and are ignored"
            );
        }
        if self.ports.is_some() {
            tracing::warn!(
                tunnel = %self.name,
                action,
                "ports entry filtering was removed and is ignored"
            );
        }
    }
}

struct LegacyGroup {
    base: String,
    client_id: String,
    http: Option<TunnelCfgRaw>,
    https: Option<TunnelCfgRaw>,
}

fn merge_domains(primary: &[String], extra: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for d in primary.iter().chain(extra.iter()) {
        if !out.iter().any(|x: &String| x.eq_ignore_ascii_case(d)) {
            out.push(d.clone());
        }
    }
    out
}

fn finalize_legacy_group(g: &LegacyGroup) -> TunnelCfg {
    let base = g.base.clone();
    let client_id = g.client_id.clone();
    match (&g.http, &g.https) {
        (Some(h), Some(s)) => {
            h.warn_removed_fields("http");
            if h.backend == Some(LegacyBackend::Tls) {
                tracing::warn!(
                    tunnel = %base,
                    "outbound TLS re-encryption was removed; the plaintext route forwards to the configured upstream"
                );
            }
            let upstream = h.upstream.clone().or(h.local.clone()).unwrap_or_default();
            let paths = TunnelCfgRaw::convert_paths(h.paths.clone());
            let domains = merge_domains(&h.domains, &s.domains);
            let mut rec = TunnelCfg {
                name: base.clone(),
                client_id,
                kind: Some(TunnelKind::Domain),
                domains,
                upstream,
                tls_upstream: None,
                paths,
                enabled: h.enabled,
                bind_port: None,
                bind_addr: None,
                proto: None,
            };
            match s.backend.unwrap_or(LegacyBackend::Plain) {
                LegacyBackend::Tls => {
                    s.warn_removed_fields("https");
                    let tu = s.upstream.clone().or(s.local.clone()).unwrap_or_default();
                    rec.tls_upstream = Some(tu.clone()).filter(|t| !t.trim().is_empty());
                    tracing::warn!(
                        tunnel = %base,
                        tls_upstream = %tu,
                        "migrated legacy https backend=tls side to tls_upstream"
                    );
                }
                LegacyBackend::Plain => {
                    tracing::warn!(
                        tunnel = %base,
                        "dropped legacy https termination side (backend=plain); use tls_upstream or a port mapping for HTTPS"
                    );
                }
            }
            tracing::warn!(tunnel = %base, "migrated legacy http+https site to one domain record");
            rec
        }
        (Some(h), None) => {
            h.warn_removed_fields("http");
            if h.backend == Some(LegacyBackend::Tls) {
                tracing::warn!(
                    tunnel = %base,
                    "outbound TLS re-encryption was removed; the plaintext route forwards to the configured upstream"
                );
            }
            let upstream = h.upstream.clone().or(h.local.clone()).unwrap_or_default();
            let paths = TunnelCfgRaw::convert_paths(h.paths.clone());
            tracing::warn!(tunnel = %base, "migrated legacy http side to domain record");
            TunnelCfg {
                name: base,
                client_id,
                kind: Some(TunnelKind::Domain),
                domains: h.domains.clone(),
                upstream,
                tls_upstream: None,
                paths,
                enabled: h.enabled,
                bind_port: None,
                bind_addr: None,
                proto: None,
            }
        }
        (None, Some(s)) => match s.backend.unwrap_or(LegacyBackend::Plain) {
            LegacyBackend::Tls => {
                s.warn_removed_fields("https");
                let tu = s.upstream.clone().or(s.local.clone()).unwrap_or_default();
                tracing::warn!(
                    tunnel = %base,
                    tls_upstream = %tu,
                    "migrated legacy https backend=tls site to domain record with tls_upstream"
                );
                TunnelCfg {
                    name: base,
                    client_id,
                    kind: Some(TunnelKind::Domain),
                    domains: s.domains.clone(),
                    upstream: tu.clone(),
                    tls_upstream: Some(tu).filter(|t| !t.trim().is_empty()),
                    paths: Vec::new(),
                    enabled: s.enabled,
                    bind_port: None,
                    bind_addr: None,
                    proto: None,
                }
            }
            LegacyBackend::Plain => {
                tracing::warn!(
                    tunnel = %base,
                    "disabled legacy https-only site: TLS termination was removed; enable TLS in the intranet service and configure tls_upstream, or use a port mapping"
                );
                let upstream = s.upstream.clone().or(s.local.clone()).unwrap_or_default();
                TunnelCfg {
                    name: base,
                    client_id,
                    kind: Some(TunnelKind::Domain),
                    domains: s.domains.clone(),
                    upstream,
                    tls_upstream: None,
                    paths: TunnelCfgRaw::convert_paths(s.paths.clone()),
                    enabled: false,
                    bind_port: None,
                    bind_addr: None,
                    proto: None,
                }
            }
        },
        (None, None) => unreachable!("legacy group always has at least one side"),
    }
}

/// Convert legacy site lines / v2 `mode` records into the two primitives.
///
/// Idempotent: records already in the `kind=domain`/`kind=port` shape pass
/// through unchanged. Every legacy line logs what happened to it.
pub(super) fn migrate_tunnels(raws: Vec<TunnelCfgRaw>) -> Vec<TunnelCfg> {
    enum Item {
        Direct(TunnelCfg),
        Group(usize),
    }
    let mut items: Vec<Item> = Vec::new();
    let mut groups: Vec<LegacyGroup> = Vec::new();
    let mut index: HashMap<(String, String), usize> = HashMap::new();

    for raw in raws {
        let kind = raw.kind.as_deref().map(|s| s.trim().to_ascii_lowercase());
        let mode = raw.mode.trim().to_ascii_lowercase();

        // Port mapping: unchanged primitive (accepts legacy `mode=port`).
        if kind.as_deref() == Some("port") || (kind.is_none() && mode == "port") {
            if !raw.mode.is_empty() {
                tracing::warn!(tunnel = %raw.name, "migrated legacy mode=port record to kind=port");
            }
            raw.warn_removed_fields("port");
            let upstream = raw
                .upstream
                .clone()
                .or(raw.local.clone())
                .unwrap_or_default();
            items.push(Item::Direct(TunnelCfg {
                name: raw.name.clone(),
                client_id: raw.client_id.clone(),
                kind: Some(TunnelKind::Port),
                domains: Vec::new(),
                upstream,
                tls_upstream: None,
                paths: Vec::new(),
                enabled: raw.enabled,
                bind_port: raw.bind_port,
                bind_addr: raw.bind_addr.clone(),
                proto: raw.proto,
            }));
            continue;
        }

        let legacy_site = kind.as_deref() == Some("site")
            || raw.side.is_some()
            || raw.backend.is_some()
            || (kind.is_none() && matches!(mode.as_str(), "http" | "https" | "tcp"));
        if !legacy_site {
            // New domain record (or invalid missing kind; validation reports it).
            if kind.as_deref() == Some("domain") {
                raw.warn_removed_fields("domain");
            }
            let upstream = raw
                .upstream
                .clone()
                .or(raw.local.clone())
                .unwrap_or_default();
            let paths = TunnelCfgRaw::convert_paths(raw.paths.clone());
            let tls_upstream = raw
                .tls_upstream
                .clone()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            items.push(Item::Direct(TunnelCfg {
                name: raw.name.clone(),
                client_id: raw.client_id.clone(),
                kind: if kind.as_deref() == Some("domain") {
                    Some(TunnelKind::Domain)
                } else {
                    None
                },
                domains: raw.domains.clone(),
                upstream,
                tls_upstream,
                paths,
                enabled: raw.enabled,
                bind_port: raw.bind_port,
                bind_addr: raw.bind_addr.clone(),
                proto: raw.proto,
            }));
            continue;
        }

        // Legacy site line: normalize v2 `mode` into side/backend first.
        let mut raw = raw;
        if raw.side.is_none() {
            match mode.as_str() {
                "http" => {
                    raw.side = Some(LegacySide::Http);
                    raw.backend = Some(LegacyBackend::Plain);
                    if raw.paths.is_empty() && !raw.path_prefix.is_empty() && raw.path_prefix != "/"
                    {
                        raw.paths.push(PathCfgRaw {
                            prefix: raw.path_prefix.clone(),
                            upstream: raw.local.clone(),
                            local: None,
                        });
                    }
                }
                "https" => {
                    // v2 https served plaintext + TLS termination; only the
                    // plaintext route survives (TLS termination is removed).
                    tracing::warn!(
                        tunnel = %raw.name,
                        "migrated legacy mode=https site to plaintext domain route; TLS termination removed"
                    );
                    raw.side = Some(LegacySide::Http);
                    raw.backend = Some(LegacyBackend::Plain);
                    if raw.paths.is_empty() && !raw.path_prefix.is_empty() && raw.path_prefix != "/"
                    {
                        raw.paths.push(PathCfgRaw {
                            prefix: raw.path_prefix.clone(),
                            upstream: raw.local.clone(),
                            local: None,
                        });
                    }
                }
                "tcp" => {
                    raw.side = Some(LegacySide::Https);
                    raw.backend = Some(LegacyBackend::Tls);
                }
                _ => {}
            }
        }
        let Some(side) = raw.side else {
            tracing::warn!(tunnel = %raw.name, "legacy site line has no side; leaving it invalid");
            items.push(Item::Direct(TunnelCfg {
                name: raw.name.clone(),
                client_id: raw.client_id.clone(),
                kind: None,
                domains: raw.domains.clone(),
                upstream: raw
                    .upstream
                    .clone()
                    .or(raw.local.clone())
                    .unwrap_or_default(),
                tls_upstream: None,
                paths: TunnelCfgRaw::convert_paths(raw.paths.clone()),
                enabled: raw.enabled,
                bind_port: None,
                bind_addr: None,
                proto: None,
            }));
            continue;
        };
        let base = if side == LegacySide::Https {
            raw.name
                .strip_suffix("#https")
                .unwrap_or(&raw.name)
                .to_string()
        } else {
            raw.name.clone()
        };
        let key = (raw.client_id.clone(), base.clone());
        let gi = match index.get(&key) {
            Some(&i) => i,
            None => {
                let i = groups.len();
                groups.push(LegacyGroup {
                    base,
                    client_id: raw.client_id.clone(),
                    http: None,
                    https: None,
                });
                index.insert(key, i);
                items.push(Item::Group(i));
                i
            }
        };
        let group = &mut groups[gi];
        match side {
            LegacySide::Http => {
                if group.http.is_none() {
                    group.http = Some(raw);
                } else {
                    tracing::warn!(
                        tunnel = %group.base,
                        "duplicate legacy http side; dropping extra line"
                    );
                }
            }
            LegacySide::Https => {
                if group.https.is_none() {
                    group.https = Some(raw);
                } else {
                    tracing::warn!(
                        tunnel = %group.base,
                        "duplicate legacy https side; dropping extra line"
                    );
                }
            }
        }
    }

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Item::Direct(t) => out.push(t),
            Item::Group(gi) => out.push(finalize_legacy_group(&groups[gi])),
        }
    }
    out
}
