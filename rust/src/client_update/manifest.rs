//! Release archive manifest and version helpers.

use serde::Deserialize;

/// `manifest.json` inside a release archive (package contract shared with the
/// console uploader).
#[derive(Debug, Clone, Deserialize)]
pub struct PackageManifest {
    #[serde(default)]
    pub package: String,
    pub kind: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ManifestArtifact {
    pub name: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ManifestDocker {
    #[serde(default)]
    pub server_image: String,
    #[serde(default)]
    pub client_image: String,
    #[serde(default)]
    pub tag: String,
}

/// Target platform id, e.g. `linux-x86_64`. `None` when this build's triple
/// has no manifest id (the package `target` check is then skipped).
pub fn local_target_id() -> Option<String> {
    // Must match Go `localTriples` (go/internal/updater/local.go).
    let id = if cfg!(target_os = "linux") {
        if cfg!(target_arch = "x86_64") {
            "linux-x86_64"
        } else if cfg!(target_arch = "aarch64") {
            "linux-aarch64"
        } else if cfg!(target_arch = "x86") {
            "linux-i686"
        } else if cfg!(target_arch = "arm") {
            "linux-armv7"
        } else {
            return None;
        }
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "x86_64") {
            "darwin-x86_64"
        } else if cfg!(target_arch = "aarch64") {
            "darwin-aarch64"
        } else {
            return None;
        }
    } else if cfg!(target_os = "windows") {
        if cfg!(target_arch = "x86_64") {
            "windows-x86_64"
        } else if cfg!(target_arch = "aarch64") {
            "windows-aarch64"
        } else {
            return None;
        }
    } else {
        return None;
    };
    Some(id.to_string())
}

/// Target platform id with a stable fallback.
pub fn target_id() -> String {
    local_target_id().unwrap_or_else(|| "unknown-unknown".to_string())
}

/// Compare `vX.Y.Z` versions (an optional leading `v` is allowed). Returns
/// `true` when `latest` is strictly newer than `current`.
pub fn is_newer(latest: &str, current: &str) -> bool {
    let parse = |s: &str| -> Option<Vec<u64>> {
        let s = s.trim().trim_start_matches('v');
        let mut parts = Vec::new();
        for p in s.split('.') {
            parts.push(p.parse::<u64>().ok()?);
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts)
        }
    };
    match (parse(latest), parse(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CLIENT_VERSION;

    #[test]
    fn version_comparison_only_moves_forward() {
        assert!(is_newer("v1.2.3", "1.2.2"));
        assert!(is_newer("1.2.3", "1.2.2"));
        assert!(is_newer("v2.0.0", "1.99.99"));
        assert!(!is_newer("v1.2.3", "1.2.3"), "same version is not newer");
        assert!(
            !is_newer("v1.2.2", "1.2.3"),
            "an older release must not downgrade"
        );
        assert!(!is_newer("garbage", "1.2.3"), "unparseable never wins");
    }

    /// The directive gate compares the pushed version against
    /// [`CLIENT_VERSION`], so a release build that injects
    /// `PIERCE_CLIENT_VERSION` / legacy `PIERCE_VERSION` must not keep
    /// "upgrading" to the release it already runs.
    #[test]
    fn version_compares_against_the_injected_version() {
        match option_env!("PIERCE_CLIENT_VERSION") {
            Some(v) => assert_eq!(CLIENT_VERSION, v, "PIERCE_CLIENT_VERSION wins"),
            None => match option_env!("PIERCE_VERSION") {
                Some(v) => assert_eq!(CLIENT_VERSION, v, "legacy PIERCE_VERSION"),
                None => assert_eq!(CLIENT_VERSION, env!("CARGO_PKG_VERSION")),
            },
        }
        assert!(
            is_newer("v99.0.0", CLIENT_VERSION),
            "newer release still wins"
        );
        assert!(
            !is_newer(CLIENT_VERSION, CLIENT_VERSION),
            "never newer than itself"
        );
        let same = format!("v{}", CLIENT_VERSION.trim_start_matches('v'));
        assert!(
            !is_newer(&same, CLIENT_VERSION),
            "same tag with or without 'v'"
        );
        if is_newer(CLIENT_VERSION, "v0.0.1") {
            assert!(
                !is_newer("v0.0.1", CLIENT_VERSION),
                "an older release must not downgrade"
            );
        }
    }
    #[test]
    fn directive_version_gating_only_moves_forward() {
        // The gate the data plane uses before queueing a directive.
        assert!(
            !is_newer(&format!("v{CLIENT_VERSION}"), CLIENT_VERSION),
            "same version"
        );
        assert!(
            !is_newer("v0.0.1", CLIENT_VERSION),
            "an older release never installs"
        );
        assert!(is_newer("v99.0.0", CLIENT_VERSION), "a newer release does");
    }
}
