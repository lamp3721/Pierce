// Package pkgarchive reads the update packages uploaded from the console:
// it locates and parses the in-package manifest.json, validates the package
// kind/target/version/files, and normalises zip/tar/tar.gz into a .tar.gz that
// the existing updater can install.
package pkgarchive

import (
	"encoding/json"
	"fmt"
	"regexp"
	"strconv"
	"strings"
)

// Package kinds accepted by the update flow.
const (
	KindServer = "server"
	KindClient = "client"
)

// Manifest is the in-package manifest.json (the packaging contract).
type Manifest struct {
	Package string   `json:"package"`
	Kind    string   `json:"kind"`
	Version string   `json:"version"`
	Target  string   `json:"target"`
	Files   []string `json:"files"`
}

// Error is an upload-facing validation error: Code is one of bad_package,
// wrong_package_kind, wrong_target or version_not_newer.
type Error struct {
	Code    string
	Message string
}

func (e *Error) Error() string { return e.Message }

func badf(format string, args ...any) *Error {
	return &Error{Code: "bad_package", Message: fmt.Sprintf(format, args...)}
}

var targetRE = regexp.MustCompile(`^(?:linux|darwin|windows|freebsd)-(?:x86_64|aarch64|i686|armv7)$`)
var versionRE = regexp.MustCompile(`^v\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$`)

// ValidTarget reports whether id is a release manifest target id
// (e.g. linux-x86_64).
func ValidTarget(id string) bool { return targetRE.MatchString(strings.TrimSpace(id)) }

// ValidVersion reports whether v is a valid release version (vX.Y.Z, with an
// optional pre-release/build suffix).
func ValidVersion(v string) bool { return versionRE.MatchString(strings.TrimSpace(v)) }

// requiredFiles lists the mandatory binaries per package kind.
func requiredFiles(kind string) []string {
	switch kind {
	case KindServer:
		return []string{"pierce-server", "pierced"}
	case KindClient:
		return []string{"pierce-client"}
	default:
		return nil
	}
}

// VerifyKind is the install-side guard: it only checks that the in-package
// manifest names the expected kind, so a client package can never be installed
// as a server (or vice versa). Required-file checks belong to the upload flow.
func (p *Package) VerifyKind(kind string) error {
	if p == nil {
		return badf("package is empty")
	}
	if strings.TrimSpace(p.Manifest.Kind) != kind {
		return wrongKind(p.Manifest.Kind, kind)
	}
	return nil
}

// Validate performs the upload checks in contract order: kind, target, version,
// then the mandatory files. localTarget is the server's own target id and
// currentVersion is the running server/client version.
func (p *Package) Validate(kind, localTarget, currentVersion string) error {
	if p == nil {
		return badf("package is empty")
	}
	m := p.Manifest
	if strings.TrimSpace(m.Kind) != kind {
		return wrongKind(m.Kind, kind)
	}
	target := strings.TrimSpace(m.Target)
	if !ValidTarget(target) {
		return &Error{
			Code:    "wrong_target",
			Message: fmt.Sprintf("package target %q is not a valid target id (want e.g. linux-x86_64)", target),
		}
	}
	if strings.TrimSpace(localTarget) != target {
		if kind == KindClient {
			return &Error{
				Code: "wrong_target",
				Message: fmt.Sprintf("client package target %q does not match this server target %q "+
					"(multi-target client packages are not supported yet)", target, localTarget),
			}
		}
		return &Error{
			Code:    "wrong_target",
			Message: fmt.Sprintf("package target %q does not match this server target %q", target, localTarget),
		}
	}
	version := strings.TrimSpace(m.Version)
	if !ValidVersion(version) {
		return badf("invalid package version %q (want vX.Y.Z)", m.Version)
	}
	if kind == KindClient {
		// Client packages may be equal to the current client version: pushing
		// the same version to older clients (reinstall / roll forward) is the
		// main use case. Only an older package is rejected.
		if CompareVersions(version, currentVersion) < 0 {
			return &Error{
				Code: "version_not_newer",
				Message: fmt.Sprintf(
					"package version %s is older than the current client version %s; upload a newer package",
					version, currentVersion),
			}
		}
	} else if CompareVersions(version, currentVersion) <= 0 {
		// Server packages must be strictly newer than the running server.
		return &Error{
			Code: "version_not_newer",
			Message: fmt.Sprintf(
				"package version %s is not newer than the current server version %s",
				version, currentVersion),
		}
	}
	return p.verifyFiles(kind)
}

func (p *Package) verifyFiles(kind string) error {
	listed := make(map[string]bool, len(p.Manifest.Files))
	for _, f := range p.Manifest.Files {
		listed[strings.TrimSpace(f)] = true
	}
	for _, req := range requiredFiles(kind) {
		if !p.HasBase(req) {
			return badf("package is missing required file %s", req)
		}
		if !listed[req] {
			return badf("manifest files is missing required file %s", req)
		}
	}
	return nil
}

func wrongKind(got, want string) *Error {
	got = strings.TrimSpace(got)
	if got == "" {
		got = "unknown"
	}
	switch want {
	case KindServer:
		return &Error{
			Code:    "wrong_package_kind",
			Message: fmt.Sprintf("this is a %s package; a %s package cannot update the server", got, got),
		}
	case KindClient:
		return &Error{
			Code:    "wrong_package_kind",
			Message: fmt.Sprintf("this is a %s package; a %s package cannot update a client", got, got),
		}
	default:
		return &Error{
			Code:    "wrong_package_kind",
			Message: fmt.Sprintf("package kind %q does not match %q", got, want),
		}
	}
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

// MarshalManifest renders a manifest for package builders (release workflow
// tests and fixtures).
func MarshalManifest(m Manifest) ([]byte, error) {
	return json.Marshal(m)
}
