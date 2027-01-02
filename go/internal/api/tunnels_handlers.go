package api

import (
	"errors"
	"fmt"
	"net/http"
	"strings"
	"time"

	"pierce/pierced/internal/store"
)

// tunnelPathInput is one L7 path route of a site's plaintext block.
type tunnelPathInput struct {
	Prefix   string `json:"prefix"`
	Upstream string `json:"upstream"`
}

// tunnelHTTPInput is a site's plaintext entry (spec-v3 §2.1). Backend selects
// the outbound protocol: plain (default) or tls (re-encrypt at the edge).
// Ports is the removed v3.2 field: it is only decoded so the handler can reject
// it with a clear error instead of silently ignoring a caller's intent.
type tunnelHTTPInput struct {
	Upstream  string            `json:"upstream"`
	Ports     []int             `json:"ports"`
	Paths     []tunnelPathInput `json:"paths"`
	Backend   string            `json:"backend"`
	TLSVerify *bool             `json:"tls_verify"`
	TLSSNI    string            `json:"tls_sni"`
}

// tunnelHTTPSInput is a site's TLS entry (spec-v3 §2.1). tls_verify/tls_sni are
// accepted as fields only so the handler can reject them: passthrough never
// opens a new TLS connection. Ports is the removed v3.2 field (rejected).
type tunnelHTTPSInput struct {
	Upstream  string            `json:"upstream"`
	Backend   string            `json:"backend"`
	Ports     []int             `json:"ports"`
	Paths     []tunnelPathInput `json:"paths"`
	TLSVerify *bool             `json:"tls_verify"`
	TLSSNI    string            `json:"tls_sni"`
}

// tunnelInput is the v3 POST/PUT body. The v2 fields (mode/local/path_prefix)
// only exist so the handler can reject the old shape with a pointer to
// docs/spec-v3.md.
type tunnelInput struct {
	Kind     string   `json:"kind"`
	Name     string   `json:"name"`
	ClientID string   `json:"client_id"`
	Enabled  *bool    `json:"enabled"`
	Domains  []string `json:"domains"`

	HTTP  *tunnelHTTPInput  `json:"http"`
	HTTPS *tunnelHTTPSInput `json:"https"`

	BindPort *int   `json:"bind_port"`
	BindAddr string `json:"bind_addr"`
	Proto    string `json:"proto"`
	Upstream string `json:"upstream"`

	// v2-only fields (rejected).
	Mode       string `json:"mode"`
	PathPrefix string `json:"path_prefix"`
	Local      string `json:"local"`
}

const v2ShapeMessage = "v2 隧道格式（mode/local/path_prefix）已移除；POST/PUT /api/tunnels 只接受 docs/spec-v3.md 的 kind=site|port 结构"

const portsRemovedMessage = "http.ports / https.ports 已移除：站点现在一律在所有公网入口端口生效，无需也无法按端口过滤"

// hasRemovedPorts reports whether the body still selects entry ports. A `ports`
// key with an empty/null list is accepted (treated as absent); a non-empty list
// is rejected so callers are not misled into thinking it still filters.
func (in *tunnelInput) hasRemovedPorts() bool {
	return (in.HTTP != nil && len(in.HTTP.Ports) > 0) || (in.HTTPS != nil && len(in.HTTPS.Ports) > 0)
}

// normalize converts the request body into the v3 storage model.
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
	if strings.TrimSpace(in.Mode) != "" || strings.TrimSpace(in.Local) != "" || strings.TrimSpace(in.PathPrefix) != "" {
		return t, errors.New(v2ShapeMessage)
	}
	t.Kind = strings.ToLower(strings.TrimSpace(in.Kind))
	switch t.Kind {
	case store.TunnelKindSite:
		if err := normalizeSiteInput(&t, in); err != nil {
			return store.Tunnel{}, err
		}
	case store.TunnelKindPort:
		if err := normalizePortInput(&t, in); err != nil {
			return store.Tunnel{}, err
		}
	default:
		return store.Tunnel{}, fmt.Errorf(`kind must be "site" or "port" (see docs/spec-v3.md)`)
	}
	return t, nil
}

func normalizeSiteInput(t *store.Tunnel, in *tunnelInput) error {
	if in.BindPort != nil || strings.TrimSpace(in.BindAddr) != "" ||
		strings.TrimSpace(in.Proto) != "" || strings.TrimSpace(in.Upstream) != "" {
		return errors.New("bind_port / bind_addr / proto / upstream 只用于 kind=port")
	}
	domains, err := normalizeDomains(in.Domains)
	if err != nil {
		return err
	}
	t.Domains = domains
	if in.HTTP == nil && in.HTTPS == nil {
		return errors.New("kind=site 至少需要 http 或 https 其中一个入口块")
	}
	if in.HTTP != nil {
		block, err := normalizeHTTPBlock(in.HTTP)
		if err != nil {
			return err
		}
		t.HTTP = block
	}
	if in.HTTPS != nil {
		block, err := normalizeHTTPSBlock(in.HTTPS)
		if err != nil {
			return err
		}
		t.HTTPS = block
	}
	t.BindPort = nil
	t.BindAddr = ""
	t.Proto = ""
	t.Upstream = ""
	return nil
}

func normalizePortInput(t *store.Tunnel, in *tunnelInput) error {
	if len(in.Domains) > 0 || in.HTTP != nil || in.HTTPS != nil {
		return errors.New("kind=port 不接受 domains / http / https")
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
	if t.Upstream == "" {
		return errors.New("upstream is required for kind=port")
	}
	t.Proto = strings.ToLower(strings.TrimSpace(in.Proto))
	switch t.Proto {
	case "":
		t.Proto = "tcp"
	case "tcp", "udp":
	default:
		return errors.New(`proto must be "tcp" or "udp"`)
	}
	t.Domains = []string{}
	t.HTTP = nil
	t.HTTPS = nil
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
		if _, ok := seen[norm]; ok {
			continue
		}
		seen[norm] = struct{}{}
		out = append(out, d)
	}
	if len(out) == 0 {
		return nil, errors.New("domains is required for kind=site")
	}
	return out, nil
}

func normalizeSitePaths(field string, in []tunnelPathInput) ([]store.SitePath, error) {
	out := make([]store.SitePath, 0, len(in))
	seen := make(map[string]struct{}, len(in))
	for _, p := range in {
		prefix := store.NormalizeSitePathPrefix(p.Prefix)
		pathUpstream := strings.TrimSpace(p.Upstream)
		if pathUpstream == "" {
			return nil, fmt.Errorf("%s[%s].upstream is required", field, prefix)
		}
		if _, ok := seen[prefix]; ok {
			return nil, fmt.Errorf("%s 中 %s 重复", field, prefix)
		}
		seen[prefix] = struct{}{}
		out = append(out, store.SitePath{Prefix: prefix, Upstream: pathUpstream})
	}
	return out, nil
}

func normalizeHTTPBlock(in *tunnelHTTPInput) (*store.SiteHTTP, error) {
	upstream := strings.TrimSpace(in.Upstream)
	if upstream == "" {
		return nil, errors.New("http.upstream is required")
	}
	paths, err := normalizeSitePaths("http.paths", in.Paths)
	if err != nil {
		return nil, err
	}
	backend := strings.ToLower(strings.TrimSpace(in.Backend))
	if backend == "" {
		backend = store.HTTPSBackendPlain
	}
	switch backend {
	case store.HTTPSBackendPlain:
		if strings.TrimSpace(in.TLSSNI) != "" {
			return nil, errors.New("http.tls_sni is only valid with http.backend=tls")
		}
		if in.TLSVerify != nil && !*in.TLSVerify {
			return nil, errors.New("http.tls_verify=false is only valid with http.backend=tls")
		}
		return &store.SiteHTTP{Upstream: upstream, Paths: paths, Backend: backend}, nil
	case store.HTTPSBackendTLS:
	default:
		return nil, errors.New(`http.backend must be "tls" or "plain"`)
	}
	sni := strings.ToLower(strings.TrimSpace(in.TLSSNI))
	if sni != "" && !validTLSHostname(sni) {
		return nil, fmt.Errorf("http.tls_sni %q is not a valid hostname", sni)
	}
	verify := true
	if in.TLSVerify != nil {
		verify = *in.TLSVerify
	}
	return &store.SiteHTTP{
		Upstream: upstream, Paths: paths,
		Backend: backend, TLSVerify: &verify, TLSSNI: sni,
	}, nil
}

func normalizeHTTPSBlock(in *tunnelHTTPSInput) (*store.SiteHTTPS, error) {
	upstream := strings.TrimSpace(in.Upstream)
	if upstream == "" {
		return nil, errors.New("https.upstream is required")
	}
	if in.TLSVerify != nil || strings.TrimSpace(in.TLSSNI) != "" {
		return nil, errors.New("https 块不接受 tls_verify / tls_sni（透传不会发起新的 TLS 连接）")
	}
	backend := strings.ToLower(strings.TrimSpace(in.Backend))
	switch backend {
	case "":
		backend = store.HTTPSBackendTLS
	case store.HTTPSBackendTLS, store.HTTPSBackendPlain:
	default:
		return nil, errors.New(`https.backend must be "tls" or "plain"`)
	}
	paths, err := normalizeSitePaths("https.paths", in.Paths)
	if err != nil {
		return nil, err
	}
	return &store.SiteHTTPS{Upstream: upstream, Backend: backend, Paths: paths}, nil
}

func validTLSHostname(host string) bool {
	host = strings.TrimSuffix(host, ".")
	if host == "" || len(host) > 253 {
		return false
	}
	for _, label := range strings.Split(host, ".") {
		if len(label) == 0 || len(label) > 63 {
			return false
		}
		if label[0] == '-' || label[len(label)-1] == '-' {
			return false
		}
		for _, r := range label {
			if (r < 'a' || r > 'z') && (r < '0' || r > '9') && r != '-' {
				return false
			}
		}
	}
	return true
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
	f, err := in.normalize()
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid_request", err.Error())
		return
	}
	f.Enabled = true
	if in.Enabled != nil {
		f.Enabled = *in.Enabled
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
	if status, msg := s.checkSiteDomains(f, ""); status != 0 {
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
	f, err := in.normalize()
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid_request", err.Error())
		return
	}
	f.Enabled = existing.Enabled
	if in.Enabled != nil {
		f.Enabled = *in.Enabled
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
	if status, msg := s.checkSiteDomains(f, id); status != 0 {
		writeRefCheckError(w, status, msg)
		return
	}
	updated := existing
	updated.Name = f.Name
	updated.ClientID = f.ClientID
	updated.Kind = f.Kind
	updated.Enabled = f.Enabled
	updated.Domains = f.Domains
	updated.HTTP = f.HTTP
	updated.HTTPS = f.HTTPS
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

// checkSiteDomains enforces the v3 invariant "one domain belongs to exactly one
// site" (spec-v3 §2.1): a domain may not appear in two site rows, because a
// domain is one exposed unit with both entry sides on the same record.
func (s *Server) checkSiteDomains(t store.Tunnel, excludeID string) (int, string) {
	if !t.IsSite() || len(t.Domains) == 0 {
		return 0, ""
	}
	existing, err := s.store.ListTunnels()
	if err != nil {
		s.log.Error("list tunnels for domain conflict check failed", "err", err)
		return http.StatusInternalServerError, "failed to validate site domains"
	}
	seen := make(map[string]struct{}, len(t.Domains))
	for _, d := range t.Domains {
		if norm := store.NormalizeTunnelDomain(d); norm != "" {
			seen[norm] = struct{}{}
		}
	}
	for _, other := range existing {
		if other.ID == excludeID {
			continue
		}
		if other.IsPort() || other.Mode == "port" {
			continue
		}
		for _, od := range other.Domains {
			norm := store.NormalizeTunnelDomain(od)
			if norm == "" {
				continue
			}
			if _, ok := seen[norm]; !ok {
				continue
			}
			return http.StatusConflict, fmt.Sprintf(
				"域名 %s 已被站点 %s 占用；同一域名只能属于一个 site，同域的多条路径请写进该站点的 http.paths",
				norm, other.Name)
		}
	}
	return 0, ""
}
