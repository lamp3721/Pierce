//! Client TOML configuration: parsing, rendering and default-file creation.

use std::path::Path;

use anyhow::Context as _;
use anyhow::{anyhow, bail, Result};
use serde::Deserialize;

/// `pierce-client --config <toml>` (§5).
#[derive(Debug, Clone, Deserialize)]
pub struct ClientFileConfig {
    pub server: String,
    pub client_id: String,
    #[serde(default)]
    pub token: String,
    /// Handshake authentication: `hmac` (v2 challenge/response, default) or
    /// `token` (v1 plaintext token; requires `allow_plain_token` on the server).
    #[serde(default = "default_auth")]
    pub auth: String,
    /// Connect to `server` over TLS with ALPN `pierce/1` (same-port entry).
    #[serde(default)]
    pub tls: bool,
    /// Optional PEM file to verify the server certificate. Without it the
    /// certificate is not verified (self-signed by default, §2).
    #[serde(default)]
    pub ca_file: Option<String>,
    /// Idle pool target.
    #[serde(default)]
    pub pool: Option<u32>,
    #[serde(default)]
    pub pool_max: Option<u32>,
    /// Force bound direct mode even with more than one tunnel configured.
    #[serde(default)]
    pub direct: Option<bool>,
    /// How many previous binaries to keep as `.bak0`, `.bak1`, … (default 1)
    /// when installing a server-pushed update.
    #[serde(default = "default_update_keep_backups")]
    pub update_keep_backups: usize,
    #[serde(default)]
    pub tunnels: Vec<ClientTunnelCfg>,
}

fn default_auth() -> String {
    "hmac".to_string()
}

fn default_update_keep_backups() -> usize {
    1
}

#[derive(Debug, Clone, Deserialize)]
pub struct ClientTunnelCfg {
    pub name: String,
    /// `http` | `https` | `tcp` | `port` (defaults to `https`).
    #[serde(default = "default_mode")]
    pub mode: String,
    /// `mode=port` transport: `tcp` (default) or `udp`.
    #[serde(default)]
    pub proto: String,
    /// Local target: `host:port` (TCP/UDP) or a unix socket path
    /// (`unix:/path.sock`, or a bare/relative socket path).
    pub local: String,
}

fn default_mode() -> String {
    "https".to_string()
}

pub fn parse_client_config(toml_str: &str) -> Result<ClientFileConfig> {
    let cfg: ClientFileConfig = toml::from_str(toml_str)?;
    if cfg.server.is_empty() {
        bail!("config: `server` is required");
    }
    if cfg.client_id.is_empty() {
        bail!("config: `client_id` is required");
    }
    if !cfg.auth.eq_ignore_ascii_case("hmac") && !cfg.auth.eq_ignore_ascii_case("token") {
        bail!("config: `auth` must be \"hmac\" or \"token\"");
    }
    Ok(cfg)
}

/// Parse a client TOML without the bootstrap checks.
///
/// An auto-generated `client.toml` starts with empty `server` / `client_id`:
/// the local WebUI is where the user fills them in. Reading such a file must
/// succeed (so the WebUI can show it and the next save can rewrite it); the
/// serving path is what refuses to run with an empty bootstrap.
pub fn parse_client_file(toml_str: &str) -> Result<ClientFileConfig> {
    Ok(toml::from_str(toml_str)?)
}

pub fn load_client_config(path: &str) -> Result<ClientFileConfig> {
    let text =
        std::fs::read_to_string(path).map_err(|e| anyhow!("cannot read config {path}: {e}"))?;
    parse_client_file(&text)
}

/// Default `client.toml` written on first start.
///
/// Everything the WebUI cannot edit for you lives here with a comment: the
/// bootstrap stays empty (the browser fills it in) and client updates are
/// pushed by the server.
pub const DEFAULT_CLIENT_TOML: &str = r#"# Pierce 客户端配置（首次启动自动生成；已存在则不会被覆盖）
#
# 默认 client.toml 放在 pierce-client 可执行文件同目录（与当前工作目录无关）；
# 不带 --config 时在此生成这份文件，已存在就一字不改，可放心反复重启。
#
# 接入方式看端口：填服务端隧道端口（默认 5000）→ tls = false；
# 填网关端口（和浏览器共用）→ tls = true，走 ALPN pierce/1。
# 隧道、连接池等运行配置由服务端控制台下发并写回本文件，这里只填接入信息。

server    = ""                  # 例如 "1.2.3.4:5000"
client_id = ""                  # 控制台「客户端」页新建后得到的 id
token     = ""                  # 控制台里生成的一次性 token
auth      = "hmac"              # hmac（挑战应答，默认）/ token（v1 明文 token）
tls       = false               # true 时用 TLS（ALPN pierce/1）连接 server
# ca_file = "/path/ca.pem"      # 可选：校验服务端证书；留空则不校验（适配自签）
pool      = 32                  # 预建的空闲连接数
pool_max  = 128                 # 连接数上限

# ---- 更新（可选）----
# 客户端不再主动拉取清单；更新由服务端控制台下发，客户端收到指令后下载并安装。
update_keep_backups = 1         # 替换后保留几份旧二进制（.bak0…）
"#;

/// Write a commented default `client.toml` when `path` does not exist.
///
/// Never overwrites an existing file, so a running client (and its WebUI) keeps
/// its own settings across restarts. Returns whether a file was created.
pub fn ensure_config_file(path: &Path) -> Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create config dir {}", parent.display()))?;
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    // `create_new` keeps a file that appeared meanwhile (another instance, a
    // config mount) intact: the loop is idempotent and never clobbers.
    let mut f = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => {
            return Err(anyhow!("create config {}: {e}", path.display()));
        }
    };
    use std::io::Write;
    f.write_all(DEFAULT_CLIENT_TOML.as_bytes())
        .with_context(|| format!("write config {}", path.display()))?;
    f.sync_all()
        .with_context(|| format!("fsync config {}", path.display()))?;
    Ok(true)
}

/// Render a client config back to TOML (used by the local WebUI when saving).
pub fn render_client_toml(cfg: &ClientFileConfig) -> String {
    fn q(s: &str) -> String {
        toml::Value::String(s.to_string()).to_string()
    }
    let mut out = String::new();
    out.push_str("# Managed by pierce-client: bootstrap edited in the local WebUI,\n# tunnels / pool pushed by the server console. Hot-reloaded on change.\n");
    out.push_str(&format!("server    = {}\n", q(&cfg.server)));
    out.push_str(&format!("client_id = {}\n", q(&cfg.client_id)));
    out.push_str(&format!("token     = {}\n", q(&cfg.token)));
    out.push_str(&format!("auth      = {}\n", q(&cfg.auth)));
    out.push_str(&format!("tls       = {}\n", cfg.tls));
    if let Some(ca) = &cfg.ca_file {
        out.push_str(&format!("ca_file   = {}\n", q(ca)));
    }
    if let Some(p) = cfg.pool {
        out.push_str(&format!("pool      = {p}\n"));
    }
    if let Some(p) = cfg.pool_max {
        out.push_str(&format!("pool_max  = {p}\n"));
    }
    if let Some(d) = cfg.direct {
        out.push_str(&format!("direct    = {d}\n"));
    }
    out.push_str(&format!(
        "update_keep_backups = {}\n",
        cfg.update_keep_backups
    ));
    for t in &cfg.tunnels {
        out.push_str(&format!(
            "\n[[tunnels]]\nname  = {}\nmode  = {}\nlocal = {}\n",
            q(&t.name),
            q(&t.mode),
            q(&t.local)
        ));
        if !t.proto.is_empty() && t.proto != "tcp" {
            out.push_str(&format!("proto = {}\n", q(&t.proto)));
        }
    }
    out
}

impl ClientFileConfig {
    /// Host part of `server` (used as the TLS server name).
    pub(super) fn server_host(&self) -> String {
        let s = self.server.rsplit(']').next().unwrap_or(&self.server);
        match s.rsplit_once(':') {
            Some((host, _)) => host.trim_matches(|c| c == '[' || c == ']').to_string(),
            None => s.trim_matches(|c| c == '[' || c == ']').to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::temp_dir;

    #[test]
    fn parses_contract_client_toml() {
        let toml_str = r#"
server    = "127.0.0.1:7000"
client_id = "home"
token     = "abc"
pool      = 32
pool_max  = 128

[[tunnels]]
name  = "web1"
mode  = "https"
local = "127.0.0.1:8080"
"#;
        let cfg = parse_client_config(toml_str).unwrap();
        assert_eq!(cfg.server, "127.0.0.1:7000");
        assert_eq!(cfg.client_id, "home");
        assert_eq!(cfg.pool, Some(32));
        assert_eq!(cfg.pool_max, Some(128));
        assert!(!cfg.tls);
        assert_eq!(cfg.tunnels.len(), 1);
        assert_eq!(cfg.tunnels[0].mode, "https");
        assert_eq!(cfg.tunnels[0].local, "127.0.0.1:8080");
    }

    #[test]
    fn parses_tls_and_ca_options() {
        let cfg = parse_client_config(
            "server = \"gw.example.com:18443\"\nclient_id = \"home\"\ntls = true\nca_file = \"/etc/ca.pem\"\n",
        )
        .unwrap();
        assert!(cfg.tls);
        assert_eq!(cfg.ca_file.as_deref(), Some("/etc/ca.pem"));
        assert_eq!(cfg.server_host(), "gw.example.com");
        let cfg2 =
            parse_client_config("server = \"127.0.0.1:7000\"\nclient_id = \"home\"\n").unwrap();
        assert_eq!(cfg2.server_host(), "127.0.0.1");
    }
    #[test]
    fn missing_server_is_an_error() {
        assert!(parse_client_config("client_id = \"home\"").is_err());
    }

    #[test]
    fn legacy_client_toml_tunnels_with_mode_still_parse() {
        // The only real reason the data plane still understands v2 `mode`:
        // hand-written / old `client.toml` files must keep loading.
        let cfg = parse_client_config(
            "server = \"127.0.0.1:5000\"\nclient_id = \"home\"\n\n[[tunnels]]\nname = \"web1\"\nmode = \"https\"\nlocal = \"127.0.0.1:80\"\n",
        )
        .unwrap();
        assert_eq!(cfg.tunnels.len(), 1);
        assert_eq!(cfg.tunnels[0].name, "web1");
        assert_eq!(cfg.tunnels[0].mode, "https");
        assert_eq!(cfg.tunnels[0].local, "127.0.0.1:80");
    }
    #[test]
    fn ensure_config_file_writes_a_parseable_default() {
        let dir = temp_dir("new");
        let path = dir.join("client.toml");
        assert!(
            ensure_config_file(&path).expect("write default"),
            "a missing file must be created"
        );
        assert!(path.exists());

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("更新由服务端控制台下发"),
            "template explains server-driven updates: {text}"
        );
        assert!(
            !text.contains("update_url") && !text.contains("update_interval_sec"),
            "self-check keys must be gone: {text}"
        );

        // Exactly the call the binary makes: the generated file must load.
        let cfg = load_client_config(&path.to_string_lossy()).expect("default file parses");
        assert_eq!(cfg.server, "");
        assert_eq!(cfg.client_id, "");
        assert_eq!(cfg.token, "");
        assert!(!cfg.tls);
        assert_eq!(cfg.pool, Some(32));
        assert_eq!(cfg.pool_max, Some(128));
        assert_eq!(cfg.update_keep_backups, 1);
        assert!(cfg.tunnels.is_empty());

        // The bootstrap check still rejects it, so the client never dials "".
        assert!(parse_client_config(&text).is_err());

        // Idempotent: a second call neither recreates nor rewrites.
        assert!(!ensure_config_file(&path).expect("second call"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_config_file_never_overwrites_an_existing_file() {
        let dir = temp_dir("keep");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("client.toml");
        let custom = "server = \"10.0.0.1:7000\"
client_id = \"home\"
token = \"secret\"
";
        std::fs::write(&path, custom).unwrap();

        assert!(!ensure_config_file(&path).expect("existing file is left alone"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), custom);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_config_file_creates_missing_parent_directories() {
        let dir = temp_dir("nested");
        let path = dir.join("a").join("b").join("client.toml");
        assert!(ensure_config_file(&path).expect("nested create"));
        assert!(path.exists());
        assert!(load_client_config(&path.to_string_lossy()).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[cfg(unix)]
    #[test]
    fn legacy_self_update_keys_are_ignored() {
        // Old client.toml files may still carry the removed self-check keys.
        let cfg = parse_client_config(
            "server = \"127.0.0.1:5000\"\nclient_id = \"home\"\n\
             update_url = \"https://example.test/manifest.json\"\n\
             update_interval_sec = 60\nupdate_timeout_sec = 30\n\
             update_keep_backups = 3\n",
        )
        .expect("legacy keys must be ignored");
        assert_eq!(cfg.server, "127.0.0.1:5000");
        assert_eq!(cfg.update_keep_backups, 3);
    }

    #[test]
    fn ensure_config_file_is_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("mode");
        let path = dir.join("client.toml");
        assert!(ensure_config_file(&path).unwrap());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the config carries the token");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
