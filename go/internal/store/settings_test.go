package store

import (
	"reflect"
	"testing"

	"pierce/pierced/internal/config"
)

func testDefaults() RuntimeSettings {
	return RuntimeSettings{
		TunnelListen:      append([]string(nil), config.DefaultTunnelListen...),
		PublicHTTPListen:  append([]string(nil), config.DefaultPublicHTTPListen...),
		PublicHTTPSListen: append([]string(nil), config.DefaultPublicHTTPSListen...),
		PoolTarget:        32,
		PoolLow:           8,
		PoolMax:           128,
		HTTPIdlePerTunnel: 32,
		HeartbeatSec:      15,
	}
}

func TestEffectiveSettingsMigratesLegacyEntryKeys(t *testing.T) {
	st, err := Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()

	// A pre-2.1 settings row: single tunnel_listen plus gateway/ingress keys.
	err = st.SaveSettings(map[string]string{
		"gateway_listen":       "127.0.0.1:18443",
		"tunnel_listen":        "127.0.0.1:17000",
		"ingress_enabled":      "1",
		"ingress_http_listen":  "127.0.0.1:18091",
		"ingress_https_listen": "127.0.0.1:18444",
	})
	if err != nil {
		t.Fatalf("seed legacy settings: %v", err)
	}

	rs, err := st.EffectiveSettings(testDefaults())
	if err != nil {
		t.Fatalf("effective settings: %v", err)
	}
	// Old tunnel_listen is abandoned for the new 5000 default.
	if want := []string{"0.0.0.0:5000"}; !reflect.DeepEqual(rs.TunnelListen, want) {
		t.Fatalf("migrated tunnel_listen = %v, want %v", rs.TunnelListen, want)
	}
	// gateway + ingress become the plaintext group (only :443 becomes TLS).
	want := []string{"127.0.0.1:18443", "127.0.0.1:18091", "127.0.0.1:18444"}
	if !reflect.DeepEqual(rs.PublicHTTPListen, want) {
		t.Fatalf("migrated public_http_listen = %v, want %v", rs.PublicHTTPListen, want)
	}
	if len(rs.PublicHTTPSListen) != 0 {
		t.Fatalf("migrated public_https_listen = %v, want empty", rs.PublicHTTPSListen)
	}

	// The legacy keys are gone and the new ones are persisted.
	vals, err := st.AllSettings()
	if err != nil {
		t.Fatalf("all settings: %v", err)
	}
	for _, k := range []string{"gateway_listen", "ingress_enabled", "ingress_http_listen", "ingress_https_listen"} {
		if _, ok := vals[k]; ok {
			t.Fatalf("legacy key %q must be deleted: %v", k, vals)
		}
	}
	if vals[SettingTunnelListen] != JoinEntryList([]string{"0.0.0.0:5000"}) {
		t.Fatalf("stored tunnel_listen = %q", vals[SettingTunnelListen])
	}

	if vals[SettingPublicHTTPListen] != JoinEntryList(want) {
		t.Fatalf("stored public_http_listen = %q", vals[SettingPublicHTTPListen])
	}
	if _, ok := vals[SettingPublicListen]; ok {
		t.Fatalf("legacy public_listen must be deleted: %v", vals)
	}

	// Idempotent: a second read changes nothing.
	rs2, err := st.EffectiveSettings(testDefaults())
	if err != nil {
		t.Fatalf("second effective settings: %v", err)
	}
	if !reflect.DeepEqual(rs2, rs) {
		t.Fatalf("second read differs: %+v vs %+v", rs2, rs)
	}
}

func TestEffectiveSettingsKeepsNewStyleLists(t *testing.T) {
	st, err := Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()

	err = st.SaveSettings(map[string]string{
		SettingTunnelListen:      "127.0.0.1:16000,127.0.0.1:16001",
		SettingPublicHTTPListen:  "127.0.0.1:18080",
		SettingPublicHTTPSListen: "127.0.0.1:18444",
	})
	if err != nil {
		t.Fatalf("seed settings: %v", err)
	}
	rs, err := st.EffectiveSettings(testDefaults())
	if err != nil {
		t.Fatalf("effective settings: %v", err)
	}
	if want := []string{"127.0.0.1:16000", "127.0.0.1:16001"}; !reflect.DeepEqual(rs.TunnelListen, want) {
		t.Fatalf("tunnel_listen = %v, want %v", rs.TunnelListen, want)
	}
	if want := []string{"127.0.0.1:18080"}; !reflect.DeepEqual(rs.PublicHTTPListen, want) {
		t.Fatalf("public_http_listen = %v, want %v", rs.PublicHTTPListen, want)
	}
	if want := []string{"127.0.0.1:18444"}; !reflect.DeepEqual(rs.PublicHTTPSListen, want) {
		t.Fatalf("public_https_listen = %v, want %v", rs.PublicHTTPSListen, want)
	}
}

func TestEffectiveSettingsMigratesLegacyPublicListen(t *testing.T) {
	st, err := Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()
	if err := st.SaveSettings(map[string]string{
		SettingPublicListen: "127.0.0.1:19090,127.0.0.1:443",
	}); err != nil {
		t.Fatalf("seed legacy public_listen: %v", err)
	}
	rs, err := st.EffectiveSettings(testDefaults())
	if err != nil {
		t.Fatalf("effective settings: %v", err)
	}
	if want := []string{"127.0.0.1:19090"}; !reflect.DeepEqual(rs.PublicHTTPListen, want) {
		t.Fatalf("public_http_listen = %v, want %v", rs.PublicHTTPListen, want)
	}
	if want := []string{"127.0.0.1:443"}; !reflect.DeepEqual(rs.PublicHTTPSListen, want) {
		t.Fatalf("public_https_listen = %v, want %v", rs.PublicHTTPSListen, want)
	}
	vals, err := st.AllSettings()
	if err != nil {
		t.Fatalf("all settings: %v", err)
	}
	if _, ok := vals[SettingPublicListen]; ok {
		t.Fatalf("legacy public_listen must be deleted: %v", vals)
	}
	if vals[SettingPublicHTTPListen] == "" || vals[SettingPublicHTTPSListen] == "" {
		t.Fatalf("new public group keys not persisted: %v", vals)
	}
}
