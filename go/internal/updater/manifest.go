package updater

import (
	"fmt"
	"runtime"
	"strconv"
	"strings"
)

// Manifest is the self-hosted release manifest generated from update_dir by
// GET /update/manifest.json. It is only served to clients/tools; the product
// never reads a manifest from a remote source.
type Manifest struct {
	Schema        int      `json:"schema"`
	ServerVersion string   `json:"server_version,omitempty"`
	ClientVersion string   `json:"client_version,omitempty"`
	PublishedAt   string   `json:"published_at"`
	MinSupported  string   `json:"min_supported"`
	Notes         string   `json:"notes"`
	URLBase       string   `json:"url_base"`
	Targets       []Target `json:"targets"`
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

var _ = fmt.Sprintf
