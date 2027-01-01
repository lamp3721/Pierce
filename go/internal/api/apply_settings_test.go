package api_test

import (
	"encoding/json"
	"errors"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"pierce/pierced/internal/config"
	"pierce/pierced/internal/supervisor"
)

// fakeSupervisor stands in for the data plane so apply failures and custom
// snapshots can be exercised from the REST layer.
type fakeSupervisor struct {
	applyErr error
	state    supervisor.State
}

func (f *fakeSupervisor) Apply() error { return f.applyErr }

func (f *fakeSupervisor) State() supervisor.State { return f.state }

type errorBody struct {
	Error struct {
		Code    string `json:"code"`
		Message string `json:"message"`
	} `json:"error"`
}

func TestWriteEndpointsReturnApplyFailed(t *testing.T) {
	sup := &fakeSupervisor{applyErr: errors.New("data plane did not acknowledge apply within 3s")}
	e := newTestEnvWith(t, nil, withSupervisor(sup))
	token := e.login("admin", "admin123")

	assertApplyFailed := func(name string, resp *http.Response, body []byte) {
		t.Helper()
		if resp.StatusCode != http.StatusBadGateway {
			t.Fatalf("%s: status %d body %s", name, resp.StatusCode, body)
		}
		var eb errorBody
		if err := json.Unmarshal(body, &eb); err != nil {
			t.Fatalf("%s: decode error body: %v", name, err)
		}
		if eb.Error.Code != "apply_failed" {
			t.Fatalf("%s: code = %q body %s", name, eb.Error.Code, body)
		}
		if !strings.Contains(eb.Error.Message, "未确认生效") || !strings.Contains(eb.Error.Message, "acknowledge") {
			t.Fatalf("%s: message = %q", name, eb.Error.Message)
		}
	}

	resp, body := e.do(http.MethodPost, "/api/clients", map[string]string{"name": "home"}, token)
	assertApplyFailed("create client", resp, body)

	resp, body = e.do(http.MethodGet, "/api/clients", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("list clients: status %d body %s", resp.StatusCode, body)
	}
	var clients struct {
		Clients []struct {
			ID string `json:"id"`
		} `json:"clients"`
	}
	if err := json.Unmarshal(body, &clients); err != nil || len(clients.Clients) != 1 {
		t.Fatalf("list clients body: %s (%v)", body, err)
	}

	resp, body = e.do(http.MethodPost, "/api/tunnels", siteBody("web1", clients.Clients[0].ID,
		[]string{"app.example.com"}, "127.0.0.1:8080", "", ""), token)
	assertApplyFailed("create tunnel", resp, body)

	resp, body = e.do(http.MethodPut, "/api/settings", map[string]any{"heartbeat_sec": 20}, token)
	assertApplyFailed("put settings", resp, body)

	// The rows are already committed: a failed apply must not roll them back.
	resp, body = e.do(http.MethodGet, "/api/tunnels", nil, token)
	if resp.StatusCode != http.StatusOK || !strings.Contains(string(body), "web1") {
		t.Fatalf("tunnel should stay saved after apply failure: %d %s", resp.StatusCode, body)
	}
}

func TestOverviewExposesApplyStatus(t *testing.T) {
	sup := &fakeSupervisor{state: supervisor.State{
		Series: []supervisor.SeriesPoint{},
		Apply: supervisor.ApplyStatus{
			Ok: false, Pending: true, Error: "data plane did not acknowledge apply within 3s",
			PortErrors: map[string]string{"nas-ssh": "bind_failed: address in use"},
			At:         1767225600,
		},
	}}
	e := newTestEnvWith(t, nil, withSupervisor(sup))
	token := e.login("admin", "admin123")

	resp, body := e.do(http.MethodGet, "/api/overview", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("overview: status %d body %s", resp.StatusCode, body)
	}
	var ov struct {
		Server struct {
			Apply struct {
				Ok         bool              `json:"ok"`
				Pending    bool              `json:"pending"`
				Error      string            `json:"error"`
				PortErrors map[string]string `json:"port_errors"`
				At         int64             `json:"at"`
			} `json:"apply"`
		} `json:"server"`
	}
	if err := json.Unmarshal(body, &ov); err != nil {
		t.Fatalf("decode overview: %v body %s", err, body)
	}
	ap := ov.Server.Apply
	if ap.Ok || !ap.Pending || !strings.Contains(ap.Error, "acknowledge") || ap.At != 1767225600 {
		t.Fatalf("server.apply = %+v body %s", ap, body)
	}
	if ap.PortErrors["nas-ssh"] != "bind_failed: address in use" {
		t.Fatalf("server.apply.port_errors = %v", ap.PortErrors)
	}
	// port_errors is always an object, never null.
	if strings.Contains(string(body), `"port_errors":null`) {
		t.Fatalf("port_errors must be an object: %s", body)
	}
}

func TestTunnelWriteResponseCarriesPortErrors(t *testing.T) {
	sup := &fakeSupervisor{state: supervisor.State{
		Series: []supervisor.SeriesPoint{},
		Apply: supervisor.ApplyStatus{
			Ok: true, PortErrors: map[string]string{"web1": "bind_failed: address in use"},
		},
	}}
	e := newTestEnvWith(t, nil, withSupervisor(sup))
	token := e.login("admin", "admin123")

	resp, body := e.do(http.MethodPost, "/api/tunnels", siteBody("web1", "home",
		[]string{"app.example.com"}, "127.0.0.1:8080", "", ""), token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create tunnel: status %d body %s", resp.StatusCode, body)
	}
	var out struct {
		PortErrors map[string]string `json:"port_errors"`
	}
	if err := json.Unmarshal(body, &out); err != nil {
		t.Fatalf("decode tunnel: %v body %s", err, body)
	}
	if out.PortErrors["web1"] != "bind_failed: address in use" {
		t.Fatalf("tunnel port_errors = %v body %s", out.PortErrors, body)
	}
}

func TestTunnelWriteResponseMergesHTTPSSidePortErrors(t *testing.T) {
	sup := &fakeSupervisor{state: supervisor.State{
		Series: []supervisor.SeriesPoint{},
		Apply: supervisor.ApplyStatus{
			Ok: true, PortErrors: map[string]string{"nas#https": "缺少证书"},
		},
	}}
	e := newTestEnvWith(t, nil, withSupervisor(sup))
	token := e.login("admin", "admin123")

	resp, body := e.do(http.MethodPost, "/api/tunnels", siteBody("nas", "home",
		[]string{"nas.example.com"}, "127.0.0.1:8080", "127.0.0.1:8443", "plain"), token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create tunnel: status %d body %s", resp.StatusCode, body)
	}
	var out struct {
		PortErrors map[string]string `json:"port_errors"`
	}
	if err := json.Unmarshal(body, &out); err != nil {
		t.Fatalf("decode tunnel: %v body %s", err, body)
	}
	if out.PortErrors["nas"] != "缺少证书" {
		t.Fatalf("port_errors were not merged back onto the site: %v body %s", out.PortErrors, body)
	}
	if _, leaked := out.PortErrors["nas#https"]; leaked {
		t.Fatalf("port_errors leaks the #https suffix: %v", out.PortErrors)
	}
}

func TestSettingsUpdateSourceFields(t *testing.T) {
	cfgDir := t.TempDir()
	e := newTestEnvWith(t, func(c *config.Config) {
		c.ConfigDir = cfgDir
		c.UpdateDir = ""
	})
	token := e.login("admin", "admin123")

	readSettings := func() map[string]any {
		t.Helper()
		resp, body := e.do(http.MethodGet, "/api/settings", nil, token)
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("get settings: status %d body %s", resp.StatusCode, body)
		}
		var out struct {
			Settings map[string]any `json:"settings"`
		}
		if err := json.Unmarshal(body, &out); err != nil {
			t.Fatalf("decode settings: %v body %s", err, body)
		}
		return out.Settings
	}

	before := readSettings()
	for _, key := range []string{"update_dir", "update_base_url", "update_url"} {
		if _, ok := before[key]; !ok {
			t.Fatalf("settings missing %q: %v", key, before)
		}
	}
	if before["update_url"] != config.DefaultUpdateURL {
		t.Fatalf("update_url default = %v", before["update_url"])
	}

	resp, body := e.do(http.MethodPut, "/api/settings", map[string]any{
		"update_dir":      "selfhosted",
		"update_base_url": "https://pierce.example.com/",
		"update_url":      "https://example.com/manifest.json",
	}, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("put settings: status %d body %s", resp.StatusCode, body)
	}

	got := readSettings()
	wantDir := filepath.Join(cfgDir, "selfhosted")
	if got["update_dir"] != wantDir {
		t.Fatalf("update_dir = %v, want %q (anchored to the config dir)", got["update_dir"], wantDir)
	}
	if got["update_base_url"] != "https://pierce.example.com" {
		t.Fatalf("update_base_url = %v (trailing slash must be trimmed)", got["update_base_url"])
	}
	if got["update_url"] != "https://example.com/manifest.json" {
		t.Fatalf("update_url = %v", got["update_url"])
	}

	// Invalid values are rejected and leave the stored settings untouched.
	for _, bad := range []map[string]any{
		{"update_url": "http://example.com/manifest.json"},
		{"update_base_url": "ftp://example.com"},
	} {
		resp, body = e.do(http.MethodPut, "/api/settings", bad, token)
		if resp.StatusCode != http.StatusBadRequest {
			t.Fatalf("put %v: status %d body %s, want 400", bad, resp.StatusCode, body)
		}
	}
	if after := readSettings(); after["update_url"] != "https://example.com/manifest.json" || after["update_dir"] != wantDir {
		t.Fatalf("rejected patch changed settings: %v", after)
	}

	// An empty update_dir disables self-hosted updates (console hint: 留空 = 关闭本机更新包).
	resp, body = e.do(http.MethodPut, "/api/settings", map[string]any{"update_dir": "  "}, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("clear update_dir: status %d body %s", resp.StatusCode, body)
	}
	if got := readSettings(); got["update_dir"] != "" {
		t.Fatalf("update_dir after clearing = %v, want empty", got["update_dir"])
	}
	resp, body = e.do(http.MethodGet, "/update/manifest.json", nil, "")
	if resp.StatusCode != http.StatusNotFound {
		t.Fatalf("manifest after disabling self-hosted: status %d body %s, want 404", resp.StatusCode, body)
	}
	// Restore so the manifest assertions below still run against a real dir.
	resp, body = e.do(http.MethodPut, "/api/settings", map[string]any{"update_dir": "selfhosted"}, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("restore update_dir: status %d body %s", resp.StatusCode, body)
	}

	// /update now serves the new directory: drop a package in and fetch it.
	name := "pierce-client-v3.0.0-x86_64-unknown-linux-gnu.tar.gz"
	if err := os.WriteFile(filepath.Join(wantDir, name), []byte("selfhosted-pkg"), 0o644); err != nil {
		t.Fatalf("write package: %v", err)
	}
	resp, body = e.do(http.MethodGet, "/update/manifest.json", nil, "")
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("manifest: status %d body %s", resp.StatusCode, body)
	}
	var manifest struct {
		Schema        int    `json:"schema"`
		ClientVersion string `json:"client_version"`
		URLBase       string `json:"url_base"`
	}
	if err := json.Unmarshal(body, &manifest); err != nil {
		t.Fatalf("decode manifest: %v body %s", err, body)
	}
	if manifest.Schema != 2 || manifest.ClientVersion != "v3.0.0" || !strings.HasSuffix(manifest.URLBase, "/update") {
		t.Fatalf("manifest = %+v body %s", manifest, body)
	}
	resp, body = e.do(http.MethodGet, "/update/"+name, nil, "")
	if resp.StatusCode != http.StatusOK || string(body) != "selfhosted-pkg" {
		t.Fatalf("download: status %d body %q", resp.StatusCode, body)
	}
}
