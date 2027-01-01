package updater

import (
	"archive/tar"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"crypto/tls"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"path"
	"path/filepath"
	"strconv"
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

// downloadAsset writes the release archive for asset into dest. When localDir
// is set the manifest came from update_dir, so the archive is copied straight
// off the disk and no HTTP request is performed at all. Otherwise it is
// streamed with range resume and up to downloadAttempts retries.
func (u *Updater) downloadAsset(ctx context.Context, manifest *Manifest, asset *Asset, dest, localDir string) error {
	if localDir != "" {
		return u.copyLocalAsset(localDir, asset, dest)
	}
	downloadURL, err := assetDownloadURL(manifest, asset)
	if err != nil {
		return err
	}
	var lastErr error
	for attempt := 1; attempt <= downloadAttempts; attempt++ {
		if err := ctx.Err(); err != nil {
			return err
		}
		lastErr = u.downloadAttempt(ctx, downloadURL, asset, dest)
		if lastErr == nil {
			return nil
		}
		u.log.Warn("download attempt failed", "asset", asset.Name, "attempt", attempt, "err", lastErr)
	}
	return lastErr
}

// downloadAttempt performs one streaming attempt. A file left behind by a
// previous attempt is resumed with a Range request; a server that answers 200
// (ignoring Range) is rewritten from the start. A short transfer keeps its
// partial bytes for the next attempt, a corrupt or oversized one is discarded.
func (u *Updater) downloadAttempt(ctx context.Context, downloadURL string, asset *Asset, dest string) error {
	var have int64
	if fi, err := os.Stat(dest); err == nil {
		have = fi.Size()
	}
	if asset.Size > 0 && have > asset.Size {
		_ = os.Remove(dest)
		have = 0
	}
	resume := have > 0
	if resume {
		u.log.Info("resuming download", "asset", asset.Name, "have", have, "total", asset.Size)
	}

	reqCtx, cancel := context.WithTimeout(ctx, u.opts.Timeout)
	defer cancel()
	req, err := http.NewRequestWithContext(reqCtx, http.MethodGet, downloadURL, nil)
	if err != nil {
		return fmt.Errorf("build download request: %w", err)
	}
	if resume {
		req.Header.Set("Range", fmt.Sprintf("bytes=%d-", have))
	}
	resp, err := u.client.Do(req)
	if err != nil {
		return fmt.Errorf("download %s: %w", asset.Name, err)
	}
	defer resp.Body.Close()

	switch {
	case resp.StatusCode == http.StatusPartialContent:
		if !resume {
			return fmt.Errorf("download %s: unexpected partial response", asset.Name)
		}
		// The server must continue exactly where we left off.
		if cr := resp.Header.Get("Content-Range"); cr != "" {
			if start, ok := contentRangeStart(cr); ok && start != have {
				_ = os.Remove(dest)
				return fmt.Errorf("download %s: server resumed at %d, want %d", asset.Name, start, have)
			}
		}
	case resp.StatusCode == http.StatusRequestedRangeNotSatisfiable:
		// Either the archive is already complete locally or the server refuses
		// ranges; verify first, then fall back to a full transfer.
		if resume && asset.Size > 0 && have == asset.Size {
			if err := u.verifyAsset(dest, asset); err == nil {
				return nil
			}
		}
		_ = os.Remove(dest)
		resume, have = false, 0
	case resp.StatusCode >= 200 && resp.StatusCode < 300:
		if resume {
			// The server ignored Range: rewrite the file from the start.
			_ = os.Remove(dest)
			resume, have = false, 0
		}
	default:
		return fmt.Errorf("download %s: HTTP %s", asset.Name, resp.Status)
	}

	flags := os.O_CREATE | os.O_WRONLY
	if resume {
		flags |= os.O_APPEND
	} else {
		flags |= os.O_TRUNC
	}
	f, err := os.OpenFile(dest, flags, 0o600)
	if err != nil {
		return fmt.Errorf("create download file: %w", err)
	}
	remaining := maxDownloadBytes + 1 - have
	if remaining < 1 {
		_ = f.Close()
		_ = os.Remove(dest)
		return fmt.Errorf("download %s: archive too large", asset.Name)
	}
	n, err := io.Copy(f, io.LimitReader(resp.Body, remaining))
	syncErr := f.Sync()
	closeErr := f.Close()
	if err != nil {
		// Keep the partial bytes: the next attempt resumes from them.
		return fmt.Errorf("download %s: %w", asset.Name, err)
	}
	if syncErr != nil {
		return fmt.Errorf("sync download: %w", syncErr)
	}
	if closeErr != nil {
		return fmt.Errorf("close download: %w", closeErr)
	}
	total := have + n
	if total > maxDownloadBytes {
		_ = os.Remove(dest)
		return fmt.Errorf("download %s: archive too large", asset.Name)
	}
	if asset.Size > 0 && total != asset.Size {
		if total < asset.Size {
			return fmt.Errorf("download %s: incomplete %d/%d bytes", asset.Name, total, asset.Size)
		}
		_ = os.Remove(dest)
		return fmt.Errorf("size mismatch for %s: got %d want %d", asset.Name, total, asset.Size)
	}
	return u.verifyAsset(dest, asset)
}

// verifyAsset checks the downloaded archive's size and digest.
func (u *Updater) verifyAsset(dest string, asset *Asset) error {
	fi, err := os.Stat(dest)
	if err != nil {
		return fmt.Errorf("stat download: %w", err)
	}
	if asset.Size > 0 && fi.Size() != asset.Size {
		return fmt.Errorf("size mismatch for %s: got %d want %d", asset.Name, fi.Size(), asset.Size)
	}
	sum, err := fileSHA256(dest)
	if err != nil {
		return fmt.Errorf("hash %s: %w", asset.Name, err)
	}
	want := strings.ToLower(strings.TrimSpace(asset.SHA256))
	if want == "" || sum != want {
		_ = os.Remove(dest)
		return fmt.Errorf("sha256 mismatch for %s: got %s want %s", asset.Name, sum, want)
	}
	return nil
}

// copyLocalAsset installs a self-hosted archive straight from update_dir, so a
// server with no working network path can still update pierce-server.
func (u *Updater) copyLocalAsset(localDir string, asset *Asset, dest string) error {
	name := strings.TrimSpace(asset.Name)
	if name == "" {
		return errors.New("manifest asset name is empty")
	}
	if path.Base(name) != name || strings.Contains(name, "..") {
		return fmt.Errorf("invalid asset name %q", name)
	}
	src := filepath.Join(localDir, name)
	in, err := os.Open(src)
	if err != nil {
		return fmt.Errorf("open local package %s: %w", src, err)
	}
	defer in.Close()
	out, err := os.OpenFile(dest, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0o600)
	if err != nil {
		return fmt.Errorf("create local package copy: %w", err)
	}
	n, copyErr := io.Copy(out, io.LimitReader(in, maxDownloadBytes+1))
	syncErr := out.Sync()
	closeErr := out.Close()
	if copyErr != nil {
		_ = os.Remove(dest)
		return fmt.Errorf("copy local package: %w", copyErr)
	}
	if syncErr != nil {
		_ = os.Remove(dest)
		return fmt.Errorf("sync local package: %w", syncErr)
	}
	if closeErr != nil {
		_ = os.Remove(dest)
		return fmt.Errorf("close local package: %w", closeErr)
	}
	if n > maxDownloadBytes {
		_ = os.Remove(dest)
		return fmt.Errorf("copy %s: archive too large", name)
	}
	u.log.Info("using local package", "asset", name, "source", src, "bytes", n)
	return u.verifyAsset(dest, asset)
}

// contentRangeStart parses the start byte out of a Content-Range header.
func contentRangeStart(cr string) (int64, bool) {
	cr = strings.TrimSpace(cr)
	if !strings.HasPrefix(cr, "bytes ") {
		return 0, false
	}
	rest := strings.TrimPrefix(cr, "bytes ")
	start, _, ok := strings.Cut(rest, "-")
	if !ok {
		return 0, false
	}
	n, err := strconv.ParseInt(strings.TrimSpace(start), 10, 64)
	if err != nil || n < 0 {
		return 0, false
	}
	return n, true
}

// fileSHA256 returns the hex digest of the file at path.
func fileSHA256(path string) (string, error) {
	f, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer f.Close()
	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return "", err
	}
	return hex.EncodeToString(h.Sum(nil)), nil
}

// archiveHasBinary reports whether the release archive carries a regular file
// named name (matched by base name).
func archiveHasBinary(pkgPath, name string) (bool, error) {
	f, err := os.Open(pkgPath)
	if err != nil {
		return false, fmt.Errorf("open archive: %w", err)
	}
	defer f.Close()
	gz, err := gzip.NewReader(f)
	if err != nil {
		return false, fmt.Errorf("open gzip archive: %w", err)
	}
	defer gz.Close()
	tr := tar.NewReader(gz)
	for {
		hdr, err := tr.Next()
		if err == io.EOF {
			return false, nil
		}
		if err != nil {
			return false, fmt.Errorf("read tar archive: %w", err)
		}
		if hdr.Typeflag != tar.TypeReg && hdr.Typeflag != tar.TypeRegA {
			continue
		}
		if path.Base(strings.TrimSuffix(hdr.Name, "/")) == name {
			return true, nil
		}
	}
}

// extractBinary extracts the named binary (pierce-server / pierced) from the
// release archive into destDir.
func extractBinary(pkgPath, destDir, name string) (string, error) {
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
	outPath := filepath.Join(destDir, name)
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
		if path.Base(strings.TrimSuffix(hdr.Name, "/")) != name {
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
			return "", fmt.Errorf("extract %s: %w", name, copyErr)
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
	return "", fmt.Errorf("archive does not contain %s", name)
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
