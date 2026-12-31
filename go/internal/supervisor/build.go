package supervisor

import (
	"fmt"
	"os"
	"path/filepath"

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
	defaults := store.RuntimeSettings{
		GatewayListen:      cfg.GatewayListen,
		TunnelListen:       cfg.TunnelListen,
		IngressEnabled:     cfg.IngressEnabled,
		IngressHTTPListen:  cfg.IngressHTTPListen,
		IngressHTTPSListen: cfg.IngressHTTPSListen,
		PoolTarget:         poolTarget,
		PoolLow:            poolLow,
		PoolMax:            poolMax,
		HTTPIdlePerTunnel:  httpIdle,
		PortRange:          cfg.PortRange,
		HeartbeatSec:       heartbeat,
	}
	if defaults.GatewayListen == "" {
		defaults.GatewayListen = "0.0.0.0:8443"
	}
	if defaults.TunnelListen == "" {
		defaults.TunnelListen = "0.0.0.0:7000"
	}
	if defaults.IngressHTTPListen == "" {
		defaults.IngressHTTPListen = config.DefaultIngressHTTPListen
	}
	if defaults.IngressHTTPSListen == "" {
		defaults.IngressHTTPSListen = config.DefaultIngressHTTPSListen
	}
	rs, err := st.EffectiveSettings(defaults)
	if err != nil {
		return ServerConfig{}, fmt.Errorf("resolve settings: %w", err)
	}
	ingressHTTP, ingressHTTPS := config.ResolveIngressAddrs(rs.IngressEnabled, rs.IngressHTTPListen, rs.IngressHTTPSListen)

	sc := ServerConfig{
		GatewayListen:      rs.GatewayListen,
		TunnelListen:       rs.TunnelListen,
		IngressHTTPListen:  ingressHTTP,
		IngressHTTPSListen: ingressHTTPS,
		PoolTarget:         rs.PoolTarget,
		PoolLow:            rs.PoolLow,
		PoolMax:            rs.PoolMax,
		HTTPIdlePerTunnel:  rs.HTTPIdlePerTunnel,
		PortRange:          rs.PortRange,
		HeartbeatSec:       rs.HeartbeatSec,
		DefaultCert:        nil,
		Certs:              make([]CertConfig, 0),
		Clients:            make([]ClientCred, 0),
		Tunnels:            make([]TunnelCfg, 0),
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
		domains := make([]string, len(t.Domains))
		copy(domains, t.Domains)
		tc := TunnelCfg{
			Name:       t.Name,
			ClientID:   t.ClientID,
			Mode:       t.Mode,
			Domains:    domains,
			PathPrefix: t.PathPrefix,
			Local:      t.Local,
			Enabled:    t.Enabled,
		}
		if t.Mode == "port" {
			if t.BindPort != nil {
				v := *t.BindPort
				tc.BindPort = &v
			}
			tc.BindAddr = t.BindAddr
		}
		sc.Tunnels = append(sc.Tunnels, tc)
	}
	return sc, nil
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
