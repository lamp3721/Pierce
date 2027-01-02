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

func TestTunnelDTOMergesHTTPSSideStats(t *testing.T) {
	site := store.Tunnel{
		ID: "t1", Name: "nas", Kind: store.TunnelKindSite, Enabled: true,
		Domains: []string{"nas.example.com"},
		HTTP:    &store.SiteHTTP{Upstream: "127.0.0.1:80"},
		HTTPS:   &store.SiteHTTPS{Upstream: "127.0.0.1:443", Backend: store.HTTPSBackendTLS},
	}
	stats := map[string]supervisor.TunnelStats{
		"nas":        {RxBytes: 10, TxBytes: 20, Requests: 2, ActiveStreams: 1, Online: true},
		"nas#https":  {RxBytes: 5, TxBytes: 7, Requests: 3, ActiveStreams: 2, Online: true, Error: "tls side"},
		"other#http": {RxBytes: 99},
	}
	dto := (&Server{}).tunnelDTO(site, stats)
	if dto.Stats == nil {
		t.Fatal("site DTO has no stats")
	}
	if dto.Stats.RxBytes != 15 || dto.Stats.TxBytes != 27 || dto.Stats.Requests != 5 || dto.Stats.ActiveStreams != 3 {
		t.Fatalf("site stats were not merged: %+v", dto.Stats)
	}
	if !dto.Stats.Online || dto.Stats.Error != "tls side" {
		t.Fatalf("site online/error = %v/%q", dto.Stats.Online, dto.Stats.Error)
	}
	if dto.HTTP == nil || dto.HTTPS == nil || dto.HTTP.Upstream != "127.0.0.1:80" ||
		dto.HTTPS.Upstream != "127.0.0.1:443" || dto.HTTPS.Backend != store.HTTPSBackendTLS {
		t.Fatalf("site blocks not rendered: %+v", dto)
	}
	if dto.HTTP.Backend != store.HTTPSBackendPlain || dto.HTTP.TLSVerify == nil || !*dto.HTTP.TLSVerify {
		t.Fatalf("http block defaults must be plain/verify=true: %+v", dto.HTTP)
	}
	if dto.BindPort != nil || dto.Upstream != "" {
		t.Fatalf("site must not expose port fields: %+v", dto)
	}
}

func TestMergePortErrorNamesHidesSuffix(t *testing.T) {
	got := mergePortErrorNames(map[string]string{
		"nas":       "",
		"nas#https": "缺少证书",
		"ssh":       "bind failed",
	})
	if got["nas"] != "缺少证书" {
		t.Fatalf("nas port_errors = %q, want the https-side reason", got["nas"])
	}
	if got["ssh"] != "bind failed" {
		t.Fatalf("ssh port_errors = %q", got["ssh"])
	}
	if _, ok := got["nas#https"]; ok {
		t.Fatalf("port_errors still leaks the #https suffix: %+v", got)
	}
}
