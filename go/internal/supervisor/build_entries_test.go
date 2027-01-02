package supervisor

import (
	"reflect"
	"testing"

	"pierce/pierced/internal/config"
	"pierce/pierced/internal/store"
)

func TestBuildConfigExpandsEmptyPortsToEntryGroups(t *testing.T) {
	st, err := store.Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()
	if err := st.CreateTunnel(store.Tunnel{
		ID: "t-site", Name: "nas", ClientID: "home", Kind: store.TunnelKindSite, Enabled: true,
		CreatedAt: 1,
		Domains:   []string{"nas.example.com"},
		HTTP:      &store.SiteHTTP{Upstream: "127.0.0.1:80"},
		HTTPS:     &store.SiteHTTPS{Upstream: "127.0.0.1:443", Backend: store.HTTPSBackendTLS},
	}); err != nil {
		t.Fatalf("create site: %v", err)
	}
	cfg := config.Default()
	cfg.DataDir = st.DataDir()
	cfg.PublicHTTPListen = []string{"0.0.0.0:18080", "0.0.0.0:18081"}
	cfg.PublicHTTPSListen = []string{"0.0.0.0:18443"}
	sc, err := BuildConfig(st, cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if len(sc.Tunnels) != 2 {
		t.Fatalf("tunnels = %+v", sc.Tunnels)
	}
	httpSide, httpsSide := sc.Tunnels[0], sc.Tunnels[1]
	if !reflect.DeepEqual(httpSide.Ports, []int{18080, 18081}) {
		t.Fatalf("http line ports = %v, want the plaintext group", httpSide.Ports)
	}
	if !reflect.DeepEqual(httpsSide.Ports, []int{18443}) {
		t.Fatalf("https line ports = %v, want the TLS group", httpsSide.Ports)
	}
	if len(sc.PublicHTTPListen) != 2 || len(sc.PublicHTTPSListen) != 1 {
		t.Fatalf("server config groups = %v / %v", sc.PublicHTTPListen, sc.PublicHTTPSListen)
	}
}

func TestBuildConfigSkipsSideWithEmptyEntryGroup(t *testing.T) {
	st, err := store.Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()
	if err := st.CreateTunnel(store.Tunnel{
		ID: "t-site", Name: "web", ClientID: "home", Kind: store.TunnelKindSite, Enabled: true,
		Domains: []string{"web.example.com"},
		HTTP:    &store.SiteHTTP{Upstream: "127.0.0.1:8080"},
		HTTPS:   &store.SiteHTTPS{Upstream: "127.0.0.1:443", Backend: store.HTTPSBackendPlain},
	}); err != nil {
		t.Fatalf("create site: %v", err)
	}
	cfg := config.Default()
	cfg.DataDir = st.DataDir()
	cfg.PublicHTTPListen = nil
	cfg.PublicHTTPSListen = []string{"0.0.0.0:443"}
	sc, err := BuildConfig(st, cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if len(sc.Tunnels) != 1 || sc.Tunnels[0].Side != "https" {
		t.Fatalf("empty plaintext group must not produce an http line: %+v", sc.Tunnels)
	}
}

func TestBuildConfigHTTPOutboundTLSWire(t *testing.T) {
	st, err := store.Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()
	verify := false
	if err := st.CreateTunnel(store.Tunnel{
		ID: "t-site", Name: "nas", ClientID: "home", Kind: store.TunnelKindSite, Enabled: true,
		Domains: []string{"nas.example.com"},
		HTTP: &store.SiteHTTP{
			Upstream: "127.0.0.1:8443", Backend: store.HTTPSBackendTLS,
			TLSVerify: &verify, TLSSNI: "backend.internal",
		},
	}); err != nil {
		t.Fatalf("create site: %v", err)
	}
	cfg := config.Default()
	cfg.DataDir = st.DataDir()
	sc, err := BuildConfig(st, cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if len(sc.Tunnels) != 1 {
		t.Fatalf("tunnels = %+v", sc.Tunnels)
	}
	line := sc.Tunnels[0]
	if line.Side != "http" || line.Backend != "tls" || line.TLSVerify == nil || *line.TLSVerify ||
		line.TLSSNI != "backend.internal" || line.Local != "127.0.0.1:8443" {
		t.Fatalf("http outbound TLS line = %+v", line)
	}
	if !reflect.DeepEqual(line.Ports, []int{80}) {
		t.Fatalf("line ports = %v, want the default plaintext group", line.Ports)
	}
}
