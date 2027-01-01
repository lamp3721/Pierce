package store

import (
	"fmt"
	"path"
	"strconv"
	"strings"
)

// TunnelModelSchemaVersion is the settings.schema_version value that marks the
// v3 tunnel model (kind=site|port). v2 databases carry "3"; the migration below
// runs once and bumps it to this value.
const TunnelModelSchemaVersion = 4

// TunnelMigration is one line of the v2 -> v3 migration report.
type TunnelMigration struct {
	Message string
	Warning bool
}

// NormalizeTunnelDomain lowercases a domain, strips a :port suffix (and IPv6
// brackets) and a trailing dot, so conflict checks and migration grouping match
// the data plane's host normalization. Wildcards stay literal: *.example.com
// only equals *.example.com.
func NormalizeTunnelDomain(domain string) string {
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

// NormalizeSitePathPrefix folds an empty prefix to "/" and removes trailing
// slashes so "", "/" and "/api/" compare and route consistently.
func NormalizeSitePathPrefix(prefix string) string {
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

func schemaVersionAtLeast(raw string, want int) bool {
	n, err := strconv.Atoi(strings.TrimSpace(raw))
	if err != nil {
		return false
	}
	return n >= want
}

// MigrateTunnelsToV3 converts v2 rows (mode/local/path_prefix) into the v3 site
// / port model exactly once. The guard is settings.schema_version: it is bumped
// to TunnelModelSchemaVersion after a successful run, so a second start is a
// no-op. Rows that still carry a v2 mode also re-trigger the conversion (a
// partially written migration is repaired instead of silently kept).
func (s *Store) MigrateTunnelsToV3() ([]TunnelMigration, error) {
	version, _, err := s.GetSetting("schema_version")
	if err != nil {
		return nil, err
	}
	all, err := s.ListTunnels()
	if err != nil {
		return nil, err
	}
	legacy := make([]Tunnel, 0)
	for _, t := range all {
		if strings.TrimSpace(t.Mode) != "" {
			legacy = append(legacy, t)
		}
	}
	if schemaVersionAtLeast(version, TunnelModelSchemaVersion) && len(legacy) == 0 {
		return nil, nil
	}

	var logs []TunnelMigration
	// v3 sites already present plus the ones converted in this run. Used both
	// for the https+tcp merge and for the one-site-per-domain invariant.
	sites := make([]Tunnel, 0, len(all))
	occupied := make(map[string]string)
	registerSite := func(t Tunnel) {
		sites = append(sites, t)
		for _, d := range t.Domains {
			if norm := NormalizeTunnelDomain(d); norm != "" {
				occupied[norm] = t.Name
			}
		}
	}
	for _, t := range all {
		if strings.TrimSpace(t.Mode) == "" && t.IsSite() {
			registerSite(t)
		}
	}

	for _, old := range legacy {
		switch old.Mode {
		case "port":
			converted := convertV2Port(old)
			if err := s.UpdateTunnel(converted); err != nil {
				return logs, fmt.Errorf("migrate tunnel %s: %w", old.Name, err)
			}
			logs = append(logs, TunnelMigration{Message: fmt.Sprintf("tunnel %s migrated: mode=port -> port", old.Name)})

		case "tcp":
			domains := normalizedDomains(old.Domains)
			// Merge into an existing plain-terminating site of the same domain:
			// its https block becomes SNI passthrough (https/tls).
			if idx := findMergeCandidate(sites, domains, func(c Tunnel) bool {
				return c.HTTP != nil && c.HTTPS != nil && c.HTTPS.Backend == HTTPSBackendPlain
			}); idx >= 0 {
				base := sites[idx]
				base.HTTPS = &SiteHTTPS{Upstream: old.Local, Backend: HTTPSBackendTLS}
				base.UpdatedAt = nowUnix()
				if err := s.UpdateTunnel(base); err != nil {
					return logs, fmt.Errorf("merge tunnel %s into %s: %w", old.Name, base.Name, err)
				}
				if err := s.DeleteTunnel(old.ID); err != nil {
					return logs, fmt.Errorf("delete merged tunnel %s: %w", old.Name, err)
				}
				sites[idx] = base
				logs = append(logs, TunnelMigration{Message: fmt.Sprintf(
					"tunnel %s merged into site %s: mode=tcp -> https/tls", old.Name, base.Name)})
				continue
			}
			if owner := domainOwner(occupied, domains); owner != "" {
				if err := s.disableMigratedSite(old, owner); err != nil {
					return logs, err
				}
				logs = append(logs, TunnelMigration{Warning: true, Message: fmt.Sprintf(
					"tunnel %s disabled: domain %s already belongs to site %s", old.Name, firstDomain(domains), owner)})
				continue
			}
			converted := convertV2TCP(old)
			if err := s.UpdateTunnel(converted); err != nil {
				return logs, fmt.Errorf("migrate tunnel %s: %w", old.Name, err)
			}
			registerSite(converted)
			logs = append(logs, TunnelMigration{Message: fmt.Sprintf("tunnel %s migrated: mode=tcp -> site(https/tls)", old.Name)})

		case "https", "http":
			domains := normalizedDomains(old.Domains)
			// The mirror case: a tcp-only site already exists for the domain.
			if idx := findMergeCandidate(sites, domains, func(c Tunnel) bool {
				return c.HTTP == nil && c.HTTPS != nil && c.HTTPS.Backend == HTTPSBackendTLS
			}); idx >= 0 {
				base := sites[idx]
				httpBlock := httpBlockFromV2(old)
				base.HTTP = httpBlock
				base.UpdatedAt = nowUnix()
				if err := s.UpdateTunnel(base); err != nil {
					return logs, fmt.Errorf("merge tunnel %s into %s: %w", old.Name, base.Name, err)
				}
				if err := s.DeleteTunnel(old.ID); err != nil {
					return logs, fmt.Errorf("delete merged tunnel %s: %w", old.Name, err)
				}
				sites[idx] = base
				logs = append(logs, TunnelMigration{Message: fmt.Sprintf(
					"tunnel %s merged into site %s: mode=%s -> http+https/tls", old.Name, base.Name, old.Mode)})
				continue
			}
			if owner := domainOwner(occupied, domains); owner != "" {
				if err := s.disableMigratedSite(old, owner); err != nil {
					return logs, err
				}
				logs = append(logs, TunnelMigration{Warning: true, Message: fmt.Sprintf(
					"tunnel %s disabled: domain %s already belongs to site %s (both sides terminate TLS and cannot merge)",
					old.Name, firstDomain(domains), owner)})
				continue
			}
			converted := convertV2PlainSite(old)
			if err := s.UpdateTunnel(converted); err != nil {
				return logs, fmt.Errorf("migrate tunnel %s: %w", old.Name, err)
			}
			registerSite(converted)
			logs = append(logs, TunnelMigration{Message: fmt.Sprintf(
				"tunnel %s migrated: mode=%s -> site(http+https/plain)", old.Name, old.Mode)})

		default:
			if err := s.disableMigratedSite(old, "unknown v2 mode "+old.Mode); err != nil {
				return logs, err
			}
			logs = append(logs, TunnelMigration{Warning: true, Message: fmt.Sprintf(
				"tunnel %s disabled: unsupported v2 mode %q", old.Name, old.Mode)})
		}
	}

	if err := s.SetSetting("schema_version", strconv.Itoa(TunnelModelSchemaVersion)); err != nil {
		return logs, err
	}
	return logs, nil
}

// findMergeCandidate returns the index of a site that shares a domain and
// satisfies want, or -1.
func findMergeCandidate(sites []Tunnel, domains []string, want func(Tunnel) bool) int {
	if len(domains) == 0 {
		return -1
	}
	for i := range sites {
		if !want(sites[i]) {
			continue
		}
		if domainsOverlap(sites[i].Domains, domains) {
			return i
		}
	}
	return -1
}

func domainsOverlap(a, b []string) bool {
	if len(a) == 0 || len(b) == 0 {
		return false
	}
	seen := make(map[string]struct{}, len(a))
	for _, d := range a {
		if norm := NormalizeTunnelDomain(d); norm != "" {
			seen[norm] = struct{}{}
		}
	}
	for _, d := range b {
		if norm := NormalizeTunnelDomain(d); norm != "" {
			if _, ok := seen[norm]; ok {
				return true
			}
		}
	}
	return false
}

func normalizedDomains(domains []string) []string {
	out := make([]string, 0, len(domains))
	for _, d := range domains {
		if norm := NormalizeTunnelDomain(d); norm != "" {
			out = append(out, norm)
		}
	}
	return out
}

func firstDomain(domains []string) string {
	if len(domains) == 0 {
		return ""
	}
	return domains[0]
}

func domainOwner(occupied map[string]string, domains []string) string {
	for _, d := range domains {
		if owner, ok := occupied[d]; ok {
			return owner
		}
	}
	return ""
}

func convertV2Port(old Tunnel) Tunnel {
	t := old
	t.Kind = TunnelKindPort
	t.Upstream = old.Local
	t.BindAddr = old.BindAddr
	if strings.TrimSpace(t.Proto) == "" {
		t.Proto = "tcp"
	}
	t.Domains = []string{}
	t.HTTP = nil
	t.HTTPS = nil
	t.Mode = ""
	t.Local = ""
	t.PathPrefix = ""
	t.UpdatedAt = nowUnix()
	return t
}

func convertV2TCP(old Tunnel) Tunnel {
	t := old
	t.Kind = TunnelKindSite
	t.HTTP = nil
	t.HTTPS = &SiteHTTPS{Upstream: old.Local, Backend: HTTPSBackendTLS}
	t.BindPort = nil
	t.BindAddr = ""
	t.Proto = ""
	t.Upstream = ""
	t.Mode = ""
	t.Local = ""
	t.PathPrefix = ""
	t.UpdatedAt = nowUnix()
	return t
}

func convertV2PlainSite(old Tunnel) Tunnel {
	httpBlock := httpBlockFromV2(old)
	t := old
	t.Kind = TunnelKindSite
	t.HTTP = httpBlock
	t.HTTPS = &SiteHTTPS{Upstream: old.Local, Backend: HTTPSBackendPlain}
	t.BindPort = nil
	t.BindAddr = ""
	t.Proto = ""
	t.Upstream = ""
	t.Mode = ""
	t.Local = ""
	t.PathPrefix = ""
	t.UpdatedAt = nowUnix()
	return t
}

// httpBlockFromV2 maps a v2 https/http row's upstream (and http mode's single
// path_prefix) to a v3 http block.
func httpBlockFromV2(old Tunnel) *SiteHTTP {
	block := &SiteHTTP{Upstream: old.Local}
	if strings.TrimSpace(old.PathPrefix) != "" {
		block.Paths = []SitePath{{
			Prefix:   NormalizeSitePathPrefix(old.PathPrefix),
			Upstream: old.Local,
		}}
	}
	return block
}

// disableMigratedSite keeps a v2 row that cannot share its domain but marks it
// disabled and releases the domain, preserving the one-domain-one-site rule.
func (s *Store) disableMigratedSite(old Tunnel, reason string) error {
	t := convertV2PlainSite(old)
	if old.Mode == "tcp" {
		t = convertV2TCP(old)
	}
	if old.Mode == "port" {
		t = convertV2Port(old)
	}
	t.Enabled = false
	t.Domains = []string{}
	if err := s.UpdateTunnel(t); err != nil {
		return fmt.Errorf("disable tunnel %s (%s): %w", old.Name, reason, err)
	}
	return nil
}
