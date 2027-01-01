package updater

import (
	"context"
	"errors"
	"fmt"
	"net"
	"net/url"
	"strings"
	"time"
)

// ErrUpdateDisabled is returned by ClientAsset when no update source is
// configured (no local update_dir and an empty update_url).
var ErrUpdateDisabled = errors.New("auto-update is disabled (update_url is empty)")

// ErrUpdateBaseUnreachable is returned when a self-hosted download base URL
// points at a loopback/unspecified host that clients on other machines can
// never reach (e.g. derived from a console opened at http://127.0.0.1:8080).
var ErrUpdateBaseUnreachable = errors.New("update base URL is not reachable by clients")

// UnreachableUpdateBaseError carries the offending host so the message can be
// actionable. errors.Is(err, ErrUpdateBaseUnreachable) is true.
type UnreachableUpdateBaseError struct {
	Host string
}

func (e *UnreachableUpdateBaseError) Error() string {
	return fmt.Sprintf("更新下载地址是 %s，客户端无法访问。请在控制台设置 update_base_url 为客户端可达的地址（如 http://<公网IP或域名>:8080），并确认该端口对客户端放行", e.Host)
}

func (e *UnreachableUpdateBaseError) Is(target error) bool {
	return target == ErrUpdateBaseUnreachable
}

// CheckUpdateBaseReachable rejects a base URL whose host is loopback or
// unspecified (127.0.0.0/8, ::1, localhost, 0.0.0.0, ::): clients running on
// another machine can never download from it. An empty base is accepted; it is
// only meaningful for the manifest-URL fallback, which never uses it.
func CheckUpdateBaseReachable(baseURL string) error {
	baseURL = strings.TrimSpace(baseURL)
	if baseURL == "" {
		return nil
	}
	u, err := url.Parse(baseURL)
	if err != nil {
		return &UnreachableUpdateBaseError{Host: baseURL}
	}
	host := u.Hostname()
	if host == "" || isUnreachableHost(host) {
		if host == "" {
			host = baseURL
		}
		return &UnreachableUpdateBaseError{Host: host}
	}
	return nil
}

func isUnreachableHost(host string) bool {
	h := strings.ToLower(strings.TrimSuffix(strings.TrimSpace(host), "."))
	if h == "localhost" || strings.HasSuffix(h, ".localhost") {
		return true
	}
	if ip := net.ParseIP(h); ip != nil {
		return ip.IsLoopback() || ip.IsUnspecified()
	}
	return false
}

// ClientAsset resolves the client package for this platform.
//
// Self-hosted packages win: when update_dir contains
// pierce-client-<version>-<target>.tar.gz for the configured target, that
// archive is used (digest and size are computed locally) and no manifest is
// fetched. Otherwise it falls back to the release manifest at update_url, so
// the existing GitHub flow keeps working unchanged.
//
// baseURL is the public root pierced is reachable at (update_base_url, or
// derived from the request Host); it builds the download URL for self-hosted
// packages. It is the only source of that value.
func (u *Updater) ClientAsset(ctx context.Context, baseURL string) (version string, target *Target, asset *Asset, err error) {
	if local, ok, lerr := u.localClientAsset(baseURL); ok || lerr != nil {
		if lerr != nil {
			return "", nil, nil, lerr
		}
		// Self-hosted packages are downloaded from baseURL, so a loopback base
		// (e.g. derived from a console opened at 127.0.0.1) is a guaranteed
		// failure on the client: reject it with an actionable hint. The manifest
		// fallback below never uses baseURL and is deliberately not blocked.
		if err := CheckUpdateBaseReachable(baseURL); err != nil {
			return "", nil, nil, err
		}
		return local.version, local.target, local.asset, nil
	}
	if u.ManifestURL() == "" {
		return "", nil, nil, ErrUpdateDisabled
	}
	manifest, err := u.fetchManifest(ctx)
	if err != nil {
		return "", nil, nil, err
	}
	t, ok := FindTarget(manifest, u.opts.TargetID)
	if !ok {
		return "", nil, nil, fmt.Errorf("target %q not found in manifest %s", u.opts.TargetID, manifest.ClientVersion)
	}
	a, ok := FindAsset(t, "client")
	if !ok {
		return "", nil, nil, fmt.Errorf("manifest target %q has no client asset", u.opts.TargetID)
	}
	if strings.TrimSpace(a.SHA256) == "" {
		return "", nil, nil, fmt.Errorf("manifest target %q client asset has no sha256", u.opts.TargetID)
	}
	out := *a
	downloadURL, err := assetDownloadURL(manifest, &out)
	if err != nil {
		return "", nil, nil, err
	}
	out.URL = downloadURL
	return manifest.ClientVersion, t, &out, nil
}

type localClientResult struct {
	version string
	target  *Target
	asset   *Asset
}

// localClientAsset reports the self-hosted client archive for this target.
// ok=false means "nothing local, use update_url"; a non-nil error is only for
// a real scan failure (a missing directory is not an error).
func (u *Updater) localClientAsset(baseURL string) (localClientResult, bool, error) {
	if u.UpdateDir() == "" {
		return localClientResult{}, false, nil
	}
	index, err := ScanLocal(u.UpdateDir())
	if err != nil {
		return localClientResult{}, false, err
	}
	if _, ok := index.Client(u.opts.TargetID); !ok {
		return localClientResult{}, false, nil
	}
	version, target, asset, ok := index.LocalClientAsset(u.opts.TargetID, baseURL)
	if !ok {
		return localClientResult{}, false, nil
	}
	return localClientResult{version: version, target: target, asset: asset}, true, nil
}

// LocalIndex scans the configured update_dir. It is used by the manifest
// endpoint and returns an empty index when self-hosting is disabled.
func (u *Updater) LocalIndex() (*LocalIndex, error) {
	if u == nil {
		return ScanLocal("")
	}
	return ScanLocal(u.UpdateDir())
}

// TargetID returns the platform target id this server resolves packages for.
func (u *Updater) TargetID() string {
	if u == nil {
		return CurrentTargetID()
	}
	return u.opts.TargetID
}

// TimeoutSec returns the configured update timeout in seconds (>=1), used as
// the client directive timeout_sec.
func (u *Updater) TimeoutSec() int {
	if u == nil {
		return 300
	}
	secs := int(u.timeoutNow() / time.Second)
	if secs <= 0 {
		return 300
	}
	return secs
}
