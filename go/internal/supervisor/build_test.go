package supervisor

import (
	"testing"

	"pierce/pierced/internal/config"
	"pierce/pierced/internal/store"
)

func TestBuildConfigExpandsDomainAndPort(t *testing.T) {
	st, err := store.Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()

	port := 2222
	if err := st.CreateTunnel(store.Tunnel{
		ID: "t-domain", Name: "nas", ClientID: "home", Kind: store.TunnelKindDomain, Enabled: true,
		CreatedAt: 1,
		Domain: &store.Domain{
			Domains:  []string{"nas.example.com"},
			Upstream: "127.0.0.1:80",
			Paths:    []store.SitePath{{Prefix: "/api", Upstream: "127.0.0.1:8080"}},
		},
	}); err != nil {
		t.Fatalf("create domain: %v", err)
	}
	if err := st.CreateTunnel(store.Tunnel{
		ID: "t-port", Name: "ssh", ClientID: "home", Kind: store.TunnelKindPort, Enabled: true,
		CreatedAt: 2,
		BindPort:  &port, BindAddr: "0.0.0.0", Proto: "udp", Upstream: "127.0.0.1:22",
	}); err != nil {
		t.Fatalf("create port: %v", err)
	}

	cfg := config.Default()
	cfg.DataDir = st.DataDir()
	sc, err := BuildConfig(st, cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if len(sc.Tunnels) != 2 {
		t.Fatalf("tunnels = %+v, want one domain line plus the port", sc.Tunnels)
	}
	domainLine, portLine := sc.Tunnels[0], sc.Tunnels[1]

	if domainLine.Kind != "domain" || domainLine.Name != "nas" || domainLine.Local != "127.0.0.1:80" {
		t.Fatalf("domain line = %+v", domainLine)
	}
	if len(domainLine.Paths) != 1 || domainLine.Paths[0].Prefix != "/api" || domainLine.Paths[0].Local != "127.0.0.1:8080" {
		t.Fatalf("domain paths = %+v", domainLine.Paths)
	}
	if len(domainLine.Domains) != 1 || domainLine.Domains[0] != "nas.example.com" || domainLine.ClientID != "home" {
		t.Fatalf("domain routing fields = %+v", domainLine)
	}
	if portLine.Kind != "port" || portLine.Name != "ssh" || portLine.Local != "127.0.0.1:22" ||
		portLine.BindPort == nil || *portLine.BindPort != 2222 || portLine.BindAddr != "0.0.0.0" ||
		portLine.Proto != "udp" || len(portLine.Domains) != 0 {
		t.Fatalf("port entry = %+v", portLine)
	}
}
