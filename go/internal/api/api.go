package api

import (
	"log/slog"
	"net"
	"net/http"
	"strconv"
	"strings"

	"pierce/pierced/internal/auth"
	"pierce/pierced/internal/config"
	"pierce/pierced/internal/store"
	"pierce/pierced/internal/supervisor"
	"pierce/pierced/internal/updater"
)

// Server wires the REST API handlers to the store, auth manager and
// supervisor.
type Server struct {
	cfg           *config.Config
	store         *store.Store
	auth          *auth.Manager
	sup           *supervisor.Supervisor
	updater       *updater.Updater
	clientUpdates *supervisor.ClientUpdateStore
	log           *slog.Logger
	webDir        string
}

// New creates an API server.
func New(cfg *config.Config, st *store.Store, am *auth.Manager, sup *supervisor.Supervisor, log *slog.Logger) *Server {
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

// applyConfig pushes the latest persisted configuration to the data plane.
// Failures are logged; the request has already been committed to SQLite.
func (s *Server) applyConfig() {
	if s.sup == nil {
		return
	}
	if err := s.sup.Apply(); err != nil {
		s.log.Warn("apply config to data plane failed", "err", err)
	}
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

// portReserved reports whether port is owned by the gateway or by an enabled
// ingress (domain-routing) listener. `mode=port` tunnels can never bind them;
// when ingress is disabled its ports are not reserved.
func (s *Server) portReserved(port int) bool {
	var rs store.RuntimeSettings
	if eff, err := s.effectiveSettings(); err == nil {
		rs = eff
	} else if s.cfg != nil {
		rs = store.RuntimeSettings{
			GatewayListen:      s.cfg.GatewayListen,
			IngressEnabled:     s.cfg.IngressEnabled,
			IngressHTTPListen:  s.cfg.IngressHTTPListen,
			IngressHTTPSListen: s.cfg.IngressHTTPSListen,
		}
	}
	ingressHTTP, ingressHTTPS := config.ResolveIngressAddrs(rs.IngressEnabled, rs.IngressHTTPListen, rs.IngressHTTPSListen)
	addrs := []string{rs.GatewayListen, ingressHTTP, ingressHTTPS}
	want := strconv.Itoa(port)
	for _, a := range addrs {
		a = strings.TrimSpace(a)
		if a == "" {
			continue
		}
		if _, p, err := net.SplitHostPort(a); err == nil && p == want {
			return true
		}
	}
	return false
}
