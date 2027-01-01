package updater

import (
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"os"
	"path"
	"path/filepath"
	"sort"
	"strings"
	"sync"
)

// Local package names: pierce-client-<version>-<target>.tar.gz.
const (
	localClientPrefix = "pierce-client-"
	localServerPrefix = "pierce-server-"
	localSuffix       = ".tar.gz"
)

// localTriples maps a Rust target triple to the manifest target id used by the
// release workflow, so both `pierce-client-v2.2.1-x86_64-unknown-linux-gnu.tar.gz`
// and `pierce-client-v2.2.1-linux-x86_64.tar.gz` are recognised.
var localTriples = map[string]string{
	"x86_64-unknown-linux-gnu":      "linux-x86_64",
	"aarch64-unknown-linux-gnu":     "linux-aarch64",
	"i686-unknown-linux-gnu":        "linux-i686",
	"armv7-unknown-linux-gnueabihf": "linux-armv7",
	"x86_64-unknown-linux-musl":     "linux-x86_64",
	"aarch64-unknown-linux-musl":    "linux-aarch64",
	"x86_64-apple-darwin":           "darwin-x86_64",
	"aarch64-apple-darwin":          "darwin-aarch64",
	"x86_64-pc-windows-msvc":        "windows-x86_64",
	"aarch64-pc-windows-msvc":       "windows-aarch64",
}

// LocalAsset is one archive found in update_dir, with its digest cached by
// (name, size, mtime) so repeated manifest requests do not re-hash the file.
type LocalAsset struct {
	Name     string
	Path     string
	SHA256   string
	Size     int64
	Version  string
	TargetID string
}

// LocalIndex is the result of scanning update_dir.
type LocalIndex struct {
	// byTarget maps target id -> the newest archive of each kind. Only the
	// newest version per kind per target is kept, which is what a manifest
	// advertises.
	byTarget map[string]*localTarget
	// version is the highest version found across all kinds and targets.
	version string
	// serverVersion / clientVersion are the highest versions found per kind;
	// the two are independent (a release tag may ship an unchanged client).
	serverVersion string
	clientVersion string
}

type localTarget struct {
	server *LocalAsset
	client *LocalAsset
}

// dirHashCache caches digests per absolute path. Keyed by name+size+mtime so a
// replaced archive is re-hashed automatically.
type dirHashCache struct {
	mu   sync.Mutex
	seen map[string]hashEntry
}

type hashEntry struct {
	size  int64
	mtime int64
	sum   string
}

var hashCache = &dirHashCache{seen: make(map[string]hashEntry)}

// digest returns the sha256 of p, reusing a cached value when the file has not
// changed since the last scan.
func (c *dirHashCache) digest(p string, fi os.FileInfo) (string, error) {
	key := p
	c.mu.Lock()
	prev, ok := c.seen[key]
	c.mu.Unlock()
	if ok && prev.size == fi.Size() && prev.mtime == fi.ModTime().UnixNano() {
		return prev.sum, nil
	}
	f, err := os.Open(p)
	if err != nil {
		return "", err
	}
	defer f.Close()
	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return "", err
	}
	sum := hex.EncodeToString(h.Sum(nil))
	c.mu.Lock()
	c.seen[key] = hashEntry{size: fi.Size(), mtime: fi.ModTime().UnixNano(), sum: sum}
	c.mu.Unlock()
	return sum, nil
}

// Empty reports whether the index found no usable packages.
func (i *LocalIndex) Empty() bool {
	return i == nil || i.byTarget == nil || len(i.byTarget) == 0
}

// Version returns the highest version advertised by the index, across both
// kinds and all targets.
func (i *LocalIndex) Version() string {
	if i == nil {
		return ""
	}
	return i.version
}

// ServerVersion returns the highest pierce-server package version in the index
// (empty when no server archive was found).
func (i *LocalIndex) ServerVersion() string {
	if i == nil {
		return ""
	}
	return i.serverVersion
}

// ClientVersion returns the highest pierce-client package version in the index
// (empty when no client archive was found).
func (i *LocalIndex) ClientVersion() string {
	if i == nil {
		return ""
	}
	return i.clientVersion
}

// Client returns the client archive for targetID, if present.
func (i *LocalIndex) Client(targetID string) (*LocalAsset, bool) {
	if i == nil {
		return nil, false
	}
	t, ok := i.byTarget[targetID]
	if !ok || t.client == nil {
		return nil, false
	}
	return t.client, true
}

// Server returns the server archive for targetID, if present.
func (i *LocalIndex) Server(targetID string) (*LocalAsset, bool) {
	if i == nil {
		return nil, false
	}
	t, ok := i.byTarget[targetID]
	if !ok || t.server == nil {
		return nil, false
	}
	return t.server, true
}

// TargetIDs returns the sorted target ids present in the index.
func (i *LocalIndex) TargetIDs() []string {
	if i == nil {
		return nil
	}
	out := make([]string, 0, len(i.byTarget))
	for id := range i.byTarget {
		out = append(out, id)
	}
	sort.Strings(out)
	return out
}

// ScanLocal indexes the release archives inside dir. A missing directory is not
// an error: it simply yields an empty index (nothing self-hosted yet).
func ScanLocal(dir string) (*LocalIndex, error) {
	idx := &LocalIndex{byTarget: make(map[string]*localTarget)}
	dir = strings.TrimSpace(dir)
	if dir == "" {
		return idx, nil
	}
	entries, err := os.ReadDir(dir)
	if err != nil {
		if os.IsNotExist(err) {
			return idx, nil
		}
		return idx, fmt.Errorf("scan update_dir %s: %w", dir, err)
	}
	for _, e := range entries {
		if e.IsDir() {
			continue
		}
		name := e.Name()
		kind := ""
		switch {
		case strings.HasPrefix(name, localClientPrefix) && strings.HasSuffix(name, localSuffix):
			kind = "client"
		case strings.HasPrefix(name, localServerPrefix) && strings.HasSuffix(name, localSuffix):
			kind = "server"
		default:
			continue
		}
		version, targetID, ok := parseLocalName(name)
		if !ok {
			continue
		}
		full := filepath.Join(dir, name)
		fi, err := e.Info()
		if err != nil {
			continue
		}
		sum, err := hashCache.digest(full, fi)
		if err != nil {
			continue
		}
		asset := &LocalAsset{
			Name:     name,
			Path:     full,
			SHA256:   sum,
			Size:     fi.Size(),
			Version:  version,
			TargetID: targetID,
		}
		t, ok := idx.byTarget[targetID]
		if !ok {
			t = &localTarget{}
			idx.byTarget[targetID] = t
		}
		// Only the newest version per kind is advertised: server and client
		// versions move independently, so they must not evict each other.
		slot := &t.client
		if kind == "server" {
			slot = &t.server
		}
		if *slot != nil && CompareVersions(version, (*slot).Version) <= 0 {
			continue
		}
		*slot = asset
		if kind == "server" {
			if idx.serverVersion == "" || CompareVersions(version, idx.serverVersion) > 0 {
				idx.serverVersion = version
			}
		} else if idx.clientVersion == "" || CompareVersions(version, idx.clientVersion) > 0 {
			idx.clientVersion = version
		}
		if idx.version == "" || CompareVersions(version, idx.version) > 0 {
			idx.version = version
		}
	}
	return idx, nil
}

// parseLocalName splits pierce-<kind>-<version>-<target>.tar.gz.
//
// Pre-release versions contain '-', so every split point is tried and the first
// one whose left side looks like a version and whose right side maps to a known
// target wins.
func parseLocalName(name string) (version, targetID string, ok bool) {
	body := strings.TrimSuffix(name, localSuffix)
	switch {
	case strings.HasPrefix(body, localClientPrefix):
		body = strings.TrimPrefix(body, localClientPrefix)
	case strings.HasPrefix(body, localServerPrefix):
		body = strings.TrimPrefix(body, localServerPrefix)
	default:
		return "", "", false
	}
	for i := 0; i < len(body); i++ {
		if body[i] != '-' {
			continue
		}
		left, right := body[:i], body[i+1:]
		if !looksLikeVersion(left) {
			continue
		}
		id, ok := targetIDFromSuffix(right)
		if !ok {
			continue
		}
		return left, id, true
	}
	return "", "", false
}

func looksLikeVersion(s string) bool {
	s = strings.TrimPrefix(strings.TrimPrefix(s, "v"), "V")
	if s == "" || s[0] < '0' || s[0] > '9' {
		return false
	}
	for i := 0; i < len(s); i++ {
		c := s[i]
		switch {
		case c >= '0' && c <= '9', c == '.':
		case c == '-' || c == '+':
			// Pre-release / build metadata tail: anything printable goes.
			return true
		default:
			return false
		}
	}
	return true
}

func targetIDFromSuffix(suffix string) (string, bool) {
	if id, ok := localTriples[suffix]; ok {
		return id, true
	}
	if strings.Contains(suffix, "-") {
		parts := strings.SplitN(suffix, "-", 2)
		switch parts[0] {
		case "linux", "darwin", "windows", "freebsd":
			switch parts[1] {
			case "x86_64", "aarch64", "i686", "armv7":
				return suffix, true
			}
		}
	}
	return "", false
}

// Manifest builds the contract §7.1 manifest from the local archives. baseURL is
// the public root pierced is reachable at; downloads resolve to
// <baseURL>/update/<name>. The two advertised versions are the highest local
// server / client package versions, so a release that leaves the client
// untouched keeps its previous client_version. The envelope stays schema 2:
// emitting schema 1 would let a pre-dual-version binary install only
// pierce-server and leave it with a mismatched control plane, which is worse
// than a clear "unsupported schema" error.
func (i *LocalIndex) Manifest(baseURL string) *Manifest {
	m := &Manifest{
		Schema:        2,
		ServerVersion: i.ServerVersion(),
		ClientVersion: i.ClientVersion(),
		URLBase:       joinUpdateBase(baseURL),
		Targets:       make([]Target, 0, 4),
		Notes:         "self-hosted release (update_dir)",
	}
	for _, id := range i.TargetIDs() {
		t := i.byTarget[id]
		entry := Target{ID: id}
		if t.server != nil {
			entry.Server = &Asset{Name: t.server.Name, SHA256: t.server.SHA256, Size: t.server.Size}
		}
		if t.client != nil {
			entry.Client = &Asset{Name: t.client.Name, SHA256: t.client.SHA256, Size: t.client.Size}
		}
		if entry.Server == nil && entry.Client == nil {
			continue
		}
		m.Targets = append(m.Targets, entry)
	}
	return m
}

// joinUpdateBase renders the manifest url_base: <base>/update.
func joinUpdateBase(base string) string {
	base = strings.TrimRight(strings.TrimSpace(base), "/")
	if base == "" {
		return "/update"
	}
	return base + "/update"
}

// LocalClientAsset resolves the client archive for targetID and returns the
// contract-shaped version/target/asset with a download URL under baseURL.
func (i *LocalIndex) LocalClientAsset(targetID, baseURL string) (string, *Target, *Asset, bool) {
	a, ok := i.Client(targetID)
	if !ok {
		return "", nil, nil, false
	}
	base := joinUpdateBase(baseURL)
	asset := &Asset{
		Name:   a.Name,
		SHA256: a.SHA256,
		Size:   a.Size,
		URL:    base + "/" + path.Base(a.Name),
	}
	t := &Target{ID: a.TargetID}
	if srv, ok := i.Server(a.TargetID); ok {
		t.Server = &Asset{Name: srv.Name, SHA256: srv.SHA256, Size: srv.Size}
	}
	t.Client = asset
	return a.Version, t, asset, true
}
