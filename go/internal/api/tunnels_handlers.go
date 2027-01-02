package api

import (
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/http"
	"strings"
	"time"

	"pierce/pierced/internal/store"
)

// tunnelPathInput only exists so the handler can reject the removed `paths`
// array with a clear error instead of silently dropping it.
type tunnelPathInput struct {
	Prefix   string `json:"prefix"`
	Upstream string `json:"upstream"`
}

// tunnelInput is the POST/PUT /api/tunnels body for the two primitives:
// kind=domain (domains + upstream + optional tls_upstream) or kind=port.
// The removed https blocks and v2 fields are decoded only so the handler can
// reject them with a clear message instead of silently dropping them.
type tunnelInput struct {
	Kind     string `json:"kind"`
	Name     string `json:"name"`
	ClientID string `json:"client_id"`
	Enabled  *bool  `json:"enabled"`

	// kind=domain
	Domains     []string `json:"domains"`
	Upstream    string   `json:"upstream"`
	TLSUpstream string   `json:"tls_upstream"`
	// UpstreamMax optionally overrides this domain's L7 upstream concurrency
	// quota; nil/absent = use the data-plane global default.
	UpstreamMax *int              `json:"upstream_max,omitempty"`
	Paths       []tunnelPathInput `json:"paths"`

	// kind=port
	BindPort *int   `json:"bind_port"`
	BindAddr string `json:"bind_addr"`
	Proto    string `json:"proto"`

	// Removed shapes (rejected).
	HTTP       json.RawMessage `json:"http"`
	HTTPS      json.RawMessage `json:"https"`
	Mode       string          `json:"mode"`
	PathPrefix string          `json:"path_prefix"`
	Local      string          `json:"local"`
	Ports      []int           `json:"ports"` // v3.2 top-level (never existed, guard)
}

const (
	legacyShapeMessage  = "旧 site 格式（http/https 块、mode/local/path_prefix）已移除；请改用 kind=domain 的 domains/upstream/tls_upstream，或 kind=port"
	portsRemovedMessage = "ports 已移除：域名路由在所有公网入口端口生效，无需也无法按端口过滤"
	pathsRemovedMessage = "paths 已移除：域名路由只按 Host/SNI 整条转发，不再按路径前缀分发"
)

// hasRemovedShape reports whether the body still uses a removed field.
func (in *tunnelInput) hasRemovedShape() bool {
	return len(in.HTTP) > 0 || len(in.HTTPS) > 0 ||
		strings.TrimSpace(in.Mode) != "" || strings.TrimSpace(in.Local) != "" ||
		strings.TrimSpace(in.PathPrefix) != ""
}

func (in *tunnelInput) hasRemovedPaths() bool { return len(in.Paths) > 0 }

func (in *tunnelInput) hasRemovedPorts() bool {
	if len(in.Ports) > 0 {
		return true
	}
	// http/https blocks are rejected wholesale, so their ports never reach here.
	return false
}

// normalize converts the request body into the storage model.
func (in *tunnelInput) normalize() (store.Tunnel, error) {
	var t store.Tunnel
	t.Name = strings.TrimSpace(in.Name)
	if t.Name == "" {
		return t, errors.New("name is required")
	}
	t.ClientID = strings.TrimSpace(in.ClientID)
	if t.ClientID == "" {
		return t, errors.New("client_id is required")
	}
	t.Kind = strings.ToLower(strings.TrimSpace(in.Kind))
	switch t.Kind {
	case store.TunnelKindDomain:
		if err := normalizeDomainInput(&t, in); err != nil {
			return store.Tunnel{}, err
		}
	case store.TunnelKindPort:
		if err := normalizePortInput(&t, in); err != nil {
			return store.Tunnel{}, err
		}
	default:
		return store.Tunnel{}, errors.New(`kind must be "domain" or "port"`)
	}
	return t, nil
}

func normalizeDomainInput(t *store.Tunnel, in *tunnelInput) error {
	if in.BindPort != nil || strings.TrimSpace(in.BindAddr) != "" || strings.TrimSpace(in.Proto) != "" {
		return errors.New("bind_port / bind_addr / proto 只用于 kind=port")
	}
	domains, err := normalizeDomains(in.Domains)
	if err != nil {
		return err
	}
	upstream := strings.TrimSpace(in.Upstream)
	if err := validateUpstream("upstream", upstream); err != nil {
		return err
	}
	tlsUpstream := strings.TrimSpace(in.TLSUpstream)
	if tlsUpstream != "" {
		if err := validateUpstream("tls_upstream", tlsUpstream); err != nil {
			return err
		}
	}
	if in.UpstreamMax != nil {
		if *in.UpstreamMax < 1 || *in.UpstreamMax > 1024 {
			return errors.New("upstream_max must be between 1 and 1024")
		}
	}
	t.Domain = &store.Domain{
		Domains:     domains,
		Upstream:    upstream,
		TLSUpstream: tlsUpstream,
		UpstreamMax: in.UpstreamMax,
	}
	t.BindPort = nil
	t.BindAddr = ""
	t.Proto = ""
	t.Upstream = ""
	return nil
}

func normalizePortInput(t *store.Tunnel, in *tunnelInput) error {
	if len(in.Domains) > 0 || strings.TrimSpace(in.TLSUpstream) != "" {
		return errors.New("kind=port 不接受 domains / tls_upstream")
	}
	if in.UpstreamMax != nil {
		return errors.New("upstream_max 只用于 kind=domain 的 L7 上游配额")
	}
	if in.BindPort == nil {
		return errors.New("bind_port is required for kind=port")
	}
	if *in.BindPort < 1 || *in.BindPort > 65535 {
		return errors.New("bind_port must be between 1 and 65535")
	}
	v := *in.BindPort
	t.BindPort = &v
	t.BindAddr = strings.TrimSpace(in.BindAddr)
	t.Upstream = strings.TrimSpace(in.Upstream)
	if err := validateUpstream("upstream", t.Upstream); err != nil {
		return err
	}
	t.Proto = strings.ToLower(strings.TrimSpace(in.Proto))
	switch t.Proto {
	case "":
		t.Proto = "tcp"
	case "tcp", "udp":
	default:
		return errors.New(`proto must be "tcp" or "udp"`)
	}
	t.Domain = nil
	return nil
}

func normalizeDomains(in []string) ([]string, error) {
	out := make([]string, 0, len(in))
	seen := make(map[string]struct{}, len(in))
	for _, d := range in {
		d = strings.TrimSpace(d)
		if d == "" {
			continue
		}
		norm := store.NormalizeTunnelDomain(d)
		if norm == "" {
			continue
		}
		if strings.ContainsAny(norm, " /\\") {
			return nil, fmt.Errorf("domain %q is not valid", d)
		}
		if _, ok := seen[norm]; ok {
			continue
		}
		seen[norm] = struct{}{}
		out = append(out, d)
	}
	if len(out) == 0 {
		return nil, errors.New("domains is required for kind=domain")
	}
	return out, nil
}

// validateUpstream accepts host:port or a unix:/path target.
func validateUpstream(field, upstream string) error {
	upstream = strings.TrimSpace(upstream)
	if upstream == "" {
		return fmt.Errorf("%s is required", field)
	}
	if strings.HasPrefix(upstream, "unix:") {
		if strings.TrimSpace(strings.TrimPrefix(upstream, "unix:")) == "" {
			return fmt.Errorf("%s: unix target path is empty", field)
		}
		return nil
	}
	_, port, err := net.SplitHostPort(upstream)
	if err != nil {
		return fmt.Errorf("%s must be host:port or unix:/path (got %q)", field, upstream)
	}
	if port == "" {
		return fmt.Errorf("%s port is empty", field)
	}
	return nil
}

func (s *Server) handleListTunnels(w http.ResponseWriter, _ *http.Request) {
	tunnels, err := s.store.ListTunnels()
	if err != nil {
		s.log.Error("list tunnels failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to list tunnels")
		return
	}
	state := s.supervisorState()
	out := make([]TunnelDTO, 0, len(tunnels))
	for _, t := range tunnels {
		out = append(out, s.tunnelDTO(t, state.Stats.Tunnels))
	}
	writeJSON(w, http.StatusOK, struct {
		Tunnels []TunnelDTO `json:"tunnels"`
	}{Tunnels: out})
}

func (s *Server) handleCreateTunnel(w http.ResponseWriter, r *http.Request) {
	var in tunnelInput
	if err := decodeJSON(r, &in); err != nil {
		writeError(w, http.StatusBadRequest, "invalid_request", "invalid JSON body")
		return
	}
	if in.hasRemovedPorts() {
		writeError(w, http.StatusBadRequest, "ports_removed", portsRemovedMessage)
		return
	}
	if in.hasRemovedPaths() {
		writeError(w, http.StatusBadRequest, "paths_removed", pathsRemovedMessage)
		return
	}
	if in.hasRemovedShape() {
		writeError(w, http.StatusBadRequest, "invalid_request", legacyShapeMessage)
		return
	}
	f, err := in.normalize()
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid_request", err.Error())
		return
	}
	if in.Enabled != nil {
		s.log.Warn("enabled 已移除：隧道存在即生效，如需停止请删除隧道")
	}
	if f.IsPort() {
		if s.rejectReservedPort(w, *f.BindPort) {
			return
		}
		if !s.portAllowed(*f.BindPort) {
			writeError(w, http.StatusBadRequest, "port_not_allowed",
				fmt.Sprintf("bind_port %d is not within port_range %q", *f.BindPort, s.effectivePortRange()))
			return
		}
	}
	if status, msg := s.checkTunnelRefs(f.Name, ""); status != 0 {
		writeRefCheckError(w, status, msg)
		return
	}
	if status, msg := s.checkDomainConflicts(f, ""); status != 0 {
		writeRefCheckError(w, status, msg)
		return
	}

	id, err := store.NewID()
	if err != nil {
		s.log.Error("generate tunnel id failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to generate id")
		return
	}
	now := time.Now().Unix()
	f.ID = id
	f.CreatedAt = now
	f.UpdatedAt = now
	if err := s.store.CreateTunnel(f); err != nil {
		if errors.Is(err, store.ErrConflict) {
			writeError(w, http.StatusConflict, "conflict", "tunnel name already exists")
			return
		}
		s.log.Error("create tunnel failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to create tunnel")
		return
	}
	if !s.applyOrFail(w) {
		return
	}
	s.writeTunnel(w, f, http.StatusCreated)
}

func (s *Server) handleUpdateTunnel(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	existing, err := s.store.GetTunnel(id)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			writeError(w, http.StatusNotFound, "not_found", "tunnel not found")
			return
		}
		s.log.Error("get tunnel failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to load tunnel")
		return
	}
	var in tunnelInput
	if err := decodeJSON(r, &in); err != nil {
		writeError(w, http.StatusBadRequest, "invalid_request", "invalid JSON body")
		return
	}
	if in.hasRemovedPorts() {
		writeError(w, http.StatusBadRequest, "ports_removed", portsRemovedMessage)
		return
	}
	if in.hasRemovedPaths() {
		writeError(w, http.StatusBadRequest, "paths_removed", pathsRemovedMessage)
		return
	}
	if in.hasRemovedShape() {
		writeError(w, http.StatusBadRequest, "invalid_request", legacyShapeMessage)
		return
	}
	f, err := in.normalize()
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid_request", err.Error())
		return
	}
	if in.Enabled != nil {
		s.log.Warn("enabled 已移除：隧道存在即生效，如需停止请删除隧道")
	}
	if f.IsPort() {
		if s.rejectReservedPort(w, *f.BindPort) {
			return
		}
		if !s.portAllowed(*f.BindPort) {
			writeError(w, http.StatusBadRequest, "port_not_allowed",
				fmt.Sprintf("bind_port %d is not within port_range %q", *f.BindPort, s.effectivePortRange()))
			return
		}
	}
	if status, msg := s.checkTunnelRefs(f.Name, id); status != 0 {
		writeRefCheckError(w, status, msg)
		return
	}
	if status, msg := s.checkDomainConflicts(f, id); status != 0 {
		writeRefCheckError(w, status, msg)
		return
	}
	updated := existing
	updated.Name = f.Name
	updated.ClientID = f.ClientID
	updated.Kind = f.Kind
	updated.Domain = f.Domain
	updated.BindPort = f.BindPort
	updated.BindAddr = f.BindAddr
	updated.Proto = f.Proto
	updated.Upstream = f.Upstream
	updated.Mode = ""
	updated.Local = ""
	updated.PathPrefix = ""
	updated.UpdatedAt = time.Now().Unix()
	if err := s.store.UpdateTunnel(updated); err != nil {
		switch {
		case errors.Is(err, store.ErrNotFound):
			writeError(w, http.StatusNotFound, "not_found", "tunnel not found")
		case errors.Is(err, store.ErrConflict):
			writeError(w, http.StatusConflict, "conflict", "tunnel name already exists")
		default:
			s.log.Error("update tunnel failed", "err", err)
			writeError(w, http.StatusInternalServerError, "internal_error", "failed to update tunnel")
		}
		return
	}
	if !s.applyOrFail(w) {
		return
	}
	s.writeTunnel(w, updated, http.StatusOK)
}

func (s *Server) handleDeleteTunnel(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if err := s.store.DeleteTunnel(id); err != nil {
		if errors.Is(err, store.ErrNotFound) {
			writeError(w, http.StatusNotFound, "not_found", "tunnel not found")
			return
		}
		s.log.Error("delete tunnel failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to delete tunnel")
		return
	}
	if !s.applyOrFail(w) {
		return
	}
	writeNoContent(w)
}

func (s *Server) rejectReservedPort(w http.ResponseWriter, port int) bool {
	if !s.portReserved(port) {
		return false
	}
	writeError(w, http.StatusBadRequest, "port_reserved",
		fmt.Sprintf("bind_port %d 是入口地址或控制台端口（tunnel_listen/public_listen/listen 保留），port 模式不能占用", port))
	return true
}

func (s *Server) writeTunnel(w http.ResponseWriter, t store.Tunnel, status int) {
	state := s.supervisorState()
	dto := s.tunnelDTO(t, state.Stats.Tunnels)
	// A bind failure is not a failed write: report it alongside the saved
	// tunnel so the console can say "端口绑定失败，已保留旧监听".
	if len(state.Apply.PortErrors) > 0 {
		dto.PortErrors = mergePortErrorNames(state.Apply.PortErrors)
	}
	writeJSON(w, status, dto)
}

func writeRefCheckError(w http.ResponseWriter, status int, msg string) {
	code := "conflict"
	if status == http.StatusInternalServerError {
		code = "internal_error"
	}
	writeError(w, status, code, msg)
}

// checkTunnelRefs returns a non-zero HTTP status when the tunnel name is
// already used. The client_id is not required to exist yet: tunnels can be
// prepared before the client connects.
func (s *Server) checkTunnelRefs(name, excludeID string) (int, string) {
	taken, err := s.store.TunnelNameTaken(name, excludeID)
	if err != nil {
		s.log.Error("check tunnel name failed", "err", err)
		return http.StatusInternalServerError, "failed to validate tunnel name"
	}
	if taken {
		return http.StatusConflict, "tunnel name already exists"
	}
	return 0, ""
}

// checkDomainConflicts enforces the global one-owner-per-domain invariant. Exact
// and wildcard names are compared literally, so *.example.com and example.com
// can coexist. A conflict names the owning device and tunnel.
func (s *Server) checkDomainConflicts(t store.Tunnel, excludeID string) (int, string) {
	if !t.IsDomain() || t.Domain == nil || len(t.Domain.Domains) == 0 {
		return 0, ""
	}
	existing, err := s.store.ListTunnels()
	if err != nil {
		s.log.Error("list tunnels for domain conflict check failed", "err", err)
		return http.StatusInternalServerError, "failed to validate domains"
	}
	seen := make(map[string]struct{}, len(t.Domain.Domains))
	for _, d := range t.Domain.Domains {
		if norm := store.NormalizeTunnelDomain(d); norm != "" {
			seen[norm] = struct{}{}
		}
	}
	for _, other := range existing {
		if other.ID == excludeID || !other.IsDomain() || other.Domain == nil {
			continue
		}
		for _, od := range other.Domain.Domains {
			norm := store.NormalizeTunnelDomain(od)
			if norm == "" {
				continue
			}
			if _, ok := seen[norm]; !ok {
				continue
			}
			return http.StatusConflict, fmt.Sprintf(
				"域名 %s 已被设备「%s」的隧道「%s」占用；同一域名只能属于一条记录",
				norm, s.clientName(other.ClientID), other.Name)
		}
	}
	return 0, ""
}

// clientName returns the device name for a client_id, falling back to the id.
func (s *Server) clientName(id string) string {
	if strings.TrimSpace(id) == "" {
		return "unknown"
	}
	c, err := s.store.GetClient(id)
	if err != nil || strings.TrimSpace(c.Name) == "" {
		return id
	}
	return c.Name
}
