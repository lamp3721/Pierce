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
	"sync"
	"time"
)

const (
	maxManifestBytes = int64(4 << 20)
	maxDownloadBytes = int64(1 << 30)

	// downloadZeroProgressLimit is the retry budget for one archive: only
	// attempts that moved zero bytes consume it. Attempts that made progress
	// are retried (resuming from the bytes on disk) without spending budget.
	downloadZeroProgressLimit = 6
	// downloadTotalAttemptLimit is a hard ceiling against a URL that dribbles
	// one byte per attempt forever.
	downloadTotalAttemptLimit = 64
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
// streamed with range resume; retries are budgeted by progress:
//   - an attempt that moved bytes does not consume the retry budget, and the
//     next attempt resumes from those bytes;
//   - an attempt with zero progress (or an error before any byte) consumes one
//     of downloadZeroProgressLimit;
//   - downloadTotalAttemptLimit is a hard ceiling for a link that dribbles one
//     byte per attempt forever.
func (u *Updater) downloadAsset(ctx context.Context, manifest *Manifest, asset *Asset, dest, localDir string) error {
	if localDir != "" {
		return u.copyLocalAsset(localDir, asset, dest)
	}
	downloadURL, err := assetDownloadURL(manifest, asset)
	if err != nil {
		return err
	}
	var lastErr error
	zeroProgress := 0
	for attempt := 1; attempt <= downloadTotalAttemptLimit; attempt++ {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		res, attemptErr := u.downloadAttempt(ctx, downloadURL, asset, dest)
		if attemptErr == nil {
			u.logAttempt(asset.Name, attempt, res, zeroProgress, nil)
			return nil
		}
		lastErr = attemptErr
		if res.Got > 0 {
			// Slow but alive: this attempt made real progress and does not
			// consume the zero-progress budget. Resume from where it stopped.
			u.logAttempt(asset.Name, attempt, res, zeroProgress, attemptErr)
			continue
		}
		zeroProgress++
		u.logAttempt(asset.Name, attempt, res, zeroProgress, attemptErr)
		if zeroProgress >= downloadZeroProgressLimit {
			return fmt.Errorf("download %s: gave up after %d attempts without progress: %w",
				asset.Name, attempt, lastErr)
		}
		if ctx.Err() != nil {
			return ctx.Err()
		}
	}
	if lastErr == nil {
		lastErr = errors.New("download attempt limit reached")
	}
	return fmt.Errorf("download %s: gave up after %d attempts: %w", asset.Name, downloadTotalAttemptLimit, lastErr)
}

func (u *Updater) logAttempt(asset string, attempt int, res downloadAttemptResult, zeroProgress int, err error) {
	args := []any{
		"asset", asset,
		"attempt", attempt,
		"have", res.Have,
		"got_bytes", res.Got,
		"elapsed", res.Elapsed.Round(time.Millisecond),
		"stalled", res.Stalled,
		"zero_progress", zeroProgress,
	}
	if err == nil {
		args = append(args, "ok", true)
	} else {
		args = append(args, "ok", false, "err", err.Error())
	}
	u.log.Info("download attempt finished", args...)
}

type downloadAttemptResult struct {
	// Have is the number of bytes already on disk when the attempt started.
	Have int64
	// Got is the number of bytes appended during this attempt.
	Got int64
	// Elapsed is the wall time of the attempt.
	Elapsed time.Duration
	// Stalled reports that the attempt was cancelled because no byte arrived
	// for DownloadStallTimeout.
	Stalled bool
}

// downloadAttempt performs one streaming attempt. A file left behind by a
// previous attempt is resumed with a Range request; a server that answers 200
// (ignoring Range) is rewritten from the start. A short transfer keeps its
// partial bytes for the next attempt, a corrupt or oversized one is discarded.
//
// The request is NOT bounded by the total u.opts.Timeout: a slow but steady
// link may run as long as it keeps making progress. It is cancelled only when
// the body delivers no byte for DownloadStallTimeout (the timer resets on
// every read); Timeout×6 is a loose per-attempt safety cap.
func (u *Updater) downloadAttempt(ctx context.Context, downloadURL string, asset *Asset, dest string) (res downloadAttemptResult, err error) {
	started := time.Now()
	defer func() { res.Elapsed = time.Since(started) }()

	var have int64
	if fi, statErr := os.Stat(dest); statErr == nil {
		have = fi.Size()
	}
	res.Have = have
	if asset.Size > 0 && have > asset.Size {
		_ = os.Remove(dest)
		have = 0
		res.Have = 0
	}
	resume := have > 0
	if resume {
		u.log.Info("resuming download", "asset", asset.Name, "have", have, "total", asset.Size)
	}

	attemptCtx, attemptCancel := context.WithTimeout(ctx, u.downloadOverallLimit())
	defer attemptCancel()
	stallCtx, stallCancel := context.WithCancel(attemptCtx)
	defer stallCancel()
	watchdog := newStallWatchdog(u.downloadStallTimeout(), stallCancel)
	defer func() {
		fired := watchdog.stop()
		res.Stalled = fired
		if err == nil {
			return
		}
		switch {
		case fired:
			err = fmt.Errorf("stalled: no bytes for %s: %w", u.downloadStallTimeout(), err)
		case ctx.Err() == nil && errors.Is(attemptCtx.Err(), context.DeadlineExceeded):
			err = fmt.Errorf("attempt exceeded overall limit %s: %w", u.downloadOverallLimit(), err)
		}
	}()

	req, reqErr := http.NewRequestWithContext(stallCtx, http.MethodGet, downloadURL, nil)
	if reqErr != nil {
		return res, fmt.Errorf("build download request: %w", reqErr)
	}
	if resume {
		req.Header.Set("Range", fmt.Sprintf("bytes=%d-", have))
	}
	resp, doErr := u.client.Do(req)
	if doErr != nil {
		return res, fmt.Errorf("download %s: %w", asset.Name, doErr)
	}
	defer resp.Body.Close()

	switch {
	case resp.StatusCode == http.StatusPartialContent:
		if !resume {
			return res, fmt.Errorf("download %s: unexpected partial response", asset.Name)
		}
		// The server must continue exactly where we left off.
		if cr := resp.Header.Get("Content-Range"); cr != "" {
			if start, ok := contentRangeStart(cr); ok && start != have {
				_ = os.Remove(dest)
				return res, fmt.Errorf("download %s: server resumed at %d, want %d", asset.Name, start, have)
			}
		}
	case resp.StatusCode == http.StatusRequestedRangeNotSatisfiable:
		// Either the archive is already complete locally or the server refuses
		// ranges; verify first, then fall back to a full transfer.
		if resume && asset.Size > 0 && have == asset.Size {
			if verifyErr := u.verifyAsset(dest, asset); verifyErr == nil {
				return res, nil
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
		return res, fmt.Errorf("download %s: HTTP %s", asset.Name, resp.Status)
	}

	flags := os.O_CREATE | os.O_WRONLY
	if resume {
		flags |= os.O_APPEND
	} else {
		flags |= os.O_TRUNC
	}
	f, openErr := os.OpenFile(dest, flags, 0o600)
	if openErr != nil {
		return res, fmt.Errorf("create download file: %w", openErr)
	}
	remaining := maxDownloadBytes + 1 - have
	if remaining < 1 {
		_ = f.Close()
		_ = os.Remove(dest)
		return res, fmt.Errorf("download %s: archive too large", asset.Name)
	}
	body := &progressReader{r: resp.Body, onRead: watchdog.progress}
	n, copyErr := io.Copy(f, io.LimitReader(body, remaining))
	res.Got = n
	syncErr := f.Sync()
	closeErr := f.Close()
	if copyErr != nil {
		// Keep the partial bytes: the next attempt resumes from them.
		return res, fmt.Errorf("download %s: %w", asset.Name, copyErr)
	}
	if syncErr != nil {
		return res, fmt.Errorf("sync download: %w", syncErr)
	}
	if closeErr != nil {
		return res, fmt.Errorf("close download: %w", closeErr)
	}
	total := have + n
	if total > maxDownloadBytes {
		_ = os.Remove(dest)
		return res, fmt.Errorf("download %s: archive too large", asset.Name)
	}
	if asset.Size > 0 && total != asset.Size {
		if total < asset.Size {
			return res, fmt.Errorf("download %s: incomplete %d/%d bytes", asset.Name, total, asset.Size)
		}
		_ = os.Remove(dest)
		return res, fmt.Errorf("size mismatch for %s: got %d want %d", asset.Name, total, asset.Size)
	}
	if verifyErr := u.verifyAsset(dest, asset); verifyErr != nil {
		return res, verifyErr
	}
	return res, nil
}

// downloadStallTimeout is the "no bytes for this long" budget of one attempt.
func (u *Updater) downloadStallTimeout() time.Duration {
	if u.opts.DownloadStallTimeout > 0 {
		return u.opts.DownloadStallTimeout
	}
	return 60 * time.Second
}

// downloadOverallLimit is only a loose safety cap for one attempt (Timeout×6);
// the real timeout semantics for downloads is the stall watchdog.
func (u *Updater) downloadOverallLimit() time.Duration {
	base := u.opts.Timeout
	if base <= 0 {
		base = 5 * time.Minute
	}
	return base * 6
}

// progressReader reports every read that delivered bytes, so the stall
// watchdog can be pushed forward on real progress.
type progressReader struct {
	r      io.Reader
	onRead func()
}

func (p *progressReader) Read(b []byte) (int, error) {
	n, err := p.r.Read(b)
	if n > 0 && p.onRead != nil {
		p.onRead()
	}
	return n, err
}

// stallWatchdog cancels a download attempt when no progress was reported for
// timeout. progress() resets the timer; fire() cancels the attempt context.
type stallWatchdog struct {
	mu      sync.Mutex
	timer   *time.Timer
	timeout time.Duration
	stopped bool
	fired   bool
	cancel  context.CancelFunc
}

func newStallWatchdog(timeout time.Duration, cancel context.CancelFunc) *stallWatchdog {
	w := &stallWatchdog{timeout: timeout, cancel: cancel}
	w.timer = time.AfterFunc(timeout, w.fire)
	return w
}

func (w *stallWatchdog) fire() {
	w.mu.Lock()
	defer w.mu.Unlock()
	if w.stopped || w.fired {
		return
	}
	w.fired = true
	w.cancel()
}

func (w *stallWatchdog) progress() {
	w.mu.Lock()
	defer w.mu.Unlock()
	if w.stopped || w.fired {
		return
	}
	w.timer.Reset(w.timeout)
}

// stop disarms the timer and reports whether it had fired.
func (w *stallWatchdog) stop() bool {
	w.mu.Lock()
	defer w.mu.Unlock()
	w.stopped = true
	w.timer.Stop()
	return w.fired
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
