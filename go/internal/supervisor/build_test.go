package supervisor

import (
	"testing"

	"pierce/pierced/internal/config"
	"pierce/pierced/internal/store"
)

func TestBuildConfigExpandsSiteIntoLineEntries(t *testing.T) {
	st, err := store.Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()

	port := 2222
	if err := st.CreateTunnel(store.Tunnel{
		ID: "t-site", Name: "nas", ClientID: "home", Kind: store.TunnelKindSite, Enabled: true,
		CreatedAt: 1,
		Domains:   []string{"nas.example.com"},
		HTTP: &store.SiteHTTP{
			Upstream: "127.0.0.1:80",
			Ports:    []int{18091, 80},
			Paths:    []store.SitePath{{Prefix: "/api", Upstream: "127.0.0.1:8080"}},
		},
		HTTPS: &store.SiteHTTPS{Upstream: "127.0.0.1:443", Backend: store.HTTPSBackendTLS, Ports: []int{18444}},
	}); err != nil {
		t.Fatalf("create site: %v", err)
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
	if len(sc.Tunnels) != 3 {
		t.Fatalf("tunnels = %+v, want one entry per side plus the port", sc.Tunnels)
	}
	httpSide, httpsSide, portSide := sc.Tunnels[0], sc.Tunnels[1], sc.Tunnels[2]

	if httpSide.Kind != "site" || httpSide.Name != "nas" || httpSide.Side != "http" ||
		httpSide.Backend != "plain" || httpSide.Local != "127.0.0.1:80" {
		t.Fatalf("http side = %+v", httpSide)
	}
	if len(httpSide.Paths) != 1 || httpSide.Paths[0].Prefix != "/api" || httpSide.Paths[0].Local != "127.0.0.1:8080" {
		t.Fatalf("http side paths = %+v", httpSide.Paths)
	}
	if len(httpSide.Ports) != 2 || httpSide.Ports[0] != 18091 || httpSide.Ports[1] != 80 {
		t.Fatalf("http side ports = %+v, want the stored values verbatim", httpSide.Ports)
	}
	if len(httpSide.Domains) != 1 || httpSide.Domains[0] != "nas.example.com" || httpSide.ClientID != "home" {
		t.Fatalf("http side routing fields = %+v", httpSide)
	}
	if httpsSide.Name != "nas#https" || httpsSide.Side != "https" ||
		httpsSide.Backend != "tls" || httpsSide.Local != "127.0.0.1:443" {
		t.Fatalf("https side = %+v", httpsSide)
	}
	if len(httpsSide.Paths) != 0 {
		t.Fatalf("https side must not carry paths: %+v", httpsSide.Paths)
	}
	if len(httpsSide.Ports) != 1 || httpsSide.Ports[0] != 18444 {
		t.Fatalf("https side ports = %+v", httpsSide.Ports)
	}
	if portSide.Kind != "port" || portSide.Name != "ssh" || portSide.Local != "127.0.0.1:22" ||
		portSide.BindPort == nil || *portSide.BindPort != 2222 || portSide.BindAddr != "0.0.0.0" ||
		portSide.Proto != "udp" || len(portSide.Domains) != 0 || portSide.Side != "" {
		t.Fatalf("port entry = %+v", portSide)
	}
}

func TestBuildConfigSiteWithOnlyOneSide(t *testing.T) {
	st, err := store.Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()

	if err := st.CreateTunnel(store.Tunnel{
		ID: "t-one", Name: "web", ClientID: "home", Kind: store.TunnelKindSite, Enabled: true,
		Domains: []string{"web.example.com"},
		HTTP:    &store.SiteHTTP{Upstream: "127.0.0.1:8080"},
	}); err != nil {
		t.Fatalf("create site: %v", err)
	}
	cfg := config.Default()
	cfg.DataDir = st.DataDir()
	sc, err := BuildConfig(st, cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if len(sc.Tunnels) != 1 || sc.Tunnels[0].Side != "http" || sc.Tunnels[0].Name != "web" {
		t.Fatalf("http-only site should expand to one line entry: %+v", sc.Tunnels)
	}
}
