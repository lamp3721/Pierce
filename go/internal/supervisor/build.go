package supervisor

import (
	"fmt"
	"strings"

	"pierce/pierced/internal/config"
	"pierce/pierced/internal/store"
)

// BuildConfig assembles the complete ServerConfig from SQLite. There are no
// edge certificates: business TLS is passed through by SNI, never terminated.
func BuildConfig(st *store.Store, cfg *config.Config) (ServerConfig, error) {
	poolTarget := cfg.PoolTarget
	if poolTarget <= 0 {
		poolTarget = 32
	}
	poolMax := cfg.PoolMax
	if poolMax <= 0 {
		poolMax = 128
	}
	reuseMax := cfg.ReuseMax
	if reuseMax <= 0 {
		reuseMax = 32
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
		TunnelListen: tunnelListen,
		PublicListen: publicListen,
		PoolTarget:   poolTarget,
		PoolMax:      poolMax,
		ReuseMax:     reuseMax,
		PortRange:    cfg.PortRange,
		HeartbeatSec: heartbeat,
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
	// Domain routes apply on every public entry port, so the only gate is
	// whether any public entry exists at all: with none there is nothing to
	// attach a line route to.
	hasPublicEntry := len(entryPorts(publicEntries)) > 0

	sc := ServerConfig{
		TunnelListen:    tunnelEntries,
		PublicListen:    publicEntries,
		PoolTarget:      rs.PoolTarget,
		PoolMax:         rs.PoolMax,
		ReuseMax:        rs.ReuseMax,
		PortRange:       rs.PortRange,
		HeartbeatSec:    rs.HeartbeatSec,
		AllowPlainToken: cfg.AllowPlainToken,
		Clients:         make([]ClientCred, 0),
		Tunnels:         make([]TunnelCfg, 0),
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
		if t.Domain == nil || !hasPublicEntry {
			continue
		}
		if t.Domain.Upstream == "" && t.Domain.TLSUpstream == "" {
			continue
		}
		domains := make([]string, len(t.Domain.Domains))
		copy(domains, t.Domain.Domains)
		paths := make([]TunnelPathCfg, 0, len(t.Domain.Paths))
		for _, p := range t.Domain.Paths {
			paths = append(paths, TunnelPathCfg{Prefix: p.Prefix, Local: p.Upstream})
		}
		sc.Tunnels = append(sc.Tunnels, TunnelCfg{
			Kind:        store.TunnelKindDomain,
			Name:        t.Name,
			Tunnel:      t.Name,
			ClientID:    t.ClientID,
			Enabled:     t.Enabled,
			Domains:     domains,
			Local:       t.Domain.Upstream,
			Paths:       paths,
			TLSUpstream: t.Domain.TLSUpstream,
		})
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
