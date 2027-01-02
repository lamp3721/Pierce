package supervisor

import (
	"reflect"
	"testing"

	"pierce/pierced/internal/config"
	"pierce/pierced/internal/store"
)

func TestBuildConfigExpandsEmptyPortsToPublicListen(t *testing.T) {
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
	cfg.PublicListen = []string{"0.0.0.0:18080", "0.0.0.0:18081", "0.0.0.0:18443"}
	sc, err := BuildConfig(st, cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if len(sc.Tunnels) != 2 {
		t.Fatalf("tunnels = %+v", sc.Tunnels)
	}
	httpSide, httpsSide := sc.Tunnels[0], sc.Tunnels[1]
	// Empty ports expand to *every* public_listen port, for both sides; the
	// entry is no longer grouped by protocol.
	want := []int{18080, 18081, 18443}
	if !reflect.DeepEqual(httpSide.Ports, want) {
		t.Fatalf("http line ports = %v, want %v", httpSide.Ports, want)
	}
	if !reflect.DeepEqual(httpsSide.Ports, want) {
		t.Fatalf("https line ports = %v, want %v", httpsSide.Ports, want)
	}
	if want := []string{"0.0.0.0:18080", "0.0.0.0:18081", "0.0.0.0:18443"}; !reflect.DeepEqual(sc.PublicListen, want) {
		t.Fatalf("server config public_listen = %v, want %v", sc.PublicListen, want)
	}
	if !sc.AllowPlainToken {
		t.Fatalf("server config allow_plain_token = false, want the compatible default true")
	}
}

func TestBuildConfigSkipsSidesWhenPublicListenEmpty(t *testing.T) {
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
	cfg.PublicListen = nil
	sc, err := BuildConfig(st, cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	// With no public entry ports there is nothing to bind, so neither side
	// produces a line.
	if len(sc.Tunnels) != 0 {
		t.Fatalf("empty public_listen must not produce site lines: %+v", sc.Tunnels)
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
	if !reflect.DeepEqual(line.Ports, []int{80, 443}) {
		t.Fatalf("line ports = %v, want every default public_listen port", line.Ports)
	}
}
