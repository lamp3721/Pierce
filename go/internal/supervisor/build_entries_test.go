package supervisor

import (
	"reflect"
	"testing"

	"pierce/pierced/internal/config"
	"pierce/pierced/internal/store"
)

func TestBuildConfigDomainAppliesOnEveryPublicEntry(t *testing.T) {
	st, err := store.Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()
	if err := st.CreateTunnel(store.Tunnel{
		ID: "t-domain", Name: "nas", ClientID: "home", Kind: store.TunnelKindDomain, Enabled: true,
		CreatedAt: 1,
		Domain: &store.Domain{
			Domains:     []string{"nas.example.com"},
			Upstream:    "127.0.0.1:80",
			TLSUpstream: "127.0.0.1:443",
		},
	}); err != nil {
		t.Fatalf("create domain: %v", err)
	}
	cfg := config.Default()
	cfg.DataDir = st.DataDir()
	cfg.PublicListen = []string{"0.0.0.0:18080", "0.0.0.0:18081", "0.0.0.0:18443"}
	sc, err := BuildConfig(st, cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if len(sc.Tunnels) != 1 {
		t.Fatalf("tunnels = %+v", sc.Tunnels)
	}
	line := sc.Tunnels[0]
	if line.Kind != store.TunnelKindDomain || line.Local != "127.0.0.1:80" ||
		line.TLSUpstream != "127.0.0.1:443" {
		t.Fatalf("domain line = %+v", line)
	}
	if !reflect.DeepEqual(line.Domains, []string{"nas.example.com"}) {
		t.Fatalf("domains = %v", line.Domains)
	}
	if !sc.AllowPlainToken {
		t.Fatalf("allow_plain_token = false, want the compatible default true")
	}
}

func TestBuildConfigSkipsSidesWhenPublicListenEmpty(t *testing.T) {
	st, err := store.Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()
	if err := st.CreateTunnel(store.Tunnel{
		ID: "t-domain", Name: "web", ClientID: "home", Kind: store.TunnelKindDomain, Enabled: true,
		Domain: &store.Domain{Domains: []string{"web.example.com"}, Upstream: "127.0.0.1:8080"},
	}); err != nil {
		t.Fatalf("create domain: %v", err)
	}
	cfg := config.Default()
	cfg.DataDir = st.DataDir()
	cfg.PublicListen = nil
	sc, err := BuildConfig(st, cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if len(sc.Tunnels) != 0 {
		t.Fatalf("empty public_listen must not produce domain lines: %+v", sc.Tunnels)
	}
}

func TestBuildConfigTLSPassthroughOnlyDomain(t *testing.T) {
	st, err := store.Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()
	// A tls-only domain (migrated from v2 tcp) carries no plaintext upstream.
	if err := st.CreateTunnel(store.Tunnel{
		ID: "t-tls", Name: "tls", ClientID: "home", Kind: store.TunnelKindDomain, Enabled: true,
		Domain: &store.Domain{Domains: []string{"tls.example.com"}, TLSUpstream: "127.0.0.1:8443"},
	}); err != nil {
		t.Fatalf("create domain: %v", err)
	}
	cfg := config.Default()
	cfg.DataDir = st.DataDir()
	sc, err := BuildConfig(st, cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if len(sc.Tunnels) != 1 || sc.Tunnels[0].TLSUpstream != "127.0.0.1:8443" ||
		sc.Tunnels[0].Local != "" {
		t.Fatalf("tls-only line = %+v", sc.Tunnels)
	}
}
