package api_test

import (
	"bytes"
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/json"
	"encoding/pem"
	"io"
	"log/slog"
	"math/big"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"pierce/pierced/internal/api"
	"pierce/pierced/internal/auth"
	"pierce/pierced/internal/config"
	"pierce/pierced/internal/store"
	"pierce/pierced/internal/supervisor"
	"pierce/pierced/internal/updater"
)

type testEnv struct {
	t       *testing.T
	srv     *httptest.Server
	st      *store.Store
	cfg     *config.Config
	sup     *supervisor.Supervisor
	apiSrv  *api.Server
	updates *supervisor.ClientUpdateStore
}

func newTestEnv(t *testing.T) *testEnv {
	t.Helper()
	return newTestEnvWith(t, nil)
}

type envOptions struct {
	sup api.Supervisor
}

// envOption tweaks the test environment, e.g. to substitute a fake data plane.
type envOption func(*envOptions)

// withSupervisor replaces the real supervisor with a fake data plane so apply
// failures and custom snapshots can be exercised.
func withSupervisor(sup api.Supervisor) envOption {
	return func(o *envOptions) { o.sup = sup }
}

func newTestEnvWith(t *testing.T, mutate func(*config.Config), opts ...envOption) *testEnv {
	t.Helper()
	dataDir := t.TempDir()
	webDir := t.TempDir()
	if err := os.WriteFile(filepath.Join(webDir, "index.html"), []byte("<!doctype html><title>pierce-console</title>"), 0o644); err != nil {
		t.Fatalf("write index.html: %v", err)
	}
	if err := os.WriteFile(filepath.Join(webDir, "app.js"), []byte("console.log('pierce')"), 0o644); err != nil {
		t.Fatalf("write app.js: %v", err)
	}
	if err := os.MkdirAll(filepath.Join(webDir, "assets"), 0o755); err != nil {
		t.Fatalf("mkdir assets: %v", err)
	}
	if err := os.WriteFile(filepath.Join(webDir, "assets", "index-abc123.js"), []byte("console.log('asset')"), 0o644); err != nil {
		t.Fatalf("write hashed asset: %v", err)
	}

	cfg := config.Default()
	cfg.DataDir = dataDir
	cfg.WebDir = webDir
	// No self-hosted update packages by default: tests that need them set
	// UpdateDir explicitly. Otherwise a ./update directory in the working tree
	// would silently shadow the manifest-based fixtures.
	cfg.UpdateDir = ""
	// Point rust_bin at a path that does not exist: the API must keep working
	// while the data plane is offline.
	cfg.RustBin = filepath.Join(t.TempDir(), "missing-pierce-server")
	if mutate != nil {
		mutate(cfg)
	}

	st, err := store.Open(cfg.DataDir)
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	if _, err := st.EnsureAdmin(cfg.AdminUser, cfg.AdminPassword); err != nil {
		t.Fatalf("seed admin: %v", err)
	}
	secret, err := auth.LoadOrCreateSecret(cfg.DataDir)
	if err != nil {
		t.Fatalf("load jwt secret: %v", err)
	}
	authMgr := auth.NewManager(secret, st)

	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	provider := func() (supervisor.ServerConfig, error) {
		return supervisor.BuildConfig(st, cfg)
	}
	clientUpdates := supervisor.NewClientUpdateStore()
	sup := supervisor.New(supervisor.Options{
		DataDir:       cfg.DataDir,
		RustBin:       cfg.RustBin,
		Provider:      provider,
		ClientUpdates: clientUpdates,
		Logger:        logger,
	})
	ctx, cancel := context.WithCancel(context.Background())
	sup.Start(ctx)

	var eo envOptions
	for _, opt := range opts {
		opt(&eo)
	}
	var supArg api.Supervisor = sup
	if eo.sup != nil {
		supArg = eo.sup
	}
	apiSrv := api.New(cfg, st, authMgr, supArg, logger)
	apiSrv.SetClientUpdates(clientUpdates)
	srv := httptest.NewServer(apiSrv.Handler())

	t.Cleanup(func() {
		srv.Close()
		cancel()
		stopCtx, stopCancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer stopCancel()
		_ = sup.Stop(stopCtx)
		_ = st.Close()
	})

	return &testEnv{t: t, srv: srv, st: st, cfg: cfg, sup: sup, apiSrv: apiSrv, updates: clientUpdates}
}

func (e *testEnv) do(method, path string, body any, token string) (*http.Response, []byte) {
	e.t.Helper()
	var reader io.Reader
	if body != nil {
		b, err := json.Marshal(body)
		if err != nil {
			e.t.Fatalf("marshal request: %v", err)
		}
		reader = bytes.NewReader(b)
	}
	req, err := http.NewRequest(method, e.srv.URL+path, reader)
	if err != nil {
		e.t.Fatalf("new request: %v", err)
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	if token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		e.t.Fatalf("%s %s: %v", method, path, err)
	}
	defer resp.Body.Close()
	data, err := io.ReadAll(resp.Body)
	if err != nil {
		e.t.Fatalf("read response: %v", err)
	}
	return resp, data
}

func (e *testEnv) login(username, password string) string {
	e.t.Helper()
	resp, body := e.do(http.MethodPost, "/api/auth/login", map[string]string{
		"username": username,
		"password": password,
	}, "")
	if resp.StatusCode != http.StatusOK {
		e.t.Fatalf("login: status %d body %s", resp.StatusCode, body)
	}
	var out struct {
		Token string `json:"token"`
		User  struct {
			Username string `json:"username"`
		} `json:"user"`
	}
	if err := json.Unmarshal(body, &out); err != nil {
		e.t.Fatalf("decode login: %v", err)
	}
	if out.Token == "" {
		e.t.Fatalf("login: empty token")
	}
	if out.User.Username != username {
		e.t.Fatalf("login: username = %q", out.User.Username)
	}
	return out.Token
}

func TestHealthAndLogin(t *testing.T) {
	e := newTestEnv(t)

	// /api/health is unauthenticated.
	resp, body := e.do(http.MethodGet, "/api/health", nil, "")
	if resp.StatusCode != http.StatusOK || !strings.Contains(string(body), `"ok":true`) {
		t.Fatalf("health: status %d body %s", resp.StatusCode, body)
	}

	// Protected endpoint without token -> 401 with contract error shape.
	resp, body = e.do(http.MethodGet, "/api/overview", nil, "")
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("overview without token: status %d", resp.StatusCode)
	}
	var errEnv struct {
		Error struct {
			Code    string `json:"code"`
			Message string `json:"message"`
		} `json:"error"`
	}
	if err := json.Unmarshal(body, &errEnv); err != nil || errEnv.Error.Code != "unauthorized" || errEnv.Error.Message == "" {
		t.Fatalf("overview unauthorized body: %s", body)
	}

	// Wrong password -> 401 invalid_credentials.
	resp, body = e.do(http.MethodPost, "/api/auth/login", map[string]string{
		"username": "admin",
		"password": "wrong-password",
	}, "")
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("login wrong password: status %d body %s", resp.StatusCode, body)
	}
	if err := json.Unmarshal(body, &errEnv); err != nil || errEnv.Error.Code != "invalid_credentials" {
		t.Fatalf("login wrong password body: %s", body)
	}

	// Unknown user -> 401 as well.
	resp, _ = e.do(http.MethodPost, "/api/auth/login", map[string]string{
		"username": "nobody",
		"password": "whatever",
	}, "")
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("login unknown user: status %d", resp.StatusCode)
	}

	// Correct credentials -> token + user.
	token := e.login("admin", "admin123")

	resp, body = e.do(http.MethodGet, "/api/auth/me", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("me: status %d body %s", resp.StatusCode, body)
	}
	if !strings.Contains(string(body), `"username":"admin"`) {
		t.Fatalf("me body: %s", body)
	}
}

func TestClientTokenReturnedOnce(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	resp, body := e.do(http.MethodPost, "/api/clients", map[string]string{"name": "home"}, token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create client: status %d body %s", resp.StatusCode, body)
	}

	var raw map[string]any
	if err := json.Unmarshal(body, &raw); err != nil {
		t.Fatalf("decode create client: %v", err)
	}
	clientToken, _ := raw["token"].(string)
	if len(clientToken) != 64 {
		t.Fatalf("client token length = %d, want 64 hex chars (32 bytes)", len(clientToken))
	}
	clientObj, ok := raw["client"].(map[string]any)
	if !ok {
		t.Fatalf("create client: missing client object: %s", body)
	}
	if _, leaked := clientObj["token"]; leaked {
		t.Fatalf("create client: client object must not contain token: %s", body)
	}
	clientID, _ := clientObj["id"].(string)
	if clientID == "" {
		t.Fatalf("create client: empty id")
	}
	if clientObj["name"] != "home" {
		t.Fatalf("create client: name = %v", clientObj["name"])
	}
	if _, ok := clientObj["connected_at"]; !ok {
		t.Fatalf("create client: connected_at missing: %s", body)
	}
	if _, ok := clientObj["idle_conns"]; !ok {
		t.Fatalf("create client: idle_conns missing: %s", body)
	}
	for _, key := range []string{"ready_conns", "reuse_conns", "borrow_hits", "borrow_waits", "borrow_timeouts", "wait_ms_avg", "wait_ms_max"} {
		if _, ok := clientObj[key]; !ok {
			t.Fatalf("create client: %s missing: %s", key, body)
		}
	}
	if clientObj["online"] != false {
		t.Fatalf("create client: online should be false while data plane is offline")
	}

	// Subsequent GET must not expose the token anywhere.
	resp, body = e.do(http.MethodGet, "/api/clients", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("list clients: status %d", resp.StatusCode)
	}
	if strings.Contains(string(body), clientToken) {
		t.Fatalf("list clients leaked token: %s", body)
	}
	var list struct {
		Clients []map[string]any `json:"clients"`
	}
	if err := json.Unmarshal(body, &list); err != nil {
		t.Fatalf("decode list clients: %v", err)
	}
	if len(list.Clients) != 1 || list.Clients[0]["id"] != clientID {
		t.Fatalf("list clients body: %s", body)
	}
	if _, leaked := list.Clients[0]["token"]; leaked {
		t.Fatalf("list clients: client object contains token")
	}
}

func TestTunnelCRUD(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	// Tunnel needs a client.
	_, body := e.do(http.MethodPost, "/api/clients", map[string]string{"name": "home"}, token)
	var createdClient struct {
		Client struct {
			ID string `json:"id"`
		} `json:"client"`
	}
	if err := json.Unmarshal(body, &createdClient); err != nil {
		t.Fatalf("decode client: %v", err)
	}
	clientID := createdClient.Client.ID

	createBody := siteBodyFull("web1", clientID, []string{"app.example.com"},
		map[string]any{
			"upstream": "127.0.0.1:8080",
			"paths": []map[string]any{
				{"prefix": "/api", "upstream": "127.0.0.1:9090"},
				{"prefix": "/", "upstream": "127.0.0.1:8080"},
			},
		},
		map[string]any{"upstream": "127.0.0.1:8443", "backend": "plain"})
	resp, body := e.do(http.MethodPost, "/api/tunnels", createBody, token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create tunnel: status %d body %s", resp.StatusCode, body)
	}
	var raw map[string]any
	if err := json.Unmarshal(body, &raw); err != nil {
		t.Fatalf("decode tunnel: %v", err)
	}
	for _, key := range []string{"id", "name", "client_id", "kind", "domains", "http", "https", "enabled", "created_at", "updated_at", "stats"} {
		if _, ok := raw[key]; !ok {
			t.Fatalf("tunnel response missing %q: %s", key, body)
		}
	}
	for _, legacy := range []string{"mode", "local", "path_prefix"} {
		if _, ok := raw[legacy]; ok {
			t.Fatalf("v3 tunnel response must not contain v2 field %q: %s", legacy, body)
		}
	}
	statsObj, ok := raw["stats"].(map[string]any)
	if !ok {
		t.Fatalf("tunnel stats missing: %s", body)
	}
	for _, key := range []string{
		"rx_bytes", "tx_bytes", "requests", "errors", "active_streams", "online",
		"reuse_hits", "reuse_misses", "splice_conns", "copy_conns",
	} {
		if _, ok := statsObj[key]; !ok {
			t.Fatalf("tunnel stats missing %q: %s", key, body)
		}
	}
	if statsObj["online"] != false {
		t.Fatalf("tunnel stats online should be false without rust: %s", body)
	}
	id, _ := raw["id"].(string)
	if id == "" {
		t.Fatalf("tunnel id missing")
	}
	if raw["name"] != "web1" || raw["kind"] != "site" {
		t.Fatalf("unexpected tunnel fields: %s", body)
	}
	if raw["enabled"] != true {
		t.Fatalf("tunnel enabled should be true")
	}
	domains, _ := raw["domains"].([]any)
	if len(domains) != 1 || domains[0] != "app.example.com" {
		t.Fatalf("domains: %v", raw["domains"])
	}
	httpBlock, _ := raw["http"].(map[string]any)
	if httpBlock == nil || httpBlock["upstream"] != "127.0.0.1:8080" {
		t.Fatalf("http block: %v", raw["http"])
	}
	paths, _ := httpBlock["paths"].([]any)
	if len(paths) != 2 {
		t.Fatalf("http paths: %v", httpBlock["paths"])
	}
	httpsBlock, _ := raw["https"].(map[string]any)
	if httpsBlock == nil || httpsBlock["upstream"] != "127.0.0.1:8443" || httpsBlock["backend"] != "plain" {
		t.Fatalf("https block: %v", raw["https"])
	}

	// Duplicate name -> 409.
	resp, body = e.do(http.MethodPost, "/api/tunnels", createBody, token)
	if resp.StatusCode != http.StatusConflict {
		t.Fatalf("duplicate tunnel: status %d body %s", resp.StatusCode, body)
	}

	// v2 shape -> 400 pointing at the v3 spec.
	resp, body = e.do(http.MethodPost, "/api/tunnels", map[string]any{
		"name": "legacy", "client_id": clientID, "mode": "https",
		"domains": []string{"legacy.example.com"}, "local": "127.0.0.1:8080",
	}, token)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), "docs/spec-v3.md") {
		t.Fatalf("v2 tunnel shape: status %d body %s", resp.StatusCode, body)
	}

	// List.
	resp, body = e.do(http.MethodGet, "/api/tunnels", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("list tunnels: status %d", resp.StatusCode)
	}
	var list struct {
		Tunnels []map[string]any `json:"tunnels"`
	}
	if err := json.Unmarshal(body, &list); err != nil {
		t.Fatalf("decode list tunnels: %v", err)
	}
	if len(list.Tunnels) != 1 || list.Tunnels[0]["id"] != id {
		t.Fatalf("list tunnels body: %s", body)
	}

	// Update to a port mapping.
	updateBody := portBody("web1", clientID, 2222, "127.0.0.1:22")
	updateBody["enabled"] = false
	resp, body = e.do(http.MethodPut, "/api/tunnels/"+id, updateBody, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("update tunnel: status %d body %s", resp.StatusCode, body)
	}
	raw = nil
	if err := json.Unmarshal(body, &raw); err != nil {
		t.Fatalf("decode updated tunnel: %v", err)
	}
	if raw["kind"] != "port" || raw["bind_port"] != float64(2222) ||
		raw["upstream"] != "127.0.0.1:22" || raw["enabled"] != false {
		t.Fatalf("updated tunnel fields: %s", body)
	}
	if _, ok := raw["http"]; ok {
		t.Fatalf("port tunnel must not carry http block: %s", body)
	}
	updatedDomains, _ := raw["domains"].([]any)
	if len(updatedDomains) != 0 {
		t.Fatalf("port tunnel domains should be []: %v", raw["domains"])
	}

	// Update unknown -> 404.
	resp, _ = e.do(http.MethodPut, "/api/tunnels/does-not-exist", updateBody, token)
	if resp.StatusCode != http.StatusNotFound {
		t.Fatalf("update unknown tunnel: status %d", resp.StatusCode)
	}

	// Delete -> 204, then gone.
	resp, body = e.do(http.MethodDelete, "/api/tunnels/"+id, nil, token)
	if resp.StatusCode != http.StatusNoContent {
		t.Fatalf("delete tunnel: status %d body %s", resp.StatusCode, body)
	}
	resp, _ = e.do(http.MethodDelete, "/api/tunnels/"+id, nil, token)
	if resp.StatusCode != http.StatusNotFound {
		t.Fatalf("delete tunnel again: status %d", resp.StatusCode)
	}
	resp, body = e.do(http.MethodGet, "/api/tunnels", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("list tunnels after delete: status %d", resp.StatusCode)
	}
	if err := json.Unmarshal(body, &list); err != nil {
		t.Fatalf("decode list tunnels: %v", err)
	}
	if len(list.Tunnels) != 0 {
		t.Fatalf("tunnels after delete: %s", body)
	}
}

func TestOverviewWithoutRustProcess(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	// Seed one client and one tunnel so totals/counters are meaningful.
	_, body := e.do(http.MethodPost, "/api/clients", map[string]string{"name": "home"}, token)
	var createdClient struct {
		Client struct {
			ID string `json:"id"`
		} `json:"client"`
	}
	if err := json.Unmarshal(body, &createdClient); err != nil {
		t.Fatalf("decode client: %v", err)
	}
	resp, body := e.do(http.MethodPost, "/api/tunnels", siteBody("web1", createdClient.Client.ID,
		[]string{"app.example.com"}, "127.0.0.1:8080", "", ""), token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create tunnel: status %d body %s", resp.StatusCode, body)
	}

	resp, body = e.do(http.MethodGet, "/api/overview", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("overview without rust: status %d body %s", resp.StatusCode, body)
	}
	var ov api.Overview
	if err := json.Unmarshal(body, &ov); err != nil {
		t.Fatalf("decode overview: %v", err)
	}
	if len(ov.Server.Entry) != 3 {
		t.Fatalf("overview entry list = %+v", ov.Server.Entry)
	}
	if ov.Server.Entry[0].Role != "tunnel" || ov.Server.Entry[0].Addr != e.cfg.TunnelListen[0] {
		t.Fatalf("overview tunnel entry = %+v", ov.Server.Entry[0])
	}
	if ov.Server.Entry[1].Role != "public_http" || ov.Server.Entry[2].Role != "public_https" {
		t.Fatalf("overview public entries = %+v", ov.Server.Entry[1:])
	}
	for _, en := range ov.Server.Entry {
		if en.Listening {
			t.Fatalf("offline data plane must report listening=false: %+v", en)
		}
	}
	if ov.Server.ClientsTotal != 1 || ov.Server.ClientsOnline != 0 {
		t.Fatalf("overview client counters: %+v", ov.Server)
	}
	if ov.Server.TunnelsTotal != 1 || ov.Server.TunnelsEnabled != 1 {
		t.Fatalf("overview tunnel counters: %+v", ov.Server)
	}
	if ov.Server.ActiveStreams != 0 || ov.Server.UptimeSec != 0 || ov.Server.RxBps != 0 || ov.Server.TxBps != 0 {
		t.Fatalf("overview should report offline data plane: %+v", ov.Server)
	}
	if ov.Series == nil {
		t.Fatalf("overview series must be an array, not null")
	}
	if len(ov.Tunnels) != 1 || ov.Tunnels[0].Stats == nil || ov.Tunnels[0].Stats.Online {
		t.Fatalf("overview tunnel should be offline: %s", body)
	}
	// Ensure snake_case wire names.
	for _, key := range []string{
		`"uptime_sec"`, `"entry"`, `"role"`, `"clients_online"`,
		`"tunnels_enabled"`, `"active_streams"`, `"rx_bps"`, `"tx_bps"`, `"rx_bytes"`,
		`"relay"`, `"splice_enabled"`, `"pipe_capacity"`, `"splice_conns"`, `"copy_conns"`,
	} {
		if !strings.Contains(string(body), key) {
			t.Fatalf("overview missing %s: %s", key, body)
		}
	}
	var raw map[string]any
	if err := json.Unmarshal(body, &raw); err != nil {
		t.Fatalf("decode overview raw: %v", err)
	}
	serverObj, _ := raw["server"].(map[string]any)
	relayObj, ok := serverObj["relay"].(map[string]any)
	if !ok {
		t.Fatalf("overview server.relay missing: %s", body)
	}
	if relayObj["splice_enabled"] != false || relayObj["pipe_capacity"] != float64(0) ||
		relayObj["splice_conns"] != float64(0) || relayObj["copy_conns"] != float64(0) {
		t.Fatalf("unexpected offline relay: %v", relayObj)
	}
}

func TestDeleteClientCascadesTunnels(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	_, body := e.do(http.MethodPost, "/api/clients", map[string]string{"name": "home"}, token)
	var created struct {
		Client struct {
			ID string `json:"id"`
		} `json:"client"`
	}
	if err := json.Unmarshal(body, &created); err != nil {
		t.Fatalf("decode client: %v", err)
	}
	resp, body := e.do(http.MethodPost, "/api/tunnels", siteBody("web1", created.Client.ID,
		[]string{"app.example.com"}, "127.0.0.1:8080", "", ""), token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create tunnel: status %d body %s", resp.StatusCode, body)
	}

	resp, body = e.do(http.MethodDelete, "/api/clients/"+created.Client.ID, nil, token)
	if resp.StatusCode != http.StatusNoContent {
		t.Fatalf("delete client: status %d body %s", resp.StatusCode, body)
	}
	resp, body = e.do(http.MethodGet, "/api/tunnels", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("list tunnels: status %d", resp.StatusCode)
	}
	var list struct {
		Tunnels []map[string]any `json:"tunnels"`
	}
	if err := json.Unmarshal(body, &list); err != nil {
		t.Fatalf("decode tunnels: %v", err)
	}
	if len(list.Tunnels) != 0 {
		t.Fatalf("client tunnels should be deleted, got: %s", body)
	}
}

func TestTunnelKindValidation(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	// kind is required and must be site|port.
	resp, body := e.do(http.MethodPost, "/api/tunnels", map[string]any{
		"name": "no-kind", "client_id": "home",
		"domains": []string{"app.example.com"}, "local": "127.0.0.1:8080",
	}, token)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), "docs/spec-v3.md") {
		t.Fatalf("missing kind: status %d body %s", resp.StatusCode, body)
	}
	resp, body = e.do(http.MethodPost, "/api/tunnels", map[string]any{
		"kind": "bogus", "name": "bad-kind", "client_id": "home",
		"domains": []string{"app.example.com"},
	}, token)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), "invalid_request") {
		t.Fatalf("invalid kind: status %d body %s", resp.StatusCode, body)
	}

	// site: domains and at least one entry block are required.
	resp, body = e.do(http.MethodPost, "/api/tunnels", map[string]any{
		"kind": "site", "name": "no-domains", "client_id": "home",
		"http": map[string]any{"upstream": "127.0.0.1:8080"},
	}, token)
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("site without domains: status %d body %s", resp.StatusCode, body)
	}
	resp, body = e.do(http.MethodPost, "/api/tunnels", map[string]any{
		"kind": "site", "name": "no-blocks", "client_id": "home",
		"domains": []string{"app.example.com"},
	}, token)
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("site without entry blocks: status %d body %s", resp.StatusCode, body)
	}
	resp, body = e.do(http.MethodPost, "/api/tunnels", map[string]any{
		"kind": "site", "name": "bad-https", "client_id": "home",
		"domains": []string{"b.example.com"},
		"https":   map[string]any{"upstream": "127.0.0.1:443", "backend": "quic"},
	}, token)
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("invalid https.backend: status %d body %s", resp.StatusCode, body)
	}

	// http-only site: the https side is simply absent.
	resp, body = e.do(http.MethodPost, "/api/tunnels", siteBody("web-http", "home",
		[]string{"app.example.com"}, "127.0.0.1:8080", "", ""), token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("http-only site: status %d body %s", resp.StatusCode, body)
	}
	var created map[string]any
	if err := json.Unmarshal(body, &created); err != nil {
		t.Fatalf("decode site: %v", err)
	}
	if created["kind"] != "site" || created["http"] == nil {
		t.Fatalf("http-only site fields: %s", body)
	}
	if _, ok := created["https"]; ok {
		t.Fatalf("http-only site must not carry an https block: %s", body)
	}
	id, _ := created["id"].(string)

	// https-only site with backend defaulting to tls.
	resp, body = e.do(http.MethodPost, "/api/tunnels", siteBodyFull("tls-only", "home",
		[]string{"tls.example.com"}, nil, map[string]any{"upstream": "127.0.0.1:443"}), token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("https-only site: status %d body %s", resp.StatusCode, body)
	}
	raw := map[string]any{}
	if err := json.Unmarshal(body, &raw); err != nil {
		t.Fatalf("decode tls site: %v", err)
	}
	httpsBlock, _ := raw["https"].(map[string]any)
	if httpsBlock == nil || httpsBlock["backend"] != "tls" {
		t.Fatalf("https backend default = %v, want tls", raw["https"])
	}

	// Update site -> site adds the TLS side; the response stays one row.
	resp, body = e.do(http.MethodPut, "/api/tunnels/"+id, siteBody("web-http", "home",
		[]string{"app.example.com"}, "127.0.0.1:8080", "127.0.0.1:8443", "plain"), token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("update site: status %d body %s", resp.StatusCode, body)
	}
	if err := json.Unmarshal(body, &created); err != nil {
		t.Fatalf("decode updated site: %v", err)
	}
	if created["https"] == nil {
		t.Fatalf("updated site missing https block: %s", body)
	}
}

func TestPortKindTunnel(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	// bind_port and upstream are required for kind=port.
	resp, body := e.do(http.MethodPost, "/api/tunnels", map[string]any{
		"kind": "port", "name": "nas-ssh", "client_id": "home",
		"upstream": "127.0.0.1:22",
	}, token)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), "invalid_request") {
		t.Fatalf("port without bind_port: status %d body %s", resp.StatusCode, body)
	}
	resp, body = e.do(http.MethodPost, "/api/tunnels", map[string]any{
		"kind": "port", "name": "nas-ssh", "client_id": "home",
		"bind_port": 2222,
	}, token)
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("port without upstream: status %d body %s", resp.StatusCode, body)
	}
	resp, body = e.do(http.MethodPost, "/api/tunnels", map[string]any{
		"kind": "port", "name": "nas-ssh", "client_id": "home",
		"bind_port": 70000, "upstream": "127.0.0.1:22",
	}, token)
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("port with invalid bind_port: status %d body %s", resp.StatusCode, body)
	}

	// Valid tcp port mapping.
	bodyIn := portBody("nas-ssh", "home", 2222, "127.0.0.1:22")
	bodyIn["bind_addr"] = "127.0.0.1"
	resp, body = e.do(http.MethodPost, "/api/tunnels", bodyIn, token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create port tunnel: status %d body %s", resp.StatusCode, body)
	}
	var raw map[string]any
	if err := json.Unmarshal(body, &raw); err != nil {
		t.Fatalf("decode port tunnel: %v", err)
	}
	if raw["kind"] != "port" || raw["bind_port"] != float64(2222) ||
		raw["bind_addr"] != "127.0.0.1" || raw["proto"] != "tcp" ||
		raw["upstream"] != "127.0.0.1:22" {
		t.Fatalf("port tunnel fields: %s", body)
	}
	if domains, ok := raw["domains"].([]any); !ok || len(domains) != 0 {
		t.Fatalf("port tunnel domains should be []: %s", body)
	}
	statsObj, _ := raw["stats"].(map[string]any)
	if statsObj == nil {
		t.Fatalf("port tunnel missing stats: %s", body)
	}
	if _, ok := statsObj["error"]; !ok {
		t.Fatalf("port tunnel stats missing error field: %s", body)
	}
	id, _ := raw["id"].(string)

	// Update bind_port/bind_addr/proto.
	upd := portBody("nas-ssh", "home", 2223, "127.0.0.1:22")
	upd["bind_addr"] = "0.0.0.0"
	upd["proto"] = "udp"
	resp, body = e.do(http.MethodPut, "/api/tunnels/"+id, upd, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("update port tunnel: status %d body %s", resp.StatusCode, body)
	}
	raw = nil
	if err := json.Unmarshal(body, &raw); err != nil {
		t.Fatalf("decode updated port tunnel: %v", err)
	}
	if raw["bind_port"] != float64(2223) || raw["bind_addr"] != "0.0.0.0" || raw["proto"] != "udp" {
		t.Fatalf("updated port tunnel fields: %s", body)
	}

	// A site must not carry port fields.
	resp, body = e.do(http.MethodPost, "/api/tunnels", map[string]any{
		"kind": "site", "name": "web-ignore", "client_id": "home",
		"bind_port": 2223, "bind_addr": "127.0.0.1",
		"domains": []string{"app.example.com"},
		"http":    map[string]any{"upstream": "127.0.0.1:8080"},
	}, token)
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("site with bind_port: status %d body %s", resp.StatusCode, body)
	}

	// ServerConfig carries the port mapping as one kind=port entry.
	sc, err := supervisor.BuildConfig(e.st, e.cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if sc.PortRange != "" {
		t.Fatalf("unexpected port_range: %q", sc.PortRange)
	}
	found := false
	for _, tc := range sc.Tunnels {
		if tc.Name == "nas-ssh" {
			found = true
			if tc.Kind != "port" || tc.BindPort == nil || *tc.BindPort != 2223 ||
				tc.BindAddr != "0.0.0.0" || tc.Proto != "udp" || tc.Local != "127.0.0.1:22" {
				t.Fatalf("server config port tunnel: %+v", tc)
			}
		}
	}
	if !found {
		t.Fatalf("port tunnel missing from server config: %+v", sc.Tunnels)
	}
}

func TestPortRangeRestriction(t *testing.T) {
	e := newTestEnvWith(t, func(c *config.Config) { c.PortRange = "10000-20000" })
	token := e.login("admin", "admin123")

	resp, body := e.do(http.MethodPost, "/api/tunnels", portBody("nas-ssh", "home", 2222, "127.0.0.1:22"), token)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), "port_not_allowed") {
		t.Fatalf("bind_port outside port_range: status %d body %s", resp.StatusCode, body)
	}

	resp, body = e.do(http.MethodPost, "/api/tunnels", portBody("nas-ssh", "home", 15000, "127.0.0.1:22"), token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("bind_port inside port_range: status %d body %s", resp.StatusCode, body)
	}
	sc, err := supervisor.BuildConfig(e.st, e.cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if sc.PortRange != "10000-20000" {
		t.Fatalf("server config port_range = %q", sc.PortRange)
	}

	// settings.port_range is honored when config port_range is empty.
	e2 := newTestEnv(t)
	token2 := e2.login("admin", "admin123")
	if err := e2.st.SetSetting("port_range", "30000-30010"); err != nil {
		t.Fatalf("set port_range setting: %v", err)
	}
	resp, body = e2.do(http.MethodPost, "/api/tunnels", portBody("db", "home", 15000, "127.0.0.1:3306"), token2)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), "port_not_allowed") {
		t.Fatalf("settings port_range rejection: status %d body %s", resp.StatusCode, body)
	}
	resp, body = e2.do(http.MethodPost, "/api/tunnels", portBody("db", "home", 30005, "127.0.0.1:3306"), token2)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("settings port_range allow: status %d body %s", resp.StatusCode, body)
	}
	sc2, err := supervisor.BuildConfig(e2.st, e2.cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if sc2.PortRange != "30000-30010" {
		t.Fatalf("settings port_range in server config = %q", sc2.PortRange)
	}
}

func TestSettingsReadWriteAndApply(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	resp, body := e.do(http.MethodGet, "/api/settings", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET settings: status %d body %s", resp.StatusCode, body)
	}
	var envelope struct {
		Settings api.SettingsDTO `json:"settings"`
	}
	if err := json.Unmarshal(body, &envelope); err != nil {
		t.Fatalf("decode settings: %v", err)
	}
	want := api.SettingsDTO{
		TunnelListen:      []string{"0.0.0.0:5000"},
		PublicHTTPListen:  []string{"0.0.0.0:80"},
		PublicHTTPSListen: []string{"0.0.0.0:443"},
		PoolTarget:        32, PoolLow: 8, PoolMax: 128,
		HTTPIdlePerTunnel: 32, PortRange: "", HeartbeatSec: 15,
		// update_url falls back to the TOML default; the self-hosted pair is
		// empty in the test env.
		UpdateURL:             config.DefaultUpdateURL,
		UpdateIntervalSec:     3600,
		UpdateTimeoutSec:      300,
		UpdateStallTimeoutSec: 60,
		UpdateKeepBackups:     1,
		UpdateCheckInsecure:   false,
	}
	if !reflect.DeepEqual(envelope.Settings, want) {
		t.Fatalf("GET settings = %+v, want %+v", envelope.Settings, want)
	}

	// PUT a subset: unspecified fields stay unchanged.
	resp, body = e.do(http.MethodPut, "/api/settings", map[string]any{
		"pool_target":              64,
		"pool_low":                 16,
		"port_range":               "10000-20000",
		"heartbeat_sec":            20,
		"update_interval_sec":      120,
		"update_timeout_sec":       90,
		"update_stall_timeout_sec": 30,
		"update_keep_backups":      3,
		"update_check_insecure":    true,
	}, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("PUT settings: status %d body %s", resp.StatusCode, body)
	}
	if err := json.Unmarshal(body, &envelope); err != nil {
		t.Fatalf("decode PUT settings: %v", err)
	}
	if envelope.Settings.PoolTarget != 64 || envelope.Settings.PoolLow != 16 ||
		envelope.Settings.PortRange != "10000-20000" || envelope.Settings.HeartbeatSec != 20 {
		t.Fatalf("PUT response not updated: %+v", envelope.Settings)
	}
	if envelope.Settings.UpdateIntervalSec != 120 || envelope.Settings.UpdateTimeoutSec != 90 ||
		envelope.Settings.UpdateStallTimeoutSec != 30 || envelope.Settings.UpdateKeepBackups != 3 ||
		!envelope.Settings.UpdateCheckInsecure {
		t.Fatalf("PUT response update policy not updated: %+v", envelope.Settings)
	}
	if !reflect.DeepEqual(envelope.Settings.TunnelListen, []string{"0.0.0.0:5000"}) ||
		!reflect.DeepEqual(envelope.Settings.PublicHTTPListen, []string{"0.0.0.0:80"}) ||
		!reflect.DeepEqual(envelope.Settings.PublicHTTPSListen, []string{"0.0.0.0:443"}) ||
		envelope.Settings.PoolMax != 128 ||
		envelope.Settings.HTTPIdlePerTunnel != 32 {
		t.Fatalf("PUT changed unspecified fields: %+v", envelope.Settings)
	}

	// GET reads back persisted settings.
	resp, body = e.do(http.MethodGet, "/api/settings", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET settings after PUT: status %d", resp.StatusCode)
	}
	if err := json.Unmarshal(body, &envelope); err != nil {
		t.Fatalf("decode settings: %v", err)
	}
	if envelope.Settings.PoolTarget != 64 || envelope.Settings.PoolLow != 16 ||
		envelope.Settings.PortRange != "10000-20000" || envelope.Settings.HeartbeatSec != 20 {
		t.Fatalf("GET settings after PUT = %+v", envelope.Settings)
	}
	if envelope.Settings.UpdateIntervalSec != 120 || envelope.Settings.UpdateTimeoutSec != 90 ||
		envelope.Settings.UpdateStallTimeoutSec != 30 || envelope.Settings.UpdateKeepBackups != 3 ||
		!envelope.Settings.UpdateCheckInsecure {
		t.Fatalf("GET settings update policy after PUT = %+v", envelope.Settings)
	}
	if v, ok, err := e.st.GetSetting("pool_target"); err != nil || !ok || v != "64" {
		t.Fatalf("settings table pool_target = %q ok=%v err=%v", v, ok, err)
	}

	// The config sent via apply must reflect the new settings.
	sc, err := supervisor.BuildConfig(e.st, e.cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if sc.PoolTarget != 64 || sc.PoolLow != 16 || sc.PortRange != "10000-20000" ||
		sc.HeartbeatSec != 20 || sc.PoolMax != 128 {
		t.Fatalf("apply config not updated from settings: %+v", sc)
	}

	// Change entry lists and other fields; apply and overview must follow.
	resp, body = e.do(http.MethodPut, "/api/settings", map[string]any{
		"tunnel_listen":        []string{"127.0.0.1:15000"},
		"public_http_listen":   []string{"127.0.0.1:18091"},
		"public_https_listen":  []string{"127.0.0.1:18444"},
		"pool_max":             96,
		"http_idle_per_tunnel": 48,
	}, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("PUT settings entry lists: status %d body %s", resp.StatusCode, body)
	}
	sc, err = supervisor.BuildConfig(e.st, e.cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if !reflect.DeepEqual(sc.TunnelListen, []string{"127.0.0.1:15000"}) ||
		!reflect.DeepEqual(sc.PublicHTTPListen, []string{"127.0.0.1:18091"}) ||
		!reflect.DeepEqual(sc.PublicHTTPSListen, []string{"127.0.0.1:18444"}) ||
		sc.PoolMax != 96 || sc.HTTPIdlePerTunnel != 48 {
		t.Fatalf("apply config entry/pool fields not updated: %+v", sc)
	}
	resp, body = e.do(http.MethodGet, "/api/overview", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("overview: status %d", resp.StatusCode)
	}
	var ov api.Overview
	if err := json.Unmarshal(body, &ov); err != nil {
		t.Fatalf("decode overview: %v", err)
	}
	if len(ov.Server.Entry) != 3 || ov.Server.Entry[0].Role != "tunnel" ||
		ov.Server.Entry[0].Addr != "127.0.0.1:15000" ||
		ov.Server.Entry[1].Role != "public_http" || ov.Server.Entry[2].Role != "public_https" {
		t.Fatalf("overview entry not from settings: %+v", ov.Server.Entry)
	}
}

func TestSettingsValidationRejected(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	cases := []map[string]any{
		{"tunnel_listen": []string{"not-host-port"}},
		{"tunnel_listen": []string{}},
		{"tunnel_listen": []string{"0.0.0.0:5000", "0.0.0.0:5000"}},
		{"tunnel_listen": []string{"0.0.0.0:5000"}, "public_http_listen": []string{"0.0.0.0:5000"}},
		{"public_http_listen": []string{"127.0.0.1:18080"}, "public_https_listen": []string{"127.0.0.1:18080"}},
		{"tunnel_listen": []string{"0.0.0.0:8080"}}, // console port
		{"public_http_listen": []string{"not-host-port"}},
		{"public_https_listen": []string{"not-host-port"}},
		{"pool_target": 0},
		{"pool_low": 0},
		{"pool_max": 16}, // less than default pool_target=32
		{"http_idle_per_tunnel": 0},
		{"heartbeat_sec": -1},
		{"port_range": "bad"},
		{"pool_target": 200}, // greater than default pool_max=128
		{"update_interval_sec": 59},
		{"update_interval_sec": 86401},
		{"update_timeout_sec": 0},
		{"update_timeout_sec": 3601},
		{"update_stall_timeout_sec": 0},
		{"update_stall_timeout_sec": 601},
		{"update_keep_backups": -1},
		{"update_keep_backups": 11},
	}
	for _, patch := range cases {
		resp, body := e.do(http.MethodPut, "/api/settings", patch, token)
		if resp.StatusCode != http.StatusBadRequest {
			t.Fatalf("PUT %v: status %d body %s", patch, resp.StatusCode, body)
		}
		var errEnv struct {
			Error struct {
				Code    string `json:"code"`
				Message string `json:"message"`
			} `json:"error"`
		}
		if err := json.Unmarshal(body, &errEnv); err != nil ||
			errEnv.Error.Code == "" || errEnv.Error.Message == "" {
			t.Fatalf("PUT %v: invalid error body %s", patch, body)
		}
	}

	// Failed validation must not persist anything.
	resp, body := e.do(http.MethodGet, "/api/settings", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET settings: status %d", resp.StatusCode)
	}
	var envelope struct {
		Settings api.SettingsDTO `json:"settings"`
	}
	if err := json.Unmarshal(body, &envelope); err != nil {
		t.Fatalf("decode settings: %v", err)
	}
	if envelope.Settings.PoolTarget != 32 || envelope.Settings.PoolLow != 8 ||
		envelope.Settings.PoolMax != 128 || envelope.Settings.PortRange != "" {
		t.Fatalf("failed validation changed settings: %+v", envelope.Settings)
	}
}

func TestEntryListsAndReservedPorts(t *testing.T) {
	e := newTestEnvWith(t, func(c *config.Config) {
		c.TunnelListen = []string{"127.0.0.1:15000"}
		c.PublicHTTPListen = []string{"127.0.0.1:18091"}
		c.PublicHTTPSListen = []string{"127.0.0.1:18444"}
	})
	token := e.login("admin", "admin123")

	// Both lists are reserved for port mode.
	for _, port := range []int{15000, 18091, 18444} {
		resp, body := e.do(http.MethodPost, "/api/tunnels", portBody("p-reserved", "home", port, "127.0.0.1:8080"), token)
		if resp.StatusCode != http.StatusBadRequest ||
			!strings.Contains(string(body), "port_reserved") {
			t.Fatalf("entry port %d should be reserved: status %d body %s", port, resp.StatusCode, body)
		}
	}

	// Overview reports both lists with their roles while the data plane is off.
	resp, body := e.do(http.MethodGet, "/api/overview", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("overview: status %d", resp.StatusCode)
	}
	var ov api.Overview
	if err := json.Unmarshal(body, &ov); err != nil {
		t.Fatalf("decode overview: %v", err)
	}
	if len(ov.Server.Entry) != 3 {
		t.Fatalf("overview entry = %+v", ov.Server.Entry)
	}
	if ov.Server.Entry[0].Role != "tunnel" || ov.Server.Entry[0].Addr != "127.0.0.1:15000" {
		t.Fatalf("tunnel entry = %+v", ov.Server.Entry[0])
	}
	if ov.Server.Entry[1].Role != "public_http" || ov.Server.Entry[2].Role != "public_https" {
		t.Fatalf("public entry roles = %+v", ov.Server.Entry[1:])
	}

	// Removing an address from the plaintext group releases its port.
	resp, body = e.do(http.MethodPut, "/api/settings", map[string]any{
		"public_http_listen": []string{},
	}, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("PUT public_http_listen: status %d body %s", resp.StatusCode, body)
	}
	resp, body = e.do(http.MethodPost, "/api/tunnels", portBody("p-freed", "home", 18091, "127.0.0.1:8080"), token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("freed public port should be usable: status %d body %s", resp.StatusCode, body)
	}
	var created struct {
		ID string `json:"id"`
	}
	if err := json.Unmarshal(body, &created); err != nil {
		t.Fatalf("decode tunnel: %v", err)
	}
	resp, _ = e.do(http.MethodDelete, "/api/tunnels/"+created.ID, nil, token)
	if resp.StatusCode != http.StatusNoContent {
		t.Fatalf("delete tunnel: status %d", resp.StatusCode)
	}

	// A tunnel_listen address is still reserved.
	resp, body = e.do(http.MethodPost, "/api/tunnels", portBody("p-tunnel", "home", 15000, "127.0.0.1:8080"), token)
	if resp.StatusCode != http.StatusBadRequest ||
		!strings.Contains(string(body), "port_reserved") {
		t.Fatalf("tunnel port must stay reserved: status %d body %s", resp.StatusCode, body)
	}

	// Both groups may be emptied entirely (tunnel-only server).
	resp, body = e.do(http.MethodPut, "/api/settings", map[string]any{
		"public_http_listen":  []string{},
		"public_https_listen": []string{},
	}, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("PUT empty public groups: status %d body %s", resp.StatusCode, body)
	}
	sc, err := supervisor.BuildConfig(e.st, e.cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if len(sc.PublicHTTPListen) != 0 || len(sc.PublicHTTPSListen) != 0 {
		t.Fatalf("public groups should be empty: %v / %v", sc.PublicHTTPListen, sc.PublicHTTPSListen)
	}
}

func TestVersionEndpoint(t *testing.T) {
	e := newTestEnv(t)

	resp, _ := e.do(http.MethodGet, "/api/version", nil, "")
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("version without token: status %d", resp.StatusCode)
	}
	token := e.login("admin", "admin123")
	resp, body := e.do(http.MethodGet, "/api/version", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET version: status %d body %s", resp.StatusCode, body)
	}
	for _, key := range []string{
		`"version"`, `"state"`, `"current_version"`, `"latest_version"`, `"latest_client_version"`,
		`"last_checked_at"`, `"last_updated_at"`, `"last_error"`, `"note"`, `"check_url"`,
	} {
		if !strings.Contains(string(body), key) {
			t.Fatalf("version response missing %s: %s", key, body)
		}
	}
	var env struct {
		Version updater.Status `json:"version"`
	}
	if err := json.Unmarshal(body, &env); err != nil {
		t.Fatalf("decode version: %v", err)
	}
	if env.Version.State != updater.StateIdle || env.Version.CurrentVersion == "" {
		t.Fatalf("unexpected default version status: %+v", env.Version)
	}

	up := updater.New(updater.Options{
		URL:            "",
		CurrentVersion: "v9.0.0",
		BinaryPath:     filepath.Join(t.TempDir(), "pierce-server"),
		Logger:         slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	e.apiSrv.SetUpdater(up)
	resp, body = e.do(http.MethodGet, "/api/version", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET version with updater: status %d", resp.StatusCode)
	}
	if err := json.Unmarshal(body, &env); err != nil {
		t.Fatalf("decode version: %v", err)
	}
	if env.Version.CurrentVersion != "v9.0.0" || env.Version.CheckURL != "" ||
		!strings.Contains(env.Version.Note, "disabled") {
		t.Fatalf("unexpected disabled updater status: %+v", env.Version)
	}
	// The client version channel is always present, empty when unknown.
	if env.Version.LatestClientVersion != "" {
		t.Fatalf("latest_client_version = %q, want empty without an update source", env.Version.LatestClientVersion)
	}
	// Disabled updater -> POST /api/version/check 409 update_disabled.
	resp, body = e.do(http.MethodPost, "/api/version/check", nil, token)
	if resp.StatusCode != http.StatusConflict || !strings.Contains(string(body), `"update_disabled"`) {
		t.Fatalf("POST version/check disabled: status %d body %s", resp.StatusCode, body)
	}

	// No updater attached at all -> 409 too.
	e.apiSrv.SetUpdater(nil)
	resp, body = e.do(http.MethodPost, "/api/version/check", nil, token)
	if resp.StatusCode != http.StatusConflict || !strings.Contains(string(body), `"update_disabled"`) {
		t.Fatalf("POST version/check nil updater: status %d body %s", resp.StatusCode, body)
	}

	// Enabled updater (not started): first trigger 202 accepted=true, second 202 accepted=false.
	up2 := updater.New(updater.Options{
		URL:            "https://example.com/manifest.json",
		CurrentVersion: "v9.0.0",
		BinaryPath:     filepath.Join(t.TempDir(), "pierce-server"),
		Logger:         slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	e.apiSrv.SetUpdater(up2)
	resp, body = e.do(http.MethodPost, "/api/version/check", nil, token)
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("POST version/check: status %d body %s", resp.StatusCode, body)
	}
	var checkResp struct {
		Version  updater.Status `json:"version"`
		Accepted bool           `json:"accepted"`
	}
	if err := json.Unmarshal(body, &checkResp); err != nil {
		t.Fatalf("decode version/check: %v", err)
	}
	if !checkResp.Accepted || checkResp.Version.CurrentVersion != "v9.0.0" ||
		checkResp.Version.CheckURL != "https://example.com/manifest.json" {
		t.Fatalf("unexpected version/check response: %+v", checkResp)
	}
	resp, body = e.do(http.MethodPost, "/api/version/check", nil, token)
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("second POST version/check: status %d body %s", resp.StatusCode, body)
	}
	if err := json.Unmarshal(body, &checkResp); err != nil {
		t.Fatalf("decode second version/check: %v", err)
	}
	if checkResp.Accepted {
		t.Fatalf("second POST version/check should be coalesced (accepted=false): %s", body)
	}
}

func TestPasswordChange(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	// Wrong old password.
	resp, body := e.do(http.MethodPost, "/api/auth/password", map[string]string{
		"old_password": "wrong-password",
		"new_password": "newpassword123",
	}, token)
	if resp.StatusCode != http.StatusUnauthorized || !strings.Contains(string(body), `"invalid_credentials"`) {
		t.Fatalf("change password wrong old: status %d body %s", resp.StatusCode, body)
	}

	// New password too short.
	resp, body = e.do(http.MethodPost, "/api/auth/password", map[string]string{
		"old_password": "admin123",
		"new_password": "short",
	}, token)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), `"invalid_request"`) {
		t.Fatalf("change password short: status %d body %s", resp.StatusCode, body)
	}

	// Success -> 204.
	resp, body = e.do(http.MethodPost, "/api/auth/password", map[string]string{
		"old_password": "admin123",
		"new_password": "newpassword123",
	}, token)
	if resp.StatusCode != http.StatusNoContent || len(body) != 0 {
		t.Fatalf("change password: status %d body %s", resp.StatusCode, body)
	}

	// Old password no longer works.
	resp, _ = e.do(http.MethodPost, "/api/auth/login", map[string]string{
		"username": "admin",
		"password": "admin123",
	}, "")
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("login with old password: status %d", resp.StatusCode)
	}
	// New password works.
	newToken := e.login("admin", "newpassword123")
	if newToken == "" {
		t.Fatalf("login with new password failed")
	}
}

func TestCertsAndStaticFallback(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	certPEM, keyPEM := makeSelfSignedCert(t, "app.example.com")

	// Invalid PEM -> 400.
	resp, body := e.do(http.MethodPost, "/api/certs", map[string]string{
		"domain":   "bad.example.com",
		"cert_pem": "not a pem",
		"key_pem":  "not a pem",
	}, token)
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("invalid cert: status %d body %s", resp.StatusCode, body)
	}

	resp, body = e.do(http.MethodPost, "/api/certs", map[string]string{
		"domain":   "app.example.com",
		"cert_pem": certPEM,
		"key_pem":  keyPEM,
	}, token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create cert: status %d body %s", resp.StatusCode, body)
	}
	var cert api.CertDTO
	if err := json.Unmarshal(body, &cert); err != nil {
		t.Fatalf("decode cert: %v", err)
	}
	if cert.ID == "" || cert.Domain != "app.example.com" || cert.NotAfter == nil || *cert.NotAfter <= time.Now().Unix() {
		t.Fatalf("unexpected cert: %+v body %s", cert, body)
	}
	if strings.Contains(string(body), "BEGIN CERTIFICATE") || strings.Contains(string(body), "PRIVATE KEY") {
		t.Fatalf("cert response leaked PEM: %s", body)
	}
	if _, err := os.Stat(filepath.Join(e.cfg.DataDir, "certs", cert.ID+".crt")); err != nil {
		t.Fatalf("cert file not written: %v", err)
	}
	if _, err := os.Stat(filepath.Join(e.cfg.DataDir, "certs", cert.ID+".key")); err != nil {
		t.Fatalf("key file not written: %v", err)
	}

	// Config build points at the persisted files.
	sc, err := supervisor.BuildConfig(e.st, e.cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if sc.PoolTarget != 32 || sc.PoolLow != 8 || sc.PoolMax != 128 || sc.HTTPIdlePerTunnel != 32 {
		t.Fatalf("server config pool fields: %+v", sc)
	}
	if len(sc.Certs) != 1 || sc.Certs[0].Domain != "app.example.com" || !filepath.IsAbs(sc.Certs[0].CertFile) {
		t.Fatalf("server config certs: %+v", sc.Certs)
	}

	resp, _ = e.do(http.MethodDelete, "/api/certs/"+cert.ID, nil, token)
	if resp.StatusCode != http.StatusNoContent {
		t.Fatalf("delete cert: status %d", resp.StatusCode)
	}

	// Static SPA fallback: index.html must be no-cache.
	resp, body = e.do(http.MethodGet, "/", nil, "")
	if resp.StatusCode != http.StatusOK || !strings.Contains(string(body), "pierce-console") {
		t.Fatalf("GET /: status %d body %s", resp.StatusCode, body)
	}
	if cc := resp.Header.Get("Cache-Control"); !strings.Contains(cc, "no-cache") {
		t.Fatalf("GET / Cache-Control = %q, want no-cache", cc)
	}
	resp, body = e.do(http.MethodGet, "/tunnels/123", nil, "")
	if resp.StatusCode != http.StatusOK || !strings.Contains(string(body), "pierce-console") {
		t.Fatalf("SPA fallback: status %d body %s", resp.StatusCode, body)
	}
	if cc := resp.Header.Get("Cache-Control"); !strings.Contains(cc, "no-cache") {
		t.Fatalf("SPA fallback Cache-Control = %q, want no-cache", cc)
	}
	// Navigation path without an extension also falls back.
	resp, body = e.do(http.MethodGet, "/tunnels", nil, "")
	if resp.StatusCode != http.StatusOK || !strings.Contains(string(body), "pierce-console") {
		t.Fatalf("SPA fallback /tunnels: status %d body %s", resp.StatusCode, body)
	}
	// A missing hashed asset must 404, never return index.html as text/html.
	resp, body = e.do(http.MethodGet, "/assets/not-exist.js", nil, "")
	if resp.StatusCode != http.StatusNotFound {
		t.Fatalf("missing asset: status %d body %s", resp.StatusCode, body)
	}
	if ct := resp.Header.Get("Content-Type"); strings.Contains(ct, "text/html") {
		t.Fatalf("missing asset must not be HTML, Content-Type = %q", ct)
	}
	// Real hashed assets under /assets/ are immutable.
	resp, body = e.do(http.MethodGet, "/assets/index-abc123.js", nil, "")
	if resp.StatusCode != http.StatusOK || !strings.Contains(string(body), "asset") {
		t.Fatalf("hashed asset: status %d body %s", resp.StatusCode, body)
	}
	if cc := resp.Header.Get("Cache-Control"); !strings.Contains(cc, "immutable") {
		t.Fatalf("hashed asset Cache-Control = %q, want immutable", cc)
	}
	resp, body = e.do(http.MethodGet, "/app.js", nil, "")
	if resp.StatusCode != http.StatusOK || !strings.Contains(string(body), "pierce") {
		t.Fatalf("static asset: status %d body %s", resp.StatusCode, body)
	}
	if cc := resp.Header.Get("Cache-Control"); !strings.Contains(cc, "no-cache") {
		t.Fatalf("static asset Cache-Control = %q, want no-cache", cc)
	}
	// Unknown /api path with auth -> JSON 404.
	resp, body = e.do(http.MethodGet, "/api/nope", nil, token)
	if resp.StatusCode != http.StatusNotFound || !strings.Contains(string(body), `"not_found"`) {
		t.Fatalf("unknown api: status %d body %s", resp.StatusCode, body)
	}
}

func makeSelfSignedCert(t *testing.T, domain string) (certPEM, keyPEM string) {
	t.Helper()
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatalf("generate key: %v", err)
	}
	tmpl := &x509.Certificate{
		SerialNumber:          big.NewInt(1),
		Subject:               pkix.Name{CommonName: domain},
		DNSNames:              []string{domain},
		NotBefore:             time.Now().Add(-time.Hour),
		NotAfter:              time.Now().Add(24 * time.Hour),
		KeyUsage:              x509.KeyUsageDigitalSignature | x509.KeyUsageKeyEncipherment,
		ExtKeyUsage:           []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
		BasicConstraintsValid: true,
	}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, tmpl, &key.PublicKey, key)
	if err != nil {
		t.Fatalf("create certificate: %v", err)
	}
	certPEM = string(pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}))
	keyDER, err := x509.MarshalPKCS8PrivateKey(key)
	if err != nil {
		t.Fatalf("marshal key: %v", err)
	}
	keyPEM = string(pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: keyDER}))
	return certPEM, keyPEM
}

func TestClientUpdateEndpoints(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	createClient := func(name string) string {
		t.Helper()
		resp, body := e.do(http.MethodPost, "/api/clients", map[string]string{"name": name}, token)
		if resp.StatusCode != http.StatusCreated {
			t.Fatalf("create client %s: status %d body %s", name, resp.StatusCode, body)
		}
		var out struct {
			Client struct {
				ID string `json:"id"`
			} `json:"client"`
		}
		if err := json.Unmarshal(body, &out); err != nil {
			t.Fatalf("decode created client: %v", err)
		}
		return out.Client.ID
	}
	a := createClient("a")
	b := createClient("b")

	// No updater -> 409 update_disabled.
	resp, body := e.do(http.MethodPost, "/api/clients/"+a+"/update", nil, token)
	if resp.StatusCode != http.StatusConflict || !strings.Contains(string(body), `"update_disabled"`) {
		t.Fatalf("single update without updater: status %d body %s", resp.StatusCode, body)
	}
	resp, body = e.do(http.MethodPost, "/api/clients/update", nil, token)
	if resp.StatusCode != http.StatusConflict || !strings.Contains(string(body), `"update_disabled"`) {
		t.Fatalf("bulk update without updater: status %d body %s", resp.StatusCode, body)
	}

	// Empty update_url -> 409 update_disabled.
	disabled := updater.New(updater.Options{
		URL: "", CurrentVersion: "v1.0.0",
		BinaryPath: filepath.Join(t.TempDir(), "pierce-server"),
		Logger:     slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	e.apiSrv.SetUpdater(disabled)
	resp, body = e.do(http.MethodPost, "/api/clients/"+a+"/update", nil, token)
	if resp.StatusCode != http.StatusConflict || !strings.Contains(string(body), `"update_disabled"`) {
		t.Fatalf("single update disabled: status %d body %s", resp.StatusCode, body)
	}

	// Manifest fetch failure -> 502 manifest_failed with reason.
	bad := updater.New(updater.Options{
		URL: "https://127.0.0.1:1/manifest.json", Timeout: time.Second,
		Insecure: true, CurrentVersion: "v1.0.0",
		BinaryPath: filepath.Join(t.TempDir(), "pierce-server"),
		Logger:     slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	e.apiSrv.SetUpdater(bad)
	resp, body = e.do(http.MethodPost, "/api/clients/"+a+"/update", nil, token)
	if resp.StatusCode != http.StatusBadGateway || !strings.Contains(string(body), `"manifest_failed"`) ||
		!strings.Contains(string(body), `"message"`) {
		t.Fatalf("single update manifest failure: status %d body %s", resp.StatusCode, body)
	}

	// Fake manifest served over TLS (insecure skip verify as configured).
	assetName := "pierce-client-v1.5.0-linux-x86_64.tar.gz"
	sha := strings.Repeat("c", 64)
	manifest := map[string]any{
		"schema": 1, "version": "v1.5.0", "url_base": "https://example.com/download/v1.5.0",
		"targets": []map[string]any{{
			"id": updater.CurrentTargetID(),
			"client": map[string]any{
				"name": assetName, "sha256": sha, "size": 1234,
			},
		}},
	}
	manifestSrv := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/manifest.json" {
			http.NotFound(w, r)
			return
		}
		_ = json.NewEncoder(w).Encode(manifest)
	}))
	defer manifestSrv.Close()
	up := updater.New(updater.Options{
		URL: manifestSrv.URL + "/manifest.json", Timeout: 5 * time.Second,
		Insecure: true, CurrentVersion: "v1.0.0", TargetID: updater.CurrentTargetID(),
		BinaryPath: filepath.Join(t.TempDir(), "pierce-server"),
		Logger:     slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	e.apiSrv.SetUpdater(up)

	type updateView struct {
		State         string `json:"state"`
		TargetVersion string `json:"target_version"`
		Error         string `json:"error"`
		RequestedAt   int64  `json:"requested_at"`
		UpdatedAt     int64  `json:"updated_at"`
	}
	type clientView struct {
		ID     string      `json:"id"`
		Update *updateView `json:"update"`
	}
	listClients := func() map[string]clientView {
		t.Helper()
		resp, body := e.do(http.MethodGet, "/api/clients", nil, token)
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("list clients: status %d body %s", resp.StatusCode, body)
		}
		var out struct {
			Clients []clientView `json:"clients"`
		}
		if err := json.Unmarshal(body, &out); err != nil {
			t.Fatalf("decode clients: %v", err)
		}
		m := make(map[string]clientView, len(out.Clients))
		for _, c := range out.Clients {
			m[c.ID] = c
		}
		return m
	}
	type updateResponse struct {
		Version   string `json:"version"`
		Requested int    `json:"requested"`
		Skipped   []struct {
			ID     string `json:"id"`
			Reason string `json:"reason"`
		} `json:"skipped"`
	}

	// Single client request -> 202 requested=1.
	resp, body = e.do(http.MethodPost, "/api/clients/"+a+"/update", nil, token)
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("single update: status %d body %s", resp.StatusCode, body)
	}
	var single updateResponse
	if err := json.Unmarshal(body, &single); err != nil {
		t.Fatalf("decode single update: %v", err)
	}
	if single.Version != "v1.5.0" || single.Requested != 1 || len(single.Skipped) != 0 {
		t.Fatalf("single update response = %+v body %s", single, body)
	}

	clients := listClients()
	if clients[a].Update == nil {
		t.Fatalf("client %s missing update status", a)
	}
	if u := clients[a].Update; u.State != "requested" || u.TargetVersion != "v1.5.0" ||
		u.RequestedAt == 0 || u.UpdatedAt != 0 || u.Error != "" {
		t.Fatalf("client %s update status = %+v", a, u)
	}
	if clients[b].Update != nil {
		t.Fatalf("client %s should not have update status: %+v", b, clients[b].Update)
	}

	// Directive merged into apply config uses the manifest client asset.
	sc := supervisor.ServerConfig{Clients: []supervisor.ClientCred{{ID: a}, {ID: b}}}
	e.updates.Merge(&sc)
	if sc.Clients[0].Update == nil {
		t.Fatalf("apply config missing merged update directive")
	}
	got := sc.Clients[0].Update
	if got.Version != "v1.5.0" || got.URL != "https://example.com/download/v1.5.0/"+assetName ||
		got.SHA256 != sha || got.Size != 1234 || got.TimeoutSec != 5 {
		t.Fatalf("merged directive = %+v", got)
	}
	if sc.Clients[1].Update != nil {
		t.Fatalf("unrelated client got directive: %+v", sc.Clients[1].Update)
	}

	// DELETE pending directive -> 204 and status removed.
	resp, body = e.do(http.MethodDelete, "/api/clients/"+a+"/update", nil, token)
	if resp.StatusCode != http.StatusNoContent {
		t.Fatalf("cancel pending update: status %d body %s", resp.StatusCode, body)
	}
	if listClients()[a].Update != nil {
		t.Fatalf("cancelled update status should be gone")
	}

	// Bulk update with explicit ids: existing clients requested, missing skipped.
	resp, body = e.do(http.MethodPost, "/api/clients/update", map[string]any{"ids": []string{a, b, "missing"}}, token)
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("bulk update: status %d body %s", resp.StatusCode, body)
	}
	var bulk updateResponse
	if err := json.Unmarshal(body, &bulk); err != nil {
		t.Fatalf("decode bulk update: %v", err)
	}
	if bulk.Version != "v1.5.0" || bulk.Requested != 2 || len(bulk.Skipped) != 1 ||
		bulk.Skipped[0].ID != "missing" || bulk.Skipped[0].Reason != "not_found" {
		t.Fatalf("bulk update response = %+v body %s", bulk, body)
	}
	clients = listClients()
	for _, id := range []string{a, b} {
		if clients[id].Update == nil || clients[id].Update.State != "requested" ||
			clients[id].Update.TargetVersion != "v1.5.0" {
			t.Fatalf("client %s update = %+v", id, clients[id].Update)
		}
	}

	// Bulk update with no body: only online clients requested; offline skipped.
	resp, body = e.do(http.MethodPost, "/api/clients/update", nil, token)
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("bulk default update: status %d body %s", resp.StatusCode, body)
	}
	bulk = updateResponse{}
	if err := json.Unmarshal(body, &bulk); err != nil {
		t.Fatalf("decode bulk default update: %v", err)
	}
	if bulk.Requested != 0 || len(bulk.Skipped) != 2 {
		t.Fatalf("bulk default (all offline) response = %+v body %s", bulk, body)
	}
	for _, s := range bulk.Skipped {
		if s.Reason != "offline" {
			t.Fatalf("skipped reason = %q, want offline", s.Reason)
		}
	}

	// Unknown client -> 404.
	resp, body = e.do(http.MethodPost, "/api/clients/nope/update", nil, token)
	if resp.StatusCode != http.StatusNotFound {
		t.Fatalf("update unknown client: status %d body %s", resp.StatusCode, body)
	}

	// Client reported updating -> DELETE 409 update_in_progress.
	e.updates.ObserveStats(supervisor.StatsSnapshot{Clients: map[string]supervisor.ClientStats{
		a: {Online: true, Update: &supervisor.ClientUpdateReport{State: supervisor.ClientUpdateUpdating, TargetVersion: "v1.5.0"}},
	}})
	resp, body = e.do(http.MethodDelete, "/api/clients/"+a+"/update", nil, token)
	if resp.StatusCode != http.StatusConflict || !strings.Contains(string(body), `"update_in_progress"`) {
		t.Fatalf("cancel in-progress update: status %d body %s", resp.StatusCode, body)
	}
	if u := listClients()[a].Update; u == nil || u.State != "updating" {
		t.Fatalf("in-progress update status = %+v", u)
	}

	// Client reported failed -> status failed keeps error, then DELETE cancels.
	e.updates.ObserveStats(supervisor.StatsSnapshot{Clients: map[string]supervisor.ClientStats{
		a: {Online: true, Update: &supervisor.ClientUpdateReport{State: supervisor.ClientUpdateFailed, TargetVersion: "v1.5.0", Error: "sha256 mismatch"}},
	}})
	if u := listClients()[a].Update; u == nil || u.State != "failed" || u.Error != "sha256 mismatch" {
		t.Fatalf("failed update status = %+v", u)
	}
	resp, body = e.do(http.MethodDelete, "/api/clients/"+a+"/update", nil, token)
	if resp.StatusCode != http.StatusNoContent {
		t.Fatalf("cancel failed update: status %d body %s", resp.StatusCode, body)
	}

	// Version match on stats -> updated + updated_at; DELETE clears it.
	e.updates.ObserveStats(supervisor.StatsSnapshot{Clients: map[string]supervisor.ClientStats{
		b: {Online: true, Version: "v1.5.0"},
	}})
	if u := listClients()[b].Update; u == nil || u.State != "updated" || u.UpdatedAt == 0 || u.Error != "" {
		t.Fatalf("updated status = %+v", u)
	}
	resp, body = e.do(http.MethodDelete, "/api/clients/"+b+"/update", nil, token)
	if resp.StatusCode != http.StatusNoContent {
		t.Fatalf("cancel updated record: status %d body %s", resp.StatusCode, body)
	}
	if listClients()[b].Update != nil {
		t.Fatalf("updated record should be removed by DELETE")
	}
}
