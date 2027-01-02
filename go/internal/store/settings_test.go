package store

import (
	"reflect"
	"testing"

	"pierce/pierced/internal/config"
)

func testDefaults() RuntimeSettings {
	return RuntimeSettings{
		TunnelListen: append([]string(nil), config.DefaultTunnelListen...),
		PublicListen: append([]string(nil), config.DefaultPublicListen...),
		PoolTarget:   64,
		PoolMax:      512,
		ReuseMax:     64,
		HeartbeatSec: 15,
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
	// gateway + ingress become the single public_listen.
	want := []string{"127.0.0.1:18443", "127.0.0.1:18091", "127.0.0.1:18444"}
	if !reflect.DeepEqual(rs.PublicListen, want) {
		t.Fatalf("migrated public_listen = %v, want %v", rs.PublicListen, want)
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
	if vals[SettingPublicListen] != JoinEntryList(want) {
		t.Fatalf("stored public_listen = %q", vals[SettingPublicListen])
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
		SettingTunnelListen: "127.0.0.1:16000,127.0.0.1:16001",
		SettingPublicListen: "127.0.0.1:18080,127.0.0.1:18444",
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
	if want := []string{"127.0.0.1:18080", "127.0.0.1:18444"}; !reflect.DeepEqual(rs.PublicListen, want) {
		t.Fatalf("public_listen = %v, want %v", rs.PublicListen, want)
	}
}

func TestEffectiveSettingsMigratesTypedPublicKeys(t *testing.T) {
	st, err := Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()
	if err := st.SaveSettings(map[string]string{
		legacySettingPublicHTTPListen:  "127.0.0.1:18080,127.0.0.1:18091",
		legacySettingPublicHTTPSListen: "127.0.0.1:18444,127.0.0.1:18080",
	}); err != nil {
		t.Fatalf("seed typed public keys: %v", err)
	}
	rs, err := st.EffectiveSettings(testDefaults())
	if err != nil {
		t.Fatalf("effective settings: %v", err)
	}
	// Union of the two typed groups, de-duplicated, order preserved.
	want := []string{"127.0.0.1:18080", "127.0.0.1:18091", "127.0.0.1:18444"}
	if !reflect.DeepEqual(rs.PublicListen, want) {
		t.Fatalf("public_listen = %v, want %v", rs.PublicListen, want)
	}
	vals, err := st.AllSettings()
	if err != nil {
		t.Fatalf("all settings: %v", err)
	}
	if _, ok := vals[legacySettingPublicHTTPListen]; ok {
		t.Fatalf("typed public key must be deleted: %v", vals)
	}
	if _, ok := vals[legacySettingPublicHTTPSListen]; ok {
		t.Fatalf("typed public key must be deleted: %v", vals)
	}
	if vals[SettingPublicListen] != JoinEntryList(want) {
		t.Fatalf("merged public_listen not persisted: %q", vals[SettingPublicListen])
	}

	// Idempotent: a second read equals the first and does not rewrite.
	rs2, err := st.EffectiveSettings(testDefaults())
	if err != nil {
		t.Fatalf("second effective settings: %v", err)
	}
	if !reflect.DeepEqual(rs2, rs) {
		t.Fatalf("second read differs: %+v vs %+v", rs2, rs)
	}
}

func TestEffectiveSettingsMigratesLegacyReuseMaxKey(t *testing.T) {
	st, err := Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()

	// Old stored key alone: mapped to reuse_max and rewritten under the new name.
	if err := st.SaveSettings(map[string]string{
		legacySettingReuseMax: "12",
		"pool_low":            "3", // removed key: ignored, no error
	}); err != nil {
		t.Fatalf("seed legacy settings: %v", err)
	}
	rs, err := st.EffectiveSettings(testDefaults())
	if err != nil {
		t.Fatalf("effective settings: %v", err)
	}
	if rs.ReuseMax != 12 {
		t.Fatalf("ReuseMax = %d, want 12 from legacy stored key", rs.ReuseMax)
	}
	vals, err := st.AllSettings()
	if err != nil {
		t.Fatalf("all settings: %v", err)
	}
	if _, ok := vals[legacySettingReuseMax]; ok {
		t.Fatalf("legacy reuse_max key must be deleted: %v", vals)
	}
	if vals[SettingReuseMax] != "12" {
		t.Fatalf("stored reuse_max = %q, want 12", vals[SettingReuseMax])
	}

	// New key wins when both are stored.
	if err := st.SaveSettings(map[string]string{
		legacySettingReuseMax: "12",
		SettingReuseMax:       "40",
	}); err != nil {
		t.Fatalf("seed both settings: %v", err)
	}
	rs, err = st.EffectiveSettings(testDefaults())
	if err != nil {
		t.Fatalf("effective settings (both): %v", err)
	}
	if rs.ReuseMax != 40 {
		t.Fatalf("ReuseMax = %d, want 40 (reuse_max wins)", rs.ReuseMax)
	}
}
