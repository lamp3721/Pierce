package supervisor

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"

	"pierce/pierced/internal/config"
	"pierce/pierced/internal/store"
)

// BuildConfig assembles the complete ServerConfig from SQLite and ensures
// certificate PEM files exist under data_dir/certs/.
func BuildConfig(st *store.Store, cfg *config.Config) (ServerConfig, error) {
	dataDir := st.DataDir()
	certDir := filepath.Join(dataDir, "certs")
	if err := os.MkdirAll(certDir, 0o755); err != nil {
		return ServerConfig{}, fmt.Errorf("create certs dir: %w", err)
	}

	poolTarget := cfg.PoolTarget
	if poolTarget <= 0 {
		poolTarget = 32
	}
	poolLow := cfg.PoolLow
	if poolLow < 0 {
		poolLow = 8
	}
	poolMax := cfg.PoolMax
	if poolMax <= 0 {
		poolMax = 128
	}
	httpIdle := cfg.HTTPIdlePerTunnel
	if httpIdle <= 0 {
		httpIdle = 32
	}
	heartbeat := cfg.HeartbeatSec
	if heartbeat <= 0 {
		heartbeat = 15
	}
	tunnelListen := config.NormalizeEntryList(cfg.TunnelListen)
	if len(tunnelListen) == 0 {
		tunnelListen = append([]string(nil), config.DefaultTunnelListen...)
	}
	publicListen := config.NormalizeEntryList(cfg.PublicListen)
	defaults := store.RuntimeSettings{
		TunnelListen:      tunnelListen,
		PublicListen:      publicListen,
		PoolTarget:        poolTarget,
		PoolLow:           poolLow,
		PoolMax:           poolMax,
		HTTPIdlePerTunnel: httpIdle,
		PortRange:         cfg.PortRange,
		HeartbeatSec:      heartbeat,
	}
	rs, err := st.EffectiveSettings(defaults)
	if err != nil {
		return ServerConfig{}, fmt.Errorf("resolve settings: %w", err)
	}
	tunnelEntries := config.NormalizeEntryList(rs.TunnelListen)
	if len(tunnelEntries) == 0 {
		tunnelEntries = append([]string(nil), config.DefaultTunnelListen...)
	}
	publicEntries := config.NormalizeEntryList(rs.PublicListen)

	sc := ServerConfig{
		TunnelListen:      tunnelEntries,
		PublicListen:      publicEntries,
		PoolTarget:        rs.PoolTarget,
		PoolLow:           rs.PoolLow,
		PoolMax:           rs.PoolMax,
		HTTPIdlePerTunnel: rs.HTTPIdlePerTunnel,
		PortRange:         rs.PortRange,
		HeartbeatSec:      rs.HeartbeatSec,
		DefaultCert:       nil,
		Certs:             make([]CertConfig, 0),
		Clients:           make([]ClientCred, 0),
		Tunnels:           make([]TunnelCfg, 0),
	}

	certRecs, err := st.ListCerts()
	if err != nil {
		return ServerConfig{}, fmt.Errorf("list certs: %w", err)
	}
	for _, c := range certRecs {
		certFile := filepath.Join(certDir, c.ID+".crt")
		keyFile := filepath.Join(certDir, c.ID+".key")
		if err := ensureFile(certFile, []byte(c.CertPEM), 0o644); err != nil {
			return ServerConfig{}, fmt.Errorf("write cert file: %w", err)
		}
		if err := ensureFile(keyFile, []byte(c.KeyPEM), 0o600); err != nil {
			return ServerConfig{}, fmt.Errorf("write key file: %w", err)
		}
		cc := CertConfig{Domain: c.Domain, CertFile: certFile, KeyFile: keyFile}
		sc.Certs = append(sc.Certs, cc)
		// A cert with domain "*" acts as the default certificate.
		if c.Domain == "*" {
			def := cc
			def.Domain = ""
			sc.DefaultCert = &def
		}
	}

	clients, err := st.ListClients()
	if err != nil {
		return ServerConfig{}, fmt.Errorf("list clients: %w", err)
	}
	for _, c := range clients {
		sc.Clients = append(sc.Clients, ClientCred{
			ID:         c.ID,
			Token:      c.Token,
			PoolTarget: c.PoolTarget,
			PoolMax:    c.PoolMax,
			Direct:     c.Direct,
		})
	}

	tunnels, err := st.ListTunnels()
	if err != nil {
		return ServerConfig{}, fmt.Errorf("list tunnels: %w", err)
	}
	for _, t := range tunnels {
		if t.IsPort() {
			tc := TunnelCfg{
				Kind:     store.TunnelKindPort,
				Name:     t.Name,
				ClientID: t.ClientID,
				Enabled:  t.Enabled,
				Local:    t.Upstream,
			}
			if t.BindPort != nil {
				v := *t.BindPort
				tc.BindPort = &v
			}
			tc.BindAddr = t.BindAddr
			tc.Proto = strings.TrimSpace(t.Proto)
			if tc.Proto == "" {
				tc.Proto = "tcp"
			}
			sc.Tunnels = append(sc.Tunnels, tc)
			continue
		}
		domains := make([]string, len(t.Domains))
		copy(domains, t.Domains)
		if t.HTTP != nil {
			paths := make([]TunnelPathCfg, 0, len(t.HTTP.Paths))
			for _, p := range t.HTTP.Paths {
				paths = append(paths, TunnelPathCfg{Prefix: p.Prefix, Local: p.Upstream})
			}
			sc.Tunnels = append(sc.Tunnels, TunnelCfg{
				Kind:     store.TunnelKindSite,
				Name:     t.Name,
				ClientID: t.ClientID,
				Enabled:  t.Enabled,
				Domains:  domains,
				Side:     "http",
				Backend:  store.HTTPSBackendPlain,
				Ports:    copyPorts(t.HTTP.Ports),
				Local:    t.HTTP.Upstream,
				Paths:    paths,
			})
		}
		if t.HTTPS != nil {
			sc.Tunnels = append(sc.Tunnels, TunnelCfg{
				Kind:     store.TunnelKindSite,
				Name:     t.Name + store.TunnelHTTPSSuffix,
				ClientID: t.ClientID,
				Enabled:  t.Enabled,
				Domains:  domains,
				Side:     "https",
				Backend:  t.HTTPS.Backend,
				Ports:    copyPorts(t.HTTPS.Ports),
				Local:    t.HTTPS.Upstream,
			})
		}
	}
	return sc, nil
}

// copyPorts passes the site's public port filter through verbatim: the same
// values are exposed by GET /api/tunnels, so the console and the data plane
// must never disagree. nil means "all entry ports of this side".
func copyPorts(in []int) []int {
	if len(in) == 0 {
		return nil
	}
	out := make([]int, len(in))
	copy(out, in)
	return out
}

func ensureFile(path string, content []byte, perm os.FileMode) error {
	if existing, err := os.ReadFile(path); err == nil && string(existing) == string(content) {
		return nil
	}
	if err := os.WriteFile(path, content, perm); err != nil {
		return err
	}
	return os.Chmod(path, perm)
}
