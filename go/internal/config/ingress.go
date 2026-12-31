package config

import "strings"

// Default ingress (domain routing) listen addresses used when enabled and the
// configured address is empty.
const (
	DefaultIngressHTTPListen  = "0.0.0.0:80"
	DefaultIngressHTTPSListen = "0.0.0.0:443"
)

// ResolveIngressAddrs computes the ingress addresses sent to the data plane.
// When disabled both are empty (saved addresses are kept in settings and are
// not modified). When enabled, empty addresses fall back to the 80/443
// defaults.
func ResolveIngressAddrs(enabled bool, httpAddr, httpsAddr string) (string, string) {
	if !enabled {
		return "", ""
	}
	httpAddr = strings.TrimSpace(httpAddr)
	httpsAddr = strings.TrimSpace(httpsAddr)
	if httpAddr == "" {
		httpAddr = DefaultIngressHTTPListen
	}
	if httpsAddr == "" {
		httpsAddr = DefaultIngressHTTPSListen
	}
	return httpAddr, httpsAddr
}
