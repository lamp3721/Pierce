package api

import (
	"testing"

	"pierce/pierced/internal/store"
	"pierce/pierced/internal/supervisor"
)

func TestDTOMirrorsC5Metrics(t *testing.T) {
	cst := supervisor.ClientStats{
		Online: true, RemoteAddr: "1.2.3.4:5555", ConnectedAt: 100,
		WorkConns: 32, IdleConns: 31, ReadyConns: 4, ReuseConns: 2,
		BorrowHits: 1280, BorrowWaits: 3, BorrowTimeouts: 1,
		WaitMsAvg: 0.8, WaitMsMax: 4.2, Version: "0.1.0",
	}
	cd := clientDTO(store.Client{ID: "home", Name: "home"}, map[string]supervisor.ClientStats{"home": cst}, nil)
	if !cd.Online || cd.ReadyConns != 4 || cd.ReuseConns != 2 ||
		cd.BorrowHits != 1280 || cd.BorrowWaits != 3 || cd.BorrowTimeouts != 1 ||
		cd.WaitMsAvg != 0.8 || cd.WaitMsMax != 4.2 {
		t.Fatalf("clientDTO did not mirror C5 metrics: %+v", cd)
	}

	tst := supervisor.TunnelStats{
		Online: true, ReuseHits: 199, ReuseMisses: 1, SpliceConns: 2, CopyConns: 12,
	}
	s := &Server{}
	td := s.tunnelDTO(store.Tunnel{ID: "t1", Name: "web1", Kind: store.TunnelKindPort, Enabled: true},
		map[string]supervisor.TunnelStats{"web1": tst})
	if td.Stats == nil || td.Stats.ReuseHits != 199 || td.Stats.ReuseMisses != 1 ||
		td.Stats.SpliceConns != 2 || td.Stats.CopyConns != 12 {
		t.Fatalf("tunnelDTO did not mirror C5 metrics: %+v", td.Stats)
	}
}

func TestTunnelDTODomainFields(t *testing.T) {
	domain := store.Tunnel{
		ID: "t1", Name: "nas", Kind: store.TunnelKindDomain, Enabled: true,
		Domain: &store.Domain{
			Domains:     []string{"nas.example.com"},
			Upstream:    "127.0.0.1:80",
			TLSUpstream: "127.0.0.1:443",
			Paths:       []store.SitePath{{Prefix: "/api", Upstream: "127.0.0.1:8080"}},
		},
	}
	stats := map[string]supervisor.TunnelStats{
		"nas": {RxBytes: 10, TxBytes: 20, Requests: 2, ActiveStreams: 1, Online: true},
	}
	dto := (&Server{}).tunnelDTO(domain, stats)
	if dto.Kind != store.TunnelKindDomain || len(dto.Domains) != 1 || dto.Domains[0] != "nas.example.com" {
		t.Fatalf("domain dto = %+v", dto)
	}
	if dto.Upstream != "127.0.0.1:80" || dto.TLSUpstream != "127.0.0.1:443" {
		t.Fatalf("domain upstreams = %q / %q", dto.Upstream, dto.TLSUpstream)
	}
	if len(dto.Paths) != 1 || dto.Paths[0].Prefix != "/api" || dto.Paths[0].Upstream != "127.0.0.1:8080" {
		t.Fatalf("domain paths = %+v", dto.Paths)
	}
	if dto.Stats == nil || dto.Stats.RxBytes != 10 || !dto.Stats.Online {
		t.Fatalf("domain stats = %+v", dto.Stats)
	}
	if dto.BindPort != nil {
		t.Fatalf("domain must not expose port fields: %+v", dto)
	}
}

func TestMergePortErrorNamesPassthrough(t *testing.T) {
	got := mergePortErrorNames(map[string]string{"ssh": "bind failed"})
	if got["ssh"] != "bind failed" {
		t.Fatalf("port_errors = %+v", got)
	}
}
