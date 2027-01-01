package updater

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"time"
)

// ErrUpdateDisabled is returned by ClientAsset when update_url is empty.
var ErrUpdateDisabled = errors.New("auto-update is disabled (update_url is empty)")

// ClientAsset fetches the release manifest and resolves the client package
// (manifest.targets[].client) for this platform. It reuses the same manifest
// fetch and parsing as the server self-update path but never touches the
// server binary, status or check loop.
func (u *Updater) ClientAsset(ctx context.Context) (version string, target *Target, asset *Asset, err error) {
	if strings.TrimSpace(u.opts.URL) == "" {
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
