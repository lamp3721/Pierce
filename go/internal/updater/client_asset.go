package updater

import (
	"errors"
	"fmt"
	"net"
	"net/url"
	"strings"
)

// ErrUpdateDisabled is returned when no update_dir is configured.
var ErrUpdateDisabled = errors.New("no update packages are available in update_dir")

// ErrUpdateBaseUnreachable is returned when a self-hosted download base URL
// points at a loopback/unspecified host that clients on other machines can
// never reach.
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
// another machine can never download from it.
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

// ClientAsset resolves the client package for this platform from update_dir.
// There is no remote fallback: an uploaded local package is the only source.
func (u *Updater) ClientAsset(baseURL string) (version string, target *Target, asset *Asset, err error) {
	if u == nil || u.UpdateDir() == "" {
		return "", nil, nil, ErrUpdateDisabled
	}
	index, err := ScanLocal(u.UpdateDir())
	if err != nil {
		return "", nil, nil, err
	}
	version, target, asset, ok := index.LocalClientAsset(u.opts.TargetID, baseURL)
	if !ok {
		return "", nil, nil, fmt.Errorf("no client package for target %s in update_dir (upload one first)", u.opts.TargetID)
	}
	if err := CheckUpdateBaseReachable(baseURL); err != nil {
		return "", nil, nil, err
	}
	return version, target, asset, nil
}

// LocalIndex scans the configured update_dir.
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
