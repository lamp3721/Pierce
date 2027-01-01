package api_test

import (
	"encoding/json"
	"io"
	"log/slog"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"pierce/pierced/internal/config"
	"pierce/pierced/internal/logstore"
	"pierce/pierced/internal/supervisor"
	"pierce/pierced/internal/updater"
)

func TestLogsEndpointFiltersAndRequiresAuth(t *testing.T) {
	e := newTestEnv(t)
	ring := logstore.New(16)
	logger := slog.New(logstore.NewHandler(ring, "pierced",
		slog.HandlerOptions{Level: slog.LevelInfo}, io.Discard))
	logger.Info("pierced listening", "addr", "0.0.0.0:8080")
	logger.Warn("data plane noisy", "src", "rust.stderr")
	logger.Error("boom")
	e.apiSrv.SetLogs(ring)

	// Protected: no token -> 401.
	resp, _ := e.do(http.MethodGet, "/api/logs", nil, "")
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("logs without token: status %d", resp.StatusCode)
	}

	token := e.login("admin", "admin123")
	type logLine struct {
		TS     int64  `json:"ts"`
		Level  string `json:"level"`
		Source string `json:"source"`
		Msg    string `json:"msg"`
	}
	type logEnvelope struct {
		Lines []logLine `json:"lines"`
	}
	get := func(query string) logEnvelope {
		t.Helper()
		resp, body := e.do(http.MethodGet, "/api/logs"+query, nil, token)
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("logs%s: status %d body %s", query, resp.StatusCode, body)
		}
		var env logEnvelope
		if err := json.Unmarshal(body, &env); err != nil {
			t.Fatalf("decode logs: %v", err)
		}
		return env
	}

	all := get("")
	if len(all.Lines) != 3 {
		t.Fatalf("all lines = %+v", all.Lines)
	}
	if all.Lines[0].Source != "pierced" || all.Lines[0].TS == 0 ||
		!strings.Contains(all.Lines[0].Msg, "0.0.0.0:8080") {
		t.Fatalf("first line = %+v", all.Lines[0])
	}
	// Child-process lines carry src=rust.stderr; it becomes source and is
	// stripped from the rendered message.
	if all.Lines[1].Source != "rust.stderr" || strings.Contains(all.Lines[1].Msg, "src=") {
		t.Fatalf("rust line = %+v", all.Lines[1])
	}

	if got := get("?level=warn"); len(got.Lines) != 2 ||
		got.Lines[0].Level != "warn" || got.Lines[1].Level != "error" {
		t.Fatalf("level=warn lines = %+v", got.Lines)
	}
	if got := get("?limit=1"); len(got.Lines) != 1 || got.Lines[0].Level != "error" {
		t.Fatalf("limit=1 lines = %+v", got.Lines)
	}
	since := all.Lines[1].TS
	if got := get("?since=" + itoa(since)); len(got.Lines) == 0 || got.Lines[0].TS < since {
		t.Fatalf("since=%d lines = %+v", since, got.Lines)
	}

	// Invalid query values are rejected.
	for _, q := range []string{"?limit=0", "?level=trace", "?since=abc"} {
		resp, body := e.do(http.MethodGet, "/api/logs"+q, nil, token)
		if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), "invalid_request") {
			t.Fatalf("logs%s should be 400, got %d %s", q, resp.StatusCode, body)
		}
	}
}

func TestLogsFollowStreamsSSE(t *testing.T) {
	e := newTestEnv(t)
	ring := logstore.New(8)
	e.apiSrv.SetLogs(ring)
	token := e.login("admin", "admin123")

	req, err := http.NewRequest(http.MethodGet, e.srv.URL+"/api/logs/follow", nil)
	if err != nil {
		t.Fatalf("new request: %v", err)
	}
	req.Header.Set("Authorization", "Bearer "+token)
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatalf("follow: %v", err)
	}
	defer resp.Body.Close()
	if ct := resp.Header.Get("Content-Type"); !strings.HasPrefix(ct, "text/event-stream") {
		t.Fatalf("content type = %q", ct)
	}

	ring.Append(logstore.Line{TS: 1, Level: "warn", Source: "pierced", Msg: "streamed-line"})
	buf := make([]byte, 4096)
	n, _ := resp.Body.Read(buf)
	if !strings.Contains(string(buf[:n]), "streamed-line") {
		t.Fatalf("SSE payload = %q", string(buf[:n]))
	}
}

func TestUpdateManifestAndStaticFiles(t *testing.T) {
	updateDir := t.TempDir()
	clientName := "pierce-client-v2.2.1-x86_64-unknown-linux-gnu.tar.gz"
	serverName := "pierce-server-v2.2.1-x86_64-unknown-linux-gnu.tar.gz"
	clientBody := []byte("client-archive-bytes")
	serverBody := []byte("server-archive-bytes")
	for name, body := range map[string][]byte{
		clientName:  clientBody,
		serverName:  serverBody,
		"notes.txt": []byte("hello"),
		"script.sh": []byte("#!/bin/sh"),
	} {
		if err := os.WriteFile(filepath.Join(updateDir, name), body, 0o644); err != nil {
			t.Fatalf("write %s: %v", name, err)
		}
	}
	e := newTestEnvWith(t, func(c *config.Config) {
		c.UpdateDir = updateDir
		c.UpdateBaseURL = "https://pierce.example.com"
	})

	// Public root: no JWT required; url_base = update_base_url + /update.
	resp, body := e.do(http.MethodGet, "/update/manifest.json", nil, "")
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("manifest: status %d body %s", resp.StatusCode, body)
	}
	var m struct {
		Schema        int    `json:"schema"`
		ServerVersion string `json:"server_version"`
		ClientVersion string `json:"client_version"`
		Version       string `json:"version"`
		URLBase       string `json:"url_base"`
		Targets       []struct {
			ID     string `json:"id"`
			Server *struct {
				Name   string `json:"name"`
				SHA256 string `json:"sha256"`
				Size   int64  `json:"size"`
			} `json:"server"`
			Client *struct {
				Name   string `json:"name"`
				SHA256 string `json:"sha256"`
				Size   int64  `json:"size"`
			} `json:"client"`
		} `json:"targets"`
	}
	if err := json.Unmarshal(body, &m); err != nil {
		t.Fatalf("decode manifest: %v", err)
	}
	if m.Schema != 2 || m.ServerVersion != "v2.2.1" || m.ClientVersion != "v2.2.1" {
		t.Fatalf("manifest schema/versions = %d/%q/%q", m.Schema, m.ServerVersion, m.ClientVersion)
	}
	// A schema 2 envelope must not carry the legacy single version field.
	if m.Version != "" {
		t.Fatalf("schema 2 manifest version = %q, want empty", m.Version)
	}
	if m.URLBase != "https://pierce.example.com/update" {
		t.Fatalf("url_base = %q", m.URLBase)
	}
	if len(m.Targets) != 1 || m.Targets[0].ID != "linux-x86_64" {
		t.Fatalf("targets = %+v", m.Targets)
	}
	if m.Targets[0].Client == nil || m.Targets[0].Client.Name != clientName ||
		m.Targets[0].Client.Size != int64(len(clientBody)) || len(m.Targets[0].Client.SHA256) != 64 {
		t.Fatalf("client asset = %+v", m.Targets[0].Client)
	}
	if m.Targets[0].Server == nil || m.Targets[0].Server.Name != serverName {
		t.Fatalf("server asset = %+v", m.Targets[0].Server)
	}

	// Archive download works without a token.
	resp, body = e.do(http.MethodGet, "/update/"+clientName, nil, "")
	if resp.StatusCode != http.StatusOK || string(body) != string(clientBody) {
		t.Fatalf("download: status %d body %q", resp.StatusCode, body)
	}

	// Disallowed extensions and unknown files must 404.
	for _, path := range []string{
		"/update/script.sh",
		"/update/missing.tar.gz",
	} {
		resp, _ := e.do(http.MethodGet, path, nil, "")
		if resp.StatusCode != http.StatusNotFound {
			t.Fatalf("%s should be 404, got %d", path, resp.StatusCode)
		}
	}

	// Traversal: an escaped `..` reaches the handler (ServeMux leaves it in the
	// wildcard) and must be rejected rather than served.
	resp, body = e.do(http.MethodGet, "/update/%2e%2e/etc/passwd", nil, "")
	if resp.StatusCode != http.StatusNotFound {
		t.Fatalf("encoded traversal should be 404, got %d body %s", resp.StatusCode, body)
	}
	// The plain form is cleaned to /etc/passwd by ServeMux and falls through to
	// the SPA; either way the file itself must never be returned.
	resp, body = e.do(http.MethodGet, "/update/../etc/passwd", nil, "")
	if strings.Contains(string(body), "root:") {
		t.Fatalf("traversal leaked /etc/passwd (status %d)", resp.StatusCode)
	}
}

func TestUpdateManifestDisabledWithoutUpdateDir(t *testing.T) {
	e := newTestEnvWith(t, func(c *config.Config) {
		c.UpdateDir = filepath.Join(t.TempDir(), "does-not-exist")
	})
	resp, body := e.do(http.MethodGet, "/update/manifest.json", nil, "")
	if resp.StatusCode != http.StatusNotFound {
		t.Fatalf("empty update_dir should 404, got %d %s", resp.StatusCode, body)
	}
}

func TestUpdateBaseLoopbackRejected(t *testing.T) {
	updateDir := t.TempDir()
	clientName := "pierce-client-v2.2.1-x86_64-unknown-linux-gnu.tar.gz"
	if err := os.WriteFile(filepath.Join(updateDir, clientName), []byte("local-pkg"), 0o644); err != nil {
		t.Fatalf("write package: %v", err)
	}
	e := newTestEnvWith(t, func(c *config.Config) {
		c.UpdateDir = updateDir
		// update_base_url stays empty: derived from the request Host (127.0.0.1).
	})
	up := updater.New(updater.Options{
		URL:       "",
		UpdateDir: updateDir,
		TargetID:  updater.CurrentTargetID(),
		Logger:    slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	e.apiSrv.SetUpdater(up)
	token := e.login("admin", "admin123")

	resp, body := e.do(http.MethodPost, "/api/clients", map[string]string{"name": "home"}, token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create client: status %d body %s", resp.StatusCode, body)
	}
	var created struct {
		Client struct {
			ID string `json:"id"`
		} `json:"client"`
	}
	if err := json.Unmarshal(body, &created); err != nil {
		t.Fatalf("decode client: %v", err)
	}
	id := created.Client.ID

	assertUnreachable := func(name string, resp *http.Response, body []byte) {
		t.Helper()
		if resp.StatusCode != http.StatusConflict {
			t.Fatalf("%s: status %d body %s, want 409", name, resp.StatusCode, body)
		}
		var eb struct {
			Error struct {
				Code    string `json:"code"`
				Message string `json:"message"`
			} `json:"error"`
		}
		if err := json.Unmarshal(body, &eb); err != nil {
			t.Fatalf("%s: decode: %v body %s", name, err, body)
		}
		if eb.Error.Code != "update_base_unreachable" {
			t.Fatalf("%s: code = %q body %s", name, eb.Error.Code, body)
		}
		if !strings.Contains(eb.Error.Message, "update_base_url") || !strings.Contains(eb.Error.Message, "客户端无法访问") {
			t.Fatalf("%s: message is not actionable: %q", name, eb.Error.Message)
		}
	}

	// Derived base from the request Host is 127.0.0.1 -> rejected.
	resp, body = e.do(http.MethodGet, "/update/manifest.json", nil, "")
	assertUnreachable("manifest (derived 127.0.0.1)", resp, body)
	if !strings.Contains(string(body), "127.0.0.1") {
		t.Fatalf("message should name the offending host: %s", body)
	}
	resp, body = e.do(http.MethodPost, "/api/clients/"+id+"/update", nil, token)
	assertUnreachable("client update (derived 127.0.0.1)", resp, body)

	// Every loopback/unspecified base configured in the console is rejected.
	for _, base := range []string{
		"http://127.0.0.1:8080",
		"http://localhost:8080",
		"http://0.0.0.0:8080",
		"http://[::1]:8080",
	} {
		resp, body = e.do(http.MethodPut, "/api/settings", map[string]any{"update_base_url": base}, token)
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("put update_base_url=%s: status %d body %s", base, resp.StatusCode, body)
		}
		resp, body = e.do(http.MethodGet, "/update/manifest.json", nil, "")
		assertUnreachable("manifest ("+base+")", resp, body)
		resp, body = e.do(http.MethodPost, "/api/clients/"+id+"/update", nil, token)
		assertUnreachable("client update ("+base+")", resp, body)
	}

	// A client-reachable base works for both the manifest and the directive.
	resp, body = e.do(http.MethodPut, "/api/settings", map[string]any{"update_base_url": "http://203.0.113.10:8080"}, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("put public update_base_url: status %d body %s", resp.StatusCode, body)
	}
	resp, body = e.do(http.MethodGet, "/update/manifest.json", nil, "")
	if resp.StatusCode != http.StatusOK || !strings.Contains(string(body), `"url_base":"http://203.0.113.10:8080/update"`) {
		t.Fatalf("manifest with public base: status %d body %s", resp.StatusCode, body)
	}
	resp, body = e.do(http.MethodPost, "/api/clients/"+id+"/update", nil, token)
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("client update with public base: status %d body %s", resp.StatusCode, body)
	}
	// The stored directive must point at the public base, not at 127.0.0.1.
	sc := supervisor.ServerConfig{Clients: []supervisor.ClientCred{{ID: id}}}
	e.updates.Merge(&sc)
	if sc.Clients[0].Update == nil || !strings.HasPrefix(sc.Clients[0].Update.URL, "http://203.0.113.10:8080/update/") {
		t.Fatalf("directive = %+v", sc.Clients[0].Update)
	}
}

func TestClientUpdateDirectiveUsesLocalPackage(t *testing.T) {
	updateDir := t.TempDir()
	name := "pierce-client-v2.2.1-x86_64-unknown-linux-gnu.tar.gz"
	if err := os.WriteFile(filepath.Join(updateDir, name), []byte("local"), 0o644); err != nil {
		t.Fatalf("write package: %v", err)
	}
	e := newTestEnvWith(t, func(c *config.Config) {
		c.UpdateDir = updateDir
		c.UpdateBaseURL = "https://pierce.example.com"
	})
	token := e.login("admin", "admin123")

	// A client must exist before a directive can be stored.
	resp, body := e.do(http.MethodPost, "/api/clients", map[string]string{"name": "home"}, token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create client: status %d body %s", resp.StatusCode, body)
	}
	var created struct {
		Client struct {
			ID string `json:"id"`
		} `json:"client"`
	}
	if err := json.Unmarshal(body, &created); err != nil {
		t.Fatalf("decode client: %v", err)
	}

	// The local package wins even with an empty update_url: the directive must
	// point back at this server's /update/<name> and never hit the network.
	up := updater.New(updater.Options{
		URL:       "",
		UpdateDir: updateDir,
		TargetID:  updater.CurrentTargetID(),
		Logger:    slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	e.apiSrv.SetUpdater(up)
	resp, body = e.do(http.MethodPost, "/api/clients/"+created.Client.ID+"/update", nil, token)
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("local update request: status %d body %s", resp.StatusCode, body)
	}
	var accepted struct {
		Version   string `json:"version"`
		Requested int    `json:"requested"`
	}
	if err := json.Unmarshal(body, &accepted); err != nil {
		t.Fatalf("decode update response: %v", err)
	}
	if accepted.Version != "v2.2.1" || accepted.Requested != 1 {
		t.Fatalf("update response = %+v", accepted)
	}

	// The stored directive keeps the self-hosted download URL and digest.
	sc := supervisor.ServerConfig{Clients: []supervisor.ClientCred{{ID: created.Client.ID}}}
	e.updates.Merge(&sc)
	if sc.Clients[0].Update == nil {
		t.Fatalf("apply config missing the local update directive")
	}
	d := sc.Clients[0].Update
	if want := "https://pierce.example.com/update/" + name; d.URL != want {
		t.Fatalf("directive url = %q, want %q", d.URL, want)
	}
	if d.Version != "v2.2.1" || d.Size != int64(len("local")) || len(d.SHA256) != 64 {
		t.Fatalf("directive = %+v", d)
	}

	// With no local package for the target and no update_url, it is disabled.
	e.apiSrv.SetUpdater(nil)
	resp, body = e.do(http.MethodPost, "/api/clients/"+created.Client.ID+"/update", nil, token)
	if resp.StatusCode != http.StatusConflict || !strings.Contains(string(body), "update_disabled") {
		t.Fatalf("nil updater should 409, got %d %s", resp.StatusCode, body)
	}
}

func itoa(v int64) string {
	return jsonNumber(v)
}

func jsonNumber(v int64) string {
	data, _ := json.Marshal(v)
	return string(data)
}
