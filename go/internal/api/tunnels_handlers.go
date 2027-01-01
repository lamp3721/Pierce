package api

import (
	"errors"
	"fmt"
	"net/http"
	"path"
	"strings"
	"time"

	"pierce/pierced/internal/store"
)

type tunnelInput struct {
	Name       string   `json:"name"`
	ClientID   string   `json:"client_id"`
	Mode       string   `json:"mode"`
	Proto      string   `json:"proto"`
	BindPort   *int     `json:"bind_port"`
	BindAddr   string   `json:"bind_addr"`
	Domains    []string `json:"domains"`
	PathPrefix string   `json:"path_prefix"`
	Local      string   `json:"local"`
	Enabled    *bool    `json:"enabled"`
}

type tunnelFields struct {
	name       string
	clientID   string
	mode       string
	proto      string
	bindPort   *int
	bindAddr   string
	domains    []string
	pathPrefix string
	local      string
}

func (in *tunnelInput) normalize() (tunnelFields, error) {
	var f tunnelFields
	f.name = strings.TrimSpace(in.Name)
	if f.name == "" {
		return f, errors.New("name is required")
	}
	f.clientID = strings.TrimSpace(in.ClientID)
	if f.clientID == "" {
		return f, errors.New("client_id is required")
	}
	f.mode = strings.ToLower(strings.TrimSpace(in.Mode))
	// proto is only meaningful for mode=port; values are not validated here
	// (the data plane decides), only trimmed/lower-cased and passed through.
	f.proto = strings.ToLower(strings.TrimSpace(in.Proto))
	switch f.mode {
	case "", "http", "https", "tcp", "port":
	default:
		return f, errors.New(`mode must be "http", "https", "tcp" or "port"`)
	}
	f.local = strings.TrimSpace(in.Local)
	if f.local == "" {
		return f, errors.New("local is required")
	}
	if in.BindPort != nil {
		v := *in.BindPort
		f.bindPort = &v
	}
	f.bindAddr = strings.TrimSpace(in.BindAddr)
	seen := make(map[string]bool, len(in.Domains))
	f.domains = make([]string, 0, len(in.Domains))
	for _, d := range in.Domains {
		d = strings.TrimSpace(d)
		if d == "" || seen[strings.ToLower(d)] {
			continue
		}
		seen[strings.ToLower(d)] = true
		f.domains = append(f.domains, d)
	}
	if len(f.domains) == 0 && f.mode != "port" {
		return f, errors.New("at least one domain is required")
	}
	f.pathPrefix = strings.TrimSpace(in.PathPrefix)
	return f, nil
}

// applyDefaults fills the mode default (https), the http root path prefix and
// validates mode=port's bind_port. Non-port modes ignore bind_port/bind_addr.
func (f *tunnelFields) applyDefaults(defaultMode string) error {
	if f.mode == "" {
		f.mode = defaultMode
	}
	if f.mode == "http" && f.pathPrefix == "" {
		f.pathPrefix = "/"
	}
	if f.mode == "port" {
		if f.bindPort == nil {
			return errors.New("bind_port is required for mode=port")
		}
		if *f.bindPort < 1 || *f.bindPort > 65535 {
			return errors.New("bind_port must be between 1 and 65535")
		}
		if f.proto == "" {
			f.proto = "tcp"
		}
		f.pathPrefix = ""
	} else {
		f.bindPort = nil
		f.bindAddr = ""
		f.proto = ""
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
		out = append(out, tunnelDTO(t, state.Stats.Tunnels))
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
	f, err := in.normalize()
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid_request", err.Error())
		return
	}
	if err := f.applyDefaults("https"); err != nil {
		writeError(w, http.StatusBadRequest, "invalid_request", err.Error())
		return
	}
	if f.mode == "port" && s.rejectReservedPort(w, *f.bindPort) {
		return
	}
	if f.mode == "port" && !s.portAllowed(*f.bindPort) {
		writeError(w, http.StatusBadRequest, "port_not_allowed",
			fmt.Sprintf("bind_port %d is not within port_range %q", *f.bindPort, s.effectivePortRange()))
		return
	}
	status, msg := s.checkTunnelRefs(f.name, "")
	if status != 0 {
		code := "conflict"
		if status == http.StatusInternalServerError {
			code = "internal_error"
		}
		writeError(w, status, code, msg)
		return
	}
	if status, msg := s.checkTunnelRouteConflict(f, ""); status != 0 {
		code := "conflict"
		if status == http.StatusInternalServerError {
			code = "internal_error"
		}
		writeError(w, status, code, msg)
		return
	}

	id, err := store.NewID()
	if err != nil {
		s.log.Error("generate tunnel id failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to generate id")
		return
	}
	now := time.Now().Unix()
	enabled := true
	if in.Enabled != nil {
		enabled = *in.Enabled
	}
	rec := store.Tunnel{
		ID:         id,
		Name:       f.name,
		ClientID:   f.clientID,
		Mode:       f.mode,
		Proto:      f.proto,
		BindPort:   f.bindPort,
		BindAddr:   f.bindAddr,
		Domains:    f.domains,
		PathPrefix: f.pathPrefix,
		Local:      f.local,
		Enabled:    enabled,
		CreatedAt:  now,
		UpdatedAt:  now,
	}
	if err := s.store.CreateTunnel(rec); err != nil {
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
	s.writeTunnel(w, rec, http.StatusCreated)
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
	f, err := in.normalize()
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid_request", err.Error())
		return
	}
	existingMode := existing.Mode
	if existingMode == "" {
		existingMode = "https"
	}
	if err := f.applyDefaults(existingMode); err != nil {
		writeError(w, http.StatusBadRequest, "invalid_request", err.Error())
		return
	}
	if f.mode == "port" && s.rejectReservedPort(w, *f.bindPort) {
		return
	}
	if f.mode == "port" && !s.portAllowed(*f.bindPort) {
		writeError(w, http.StatusBadRequest, "port_not_allowed",
			fmt.Sprintf("bind_port %d is not within port_range %q", *f.bindPort, s.effectivePortRange()))
		return
	}
	status, msg := s.checkTunnelRefs(f.name, id)
	if status != 0 {
		code := "conflict"
		if status == http.StatusInternalServerError {
			code = "internal_error"
		}
		writeError(w, status, code, msg)
		return
	}
	if status, msg := s.checkTunnelRouteConflict(f, id); status != 0 {
		code := "conflict"
		if status == http.StatusInternalServerError {
			code = "internal_error"
		}
		writeError(w, status, code, msg)
		return
	}
	updated := existing
	updated.Name = f.name
	updated.ClientID = f.clientID
	updated.Mode = f.mode
	updated.Proto = f.proto
	updated.BindPort = f.bindPort
	updated.BindAddr = f.bindAddr
	updated.Domains = f.domains
	updated.PathPrefix = f.pathPrefix
	updated.Local = f.local
	if in.Enabled != nil {
		updated.Enabled = *in.Enabled
	}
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
	dto := tunnelDTO(t, state.Stats.Tunnels)
	// A bind failure is not a failed write: report it alongside the saved
	// tunnel so the console can say "端口绑定失败，已保留旧监听".
	if len(state.Apply.PortErrors) > 0 {
		dto.PortErrors = make(map[string]string, len(state.Apply.PortErrors))
		for name, msg := range state.Apply.PortErrors {
			dto.PortErrors[name] = msg
		}
	}
	writeJSON(w, status, dto)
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

// normalizeTunnelDomain lowercases a domain and strips any :port suffix (and
// IPv6 brackets) so conflict checks match the data plane's host normalization.
// Wildcards are compared literally: *.example.com only equals *.example.com.
func normalizeTunnelDomain(domain string) string {
	d := strings.ToLower(strings.TrimSpace(domain))
	if strings.HasPrefix(d, "[") {
		if i := strings.Index(d, "]"); i > 0 {
			d = d[1:i]
		}
	} else if i := strings.LastIndex(d, ":"); i >= 0 && !strings.Contains(d[i+1:], ":") {
		d = d[:i]
	}
	return strings.TrimRight(d, ".")
}

// normalizeTunnelPathPrefix folds an empty prefix to "/" and removes trailing
// slashes so "", "/", "/api" and "/api/" compare equal.
func normalizeTunnelPathPrefix(prefix string) string {
	p := strings.TrimSpace(prefix)
	if p == "" {
		return "/"
	}
	if !strings.HasPrefix(p, "/") {
		p = "/" + p
	}
	p = path.Clean(p)
	if p == "." {
		return "/"
	}
	return p
}

// tunnelRouteClass groups modes that share a routing decision: tcp entries are
// picked by SNI/TLS, non-tcp entries (https/http) by Host (+ path_prefix).
func tunnelRouteClass(mode string) string {
	if strings.EqualFold(strings.TrimSpace(mode), "tcp") {
		return "tcp"
	}
	return "plain"
}

// checkTunnelRouteConflict rejects a tunnel that would make routing
// non-deterministic: same domain + same class (tcp vs non-tcp) + same
// path_prefix for non-tcp entries. tcp + https/http on the same domain is
// allowed (TLS goes to tcp, plaintext to the non-tcp entry), as are multiple
// non-tcp entries with different path prefixes.
func (s *Server) checkTunnelRouteConflict(f tunnelFields, excludeID string) (int, string) {
	if f.mode == "port" || len(f.domains) == 0 {
		return 0, ""
	}
	existing, err := s.store.ListTunnels()
	if err != nil {
		s.log.Error("list tunnels for route conflict check failed", "err", err)
		return http.StatusInternalServerError, "failed to validate tunnel routes"
	}
	class := tunnelRouteClass(f.mode)
	pathPrefix := normalizeTunnelPathPrefix(f.pathPrefix)
	for _, t := range existing {
		if t.ID == excludeID || t.Mode == "port" {
			continue
		}
		if tunnelRouteClass(t.Mode) != class {
			continue
		}
		if class != "tcp" && normalizeTunnelPathPrefix(t.PathPrefix) != pathPrefix {
			continue
		}
		for _, domain := range f.domains {
			norm := normalizeTunnelDomain(domain)
			if norm == "" {
				continue
			}
			for _, other := range t.Domains {
				if normalizeTunnelDomain(other) != norm {
					continue
				}
				return http.StatusConflict, routeConflictMessage(norm, class, t)
			}
		}
	}
	return 0, ""
}

func routeConflictMessage(domain, class string, other store.Tunnel) string {
	if class == "tcp" {
		return fmt.Sprintf("域名 %s 已被隧道 %s（tcp）占用；同一域名只能有一条 tcp 透传隧道，请换一个域名，或把该域名的明文入口建为 mode=https / mode=http（它们与 tcp 不冲突）", domain, other.Name)
	}
	otherMode := other.Mode
	if otherMode == "" {
		otherMode = "https"
	}
	otherPath := normalizeTunnelPathPrefix(other.PathPrefix)
	return fmt.Sprintf("域名 %s 已被隧道 %s（%s %s）占用；同域非 tcp 隧道需使用不同的 path_prefix，若要让 443 走透传请建 mode=tcp，它不与明文条目冲突", domain, other.Name, otherMode, otherPath)
}
