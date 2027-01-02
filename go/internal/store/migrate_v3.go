package store

import (
	"fmt"
	"sort"
	"strconv"
	"strings"
)

// TunnelModelSchemaVersion marks the two-primitive tunnel model
// (kind=domain|port). Databases using the removed v3 site model carry "4" and
// are migrated by MigrateTunnels; older v2 databases carry "3".
const TunnelModelSchemaVersion = 5

// TunnelMigration is one line of the tunnel model migration report.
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

func schemaVersionAtLeast(raw string, want int) bool {
	n, err := strconv.Atoi(strings.TrimSpace(raw))
	if err != nil {
		return false
	}
	return n >= want
}

// DeleteDisabledTunnels removes rows the old model marked enabled=false. The
// enabled flag no longer exists: a tunnel that exists is active, and stopping
// one means deleting it. Returns the removed names for the migration log and is
// idempotent.
func (s *Store) DeleteDisabledTunnels() ([]string, error) {
	rows, err := s.db.Query(`SELECT name FROM tunnels WHERE enabled = 0 ORDER BY created_at, id`)
	if err != nil {
		return nil, fmt.Errorf("scan disabled tunnels: %w", err)
	}
	defer rows.Close()
	names := make([]string, 0)
	for rows.Next() {
		var name string
		if err := rows.Scan(&name); err != nil {
			return nil, fmt.Errorf("scan disabled tunnel: %w", err)
		}
		names = append(names, name)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate disabled tunnels: %w", err)
	}
	if len(names) == 0 {
		return nil, nil
	}
	if _, err := s.db.Exec(`DELETE FROM tunnels WHERE enabled = 0`); err != nil {
		return nil, fmt.Errorf("delete disabled tunnels: %w", err)
	}
	return names, nil
}

// MigrateTunnels converts the removed models into the two-primitive one:
//   - v2 rows (mode/local/path_prefix) -> domain | port;
//   - v3 site rows (http/https blocks) -> domain, dropping https(plain).
//
// It runs once (settings.schema_version = TunnelModelSchemaVersion), is
// idempotent, and leaves one log line per converted/dropped row. Rows still in
// a removed shape re-trigger the run so a partially written migration is
// repaired instead of silently kept.
func (s *Store) MigrateTunnels() ([]TunnelMigration, error) {
	version, _, err := s.GetSetting("schema_version")
	if err != nil {
		return nil, err
	}
	// The enabled flag was removed: a disabled tunnel is deleted, not kept.
	removedDisabled, err := s.DeleteDisabledTunnels()
	if err != nil {
		return nil, err
	}
	// Fold the old per-site `ports` cleanup into the same one-off migration.
	clearedPorts, err := s.ClearLegacySitePorts()
	if err != nil {
		return nil, err
	}
	// Path-based splitting is removed: drop any stored `paths` arrays too.
	clearedPaths, err := s.ClearLegacyDomainPaths()
	if err != nil {
		return nil, err
	}
	all, err := s.ListTunnels()
	if err != nil {
		return nil, err
	}
	need := !schemaVersionAtLeast(version, TunnelModelSchemaVersion)
	if !need {
		for _, t := range all {
			if strings.TrimSpace(t.Mode) != "" || t.IsLegacySite() {
				need = true
				break
			}
		}
	}
	if !need {
		logs := make([]TunnelMigration, 0, 3)
		if len(removedDisabled) > 0 {
			logs = append(logs, TunnelMigration{Warning: true, Message: fmt.Sprintf(
				"removed %d disabled tunnel(s) (%s): 停用状态已移除，需要恢复请重建",
				len(removedDisabled), strings.Join(removedDisabled, ", "))})
		}
		if clearedPorts > 0 {
			logs = append(logs, TunnelMigration{Message: fmt.Sprintf(
				"cleared legacy site ports from %d tunnel(s)", clearedPorts)})
		}
		if clearedPaths > 0 {
			logs = append(logs, TunnelMigration{Warning: true, Message: fmt.Sprintf(
				"cleared legacy paths from %d tunnel(s); domains now forward the whole host", clearedPaths)})
		}
		return logs, nil
	}

	var logs []TunnelMigration
	if len(removedDisabled) > 0 {
		logs = append(logs, TunnelMigration{Warning: true, Message: fmt.Sprintf(
			"removed %d disabled tunnel(s) (%s): 停用状态已移除，需要恢复请重建",
			len(removedDisabled), strings.Join(removedDisabled, ", "))})
	}
	if clearedPorts > 0 {
		logs = append(logs, TunnelMigration{Message: fmt.Sprintf(
			"cleared legacy site ports from %d tunnel(s)", clearedPorts)})
	}
	if clearedPaths > 0 {
		logs = append(logs, TunnelMigration{Warning: true, Message: fmt.Sprintf(
			"cleared legacy paths from %d tunnel(s); domains now forward the whole host", clearedPaths)})
	}
	items := make([]*domainItem, 0)
	type portItem struct {
		t  Tunnel
		v2 bool
	}
	ports := make([]portItem, 0)
	byKey := make(map[string]*domainItem)
	occupied := make(map[string]string) // normalized domain -> tunnel name

	for _, t := range all {
		switch {
		case t.IsPort() || t.Mode == "port":
			ports = append(ports, portItem{t: convertToPort(t), v2: strings.TrimSpace(t.Mode) != ""})
		case t.IsDomain():
			// Already current model: leave untouched, but reserve its domains.
			for _, d := range t.DomainList() {
				if norm := NormalizeTunnelDomain(d); norm != "" {
					occupied[norm] = t.Name
				}
			}
		default:
			dom, msgs, disable, reason := domainFromLegacy(t)
			item := &domainItem{base: t, domain: dom, messages: msgs, disable: disable, reason: reason}
			key := domainSetKey(dom.Domains)
			if key == "" {
				item.disable = true
				if reason == "" {
					reason = "no usable domains"
				}
				item.reason = reason
				items = append(items, item)
				continue
			}
			if existing, ok := byKey[key]; ok {
				if domainConflict(existing.domain, dom) {
					item.disable = true
					item.reason = fmt.Sprintf("domain already served by tunnel %s", existing.base.Name)
					items = append(items, item)
					continue
				}
				mergeDomainFields(&existing.domain, dom)
				existing.messages = append(existing.messages, msgs...)
				existing.mergedIDs = append(existing.mergedIDs, t.ID)
				existing.mergedNames = append(existing.mergedNames, t.Name)
				continue
			}
			byKey[key] = item
			items = append(items, item)
		}
	}

	// Reserve domains for items in creation order; a later item that overlaps an
	// existing/earlier owner is disabled (never silently steals the domain).
	claimed := make(map[string]string)
	for _, it := range items {
		if it.disable {
			continue
		}
		owner := ""
		for _, d := range it.domain.Domains {
			norm := NormalizeTunnelDomain(d)
			if norm == "" {
				continue
			}
			if who, ok := occupied[norm]; ok {
				owner = who
				break
			}
			if who, ok := claimed[norm]; ok {
				owner = who
				break
			}
		}
		if owner != "" {
			it.disable = true
			it.reason = fmt.Sprintf("domain already belongs to %s", owner)
			continue
		}
		for _, d := range it.domain.Domains {
			if norm := NormalizeTunnelDomain(d); norm != "" {
				claimed[norm] = it.base.Name
			}
		}
	}

	// Persist port rows (also clears any leftover legacy columns).
	for _, p := range ports {
		if err := s.UpdateTunnel(p.t); err != nil {
			return logs, fmt.Errorf("migrate tunnel %s: %w", p.t.Name, err)
		}
		if p.v2 {
			logs = append(logs, TunnelMigration{Message: fmt.Sprintf("tunnel %s migrated: mode=port -> port", p.t.Name)})
		}
	}

	// Persist domain conversions. Rows that cannot be represented (only
	// https(plain), domain conflicts) are removed: there is no disabled state.
	for _, it := range items {
		if it.disable {
			if err := s.DeleteTunnel(it.base.ID); err != nil {
				return logs, fmt.Errorf("remove tunnel %s: %w", it.base.Name, err)
			}
			for _, id := range it.mergedIDs {
				if err := s.DeleteTunnel(id); err != nil {
					return logs, fmt.Errorf("delete merged tunnel %s: %w", id, err)
				}
			}
			logs = append(logs, it.messages...)
			logs = append(logs, TunnelMigration{Warning: true, Message: fmt.Sprintf(
				"tunnel %s removed: %s", it.base.Name, it.reason)})
			continue
		}
		final := it.base
		final.Kind = TunnelKindDomain
		final.BindPort = nil
		final.BindAddr = ""
		final.Proto = ""
		final.Upstream = ""
		final.Mode = ""
		final.Local = ""
		final.PathPrefix = ""
		final.legacyHTTP = nil
		final.legacyHTTPS = nil
		final.UpdatedAt = nowUnix()
		final.Domain = &it.domain
		if err := s.UpdateTunnel(final); err != nil {
			return logs, fmt.Errorf("migrate tunnel %s: %w", final.Name, err)
		}
		for _, id := range it.mergedIDs {
			if err := s.DeleteTunnel(id); err != nil {
				return logs, fmt.Errorf("delete merged tunnel %s: %w", id, err)
			}
		}
		logs = append(logs, it.messages...)
		domains := strings.Join(it.domain.Domains, ",")
		switch {
		case it.domain.TLSUpstream != "":
			logs = append(logs, TunnelMigration{Message: fmt.Sprintf(
				"tunnel %s migrated: site -> domain(%s, tls_upstream=%s)", final.Name, domains, it.domain.TLSUpstream)})
		default:
			logs = append(logs, TunnelMigration{Message: fmt.Sprintf(
				"tunnel %s migrated: site -> domain(%s)", final.Name, domains)})
		}
	}

	if err := s.SetSetting("schema_version", strconv.Itoa(TunnelModelSchemaVersion)); err != nil {
		return logs, err
	}
	return logs, nil
}

type domainItem struct {
	base        Tunnel
	domain      Domain
	messages    []TunnelMigration
	mergedIDs   []string
	mergedNames []string
	disable     bool
	reason      string
}

// domainFromLegacy turns a v2 row or a v3 site row into a domain payload,
// following docs/design-domain-port.md §5.
func domainFromLegacy(t Tunnel) (Domain, []TunnelMigration, bool, string) {
	domains := normalizedDomains(t.DomainList())
	dom := Domain{Domains: domains}
	var msgs []TunnelMigration

	if mode := strings.ToLower(strings.TrimSpace(t.Mode)); mode != "" {
		switch mode {
		case "tcp":
			// TLS passthrough only: there is no plaintext upstream to invent.
			dom.TLSUpstream = t.Local
			msgs = append(msgs, TunnelMigration{Message: fmt.Sprintf(
				"tunnel %s migrated: mode=tcp -> domain tls_upstream=%s", t.Name, t.Local)})
		case "https":
			dom.Upstream = t.Local
			msgs = append(msgs, TunnelMigration{Warning: true, Message: fmt.Sprintf(
				"tunnel %s: 旧 mode=https 的 TLS 终止已移除，仅保留明文 upstream=%s；内网服务若支持 TLS 请写 tls_upstream，或改用端口映射", t.Name, t.Local)})
		case "http":
			dom.Upstream = t.Local
			if strings.TrimSpace(t.PathPrefix) != "" {
				msgs = append(msgs, TunnelMigration{Warning: true, Message: fmt.Sprintf(
					"tunnel %s: 路径分流（path_prefix=%s）已移除，整条域名转发到 upstream=%s", t.Name, t.PathPrefix, t.Local)})
			}
			msgs = append(msgs, TunnelMigration{Message: fmt.Sprintf(
				"tunnel %s migrated: mode=http -> domain upstream=%s", t.Name, t.Local)})
		default:
			return dom, msgs, true, "unsupported v2 mode " + mode
		}
		return dom, msgs, false, ""
	}

	// kind=site: http block -> plaintext, https(tls) -> tls_upstream.
	h := t.legacyHTTP
	if h != nil {
		dom.Upstream = strings.TrimSpace(h.Upstream)
		if strings.EqualFold(strings.TrimSpace(h.Backend), "tls") {
			msgs = append(msgs, TunnelMigration{Warning: true, Message: fmt.Sprintf(
				"tunnel %s: http.backend=tls 的出站重新加密已移除，按明文 upstream=%s 保留", t.Name, h.Upstream)})
		}
	}
	if hs := t.legacyHTTPS; hs != nil {
		switch strings.ToLower(strings.TrimSpace(hs.Backend)) {
		case "", "tls":
			dom.TLSUpstream = strings.TrimSpace(hs.Upstream)
		case "plain":
			msgs = append(msgs, TunnelMigration{Warning: true, Message: fmt.Sprintf(
				"tunnel %s: https(plain) 的 TLS 终止已移除，丢弃 https 侧；需要 HTTPS 请写 tls_upstream 或改用端口映射", t.Name)})
			if h == nil {
				return dom, msgs, true, "only https(plain); cannot preserve without TLS termination"
			}
		}
	}
	if dom.Upstream == "" && dom.TLSUpstream == "" {
		return dom, msgs, true, "no upstream"
	}
	return dom, msgs, false, ""
}

func convertToPort(t Tunnel) Tunnel {
	out := t
	out.Kind = TunnelKindPort
	if strings.TrimSpace(t.Mode) != "" {
		out.Upstream = t.Local
	}
	if strings.TrimSpace(out.Proto) == "" {
		out.Proto = "tcp"
	}
	out.Domain = nil
	out.legacyHTTP = nil
	out.legacyHTTPS = nil
	out.Mode = ""
	out.Local = ""
	out.PathPrefix = ""
	out.UpdatedAt = nowUnix()
	return out
}

func domainSetKey(domains []string) string {
	norm := normalizedDomains(domains)
	if len(norm) == 0 {
		return ""
	}
	sort.Strings(norm)
	return strings.Join(norm, ",")
}

// domainConflict reports whether two contributions for the same host set
// provide different plaintext or TLS upstreams (i.e. they are competing
// records, not complementary http/tls halves).
func domainConflict(a, b Domain) bool {
	if a.Upstream != "" && b.Upstream != "" && a.Upstream != b.Upstream {
		return true
	}
	if a.TLSUpstream != "" && b.TLSUpstream != "" && a.TLSUpstream != b.TLSUpstream {
		return true
	}
	return false
}

func mergeDomainFields(dst *Domain, src Domain) {
	if dst.Upstream == "" {
		dst.Upstream = src.Upstream
	}
	if dst.TLSUpstream == "" {
		dst.TLSUpstream = src.TLSUpstream
	}
}

func normalizedDomains(domains []string) []string {
	out := make([]string, 0, len(domains))
	seen := make(map[string]struct{}, len(domains))
	for _, d := range domains {
		norm := NormalizeTunnelDomain(d)
		if norm == "" {
			continue
		}
		if _, ok := seen[norm]; ok {
			continue
		}
		seen[norm] = struct{}{}
		out = append(out, norm)
	}
	return out
}
