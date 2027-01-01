package updater

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"time"
)

// ErrUpdateDisabled is returned by ClientAsset when no update source is
// configured (no local update_dir and an empty update_url).
var ErrUpdateDisabled = errors.New("auto-update is disabled (update_url is empty)")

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
		return local.version, local.target, local.asset, lerr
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
		return "", nil, nil, fmt.Errorf("target %q not found in manifest %s", u.opts.TargetID, manifest.Version)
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
	return manifest.Version, t, &out, nil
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
	secs := int(u.opts.Timeout / time.Second)
	if secs <= 0 {
		return 300
	}
	return secs
}
