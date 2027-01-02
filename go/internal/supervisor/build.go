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
	if err := os.MkdirAll(certDir, 0o700); err != nil {
		return ServerConfig{}, fmt.Errorf("create certs dir: %w", err)
	}
	if err := os.Chmod(certDir, 0o700); err != nil {
		return ServerConfig{}, fmt.Errorf("secure certs dir: %w", err)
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
	publicPorts := entryPorts(publicEntries)

	sc := ServerConfig{
		TunnelListen:      tunnelEntries,
		PublicListen:      publicEntries,
		PoolTarget:        rs.PoolTarget,
		PoolLow:           rs.PoolLow,
		PoolMax:           rs.PoolMax,
		HTTPIdlePerTunnel: rs.HTTPIdlePerTunnel,
		PortRange:         rs.PortRange,
		HeartbeatSec:      rs.HeartbeatSec,
		AllowPlainToken:   cfg.AllowPlainToken,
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
				Tunnel:   t.Name,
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
		if t.HTTP != nil && len(publicPorts) > 0 {
			ports := linePorts(t.HTTP.Ports, publicPorts)
			if len(ports) > 0 {
				paths := make([]TunnelPathCfg, 0, len(t.HTTP.Paths))
				for _, p := range t.HTTP.Paths {
					paths = append(paths, TunnelPathCfg{Prefix: p.Prefix, Local: p.Upstream})
				}
				backend := t.HTTP.EffectiveBackend()
				tc := TunnelCfg{
					Kind:     store.TunnelKindSite,
					Name:     t.Name,
					Tunnel:   t.Name,
					ClientID: t.ClientID,
					Enabled:  t.Enabled,
					Domains:  domains,
					Side:     "http",
					Backend:  backend,
					Ports:    ports,
					Local:    t.HTTP.Upstream,
					Paths:    paths,
				}
				if backend == store.HTTPSBackendTLS {
					verify := t.HTTP.VerifyOutboundTLS()
					tc.TLSVerify = &verify
					tc.TLSSNI = strings.TrimSpace(t.HTTP.TLSSNI)
				}
				sc.Tunnels = append(sc.Tunnels, tc)
			}
		}
		if t.HTTPS != nil && len(publicPorts) > 0 {
			ports := linePorts(t.HTTPS.Ports, publicPorts)
			if len(ports) > 0 {
				paths := make([]TunnelPathCfg, 0, len(t.HTTPS.Paths))
				for _, p := range t.HTTPS.Paths {
					paths = append(paths, TunnelPathCfg{Prefix: p.Prefix, Local: p.Upstream})
				}
				sc.Tunnels = append(sc.Tunnels, TunnelCfg{
					Kind:     store.TunnelKindSite,
					Name:     t.Name + store.TunnelHTTPSSuffix,
					Tunnel:   t.Name + store.TunnelHTTPSSuffix,
					ClientID: t.ClientID,
					Enabled:  t.Enabled,
					Domains:  domains,
					Side:     "https",
					Backend:  t.HTTPS.EffectiveBackend(),
					Ports:    ports,
					Local:    t.HTTPS.Upstream,
					Paths:    paths,
				})
			}
		}
	}
	return sc, nil
}

// entryPorts extracts the explicit port numbers of the public entry list, in
// order, dropping invalid/duplicate ports.
func entryPorts(entries []string) []int {
	out := make([]int, 0, len(entries))
	seen := make(map[int]struct{}, len(entries))
	for _, addr := range entries {
		port := config.ListenPort(addr)
		if port <= 0 {
			continue
		}
		if _, ok := seen[port]; ok {
			continue
		}
		seen[port] = struct{}{}
		out = append(out, port)
	}
	return out
}

// linePorts expands a site block's empty port list to every public entry port;
// explicit lists are passed through (same values as GET /api/tunnels).
func linePorts(explicit []int, group []int) []int {
	if len(explicit) > 0 {
		out := make([]int, len(explicit))
		copy(out, explicit)
		return out
	}
	out := make([]int, len(group))
	copy(out, group)
	return out
}

func ensureFile(path string, content []byte, perm os.FileMode) error {
	if existing, err := os.ReadFile(path); err == nil && string(existing) == string(content) {
		// Content already matches: still tighten the mode so files written by an
		// older build (or a permissive umask) become owner-only.
		return os.Chmod(path, perm)
	}
	if err := os.WriteFile(path, content, perm); err != nil {
		return err
	}
	return os.Chmod(path, perm)
}
