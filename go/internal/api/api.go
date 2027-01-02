package api

import (
	"log/slog"
	"net/http"
	"strings"

	"pierce/pierced/internal/auth"
	"pierce/pierced/internal/config"
	"pierce/pierced/internal/logstore"
	"pierce/pierced/internal/store"
	"pierce/pierced/internal/supervisor"
	"pierce/pierced/internal/updater"
)

// Supervisor is the data-plane control seam used by the API. The real
// implementation is *supervisor.Supervisor; tests substitute a fake to exercise
// apply failures.
type Supervisor interface {
	// Apply pushes the persisted config and waits for the data-plane ack.
	Apply() error
	// State returns the latest runtime snapshot.
	State() supervisor.State
}

// Server wires the REST API handlers to the store, auth manager and
// supervisor.
type Server struct {
	cfg           *config.Config
	store         *store.Store
	auth          *auth.Manager
	sup           Supervisor
	updater       *updater.Updater
	clientUpdates *supervisor.ClientUpdateStore
	logs          *logstore.Ring
	log           *slog.Logger
	webDir        string
}

// New creates an API server.
func New(cfg *config.Config, st *store.Store, am *auth.Manager, sup Supervisor, log *slog.Logger) *Server {
	if log == nil {
		log = slog.Default()
	}
	webDir := ""
	if cfg != nil {
		webDir = cfg.WebDir
	}
	return &Server{
		cfg:           cfg,
		store:         st,
		auth:          am,
		sup:           sup,
		clientUpdates: supervisor.NewClientUpdateStore(),
		logs:          logstore.New(logstore.DefaultSize),
		log:           log,
		webDir:        webDir,
	}
}

// SetClientUpdates attaches the shared client-update directive store (the same
// instance passed to supervisor.Options.ClientUpdates so pending directives
// are merged into apply configs).
func (s *Server) SetClientUpdates(store *supervisor.ClientUpdateStore) {
	if store != nil {
		s.clientUpdates = store
	}
}

// Handler returns the complete HTTP handler: /api routes plus the SPA static
// handler for everything else.
func (s *Server) Handler() http.Handler {
	root := http.NewServeMux()
	root.HandleFunc("GET /api/health", s.handleHealth)
	root.HandleFunc("POST /api/auth/login", s.handleLogin)
	// Self-hosted release archives: clients download without a JWT, so these
	// live on the public root next to the console.
	root.HandleFunc("GET /update/manifest.json", s.handleUpdateManifest)
	root.HandleFunc("GET /update/{path...}", s.handleUpdateFile)

	protected := http.NewServeMux()
	protected.HandleFunc("GET /api/auth/me", s.handleMe)
	protected.HandleFunc("POST /api/auth/password", s.handleChangePassword)
	protected.HandleFunc("GET /api/overview", s.handleOverview)
	protected.HandleFunc("GET /api/tunnels", s.handleListTunnels)
	protected.HandleFunc("POST /api/tunnels", s.handleCreateTunnel)
	protected.HandleFunc("PUT /api/tunnels/{id}", s.handleUpdateTunnel)
	protected.HandleFunc("DELETE /api/tunnels/{id}", s.handleDeleteTunnel)
	protected.HandleFunc("GET /api/clients", s.handleListClients)
	protected.HandleFunc("POST /api/clients", s.handleCreateClient)
	protected.HandleFunc("POST /api/clients/update", s.handleRequestClientUpdates)
	protected.HandleFunc("POST /api/clients/{id}/update", s.handleRequestClientUpdate)
	protected.HandleFunc("DELETE /api/clients/{id}/update", s.handleCancelClientUpdate)
	protected.HandleFunc("PUT /api/clients/{id}", s.handleUpdateClient)
	protected.HandleFunc("DELETE /api/clients/{id}", s.handleDeleteClient)
	protected.HandleFunc("GET /api/certs", s.handleListCerts)
	protected.HandleFunc("POST /api/certs", s.handleCreateCert)
	protected.HandleFunc("DELETE /api/certs/{id}", s.handleDeleteCert)
	protected.HandleFunc("GET /api/settings", s.handleGetSettings)
	protected.HandleFunc("PUT /api/settings", s.handlePutSettings)
	protected.HandleFunc("GET /api/logs", s.handleLogs)
	protected.HandleFunc("GET /api/logs/follow", s.handleLogsFollow)
	protected.HandleFunc("GET /api/version", s.handleVersion)
	protected.HandleFunc("POST /api/version/check", s.handleVersionCheck)
	protected.HandleFunc("GET /api/events", s.handleEvents)
	protected.HandleFunc("/api/", s.handleAPINotFound)

	root.Handle("/api/", s.auth.Middleware(protected))
	root.Handle("/", http.HandlerFunc(s.handleStatic))
	return root
}

func (s *Server) handleHealth(w http.ResponseWriter, _ *http.Request) {
	writeJSON(w, http.StatusOK, struct {
		Ok bool `json:"ok"`
	}{Ok: true})
}

func (s *Server) handleAPINotFound(w http.ResponseWriter, _ *http.Request) {
	writeError(w, http.StatusNotFound, "not_found", "endpoint not found")
}

func (s *Server) supervisorState() supervisor.State {
	if s.sup == nil {
		return supervisor.State{Series: []supervisor.SeriesPoint{}}
	}
	return s.sup.State()
}

// applyConfig pushes the latest persisted configuration to the data plane and
// reports whether the data plane acknowledged it. It is not an error for the
// data plane to be offline: the config is persisted and replayed on connect.
func (s *Server) applyConfig() error {
	if s.sup == nil {
		return nil
	}
	return s.sup.Apply()
}

// applyOrFail applies the current config and, when the data plane did not
// acknowledge it, writes 502 apply_failed and returns false. The write has
// already been committed to SQLite, which the message states explicitly.
func (s *Server) applyOrFail(w http.ResponseWriter) bool {
	err := s.applyConfig()
	if err == nil {
		return true
	}
	s.log.Error("apply config to data plane failed", "err", err)
	writeError(w, http.StatusBadGateway, "apply_failed",
		"配置已保存，但数据面未确认生效："+err.Error())
	return false
}

// effectivePortRange returns the effective allowed bind_port range
// (SQLite settings override the TOML default).
func (s *Server) effectivePortRange() string {
	rs, err := s.effectiveSettings()
	if err != nil {
		if s.cfg != nil {
			return strings.TrimSpace(s.cfg.PortRange)
		}
		return ""
	}
	return strings.TrimSpace(rs.PortRange)
}

func (s *Server) portAllowed(port int) bool {
	return config.PortRangeAllows(s.effectivePortRange(), port)
}

// reservedPorts returns the ports port-mapping tunnels may never bind: every
// tunnel_listen / public_http_listen / public_https_listen address plus the
// console listen port. It is derived from the effective settings, so adding or
// removing an entry releases or reserves its port without any extra switch.
func (s *Server) reservedPorts() map[int]bool {
	entries := make([]string, 0, 8)
	consoleListen := ""
	if rs, err := s.effectiveSettings(); err == nil {
		entries = append(entries, rs.TunnelListen...)
		entries = append(entries, rs.PublicHTTPListen...)
		entries = append(entries, rs.PublicHTTPSListen...)
	} else if s.cfg != nil {
		entries = append(entries, s.cfg.TunnelListen...)
		entries = append(entries, s.cfg.PublicHTTPListen...)
		entries = append(entries, s.cfg.PublicHTTPSListen...)
	}
	if s.cfg != nil {
		consoleListen = s.cfg.Listen
	}
	out := make(map[int]bool, len(entries)+1)
	for _, addr := range entries {
		if p := config.ListenPort(addr); p > 0 {
			out[p] = true
		}
	}
	if p := config.ListenPort(consoleListen); p > 0 {
		out[p] = true
	}
	return out
}

// portReserved reports whether port is owned by an entry listener or by the
// console listener.
func (s *Server) portReserved(port int) bool {
	return s.reservedPorts()[port]
}
