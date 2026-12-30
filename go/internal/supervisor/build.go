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

	transport := cfg.Transport
	if transport == "" {
		transport = "pool"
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
	portRange := cfg.PortRange
	if portRange == "" {
		if v, ok, err := st.GetSetting("port_range"); err == nil && ok {
			portRange = v
		}
	}

	sc := ServerConfig{
		GatewayListen:     cfg.GatewayListen,
		TunnelListen:      cfg.TunnelListen,
		Transport:         transport,
		PoolTarget:        poolTarget,
		PoolLow:           poolLow,
		PoolMax:           poolMax,
		HTTPIdlePerTunnel: httpIdle,
		PortRange:         portRange,
		StreamWindow:      cfg.StreamWindow,
		HeartbeatSec:      cfg.HeartbeatSec,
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
		sc.Clients = append(sc.Clients, ClientCred{ID: c.ID, Token: c.Token})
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
