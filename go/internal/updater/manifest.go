package updater

import (
	"encoding/json"
	"fmt"
	"runtime"
	"strconv"
	"strings"
)

// Manifest is the release manifest published with each release.
//
// The envelope is schema 1 so that pre-dual-version binaries (which reject any
// other schema number) keep updating: `version` mirrors the server version and
// the two dedicated fields server_version / client_version travel alongside it
// (older parsers simply ignore unknown JSON fields). New parsers prefer the
// dedicated fields; schema 2 (no `version`, both dedicated fields required) is
// still accepted. ParseManifest always normalises both fields, so callers never
// have to look at Schema themselves.
type Manifest struct {
	Schema        int      `json:"schema"`
	ServerVersion string   `json:"server_version,omitempty"`
	ClientVersion string   `json:"client_version,omitempty"`
	PublishedAt   string   `json:"published_at"`
	MinSupported  string   `json:"min_supported"`
	Notes         string   `json:"notes"`
	URLBase       string   `json:"url_base"`
	Targets       []Target `json:"targets"`

	// Version is the schema 1 single version field. Generated manifests set it
	// to the server version for backward compatibility; ParseManifest uses it
	// only as a fallback when the dedicated fields are absent.
	Version string `json:"version,omitempty"`
}

// Target is one platform entry in the manifest.
type Target struct {
	ID      string        `json:"id"`
	Server  *Asset        `json:"server,omitempty"`
	Pierced *Asset        `json:"pierced,omitempty"`
	Client  *Asset        `json:"client,omitempty"`
	Docker  *DockerTarget `json:"docker,omitempty"`
}

// Asset describes a downloadable release archive.
type Asset struct {
	Name   string `json:"name"`
	SHA256 string `json:"sha256"`
	Size   int64  `json:"size"`
	// URL is the resolved download URL; never read from or written to the
	// manifest JSON (computed from url_base + name when needed).
	URL string `json:"-"`
}

// DockerTarget carries the image coordinates for a release target.
type DockerTarget struct {
	ServerImage string `json:"server_image"`
	ClientImage string `json:"client_image"`
	Tag         string `json:"tag"`
}

// ParseManifest decodes and validates the manifest envelope. Schema 1 may carry
// the dedicated server_version / client_version fields (preferred when present)
// with `version` as the legacy fallback; schema 2 requires both dedicated
// fields. The result always carries both versions.
func ParseManifest(data []byte) (*Manifest, error) {
	var m Manifest
	if err := json.Unmarshal(data, &m); err != nil {
		return nil, fmt.Errorf("decode manifest: %w", err)
	}
	switch m.Schema {
	case 1:
		version := strings.TrimSpace(m.Version)
		server := strings.TrimSpace(m.ServerVersion)
		client := strings.TrimSpace(m.ClientVersion)
		if server == "" {
			server = version
		}
		if client == "" {
			client = version
		}
		if server == "" {
			return nil, fmt.Errorf("manifest version is empty")
		}
		m.ServerVersion, m.ClientVersion = server, client
	case 2:
		m.ServerVersion = strings.TrimSpace(m.ServerVersion)
		m.ClientVersion = strings.TrimSpace(m.ClientVersion)
		if m.ServerVersion == "" {
			return nil, fmt.Errorf("manifest server_version is empty")
		}
		if m.ClientVersion == "" {
			return nil, fmt.Errorf("manifest client_version is empty")
		}
	default:
		return nil, fmt.Errorf("unsupported manifest schema %d", m.Schema)
	}
	if strings.TrimSpace(m.URLBase) == "" {
		return nil, fmt.Errorf("manifest url_base is empty")
	}
	if len(m.Targets) == 0 {
		return nil, fmt.Errorf("manifest has no targets")
	}
	return &m, nil
}

// CurrentTargetID returns the manifest target id for the running platform
// (e.g. linux-x86_64).
func CurrentTargetID() string {
	return targetIDFor(runtime.GOOS, runtime.GOARCH)
}

func targetIDFor(goos, goarch string) string {
	arch := goarch
	switch goarch {
	case "amd64":
		arch = "x86_64"
	case "arm64":
		arch = "aarch64"
	case "386":
		arch = "i686"
	}
	return goos + "-" + arch
}

// FindTarget returns the target whose id matches id.
func FindTarget(m *Manifest, id string) (*Target, bool) {
	if m == nil {
		return nil, false
	}
	for i := range m.Targets {
		if m.Targets[i].ID == id {
			return &m.Targets[i], true
		}
	}
	return nil, false
}

// FindAsset returns the named asset ("client"|"server"|"pierced") of target.
func FindAsset(target *Target, kind string) (*Asset, bool) {
	if target == nil {
		return nil, false
	}
	var asset *Asset
	switch kind {
	case "client":
		asset = target.Client
	case "server":
		asset = target.Server
	case "pierced":
		asset = target.Pierced
	default:
		return nil, false
	}
	if asset == nil || strings.TrimSpace(asset.Name) == "" {
		return nil, false
	}
	return asset, true
}

// CompareVersions compares two release versions (leading "v" optional).
// It returns -1 if a < b, 0 if equal, 1 if a > b.
func CompareVersions(a, b string) int {
	na, pa, oka := parseVersion(a)
	nb, pb, okb := parseVersion(b)
	if !oka || !okb {
		return strings.Compare(strings.TrimSpace(a), strings.TrimSpace(b))
	}
	maxLen := len(na)
	if len(nb) > maxLen {
		maxLen = len(nb)
	}
	for i := 0; i < maxLen; i++ {
		x, y := 0, 0
		if i < len(na) {
			x = na[i]
		}
		if i < len(nb) {
			y = nb[i]
		}
		if x < y {
			return -1
		}
		if x > y {
			return 1
		}
	}
	switch {
	case pa == "" && pb != "":
		return 1
	case pa != "" && pb == "":
		return -1
	case pa < pb:
		return -1
	case pa > pb:
		return 1
	default:
		return 0
	}
}

func parseVersion(s string) ([]int, string, bool) {
	s = strings.TrimSpace(s)
	s = strings.TrimPrefix(strings.TrimPrefix(s, "v"), "V")
	if i := strings.IndexByte(s, '+'); i >= 0 {
		s = s[:i]
	}
	pre := ""
	if i := strings.IndexByte(s, '-'); i >= 0 {
		pre = s[i+1:]
		s = s[:i]
	}
	if s == "" {
		return nil, pre, false
	}
	parts := strings.Split(s, ".")
	nums := make([]int, 0, len(parts))
	for _, p := range parts {
		if p == "" {
			return nil, pre, false
		}
		n, err := strconv.Atoi(p)
		if err != nil || n < 0 {
			return nil, pre, false
		}
		nums = append(nums, n)
	}
	return nums, pre, true
}
