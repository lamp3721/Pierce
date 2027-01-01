package updater

import (
	"archive/tar"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"crypto/tls"
	"encoding/hex"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"path"
	"path/filepath"
	"strings"
)

const (
	maxManifestBytes = int64(4 << 20)
	maxDownloadBytes = int64(1 << 30)
)

func newHTTPClient(insecure bool) *http.Client {
	tr := &http.Transport{Proxy: http.ProxyFromEnvironment}
	if insecure {
		// Explicit opt-in via update_check_insecure for self-signed test hosts.
		tr.TLSClientConfig = &tls.Config{InsecureSkipVerify: true} //nolint:gosec
	}
	return &http.Client{Transport: tr}
}

func (u *Updater) fetchManifest(ctx context.Context) (*Manifest, error) {
	reqCtx, cancel := context.WithTimeout(ctx, u.opts.Timeout)
	defer cancel()
	req, err := http.NewRequestWithContext(reqCtx, http.MethodGet, u.ManifestURL(), nil)
	if err != nil {
		return nil, fmt.Errorf("build manifest request: %w", err)
	}
	resp, err := u.client.Do(req)
	if err != nil {
		return nil, fmt.Errorf("fetch manifest: %w", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return nil, fmt.Errorf("fetch manifest: HTTP %s", resp.Status)
	}
	body, err := io.ReadAll(io.LimitReader(resp.Body, maxManifestBytes+1))
	if err != nil {
		return nil, fmt.Errorf("read manifest: %w", err)
	}
	if int64(len(body)) > maxManifestBytes {
		return nil, fmt.Errorf("manifest too large (>%d bytes)", maxManifestBytes)
	}
	return ParseManifest(body)
}

func assetDownloadURL(manifest *Manifest, asset *Asset) (string, error) {
	if asset == nil || strings.TrimSpace(asset.Name) == "" {
		return "", fmt.Errorf("manifest asset name is empty")
	}
	if path.Base(asset.Name) != asset.Name || strings.Contains(asset.Name, "..") {
		return "", fmt.Errorf("invalid asset name %q", asset.Name)
	}
	base := strings.TrimRight(strings.TrimSpace(manifest.URLBase), "/")
	if base == "" {
		return "", fmt.Errorf("manifest url_base is empty")
	}
	return base + "/" + url.PathEscape(asset.Name), nil
}

func (u *Updater) downloadAsset(ctx context.Context, manifest *Manifest, asset *Asset, dest string) error {
	downloadURL, err := assetDownloadURL(manifest, asset)
	if err != nil {
		return err
	}
	reqCtx, cancel := context.WithTimeout(ctx, u.opts.Timeout)
	defer cancel()
	req, err := http.NewRequestWithContext(reqCtx, http.MethodGet, downloadURL, nil)
	if err != nil {
		return fmt.Errorf("build download request: %w", err)
	}
	resp, err := u.client.Do(req)
	if err != nil {
		return fmt.Errorf("download %s: %w", asset.Name, err)
	}
	defer resp.Body.Close()
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return fmt.Errorf("download %s: HTTP %s", asset.Name, resp.Status)
	}

	f, err := os.OpenFile(dest, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0o600)
	if err != nil {
		return fmt.Errorf("create download file: %w", err)
	}
	ok := false
	defer func() {
		_ = f.Close()
		if !ok {
			_ = os.Remove(dest)
		}
	}()

	h := sha256.New()
	n, err := io.Copy(io.MultiWriter(f, h), io.LimitReader(resp.Body, maxDownloadBytes+1))
	if err != nil {
		return fmt.Errorf("download %s: %w", asset.Name, err)
	}
	if n > maxDownloadBytes {
		return fmt.Errorf("download %s: archive too large", asset.Name)
	}
	if err := f.Sync(); err != nil {
		return fmt.Errorf("sync download: %w", err)
	}
	if err := f.Close(); err != nil {
		return fmt.Errorf("close download: %w", err)
	}
	if asset.Size > 0 && n != asset.Size {
		return fmt.Errorf("size mismatch for %s: got %d want %d", asset.Name, n, asset.Size)
	}
	got := hex.EncodeToString(h.Sum(nil))
	want := strings.ToLower(strings.TrimSpace(asset.SHA256))
	if want == "" || got != want {
		return fmt.Errorf("sha256 mismatch for %s: got %s want %s", asset.Name, got, want)
	}
	ok = true
	return nil
}

func extractServerBinary(pkgPath, destDir string) (string, error) {
	f, err := os.Open(pkgPath)
	if err != nil {
		return "", fmt.Errorf("open archive: %w", err)
	}
	defer f.Close()
	gz, err := gzip.NewReader(f)
	if err != nil {
		return "", fmt.Errorf("open gzip archive: %w", err)
	}
	defer gz.Close()
	tr := tar.NewReader(gz)
	outPath := filepath.Join(destDir, "pierce-server")
	for {
		hdr, err := tr.Next()
		if err == io.EOF {
			break
		}
		if err != nil {
			return "", fmt.Errorf("read tar archive: %w", err)
		}
		if hdr.Typeflag != tar.TypeReg && hdr.Typeflag != tar.TypeRegA {
			continue
		}
		if path.Base(strings.TrimSuffix(hdr.Name, "/")) != "pierce-server" {
			continue
		}
		mode := os.FileMode(0o755)
		if fi := hdr.FileInfo(); fi != nil && fi.Mode().Perm() != 0 {
			mode = fi.Mode().Perm() | 0o111
		}
		out, err := os.OpenFile(outPath, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, mode)
		if err != nil {
			return "", fmt.Errorf("create extracted binary: %w", err)
		}
		_, copyErr := io.Copy(out, tr)
		chmodErr := out.Chmod(mode)
		syncErr := out.Sync()
		closeErr := out.Close()
		if copyErr != nil {
			_ = os.Remove(outPath)
			return "", fmt.Errorf("extract pierce-server: %w", copyErr)
		}
		if chmodErr != nil {
			_ = os.Remove(outPath)
			return "", fmt.Errorf("chmod extracted binary: %w", chmodErr)
		}
		if syncErr != nil {
			_ = os.Remove(outPath)
			return "", fmt.Errorf("sync extracted binary: %w", syncErr)
		}
		if closeErr != nil {
			_ = os.Remove(outPath)
			return "", fmt.Errorf("close extracted binary: %w", closeErr)
		}
		return outPath, nil
	}
	return "", fmt.Errorf("archive does not contain pierce-server")
}

// installNewBinary atomically replaces binPath with newBinPath, keeping the
// previous binary at binPath+".bak" (and rotating older backups). The returned
// backupPath can be used to roll back if the new binary fails health checks.
func installNewBinary(newBinPath, binPath string, keepBackups int) (string, error) {
	binDir := filepath.Dir(binPath)
	if err := os.MkdirAll(binDir, 0o755); err != nil {
		return "", fmt.Errorf("create binary dir: %w", err)
	}
	tmp, err := os.CreateTemp(binDir, ".pierce-server-new-*")
	if err != nil {
		return "", fmt.Errorf("create temp binary: %w", err)
	}
	tmpPath := tmp.Name()
	cleanupTmp := true
	defer func() {
		if cleanupTmp {
			_ = os.Remove(tmpPath)
		}
	}()

	src, err := os.Open(newBinPath)
	if err != nil {
		_ = tmp.Close()
		return "", fmt.Errorf("open new binary: %w", err)
	}
	_, copyErr := io.Copy(tmp, src)
	_ = src.Close()
	if copyErr != nil {
		_ = tmp.Close()
		return "", fmt.Errorf("write temp binary: %w", copyErr)
	}
	mode := os.FileMode(0o755)
	if fi, err := os.Stat(newBinPath); err == nil && fi.Mode().Perm() != 0 {
		mode = fi.Mode().Perm() | 0o111
	}
	if err := tmp.Chmod(mode); err != nil {
		_ = tmp.Close()
		return "", fmt.Errorf("chmod temp binary: %w", err)
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		return "", fmt.Errorf("sync temp binary: %w", err)
	}
	if err := tmp.Close(); err != nil {
		return "", fmt.Errorf("close temp binary: %w", err)
	}

	backupPath := binPath + ".bak"
	if err := rotateBackups(backupPath, keepBackups); err != nil {
		return "", err
	}
	if err := os.Rename(binPath, backupPath); err != nil {
		return "", fmt.Errorf("backup current binary: %w", err)
	}
	if err := os.Rename(tmpPath, binPath); err != nil {
		_ = os.Rename(backupPath, binPath)
		return "", fmt.Errorf("install new binary: %w", err)
	}
	cleanupTmp = false
	_ = syncDir(binDir)
	return backupPath, nil
}

func restoreBackup(binPath, backupPath string) error {
	backup, err := os.Open(backupPath)
	if err != nil {
		return fmt.Errorf("open backup: %w", err)
	}
	defer backup.Close()
	binDir := filepath.Dir(binPath)
	tmp, err := os.CreateTemp(binDir, ".pierce-rollback-*")
	if err != nil {
		return fmt.Errorf("create rollback temp: %w", err)
	}
	tmpPath := tmp.Name()
	cleanup := true
	defer func() {
		if cleanup {
			_ = os.Remove(tmpPath)
		}
	}()
	if _, err := io.Copy(tmp, backup); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("copy backup: %w", err)
	}
	mode := os.FileMode(0o755)
	if fi, err := backup.Stat(); err == nil && fi.Mode().Perm() != 0 {
		mode = fi.Mode().Perm() | 0o111
	}
	if err := tmp.Chmod(mode); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("chmod rollback temp: %w", err)
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("sync rollback temp: %w", err)
	}
	if err := tmp.Close(); err != nil {
		return fmt.Errorf("close rollback temp: %w", err)
	}
	if err := os.Rename(tmpPath, binPath); err != nil {
		return fmt.Errorf("restore backup: %w", err)
	}
	cleanup = false
	_ = syncDir(binDir)
	return nil
}

func rotateBackups(backupPath string, keep int) error {
	if keep <= 1 {
		for i := 0; i <= 64; i++ {
			p := backupPath
			if i > 0 {
				p = fmt.Sprintf("%s.%d", backupPath, i)
			}
			_ = os.Remove(p)
		}
		return nil
	}
	// Retain .bak plus .bak.1 ... .bak.(keep-1) after this update.
	for i := keep - 1; i <= 64; i++ {
		_ = os.Remove(fmt.Sprintf("%s.%d", backupPath, i))
	}
	for i := keep - 2; i >= 1; i-- {
		oldPath := fmt.Sprintf("%s.%d", backupPath, i)
		newPath := fmt.Sprintf("%s.%d", backupPath, i+1)
		if _, err := os.Stat(oldPath); err == nil {
			if err := os.Rename(oldPath, newPath); err != nil {
				return fmt.Errorf("rotate backup %s: %w", oldPath, err)
			}
		}
	}
	if _, err := os.Stat(backupPath); err == nil {
		if err := os.Rename(backupPath, backupPath+".1"); err != nil {
			return fmt.Errorf("rotate backup .bak: %w", err)
		}
	}
	return nil
}

func pruneBackups(backupPath string, keep int) {
	if keep <= 0 {
		_ = os.Remove(backupPath)
		for i := 1; i <= 64; i++ {
			_ = os.Remove(fmt.Sprintf("%s.%d", backupPath, i))
		}
		return
	}
	if keep == 1 {
		for i := 1; i <= 64; i++ {
			_ = os.Remove(fmt.Sprintf("%s.%d", backupPath, i))
		}
		return
	}
	for i := keep; i <= 64; i++ {
		_ = os.Remove(fmt.Sprintf("%s.%d", backupPath, i))
	}
}

func syncDir(dir string) error {
	d, err := os.Open(dir)
	if err != nil {
		return err
	}
	defer d.Close()
	return d.Sync()
}
