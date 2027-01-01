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
	td := tunnelDTO(store.Tunnel{ID: "t1", Name: "web1", Enabled: true}, map[string]supervisor.TunnelStats{"web1": tst})
	if td.Stats == nil || td.Stats.ReuseHits != 199 || td.Stats.ReuseMisses != 1 ||
		td.Stats.SpliceConns != 2 || td.Stats.CopyConns != 12 {
		t.Fatalf("tunnelDTO did not mirror C5 metrics: %+v", td.Stats)
	}
}
